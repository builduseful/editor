//! Platform-agnostic application state machine and event controller.
//!
//! Connects `editor-core`, `editor-render`, and the minimal `editor-platform` traits.
//! 100% testable headlessly by feeding `InputEvent`s and inspecting document state
//! and rendered pixels in `Framebuffer`.
#![forbid(unsafe_code)]

pub mod autopairs;
pub mod buffers;
pub mod fs_undo;
pub mod keymap;
pub mod launch;
pub mod menu;
pub mod panes;
pub mod session;
pub mod vim;
mod vim_exec;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use editor_core::{
    detect_table_at, extract_code_block_body, markdown_enter_at,
    markdown_toggle_checkbox, next_grapheme_boundary, next_word_boundary, parse_table_cells,
    prev_grapheme_boundary, prev_word_boundary, table_cell_index_at, table_insert_column,
    table_insert_row, table_key_action, word_range_at, Document, IdentityCheck, Language,
    LanguageRegistry, MdEdit, MdSmartEnter, MdTableAction, MdTableKey, SearchMatch, SearchOptions,
    TokenKind,
};
use editor_platform::{
    display_path_string, is_safe_external_url, AppCommand, ConfirmChoice, Conventions,
    CursorShape, DragPhase, FileSystem, HostInfo, IgnoreRules, Prefs, PrefsLoad, Services,
    UpdateTarget, FontStyle, Framebuffer, GlyphRasterizer, InputEvent, Key, Modifiers,
    MouseButton, PixelRect, PlatformHost, SurfaceMut, SystemTheme, ThemePreference,
};
use editor_render::{
    chrome::{draw_status_bar, status_bar_height_px},
    parse_mono_style, tab_strip_height_px, A11yNode, A11yRole, ActionToast, Color, CommandPalette,
    ConfirmModal, ContextMenu, ContextMenuEntry, FileViewKind, FindBarAction, FindBarState,
    GlyphAtlas, GotoLineState, ImeComposition, MarkdownHitKind, OverlayScrollbarHit, Painter,
    PaletteAction, PaletteOpenTarget, PinsAction, PinsOverlay, ScrollbarHit, ShortcutsAction,
    ShortcutsOverlay, Sidebar, SidebarAction, SidebarBadge, SidebarContextAction, SidebarHit,
    SidebarPromptAction, SidebarPromptKind, SidebarSide, SpecializedView, StatusBarData,
    StripDropTarget, SyntaxPalette, SyntaxStylePreference, SyntaxThemeConfig, SyntaxThemePreset,
    TabStrip, TabStripHit, Theme, ToastHit, TokenOverride, ViewMode, Viewport,
    SIDEBAR_AUTO_MINIMIZE_WIDTH_PT,
};

use fs_undo::{
    probe_dir_size_bounded, FsOp, FsUndoStack, LARGE_FOLDER_BYTE_THRESHOLD,
    LARGE_FOLDER_ENTRY_THRESHOLD, MAX_DELETE_SNAPSHOT_BYTES,
};

pub use buffers::{
    BufferId, OpenMode, ParkedBuffer, WorkingSet, DEFAULT_MAX_OPEN_TABS, MAX_PINS,
};
pub use keymap::{KeyChord, KeyScope, Keymap, ShortcutEntry};
pub use launch::{snapshot, Env, LaunchConfig};
pub use panes::{
    Arrangement, Direction, Divider, DividerAxis, DropPlan, DropZone, GridLayout, PaneId,
    PaneRect, PaneSlot, MAX_PANES,
};
pub use session::{
    ratio_to_bp, DraftRecord, DraftStore, FolderSession, SavedBufferRef, SavedPane, SavedTab,
    SavedViewPos, SessionStore, UndoBinding, UndoStore, MAX_BACKUP_BYTES, MAX_RECENT_FOLDERS,
    MAX_TOTAL_BACKUP_BYTES, MAX_TOTAL_UNDO_BYTES, MAX_UNDO_PERSIST_BYTES, MAX_UNDO_PERSIST_STEPS,
};
pub use vim::{VimMode, VimState};

#[derive(Debug, Clone, Copy, Default)]
pub struct AppLayout {
    pub sidebar: PixelRect,
    /// Unified top Working-Set Strip (numbered `1..9` pins + Open/Preview tabs).
    pub tab_strip: PixelRect,
    pub find_bar: PixelRect,
    pub goto_bar: PixelRect,
    /// Active pane's document viewport rect (the whole pane area when only one pane is open).
    pub viewport: PixelRect,
    /// Resolved pane grid (up to 2 × 2): per-pane header/body rects plus divider hairlines.
    pub grid: GridLayout,
    pub status_bar: PixelRect,
}

impl AppLayout {
    /// Body (document viewport) rect of the pane at reading-order index `idx`.
    pub fn pane_body(&self, arr: &Arrangement, idx: usize) -> PixelRect {
        arr.id_at_index(idx)
            .and_then(|id| self.grid.get(id))
            .map(|r| r.body)
            .unwrap_or_default()
    }
}

/// What is being dragged towards the sidebar, tab strip, or pane grid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DragPayload {
    /// A file from the sidebar or from Finder.
    File(PathBuf),
    /// A folder dragged inside the sidebar to move into another folder.
    Dir(PathBuf),
    /// A tab pill from the top Working-Set Strip.
    Tab(BufferId),
    /// An existing pane, dragged by its header.
    Pane(PaneId),
}

/// Live drag-and-drop gesture state. All visuals are derived from this; damage is limited
/// to the old ∪ new preview and chip rects, so a drag repaints only a few small rects per frame.
#[derive(Debug, Clone)]
struct PaneDrag {
    payload: DragPayload,
    origin: (f32, f32),
    pos: (f32, f32),
    /// Passed the 4pt movement threshold (a plain click never becomes a drag).
    started: bool,
    /// Came from outside the app (Finder): releasing off-grid opens in the active pane.
    external: bool,
    /// Click count at mouse-down (e.g. double-click graduates sidebar preview to a Kept tab).
    click_count: u8,
    plan: Option<DropPlan>,
    /// Drop insertion target when hovering over the top Working-Set Strip.
    strip_drop: Option<(StripDropTarget, i32)>,
    /// Destination directory when dragging a file/folder inside the sidebar.
    sidebar_drop: Option<PathBuf>,
    /// Floating label chip rect last drawn (for exact damage tracking).
    chip: PixelRect,
}

/// Independent state for an inactive pane. The *active* pane always lives directly in
/// `EditorApp::{doc, caret, anchor, viewport, ...}` and is swapped in O(1) on focus change.
pub struct PaneState {
    pub id: PaneId,
    pub buf_id: BufferId,
    pub doc: Document,
    pub caret: u64,
    pub anchor: u64,
    /// Secondary `(anchor, caret)` pairs for multi-cursor editing (empty in single-cursor mode).
    pub extra_cursors: Vec<(u64, u64)>,
    preferred_x_px: Option<f32>,
    pub viewport: Viewport,
    pub view_mode: ViewMode,
    pub specialized_view: Option<SpecializedView>,
    pub search_matches: Vec<SearchMatch>,
    pub active_match: Option<usize>,
}

impl PaneState {
    fn new_from_font(id: PaneId, buf_id: BufferId, font_size_pt: f32, word_wrap: bool) -> Self {
        let mut vp = Viewport::new();
        vp.font_size_pt = font_size_pt;
        vp.word_wrap = word_wrap;
        Self {
            id,
            buf_id,
            doc: Document::new_untitled(),
            caret: 0,
            anchor: 0,
            extra_cursors: Vec::new(),
            preferred_x_px: None,
            viewport: vp,
            view_mode: ViewMode::Source,
            specialized_view: None,
            search_matches: Vec::new(),
            active_match: None,
        }
    }

    fn sync_view_mode(&mut self, explicit: Option<ViewMode>) {
        if let Some(kind) = FileViewKind::for_path(self.doc.path()) {
            let mode = explicit.unwrap_or_else(|| kind.default_mode());
            self.view_mode = mode;
            if mode == ViewMode::Specialized {
                if self.specialized_view.as_ref().map(|v| v.kind()) != Some(kind) {
                    self.specialized_view = Some(SpecializedView::new(kind));
                }
            } else {
                self.specialized_view = None;
            }
        } else {
            self.view_mode = ViewMode::Source;
            self.specialized_view = None;
        }
    }

    fn is_markdown_live_active(&self) -> bool {
        self.view_mode == ViewMode::Specialized
            && FileViewKind::for_path(self.doc.path()) == Some(FileViewKind::Markdown)
    }

    fn view_toggle_label(&self) -> Option<&'static str> {
        let kind = FileViewKind::for_path(self.doc.path())?;
        Some(match self.view_mode {
            ViewMode::Specialized => "Source",
            ViewMode::Source => kind.specialized_label(),
        })
    }

    fn selection(&self) -> Option<(u64, u64)> {
        if self.anchor == self.caret {
            None
        } else if self.anchor < self.caret {
            Some((self.anchor, self.caret))
        } else {
            Some((self.caret, self.anchor))
        }
    }
}

#[derive(Debug, Clone)]
enum PendingDiscardAction {
    Reload,
    CloseBuffer(BufferId),
    CloseWindow,
    Quit,
    DeletePath { path: PathBuf, is_dir: bool },
    MoveLargeFolder { src: PathBuf, dst_dir: PathBuf },
    ConfirmUpdate(editor_platform::UpdateInfo),
    RestartForUpdate(UpdateTarget),
    ConfirmReplaceInFiles {
        query: String,
        replacement: String,
        options: SearchOptions,
        files: Vec<PathBuf>,
    },
    ConfirmSaveConflict,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackupSyncOutcome {
    AllBackedUp,
    HasOversizedDirty,
    Unavailable,
}

enum UpdateWorkerEvent {
    CheckDone {
        manual: bool,
        result: Result<editor_platform::UpdateCheckOutcome, String>,
    },
    InstallDone {
        version: String,
        target: UpdateTarget,
        result: Result<(), String>,
    },
}

/// RAM-only MRU cap for clean unpinned tabs trimmed in the background by `max_open_tabs`
/// (never written to disk; cleared on explicit `⌘W`, sidebar delete, folder switch, and quit).
const MAX_EVICTED_VIEWS_RAM: usize = 32;

/// After 10 seconds without user input, settle the caret calmly solid (like GTK/Emacs/WCAG)
/// so the host can pause the 530 ms blink timer -> 0.00% idle CPU & single-surface RAM.
pub const CARET_BLINK_IDLE_MS: u64 = 10_000;

/// Every preference key, in one place (also the list offered to `PrefsImport`).
pub const PREF_KEYS: &[&str] = &[
    "AutoCheckUpdates",
    "AutoPairs",
    "FolderSessions",
    "FontSize",
    "LastFolder",
    "LastUpdateCheckEpoch",
    "MaxOpenTabs",
    "SidebarSide",
    "SidebarVisible",
    "SidebarWidth",
    "SyntaxDarkOverrides",
    "SyntaxExtMap",
    "SyntaxLightOverrides",
    "SyntaxStyle",
    "SyntaxTheme",
    "Theme",
    "VimMode",
    "WordWrap",
    "WordWrapByExt",
    editor_platform::WINDOW_GEOMETRY_PREF_KEY,
];

/// Reads legacy settings for the given keys (e.g. from the OS defaults store).
pub type PrefsImport = Box<dyn FnOnce(&[&str]) -> Vec<(String, String)>>;
/// Caret blink half-period.
const CARET_BLINK_INTERVAL_MS: u64 = 530;

#[derive(Debug, Clone)]
enum ContextMenuAction {
    SidebarNewFile,
    SidebarNewFolder,
    SidebarRename,
    SidebarDelete,
    RevealPath(PathBuf),
    CopyPath(PathBuf),
    CopyRelativePath(PathBuf),
    TogglePin(BufferId),
    SplitBuffer {
        target_pane: PaneId,
        zone: DropZone,
        buf_id: BufferId,
    },
    CloseBuffer(BufferId),
}

pub struct EditorApp {
    fs: Arc<dyn FileSystem>,
    pub doc: Document,
    pub caret: u64,
    pub anchor: u64,
    /// Secondary `(anchor, caret)` pairs for multi-cursor editing (empty in single-cursor mode).
    pub extra_cursors: Vec<(u64, u64)>,
    preferred_x_px: Option<f32>,

    /// Stable buffer id currently displayed in the active pane (`self.doc`).
    pub active_buf_id: BufferId,
    /// Shared in-memory buffer pool + numbered `1..9` pins + Kept/Preview working set.
    pub working_set: WorkingSet,
    /// LRU cap on clean unpinned Kept open tabs (`0` = unlimited; default = 8).
    pub max_open_tabs: usize,
    /// Per-folder persisted session store (open tabs, split panes & views for last 12 folders).
    pub session_store: SessionStore,
    /// Last encoded `FolderSessions` written to host prefs (for zero-write blur checks).
    last_saved_sessions: Option<String>,
    /// RAM-only view recall (max 32) strictly for clean tabs auto-evicted by `max_open_tabs`.
    evicted_views: Vec<(PathBuf, SavedViewPos)>,
    /// Crash-safe Hot Exit backup store for unsaved Untitled and modified file buffers.
    pub draft_store: DraftStore,
    /// Cached host state directory (`PlatformHost::state_dir()`), if persistent state is enabled.
    state_dir: Option<PathBuf>,
    /// Host OS facts and the user-facing conventions derived from them.
    host_info: HostInfo,
    conv: Conventions,
    /// OS capabilities for background work; `None` keeps headless runs offline and synchronous.
    services: Option<Arc<dyn Services>>,
    /// Persistent preferences (`<state_dir>/prefs`; memory only without a state dir).
    prefs: Prefs,
    /// First-run import of settings stored by an earlier version (see `Env::import_prefs`).
    prefs_import: Option<PrefsImport>,
    /// Window size requested on the command line (overrides the saved geometry).
    pub launch_size: Option<(u32, u32)>,
    /// `false` while hidden, minimized or closed (`InputEvent::WindowVisible`).
    window_visible: bool,
    watched_roots: Vec<PathBuf>,
    /// Commands from the CLI and agents; dropped (closing the endpoint) when quitting.
    ipc: Option<editor_platform::ipc::IpcInbox>,
    /// Ignore rules for this OS and home directory (palette, watch pruning).
    ignore_rules: IgnoreRules,
    /// Draft IDs explicitly discarded via `Don't Save` / `Reload` awaiting the next backup sync.
    discarded_draft_ids: Vec<u64>,
    /// File paths explicitly discarded via `Don't Save` awaiting backup cleanup.
    discarded_draft_paths: Vec<PathBuf>,
    /// Custom-drawn top Working-Set Strip.
    pub tab_strip: TabStrip,
    /// Custom-drawn Pinned & Open Files quick overlay (`⌘E` / `<Space>e`).
    pub pins_overlay: PinsOverlay,

    pub sidebar: Sidebar,
    /// User's explicit sidebar visibility preference (persisted; preserved across narrow auto-minimize).
    sidebar_user_visible: bool,
    /// `true` while a narrow window (`< 640 pt`) has automatically minimized the sidebar.
    sidebar_auto_minimized: bool,
    /// `true` if the user explicitly expanded the sidebar while the window was narrow.
    sidebar_manual_override_small: bool,
    pub viewport: Viewport,
    /// Active pane's File-Type View mode (`Source` or `Specialized`, e.g. Markdown Live Preview).
    pub view_mode: ViewMode,
    /// Lazy specialized view state for the active pane (`None` for Source/non-matching files).
    pub specialized_view: Option<SpecializedView>,
    /// Inactive panes (0–3). `self.doc`/`self.viewport` ALWAYS hold the active pane.
    pub other_panes: Vec<PaneState>,
    /// Stable id of the active pane (its slot lives in `arrangement`).
    pub active_id: PaneId,
    next_pane_id: PaneId,
    /// Pane grid model: who lives where (≤ 2 columns × ≤ 2 rows) plus split ratios.
    pub arrangement: Arrangement,
    /// Temporarily zoom the active split pane to 100% fullscreen (`⇧⌘↵` / `⌃W z`).
    pub zoomed: bool,
    pub find_bar: FindBarState,
    pub goto_line: GotoLineState,
    pub palette: CommandPalette,
    pub shortcuts: ShortcutsOverlay,
    pub confirm_modal: ConfirmModal,
    /// Shared custom-drawn right-click context menu (sidebar rows/empty space, tabs, pane headers).
    pub context_menu: ContextMenu,
    context_menu_actions: Vec<ContextMenuAction>,
    /// Gmail-style floating action toast with optional inline `Undo` button.
    pub toast: ActionToast,
    /// Bounded in-memory undo/redo history for sidebar filesystem ops (independent of document undo).
    pub fs_undo: FsUndoStack,
    pub keymap: Keymap,
    pub vim: VimState,
    pub ime: ImeComposition,
    pending_discard: Option<PendingDiscardAction>,

    pub search_matches: Vec<SearchMatch>,
    pub active_match: Option<usize>,

    pub theme_pref: ThemePreference,
    pub system_theme: SystemTheme,
    /// Customizable syntax theme configuration (preset + per-polarity token overrides).
    pub syntax_theme: SyntaxThemeConfig,
    /// Pre-baked 95-byte Light & Dark flat lookup palettes (updated only on theme edits, O(1) per frame!).
    resolved_light_syntax: SyntaxPalette,
    resolved_dark_syntax: SyntaxPalette,
    /// User/agent-configured extension -> language id overrides (e.g. `"ino" => "cpp"`).
    pub syntax_ext_map: BTreeMap<String, String>,
    /// Global fallback word wrap for files without a per-extension override.
    pub default_word_wrap: bool,
    /// Per-file-extension word wrap overrides (lowercase extension without dot, e.g. `"md" => true`).
    pub wrap_by_ext: BTreeMap<String, bool>,
    /// Auto-close brackets/quotes, wrap selections, paired backspace, and smart Enter indent.
    pub auto_pairs: bool,
    /// Check GitHub Releases at most once every 24h on launch (zero background timers).
    pub auto_check_updates: bool,
    last_update_check_secs: u64,
    available_update: Option<editor_platform::UpdateInfo>,
    update_worker_slot: Option<Arc<std::sync::Mutex<Option<UpdateWorkerEvent>>>>,

    // Event-driven, zero-idle-CPU Git awareness (branch, multi-repo sidebar status, live gutter diff).
    sidebar_git_repo: Option<editor_platform::GitRepo>,
    active_git_repo: Option<editor_platform::GitRepo>,
    pub git_branch: Option<String>,
    pub git_status: editor_platform::GitStatusCache,
    git_status_gen: Arc<std::sync::atomic::AtomicU64>,
    git_status_slot: Option<
        Arc<std::sync::Mutex<Option<(u64, Vec<(PathBuf, editor_platform::GitStatusMap)>, u64)>>>,
    >,
    git_status_in_flight: bool,
    git_status_pending: bool,
    git_status_cooldown_ms: u64,
    last_git_status_ms: u64,
    git_head_path: Option<PathBuf>,
    git_head_hashes: Option<Vec<u64>>,
    git_head_gen: Arc<std::sync::atomic::AtomicU64>,
    git_head_slot: Option<Arc<std::sync::Mutex<Option<(u64, PathBuf, Option<Vec<u64>>)>>>>,

    pub atlas: GlyphAtlas,
    pub framebuffer: Framebuffer,
    pub layout: AppLayout,
    /// Bounding pixel rect updated during the most recent `render()` call (for zero-copy IOSurface upload).
    pub last_rendered_dirty: PixelRect,

    window_focused: bool,
    caret_visible: bool,
    last_blink_ms: u64,
    last_activity_ms: Option<u64>,
    now_ms: u64,
    notice: Option<(String, bool, u64)>,

    dragging_selection: bool,
    dragging_gutter_anchor_line: Option<usize>,
    dragging_find_input: bool,
    dragging_replace_input: bool,
    dragging_sidebar_input: bool,
    drag_click_count: u8,
    drag_word_anchor: (u64, u64),
    dragging_sidebar_edge: bool,
    dragging_divider: Option<Divider>,
    hovered_divider: Option<DividerAxis>,
    drag: Option<PaneDrag>,
    dirty_frame: bool,
}

impl EditorApp {
    pub fn new(fs: Arc<dyn FileSystem>, width_px: u32, height_px: u32, scale: f32) -> Self {
        Self::with_framebuffer(
            fs,
            Framebuffer::new(width_px.max(1), height_px.max(1), scale),
        )
    }

    /// Construct with a 0-byte virtual framebuffer for zero-copy OS surfaces (`IOSurface` / `wl_shm`).
    pub fn new_zero_copy(
        fs: Arc<dyn FileSystem>,
        width_px: u32,
        height_px: u32,
        scale: f32,
    ) -> Self {
        Self::with_framebuffer(
            fs,
            Framebuffer::new_virtual(width_px.max(1), height_px.max(1), scale),
        )
    }

    fn with_framebuffer(fs: Arc<dyn FileSystem>, framebuffer: Framebuffer) -> Self {
        let mut app = Self {
            fs,
            doc: Document::new_untitled(),
            caret: 0,
            anchor: 0,
            extra_cursors: Vec::new(),
            preferred_x_px: None,
            active_buf_id: 1,
            working_set: WorkingSet::new(1),
            max_open_tabs: DEFAULT_MAX_OPEN_TABS,
            session_store: SessionStore::default(),
            last_saved_sessions: None,
            evicted_views: Vec::new(),
            draft_store: DraftStore::default(),
            state_dir: None,
            discarded_draft_ids: Vec::new(),
            discarded_draft_paths: Vec::new(),
            tab_strip: TabStrip::new(),
            pins_overlay: PinsOverlay::new(),
            sidebar: Sidebar::new(),
            sidebar_user_visible: true,
            sidebar_auto_minimized: false,
            sidebar_manual_override_small: false,
            viewport: Viewport::new(),
            view_mode: ViewMode::Source,
            specialized_view: None,
            other_panes: Vec::new(),
            active_id: 1,
            next_pane_id: 2,
            arrangement: Arrangement::new(1),
            zoomed: false,
            find_bar: FindBarState::new(),
            goto_line: GotoLineState::new(),
            palette: CommandPalette::new(),
            shortcuts: ShortcutsOverlay::new(),
            confirm_modal: ConfirmModal::default(),
            context_menu: ContextMenu::new(),
            context_menu_actions: Vec::new(),
            toast: ActionToast::default(),
            fs_undo: FsUndoStack::new(),
            keymap: Keymap::new(),
            host_info: HostInfo::default(),
            conv: Conventions::default(),
            services: None,
            prefs: Prefs::default(),
            prefs_import: None,
            launch_size: None,
            window_visible: true,
            watched_roots: Vec::new(),
            ipc: None,
            ignore_rules: IgnoreRules::default(),
            vim: VimState::new(),
            ime: ImeComposition::default(),
            pending_discard: None,
            search_matches: Vec::new(),
            active_match: None,
            theme_pref: ThemePreference::System,
            system_theme: SystemTheme::Light,
            syntax_theme: SyntaxThemeConfig::default(),
            resolved_light_syntax: SyntaxPalette::editorial_light(),
            resolved_dark_syntax: SyntaxPalette::editorial_dark(),
            syntax_ext_map: BTreeMap::new(),
            default_word_wrap: false,
            wrap_by_ext: default_wrap_by_ext(),
            auto_pairs: true,
            auto_check_updates: true,
            last_update_check_secs: 0,
            available_update: None,
            update_worker_slot: None,
            sidebar_git_repo: None,
            active_git_repo: None,
            git_branch: None,
            git_status: editor_platform::GitStatusCache::default(),
            git_status_gen: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            git_status_slot: None,
            git_status_in_flight: false,
            git_status_pending: false,
            git_status_cooldown_ms: 500,
            last_git_status_ms: 0,
            git_head_path: None,
            git_head_hashes: None,
            git_head_gen: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            git_head_slot: None,
            atlas: GlyphAtlas::new(),
            framebuffer,
            layout: AppLayout::default(),
            last_rendered_dirty: PixelRect::ZERO,
            window_focused: true,
            caret_visible: true,
            last_blink_ms: 0,
            last_activity_ms: None,
            now_ms: 0,
            notice: None,
            dragging_selection: false,
            dragging_gutter_anchor_line: None,
            dragging_find_input: false,
            dragging_replace_input: false,
            dragging_sidebar_input: false,
            drag_click_count: 1,
            drag_word_anchor: (0, 0),
            dragging_sidebar_edge: false,
            dragging_divider: None,
            hovered_divider: None,
            drag: None,
            dirty_frame: true,
        };
        app.apply_conventions();
        app.recompute_layout();
        app
    }

    /// Adapters report physical modifiers; fill the platform's primary modifier.
    fn resolve_modifiers(&self, mut event: InputEvent) -> InputEvent {
        match &mut event {
            InputEvent::KeyDown { mods, .. }
            | InputEvent::MouseDown { mods, .. }
            | InputEvent::MouseMove { mods, .. }
            | InputEvent::MouseUp { mods, .. }
            | InputEvent::Scroll { mods, .. }
            | InputEvent::ScrollLines { mods, .. } => *mods = self.conv.resolve_primary(*mods),
            _ => {}
        }
        event
    }

    /// Adopt the host's OS facts: shortcut matching and labels, ignore rules and menu wording
    /// all follow `Conventions::for_os(info.os)`.
    pub fn set_host_info(&mut self, info: HostInfo) {
        self.host_info = info;
        self.apply_conventions();
    }

    pub fn pref(&self, key: &str) -> Option<&str> {
        self.prefs.get(key)
    }

    fn pref_string(&self, key: &str) -> Option<String> {
        self.prefs.get(key).map(str::to_string)
    }

    /// Change a preference; it is written to disk in a batch shortly after (`next_wakeup_ms`).
    pub fn set_pref(&mut self, key: &str, value: &str) {
        debug_assert!(PREF_KEYS.contains(&key), "unregistered preference key {key}");
        self.prefs.set(key, value, self.now_ms);
    }

    /// Persist settings, stop accepting IPC, then ask the host to quit.
    fn request_quit(&mut self, host: &mut dyn PlatformHost) {
        self.flush_prefs();
        self.ipc = None;
        host.request_quit();
    }

    /// The menu bar for this OS, with shortcuts from the keymap (adapters with native menus
    /// draw it; clicks arrive as `InputEvent::Command`).
    pub fn menu(&self) -> Vec<editor_platform::menu::Menu> {
        menu::menu_bar(&self.keymap, &self.conv)
    }

    /// Close the window the way this OS does: hide and keep running, or quit.
    fn close_window(&mut self, host: &mut dyn PlatformHost) {
        if self.conv.keep_running_without_window {
            self.flush_prefs();
            host.hide_window();
        } else {
            self.request_quit(host);
        }
    }

    /// Receive CLI/agent commands from `inbox` (drained on every `Wake`).
    pub fn set_ipc_inbox(&mut self, inbox: Option<editor_platform::ipc::IpcInbox>) {
        self.ipc = inbox;
    }

    /// Execute queued IPC commands and answer each one before the next.
    fn drain_ipc(&mut self, rasterizer: &mut dyn GlyphRasterizer, host: &mut dyn PlatformHost) {
        while let Some(pending) = self.ipc.as_ref().and_then(|inbox| inbox.try_recv()) {
            let (reply, activate, should_quit) = self.execute_ipc(&pending.cmd, rasterizer, host);
            if activate {
                host.show_window();
            }
            pending.respond(reply);
            if should_quit {
                self.request_quit(host);
                return;
            }
        }
    }

    /// Write pending preference changes now (no-op without a state dir or changes).
    pub fn flush_prefs(&mut self) {
        if let Some(sd) = self.state_dir.clone().or_else(|| self.host_info.state_dir.clone()) {
            let _ = self.prefs.flush(self.fs.as_ref(), &sd, self.now_ms);
        }
    }

    /// Where to open the window: an explicit launch size, else the saved geometry kept on the
    /// current displays, else the default size.
    pub fn initial_placement(
        &self,
        displays: &[editor_platform::DisplayInfo],
    ) -> editor_platform::ResolvedWindowPlacement {
        let (saved, size) = match self.launch_size {
            Some(size) => (None, size),
            None => (
                self.prefs
                    .get(editor_platform::WINDOW_GEOMETRY_PREF_KEY)
                    .and_then(editor_platform::WindowGeometry::decode),
                editor_platform::DEFAULT_WINDOW_SIZE_PT,
            ),
        };
        editor_platform::resolve_window_placement(
            saved.as_ref(),
            displays,
            size,
            editor_platform::MIN_WINDOW_SIZE_PT,
        )
    }

    /// Settings from an earlier version, imported once when no prefs file exists yet.
    pub fn set_prefs_import(&mut self, import: Option<PrefsImport>) {
        self.prefs_import = import;
    }

    /// Attach OS services (git, updates, reveal, open-URL, main-loop wake).
    pub fn set_services(&mut self, services: Option<Arc<dyn Services>>) {
        self.services = services;
    }

    pub fn host_info(&self) -> &HostInfo {
        &self.host_info
    }

    pub fn conventions(&self) -> &Conventions {
        &self.conv
    }

    fn apply_conventions(&mut self) {
        self.conv = Conventions::for_os(self.host_info.os);
        self.keymap.set_conventions(self.conv);
        self.palette.labels = self.conv.shortcut_labels;
        self.pins_overlay.labels = self.conv.shortcut_labels;
        self.pins_overlay.pin_shortcut = self.keymap.label_for(AppCommand::TogglePin);
        self.ignore_rules = IgnoreRules::new(self.conv.ignore, self.host_info.home_dir.clone());
        self.palette.set_ignore_rules(self.ignore_rules.clone());
        self.mark_dirty();
    }

    /// Read `<state_dir>/prefs` (importing legacy settings on first run) and apply it.
    pub fn load_preferences(&mut self) {
        if let Some(sd) = self.host_info.state_dir.clone() {
            match Prefs::load(self.fs.as_ref(), &sd) {
                PrefsLoad::Loaded(p) => self.prefs = p,
                PrefsLoad::Missing => {
                    if let Some(import) = self.prefs_import.take() {
                        for (k, v) in import(PREF_KEYS) {
                            if PREF_KEYS.contains(&k.as_str()) {
                                self.prefs.set(&k, &v, self.now_ms);
                            }
                        }
                    }
                }
                PrefsLoad::Unreadable => {}
            }
        }
        if let Some(w) = self.pref_string("SidebarWidth").and_then(|s| s.parse::<f32>().ok()) {
            self.sidebar.set_width_pt(w);
        }
        if let Some(vis) = self.pref_string("SidebarVisible") {
            self.sidebar_user_visible = vis == "1" || vis == "true";
            self.sidebar.set_visible(self.sidebar_user_visible);
        }
        if let Some(side) = self.pref_string("SidebarSide").and_then(|s| SidebarSide::parse(&s)) {
            self.sidebar.set_side(side);
        }
        if let Some(max_tabs) = self
            .pref_string("MaxOpenTabs")
            .and_then(|s| s.parse::<usize>().ok())
        {
            self.max_open_tabs = max_tabs;
        }
        if let Some(ext_map) = self.pref_string("SyntaxExtMap") {
            self.syntax_ext_map = parse_str_map(&ext_map);
        }
        self.state_dir = self.host_info.state_dir.clone();
        if let Some(ref sd) = self.state_dir {
            self.draft_store = DraftStore::load(self.fs.as_ref(), sd);
        }
        if let Some(raw_sessions) = self.pref_string("FolderSessions") {
            self.session_store = SessionStore::decode(&raw_sessions);
            self.last_saved_sessions = Some(raw_sessions);
        }
        if self.sidebar.root().is_none() {
            let mut restored_folder = false;
            if let Some(raw_dir) = self.pref_string("LastFolder") {
                let dir = PathBuf::from(raw_dir.trim());
                if !dir.as_os_str().is_empty() {
                    if self.fs.stat(&dir).map(|s| s.is_dir).unwrap_or(false) {
                        let canonical = self.fs.canonicalize(&dir).unwrap_or(dir);
                        self.sidebar.set_root(self.fs.as_ref(), &canonical);
                        if self.is_initial_empty_untitled() {
                            self.restore_folder_session_internal(&canonical);
                        }
                        restored_folder = true;
                    } else if self.is_initial_empty_untitled() {
                        // Even if `LastFolder` was deleted while closed, recover any drafts from it!
                        let fallback = self.fs.canonicalize(&dir).unwrap_or(dir);
                        self.restore_folder_session_internal(&fallback);
                        restored_folder = !self.is_initial_empty_untitled();
                    }
                }
            }
            if !restored_folder && self.is_initial_empty_untitled() {
                // Restore standalone (no-folder) session & unsaved Untitled drafts if present.
                let standalone = PathBuf::new();
                if self.session_store.get(&standalone).is_some()
                    || !self.draft_store.untitled_for_scope(&standalone).is_empty()
                    || !self.draft_store.file_drafts_for_scope(&standalone).is_empty()
                {
                    self.restore_folder_session_internal(&standalone);
                }
            }
        }
        if let Some(sz) = self.pref_string("FontSize").and_then(|s| s.parse::<f32>().ok()) {
            let clamped = sz.clamp(8.0, 36.0);
            self.viewport.font_size_pt = clamped;
            for p in &mut self.other_panes {
                p.viewport.font_size_pt = clamped;
            }
        }
        if let Some(wrap) = self.pref_string("WordWrap") {
            self.default_word_wrap = wrap == "1" || wrap == "true";
        }
        if let Some(ext_pref) = self.pref_string("WordWrapByExt") {
            self.wrap_by_ext = parse_wrap_by_ext(&ext_pref);
        }
        if let Some(theme) = self.pref_string("Theme") {
            self.theme_pref = match theme.as_str() {
                "light" => ThemePreference::Light,
                "dark" => ThemePreference::Dark,
                _ => ThemePreference::System,
            };
        }
        if let Some(preset) = self
            .pref_string("SyntaxTheme")
            .or_else(|| self.pref_string("SyntaxStyle"))
            .and_then(|s| SyntaxThemePreset::parse(&s))
        {
            self.syntax_theme.preset = preset;
        }
        if let Some(ov) = self.pref_string("SyntaxLightOverrides") {
            self.syntax_theme.light_overrides = SyntaxThemeConfig::decode_overrides(&ov);
        }
        if let Some(ov) = self.pref_string("SyntaxDarkOverrides") {
            self.syntax_theme.dark_overrides = SyntaxThemeConfig::decode_overrides(&ov);
        }
        self.rebuild_syntax_palettes();
        if let Some(vim) = self.pref_string("VimMode") {
            self.vim.set_enabled(vim == "1" || vim == "true");
        }
        if let Some(ap) = self.pref_string("AutoPairs") {
            self.auto_pairs = ap == "1" || ap == "true";
        }
        if let Some(au) = self.pref_string("AutoCheckUpdates") {
            self.auto_check_updates = au == "1" || au == "true";
        }
        if let Some(ts) = self
            .pref_string("LastUpdateCheckEpoch")
            .and_then(|s| s.parse::<u64>().ok())
        {
            self.last_update_check_secs = ts;
        }
        self.sync_wrap_for_panes();
        if !self.syntax_ext_map.is_empty() {
            self.sync_languages_for_panes();
        }
        self.recompute_layout();
        self.mark_dirty();
    }

    pub fn save_preferences(&mut self, host: &mut dyn PlatformHost) {
        self.set_pref("SidebarWidth", &format!("{:.0}", self.sidebar.width_pt()));
        self.set_pref(
            "SidebarVisible",
            if self.sidebar_user_visible { "1" } else { "0" },
        );
        self.set_pref("SidebarSide", self.sidebar.side().as_str());
        self.set_pref("MaxOpenTabs", &self.max_open_tabs.to_string());
        self.persist_last_folder(host);
        self.set_pref("FolderSessions", &self.session_store.encode());
        self.set_pref("FontSize", &format!("{:.1}", self.viewport.font_size_pt));
        self.set_pref("WordWrap", if self.default_word_wrap { "1" } else { "0" });
        self.set_pref("WordWrapByExt", &format_wrap_by_ext(&self.wrap_by_ext));
        let t = match self.theme_pref {
            ThemePreference::System => "system",
            ThemePreference::Light => "light",
            ThemePreference::Dark => "dark",
        };
        self.set_pref("Theme", t);
        self.set_pref("SyntaxTheme", self.syntax_theme.preset.as_str());
        self.set_pref(
            "SyntaxLightOverrides",
            &SyntaxThemeConfig::encode_overrides(&self.syntax_theme.light_overrides),
        );
        self.set_pref(
            "SyntaxDarkOverrides",
            &SyntaxThemeConfig::encode_overrides(&self.syntax_theme.dark_overrides),
        );
        self.set_pref("SyntaxExtMap", &format_str_map(&self.syntax_ext_map));
        self.set_pref("VimMode", if self.vim.enabled { "1" } else { "0" });
        self.set_pref("AutoPairs", if self.auto_pairs { "1" } else { "0" });
        self.set_pref(
            "AutoCheckUpdates",
            if self.auto_check_updates { "1" } else { "0" },
        );
        if self.last_update_check_secs > 0 {
            self.set_pref(
                "LastUpdateCheckEpoch",
                &self.last_update_check_secs.to_string(),
            );
        }
    }

    /// Resolve effective word wrap for `path` (per-extension override -> global default).
    pub fn effective_word_wrap(&self, path: Option<&Path>) -> bool {
        if let Some(ext) = file_ext_key(path) {
            if let Some(&v) = self.wrap_by_ext.get(&ext) {
                return v;
            }
        }
        self.default_word_wrap
    }

    /// Set or clear a per-extension word wrap override (`Some(true/false)` or `None` to reset to default).
    pub fn set_word_wrap_for_ext(
        &mut self,
        ext: &str,
        enabled: Option<bool>,
        host: &mut dyn PlatformHost,
    ) {
        let key = ext.trim().trim_start_matches('.').to_ascii_lowercase();
        if key.is_empty() {
            return;
        }
        match enabled {
            Some(v) => {
                self.wrap_by_ext.insert(key, v);
            }
            None => {
                self.wrap_by_ext.remove(&key);
            }
        }
        self.sync_wrap_for_panes();
        self.save_preferences(host);
        self.mark_dirty();
        host.request_redraw();
    }

    fn sync_wrap_for_panes(&mut self) {
        let primary_wrap = self.effective_word_wrap(self.doc.path());
        if self.viewport.word_wrap != primary_wrap {
            self.viewport.word_wrap = primary_wrap;
            if primary_wrap {
                self.viewport.scroll_x_px = 0.0;
            }
        }
        for i in 0..self.other_panes.len() {
            let wrap = self.effective_word_wrap(self.other_panes[i].doc.path());
            let sec = &mut self.other_panes[i];
            if sec.viewport.word_wrap != wrap {
                sec.viewport.word_wrap = wrap;
                if wrap {
                    sec.viewport.scroll_x_px = 0.0;
                }
            }
        }
        self.sync_active_view_mode();
    }

    /// Active file's registered specialized view kind (`Some(FileViewKind::Markdown)` for `.md`).
    pub fn active_file_view_kind(&self) -> Option<FileViewKind> {
        FileViewKind::for_path(self.doc.path())
    }

    /// True when the active pane is rendering Markdown Live Preview.
    pub fn is_markdown_live_active(&self) -> bool {
        self.view_mode == ViewMode::Specialized
            && self.active_file_view_kind() == Some(FileViewKind::Markdown)
    }

    /// Quiet label shown on the active pane's toggle button (`"Source"` when in Live Preview,
    /// `"Preview"` when in Source), or `None` when the file has no specialized view.
    pub fn active_view_toggle_label(&self) -> Option<&'static str> {
        let kind = self.active_file_view_kind()?;
        Some(match self.view_mode {
            ViewMode::Specialized => "Source",
            ViewMode::Source => kind.specialized_label(),
        })
    }

    /// Reconcile active pane `view_mode` and lazy `specialized_view` with `self.doc.path()` and
    /// any explicit per-buffer preference stored in `WorkingSet`.
    fn sync_active_view_mode(&mut self) {
        if let Some(kind) = FileViewKind::for_path(self.doc.path()) {
            let explicit = self
                .working_set
                .get_meta(self.active_buf_id)
                .and_then(|m| m.view_mode);
            let mode = explicit.unwrap_or_else(|| kind.default_mode());
            self.view_mode = mode;
            if mode == ViewMode::Specialized {
                if self.specialized_view.as_ref().map(|v| v.kind()) != Some(kind) {
                    self.specialized_view = Some(SpecializedView::new(kind));
                }
            } else {
                self.specialized_view = None;
            }
        } else {
            self.view_mode = ViewMode::Source;
            self.specialized_view = None;
        }
    }

    /// Explicitly set the active pane's view mode (e.g. `Source` or `Specialized`).
    pub fn set_active_view_mode(&mut self, mode: ViewMode, host: &mut dyn PlatformHost) {
        let Some(kind) = self.active_file_view_kind() else {
            return;
        };
        if self.view_mode == mode {
            return;
        }
        self.view_mode = mode;
        if mode == ViewMode::Specialized {
            self.specialized_view = Some(SpecializedView::new(kind));
        } else {
            self.specialized_view = None;
        }
        if let Some(meta) = self.working_set.get_meta_mut(self.active_buf_id) {
            meta.view_mode = Some(mode);
        }
        // Keep `scroll_top_line` anchored across modes; clear sub-line offset to avoid mismatch.
        self.viewport.scroll_sub_y_px = 0.0;
        self.viewport.scroll_x_px = 0.0;
        self.preferred_x_px = None;
        self.mark_dirty();
        host.request_redraw();
    }

    /// Toggle between Source and the active file's specialized view (`⌥⌘E`).
    pub fn toggle_view_mode(&mut self, host: &mut dyn PlatformHost) {
        if self.active_file_view_kind().is_none() {
            self.set_notice("No specialized view for this file type", false);
            host.request_redraw();
            return;
        }
        let next = self.view_mode.toggle();
        self.set_active_view_mode(next, host);
    }

    /// Independently toggle a specific split pane between Source and its specialized view.
    fn toggle_pane_view_mode(&mut self, pane_id: PaneId, host: &mut dyn PlatformHost) {
        if pane_id == self.active_id {
            self.toggle_view_mode(host);
            return;
        }
        if let Some(sec) = self.other_panes.iter_mut().find(|p| p.id == pane_id) {
            if let Some(kind) = FileViewKind::for_path(sec.doc.path()) {
                let next = sec.view_mode.toggle();
                sec.view_mode = next;
                sec.specialized_view = if next == ViewMode::Specialized {
                    Some(SpecializedView::new(kind))
                } else {
                    None
                };
                sec.viewport.scroll_sub_y_px = 0.0;
                sec.viewport.scroll_x_px = 0.0;
                self.mark_dirty();
                host.request_redraw();
            }
        }
    }

    /// Ensure the active caret is visible in whichever view (`Source` or `MarkdownLiveView`) is active.
    fn ensure_active_caret_visible(&mut self, rasterizer: &mut dyn GlyphRasterizer) {
        self.ensure_active_offset_visible(self.caret, rasterizer);
    }

    fn ensure_active_offset_visible(&mut self, offset: u64, rasterizer: &mut dyn GlyphRasterizer) {
        let scale = self.framebuffer.scale;
        if self.is_markdown_live_active() {
            let rect = self.layout.viewport;
            let theme = self.active_theme();
            if let Some(SpecializedView::Markdown(ref mut md)) = self.specialized_view {
                md.ensure_caret_visible(
                    &mut self.doc,
                    &mut self.viewport,
                    rect,
                    scale,
                    self.anchor,
                    offset,
                    &self.extra_cursors,
                    &theme,
                    &mut self.atlas,
                    rasterizer,
                );
            }
        } else {
            let metrics = self.doc_metrics(rasterizer);
            self.viewport
                .ensure_caret_visible(&mut self.doc, offset, metrics, scale);
        }
    }

    /// Toggle a Markdown task checkbox (`- [ ]` <-> `- [x]`) on `line` as a single-byte undoable
    /// edit. The caret and scroll position stay put: clicking a box only flips the box.
    fn toggle_markdown_checkbox(&mut self, line: usize, host: &mut dyn PlatformHost) {
        let Some(text) = self.doc.line_content(line) else {
            return;
        };
        let Some((col_byte, next_byte)) = markdown_toggle_checkbox(&text) else {
            return;
        };
        let Some((ls, _, _)) = self.doc.line_byte_range(line) else {
            return;
        };
        let repl = if next_byte == b'x' { "x" } else { " " };
        let edit_off = ls + col_byte as u64;
        self.doc.break_undo_coalescing();
        if self.doc.edit(edit_off, 1, repl, self.now_ms, false).is_ok() {
            self.doc.break_undo_coalescing();
            self.after_document_mutated_in_place(host);
        }
    }

    /// Copy the body of the fenced code block opened at `open_line` (fences excluded).
    fn copy_markdown_code_block(
        &mut self,
        open_line: usize,
        host: &mut dyn PlatformHost,
    ) {
        let Some(body) = extract_code_block_body(&mut self.doc, open_line) else {
            return;
        };
        host.clipboard_set(&body);
        if let Some(SpecializedView::Markdown(ref mut md)) = self.specialized_view {
            md.mark_code_block_copied(open_line);
        }
        self.mark_dirty_rect(self.layout.viewport);
        host.request_redraw();
    }

    /// Apply a structural Markdown edit (table rows/columns/keys) as one undo step, landing the
    /// caret where the edit says.
    fn apply_markdown_edit(
        &mut self,
        edit: MdEdit,
        rasterizer: &mut dyn GlyphRasterizer,
        host: &mut dyn PlatformHost,
    ) {
        self.doc.break_undo_coalescing();
        if self
            .doc
            .edit(edit.start, edit.removed, &edit.text, self.now_ms, false)
            .is_ok()
        {
            self.doc.break_undo_coalescing();
            self.extra_cursors.clear();
            self.caret = edit.caret.min(self.doc.len_bytes());
            self.anchor = self.caret;
            self.preferred_x_px = None;
            self.after_document_mutated(rasterizer, host);
        }
    }

    /// Live Preview table navigation for a single caret: `Tab` / `Shift+Tab` move between cells
    /// and `Enter` moves down a row, growing or ending the table at its last row. Returns
    /// `false` when the caret is not in a rendered table row, so normal key handling runs.
    fn try_markdown_table_key(
        &mut self,
        key: MdTableKey,
        rasterizer: &mut dyn GlyphRasterizer,
        host: &mut dyn PlatformHost,
    ) -> bool {
        if !self.caret_in_rendered_table_row() {
            return false;
        }
        let (line, col) = self.doc.byte_to_line_col(self.caret);
        let Some(tbl) = detect_table_at(&mut self.doc, line) else {
            return false;
        };
        match table_key_action(&mut self.doc, &tbl, line, col, key) {
            MdTableAction::MoveTo(offset) => {
                self.caret = offset;
                self.anchor = offset;
                self.ensure_active_caret_visible(rasterizer);
                self.mark_dirty();
                host.request_redraw();
                true
            }
            MdTableAction::Edit(edit) => {
                self.apply_markdown_edit(edit, rasterizer, host);
                true
            }
            MdTableAction::Ignore => false,
        }
    }

    /// True when Live Preview is active and a lone caret (no selection) sits in a rendered table
    /// row — the separator row, shown raw while edited, does not count.
    fn caret_in_rendered_table_row(&mut self) -> bool {
        if !self.is_markdown_live_active() || !self.extra_cursors.is_empty() || self.anchor != self.caret {
            return false;
        }
        let (line, _) = self.doc.byte_to_line_col(self.caret);
        if !self.doc.line_content(line).is_some_and(|t| t.contains('|')) {
            return false;
        }
        detect_table_at(&mut self.doc, line).is_some_and(|t| line != t.sep_line)
    }

    /// `+ Row` / `+ Col` on the table starting at `start_line`: insert next to the caret's
    /// cell (the actions only show while the caret is in that table).
    fn markdown_table_insert(
        &mut self,
        start_line: usize,
        column: bool,
        rasterizer: &mut dyn GlyphRasterizer,
        host: &mut dyn PlatformHost,
    ) {
        let Some(tbl) = detect_table_at(&mut self.doc, start_line) else {
            return;
        };
        let (mut line, mut col) = self.doc.byte_to_line_col(self.caret);
        if !(tbl.start_line..=tbl.end_line).contains(&line) || line == tbl.sep_line {
            (line, col) = (tbl.end_line, 0);
        }
        let edit = if column {
            table_insert_column(&mut self.doc, &tbl, line, col)
        } else {
            let text = self.doc.line_content(line).unwrap_or_default();
            let cell = table_cell_index_at(&parse_table_cells(&text), col);
            table_insert_row(&mut self.doc, &tbl, line, cell)
        };
        if let Some(edit) = edit {
            self.apply_markdown_edit(edit, rasterizer, host);
        }
    }

    /// Follow a Markdown link (`⌘+Click`): open `http(s)://` in browser, or resolve relative file paths in editor.
    fn open_markdown_link(&mut self, url: &str, host: &mut dyn PlatformHost) {
        let trimmed = url.trim();
        if trimmed.is_empty() {
            return;
        }
        if is_safe_external_url(trimmed) {
            let result = match &self.services {
                Some(services) => services.open_url(trimmed),
                None => Err("Opening links is unavailable here".to_string()),
            };
            if let Err(err) = result {
                self.set_notice(err, true);
                host.request_redraw();
            }
            return;
        }
        // Reject other URI schemes (e.g. `file://`, `javascript:`) for safety.
        if trimmed.contains("://") || trimmed.starts_with("javascript:") || trimmed.starts_with("mailto:") {
            self.set_notice("Unsupported link scheme", true);
            host.request_redraw();
            return;
        }
        let path_part = trimmed.split('#').next().unwrap_or("").trim();
        if path_part.is_empty() {
            return;
        }
        let base_dir = self
            .doc
            .path()
            .and_then(|p| p.parent())
            .map(Path::to_path_buf)
            .or_else(|| self.sidebar.root().map(Path::to_path_buf));
        let candidate = if Path::new(path_part).is_absolute() {
            PathBuf::from(path_part)
        } else if let Some(dir) = base_dir {
            dir.join(path_part)
        } else {
            PathBuf::from(path_part)
        };
        if self.fs.stat(&candidate).is_ok() {
            let _ = self.open_file_with_mode(&candidate, OpenMode::Keep, host);
        } else {
            self.set_notice(format!("Linked file not found: {path_part}"), true);
            host.request_redraw();
        }
    }

    #[inline]
    pub fn active_is_dark(&self) -> bool {
        match self.theme_pref {
            ThemePreference::System => matches!(self.system_theme, SystemTheme::Dark),
            ThemePreference::Light => false,
            ThemePreference::Dark => true,
        }
    }

    #[inline]
    pub fn active_theme(&self) -> Theme {
        if self.active_is_dark() {
            Theme::dark().with_syntax_palette(self.resolved_dark_syntax)
        } else {
            Theme::light().with_syntax_palette(self.resolved_light_syntax)
        }
    }

    pub fn rebuild_syntax_palettes(&mut self) {
        self.resolved_light_syntax = self.syntax_theme.resolve(false);
        self.resolved_dark_syntax = self.syntax_theme.resolve(true);
    }

    pub fn set_syntax_preset_headless(&mut self, preset: SyntaxThemePreset) {
        self.syntax_theme.preset = preset;
        self.rebuild_syntax_palettes();
        self.mark_dirty();
    }

    pub fn set_theme_preference(&mut self, pref: ThemePreference) {
        self.theme_pref = pref;
        self.mark_dirty();
    }

    fn apply_language_override(&self, doc: &mut Document) {
        if self.syntax_ext_map.is_empty() {
            return;
        }
        if let Some(p) = doc.path().map(Path::to_path_buf) {
            let lang = Language::from_path_with_overrides(Some(p.as_path()), &self.syntax_ext_map);
            doc.set_language(lang);
        }
    }

    fn apply_language_override_to_active(&mut self) {
        if self.syntax_ext_map.is_empty() {
            return;
        }
        if let Some(p) = self.doc.path().map(Path::to_path_buf) {
            let lang = Language::from_path_with_overrides(Some(p.as_path()), &self.syntax_ext_map);
            self.doc.set_language(lang);
        }
    }

    fn sync_languages_for_panes(&mut self) {
        if let Some(p) = self.doc.path().map(Path::to_path_buf) {
            let lang = Language::from_path_with_overrides(Some(p.as_path()), &self.syntax_ext_map);
            self.doc.set_language(lang);
        }
        for pane in &mut self.other_panes {
            if let Some(p) = pane.doc.path().map(Path::to_path_buf) {
                let lang = Language::from_path_with_overrides(Some(p.as_path()), &self.syntax_ext_map);
                pane.doc.set_language(lang);
            }
        }
    }

    pub fn set_syntax_style(
        &mut self,
        style: SyntaxStylePreference,
        host: &mut dyn PlatformHost,
    ) {
        self.syntax_theme.preset = style;
        self.rebuild_syntax_palettes();
        self.save_preferences(host);
        self.set_notice(
            match style {
                SyntaxThemePreset::Editorial => "Syntax theme: Editorial",
                SyntaxThemePreset::Monochrome => "Syntax theme: Monochrome",
                SyntaxThemePreset::Studio => "Syntax theme: Studio",
                SyntaxThemePreset::Warm => "Syntax theme: Warm",
            },
            false,
        );
        self.mark_dirty();
        host.request_redraw();
    }

    pub fn set_syntax_token_override(
        &mut self,
        mode: &str,
        token_name: &str,
        color_spec: &str,
        style_spec: &str,
        host: &mut dyn PlatformHost,
    ) -> Result<(), String> {
        let kind = TokenKind::parse(token_name).ok_or_else(|| {
            format!("unknown syntax token `{token_name}` (run `editor syntax theme` to see all 19 tokens)")
        })?;
        let apply_targets: [bool; 2] = match mode.trim().to_ascii_lowercase().as_str() {
            "" | "active" => [!self.active_is_dark(), self.active_is_dark()],
            "light" => [true, false],
            "dark" => [false, true],
            "both" | "all" => [true, true],
            other => {
                return Err(format!(
                    "invalid mode `{other}` (use active|light|dark|both)"
                ));
            }
        };

        let reset = color_spec.eq_ignore_ascii_case("reset")
            || color_spec.eq_ignore_ascii_case("default");
        let parsed_color = if reset
            || color_spec.is_empty()
            || color_spec == "-"
            || color_spec.eq_ignore_ascii_case("keep")
        {
            None
        } else {
            Some(Color::parse_hex(color_spec).ok_or_else(|| {
                format!("invalid hex colour `{color_spec}` (expected #RRGGBB)")
            })?)
        };
        let parsed_font = if style_spec.is_empty()
            || style_spec == "-"
            || style_spec.eq_ignore_ascii_case("keep")
        {
            None
        } else {
            Some(parse_mono_style(style_spec).ok_or_else(|| {
                format!("invalid font style `{style_spec}` (use normal|bold|italic)")
            })?)
        };

        if !reset && parsed_color.is_none() && parsed_font.is_none() {
            return Err("provide a #RRGGBB colour, font style, or `reset`".to_string());
        }

        for (is_dark, enabled) in [(false, apply_targets[0]), (true, apply_targets[1])] {
            if !enabled {
                continue;
            }
            let map = if is_dark {
                &mut self.syntax_theme.dark_overrides
            } else {
                &mut self.syntax_theme.light_overrides
            };
            if reset {
                map.remove(&kind);
            } else {
                let entry = map.entry(kind).or_insert(TokenOverride::default());
                if let Some(c) = parsed_color {
                    entry.color = Some(c);
                }
                if let Some(f) = parsed_font {
                    entry.font = Some(f);
                }
            }
        }
        self.rebuild_syntax_palettes();
        self.save_preferences(host);
        self.set_notice(format!("Updated syntax token `{}`", kind.as_str()), false);
        self.mark_dirty();
        host.request_redraw();
        Ok(())
    }

    pub fn reset_syntax_overrides(&mut self, mode: &str, host: &mut dyn PlatformHost) -> Result<(), String> {
        match mode.trim().to_ascii_lowercase().as_str() {
            "" | "all" | "both" => {
                self.syntax_theme.light_overrides.clear();
                self.syntax_theme.dark_overrides.clear();
            }
            "light" => self.syntax_theme.light_overrides.clear(),
            "dark" => self.syntax_theme.dark_overrides.clear(),
            "active" => {
                if self.active_is_dark() {
                    self.syntax_theme.dark_overrides.clear();
                } else {
                    self.syntax_theme.light_overrides.clear();
                }
            }
            other => {
                return Err(format!(
                    "invalid reset mode `{other}` (use all|light|dark|active)"
                ));
            }
        }
        self.rebuild_syntax_palettes();
        self.save_preferences(host);
        self.set_notice("Reset custom syntax colours", false);
        self.mark_dirty();
        host.request_redraw();
        Ok(())
    }

    pub fn apply_syntax_theme_json(
        &mut self,
        json: &str,
        host: &mut dyn PlatformHost,
    ) -> Result<(), String> {
        let mut next = self.syntax_theme.clone();
        next.apply_json(json)?;
        self.syntax_theme = next;
        self.rebuild_syntax_palettes();
        self.save_preferences(host);
        self.set_notice(
            format!("Applied syntax theme ({})", self.syntax_theme.preset.as_str()),
            false,
        );
        self.mark_dirty();
        host.request_redraw();
        Ok(())
    }

    pub fn syntax_theme_json(&self) -> String {
        self.syntax_theme.to_json(self.active_is_dark())
    }

    pub fn set_active_language(
        &mut self,
        id_or_alias: &str,
        host: &mut dyn PlatformHost,
    ) -> Result<Language, String> {
        let lang = Language::from_id(id_or_alias).ok_or_else(|| {
            format!("unknown language `{id_or_alias}` (run `editor syntax list` to see available plugins)")
        })?;
        self.doc.set_language(lang);
        self.set_notice(format!("Language: {}", lang.display_name()), false);
        self.mark_dirty();
        host.request_redraw();
        Ok(lang)
    }

    pub fn set_syntax_ext_map(
        &mut self,
        ext: &str,
        lang_spec: Option<&str>,
        host: &mut dyn PlatformHost,
    ) -> Result<(), String> {
        let key = ext.trim().trim_start_matches('.').to_ascii_lowercase();
        if key.is_empty() {
            return Err("extension cannot be empty".to_string());
        }
        match lang_spec {
            Some(spec) => {
                let lang = Language::from_id(spec).ok_or_else(|| {
                    format!("unknown language `{spec}` (run `editor syntax list` to see available plugins)")
                })?;
                self.syntax_ext_map.insert(key.clone(), lang.id().to_string());
                self.set_notice(format!("Mapped .{key} to {}", lang.display_name()), false);
            }
            None => {
                self.syntax_ext_map.remove(&key);
                self.set_notice(format!("Reset .{key} language mapping"), false);
            }
        }
        self.sync_languages_for_panes();
        self.save_preferences(host);
        self.mark_dirty();
        host.request_redraw();
        Ok(())
    }

    pub fn languages_json() -> String {
        let reg = LanguageRegistry::global();
        let mut out = String::from("{\"languages\":[");
        for (i, lang) in reg.all().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let m = lang.meta();
            out.push_str("{\"id\":");
            out.push_str(&json_quote(m.id));
            out.push_str(",\"name\":");
            out.push_str(&json_quote(m.name));
            out.push_str(",\"extensions\":[");
            for (j, ext) in m.extensions.iter().enumerate() {
                if j > 0 {
                    out.push(',');
                }
                out.push_str(&json_quote(ext));
            }
            out.push_str("],\"aliases\":[");
            for (j, alias) in m.aliases.iter().enumerate() {
                if j > 0 {
                    out.push(',');
                }
                out.push_str(&json_quote(alias));
            }
            out.push_str("],\"line_comment\":");
            match m.line_comment {
                Some(lc) => out.push_str(&json_quote(lc)),
                None => out.push_str("null"),
            }
            out.push_str(",\"default_word_wrap\":");
            out.push_str(if m.default_word_wrap { "true" } else { "false" });
            out.push('}');
        }
        out.push_str("]}");
        out
    }

    /// Watch the open folder and, when it lies outside it, the repository's `.git` directory;
    /// nothing while the window is hidden. The host is only called when the set changes.
    pub fn sync_fs_watch(&mut self, host: &mut dyn PlatformHost) {
        let mut roots: Vec<PathBuf> = Vec::new();
        if self.window_visible {
            let root = self.sidebar.root().map(Path::to_path_buf);
            let git_dir = self
                .active_git_repo
                .as_ref()
                .or(self.sidebar_git_repo.as_ref())
                .map(|r| r.git_dir.clone());
            if let Some(gd) = git_dir {
                if !root.as_deref().is_some_and(|r| gd.starts_with(r)) {
                    roots.push(gd);
                }
            }
            if let Some(r) = root {
                roots.insert(0, r);
            }
        }
        if roots != self.watched_roots {
            host.watch(&roots, &self.ignore_rules);
            self.watched_roots = roots;
        }
    }

    fn persist_last_folder(&mut self, host: &mut dyn PlatformHost) {
        if let Some(root) = self.sidebar.root().map(Path::to_path_buf) {
            self.set_pref("LastFolder", &root.to_string_lossy());
        }
        self.sync_fs_watch(host);
    }

    fn remember_evicted_view(&mut self, path: PathBuf, view: SavedViewPos) {
        if view.is_default() {
            return;
        }
        self.evicted_views.retain(|(p, _)| p != &path);
        self.evicted_views.insert(0, (path, view));
        if self.evicted_views.len() > MAX_EVICTED_VIEWS_RAM {
            self.evicted_views.truncate(MAX_EVICTED_VIEWS_RAM);
        }
    }

    fn take_evicted_view(&mut self, path: &Path) -> Option<SavedViewPos> {
        let pos = self.evicted_views.iter().position(|(p, _)| p == path)?;
        Some(self.evicted_views.remove(pos).1)
    }

    fn forget_evicted_view(&mut self, path: &Path) {
        self.evicted_views.retain(|(p, _)| p != path);
    }

    fn forget_evicted_views_under(&mut self, path: &Path, is_dir: bool) {
        self.evicted_views.retain(|(p, _)| {
            if is_dir {
                !p.starts_with(path)
            } else {
                p != path
            }
        });
    }

    fn capture_view_pos(
        doc: &mut Document,
        caret: u64,
        anchor: u64,
        scroll_top_line: usize,
        scroll_sub_y_px: f32,
        scroll_x_px: f32,
    ) -> SavedViewPos {
        let (line, col) = doc.byte_to_line_col(caret);
        let (anchor_line, anchor_col) = doc.byte_to_line_col(anchor);
        SavedViewPos::from_pixels(
            line,
            col,
            anchor_line,
            anchor_col,
            scroll_top_line,
            scroll_sub_y_px,
            scroll_x_px,
        )
    }

    fn apply_view_pos(
        doc: &mut Document,
        caret: &mut u64,
        anchor: &mut u64,
        scroll_top_line: &mut usize,
        scroll_sub_y_px: &mut f32,
        scroll_x_px: &mut f32,
        pos: SavedViewPos,
    ) {
        let max_needed = pos.line.max(pos.anchor_line).max(pos.scroll_top_line);
        doc.tree_mut().ensure_indexed_for_line(max_needed + 32);
        let last_line = doc.editable_line_count().saturating_sub(1);

        let resolve_lc = |d: &mut Document, raw_line: usize, raw_col: usize| -> u64 {
            let l = raw_line.min(last_line);
            let Some((ls, le, _)) = d.line_byte_range(l) else {
                return 0;
            };
            let line_len = (le - ls) as usize;
            let clamped = raw_col.min(line_len);
            if clamped == 0 || clamped == line_len {
                return ls + clamped as u64;
            }
            let content = d.line_content(l).unwrap_or_default();
            let mut safe = clamped.min(content.len());
            while safe > 0 && !content.is_char_boundary(safe) {
                safe -= 1;
            }
            ls + safe as u64
        };

        *caret = resolve_lc(doc, pos.line, pos.col);
        *anchor = resolve_lc(doc, pos.anchor_line, pos.anchor_col);
        *scroll_top_line = pos.scroll_top_line.min(last_line);
        *scroll_sub_y_px = pos.scroll_sub_y_px();
        *scroll_x_px = pos.scroll_x_px();
    }

    fn capture_view_for_buf_id(&mut self, id: BufferId) -> SavedViewPos {
        if id == self.active_buf_id {
            Self::capture_view_pos(
                &mut self.doc,
                self.caret,
                self.anchor,
                self.viewport.scroll_top_line,
                self.viewport.scroll_sub_y_px,
                self.viewport.scroll_x_px,
            )
        } else if let Some(pane) = self.other_panes.iter_mut().find(|p| p.buf_id == id) {
            Self::capture_view_pos(
                &mut pane.doc,
                pane.caret,
                pane.anchor,
                pane.viewport.scroll_top_line,
                pane.viewport.scroll_sub_y_px,
                pane.viewport.scroll_x_px,
            )
        } else if let Some(parked) = self.working_set.parked_mut(id) {
            Self::capture_view_pos(
                &mut parked.doc,
                parked.caret,
                parked.anchor,
                parked.scroll_top_line,
                parked.scroll_sub_y_px,
                parked.scroll_x_px,
            )
        } else {
            SavedViewPos::default()
        }
    }

    fn saved_tab_for_id(&mut self, id: BufferId) -> Option<SavedTab> {
        let target = self.buffer_ref_for_id(id)?;
        let view = self.capture_view_for_buf_id(id);
        Some(SavedTab { target, view })
    }

    fn current_scope_folder(&self) -> PathBuf {
        self.sidebar.root().map(Path::to_path_buf).unwrap_or_default()
    }

    fn buffer_ref_for_id(&self, id: BufferId) -> Option<SavedBufferRef> {
        let meta = self.working_set.get_meta(id)?;
        if let Some(ref p) = meta.path {
            Some(SavedBufferRef::File(p.clone()))
        } else {
            meta.draft_id.map(SavedBufferRef::Draft)
        }
    }

    /// Declarative, idempotent Hot Exit backup sync:
    /// Makes `state_dir/backups/` match the current truth of `is_dirty()` for the active scope
    /// (writing immutable `d<id>_r<rev>.buf` files only when `doc.generation()` changed, committing
    /// `index.tsv` atomically, and orphan-GCing superseded `.buf` files).
    fn sync_backups_now(&mut self) -> Result<BackupSyncOutcome, String> {
        if let Some(sd) = self.host_info.state_dir.clone() {
            if self.state_dir.as_deref() != Some(sd.as_path()) {
                self.state_dir = Some(sd.clone());
                self.draft_store = DraftStore::load(self.fs.as_ref(), &sd);
            }
        }
        let Some(state_dir) = self.state_dir.clone() else {
            return Ok(if self.any_buffer_dirty() {
                BackupSyncOutcome::Unavailable
            } else {
                BackupSyncOutcome::AllBackedUp
            });
        };

        if !self.draft_store.loaded_ok {
            return Ok(if self.any_buffer_dirty() {
                BackupSyncOutcome::Unavailable
            } else {
                BackupSyncOutcome::AllBackedUp
            });
        }

        self.sync_active_buffer_meta();
        let scope = self.current_scope_folder();

        // Collect all live buffers across active pane, secondary panes, and parked pool
        // (deduplicated by `BufferId`, preferring dirty / highest-generation copy).
        #[derive(Clone, Copy)]
        enum LiveDocSource {
            Active,
            OtherPane(usize),
            Parked(BufferId),
        }

        struct LiveBufInfo {
            buf_id: BufferId,
            source: LiveDocSource,
            path: Option<PathBuf>,
            dirty: bool,
            len_bytes: u64,
            generation: u64,
            base_rev: editor_platform::FileRev,
            bom: bool,
            eol: editor_core::Eol,
            lang_override: Option<String>,
            view: SavedViewPos,
        }

        let mut all_ids: Vec<BufferId> = Vec::with_capacity(1 + self.other_panes.len());
        all_ids.push(self.active_buf_id);
        for pane in &self.other_panes {
            if !all_ids.contains(&pane.buf_id) {
                all_ids.push(pane.buf_id);
            }
        }
        for pid in self.working_set.parked_ids() {
            if !all_ids.contains(&pid) {
                all_ids.push(pid);
            }
        }

        let mut live: Vec<LiveBufInfo> = Vec::with_capacity(all_ids.len());
        for buf_id in all_ids {
            // Always pick the dirty / highest-generation copy across active, split panes, and
            // parked storage so a clean split pane never shadows unsaved edits in a sibling pane!
            let mut best: Option<(LiveDocSource, (bool, u64))> = None;
            let consider = |best: &mut Option<(LiveDocSource, (bool, u64))>,
                            src: LiveDocSource,
                            doc: &Document| {
                let key = (doc.is_dirty(), doc.generation());
                if best.is_none_or(|(_, prev)| key > prev) {
                    *best = Some((src, key));
                }
            };
            if buf_id == self.active_buf_id {
                consider(&mut best, LiveDocSource::Active, &self.doc);
            }
            for (idx, pane) in self.other_panes.iter().enumerate() {
                if pane.buf_id == buf_id {
                    consider(&mut best, LiveDocSource::OtherPane(idx), &pane.doc);
                }
            }
            if let Some(parked) = self.working_set.parked_ref(buf_id) {
                consider(&mut best, LiveDocSource::Parked(buf_id), &parked.doc);
            }
            let Some((source, _)) = best else {
                continue;
            };

            let info = match source {
                LiveDocSource::Active => {
                    let v = Self::capture_view_pos(
                        &mut self.doc,
                        self.caret,
                        self.anchor,
                        self.viewport.scroll_top_line,
                        self.viewport.scroll_sub_y_px,
                        self.viewport.scroll_x_px,
                    );
                    let path = self.doc.path().map(Path::to_path_buf);
                    let default_lang =
                        Language::from_path_with_overrides(path.as_deref(), &self.syntax_ext_map);
                    let lang_ov = (self.doc.language() != default_lang)
                        .then(|| self.doc.language().id().to_string());
                    LiveBufInfo {
                        buf_id,
                        source,
                        path,
                        dirty: self.doc.is_dirty(),
                        len_bytes: self.doc.len_bytes(),
                        generation: self.doc.generation(),
                        base_rev: self.doc.rev(),
                        bom: self.doc.has_bom(),
                        eol: self.doc.eol(),
                        lang_override: lang_ov,
                        view: v,
                    }
                }
                LiveDocSource::OtherPane(idx) => {
                    let pane = &mut self.other_panes[idx];
                    let v = Self::capture_view_pos(
                        &mut pane.doc,
                        pane.caret,
                        pane.anchor,
                        pane.viewport.scroll_top_line,
                        pane.viewport.scroll_sub_y_px,
                        pane.viewport.scroll_x_px,
                    );
                    let path = pane.doc.path().map(Path::to_path_buf);
                    let default_lang =
                        Language::from_path_with_overrides(path.as_deref(), &self.syntax_ext_map);
                    let lang_ov = (pane.doc.language() != default_lang)
                        .then(|| pane.doc.language().id().to_string());
                    LiveBufInfo {
                        buf_id,
                        source,
                        path,
                        dirty: pane.doc.is_dirty(),
                        len_bytes: pane.doc.len_bytes(),
                        generation: pane.doc.generation(),
                        base_rev: pane.doc.rev(),
                        bom: pane.doc.has_bom(),
                        eol: pane.doc.eol(),
                        lang_override: lang_ov,
                        view: v,
                    }
                }
                LiveDocSource::Parked(pid) => {
                    let Some(parked) = self.working_set.parked_mut(pid) else {
                        continue;
                    };
                    let v = Self::capture_view_pos(
                        &mut parked.doc,
                        parked.caret,
                        parked.anchor,
                        parked.scroll_top_line,
                        parked.scroll_sub_y_px,
                        parked.scroll_x_px,
                    );
                    let path = parked.doc.path().map(Path::to_path_buf);
                    let default_lang =
                        Language::from_path_with_overrides(path.as_deref(), &self.syntax_ext_map);
                    let lang_ov = (parked.doc.language() != default_lang)
                        .then(|| parked.doc.language().id().to_string());
                    LiveBufInfo {
                        buf_id,
                        source,
                        path,
                        dirty: parked.doc.is_dirty(),
                        len_bytes: parked.doc.len_bytes(),
                        generation: parked.doc.generation(),
                        base_rev: parked.doc.rev(),
                        bom: parked.doc.has_bom(),
                        eol: parked.doc.eol(),
                        lang_override: lang_ov,
                        view: v,
                    }
                }
            };
            live.push(info);
        }

        let mut clean_paths: Vec<PathBuf> = Vec::new();
        let mut live_dirty_ids: Vec<u64> = Vec::new();
        let mut has_oversized = false;
        let mut manifest_changed = false;

        // Track existing total backup bytes from other folders so we respect MAX_TOTAL_BACKUP_BYTES.
        let mut total_bytes: u64 = self
            .draft_store
            .records
            .iter()
            .filter(|r| {
                r.scope_folder != scope
                    && !live.iter().any(|l| l.path.is_some() && l.path == r.original_path)
            })
            .map(|r| r.byte_len as u64)
            .sum();

        for info in &live {
            // Never back up clean buffers or empty 0-byte Untitled buffers.
            let is_backup_dirty = info.dirty && (info.path.is_some() || info.len_bytes > 0);
            if !is_backup_dirty {
                if let Some(ref p) = info.path {
                    clean_paths.push(p.clone());
                }
                if let Some(old_id) = self.working_set.get_meta(info.buf_id).and_then(|m| m.draft_id) {
                    self.working_set.set_draft_state(info.buf_id, None, 0);
                    let before = self.draft_store.records.len();
                    self.draft_store.records.retain(|r| r.id != old_id);
                    if self.draft_store.records.len() != before {
                        manifest_changed = true;
                    }
                }
                continue;
            }

            if info.len_bytes > MAX_BACKUP_BYTES
                || total_bytes.saturating_add(info.len_bytes) > MAX_TOTAL_BACKUP_BYTES
            {
                has_oversized = true;
                continue;
            }
            total_bytes = total_bytes.saturating_add(info.len_bytes);

            let meta_snap = self.working_set.get_meta(info.buf_id).cloned();
            let existing_id = meta_snap
                .as_ref()
                .and_then(|m| m.draft_id)
                .or_else(|| {
                    info.path
                        .as_deref()
                        .and_then(|p| self.draft_store.find_by_path(p).map(|r| r.id))
                });
            let draft_id = match existing_id {
                Some(id) => id,
                None => self.draft_store.alloc_id(),
            };
            live_dirty_ids.push(draft_id);

            let prev_rec = self.draft_store.find_by_id(draft_id).cloned();
            let last_backed_gen = meta_snap.as_ref().map_or(0, |m| m.last_backed_up_gen);
            let needs_content_write = prev_rec.is_none() || info.generation != last_backed_gen;

            let (rev, byte_len, sha256) = if needs_content_write {
                let next_rev = prev_rec.as_ref().map_or(1, |r| r.rev + 1);
                let mut bytes = Vec::with_capacity(info.len_bytes as usize);
                match info.source {
                    LiveDocSource::Active => {
                        self.doc
                            .tree_mut()
                            .read_range(0, info.len_bytes as usize, &mut bytes);
                    }
                    LiveDocSource::OtherPane(idx) => {
                        self.other_panes[idx]
                            .doc
                            .tree_mut()
                            .read_range(0, info.len_bytes as usize, &mut bytes);
                    }
                    LiveDocSource::Parked(pid) => {
                        if let Some(parked) = self.working_set.parked_mut(pid) {
                            parked
                                .doc
                                .tree_mut()
                                .read_range(0, info.len_bytes as usize, &mut bytes);
                        }
                    }
                }
                let (blen, hash) = DraftStore::write_draft_bytes(
                    self.fs.as_ref(),
                    &state_dir,
                    draft_id,
                    next_rev,
                    &bytes,
                )?;
                self.working_set
                    .set_draft_state(info.buf_id, Some(draft_id), info.generation);
                manifest_changed = true;
                (next_rev, blen, hash)
            } else {
                let r = prev_rec.as_ref().unwrap();
                self.working_set
                    .set_draft_state(info.buf_id, Some(draft_id), info.generation);
                (r.rev, r.byte_len, r.sha256.clone())
            };

            let new_rec = DraftRecord {
                id: draft_id,
                rev,
                scope_folder: scope.clone(),
                original_path: info.path.clone(),
                base_rev: info.base_rev,
                bom: info.bom,
                eol: info.eol,
                lang_override: info.lang_override.clone(),
                view: info.view,
                byte_len,
                sha256,
            };
            if prev_rec.as_ref() != Some(&new_rec) {
                self.draft_store.records.retain(|r| {
                    r.id != draft_id
                        && !(info.path.is_some() && r.original_path == info.path)
                });
                self.draft_store.records.push(new_rec);
                manifest_changed = true;
            }
        }

        // Remove drafts for files that are now clean, explicitly discarded drafts, or Untitled
        // drafts in the current scope that are no longer open.
        let before_len = self.draft_store.records.len();
        self.draft_store.records.retain(|r| {
            if self.discarded_draft_ids.contains(&r.id) {
                return false;
            }
            if let Some(ref p) = r.original_path {
                if clean_paths.contains(p) || self.discarded_draft_paths.contains(p) {
                    return false;
                }
                true
            } else {
                r.scope_folder != scope || live_dirty_ids.contains(&r.id)
            }
        });
        self.discarded_draft_ids.clear();
        self.discarded_draft_paths.clear();
        if self.draft_store.records.len() != before_len {
            manifest_changed = true;
        }

        if manifest_changed {
            self.draft_store
                .commit_and_gc(self.fs.as_ref(), &state_dir)?;
        }

        // Persist changed bounded `.undo` snapshots for open edited buffers (clean & dirty).
        self.sync_live_undo_files(&state_dir);

        Ok(if has_oversized {
            BackupSyncOutcome::HasOversizedDirty
        } else {
            BackupSyncOutcome::AllBackedUp
        })
    }

    fn undo_sig_for_doc(doc: &Document, draft_rec: Option<&DraftRecord>) -> (u64, bool, u64) {
        if doc.undo_stack().is_empty() {
            return (0, false, 0);
        }
        let urev = doc.undo_stack().current_rev();
        if let Some(rec) = draft_rec {
            (urev, true, rec.rev)
        } else {
            let r = doc.rev();
            (urev, false, r.mtime_ns ^ r.size.rotate_left(17) ^ doc.len_bytes())
        }
    }

    fn sync_live_undo_files(&mut self, state_dir: &Path) {
        let mut seen: Vec<BufferId> = Vec::new();
        let mut ids: Vec<BufferId> = Vec::with_capacity(1 + self.other_panes.len());
        ids.push(self.active_buf_id);
        seen.push(self.active_buf_id);
        for p in &self.other_panes {
            if !seen.contains(&p.buf_id) {
                seen.push(p.buf_id);
                ids.push(p.buf_id);
            }
        }
        for pid in self.working_set.parked_ids() {
            if !seen.contains(&pid) {
                seen.push(pid);
                ids.push(pid);
            }
        }

        #[derive(Clone, Copy)]
        enum UndoDocSource {
            Active,
            OtherPane(usize),
            Parked(BufferId),
        }

        for buf_id in ids {
            let meta_snap = self.working_set.get_meta(buf_id).cloned();
            let prev_sig = meta_snap
                .as_ref()
                .map_or((0, false, 0), |m| m.last_persisted_undo_sig);
            let draft_rec = meta_snap
                .as_ref()
                .and_then(|m| m.draft_id)
                .and_then(|did| self.draft_store.find_by_id(did))
                .cloned();

            let mut best: Option<(UndoDocSource, (bool, bool, u64, u64))> = None;
            let consider = |best: &mut Option<(UndoDocSource, (bool, bool, u64, u64))>,
                            src: UndoDocSource,
                            doc: &Document| {
                let key = (
                    doc.is_dirty(),
                    !doc.undo_stack().is_empty(),
                    doc.undo_stack().current_rev(),
                    doc.generation(),
                );
                if best.is_none_or(|(_, prev)| key > prev) {
                    *best = Some((src, key));
                }
            };
            if buf_id == self.active_buf_id {
                consider(&mut best, UndoDocSource::Active, &self.doc);
            }
            for (idx, p) in self.other_panes.iter().enumerate() {
                if p.buf_id == buf_id {
                    consider(&mut best, UndoDocSource::OtherPane(idx), &p.doc);
                }
            }
            if let Some(parked) = self.working_set.parked_ref(buf_id) {
                consider(&mut best, UndoDocSource::Parked(buf_id), &parked.doc);
            }
            let Some((source, _)) = best else {
                continue;
            };

            let (doc_empty_undo, cur_sig, path_opt, is_valid_disk, doc_rev, doc_len) =
                match source {
                    UndoDocSource::Active => {
                        let sig = Self::undo_sig_for_doc(&self.doc, draft_rec.as_ref());
                        (
                            self.doc.undo_stack().is_empty(),
                            sig,
                            self.doc.path().map(Path::to_path_buf),
                            self.doc.rev() != editor_platform::FileRev::default(),
                            self.doc.rev(),
                            self.doc.len_bytes(),
                        )
                    }
                    UndoDocSource::OtherPane(idx) => {
                        let pane = &self.other_panes[idx];
                        let sig = Self::undo_sig_for_doc(&pane.doc, draft_rec.as_ref());
                        (
                            pane.doc.undo_stack().is_empty(),
                            sig,
                            pane.doc.path().map(Path::to_path_buf),
                            pane.doc.rev() != editor_platform::FileRev::default(),
                            pane.doc.rev(),
                            pane.doc.len_bytes(),
                        )
                    }
                    UndoDocSource::Parked(pid) => {
                        let Some(parked) = self.working_set.parked_ref(pid) else {
                            continue;
                        };
                        let sig = Self::undo_sig_for_doc(&parked.doc, draft_rec.as_ref());
                        (
                            parked.doc.undo_stack().is_empty(),
                            sig,
                            parked.doc.path().map(Path::to_path_buf),
                            parked.doc.rev() != editor_platform::FileRev::default(),
                            parked.doc.rev(),
                            parked.doc.len_bytes(),
                        )
                    }
                };

            if doc_empty_undo {
                if prev_sig != (0, false, 0) {
                    self.working_set.set_undo_sig(buf_id, (0, false, 0));
                }
                continue;
            }
            if cur_sig == prev_sig {
                continue;
            }

            let key = if let Some(ref p) = path_opt {
                UndoStore::key_for_path(p)
            } else if let Some(ref rec) = draft_rec {
                UndoStore::key_for_draft(rec.id)
            } else {
                continue;
            };

            let binding = if let Some(ref rec) = draft_rec {
                UndoBinding::Draft {
                    id: rec.id,
                    rev: rec.rev,
                    len: doc_len,
                }
            } else if path_opt.is_some() && is_valid_disk {
                let fp = match source {
                    UndoDocSource::Active => self.doc.content_fingerprint(),
                    UndoDocSource::OtherPane(idx) => self.other_panes[idx].doc.content_fingerprint(),
                    UndoDocSource::Parked(pid) => match self.working_set.parked_mut(pid) {
                        Some(parked) => parked.doc.content_fingerprint(),
                        None => continue,
                    },
                };
                UndoBinding::OnDisk {
                    rev: doc_rev,
                    len: doc_len,
                    fingerprint: fp,
                }
            } else {
                continue;
            };

            let wrote = match source {
                UndoDocSource::Active => UndoStore::write_undo(
                    self.fs.as_ref(),
                    state_dir,
                    &key,
                    binding,
                    self.doc.undo_stack(),
                ),
                UndoDocSource::OtherPane(idx) => UndoStore::write_undo(
                    self.fs.as_ref(),
                    state_dir,
                    &key,
                    binding,
                    self.other_panes[idx].doc.undo_stack(),
                ),
                UndoDocSource::Parked(pid) => match self.working_set.parked_ref(pid) {
                    Some(parked) => UndoStore::write_undo(
                        self.fs.as_ref(),
                        state_dir,
                        &key,
                        binding,
                        parked.doc.undo_stack(),
                    ),
                    None => Ok(false),
                },
            };

            match wrote {
                Ok(true) => self.working_set.set_undo_sig(buf_id, cur_sig),
                Ok(false) => self.working_set.set_undo_sig(buf_id, (0, false, 0)),
                Err(_) => {}
            }
        }
    }

    /// Declarative GC for `state_dir/undo/`: keeps only `.undo` files belonging to open tabs in
    /// saved `FolderSessions` or live `DraftStore` records (skipping live buffers with empty undo).
    fn gc_undo_now(&self) {
        let Some(ref state_dir) = self.state_dir else {
            return;
        };
        let mut live_empty_keys: Vec<String> = Vec::new();
        let mut active_keys: Vec<String> = Vec::new();
        let mut note_live = |doc: &Document, draft_id: Option<u64>| {
            let key = if let Some(p) = doc.path() {
                UndoStore::key_for_path(p)
            } else if let Some(did) = draft_id {
                UndoStore::key_for_draft(did)
            } else {
                return;
            };
            if doc.undo_stack().is_empty() {
                live_empty_keys.push(key);
            } else if !active_keys.contains(&key) {
                active_keys.push(key);
            }
        };
        let act_did = self
            .working_set
            .get_meta(self.active_buf_id)
            .and_then(|m| m.draft_id);
        note_live(&self.doc, act_did);
        for p in &self.other_panes {
            let did = self.working_set.get_meta(p.buf_id).and_then(|m| m.draft_id);
            note_live(&p.doc, did);
        }
        for pid in self.working_set.parked_ids() {
            if let Some(parked) = self.working_set.parked_ref(pid) {
                let did = self.working_set.get_meta(pid).and_then(|m| m.draft_id);
                note_live(&parked.doc, did);
            }
        }

        let mut keep_keys: Vec<String> = active_keys.clone();
        let mut push_ref = |r: &SavedBufferRef| {
            let key = match r {
                SavedBufferRef::File(p) => UndoStore::key_for_path(p),
                SavedBufferRef::Draft(did) => UndoStore::key_for_draft(*did),
            };
            if !live_empty_keys.contains(&key) && !keep_keys.contains(&key) {
                keep_keys.push(key);
            }
        };
        for fs in &self.session_store.folders {
            for t in &fs.pins {
                push_ref(&t.target);
            }
            for t in &fs.open {
                push_ref(&t.target);
            }
            for sp in &fs.panes {
                push_ref(&sp.tab.target);
            }
        }
        for rec in &self.draft_store.records {
            let key = if let Some(ref p) = rec.original_path {
                UndoStore::key_for_path(p)
            } else {
                UndoStore::key_for_draft(rec.id)
            };
            if !live_empty_keys.contains(&key) && !keep_keys.contains(&key) {
                keep_keys.push(key);
            }
        }
        UndoStore::gc_undo(self.fs.as_ref(), state_dir, &keep_keys, &active_keys);
    }

    /// Synchronous shutdown hook (called from macOS `applicationWillTerminate:` for Dock Quit / logout).
    pub fn handle_will_terminate(&mut self, host: &mut dyn PlatformHost) {
        let _ = self.sync_backups_now();
        self.save_session(host);
        self.gc_undo_now();
        self.flush_prefs();
    }

    /// Unified open helper: if a verified Hot Exit draft exists for `canonical`, restores it dirty
    /// (with original `base_rev`, BOM, EOL, language, and verified undo history); otherwise opens
    /// cleanly from disk and attaches any verified `.undo` history for that exact file revision.
    fn open_doc_or_draft(
        &mut self,
        canonical: &Path,
    ) -> Result<(Document, Option<u64>, Option<SavedViewPos>, Option<String>, (u64, bool, u64)), String> {
        let rec_opt = self.draft_store.find_by_path(canonical).cloned();
        if let (Some(rec), Some(sd)) = (rec_opt, self.state_dir.clone()) {
            match DraftStore::read_verified_text(self.fs.as_ref(), &sd, &rec) {
                Ok(text) => {
                    let mut doc = Document::from_unsaved_draft(
                        &text,
                        Some(canonical.to_path_buf()),
                        rec.base_rev,
                        rec.bom,
                        rec.eol,
                    );
                    if let Some(ref lang_id) = rec.lang_override {
                        if let Some(lang) = Language::from_id(lang_id) {
                            doc.set_language(lang);
                        } else {
                            self.apply_language_override(&mut doc);
                        }
                    } else {
                        self.apply_language_override(&mut doc);
                    }
                    let disk_changed_or_missing = match self.fs.stat(canonical) {
                        Ok(st) => {
                            rec.base_rev != editor_platform::FileRev::default()
                                && st.rev != rec.base_rev
                        }
                        Err(_) => true,
                    };
                    let notice = match self.fs.stat(canonical) {
                        Ok(st) if rec.base_rev != editor_platform::FileRev::default() && st.rev != rec.base_rev => {
                            Some("File changed on disk — restored unsaved changes".to_string())
                        }
                        Err(_) => Some("Original file removed on disk — restored unsaved changes".to_string()),
                        _ => None,
                    };
                    let key = UndoStore::key_for_path(canonical);
                    let binding = UndoBinding::Draft {
                        id: rec.id,
                        rev: rec.rev,
                        len: doc.len_bytes(),
                    };
                    let mut undo_sig = (0, false, 0);
                    if let Some(mut undo) =
                        UndoStore::read_verified_undo(self.fs.as_ref(), &sd, &key, binding)
                    {
                        if disk_changed_or_missing {
                            undo.clear_saved_rev();
                        }
                        doc.set_undo_stack(undo);
                        undo_sig = Self::undo_sig_for_doc(&doc, Some(&rec));
                    }
                    return Ok((doc, Some(rec.id), Some(rec.view), notice, undo_sig));
                }
                Err(e) => {
                    // Quarantine corrupt `.buf` so orphan GC never deletes it; warn and open disk file.
                    self.draft_store.quarantine_file(rec.file_name());
                    let mut doc =
                        Document::open(self.fs.as_ref(), canonical).map_err(|err| err.to_string())?;
                    self.apply_language_override(&mut doc);
                    return Ok((doc, None, None, Some(format!("Draft recovery failed: {e}")), (0, false, 0)));
                }
            }
        }
        let mut doc = Document::open(self.fs.as_ref(), canonical).map_err(|e| e.to_string())?;
        self.apply_language_override(&mut doc);
        let mut undo_sig = (0, false, 0);
        if let Some(ref sd) = self.state_dir {
            let key = UndoStore::key_for_path(canonical);
            // O(1) stat guard: zero content hashing when opening normal unedited files.
            if self.fs.stat(&UndoStore::undo_dir(sd).join(&key)).is_ok() {
                let fp = doc.content_fingerprint();
                let binding = UndoBinding::OnDisk {
                    rev: doc.rev(),
                    len: doc.len_bytes(),
                    fingerprint: fp,
                };
                if let Some(undo) =
                    UndoStore::read_verified_undo(self.fs.as_ref(), sd, &key, binding)
                {
                    doc.set_undo_stack(undo);
                    undo_sig = Self::undo_sig_for_doc(&doc, None);
                }
            }
        }
        Ok((doc, None, None, None, undo_sig))
    }

    fn open_untitled_draft(&mut self, draft_id: u64) -> Option<(Document, SavedViewPos, (u64, bool, u64))> {
        let sd = self.state_dir.clone()?;
        let rec = self.draft_store.find_by_id(draft_id)?.clone();
        if rec.original_path.is_some() {
            return None;
        }
        let text = match DraftStore::read_verified_text(self.fs.as_ref(), &sd, &rec) {
            Ok(t) => t,
            Err(_) => {
                self.draft_store.quarantine_file(rec.file_name());
                return None;
            }
        };
        let mut doc = Document::from_unsaved_draft(&text, None, rec.base_rev, rec.bom, rec.eol);
        if let Some(ref lang_id) = rec.lang_override {
            if let Some(lang) = Language::from_id(lang_id) {
                doc.set_language(lang);
            }
        }
        let key = UndoStore::key_for_draft(draft_id);
        let binding = UndoBinding::Draft {
            id: rec.id,
            rev: rec.rev,
            len: doc.len_bytes(),
        };
        let mut undo_sig = (0, false, 0);
        if let Some(undo) = UndoStore::read_verified_undo(self.fs.as_ref(), &sd, &key, binding) {
            doc.set_undo_stack(undo);
            undo_sig = Self::undo_sig_for_doc(&doc, Some(&rec));
        }
        Some((doc, rec.view, undo_sig))
    }

    fn protected_buffer_ids(&self) -> Vec<BufferId> {
        let mut ids = Vec::with_capacity(1 + self.other_panes.len());
        ids.push(self.active_buf_id);
        for p in &self.other_panes {
            ids.push(p.buf_id);
        }
        ids
    }

    /// Enforce `self.max_open_tabs` by LRU-evicting oldest clean unpinned non-visible tabs,
    /// retaining RAM-only cursor/scroll recall for the current session.
    fn enforce_open_tab_limit(&mut self) {
        let protected = self.protected_buffer_ids();
        let evicted = self
            .working_set
            .evict_lru_open(self.max_open_tabs, &protected);
        for (_, path_opt, parked_opt) in evicted {
            if let (Some(p), Some(mut parked)) = (path_opt, parked_opt) {
                let v = Self::capture_view_pos(
                    &mut parked.doc,
                    parked.caret,
                    parked.anchor,
                    parked.scroll_top_line,
                    parked.scroll_sub_y_px,
                    parked.scroll_x_px,
                );
                self.remember_evicted_view(p, v);
            }
        }
    }

    pub fn set_max_open_tabs(&mut self, max_tabs: usize, host: &mut dyn PlatformHost) {
        self.max_open_tabs = max_tabs;
        self.enforce_open_tab_limit();
        self.save_session(host);
        self.gc_undo_now();
        self.save_preferences(host);
        let msg = if max_tabs == 0 {
            "Open tab limit: unlimited".to_string()
        } else {
            format!("Open tab limit: {max_tabs}")
        };
        self.set_notice(msg, false);
        self.mark_dirty();
        host.request_redraw();
    }

    /// Capture the active workspace folder's (or standalone session's) pinned/open tabs and
    /// visible panes (1 for single-pane, 2..=4 for split), each with its exact cursor/scroll view.
    pub fn capture_current_folder_session(&mut self) -> Option<FolderSession> {
        let folder = self.current_scope_folder();
        self.sync_active_buffer_meta();
        let pin_ids = self.working_set.pinned.clone();
        let open_ids = self.working_set.open.clone();
        let pins: Vec<SavedTab> = pin_ids
            .into_iter()
            .filter_map(|id| self.saved_tab_for_id(id))
            .collect();
        let open: Vec<SavedTab> = open_ids
            .into_iter()
            .filter_map(|id| self.saved_tab_for_id(id))
            .collect();

        let mut panes = Vec::new();
        let mut active_pane_idx = 0usize;
        let (ordered_ids, n) = self.arrangement.ordered();
        for &pid in &ordered_ids[..n] {
            let slot = self.arrangement.slot_of(pid).unwrap_or_default();
            let tab_opt: Option<SavedTab> = if pid == self.active_id {
                self.buffer_ref_for_id(self.active_buf_id).map(|target| {
                    let view = Self::capture_view_pos(
                        &mut self.doc,
                        self.caret,
                        self.anchor,
                        self.viewport.scroll_top_line,
                        self.viewport.scroll_sub_y_px,
                        self.viewport.scroll_x_px,
                    );
                    SavedTab { target, view }
                })
            } else {
                let buf_id_opt = self
                    .other_panes
                    .iter()
                    .find(|p| p.id == pid)
                    .map(|p| p.buf_id);
                let target_opt = buf_id_opt.and_then(|bid| self.buffer_ref_for_id(bid));
                target_opt.and_then(|target| {
                    let pane = self.other_panes.iter_mut().find(|p| p.id == pid)?;
                    let view = Self::capture_view_pos(
                        &mut pane.doc,
                        pane.caret,
                        pane.anchor,
                        pane.viewport.scroll_top_line,
                        pane.viewport.scroll_sub_y_px,
                        pane.viewport.scroll_x_px,
                    );
                    Some(SavedTab { target, view })
                })
            };
            if let Some(tab) = tab_opt {
                if pid == self.active_id {
                    active_pane_idx = panes.len();
                }
                panes.push(SavedPane {
                    col: slot.col,
                    row: slot.row,
                    tab,
                });
            }
        }

        // For standalone (no-folder) sessions, omit when no file or draft is open.
        if folder.as_os_str().is_empty() && pins.is_empty() && open.is_empty() && panes.is_empty() {
            return None;
        }

        Some(FolderSession {
            folder,
            pins,
            open,
            panes,
            active_pane_idx,
            col_ratio_bp: ratio_to_bp(self.arrangement.col_ratio),
            row_ratio_bp: [
                ratio_to_bp(self.arrangement.row_ratio[0]),
                ratio_to_bp(self.arrangement.row_ratio[1]),
            ],
            zoomed: self.zoomed && self.is_split(),
        })
    }

    fn update_session_store_from_live(&mut self) -> String {
        if let Some(session) = self.capture_current_folder_session() {
            self.session_store.upsert(session);
        } else if self.current_scope_folder().as_os_str().is_empty() {
            // Standalone with zero open tabs/panes: remove any stale `@standalone` entry!
            self.session_store.remove(Path::new(""));
        }
        self.session_store.encode()
    }

    /// Persist `FolderSessions` only if its encoded state changed (zero writes & zero FS watcher
    /// churn on focus loss when nothing moved or scrolled).
    fn save_session_if_changed(&mut self) {
        let encoded = self.update_session_store_from_live();
        if self.last_saved_sessions.as_deref() != Some(encoded.as_str()) {
            self.set_pref("FolderSessions", &encoded);
            self.last_saved_sessions = Some(encoded);
        }
    }

    /// Persist the current workspace folder's session and active folder preference.
    pub fn save_session(&mut self, host: &mut dyn PlatformHost) {
        let encoded = self.update_session_store_from_live();
        self.persist_last_folder(host);
        self.set_pref("FolderSessions", &encoded);
        self.last_saved_sessions = Some(encoded);
    }

    /// Reset all panes and working set cleanly to a fresh empty `Untitled` buffer.
    fn reset_working_set_to_empty_untitled(&mut self) {
        self.other_panes.clear();
        self.arrangement = Arrangement::new(self.active_id);
        self.zoomed = false;
        self.working_set = WorkingSet::new(1);
        self.active_buf_id = 1;
        self.doc = Document::new_untitled();
        self.caret = 0;
        self.anchor = 0;
        self.extra_cursors.clear();
        self.preferred_x_px = None;
        self.viewport.reset_for_document();
        self.viewport.word_wrap = self.effective_word_wrap(None);
        self.sync_active_view_mode();
        self.search_matches.clear();
        self.active_match = None;
    }

    /// Restore saved pins, open tabs, visible panes (1..=4), unsaved Hot Exit drafts, and exact
    /// cursor/selection/scroll positions for `folder` (or standalone `""` scope) cleanly.
    fn restore_folder_session_internal(&mut self, folder: &Path) {
        let session_opt = self.session_store.get(folder).cloned();
        let scope_untitled_ids: Vec<u64> = self
            .draft_store
            .untitled_for_scope(folder)
            .into_iter()
            .map(|r| r.id)
            .collect();
        let scope_file_draft_paths: Vec<PathBuf> = self
            .draft_store
            .file_drafts_for_scope(folder)
            .into_iter()
            .filter_map(|r| r.original_path.clone())
            .collect();
        if session_opt.is_none()
            && scope_untitled_ids.is_empty()
            && scope_file_draft_paths.is_empty()
        {
            return;
        }
        let session = session_opt.unwrap_or(FolderSession {
            folder: folder.to_path_buf(),
            pins: Vec::new(),
            open: Vec::new(),
            panes: Vec::new(),
            active_pane_idx: 0,
            col_ratio_bp: session::DEFAULT_RATIO_BP,
            row_ratio_bp: [session::DEFAULT_RATIO_BP, session::DEFAULT_RATIO_BP],
            zoomed: false,
        });

        self.reset_working_set_to_empty_untitled();

        let mut pending_notice: Option<String> = None;

        let open_tab = |app: &mut Self,
                        buf_ref: &SavedBufferRef,
                        saved_view: Option<SavedViewPos>,
                        pin: bool,
                        notice_out: &mut Option<String>|
         -> Option<BufferId> {
            match buf_ref {
                SavedBufferRef::Draft(draft_id) => {
                    if let Some(existing) = app.working_set.find_by_draft_id(*draft_id) {
                        if pin && !app.working_set.is_pinned(existing) {
                            let _ = app.working_set.toggle_pin(existing);
                        }
                        return Some(existing);
                    }
                    let (mut doc, draft_view, undo_sig) = app.open_untitled_draft(*draft_id)?;
                    let view_pos = saved_view
                        .filter(|v| !v.is_default())
                        .unwrap_or(draft_view);
                    let gen = doc.generation();
                    let fname = doc.file_name().to_string();
                    let mut c = 0u64;
                    let mut a = 0u64;
                    let mut stop = 0usize;
                    let mut suby = 0.0f32;
                    let mut sx = 0.0f32;
                    Self::apply_view_pos(
                        &mut doc, &mut c, &mut a, &mut stop, &mut suby, &mut sx, view_pos,
                    );
                    let id = if app.is_initial_empty_untitled() {
                        let id = app.active_buf_id;
                        app.doc = doc;
                        app.caret = c;
                        app.anchor = a;
                        app.viewport.reset_for_document();
                        app.viewport.scroll_top_line = stop;
                        app.viewport.scroll_sub_y_px = suby;
                        app.viewport.scroll_x_px = sx;
                        app.viewport.word_wrap = app.effective_word_wrap(None);
                        app.sync_active_view_mode();
                        app.working_set.update_meta(id, None, fname, true);
                        app.working_set.set_draft_state(id, Some(*draft_id), gen);
                        app.working_set.set_undo_sig(id, undo_sig);
                        id
                    } else {
                        let id = app.working_set.alloc_buffer(None, fname, true);
                        app.working_set.set_draft_state(id, Some(*draft_id), gen);
                        app.working_set.set_undo_sig(id, undo_sig);
                        app.working_set.register_buffer(id, OpenMode::Keep);
                        app.working_set.park(
                            id,
                            ParkedBuffer {
                                doc,
                                caret: c,
                                anchor: a,
                                preferred_x_px: None,
                                scroll_top_line: stop,
                                scroll_sub_y_px: suby,
                                scroll_x_px: sx,
                            },
                        );
                        id
                    };
                    if pin {
                        let _ = app.working_set.toggle_pin(id);
                    }
                    app.working_set.touch_mru(id);
                    Some(id)
                }
                SavedBufferRef::File(p) => {
                    let canonical = app.fs.canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
                    let has_draft = app.draft_store.find_by_path(&canonical).is_some();
                    if !has_draft && app.fs.stat(&canonical).map(|s| s.is_dir).unwrap_or(true) {
                        return None;
                    }
                    if let Some(existing) = app.working_set.find_by_path(&canonical) {
                        if pin && !app.working_set.is_pinned(existing) {
                            let _ = app.working_set.toggle_pin(existing);
                        }
                        return Some(existing);
                    }
                    let (mut doc, draft_id_opt, draft_view, notice, undo_sig) =
                        app.open_doc_or_draft(&canonical).ok()?;
                    if notice_out.is_none() {
                        *notice_out = notice;
                    }
                    let dirty = doc.is_dirty();
                    let gen = doc.generation();
                    let doc_path = doc.path().map(Path::to_path_buf).or(Some(canonical.clone()));
                    let fname = doc.file_name().to_string();
                    let view_pos = saved_view
                        .filter(|v| !v.is_default())
                        .or(draft_view)
                        .unwrap_or_default();
                    let mut c = 0u64;
                    let mut a = 0u64;
                    let mut stop = 0usize;
                    let mut suby = 0.0f32;
                    let mut sx = 0.0f32;
                    if !view_pos.is_default() {
                        Self::apply_view_pos(
                            &mut doc, &mut c, &mut a, &mut stop, &mut suby, &mut sx, view_pos,
                        );
                    }
                    let id = if app.is_initial_empty_untitled() {
                        let id = app.active_buf_id;
                        app.doc = doc;
                        app.caret = c;
                        app.anchor = a;
                        app.viewport.reset_for_document();
                        app.viewport.scroll_top_line = stop;
                        app.viewport.scroll_sub_y_px = suby;
                        app.viewport.scroll_x_px = sx;
                        app.viewport.word_wrap = app.effective_word_wrap(doc_path.as_deref());
                        app.sync_active_view_mode();
                        app.working_set.update_meta(id, doc_path, fname, dirty);
                        if let Some(did) = draft_id_opt {
                            app.working_set.set_draft_state(id, Some(did), gen);
                        }
                        app.working_set.set_undo_sig(id, undo_sig);
                        id
                    } else {
                        let id = app.working_set.alloc_buffer(doc_path, fname, dirty);
                        if let Some(did) = draft_id_opt {
                            app.working_set.set_draft_state(id, Some(did), gen);
                        }
                        app.working_set.set_undo_sig(id, undo_sig);
                        app.working_set.register_buffer(id, OpenMode::Keep);
                        app.working_set.park(
                            id,
                            ParkedBuffer {
                                doc,
                                caret: c,
                                anchor: a,
                                preferred_x_px: None,
                                scroll_top_line: stop,
                                scroll_sub_y_px: suby,
                                scroll_x_px: sx,
                            },
                        );
                        id
                    };
                    if pin {
                        let _ = app.working_set.toggle_pin(id);
                    }
                    app.working_set.touch_mru(id);
                    Some(id)
                }
            }
        };

        for tab in &session.pins {
            let _ = open_tab(self, &tab.target, Some(tab.view), true, &mut pending_notice);
        }
        let open_cap = if self.max_open_tabs == 0 {
            usize::MAX
        } else {
            self.max_open_tabs
        };
        let mut restored_open = 0usize;
        for tab in &session.open {
            let is_draft_or_dirty = matches!(tab.target, SavedBufferRef::Draft(_))
                || tab
                    .target
                    .as_file()
                    .is_some_and(|p| self.draft_store.find_by_path(p).is_some());
            if !is_draft_or_dirty && restored_open >= open_cap {
                continue;
            }
            if open_tab(self, &tab.target, Some(tab.view), false, &mut pending_notice).is_some()
                && !is_draft_or_dirty
            {
                restored_open += 1;
            }
        }
        // Self-healing: reopen any drafts for this scope even if missing from `FolderSessions`.
        for did in scope_untitled_ids {
            let r = SavedBufferRef::Draft(did);
            let _ = open_tab(self, &r, None, false, &mut pending_notice);
        }
        for fp in scope_file_draft_paths {
            let r = SavedBufferRef::File(fp);
            let _ = open_tab(self, &r, None, false, &mut pending_notice);
        }

        // Unified pane restore (1 pane = single-pane; 2..=4 panes = split grid), gracefully
        // collapsing any externally deleted files.
        let mut restored_panes: Vec<(PaneSlot, BufferId, SavedViewPos, bool)> = Vec::new();
        for (idx, sp) in session.panes.iter().enumerate().take(MAX_PANES) {
            if let Some(buf_id) =
                open_tab(self, &sp.tab.target, Some(sp.tab.view), false, &mut pending_notice)
            {
                restored_panes.push((
                    PaneSlot::new(sp.col.min(1), sp.row.min(1)),
                    buf_id,
                    sp.tab.view,
                    idx == session.active_pane_idx,
                ));
            }
        }

        if !restored_panes.is_empty() {
            let focused_idx = restored_panes
                .iter()
                .position(|(_, _, _, is_act)| *is_act)
                .unwrap_or(0);
            let (active_slot, active_buf, active_view, _) = restored_panes[focused_idx];
            if active_buf != self.active_buf_id {
                self.sync_active_buffer_meta();
                self.park_active_into_pool(false);
                let _ = self.install_buffer_in_active_pane(active_buf);
            }
            Self::apply_view_pos(
                &mut self.doc,
                &mut self.caret,
                &mut self.anchor,
                &mut self.viewport.scroll_top_line,
                &mut self.viewport.scroll_sub_y_px,
                &mut self.viewport.scroll_x_px,
                active_view,
            );

            if restored_panes.len() >= 2 {
                let mut arr_entries: Vec<(PaneId, PaneSlot)> =
                    Vec::with_capacity(restored_panes.len());
                arr_entries.push((self.active_id, active_slot));

                for (i, &(slot, buf_id, view_pos, _)) in restored_panes.iter().enumerate() {
                    if i == focused_idx {
                        continue;
                    }
                    let pane_id = self.alloc_pane_id();
                    if let Ok(mut pane) = self.make_pane_for_buffer(pane_id, buf_id) {
                        Self::apply_view_pos(
                            &mut pane.doc,
                            &mut pane.caret,
                            &mut pane.anchor,
                            &mut pane.viewport.scroll_top_line,
                            &mut pane.viewport.scroll_sub_y_px,
                            &mut pane.viewport.scroll_x_px,
                            view_pos,
                        );
                        arr_entries.push((pane_id, slot));
                        self.other_panes.push(pane);
                    }
                }

                if let Some(arr) = Arrangement::from_saved(
                    &arr_entries,
                    session.col_ratio(),
                    session.row_ratios(),
                ) {
                    self.arrangement = arr;
                    self.zoomed = session.zoomed && self.is_split();
                }
            }
            self.working_set.touch_mru(self.active_buf_id);
        }

        if let Some(p) = self.doc.path().map(Path::to_path_buf) {
            if self.sidebar.is_under_root(&p) {
                self.sidebar.reveal(self.fs.as_ref(), &p);
            }
        }
        if let Some(msg) = pending_notice {
            self.set_notice(msg, true);
        }
    }

    /// Open a workspace folder, flushing the outgoing folder's Hot Exit drafts & session and
    /// restoring the incoming folder's saved pins, tabs, splits, cursors, and drafts cleanly.
    pub fn open_folder(&mut self, dir: &Path, host: &mut dyn PlatformHost) {
        let canonical = self
            .fs
            .canonicalize(dir)
            .unwrap_or_else(|_| dir.to_path_buf());
        let had_previous_folder = self.sidebar.root().is_some();
        let same_folder = self.sidebar.root() == Some(canonical.as_path());
        let mut outgoing_backed_up = !self.any_buffer_dirty();
        if !same_folder {
            if matches!(
                self.sync_backups_now(),
                Ok(BackupSyncOutcome::AllBackedUp)
            ) {
                outgoing_backed_up = true;
            }
            self.save_session(host);
        }
        self.sidebar_user_visible = true;
        self.sidebar.set_visible(true);
        self.sidebar.set_root(self.fs.as_ref(), &canonical);
        let has_saved_state = self.session_store.get(&canonical).is_some()
            || !self.draft_store.untitled_for_scope(&canonical).is_empty()
            || !self.draft_store.file_drafts_for_scope(&canonical).is_empty();
        if !same_folder && outgoing_backed_up {
            self.evicted_views.clear();
            if has_saved_state {
                self.restore_folder_session_internal(&canonical);
            } else if had_previous_folder {
                // Switching to a brand-new folder: isolate outgoing folder's tabs and drafts.
                self.reset_working_set_to_empty_untitled();
            }
        }
        self.save_session(host);
        self.gc_undo_now();
        self.save_preferences(host);
        self.sync_title(host);
        self.refresh_git_workspace(host, true);
        self.refresh_git_head_for_active_doc();
        self.recompute_layout();
        self.mark_dirty();
        host.request_redraw();
    }

    pub fn set_sidebar_root(&mut self, dir: &Path) {
        self.sidebar.set_root(self.fs.as_ref(), dir);
        self.refresh_git_branch_sync();
        self.mark_dirty();
    }

    // ========================================================================
    // Buffer Pool, Working-Set Strip (Numbered Pins 1..9 + Open/Preview) & Zoom
    // ========================================================================

    fn is_initial_empty_untitled(&self) -> bool {
        self.working_set.len() == 1
            && !self.is_split()
            && self.doc.path().is_none()
            && !self.doc.is_dirty()
            && self.doc.len_bytes() == 0
            && !self.working_set.is_pinned(self.active_buf_id)
    }

    fn other_pane_buf_ids(&self) -> Vec<BufferId> {
        self.other_panes.iter().map(|p| p.buf_id).collect()
    }

    fn is_buf_in_other_pane(&self, id: BufferId) -> bool {
        self.other_panes.iter().any(|p| p.buf_id == id)
    }

    fn sync_active_buffer_meta(&mut self) {
        let path = self.doc.path().map(Path::to_path_buf);
        let name = self.doc.file_name().to_string();
        let dirty = self.doc.is_dirty();
        self.working_set
            .update_meta(self.active_buf_id, path, name, dirty);
        if dirty && self.working_set.is_preview(self.active_buf_id) {
            self.working_set.graduate_preview(self.active_buf_id);
        }
    }

    fn is_buffer_dirty(&self, id: BufferId) -> bool {
        if id == self.active_buf_id && self.doc.is_dirty() {
            return true;
        }
        if self
            .other_panes
            .iter()
            .any(|p| p.buf_id == id && p.doc.is_dirty())
        {
            return true;
        }
        self.working_set
            .get_parked(id)
            .map(|p| p.doc.is_dirty())
            .or_else(|| self.working_set.get_meta(id).map(|m| m.dirty))
            .unwrap_or(false)
    }

    fn any_buffer_dirty(&self) -> bool {
        if self.doc.is_dirty() || self.other_panes.iter().any(|p| p.doc.is_dirty()) {
            return true;
        }
        self.working_set.any_dirty()
    }

    fn first_dirty_buffer(&self) -> Option<BufferId> {
        if self.doc.is_dirty() {
            return Some(self.active_buf_id);
        }
        if let Some(p) = self.other_panes.iter().find(|p| p.doc.is_dirty()) {
            return Some(p.buf_id);
        }
        self.working_set.first_dirty()
    }

    fn park_active_into_pool(&mut self, drop_current: bool) {
        let old_id = self.active_buf_id;
        let old_doc = std::mem::replace(&mut self.doc, Document::new_untitled());
        if drop_current {
            if !self.is_buf_in_other_pane(old_id) {
                self.working_set.remove_buffer(old_id);
            }
            return;
        }
        if !self.working_set.contains(old_id) {
            return;
        }
        // Only park if no other pane currently holds a live copy (or ours is dirty).
        if !self.is_buf_in_other_pane(old_id) || old_doc.is_dirty() {
            // Release up to 512 KB of base-file page cache per parked large tab;
            // unsaved edits stay in AddBuffer and visible pages refill from OS cache on focus.
            old_doc.evict_page_cache();
            self.working_set.park(
                old_id,
                ParkedBuffer {
                    doc: old_doc,
                    caret: self.caret,
                    anchor: self.anchor,
                    preferred_x_px: self.preferred_x_px,
                    scroll_top_line: self.viewport.scroll_top_line,
                    scroll_sub_y_px: self.viewport.scroll_sub_y_px,
                    scroll_x_px: self.viewport.scroll_x_px,
                },
            );
        }
    }

    fn install_buffer_in_active_pane(&mut self, target_id: BufferId) -> bool {
        if let Some(parked) = self.working_set.take_parked(target_id) {
            self.active_buf_id = target_id;
            self.doc = parked.doc;
            self.caret = Self::snap_doc_offset(&mut self.doc, parked.caret);
            self.anchor = Self::snap_doc_offset(&mut self.doc, parked.anchor);
            self.extra_cursors.clear();
            self.preferred_x_px = parked.preferred_x_px;
            self.viewport.reset_for_document();
            self.viewport.scroll_top_line = parked.scroll_top_line;
            self.viewport.scroll_sub_y_px = parked.scroll_sub_y_px;
            self.viewport.scroll_x_px = parked.scroll_x_px;
            self.viewport.word_wrap = self.effective_word_wrap(self.doc.path());
            self.sync_active_view_mode();
            self.search_matches.clear();
            self.active_match = None;
            return true;
        }
        // Fallback: open from path recorded in metadata (or create untitled).
        let path_opt = self
            .working_set
            .get_meta(target_id)
            .and_then(|m| m.path.clone());
        let mut doc = match path_opt {
            Some(ref p) => match Document::open(self.fs.as_ref(), p) {
                Ok(d) => d,
                Err(_) => return false,
            },
            None => Document::new_untitled(),
        };
        self.apply_language_override(&mut doc);
        self.active_buf_id = target_id;
        self.doc = doc;
        self.caret = 0;
        self.anchor = 0;
        self.extra_cursors.clear();
        self.preferred_x_px = None;
        self.viewport.reset_for_document();
        self.viewport.word_wrap = self.effective_word_wrap(self.doc.path());
        self.sync_active_view_mode();
        self.search_matches.clear();
        self.active_match = None;
        true
    }

    /// Activate `target_id`: if already displayed in another pane, teleports focus there
    /// (preserving grid layout and zoomed fullscreen seamlessly); otherwise swaps it into
    /// the active pane while parking the outgoing buffer safely in memory!
    pub fn activate_buffer(&mut self, target_id: BufferId, host: &mut dyn PlatformHost) -> bool {
        if !self.working_set.contains(target_id) {
            return false;
        }
        if target_id == self.active_buf_id {
            self.working_set.touch_mru(target_id);
            self.sync_title(host);
            return true;
        }
        // Teleport to an existing split pane if it already displays `target_id`.
        if let Some(pid) = self
            .other_panes
            .iter()
            .find(|p| p.buf_id == target_id)
            .map(|p| p.id)
        {
            self.focus_pane_id(pid, host);
            self.working_set.touch_mru(target_id);
            if let Some(p) = self.doc.path().map(Path::to_path_buf) {
                if self.sidebar.is_under_root(&p) {
                    self.sidebar.reveal(self.fs.as_ref(), &p);
                }
            }
            self.mark_dirty();
            host.request_redraw();
            return true;
        }
        self.sync_active_buffer_meta();
        self.park_active_into_pool(false);
        if !self.install_buffer_in_active_pane(target_id) {
            return false;
        }
        self.working_set.touch_mru(target_id);
        self.extra_cursors.clear();
        if self.find_bar.visible {
            self.refresh_search();
        }
        if let Some(p) = self.doc.path().map(Path::to_path_buf) {
            if self.sidebar.is_under_root(&p) {
                self.sidebar.reveal(self.fs.as_ref(), &p);
            }
        }
        self.sync_title(host);
        self.on_active_doc_git_changed(host);
        self.save_session(host);
        self.mark_dirty();
        host.request_redraw();
        true
    }

    /// Open a file into the Working-Set Strip (`OpenMode::Preview` for single-click sidebar
    /// browse; `OpenMode::Keep` for double-click, Quick Open, CLI open, or explicit opens).
    pub fn open_file_with_mode(
        &mut self,
        path: &Path,
        mode: OpenMode,
        host: &mut dyn PlatformHost,
    ) -> Result<BufferId, String> {
        let canonical = self
            .fs
            .canonicalize(path)
            .unwrap_or_else(|_| path.to_path_buf());

        // Sidebar root is set once (if unset) and never re-rooted on subsequent file opens!
        if self.sidebar.root().is_none() {
            if let Some(parent) = canonical.parent() {
                self.sidebar.set_root(self.fs.as_ref(), parent);
                self.persist_last_folder(host);
            }
        }

        // Reuse existing buffer if already open in the working set!
        if let Some(existing_id) = self.working_set.find_by_path(&canonical) {
            if mode == OpenMode::Keep && self.working_set.graduate_preview(existing_id) {
                self.enforce_open_tab_limit();
            }
            self.activate_buffer(existing_id, host);
            return Ok(existing_id);
        }

        let (doc, draft_id_opt, draft_view, draft_notice, undo_sig) =
            self.open_doc_or_draft(&canonical)?;
        let is_dirty = doc.is_dirty();
        let doc_gen = doc.generation();
        let doc_path = doc.path().map(Path::to_path_buf).or(Some(canonical.clone()));
        let fname = doc.file_name().to_string();
        let remembered = draft_view.or_else(|| {
            doc_path
                .as_deref()
                .and_then(|p| self.take_evicted_view(p))
        });

        let target_id = if self.is_initial_empty_untitled() {
            // Replace the untouched startup Untitled placeholder cleanly.
            let id = self.active_buf_id;
            self.doc = doc;
            self.caret = 0;
            self.anchor = 0;
            self.preferred_x_px = None;
            self.viewport.reset_for_document();
            self.viewport.word_wrap = self.effective_word_wrap(doc_path.as_deref());
            self.sync_active_view_mode();
            self.search_matches.clear();
            self.active_match = None;
            self.working_set
                .update_meta(id, doc_path.clone(), fname, is_dirty);
            if let Some(did) = draft_id_opt {
                self.working_set.set_draft_state(id, Some(did), doc_gen);
            }
            self.working_set.set_undo_sig(id, undo_sig);
            if mode == OpenMode::Preview && !is_dirty {
                self.working_set.open.retain(|&b| b != id);
                self.working_set.preview = Some(id);
            }
            id
        } else {
            self.sync_active_buffer_meta();
            let new_id = self
                .working_set
                .alloc_buffer(doc_path.clone(), fname, is_dirty);
            if let Some(did) = draft_id_opt {
                self.working_set.set_draft_state(new_id, Some(did), doc_gen);
            }
            self.working_set.set_undo_sig(new_id, undo_sig);
            let effective_mode = if is_dirty { OpenMode::Keep } else { mode };
            let evicted = self.working_set.register_buffer(new_id, effective_mode);
            let drop_current = evicted == Some(self.active_buf_id);
            if let Some(old_prev) = evicted {
                if old_prev != self.active_buf_id {
                    if self.is_buf_in_other_pane(old_prev) {
                        // Graduate preview buffer displayed in a split pane so it never becomes an orphan.
                        self.working_set.register_buffer(old_prev, OpenMode::Keep);
                    } else {
                        self.working_set.remove_buffer(old_prev);
                    }
                }
            }
            self.park_active_into_pool(drop_current);
            self.active_buf_id = new_id;
            self.doc = doc;
            self.caret = 0;
            self.anchor = 0;
            self.preferred_x_px = None;
            self.viewport.reset_for_document();
            self.viewport.word_wrap = self.effective_word_wrap(doc_path.as_deref());
            self.sync_active_view_mode();
            self.search_matches.clear();
            self.active_match = None;
            new_id
        };

        if let Some(view) = remembered {
            Self::apply_view_pos(
                &mut self.doc,
                &mut self.caret,
                &mut self.anchor,
                &mut self.viewport.scroll_top_line,
                &mut self.viewport.scroll_sub_y_px,
                &mut self.viewport.scroll_x_px,
                view,
            );
        }
        if let Some(msg) = draft_notice {
            self.set_notice(msg, true);
        }

        self.working_set.touch_mru(target_id);
        if mode == OpenMode::Keep {
            self.enforce_open_tab_limit();
        }
        self.extra_cursors.clear();
        if self.find_bar.visible {
            self.refresh_search();
        }
        if let Some(ref p) = doc_path {
            if self.sidebar.is_under_root(p) {
                self.sidebar.reveal(self.fs.as_ref(), p);
            }
        }
        self.sync_title(host);
        self.on_active_doc_git_changed(host);
        self.save_session(host);
        self.mark_dirty();
        host.request_redraw();
        Ok(target_id)
    }

    pub fn open_file(
        &mut self,
        path: &Path,
        host: &mut dyn PlatformHost,
    ) -> Result<(), String> {
        self.open_file_with_mode(path, OpenMode::Keep, host)
            .map(|_| ())
    }

    /// Create a fresh untitled tab in the Working-Set Strip and switch to it without losing edits.
    pub fn new_tab(&mut self, host: &mut dyn PlatformHost) -> BufferId {
        self.sync_active_buffer_meta();
        self.park_active_into_pool(false);
        let id = self
            .working_set
            .alloc_buffer(None, "Untitled".to_string(), false);
        self.working_set.register_buffer(id, OpenMode::Keep);
        self.active_buf_id = id;
        self.doc = Document::new_untitled();
        self.caret = 0;
        self.anchor = 0;
        self.extra_cursors.clear();
        self.preferred_x_px = None;
        self.viewport.reset_for_document();
        self.viewport.word_wrap = self.effective_word_wrap(None);
        self.sync_active_view_mode();
        self.search_matches.clear();
        self.active_match = None;
        if self.find_bar.visible {
            self.refresh_search();
        }
        self.working_set.touch_mru(id);
        self.enforce_open_tab_limit();
        self.sync_title(host);
        self.save_session(host);
        self.mark_dirty();
        host.request_redraw();
        id
    }

    /// Toggle numbered pin (`1..9`) on `id`.
    pub fn toggle_pin_buffer(&mut self, id: BufferId, host: &mut dyn PlatformHost) {
        if !self.working_set.contains(id) {
            return;
        }
        match self.working_set.toggle_pin(id) {
            Ok(Some(slot)) => {
                self.set_notice(format!("Pinned to slot {slot}"), false);
            }
            Ok(None) => {
                self.enforce_open_tab_limit();
                self.set_notice("Unpinned", false);
            }
            Err(()) => {
                self.set_notice(format!("Maximum of {MAX_PINS} pinned files"), false);
            }
        }
        self.save_session(host);
        self.mark_dirty();
        host.request_redraw();
    }

    /// Jump directly to pinned slot `1..=9` (`⌘1`..`⌘9` / `<Space>1`..`9`).
    pub fn jump_to_pin(&mut self, slot_1based: u8, host: &mut dyn PlatformHost) -> bool {
        let idx = slot_1based.saturating_sub(1) as usize;
        if let Some(&id) = self.working_set.pinned.get(idx) {
            self.activate_buffer(id, host)
        } else {
            self.set_notice(format!("No file pinned in slot {slot_1based}"), false);
            host.request_redraw();
            false
        }
    }

    /// Toggle between the two most recently used buffers (`⌃Tab` / `⌃^` / `<Space><Space>`).
    pub fn toggle_last_buffer(&mut self, host: &mut dyn PlatformHost) -> bool {
        if let Some(prev) = self.working_set.previous_mru(self.active_buf_id) {
            self.activate_buffer(prev, host)
        } else {
            false
        }
    }

    /// Cycle next (`+1`) or previous (`-1`) along the Working-Set Strip (`⇧⌘[` / `⇧⌘]`, `gt` / `gT`).
    pub fn step_tab(&mut self, delta: isize, host: &mut dyn PlatformHost) -> bool {
        if let Some(next) = self.working_set.step_strip(self.active_buf_id, delta) {
            self.activate_buffer(next, host)
        } else {
            false
        }
    }

    /// Toggle 100% fullscreen zoom on the active pane when split (`⇧⌘↵` / `⌃W z`).
    pub fn toggle_zoom_pane(&mut self, host: &mut dyn PlatformHost) {
        if !self.is_split() {
            self.zoomed = false;
            return;
        }
        self.zoomed = !self.zoomed;
        self.recompute_layout();
        self.save_session(host);
        self.mark_dirty();
        host.request_redraw();
    }

    /// Close all split panes except the active one (`⌃W o`), parking their buffers safely.
    pub fn only_active_pane(&mut self, host: &mut dyn PlatformHost) {
        if self.other_panes.is_empty() {
            return;
        }
        let others = std::mem::take(&mut self.other_panes);
        for p in others {
            if p.buf_id == self.active_buf_id {
                // Never silently discard unsaved edits from a closing sibling pane sharing our buffer!
                if p.doc.is_dirty() && !self.doc.is_dirty() {
                    self.doc = p.doc;
                    self.caret = p.caret;
                    self.anchor = p.anchor;
                    self.extra_cursors = p.extra_cursors;
                    self.preferred_x_px = p.preferred_x_px;
                    self.viewport = p.viewport;
                    self.search_matches = p.search_matches;
                    self.active_match = p.active_match;
                }
            } else if self.working_set.contains(p.buf_id) {
                let already_dirty_parked = self
                    .working_set
                    .parked_ref(p.buf_id)
                    .is_some_and(|pk| pk.doc.is_dirty());
                if p.doc.is_dirty() || !already_dirty_parked {
                    self.working_set.park(
                        p.buf_id,
                        ParkedBuffer {
                            doc: p.doc,
                            caret: p.caret,
                            anchor: p.anchor,
                            preferred_x_px: p.preferred_x_px,
                            scroll_top_line: p.viewport.scroll_top_line,
                            scroll_sub_y_px: p.viewport.scroll_sub_y_px,
                            scroll_x_px: p.viewport.scroll_x_px,
                        },
                    );
                }
            }
        }
        self.arrangement = Arrangement::new(self.active_id);
        self.zoomed = false;
        self.recompute_layout();
        self.save_session(host);
        self.mark_dirty();
        host.request_redraw();
    }

    /// Close buffer `id` from the Working-Set Strip, prompting first if it has unsaved changes.
    pub fn request_close_buffer(&mut self, id: BufferId, host: &mut dyn PlatformHost) {
        if !self.working_set.contains(id) {
            return;
        }
        if self.is_buffer_dirty(id) {
            // Focus the dirty buffer so the user sees what they are deciding to save/discard.
            self.activate_buffer(id, host);
            self.request_discard_or_run(PendingDiscardAction::CloseBuffer(id), host);
        } else {
            self.force_close_buffer(id, host);
        }
    }

    fn force_close_buffer(&mut self, id: BufferId, host: &mut dyn PlatformHost) {
        if !self.working_set.contains(id) {
            return;
        }
        // Explicit close (`⌘W`): forget any RAM-only evicted view and track any discarded draft.
        let closing_meta = self.working_set.get_meta(id).cloned();
        let had_draft = closing_meta.as_ref().is_some_and(|m| m.draft_id.is_some() || m.dirty);
        let had_persisted_undo = closing_meta
            .as_ref()
            .is_some_and(|m| m.last_persisted_undo_sig != (0, false, 0));
        if let Some(ref meta) = closing_meta {
            if let Some(ref p) = meta.path {
                self.forget_evicted_view(p);
            }
            if let Some(did) = meta.draft_id {
                self.discarded_draft_ids.push(did);
            }
            if meta.dirty {
                if let Some(ref p) = meta.path {
                    self.discarded_draft_paths.push(p.clone());
                }
            }
        }
        let replacement = self
            .working_set
            .previous_mru(id)
            .or_else(|| self.working_set.step_strip(id, 1))
            .filter(|&r| r != id);

        self.working_set.remove_buffer(id);

        // Close any inactive split panes displaying `id`.
        let panes_to_drop: Vec<PaneId> = self
            .other_panes
            .iter()
            .filter(|p| p.buf_id == id)
            .map(|p| p.id)
            .collect();
        for pid in panes_to_drop {
            self.arrangement.remove(pid);
            self.other_panes.retain(|p| p.id != pid);
        }
        if self.other_panes.is_empty() {
            self.zoomed = false;
        }

        if id == self.active_buf_id {
            if let Some(next_id) = replacement {
                if let Some(pid) = self
                    .other_panes
                    .iter()
                    .find(|p| p.buf_id == next_id)
                    .map(|p| p.id)
                {
                    // Close the active pane if split, or promote `pid`.
                    if self.is_split() {
                        self.arrangement.remove(self.active_id);
                        let idx = self
                            .other_panes
                            .iter()
                            .position(|p| p.id == pid)
                            .unwrap_or(0);
                        let next = self.other_panes.swap_remove(idx);
                        self.active_id = next.id;
                        self.active_buf_id = next.buf_id;
                        self.doc = next.doc;
                        self.caret = next.caret;
                        self.anchor = next.anchor;
                        self.extra_cursors = next.extra_cursors;
                        self.preferred_x_px = next.preferred_x_px;
                        self.viewport = next.viewport;
                        self.search_matches = next.search_matches;
                        self.active_match = next.active_match;
                        if self.other_panes.is_empty() {
                            self.zoomed = false;
                        }
                    } else {
                        self.install_buffer_in_active_pane(next_id);
                    }
                } else {
                    self.install_buffer_in_active_pane(next_id);
                }
                self.working_set.touch_mru(self.active_buf_id);
            } else {
                // Closing the last buffer resets cleanly to a fresh untitled buffer.
                let fresh = self
                    .working_set
                    .alloc_buffer(None, "Untitled".to_string(), false);
                self.working_set.register_buffer(fresh, OpenMode::Keep);
                self.active_buf_id = fresh;
                self.doc = Document::new_untitled();
                self.caret = 0;
                self.anchor = 0;
                self.extra_cursors.clear();
                self.preferred_x_px = None;
                self.viewport.reset_for_document();
                self.viewport.word_wrap = self.effective_word_wrap(None);
                self.search_matches.clear();
                self.active_match = None;
                self.working_set.touch_mru(fresh);
            }
        }
        self.recompute_layout();
        self.sync_title(host);
        self.on_active_doc_git_changed(host);
        if had_draft {
            let _ = self.sync_backups_now();
        }
        self.save_session(host);
        if had_draft || had_persisted_undo {
            self.gc_undo_now();
        }
        self.mark_dirty();
        host.request_redraw();
    }

    fn refresh_pins_overlay(&mut self, keep_selected_id: Option<u32>) {
        self.sync_active_buffer_meta();
        let others = self.other_pane_buf_ids();
        let entries =
            self.working_set
                .to_pin_entries(self.active_buf_id, &others, self.sidebar.root());
        if self.pins_overlay.visible {
            self.pins_overlay.refresh(entries, keep_selected_id);
        } else {
            self.pins_overlay.open(entries);
        }
    }

    pub fn open_path_or_dir(
        &mut self,
        path: &Path,
        host: &mut dyn PlatformHost,
    ) -> Result<(), String> {
        if let Ok(st) = self.fs.stat(path) {
            if st.is_dir {
                self.open_folder(path, host);
                return Ok(());
            }
        }
        self.open_file(path, host)
    }

    pub fn selection(&self) -> Option<(u64, u64)> {
        if self.anchor == self.caret {
            None
        } else if self.anchor < self.caret {
            Some((self.anchor, self.caret))
        } else {
            Some((self.caret, self.anchor))
        }
    }

    pub fn selected_text(&mut self) -> Option<String> {
        let (a, b) = self.selection()?;
        let bytes = self.doc.read_range(a, (b - a) as usize);
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }

    pub fn mark_dirty(&mut self) {
        self.dirty_frame = true;
        self.framebuffer.dirty.mark_full();
    }

    pub fn mark_dirty_rect(&mut self, rect: PixelRect) {
        if rect.is_empty() {
            return;
        }
        self.dirty_frame = true;
        self.framebuffer.dirty.mark_rect(rect);
    }

    pub fn is_dirty_frame(&self) -> bool {
        self.dirty_frame
    }

    pub fn set_notice(&mut self, msg: impl Into<String>, is_error: bool) {
        self.notice = Some((msg.into(), is_error, self.now_ms + 3_500));
        self.mark_dirty();
    }

    pub fn sync_title(&self, host: &mut dyn PlatformHost) {
        let name = self.doc.file_name();
        let title = if self.doc.is_dirty() {
            format!("{name} — Edited")
        } else {
            name.to_string()
        };
        host.set_title(&title);
    }

    pub fn is_split(&self) -> bool {
        !self.other_panes.is_empty()
    }

    /// Number of visible panes (1–4).
    pub fn pane_count(&self) -> usize {
        self.arrangement.len()
    }

    /// Reading-order index (TL, TR, BL, BR) of the active pane.
    pub fn active_pane_index(&self) -> usize {
        self.arrangement.index_of(self.active_id).unwrap_or(0)
    }

    fn alloc_pane_id(&mut self) -> PaneId {
        let id = self.next_pane_id;
        self.next_pane_id = self.next_pane_id.wrapping_add(1).max(1);
        id
    }

    /// Build a fresh inactive pane, opening `path` (or the active file when `None`).
    fn make_pane(&mut self, path: Option<&Path>) -> Result<PaneState, String> {
        let id = self.alloc_pane_id();
        if let Some(raw_p) = path {
            let canonical = self
                .fs
                .canonicalize(raw_p)
                .unwrap_or_else(|_| raw_p.to_path_buf());
            if let Some(existing_id) = self.working_set.find_by_path(&canonical) {
                self.working_set.graduate_preview(existing_id);
                return self.make_pane_for_buffer(id, existing_id);
            }
            let (doc, draft_id_opt, view_opt, _, undo_sig) = self.open_doc_or_draft(&canonical)?;
            let is_dirty = doc.is_dirty();
            let doc_gen = doc.generation();
            let doc_path = doc.path().map(Path::to_path_buf).or(Some(canonical));
            let fname = doc.file_name().to_string();
            let buf_id = self.working_set.alloc_buffer(doc_path, fname, is_dirty);
            if let Some(did) = draft_id_opt {
                self.working_set.set_draft_state(buf_id, Some(did), doc_gen);
            }
            self.working_set.set_undo_sig(buf_id, undo_sig);
            self.working_set.register_buffer(buf_id, OpenMode::Keep);
            let mut pane = PaneState::new_from_font(
                id,
                buf_id,
                self.viewport.font_size_pt,
                self.effective_word_wrap(doc.path()),
            );
            pane.doc = doc;
            pane.sync_view_mode(None);
            if let Some(view) = view_opt {
                Self::apply_view_pos(
                    &mut pane.doc,
                    &mut pane.caret,
                    &mut pane.anchor,
                    &mut pane.viewport.scroll_top_line,
                    &mut pane.viewport.scroll_sub_y_px,
                    &mut pane.viewport.scroll_x_px,
                    view,
                );
            }
            return Ok(pane);
        }
        // Splitting without an explicit path opens a view of the active buffer.
        self.make_pane_for_buffer(id, self.active_buf_id)
    }

    fn make_pane_for_buffer(&mut self, pane_id: PaneId, buf_id: BufferId) -> Result<PaneState, String> {
        if let Some(parked) = self.working_set.take_parked(buf_id) {
            let wrap = self.effective_word_wrap(parked.doc.path());
            let mut pane = PaneState::new_from_font(pane_id, buf_id, self.viewport.font_size_pt, wrap);
            pane.doc = parked.doc;
            pane.caret = Self::snap_doc_offset(&mut pane.doc, parked.caret);
            pane.anchor = Self::snap_doc_offset(&mut pane.doc, parked.anchor);
            pane.preferred_x_px = parked.preferred_x_px;
            pane.viewport.scroll_top_line = parked.scroll_top_line;
            pane.viewport.scroll_sub_y_px = parked.scroll_sub_y_px;
            pane.viewport.scroll_x_px = parked.scroll_x_px;
            let explicit = self.working_set.get_meta(buf_id).and_then(|m| m.view_mode);
            pane.sync_view_mode(explicit);
            return Ok(pane);
        }
        let path_opt = if buf_id == self.active_buf_id {
            self.doc.path().map(Path::to_path_buf)
        } else {
            self.working_set
                .get_meta(buf_id)
                .and_then(|m| m.path.clone())
        };
        let mut pane = PaneState::new_from_font(
            pane_id,
            buf_id,
            self.viewport.font_size_pt,
            self.effective_word_wrap(path_opt.as_deref()),
        );
        if buf_id == self.active_buf_id && self.doc.is_dirty() {
            let text = self.doc.to_string_lossy();
            let mut doc = Document::from_unsaved_draft(
                &text,
                self.doc.path().map(Path::to_path_buf),
                self.doc.rev(),
                self.doc.has_bom(),
                self.doc.eol(),
            );
            doc.set_language(self.doc.language());
            pane.doc = doc;
        } else if let Some(sec_dirty) = self
            .other_panes
            .iter_mut()
            .find(|p| p.buf_id == buf_id && p.doc.is_dirty())
            .map(|p| {
                (
                    p.doc.to_string_lossy(),
                    p.doc.path().map(Path::to_path_buf),
                    p.doc.rev(),
                    p.doc.has_bom(),
                    p.doc.eol(),
                    p.doc.language(),
                )
            })
        {
            let (text, p_opt, rev, bom, eol, lang) = sec_dirty;
            let mut doc = Document::from_unsaved_draft(&text, p_opt, rev, bom, eol);
            doc.set_language(lang);
            pane.doc = doc;
        } else if let Some(p) = path_opt {
            let (doc, _, _, _, _) = self.open_doc_or_draft(&p)?;
            pane.doc = doc;
        } else if let Some(did) = self.working_set.get_meta(buf_id).and_then(|m| m.draft_id) {
            if let Some((doc, _, _)) = self.open_untitled_draft(did) {
                pane.doc = doc;
            }
        }
        pane.viewport.word_wrap = self.effective_word_wrap(pane.doc.path());
        let explicit = self.working_set.get_meta(buf_id).and_then(|m| m.view_mode);
        pane.sync_view_mode(explicit);
        Ok(pane)
    }

    /// Create a new pane at `zone` of pane `target` and focus it.
    /// Returns `false` (with a quiet notice) when the grid is full or the zone is impossible.
    pub fn split_pane_at(
        &mut self,
        target: PaneId,
        zone: DropZone,
        path: Option<&Path>,
        host: &mut dyn PlatformHost,
    ) -> bool {
        if !self.arrangement.can_insert(target, zone) {
            if self.arrangement.is_full() {
                self.set_notice(format!("Maximum of {MAX_PANES} panes"), false);
            }
            return false;
        }
        let pane = match self.make_pane(path) {
            Ok(p) => p,
            Err(e) => {
                self.set_notice(e, true);
                return false;
            }
        };
        let id = pane.id;
        let buf_id = pane.buf_id;
        self.zoomed = false;
        self.arrangement.insert(target, zone, id);
        self.other_panes.push(pane);
        self.focus_pane_id(id, host);
        self.working_set.touch_mru(buf_id);
        self.recompute_layout();
        self.save_session(host);
        self.mark_dirty();
        host.request_redraw();
        true
    }

    /// Create a new split pane displaying an existing buffer `buf_id` (used by tab drag-to-split
    /// and `⌘Enter` / `⌃V` in the Pinned & Open Files overlay).
    pub fn split_buffer_at(
        &mut self,
        target: PaneId,
        zone: DropZone,
        buf_id: BufferId,
        host: &mut dyn PlatformHost,
    ) -> bool {
        if !self.arrangement.can_insert(target, zone) {
            if self.arrangement.is_full() {
                self.set_notice(format!("Maximum of {MAX_PANES} panes"), false);
            }
            return false;
        }
        let pane_id = self.alloc_pane_id();
        let pane = match self.make_pane_for_buffer(pane_id, buf_id) {
            Ok(p) => p,
            Err(e) => {
                self.set_notice(e, true);
                return false;
            }
        };
        self.working_set.graduate_preview(buf_id);
        self.zoomed = false;
        self.arrangement.insert(target, zone, pane_id);
        self.other_panes.push(pane);
        self.focus_pane_id(pane_id, host);
        self.working_set.touch_mru(buf_id);
        self.recompute_layout();
        self.save_session(host);
        self.mark_dirty();
        host.request_redraw();
        true
    }

    /// Split the active pane to the right (falling back to below once two columns exist).
    pub fn split_pane_with(&mut self, path: Option<&Path>, host: &mut dyn PlatformHost) {
        let a = self.active_id;
        let zone = if self.arrangement.can_insert(a, DropZone::Right) {
            DropZone::Right
        } else {
            DropZone::Bottom
        };
        self.split_pane_at(a, zone, path, host);
    }

    /// Split the active pane downwards (falling back to the right when its column is full).
    pub fn split_pane_down(&mut self, path: Option<&Path>, host: &mut dyn PlatformHost) {
        let a = self.active_id;
        let zone = if self.arrangement.can_insert(a, DropZone::Bottom) {
            DropZone::Bottom
        } else {
            DropZone::Right
        };
        self.split_pane_at(a, zone, path, host);
    }

    /// Close the active split pane immediately, parking its buffer safely in the Working-Set Strip
    /// and focusing the pane that takes over its space.
    pub fn close_split(&mut self, host: &mut dyn PlatformHost) {
        if self.other_panes.is_empty() {
            return;
        }
        self.sync_active_buffer_meta();
        let closing_buf_id = self.active_buf_id;
        let old_frame = self.layout.grid.get(self.active_id).map(|r| r.frame);
        self.park_active_into_pool(false);
        self.arrangement.remove(self.active_id);
        if self.other_panes.len() <= 1 {
            self.zoomed = false;
        }
        self.recompute_layout();
        // Prefer the pane that now covers the centre of the closed pane's old area.
        let heir = old_frame
            .and_then(|f| self.layout.grid.pane_at(f.x + f.w / 2, f.y + f.h / 2).map(|r| r.id))
            .filter(|id| self.other_panes.iter().any(|p| p.id == *id))
            .unwrap_or(self.other_panes[0].id);
        let idx = self.other_panes.iter().position(|p| p.id == heir).unwrap_or(0);
        let next = self.other_panes.swap_remove(idx);
        self.active_id = next.id;
        self.active_buf_id = next.buf_id;
        self.doc = next.doc;
        self.caret = next.caret;
        self.anchor = next.anchor;
        self.extra_cursors = next.extra_cursors;
        self.preferred_x_px = next.preferred_x_px;
        self.viewport = next.viewport;
        self.search_matches = next.search_matches;
        self.active_match = next.active_match;
        // If the closed pane shared the same `buf_id` as the promoted pane and had unsaved edits
        // while the promoted pane was clean, carry those edits forward so they are never orphaned!
        if self.active_buf_id == closing_buf_id {
            if let Some(parked) = self.working_set.take_parked(closing_buf_id) {
                if parked.doc.is_dirty() && !self.doc.is_dirty() {
                    self.doc = parked.doc;
                    self.caret = Self::snap_doc_offset(&mut self.doc, parked.caret);
                    self.anchor = Self::snap_doc_offset(&mut self.doc, parked.anchor);
                    self.extra_cursors.clear();
                    self.preferred_x_px = parked.preferred_x_px;
                    self.viewport.scroll_top_line = parked.scroll_top_line;
                    self.viewport.scroll_sub_y_px = parked.scroll_sub_y_px;
                    self.viewport.scroll_x_px = parked.scroll_x_px;
                }
            }
        }
        self.working_set.touch_mru(self.active_buf_id);
        if self.find_bar.visible {
            self.refresh_search();
        }
        self.recompute_layout();
        self.sync_title(host);
        self.on_active_doc_git_changed(host);
        self.save_session(host);
        self.mark_dirty();
        host.request_redraw();
    }

    /// Close the active split pane (its buffer stays safely parked in the Working-Set Strip).
    pub fn request_close_active_pane(&mut self, host: &mut dyn PlatformHost) {
        if self.other_panes.is_empty() {
            return;
        }
        self.close_split(host);
    }

    /// Swap the active pane with its neighbour (right/left first, then below/above).
    pub fn swap_panes(&mut self, host: &mut dyn PlatformHost) {
        let a = self.active_id;
        let grid = self.layout.grid;
        let other = [Direction::Right, Direction::Left, Direction::Down, Direction::Up]
            .iter()
            .find_map(|d| self.arrangement.neighbor(&grid, a, *d));
        if let Some(b) = other {
            self.arrangement.swap(a, b);
            self.recompute_layout();
            self.save_session(host);
            self.mark_dirty();
            host.request_redraw();
        }
    }

    /// Move the active pane next to (or swap with, for `Center`) the pane at index `target_idx`.
    pub fn move_pane(&mut self, src: PaneId, target: PaneId, zone: DropZone, host: &mut dyn PlatformHost) -> bool {
        let ok = self.arrangement.move_pane(src, target, zone);
        if ok {
            self.recompute_layout();
            self.save_session(host);
            self.mark_dirty();
            host.request_redraw();
        }
        ok
    }

    /// Focus the pane at reading-order index `idx` (TL=0, TR=1, BL=2, BR=3).
    pub fn focus_pane(&mut self, idx: usize, host: &mut dyn PlatformHost) {
        if let Some(id) = self.arrangement.id_at_index(idx) {
            self.focus_pane_id(id, host);
        }
    }

    /// Focus the spatial neighbour of the active pane in `dir`.
    pub fn focus_direction(&mut self, dir: Direction, host: &mut dyn PlatformHost) {
        let grid = self.layout.grid;
        if let Some(id) = self.arrangement.neighbor(&grid, self.active_id, dir) {
            self.focus_pane_id(id, host);
        }
    }

    /// Cycle focus through panes in reading order.
    pub fn focus_next_pane(&mut self, host: &mut dyn PlatformHost) {
        let n = self.arrangement.len();
        if n > 1 {
            let next = (self.active_pane_index() + 1) % n;
            self.focus_pane(next, host);
        }
    }

    /// Switch focus to pane `id` in O(1) by swapping its state with the active fields.
    pub fn focus_pane_id(&mut self, id: PaneId, host: &mut dyn PlatformHost) {
        if id == self.active_id {
            return;
        }
        let Some(i) = self.other_panes.iter().position(|p| p.id == id) else {
            return;
        };
        let prev_active = self.layout.grid.get(self.active_id).map(|r| r.frame);
        let other = &mut self.other_panes[i];
        std::mem::swap(&mut self.doc, &mut other.doc);
        std::mem::swap(&mut self.caret, &mut other.caret);
        std::mem::swap(&mut self.anchor, &mut other.anchor);
        std::mem::swap(&mut self.extra_cursors, &mut other.extra_cursors);
        std::mem::swap(&mut self.preferred_x_px, &mut other.preferred_x_px);
        std::mem::swap(&mut self.viewport, &mut other.viewport);
        std::mem::swap(&mut self.view_mode, &mut other.view_mode);
        std::mem::swap(&mut self.specialized_view, &mut other.specialized_view);
        std::mem::swap(&mut self.search_matches, &mut other.search_matches);
        std::mem::swap(&mut self.active_match, &mut other.active_match);
        std::mem::swap(&mut self.active_id, &mut other.id);
        std::mem::swap(&mut self.active_buf_id, &mut other.buf_id);
        self.working_set.touch_mru(self.active_buf_id);
        if self.find_bar.visible {
            self.refresh_search();
        }
        self.recompute_layout();
        self.sync_title(host);
        self.on_active_doc_git_changed(host);
        self.save_session(host);
        // Only the two affected panes (headers + carets), the top tab strip, and the status bar change.
        if let Some(f) = prev_active {
            self.mark_dirty_rect(f);
        }
        if let Some(r) = self.layout.grid.get(self.active_id) {
            self.mark_dirty_rect(r.frame);
        }
        self.mark_dirty_rect(self.layout.tab_strip);
        self.mark_dirty_rect(self.layout.status_bar);
        host.request_redraw();
    }

    /// Reconcile responsive sidebar auto-minimize on very narrow windows without fighting
    /// explicit user choices.
    fn sync_sidebar_responsive(&mut self) {
        let width_pt = self.framebuffer.width as f32 / self.framebuffer.scale.max(1.0);
        let is_narrow = width_pt < SIDEBAR_AUTO_MINIMIZE_WIDTH_PT;
        if !is_narrow {
            self.sidebar_manual_override_small = false;
            self.sidebar_auto_minimized = false;
            self.sidebar.set_visible(self.sidebar_user_visible);
        } else if self.sidebar_user_visible && !self.sidebar_manual_override_small {
            self.sidebar_auto_minimized = true;
            self.sidebar.set_visible(false);
        } else {
            self.sidebar_auto_minimized = false;
            self.sidebar
                .set_visible(self.sidebar_user_visible && self.sidebar_manual_override_small);
        }
    }

    pub fn is_sidebar_auto_minimized(&self) -> bool {
        self.sidebar_auto_minimized
    }

    pub fn set_sidebar_visible_user(&mut self, visible: bool, host: &mut dyn PlatformHost) {
        self.sidebar_user_visible = visible;
        let width_pt = self.framebuffer.width as f32 / self.framebuffer.scale.max(1.0);
        if visible && width_pt < SIDEBAR_AUTO_MINIMIZE_WIDTH_PT {
            self.sidebar_manual_override_small = true;
            self.sidebar_auto_minimized = false;
        } else {
            self.sidebar_manual_override_small = false;
            self.sidebar_auto_minimized = false;
        }
        self.sidebar.set_visible(visible);
        self.save_preferences(host);
        self.recompute_layout();
        self.mark_dirty();
        host.request_redraw();
    }

    pub fn toggle_sidebar(&mut self, host: &mut dyn PlatformHost) {
        let next = !self.sidebar.is_visible();
        self.set_sidebar_visible_user(next, host);
    }

    pub fn focus_sidebar(&mut self, host: &mut dyn PlatformHost) {
        if self.sidebar.is_visible() && self.sidebar.is_focused() {
            self.sidebar.set_focused(false);
            self.mark_dirty();
            host.request_redraw();
            return;
        }
        if !self.sidebar.is_visible() {
            self.set_sidebar_visible_user(true, host);
        }
        self.sidebar.set_focused(true);
        self.find_bar.find_input.focused = false;
        self.find_bar.replace_input.focused = false;
        if self.sidebar.selected().is_none() {
            if let Some(p) = self.doc.path().map(Path::to_path_buf) {
                self.sidebar.reveal(self.fs.as_ref(), &p);
            }
            if self.sidebar.selected().is_none() {
                if let Some(first) = self.sidebar.rows().first().map(|r| r.path.clone()) {
                    self.sidebar.set_selected(Some(first));
                }
            }
        }
        self.mark_dirty();
        host.request_redraw();
    }

    pub fn set_sidebar_side(&mut self, side: SidebarSide, host: &mut dyn PlatformHost) {
        self.sidebar.set_side(side);
        self.save_preferences(host);
        self.recompute_layout();
        self.mark_dirty();
        host.request_redraw();
    }

    pub fn set_sidebar_width_pt(&mut self, width_pt: f32, host: &mut dyn PlatformHost) {
        if !width_pt.is_finite() {
            return;
        }
        self.sidebar.set_width_pt(width_pt);
        self.save_preferences(host);
        self.recompute_layout();
        self.mark_dirty();
        host.request_redraw();
    }

    pub fn set_pane_col_ratio(&mut self, ratio: f32, host: &mut dyn PlatformHost) {
        self.arrangement.set_col_ratio(ratio);
        self.recompute_layout();
        self.save_session(host);
        self.mark_dirty();
        host.request_redraw();
    }

    pub fn set_pane_row_ratio(&mut self, col: usize, ratio: f32, host: &mut dyn PlatformHost) {
        self.arrangement.set_row_ratio(col, ratio);
        self.recompute_layout();
        self.save_session(host);
        self.mark_dirty();
        host.request_redraw();
    }

    pub fn reset_pane_ratios(&mut self, host: &mut dyn PlatformHost) {
        self.arrangement.reset_ratios();
        self.recompute_layout();
        self.save_session(host);
        self.mark_dirty();
        host.request_redraw();
    }

    pub fn toggle_sidebar_side(&mut self, host: &mut dyn PlatformHost) {
        let next = self.sidebar.side().toggle();
        self.set_sidebar_side(next, host);
    }

    pub fn recompute_layout(&mut self) {
        let w = self.framebuffer.width as i32;
        let h = self.framebuffer.height as i32;
        let scale = self.framebuffer.scale;

        self.sync_sidebar_responsive();

        let status_h = status_bar_height_px(scale);
        let main_h = (h - status_h).max(0);
        let sidebar_w = if self.sidebar.is_visible() {
            (self.sidebar.width_pt() * scale)
                .round()
                .min((w as f32 - 220.0 * scale).max(0.0)) as i32
        } else {
            0
        };
        let editor_w = (w - sidebar_w).max(0);
        let (sidebar, editor_x) = match self.sidebar.side() {
            SidebarSide::Left => (PixelRect::new(0, 0, sidebar_w, main_h), sidebar_w),
            SidebarSide::Right => (PixelRect::new(editor_w, 0, sidebar_w, main_h), 0),
        };

        let strip_h = tab_strip_height_px(scale);
        let tab_strip = PixelRect::new(editor_x, 0, editor_w, strip_h);

        let find_h = self.find_bar.height_px(scale);
        let find_bar = PixelRect::new(editor_x, tab_strip.bottom(), editor_w, find_h);

        let goto_h = self.goto_line.height_px(scale);
        let goto_bar = PixelRect::new(editor_x, find_bar.bottom(), editor_w, goto_h);

        let vp_y = goto_bar.bottom();
        let vp_h = (main_h - vp_y).max(0);
        let pane_area = PixelRect::new(editor_x, vp_y, editor_w, vp_h);
        let grid = if self.zoomed && self.is_split() {
            self.arrangement.layout_zoomed(pane_area, self.active_id)
        } else {
            self.arrangement.layout(pane_area, scale)
        };
        let viewport = grid.get(self.active_id).map(|r| r.body).unwrap_or(pane_area);

        let status_bar = PixelRect::new(0, main_h, w, status_h);

        self.layout = AppLayout {
            sidebar,
            tab_strip,
            find_bar,
            goto_bar,
            viewport,
            grid,
            status_bar,
        };
    }

    /// Render into the owned CPU `Framebuffer` (used by headless tests & PNG snapshots).
    pub fn render(&mut self, rasterizer: &mut dyn GlyphRasterizer) -> bool {
        if !self.dirty_frame {
            return false;
        }
        self.framebuffer.ensure_pixels();
        // Move the pixel Vec out for the paint (no allocation) so `self` stays mutably borrowable.
        let mut pixels = std::mem::take(&mut self.framebuffer.pixels);
        let surf = SurfaceMut {
            width: self.framebuffer.width,
            height: self.framebuffer.height,
            stride: self.framebuffer.width as usize,
            scale: self.framebuffer.scale,
            pixels: &mut pixels,
        };
        let painted = self.render_into(surf, rasterizer);
        self.framebuffer.pixels = pixels;
        painted
    }

    /// Zero-copy render directly into an OS-owned surface (e.g. a locked macOS `IOSurface`).
    /// Never allocates a CPU framebuffer copy!
    pub fn render_into(
        &mut self,
        surf: SurfaceMut<'_>,
        rasterizer: &mut dyn GlyphRasterizer,
    ) -> bool {
        self.render_into_with_damage(surf, rasterizer, PixelRect::ZERO, false)
            .is_some()
    }

    /// Zero-copy render with swapchain buffer-age damage tracking.
    ///
    /// - `extra_dirty`: damage accumulated on this swapchain buffer slot since it was last painted.
    /// - `force_full`: force a full-surface paint (newly allocated, resized, or purged surface).
    /// Returns `Some(painted_rect)` when pixels were written, or `None` if nothing needed painting.
    pub fn render_into_with_damage(
        &mut self,
        surf: SurfaceMut<'_>,
        rasterizer: &mut dyn GlyphRasterizer,
        extra_dirty: PixelRect,
        force_full: bool,
    ) -> Option<PixelRect> {
        if !self.dirty_frame && !force_full {
            return None;
        }
        self.framebuffer.width = surf.width;
        self.framebuffer.height = surf.height;
        self.framebuffer.scale = surf.scale;
        self.recompute_layout();

        let full_bounds = surf.bounds();
        let app_dirty = if self.framebuffer.dirty.is_full()
            || self.confirm_modal.visible
            || self.palette.is_open()
            || self.shortcuts.visible
            || self.pins_overlay.visible
            || self.context_menu.is_open()
            || self.toast.visible
        {
            full_bounds
        } else {
            self.framebuffer.dirty.bounding_rect(full_bounds)
        };
        let effective_clip = if force_full {
            full_bounds
        } else {
            app_dirty.union(extra_dirty).intersect(full_bounds)
        };
        if effective_clip.is_empty() {
            self.framebuffer.dirty.clear();
            self.dirty_frame = false;
            return None;
        }

        self.sync_active_buffer_meta();
        let theme = self.active_theme();
        let layout = self.layout;
        let (caret_line, caret_col) = self.doc.byte_to_line_col(self.caret);
        let sel = self.selection();
        let sel_bytes = sel.map(|(a, b)| (b - a) as usize).unwrap_or(0);
        let notice = self.notice.as_ref().map(|(m, e, _)| (m.as_str(), *e));
        let doc_focused = self.window_focused
            && !self.confirm_modal.visible
            && !self.palette.is_open()
            && !self.shortcuts.visible
            && !self.pins_overlay.visible
            && !self.context_menu.is_open()
            && !self.sidebar.is_focused()
            && !self.find_bar.is_focused()
            && !self.goto_line.visible;
        self.viewport.block_caret = self.vim.uses_block_caret();
        if self.extra_cursors.is_empty() {
            self.viewport.extra_cursors.clear();
        } else {
            self.viewport.extra_cursors.clear();
            self.viewport
                .extra_cursors
                .extend_from_slice(&self.extra_cursors);
        }
        for sec in &mut self.other_panes {
            sec.viewport.block_caret = false;
            sec.viewport.extra_cursors.clear();
        }
        let matching_brackets = if sel.is_none() && doc_focused {
            self.doc.find_matching_bracket(self.caret)
        } else {
            None
        };

        let mut painter = Painter::from_surface(surf);
        painter.push_clip(effective_clip);

        // 1. Sidebar (with quiet pinned `1..9` badges, `•` dirty dots, and Git status cues!)
        if !layout.sidebar.intersect(effective_clip).is_empty() {
            self.sidebar.set_prompt_caret_visible(self.caret_visible);
            let ws = &self.working_set;
            let gs = &self.git_status;
            self.sidebar.draw_with_badges(
                &mut painter,
                layout.sidebar,
                &theme,
                &mut self.atlas,
                rasterizer,
                |path| SidebarBadge {
                    pin_slot: ws.pin_slot_for_path(path),
                    dirty: ws.is_dirty_path(path),
                    git_status: gs.file_status(path),
                    git_dir_dirty: gs.dir_has_changes(path),
                },
            );
        }

        // 1b. Unified Top Working-Set Strip (numbered `1..9` pins + Open/Preview tabs)
        if !layout.tab_strip.intersect(effective_clip).is_empty() {
            let other_ids = self.other_pane_buf_ids();
            let tab_items = self.working_set.to_tab_items(self.active_buf_id, &other_ids);
            let is_split = self.is_split();
            let merge_active = (!is_split || self.zoomed)
                && !self.find_bar.visible
                && !self.goto_line.visible;
            let drop_ix = self
                .drag
                .as_ref()
                .filter(|d| d.started)
                .and_then(|d| d.strip_drop.map(|(_, ix)| ix));
            let minimized_sidebar_side = (!self.sidebar.is_visible()).then_some(self.sidebar.side());
            // Show the quiet File-Type View toggle pill in the Tab Strip when 1 pane (or zoomed);
            // in split mode, each matching pane's 24pt header displays its own independent toggle!
            let view_toggle_label = if !is_split || self.zoomed {
                self.active_view_toggle_label()
            } else {
                None
            };
            self.tab_strip.draw(
                &mut painter,
                layout.tab_strip,
                &tab_items,
                is_split,
                self.zoomed,
                merge_active,
                drop_ix,
                minimized_sidebar_side,
                view_toggle_label,
                &theme,
                &mut self.atlas,
                rasterizer,
            );
        }

        // 2. Find / Replace bar
        if !layout.find_bar.intersect(effective_clip).is_empty() {
            self.find_bar.draw(
                &mut painter,
                layout.find_bar,
                &theme,
                &mut self.atlas,
                rasterizer,
                self.caret_visible,
            );
        }

        // 3. Go-To-Line bar
        if !layout.goto_bar.intersect(effective_clip).is_empty() {
            self.goto_line.draw(
                &mut painter,
                layout.goto_bar,
                &theme,
                &mut self.atlas,
                rasterizer,
                self.caret_visible,
            );
        }

        // 4. Document viewport(s) — 1 to 4 panes in a ≤ 2 × 2 grid (or 1 zoomed fullscreen pane).
        let show_pane_headers = !self.other_panes.is_empty() && !self.zoomed;
        for pr in layout.grid.panes() {
            let pr = *pr;
            if pr.frame.intersect(effective_clip).is_empty() {
                continue;
            }
            if pr.id == self.active_id {
                if show_pane_headers && !pr.header.intersect(effective_clip).is_empty() {
                    let toggle_lbl = self.active_view_toggle_label();
                    draw_pane_header(
                        &mut painter,
                        pr.header,
                        self.doc.file_name(),
                        self.doc.is_dirty(),
                        true,
                        toggle_lbl,
                        &theme,
                        &mut self.atlas,
                        rasterizer,
                    );
                }
                if !pr.body.intersect(effective_clip).is_empty() {
                    if self.is_markdown_live_active() {
                        if self.specialized_view.is_none() {
                            self.specialized_view = Some(SpecializedView::new(FileViewKind::Markdown));
                        }
                        if let Some(SpecializedView::Markdown(ref mut md)) = self.specialized_view {
                            md.draw(
                                &mut painter,
                                pr.body,
                                &mut self.doc,
                                &mut self.viewport,
                                self.anchor,
                                self.caret,
                                self.caret_visible,
                                doc_focused,
                                &self.search_matches,
                                self.active_match,
                                Some(&self.ime),
                                &theme,
                                &mut self.atlas,
                                rasterizer,
                            );
                        }
                    } else {
                        self.viewport.draw(
                            &mut painter,
                            pr.body,
                            &mut self.doc,
                            self.caret,
                            sel,
                            &self.search_matches,
                            self.active_match,
                            matching_brackets,
                            &self.ime,
                            self.caret_visible,
                            doc_focused,
                            &theme,
                            &mut self.atlas,
                            rasterizer,
                        );
                    }
                    self.ime.caret_rect_px = self.viewport.last_caret_rect;
                }
            } else if let Some(sec) = self.other_panes.iter_mut().find(|p| p.id == pr.id) {
                if show_pane_headers && !pr.header.intersect(effective_clip).is_empty() {
                    let toggle_lbl = sec.view_toggle_label();
                    draw_pane_header(
                        &mut painter,
                        pr.header,
                        sec.doc.file_name(),
                        sec.doc.is_dirty(),
                        false,
                        toggle_lbl,
                        &theme,
                        &mut self.atlas,
                        rasterizer,
                    );
                }
                if !pr.body.intersect(effective_clip).is_empty() {
                    if sec.is_markdown_live_active() {
                        if sec.specialized_view.is_none() {
                            sec.specialized_view = Some(SpecializedView::new(FileViewKind::Markdown));
                        }
                        if let Some(SpecializedView::Markdown(ref mut md)) = sec.specialized_view {
                            md.draw(
                                &mut painter,
                                pr.body,
                                &mut sec.doc,
                                &mut sec.viewport,
                                sec.anchor,
                                sec.caret,
                                false,
                                false,
                                &sec.search_matches,
                                sec.active_match,
                                None,
                                &theme,
                                &mut self.atlas,
                                rasterizer,
                            );
                        }
                    } else {
                        let sec_sel = sec.selection();
                        sec.viewport.draw(
                            &mut painter,
                            pr.body,
                            &mut sec.doc,
                            sec.caret,
                            sec_sel,
                            &sec.search_matches,
                            sec.active_match,
                            None,
                            &ImeComposition::default(),
                            false,
                            false,
                            &theme,
                            &mut self.atlas,
                            rasterizer,
                        );
                    }
                }
            }
        }
        // Crisp 1px hairline dividers + quiet centered drag handles between columns / rows.
        for d in layout.grid.dividers() {
            let active = self.hovered_divider == Some(d.axis)
                || self.dragging_divider.is_some_and(|dd| dd.axis == d.axis);
            let pad = (4.0 * painter.scale()).round() as i32;
            let hit_band = PixelRect::new(
                d.rect.x - pad,
                d.rect.y - pad,
                d.rect.w + 2 * pad,
                d.rect.h + 2 * pad,
            );
            if !hit_band.intersect(effective_clip).is_empty() {
                draw_pane_divider(&mut painter, *d, active, &theme);
            }
        }

        // 5. Status bar
        if !layout.status_bar.intersect(effective_clip).is_empty() {
            let vim_badge_owned = self.vim.status_badge();
            let view_mode_tag = self
                .active_file_view_kind()
                .map(|k| k.status_tag(self.view_mode));
            let status_data = StatusBarData {
                file_label: self.doc.file_name(),
                dirty: self.doc.is_dirty(),
                line_1based: caret_line + 1,
                col_1based: caret_col + 1,
                selection_bytes: sel_bytes,
                extra_cursor_count: self.extra_cursors.len(),
                language: self.doc.language(),
                eol: self.doc.eol(),
                word_wrap: self.viewport.word_wrap,
                theme_pref: self.theme_pref,
                notice,
                vim_badge: vim_badge_owned.as_deref(),
                git_branch: self.git_branch.as_deref(),
                view_mode_tag,
            };
            draw_status_bar(
                &mut painter,
                layout.status_bar,
                &status_data,
                &theme,
                &mut self.atlas,
                rasterizer,
            );
        }

        // 5b. Drag-and-drop preview: exact post-drop rect + floating label chip.
        if let Some(drag) = self.drag.as_ref().filter(|d| d.started) {
            let (plan, chip) = (drag.plan, drag.chip);
            let (name, action) = self.drag_labels();
            draw_drag_overlay(
                &mut painter,
                plan.map(|p| p.preview),
                chip,
                &name,
                &action,
                &theme,
                &mut self.atlas,
                rasterizer,
            );
        }

        // 5b2. Quiet Gmail-style floating action toast (bottom-left of editor viewport).
        if self.toast.visible {
            let toast_bounds = if !layout.viewport.is_empty() {
                layout.viewport
            } else {
                full_bounds
            };
            self.toast.draw(
                &mut painter,
                toast_bounds,
                &theme,
                &mut self.atlas,
                rasterizer,
            );
        }

        // 5c. Optional custom-drawn context menu (sidebar, tab strip, or split-pane header).
        if self.context_menu.is_open() {
            self.context_menu.draw(
                &mut painter,
                full_bounds,
                &theme,
                &mut self.atlas,
                rasterizer,
            );
        }

        // 6. Optional Quick Open / Project Search palette overlay.
        if self.palette.is_open() {
            self.palette.draw(
                &mut painter,
                full_bounds,
                &theme,
                &mut self.atlas,
                rasterizer,
                self.caret_visible,
            );
        }

        // 7. Optional Keyboard Shortcuts overlay (`Cmd+?`).
        if self.shortcuts.visible {
            self.shortcuts.draw(
                &mut painter,
                full_bounds,
                &theme,
                &mut self.atlas,
                rasterizer,
                self.caret_visible,
            );
        }

        // 7b. Optional Pinned & Open Files Quick Overlay (`Cmd+E`).
        if self.pins_overlay.visible {
            self.pins_overlay
                .draw(&mut painter, full_bounds, &theme, &mut self.atlas, rasterizer);
        }

        // 8. Optional in-app confirmation modal overlay.
        if self.confirm_modal.visible {
            self.confirm_modal
                .draw(&mut painter, full_bounds, &theme, &mut self.atlas, rasterizer);
        }

        painter.pop_clip();
        self.last_rendered_dirty = app_dirty;
        self.framebuffer.dirty.clear();
        self.dirty_frame = false;
        Some(app_dirty)
    }

    /// Snapshot of logical UI regions for future OS accessibility bridges.
    pub fn a11y_snapshot(&self) -> Vec<A11yNode> {
        let mut nodes = Vec::with_capacity(5);
        nodes.push(A11yNode {
            role: A11yRole::Window,
            label: self.doc.file_name().to_string(),
            bounds: self.framebuffer.bounds(),
            focused: self.window_focused,
        });
        if self.sidebar.is_visible() {
            nodes.push(A11yNode {
                role: A11yRole::Sidebar,
                label: "Files".to_string(),
                bounds: self.layout.sidebar,
                focused: self.sidebar.is_focused(),
            });
        }
        nodes.push(A11yNode {
            role: A11yRole::Document,
            label: self.doc.file_name().to_string(),
            bounds: self.layout.viewport,
            focused: self.window_focused
                && !self.sidebar.is_focused()
                && !self.find_bar.is_focused()
                && !self.goto_line.visible,
        });
        nodes.push(A11yNode {
            role: A11yRole::StatusBar,
            label: "Status".to_string(),
            bounds: self.layout.status_bar,
            focused: false,
        });
        nodes
    }

    /// Reclaim purely reconstructible in-memory caches when the window is closed, hidden, or
    /// minimized (safe across all OSes: touches zero document text, undo history, scroll/cursor
    /// state, or open modals).
    pub fn trim_idle_caches(&mut self) {
        self.doc.evict_page_cache();
        for p in &self.other_panes {
            p.doc.evict_page_cache();
        }
        self.palette.trim_idle_cache();
        self.viewport.clear_and_shrink_wrap_caches();
        if let Some(SpecializedView::Markdown(ref mut md)) = self.specialized_view {
            md.clear_caches();
        }
        for p in &mut self.other_panes {
            p.viewport.clear_and_shrink_wrap_caches();
            if let Some(SpecializedView::Markdown(ref mut md)) = p.specialized_view {
                md.clear_caches();
            }
        }
        // Keep a normal 64–128 KB ASCII atlas warm; only reset if zoom/emoji bloated it past 256 KB.
        if self.atlas.pixel_bytes() > 256 * 1024 {
            self.atlas.clear();
        }
    }

    /// Whether the host should keep its periodic 530 ms UI tick timer active.
    ///
    /// Returns `false` when unfocused or once the caret has settled solid after
    /// `CARET_BLINK_IDLE_MS` with no expiring toast/notice — enabling 0.00% idle CPU
    /// and single-surface steady memory even while the window stays focused for reading.
    /// Earliest time (in `PlatformHost::now_ms` milliseconds) at which the app needs an
    /// `InputEvent::Wake`: the next caret blink, toast or notice expiry, or a deferred git
    /// refresh. `None` while unfocused or settled, so an idle editor never wakes.
    pub fn next_wakeup_ms(&self) -> Option<u64> {
        // A pending preferences write is due even while unfocused.
        let prefs_due = self.prefs.flush_due_ms().filter(|_| self.has_prefs_storage());
        if !self.window_focused || !self.window_visible {
            return prefs_due;
        }
        let now = self.now_ms;
        let mut next: Option<u64> = None;
        let mut at = |t: u64| next = Some(next.map_or(t, |n: u64| n.min(t)));
        if let Some(t) = prefs_due {
            at(t);
        }
        if self.toast.visible {
            at(self.toast.expires_at_ms);
        }
        if let Some((_, _, exp)) = &self.notice {
            at(*exp);
        }
        // While a refresh is in flight its completion wakes the loop (`Services::wake`).
        if self.git_status_pending && !self.git_status_in_flight {
            at(self.git_status_due_ms().unwrap_or(now));
        }
        match self.last_activity_ms {
            // Blinking restarts on the next wake, which anchors the idle window.
            None => at(self.last_blink_ms + CARET_BLINK_INTERVAL_MS),
            Some(t0) if now.saturating_sub(t0) < CARET_BLINK_IDLE_MS => {
                at((self.last_blink_ms + CARET_BLINK_INTERVAL_MS).min(t0 + CARET_BLINK_IDLE_MS));
            }
            // Settled: one last wake only if the caret must turn solid.
            Some(_) if !self.caret_visible => at(now),
            Some(_) => {}
        }
        next
    }

    /// Current caret visibility (useful for deterministic tests and host introspection).
    pub fn is_caret_visible(&self) -> bool {
        self.caret_visible
    }

    /// Advance caret blink state on `Wake`, settling solid after `CARET_BLINK_IDLE_MS`.
    /// Returns `true` if `caret_visible` changed and needs a redraw.
    fn advance_caret_blink(&mut self, now_ms: u64) -> bool {
        if !self.window_focused {
            return false;
        }
        let anchor = *self.last_activity_ms.get_or_insert(now_ms);
        if now_ms.saturating_sub(anchor) >= CARET_BLINK_IDLE_MS {
            if !self.caret_visible {
                self.caret_visible = true;
                self.last_blink_ms = now_ms;
                return true;
            }
            return false;
        }
        if now_ms.saturating_sub(self.last_blink_ms) >= CARET_BLINK_INTERVAL_MS {
            self.caret_visible = !self.caret_visible;
            self.last_blink_ms = now_ms;
            return true;
        }
        false
    }

    /// Handle every deadline that `next_wakeup_ms` can report and that is now due.
    fn has_prefs_storage(&self) -> bool {
        self.state_dir.is_some() || self.host_info.state_dir.is_some()
    }

    fn run_due_deadlines(&mut self, host: &mut dyn PlatformHost) {
        let now_ms = self.now_ms;
        if self.prefs.flush_due_ms().is_some_and(|t| now_ms >= t) {
            self.flush_prefs();
        }
        if self.git_status_pending
            && !self.git_status_in_flight
            && self.git_status_due_ms().is_none_or(|due| now_ms >= due)
        {
            self.git_status_pending = false;
            self.refresh_git_workspace(host, true);
        }
        if self.toast.expire_if_needed(now_ms) {
            self.mark_dirty();
            host.request_redraw();
        }
        if let Some((_, _, exp)) = &self.notice {
            if now_ms >= *exp {
                self.notice = None;
                self.mark_dirty_rect(self.layout.status_bar);
                host.request_redraw();
            }
        }
        if self.advance_caret_blink(now_ms) {
            if self.confirm_modal.visible || self.palette.is_open() || self.context_menu.is_open() {
                self.mark_dirty();
            } else if self.find_bar.is_focused() {
                self.mark_dirty_rect(self.layout.find_bar);
            } else if self.goto_line.visible {
                self.mark_dirty_rect(self.layout.goto_bar);
            } else if self.sidebar.is_prompt_open() {
                self.mark_dirty_rect(self.layout.sidebar);
            } else if !self.sidebar.is_focused() && !self.viewport.last_caret_rect.is_empty()
            {
                // Sub-0.05 ms partial dirty-rect redraw for caret blink!
                let r = self.viewport.last_caret_rect;
                self.mark_dirty_rect(PixelRect::new(r.x - 4, r.y - 2, r.w + 8, r.h + 4));
            } else {
                self.mark_dirty();
            }
            host.request_redraw();
        }
    }

    /// Process a single platform-neutral `InputEvent`.
    pub fn handle_event(
        &mut self,
        event: InputEvent,
        rasterizer: &mut dyn GlyphRasterizer,
        host: &mut dyn PlatformHost,
    ) {
        let focus_lost = matches!(
            event,
            InputEvent::FocusChanged(false) | InputEvent::WindowVisible(false)
        );
        let event = match event {
            InputEvent::ScrollLines { dx, dy, x_px, y_px, mods } => {
                let line = self.doc_metrics(rasterizer).line_height.max(1) as f32;
                InputEvent::Scroll {
                    dx_px: dx * line,
                    dy_px: dy * line,
                    x_px,
                    y_px,
                    mods,
                }
            }
            other => other,
        };
        self.dispatch_event(event, rasterizer, host);
        if focus_lost {
            // Leaving the app is a natural save point: nothing waits on the batch timer.
            self.flush_prefs();
        }
    }

    fn dispatch_event(
        &mut self,
        event: InputEvent,
        rasterizer: &mut dyn GlyphRasterizer,
        host: &mut dyn PlatformHost,
    ) {
        // One clock read per event: everything this event does (edit timestamps, toast and
        // notice expiry, blink phase) sees the same, current time.
        self.now_ms = self.now_ms.max(host.now_ms());
        let event = self.resolve_modifiers(event);
        if matches!(
            event,
            InputEvent::KeyDown { .. }
                | InputEvent::MouseDown { .. }
                | InputEvent::Scroll { .. }
                | InputEvent::Command(_)
                | InputEvent::OpenPath(_)
                | InputEvent::FocusChanged(true)
        ) {
            self.last_activity_ms = None;
        }
        if matches!(event, InputEvent::Wake) {
            self.drain_ipc(rasterizer, host);
            self.poll_update_worker(host);
            self.poll_git_workers(host);
            // Every due deadline is handled here, whatever has focus, so `next_wakeup_ms` never
            // reports a deadline in the past (which would spin the adapter's timer).
            self.run_due_deadlines(host);
        }
        match &event {
            InputEvent::WindowGeometry(geom) => {
                self.set_pref(editor_platform::WINDOW_GEOMETRY_PREF_KEY, &geom.encode());
                return;
            }
            InputEvent::WindowVisible(visible) => {
                self.window_visible = *visible;
                self.sync_fs_watch(host);
                if *visible {
                    // Catch up on changes missed while nothing was watched.
                    self.handle_fs_changed(&[], host);
                    self.mark_dirty();
                    host.request_redraw();
                } else {
                    self.trim_idle_caches();
                }
                return;
            }
            InputEvent::WillTerminate => {
                self.ipc = None;
                self.handle_will_terminate(host);
                return;
            }
            _ => {}
        }
        // Intercept keyboard & mouse when the custom in-app confirmation modal is open.
        if self.confirm_modal.visible {
            match event {
                InputEvent::KeyDown { key, .. } => {
                    let choice = if self.confirm_modal.is_update_confirm
                        || self.confirm_modal.is_replace_all_confirm
                    {
                        match key {
                            Key::Enter => Some(ConfirmChoice::Discard),
                            Key::Escape => Some(ConfirmChoice::Cancel),
                            _ => None,
                        }
                    } else if self.confirm_modal.is_save_conflict {
                        match key {
                            Key::Enter | Key::Char('o') | Key::Char('O') => {
                                Some(ConfirmChoice::Save)
                            }
                            Key::Char('r') | Key::Char('R') => Some(ConfirmChoice::Discard),
                            Key::Escape => Some(ConfirmChoice::Cancel),
                            _ => None,
                        }
                    } else if self.confirm_modal.is_delete || self.confirm_modal.is_move_confirm {
                        match key {
                            Key::Enter | Key::Char('d') | Key::Char('D') => {
                                Some(ConfirmChoice::Discard)
                            }
                            Key::Escape => Some(ConfirmChoice::Cancel),
                            _ => None,
                        }
                    } else {
                        match key {
                            Key::Enter | Key::Char('s') | Key::Char('S') => {
                                Some(ConfirmChoice::Save)
                            }
                            Key::Char('d') | Key::Char('D') => Some(ConfirmChoice::Discard),
                            Key::Escape => Some(ConfirmChoice::Cancel),
                            _ => None,
                        }
                    };
                    if let Some(c) = choice {
                        self.resolve_confirm_modal(c, host);
                    }
                    return;
                }
                InputEvent::MouseDown {
                    x_px,
                    y_px,
                    button: MouseButton::Left,
                    ..
                } => {
                    if let Some(c) = self.confirm_modal.hit_test(x_px, y_px) {
                        self.resolve_confirm_modal(c, host);
                    }
                    return;
                }
                InputEvent::Resize {
                    width_px,
                    height_px,
                    scale,
                } => {
                    self.framebuffer.resize(width_px.max(1), height_px.max(1), scale);
                    self.recompute_layout();
                    self.mark_dirty();
                    return;
                }
                _ => return,
            }
        }

        // Intercept keyboard & mouse when Pinned & Open Files overlay (`Cmd+E`) is open.
        if self.pins_overlay.visible {
            match event {
                InputEvent::KeyDown { key, mods, .. } => {
                    if self.keymap.lookup_command(key, mods) == Some(AppCommand::ShowPins) {
                        self.pins_overlay.close();
                        self.mark_dirty();
                        host.request_redraw();
                        return;
                    }
                    let act = self.pins_overlay.handle_key(key, mods);
                    self.handle_pins_action(act, host);
                    return;
                }
                InputEvent::MouseDown {
                    x_px,
                    y_px,
                    button: MouseButton::Left,
                    mods,
                    ..
                } => {
                    let act = self.pins_overlay.handle_click(x_px, y_px, mods);
                    self.handle_pins_action(act, host);
                    return;
                }
                InputEvent::Scroll { dy_px, .. } => {
                    if self.pins_overlay.handle_scroll(dy_px) {
                        self.mark_dirty();
                        host.request_redraw();
                    }
                    return;
                }
                InputEvent::Command(AppCommand::ShowPins) => {
                    self.pins_overlay.close();
                    self.mark_dirty();
                    host.request_redraw();
                    return;
                }
                InputEvent::Resize {
                    width_px,
                    height_px,
                    scale,
                } => {
                    self.framebuffer.resize(width_px.max(1), height_px.max(1), scale);
                    self.recompute_layout();
                    self.mark_dirty();
                    return;
                }
                _ => return,
            }
        }

        // Intercept keyboard, scroll & mouse when the Keyboard Shortcuts overlay (`Cmd+?`) is open.
        if self.shortcuts.visible {
            match event {
                InputEvent::KeyDown { key, mods, text } => {
                    self.caret_visible = true;
                    self.last_blink_ms = self.now_ms;
                    if self.keymap.lookup_command(key, mods) == Some(AppCommand::ShowShortcuts) {
                        self.shortcuts.close();
                        self.mark_dirty();
                        host.request_redraw();
                        return;
                    }
                    let act = self.shortcuts.handle_key(key, mods, text.as_deref());
                    self.handle_shortcuts_action(act, rasterizer, host);
                    return;
                }
                InputEvent::Scroll { dy_px, .. } => {
                    if self.shortcuts.handle_scroll(dy_px) {
                        self.mark_dirty();
                        host.request_redraw();
                    }
                    return;
                }
                InputEvent::MouseDown {
                    x_px,
                    y_px,
                    button: MouseButton::Left,
                    ..
                } => {
                    let act = self.shortcuts.handle_mouse_down(x_px, y_px);
                    self.handle_shortcuts_action(act, rasterizer, host);
                    return;
                }
                InputEvent::Command(AppCommand::ShowShortcuts) => {
                    self.shortcuts.close();
                    self.mark_dirty();
                    host.request_redraw();
                    return;
                }
                InputEvent::Command(cmd)
                    if matches!(
                        cmd,
                        AppCommand::Copy
                            | AppCommand::Cut
                            | AppCommand::Paste
                            | AppCommand::SelectAll
                    ) =>
                {
                    self.handle_command(cmd, rasterizer, host);
                    return;
                }
                InputEvent::Resize {
                    width_px,
                    height_px,
                    scale,
                } => {
                    self.framebuffer.resize(width_px.max(1), height_px.max(1), scale);
                    self.recompute_layout();
                    self.mark_dirty();
                    return;
                }
                InputEvent::Wake => return,
                _ => return,
            }
        }

        // Intercept keyboard & mouse when Quick Open / Project Search palette is open.
        if self.palette.is_open() {
            match event {
                InputEvent::KeyDown { key, mods, text } => {
                    // Allow switching directly between Quick Open (`⌘P`), Command Palette (`⇧⌘P`),
                    // and Project Search (`⇧⌘F`) while the palette is open!
                    if let Some(cmd) = self.keymap.resolve(KeyScope::Global, key, mods) {
                        if matches!(
                            cmd,
                            AppCommand::QuickOpen
                                | AppCommand::CommandPalette
                                | AppCommand::ProjectSearch
                        ) {
                            self.handle_command(cmd, rasterizer, host);
                            return;
                        }
                    }
                    self.caret_visible = true;
                    self.last_blink_ms = self.now_ms;
                    let clip = host.clipboard_get();
                    let (act, copied) = self.palette.handle_key(
                        self.fs.as_ref(),
                        key,
                        mods,
                        text.as_deref(),
                        clip.as_deref(),
                    );
                    if let Some(c) = copied {
                        host.clipboard_set(&c);
                    }
                    self.handle_palette_action(act, rasterizer, host);
                    return;
                }
                InputEvent::MouseDown {
                    x_px,
                    y_px,
                    button: MouseButton::Left,
                    ..
                } => {
                    let act = self.palette.handle_click(self.fs.as_ref(), x_px, y_px);
                    self.handle_palette_action(act, rasterizer, host);
                    return;
                }
                InputEvent::MouseMove { x_px, y_px, .. } => {
                    if self.palette.handle_mouse_move(x_px, y_px) {
                        self.mark_dirty();
                        host.request_redraw();
                    }
                    let cursor = if !self.palette.is_dragging_scrollbar()
                        && self.palette.is_over_input(x_px, y_px)
                    {
                        CursorShape::IBeam
                    } else {
                        CursorShape::Arrow
                    };
                    host.set_cursor(cursor);
                    return;
                }
                InputEvent::MouseUp {
                    button: MouseButton::Left,
                    ..
                } => {
                    if self.palette.handle_mouse_up() {
                        self.mark_dirty();
                        host.request_redraw();
                    }
                    return;
                }
                InputEvent::FocusChanged(focused) => {
                    self.window_focused = focused;
                    if !focused && self.palette.handle_mouse_up() {
                        self.mark_dirty();
                        host.request_redraw();
                    }
                    return;
                }
                InputEvent::Scroll {
                    dy_px, x_px, y_px, ..
                } => {
                    if self.palette.handle_scroll(self.fs.as_ref(), x_px, y_px, dy_px) {
                        self.mark_dirty();
                        host.request_redraw();
                    }
                    return;
                }
                InputEvent::Command(cmd)
                    if matches!(
                        cmd,
                        AppCommand::Copy
                            | AppCommand::Cut
                            | AppCommand::Paste
                            | AppCommand::SelectAll
                            | AppCommand::QuickOpen
                            | AppCommand::CommandPalette
                            | AppCommand::ProjectSearch
                    ) =>
                {
                    self.handle_command(cmd, rasterizer, host);
                    return;
                }
                InputEvent::Resize {
                    width_px,
                    height_px,
                    scale,
                } => {
                    self.framebuffer.resize(width_px.max(1), height_px.max(1), scale);
                    self.recompute_layout();
                    self.mark_dirty();
                    return;
                }
                InputEvent::Wake => {
                    if self.palette.poll_background(self.fs.as_ref()) {
                        self.mark_dirty();
                        host.request_redraw();
                    }
                    return;
                }
                _ => return,
            }
        }

        // Intercept pointer & keyboard navigation when the right-click context menu is open.
        if self.context_menu.is_open() {
            match event {
                InputEvent::MouseMove { x_px, y_px, .. } => {
                    let (changed, over_item) = self.context_menu.hover(x_px, y_px);
                    host.set_cursor(if over_item {
                        CursorShape::Pointer
                    } else {
                        CursorShape::Arrow
                    });
                    if changed {
                        self.mark_dirty();
                        host.request_redraw();
                    }
                    return;
                }
                InputEvent::MouseUp { .. } => {
                    // Releasing the right-click that opened the menu must NOT dismiss it!
                    return;
                }
                // Timers keep the menu open (deadlines already ran above).
                InputEvent::Wake => return,
                InputEvent::Resize {
                    width_px,
                    height_px,
                    scale,
                } => {
                    self.close_context_menu();
                    host.set_cursor(CursorShape::Arrow);
                    self.framebuffer
                        .resize(width_px.max(1), height_px.max(1), scale);
                    self.recompute_layout();
                    self.mark_dirty();
                    return;
                }
                InputEvent::MouseDown {
                    x_px,
                    y_px,
                    button: MouseButton::Left,
                    ..
                } => {
                    let act = self
                        .context_menu
                        .click(x_px, y_px)
                        .and_then(|id| self.context_menu_actions.get(id as usize).cloned());
                    self.context_menu_actions.clear();
                    host.set_cursor(CursorShape::Arrow);
                    self.mark_dirty();
                    host.request_redraw();
                    if let Some(a) = act {
                        self.execute_context_menu_action(a, host);
                    }
                    return;
                }
                InputEvent::MouseDown {
                    x_px,
                    y_px,
                    button: MouseButton::Right,
                    ..
                } => {
                    if !self.open_context_menu_at(x_px, y_px) {
                        self.close_context_menu();
                        host.set_cursor(CursorShape::Arrow);
                    }
                    self.mark_dirty();
                    host.request_redraw();
                    return;
                }
                InputEvent::KeyDown {
                    key: Key::Escape, ..
                } => {
                    self.close_context_menu();
                    host.set_cursor(CursorShape::Arrow);
                    self.mark_dirty();
                    host.request_redraw();
                    return;
                }
                InputEvent::KeyDown { key: Key::Up, .. } => {
                    if self.context_menu.move_selection(-1) {
                        self.mark_dirty();
                        host.request_redraw();
                    }
                    return;
                }
                InputEvent::KeyDown { key: Key::Down, .. } => {
                    if self.context_menu.move_selection(1) {
                        self.mark_dirty();
                        host.request_redraw();
                    }
                    return;
                }
                InputEvent::KeyDown {
                    key: Key::Enter, ..
                } => {
                    let act = self
                        .context_menu
                        .selected_id()
                        .and_then(|id| self.context_menu_actions.get(id as usize).cloned());
                    self.close_context_menu();
                    host.set_cursor(CursorShape::Arrow);
                    self.mark_dirty();
                    host.request_redraw();
                    if let Some(a) = act {
                        self.execute_context_menu_action(a, host);
                    }
                    return;
                }
                InputEvent::FsChanged(paths) => {
                    self.handle_fs_changed(&paths, host);
                    return;
                }
                InputEvent::SystemThemeChanged(st) => {
                    if self.system_theme != st {
                        self.system_theme = st;
                        self.mark_dirty();
                        host.request_redraw();
                    }
                    return;
                }
                _ => {
                    self.close_context_menu();
                    host.set_cursor(CursorShape::Arrow);
                    self.mark_dirty();
                    host.request_redraw();
                }
            }
        }

        match event {
            InputEvent::Resize {
                width_px,
                height_px,
                scale,
            } => {
                self.framebuffer.resize(width_px.max(1), height_px.max(1), scale);
                self.recompute_layout();
                self.mark_dirty();
            }
            InputEvent::SystemThemeChanged(st) => {
                if self.system_theme != st {
                    self.system_theme = st;
                    self.mark_dirty();
                    host.request_redraw();
                }
            }
            InputEvent::FocusChanged(focused) => {
                self.window_focused = focused;
                if !focused {
                    self.cancel_drag(host);
                    self.sidebar.set_edge_active(false);
                    let _ = self.sidebar.clear_hover();
                    let _ = self.tab_strip.clear_hover();
                    let _ = self.toast.clear_hover();
                    self.hovered_divider = None;
                    self.dragging_selection = false;
                    self.dragging_gutter_anchor_line = None;
                    self.dragging_find_input = false;
                    self.dragging_replace_input = false;
                    self.dragging_sidebar_input = false;
                    self.dragging_sidebar_edge = false;
                    self.dragging_divider = None;
                    self.viewport.end_scrollbar_drag();
                    if let Some(SpecializedView::Markdown(ref mut md)) = self.specialized_view {
                        if md.scrollbar.end_drag() {
                            self.mark_dirty_rect(self.layout.viewport);
                            host.request_redraw();
                        }
                    }
                    self.viewport.v_bar_hovered = false;
                    self.viewport.h_bar_hovered = false;
                    if let Some(SpecializedView::Markdown(ref mut md)) = self.specialized_view {
                        md.scrollbar.end_drag();
                        md.scrollbar.clear_hover();
                    }
                    // Event-driven Hot Exit & session flush on focus loss (0.00% idle CPU).
                    match self.sync_backups_now() {
                        Ok(_) => {}
                        Err(_) if self.any_buffer_dirty() => {
                            self.set_notice("Backup failed — save your changes", true);
                        }
                        Err(_) => {}
                    }
                    self.save_session_if_changed();
                    self.gc_undo_now();
                } else {
                    self.caret_visible = true;
                    self.last_blink_ms = self.now_ms;
                    self.sidebar.refresh(self.fs.as_ref());
                    self.refresh_external_documents(false, host);
                    self.maybe_start_auto_update_check(host);
                    self.refresh_git_workspace(host, false);
                }
                self.mark_dirty();
                host.request_redraw();
            }
            InputEvent::OpenPath(path) => {
                if let Err(e) = self.open_path_or_dir(&path, host) {
                    self.set_notice(e, true);
                } else {
                    self.sidebar.set_focused(false);
                }
            }
            InputEvent::FsChanged(paths) => {
                self.handle_fs_changed(&paths, host);
            }
            // Handled on entry.
            InputEvent::Wake
            | InputEvent::WindowGeometry(_)
            | InputEvent::WindowVisible(_)
            | InputEvent::WillTerminate
            | InputEvent::ScrollLines { .. } => {}
            InputEvent::Command(cmd) => {
                self.handle_command(cmd, rasterizer, host);
            }
            InputEvent::KeyDown { key, mods, text } => {
                self.caret_visible = true;
                self.last_blink_ms = self.now_ms;
                if key == Key::Escape && self.drag.is_some() {
                    self.cancel_drag(host);
                    return;
                }
                self.handle_key_down(key, mods, text.as_deref(), rasterizer, host);
            }
            InputEvent::MouseDown {
                x_px,
                y_px,
                button,
                click_count,
                mods,
            } => {
                self.caret_visible = true;
                self.last_blink_ms = self.now_ms;
                if button == MouseButton::Left {
                    self.handle_mouse_down(x_px, y_px, click_count, mods, rasterizer, host);
                } else if button == MouseButton::Right {
                    if self.drag.is_some() {
                        self.cancel_drag(host);
                    } else if self.open_context_menu_at(x_px, y_px) {
                        self.mark_dirty();
                        host.request_redraw();
                    }
                }
            }
            InputEvent::MouseMove { x_px, y_px, .. } => {
                self.handle_mouse_move(x_px, y_px, rasterizer, host);
            }
            InputEvent::MouseUp {
                x_px, y_px, button, ..
            } => {
                if button == MouseButton::Left {
                    let released_edge = self.dragging_sidebar_edge;
                    let released_div = self.dragging_divider.is_some();
                    if released_edge {
                        self.sidebar.set_edge_active(false);
                        self.save_preferences(host);
                    }
                    if self.drag.is_some() {
                        self.finish_drag(x_px, y_px, rasterizer, host);
                    }
                    self.dragging_selection = false;
                    self.dragging_gutter_anchor_line = None;
                    self.dragging_find_input = false;
                    self.dragging_replace_input = false;
                    self.dragging_sidebar_input = false;
                    self.dragging_sidebar_edge = false;
                    self.dragging_divider = None;
                    self.viewport.end_scrollbar_drag();
                    if let Some(SpecializedView::Markdown(ref mut md)) = self.specialized_view {
                        if md.scrollbar.end_drag() {
                            self.mark_dirty_rect(self.layout.viewport);
                            host.request_redraw();
                        }
                    }
                    if released_edge {
                        self.mark_dirty_rect(self.layout.sidebar);
                        host.request_redraw();
                    }
                    if released_div {
                        self.save_session(host);
                        self.mark_dirty();
                        host.request_redraw();
                    }
                }
            }
            InputEvent::Scroll {
                dx_px,
                dy_px,
                x_px,
                y_px,
                mods,
            } => {
                // Shift turns a vertical wheel/trackpad gesture sideways. Devices whose OS already
                // swaps the axes send a horizontal delta and pass through unchanged.
                let (dx_px, dy_px) = if mods.shift && dx_px == 0.0 {
                    (dy_px, 0.0)
                } else {
                    (dx_px, dy_px)
                };
                self.handle_scroll(dx_px, dy_px, x_px, y_px, rasterizer, host);
            }
            InputEvent::ExternalDrag {
                phase,
                x_px,
                y_px,
                path,
            } => match phase {
                DragPhase::Enter => {
                    let is_file = path
                        .as_deref()
                        .is_some_and(|p| self.fs.stat(p).map(|st| !st.is_dir).unwrap_or(false));
                    if let (true, Some(p)) = (is_file, path) {
                        self.begin_drag(DragPayload::File(p), x_px, y_px, true, 1);
                        self.update_drag(x_px, y_px, rasterizer, host);
                    }
                }
                DragPhase::Move => {
                    if self.drag.is_some() {
                        self.update_drag(x_px, y_px, rasterizer, host);
                    }
                }
                DragPhase::Exit => self.cancel_drag(host),
                DragPhase::Drop => {
                    if self.drag.is_some() {
                        self.finish_drag(x_px, y_px, rasterizer, host);
                    } else if let Some(p) = path {
                        self.handle_event(InputEvent::OpenPath(p), rasterizer, host);
                    }
                }
            },
        }
    }

    // ========================================================================
    // Pane drag & drop (sidebar files, Finder files, pane headers)
    // ========================================================================

    fn begin_drag(
        &mut self,
        payload: DragPayload,
        x: f32,
        y: f32,
        started: bool,
        click_count: u8,
    ) {
        self.drag = Some(PaneDrag {
            payload,
            origin: (x, y),
            pos: (x, y),
            started,
            external: started,
            click_count,
            plan: None,
            strip_drop: None,
            sidebar_drop: None,
            chip: PixelRect::ZERO,
        });
    }

    /// Whether a drag gesture is currently showing its drop preview.
    pub fn is_dragging(&self) -> bool {
        self.drag.as_ref().is_some_and(|d| d.started)
    }

    /// Current drop plan of an active drag (what releasing now would do).
    pub fn drag_plan(&self) -> Option<DropPlan> {
        self.drag.as_ref().and_then(|d| d.plan)
    }

    fn pane_file_name(&self, id: PaneId) -> &str {
        if id == self.active_id {
            return self.doc.file_name();
        }
        self.other_panes
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.doc.file_name())
            .unwrap_or("")
    }

    fn drag_labels(&self) -> (String, String) {
        let Some(d) = self.drag.as_ref() else {
            return (String::new(), String::new());
        };
        let (name, is_pane, is_dir) = match &d.payload {
            DragPayload::File(p) => (
                p.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| p.to_string_lossy().into_owned()),
                false,
                false,
            ),
            DragPayload::Dir(p) => (
                p.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| p.to_string_lossy().into_owned()),
                false,
                true,
            ),
            DragPayload::Tab(buf_id) => (
                self.working_set
                    .get_meta(*buf_id)
                    .map(|m| m.file_name.clone())
                    .unwrap_or_else(|| "Untitled".to_string()),
                false,
                false,
            ),
            DragPayload::Pane(id) => (self.pane_file_name(*id).to_string(), true, false),
        };
        if let Some(ref dst_dir) = d.sidebar_drop {
            let dest_name = dst_dir
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("/");
            return (name, format!("Move to {dest_name}"));
        }
        if is_dir {
            return (name, "Drop on a folder".to_string());
        }
        if let Some((target, _)) = d.strip_drop {
            let action = match target {
                StripDropTarget::PinnedAt(_) => "Pin to strip",
                StripDropTarget::OpenAt(_) => "Move in strip",
            };
            return (name, action.to_string());
        }
        let action = match (d.plan.map(|p| p.zone), is_pane) {
            (None, _) => "Drop on a pane",
            (Some(DropZone::Center), false) => "Open here",
            (Some(DropZone::Left), false) => "Open to the left",
            (Some(DropZone::Right), false) => "Open to the right",
            (Some(DropZone::Top), false) => "Open above",
            (Some(DropZone::Bottom), false) => "Open below",
            (Some(DropZone::Center), true) => "Swap panes",
            (Some(DropZone::Left), true) => "Move to the left",
            (Some(DropZone::Right), true) => "Move to the right",
            (Some(DropZone::Top), true) => "Move above",
            (Some(DropZone::Bottom), true) => "Move below",
        };
        (name, action.to_string())
    }

    /// Floating label chip geometry (identical maths to `draw_drag_overlay`).
    fn drag_chip_rect(&mut self, x: f32, y: f32, rasterizer: &mut dyn GlyphRasterizer) -> PixelRect {
        let scale = self.framebuffer.scale;
        let (name, action) = self.drag_labels();
        let fs = DRAG_CHIP_FONT_PT * scale;
        let wn = Painter::measure_text_ui(&name, FontStyle::UiBold, fs, &mut self.atlas, rasterizer);
        let wa = Painter::measure_text_ui(&action, FontStyle::Ui, fs, &mut self.atlas, rasterizer);
        let w = (wn + wa + (DRAG_CHIP_GAP_PT + 2.0 * DRAG_CHIP_PAD_PT) * scale).ceil() as i32;
        let h = (DRAG_CHIP_H_PT * scale).round() as i32;
        let b = self.framebuffer.bounds();
        let mut cx = (x + 14.0 * scale) as i32;
        let mut cy = (y + 16.0 * scale) as i32;
        if cx + w > b.right() {
            cx = (x - 10.0 * scale) as i32 - w;
        }
        if cy + h > b.bottom() {
            cy = (y - 10.0 * scale) as i32 - h;
        }
        PixelRect::new(cx.max(0), cy.max(0), w, h)
    }

    /// Track the pointer during a drag. Only the old ∪ new chip (and the preview, when the
    /// target changes) are damaged, so each frame repaints a few small rects.
    fn update_drag(&mut self, x: f32, y: f32, rasterizer: &mut dyn GlyphRasterizer, host: &mut dyn PlatformHost) {
        let scale = self.framebuffer.scale;
        let Some(d) = self.drag.as_mut() else { return };
        d.pos = (x, y);
        if !d.started {
            let (dx, dy) = (x - d.origin.0, y - d.origin.1);
            let thr = DRAG_THRESHOLD_PT * scale;
            if dx * dx + dy * dy < thr * thr {
                return;
            }
            d.started = true;
        }
        let sidebar_src: Option<(PathBuf, bool)> = match &d.payload {
            DragPayload::File(p) if !d.external => Some((p.clone(), false)),
            DragPayload::Dir(p) => Some((p.clone(), true)),
            _ => None,
        };
        let is_dir_only = matches!(d.payload, DragPayload::Dir(_));
        let can_drop_strip = matches!(d.payload, DragPayload::Tab(_) | DragPayload::File(_));
        let moving = match d.payload {
            DragPayload::Pane(id) => Some(id),
            DragPayload::File(_) | DragPayload::Dir(_) | DragPayload::Tab(_) => None,
        };
        let old_plan = d.plan;
        let old_strip = d.strip_drop;
        let old_sidebar_drop = d.sidebar_drop.clone();
        let old_chip = d.chip;

        let sidebar_drop = sidebar_src.as_ref().and_then(|(src, is_dir)| {
            self.sidebar
                .drop_target_at(self.layout.sidebar, x, y, scale, src, *is_dir)
        });
        let in_sidebar = self
            .layout
            .sidebar
            .contains(x.round() as i32, y.round() as i32);

        let strip_drop = if can_drop_strip && !in_sidebar {
            self.tab_strip.drop_target_at(x, y)
        } else {
            None
        };
        let plan = if is_dir_only || in_sidebar || strip_drop.is_some() {
            None
        } else {
            panes::plan_drop_at(
                &self.arrangement,
                &self.layout.grid,
                x.round() as i32,
                y.round() as i32,
                moving,
                scale,
            )
        };
        if let Some(d) = self.drag.as_mut() {
            d.plan = plan;
            d.strip_drop = strip_drop;
            d.sidebar_drop = sidebar_drop.clone();
        }
        if self.sidebar.set_drop_target(sidebar_drop.clone()) || old_sidebar_drop != sidebar_drop {
            self.mark_dirty_rect(self.layout.sidebar);
        }
        let chip = self.drag_chip_rect(x, y, rasterizer);
        if let Some(d) = self.drag.as_mut() {
            d.chip = chip;
        }
        if old_plan != plan {
            if let Some(p) = old_plan {
                self.mark_dirty_rect(p.preview);
            }
            if let Some(p) = plan {
                self.mark_dirty_rect(p.preview);
            }
        }
        if old_strip != strip_drop {
            self.mark_dirty_rect(self.layout.tab_strip);
        }
        self.mark_dirty_rect(old_chip);
        self.mark_dirty_rect(chip);
        host.set_cursor(CursorShape::Grabbing);
        host.request_redraw();
    }

    fn cancel_drag(&mut self, host: &mut dyn PlatformHost) {
        if let Some(d) = self.drag.take() {
            if self.sidebar.set_drop_target(None) {
                self.mark_dirty_rect(self.layout.sidebar);
            }
            self.mark_dirty_rect(d.chip);
            if let Some(p) = d.plan {
                self.mark_dirty_rect(p.preview);
            }
            if d.strip_drop.is_some() {
                self.mark_dirty_rect(self.layout.tab_strip);
            }
            host.set_cursor(CursorShape::Arrow);
            host.request_redraw();
        }
    }

    fn finish_drag(&mut self, x: f32, y: f32, rasterizer: &mut dyn GlyphRasterizer, host: &mut dyn PlatformHost) {
        // Recompute at the release point so the outcome always equals the last preview.
        if self.is_dragging() {
            self.update_drag(x, y, rasterizer, host);
        }
        let Some(d) = self.drag.take() else { return };
        if self.sidebar.set_drop_target(None) {
            self.mark_dirty_rect(self.layout.sidebar);
        }
        self.mark_dirty_rect(d.chip);
        if let Some(p) = d.plan {
            self.mark_dirty_rect(p.preview);
        }
        if d.strip_drop.is_some() {
            self.mark_dirty_rect(self.layout.tab_strip);
        }
        host.set_cursor(CursorShape::Arrow);
        if !d.started {
            // Plain click (below 4pt threshold):
            match d.payload {
                DragPayload::File(p) => {
                    let mode = if d.click_count >= 2 {
                        OpenMode::Keep
                    } else {
                        OpenMode::Preview
                    };
                    if let Err(e) = self.open_file_with_mode(&p, mode, host) {
                        self.set_notice(e, true);
                    } else if mode == OpenMode::Keep {
                        // Double-clicking a file hands focus to the editor; single-click keeps
                        // focus in the sidebar so ↑/↓/←/→/Enter/r/Delete/⌘Z work immediately!
                        self.sidebar.set_focused(false);
                    }
                }
                DragPayload::Dir(dir) => {
                    self.sidebar.toggle_expand(self.fs.as_ref(), &dir);
                    self.mark_dirty_rect(self.layout.sidebar);
                }
                DragPayload::Tab(buf_id) => {
                    if d.click_count >= 2 {
                        self.working_set.graduate_preview(buf_id);
                    }
                    self.activate_buffer(buf_id, host);
                }
                DragPayload::Pane(_) => {}
            }
            host.request_redraw();
            return;
        }
        if let Some(dst_dir) = d.sidebar_drop {
            match d.payload {
                DragPayload::File(src) => self.request_move_entry(&src, &dst_dir, false, host),
                DragPayload::Dir(src) => self.request_move_entry(&src, &dst_dir, true, host),
                _ => {}
            }
            return;
        }
        if let Some((strip_target, _)) = d.strip_drop {
            let buf_opt = match d.payload {
                DragPayload::Tab(id) => Some(id),
                DragPayload::File(p) => self.open_file_with_mode(&p, OpenMode::Keep, host).ok(),
                DragPayload::Dir(_) | DragPayload::Pane(_) => None,
            };
            if let Some(buf_id) = buf_opt {
                match strip_target {
                    StripDropTarget::PinnedAt(idx) => {
                        if !self.working_set.move_to_pinned(buf_id, idx) {
                            self.set_notice(format!("Maximum of {MAX_PINS} pinned files"), false);
                        }
                    }
                    StripDropTarget::OpenAt(idx) => {
                        self.working_set.move_to_open(buf_id, idx);
                    }
                }
                self.mark_dirty();
            }
            host.request_redraw();
            return;
        }
        match d.plan {
            Some(plan) => {
                self.apply_drop(d.payload, plan, host);
            }
            None if d.external => {
                if let DragPayload::File(p) = d.payload {
                    if let Err(e) = self.open_path_or_dir(&p, host) {
                        self.set_notice(e, true);
                    }
                }
            }
            None => {}
        }
        host.request_redraw();
    }

    /// Execute a drop plan (shared by mouse drags, Finder drops and the CLI `drop`/`move-pane`).
    pub fn apply_drop(&mut self, payload: DragPayload, plan: DropPlan, host: &mut dyn PlatformHost) -> bool {
        match (payload, plan.zone) {
            (DragPayload::File(p), DropZone::Center) => {
                self.focus_pane_id(plan.target, host);
                if let Err(e) = self.open_file_with_mode(&p, OpenMode::Keep, host) {
                    self.set_notice(e, true);
                    return false;
                }
                true
            }
            (DragPayload::File(p), zone) => self.split_pane_at(plan.target, zone, Some(&p), host),
            (DragPayload::Tab(buf_id), DropZone::Center) => {
                self.focus_pane_id(plan.target, host);
                self.working_set.graduate_preview(buf_id);
                self.activate_buffer(buf_id, host)
            }
            (DragPayload::Tab(buf_id), zone) => self.split_buffer_at(plan.target, zone, buf_id, host),
            (DragPayload::Pane(src), zone) => self.move_pane(src, plan.target, zone, host),
            (DragPayload::Dir(_), _) => false,
        }
    }

    /// Plan a drop onto the pane at reading-order index `idx` with an explicit zone.
    pub fn plan_drop_on(&self, idx: usize, zone: DropZone, moving: Option<PaneId>) -> Option<DropPlan> {
        let target = self.arrangement.id_at_index(idx)?;
        panes::plan_drop(
            &self.arrangement,
            &self.layout.grid,
            target,
            zone,
            moving,
            self.framebuffer.scale,
        )
    }

    fn request_discard_or_run(&mut self, action: PendingDiscardAction, host: &mut dyn PlatformHost) {
        if !self.doc.is_dirty() {
            self.execute_pending_action(action, host);
            return;
        }
        self.pending_discard = Some(action);
        self.confirm_modal.open(self.doc.file_name());
        self.mark_dirty();
        host.request_redraw();
    }

    fn resolve_confirm_modal(&mut self, choice: ConfirmChoice, host: &mut dyn PlatformHost) {
        self.confirm_modal.close();
        let action = self.pending_discard.take();
        match choice {
            ConfirmChoice::Save => {
                if matches!(action, Some(PendingDiscardAction::ConfirmSaveConflict)) {
                    match self.doc.save_force(self.fs.as_ref(), false) {
                        Ok(report) => {
                            self.sync_clean_sibling_panes_for_active_path();
                            self.sync_active_buffer_meta();
                            let _ = self.sync_backups_now();
                            self.gc_undo_now();
                            self.sync_title(host);
                            self.refresh_git_workspace(host, true);
                            self.set_notice(
                                format!("Saved ({})", report.method.as_str()),
                                false,
                            );
                        }
                        Err(e) => {
                            self.set_notice(format!("Save failed: {e}"), true);
                        }
                    }
                } else if self.save_current(host) {
                    if let Some(a) = action {
                        self.execute_pending_action(a, host);
                    }
                }
            }
            ConfirmChoice::Discard => {
                if matches!(action, Some(PendingDiscardAction::ConfirmSaveConflict)) {
                    self.execute_pending_action(PendingDiscardAction::Reload, host);
                } else if let Some(a) = action {
                    self.execute_pending_action(a, host);
                }
            }
            ConfirmChoice::Cancel => {}
        }
        self.mark_dirty();
        host.request_redraw();
    }

    fn execute_pending_action(&mut self, action: PendingDiscardAction, host: &mut dyn PlatformHost) {
        match action {
            PendingDiscardAction::Reload => {
                let prev = Self::capture_view_pos(
                    &mut self.doc,
                    self.caret,
                    self.anchor,
                    self.viewport.scroll_top_line,
                    self.viewport.scroll_sub_y_px,
                    self.viewport.scroll_x_px,
                );
                if let Err(e) = self.doc.reload(self.fs.as_ref()) {
                    self.set_notice(format!("Reload failed: {e}"), true);
                } else {
                    let collapsed = SavedViewPos {
                        anchor_line: prev.line,
                        anchor_col: prev.col,
                        ..prev
                    };
                    Self::apply_view_pos(
                        &mut self.doc,
                        &mut self.caret,
                        &mut self.anchor,
                        &mut self.viewport.scroll_top_line,
                        &mut self.viewport.scroll_sub_y_px,
                        &mut self.viewport.scroll_x_px,
                        collapsed,
                    );
                    self.extra_cursors.clear();
                    self.working_set.set_undo_sig(self.active_buf_id, (0, false, 0));
                    // Also keep any secondary split pane showing the same path in sync.
                    if let Some(active_p) = self.doc.path().map(Path::to_path_buf) {
                        for pane in &mut self.other_panes {
                            if pane.doc.path() == Some(active_p.as_path()) {
                                let p_prev = Self::capture_view_pos(
                                    &mut pane.doc,
                                    pane.caret,
                                    pane.anchor,
                                    pane.viewport.scroll_top_line,
                                    pane.viewport.scroll_sub_y_px,
                                    pane.viewport.scroll_x_px,
                                );
                                if pane.doc.reload(self.fs.as_ref()).is_ok() {
                                    let p_col = SavedViewPos {
                                        anchor_line: p_prev.line,
                                        anchor_col: p_prev.col,
                                        ..p_prev
                                    };
                                    Self::apply_view_pos(
                                        &mut pane.doc,
                                        &mut pane.caret,
                                        &mut pane.anchor,
                                        &mut pane.viewport.scroll_top_line,
                                        &mut pane.viewport.scroll_sub_y_px,
                                        &mut pane.viewport.scroll_x_px,
                                        p_col,
                                    );
                                    pane.extra_cursors.clear();
                                    self.working_set.set_undo_sig(pane.buf_id, (0, false, 0));
                                }
                            }
                        }
                    }
                    self.sync_active_buffer_meta();
                    let _ = self.sync_backups_now();
                    self.gc_undo_now();
                    self.recompute_active_git_diff();
                    self.refresh_search();
                    self.sync_title(host);
                    self.set_notice("Reloaded", false);
                }
                self.mark_dirty();
                host.request_redraw();
            }
            PendingDiscardAction::CloseBuffer(id) => {
                self.force_close_buffer(id, host);
            }
            PendingDiscardAction::CloseWindow => {
                if self.doc.is_dirty() {
                    let cur = self.active_buf_id;
                    self.force_close_buffer(cur, host);
                }
                if let Some(next_dirty) = self.first_dirty_buffer() {
                    self.activate_buffer(next_dirty, host);
                    self.request_discard_or_run(PendingDiscardAction::CloseWindow, host);
                } else {
                    self.save_session(host);
                    self.trim_idle_caches();
                    self.close_window(host);
                }
            }
            PendingDiscardAction::Quit => {
                // If discarding the active dirty buffer during quit, close it and check any other dirty buffers!
                if self.doc.is_dirty() {
                    let cur = self.active_buf_id;
                    self.force_close_buffer(cur, host);
                }
                if let Some(next_dirty) = self.first_dirty_buffer() {
                    self.activate_buffer(next_dirty, host);
                    self.request_discard_or_run(PendingDiscardAction::Quit, host);
                } else {
                    self.save_session(host);
                    self.request_quit(host);
                }
            }
            PendingDiscardAction::DeletePath { path, is_dir } => {
                self.execute_delete_path(&path, is_dir, host);
            }
            PendingDiscardAction::MoveLargeFolder { src, dst_dir } => {
                if let Some(name) = src.file_name() {
                    let dst = dst_dir.join(name);
                    self.execute_move_entry(&src, &dst, true, true, host);
                }
            }
            PendingDiscardAction::ConfirmUpdate(info) => {
                self.start_update_install(info, host);
            }
            PendingDiscardAction::RestartForUpdate(target_app) => {
                if self.doc.is_dirty() {
                    let cur = self.active_buf_id;
                    self.force_close_buffer(cur, host);
                }
                if let Some(next_dirty) = self.first_dirty_buffer() {
                    self.activate_buffer(next_dirty, host);
                    self.request_discard_or_run(
                        PendingDiscardAction::RestartForUpdate(target_app),
                        host,
                    );
                } else {
                    self.save_session(host);
                    self.gc_undo_now();
                    if let Some(services) = &self.services {
                        services.relaunch_after_exit(&target_app);
                    }
                    self.request_quit(host);
                }
            }
            PendingDiscardAction::ConfirmReplaceInFiles {
                query,
                replacement,
                options,
                files,
            } => {
                self.execute_replace_in_files(&query, &replacement, options, &files, host);
            }
            PendingDiscardAction::ConfirmSaveConflict => {}
        }
    }

    fn execute_replace_in_files(
        &mut self,
        query: &str,
        replacement: &str,
        options: SearchOptions,
        files: &[PathBuf],
        host: &mut dyn PlatformHost,
    ) {
        let Ok(Some(compiled)) = editor_core::CompiledQuery::compile(query, options) else {
            self.set_notice("Invalid search query", true);
            self.mark_dirty();
            host.request_redraw();
            return;
        };

        let mut total_matches = 0usize;
        let mut total_files = 0usize;
        let mut failed_files = 0usize;

        for path in files {
            // 1. Active pane buffer (stays in-memory and undoable with Cmd+Z!).
            let mut handled_any = false;
            if self.doc.path() == Some(path.as_path()) {
                let n = self
                    .doc
                    .replace_all(query, replacement, options, self.now_ms);
                if n > 0 {
                    self.caret = Self::snap_doc_offset(&mut self.doc, self.caret);
                    self.anchor = Self::snap_doc_offset(&mut self.doc, self.anchor);
                    self.extra_cursors.clear();
                    self.sync_active_buffer_meta();
                    self.recompute_active_git_diff();
                    if self.find_bar.visible {
                        self.refresh_search();
                    }
                    total_matches += n;
                    total_files += 1;
                }
                handled_any = true;
            }
            // 2. Visible secondary split panes (also stays in-memory and undoable!).
            let mut dirty_pane_ids: Vec<BufferId> = Vec::new();
            for pane in &mut self.other_panes {
                if pane.doc.path() == Some(path.as_path()) {
                    let n = pane.doc.replace_all(
                        query,
                        replacement,
                        options,
                        self.now_ms,
                    );
                    if n > 0 {
                        pane.caret = Self::snap_doc_offset(&mut pane.doc, pane.caret);
                        pane.anchor = Self::snap_doc_offset(&mut pane.doc, pane.anchor);
                        pane.extra_cursors.clear();
                        dirty_pane_ids.push(pane.buf_id);
                        if !handled_any {
                            total_matches += n;
                            total_files += 1;
                        }
                    }
                    handled_any = true;
                }
            }
            for bid in dirty_pane_ids {
                self.working_set.set_dirty(bid, true);
            }
            if handled_any {
                continue;
            }
            // 3. Parked open buffers in WorkingSet (stays in-memory and undoable!).
            if let Some(n) = self.working_set.replace_all_in_parked_by_path(
                path,
                query,
                replacement,
                options,
                self.now_ms,
            ) {
                if n > 0 {
                    total_matches += n;
                    total_files += 1;
                }
                continue;
            }
            // 4. Unopened file on disk -> read UTF-8, replace via CompiledQuery, write atomically.
            let mut buf = Vec::new();
            let Ok(Some(sz)) = self.fs.read_prefix_into(path, 8 * 1024 * 1024, &mut buf) else {
                failed_files += 1;
                continue;
            };
            if sz > 8 * 1024 * 1024 {
                failed_files += 1;
                continue;
            }
            let Ok(text) = std::str::from_utf8(&buf) else {
                failed_files += 1;
                continue;
            };
            let (replaced, count) = replace_all_in_str(text, &compiled, replacement);
            if count > 0 {
                let bytes = replaced.into_bytes();
                let res = self
                    .fs
                    .write_atomic(path, false, &mut |w| std::io::Write::write_all(w, &bytes));
                if res.is_ok() {
                    total_matches += count;
                    total_files += 1;
                } else {
                    failed_files += 1;
                }
            }
        }

        self.palette.invalidate_file_index();
        self.sync_title(host);
        self.refresh_git_workspace(host, true);
        if failed_files > 0 {
            self.set_notice(
                format!(
                    "Replaced {total_matches} in {total_files} files ({failed_files} skipped)"
                ),
                true,
            );
        } else {
            self.set_notice(
                format!(
                    "Replaced {total_matches} match{} in {total_files} file{}",
                    if total_matches == 1 { "" } else { "es" },
                    if total_files == 1 { "" } else { "s" }
                ),
                false,
            );
        }
        self.mark_dirty();
        host.request_redraw();
    }

    /// Run a passive once-per-24h GitHub Releases check (zero background timers, zero idle CPU).
    pub fn maybe_start_auto_update_check(&mut self, host: &mut dyn PlatformHost) {
        if self.update_worker_slot.is_some() || self.available_update.is_some() {
            return;
        }
        let now = editor_platform::update::unix_now_secs();
        if !editor_platform::update::should_auto_check(
            self.auto_check_updates,
            self.last_update_check_secs,
            now,
        ) {
            return;
        }
        // Only installs that can update themselves check (never dev builds or headless runs).
        if self
            .services
            .as_ref()
            .is_none_or(|s| s.update_target().is_err())
        {
            return;
        }
        self.check_for_updates(false, host);
    }

    /// Trigger a one-shot release manifest check (manual or passive 24h launch check).
    pub fn check_for_updates(&mut self, manual: bool, host: &mut dyn PlatformHost) {
        if manual {
            if let Some(info) = self.available_update.clone() {
                self.open_update_confirm_modal(info, host);
                return;
            }
        }
        if self.update_worker_slot.is_some() {
            if manual {
                self.set_notice("Update already in progress", false);
                self.mark_dirty();
                host.request_redraw();
            }
            return;
        }
        let Some(services) = self.services.clone() else {
            if manual {
                self.set_notice("Updates are unavailable in headless mode", true);
                self.mark_dirty();
                host.request_redraw();
            }
            return;
        };
        let target = match services.update_target() {
            Ok(t) => t,
            Err(msg) => {
                if manual {
                    self.set_notice(msg, true);
                    self.mark_dirty();
                    host.request_redraw();
                }
                return;
            }
        };

        let now = editor_platform::update::unix_now_secs();
        self.last_update_check_secs = now;
        self.set_pref("LastUpdateCheckEpoch", &now.to_string());

        let slot: Arc<std::sync::Mutex<Option<UpdateWorkerEvent>>> =
            Arc::new(std::sync::Mutex::new(None));
        let slot_bg = Arc::clone(&slot);
        self.update_worker_slot = Some(slot);

        if manual {
            self.set_notice("Checking for updates…", false);
            self.mark_dirty();
            host.request_redraw();
        }

        std::thread::spawn(move || {
            let res = services
                .http_get(
                    editor_platform::RELEASE_MANIFEST_URL,
                    editor_platform::update::MAX_MANIFEST_BYTES,
                )
                .and_then(|bytes| editor_platform::check_manifest_bytes(&bytes, target.asset_keys));
            if let Ok(mut guard) = slot_bg.lock() {
                *guard = Some(UpdateWorkerEvent::CheckDone {
                    manual,
                    result: res,
                });
            }
            services.wake();
        });
    }

    fn open_update_confirm_modal(
        &mut self,
        info: editor_platform::UpdateInfo,
        host: &mut dyn PlatformHost,
    ) {
        let ver = info.version.clone();
        self.pending_discard = Some(PendingDiscardAction::ConfirmUpdate(info));
        self.confirm_modal
            .open_update(&ver, editor_platform::APP_VERSION);
        self.mark_dirty();
        host.request_redraw();
    }

    fn start_update_install(
        &mut self,
        info: editor_platform::UpdateInfo,
        host: &mut dyn PlatformHost,
    ) {
        if self.update_worker_slot.is_some() {
            return;
        }
        let Some(services) = self.services.clone() else {
            self.set_notice("Updates are unavailable in headless mode", true);
            self.mark_dirty();
            host.request_redraw();
            return;
        };
        let target = match services.update_target() {
            Ok(t) => t,
            Err(msg) => {
                self.set_notice(msg, true);
                self.mark_dirty();
                host.request_redraw();
                return;
            }
        };
        let slot: Arc<std::sync::Mutex<Option<UpdateWorkerEvent>>> =
            Arc::new(std::sync::Mutex::new(None));
        let slot_bg = Arc::clone(&slot);
        self.update_worker_slot = Some(slot);

        self.set_notice(format!("Downloading editor v{}…", info.version), false);
        self.mark_dirty();
        host.request_redraw();

        std::thread::spawn(move || {
            let res = services
                .http_get(&info.asset_url, editor_platform::update::MAX_ARCHIVE_BYTES)
                .and_then(|bytes| services.install_update(&target, &bytes, &info));
            if let Ok(mut guard) = slot_bg.lock() {
                *guard = Some(UpdateWorkerEvent::InstallDone {
                    version: info.version,
                    target,
                    result: res,
                });
            }
            services.wake();
        });
    }

    fn poll_update_worker(&mut self, host: &mut dyn PlatformHost) {
        let ev = {
            let Some(ref slot) = self.update_worker_slot else {
                return;
            };
            let Ok(mut guard) = slot.lock() else {
                return;
            };
            guard.take()
        };
        let Some(ev) = ev else {
            return;
        };
        self.update_worker_slot = None;

        match ev {
            UpdateWorkerEvent::CheckDone { manual, result } => match result {
                Ok(editor_platform::UpdateCheckOutcome::Available(info)) => {
                    let ver = info.version.clone();
                    self.available_update = Some(info.clone());
                    if manual {
                        self.open_update_confirm_modal(info, host);
                    } else {
                        self.set_notice(
                            format!("Update v{ver} available — Run Check for Updates"),
                            false,
                        );
                        self.mark_dirty();
                        host.request_redraw();
                    }
                }
                Ok(editor_platform::UpdateCheckOutcome::UpToDate { current, .. }) => {
                    self.available_update = None;
                    if manual {
                        self.set_notice(format!("editor {current} is up to date"), false);
                        self.mark_dirty();
                        host.request_redraw();
                    }
                }
                Err(e) => {
                    if manual {
                        self.set_notice(format!("Update check failed: {e}"), true);
                        self.mark_dirty();
                        host.request_redraw();
                    }
                }
            },
            UpdateWorkerEvent::InstallDone {
                version,
                target,
                result,
            } => match result {
                Ok(()) => {
                    self.available_update = None;
                    self.set_notice(format!("Updated to v{version} — restarting"), false);
                    let synced_ok = matches!(
                        self.sync_backups_now(),
                        Ok(BackupSyncOutcome::AllBackedUp)
                    );
                    if !synced_ok {
                        if let Some(dirty_id) = self.first_dirty_buffer() {
                            self.activate_buffer(dirty_id, host);
                            self.request_discard_or_run(
                                PendingDiscardAction::RestartForUpdate(target),
                                host,
                            );
                            return;
                        }
                    }
                    self.save_session(host);
                    self.gc_undo_now();
                    if let Some(services) = &self.services {
                        services.relaunch_after_exit(&target);
                    }
                    self.request_quit(host);
                }
                Err(e) => {
                    self.set_notice(format!("Update failed: {e}"), true);
                    self.mark_dirty();
                    host.request_redraw();
                }
            },
        }
    }

    /// Refresh pure-Rust `.git/HEAD` branch label immediately (`< 50 µs`, zero subprocesses).
    ///
    /// Always resolves the innermost repository enclosing the active document first (handling
    /// submodules, nested repos, worktrees, and multi-repo parent folders accurately), falling
    /// back to the sidebar root's repository when no file is open.
    pub fn refresh_git_branch_sync(&mut self) {
        let fs = self.fs.as_ref();
        let sidebar_repo = self
            .sidebar
            .root()
            .and_then(|p| editor_platform::git::discover_repo(fs, p));
        let doc_repo = self
            .doc
            .path()
            .and_then(|p| editor_platform::git::discover_repo(fs, p));
        let active_repo = doc_repo.or_else(|| sidebar_repo.clone());

        if self.sidebar_git_repo != sidebar_repo {
            self.git_status.clear();
            self.git_status_gen
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        self.sidebar_git_repo = sidebar_repo;

        if let Some(ref repo) = active_repo {
            self.git_branch = editor_platform::git::read_branch_label(fs, &repo.git_dir);
        } else {
            self.git_branch = None;
        }
        self.active_git_repo = active_repo;
    }

    fn on_active_doc_git_changed(&mut self, host: &mut dyn PlatformHost) {
        let prev_repo = self.active_git_repo.clone();
        self.refresh_git_branch_sync();
        self.sync_fs_watch(host);
        self.refresh_git_head_for_active_doc();
        if self.active_git_repo != prev_repo {
            if let Some(ref repo) = self.active_git_repo {
                if !self.git_status.contains_repo(&repo.workdir) {
                    self.refresh_git_workspace(host, false);
                }
            }
        }
    }

    /// Refresh branch synchronously + kick a single-flight, pathspec-scoped async
    /// `git --no-optional-locks status` worker when running in a live GUI host.
    ///
    /// Coalesces bursts so at most ONE `git status` subprocess runs at a time, and adapts the
    /// cooldown to observed repo speed (`500 ms`..`10 s`) so large monorepos stay quiet.
    pub fn refresh_git_workspace(&mut self, host: &mut dyn PlatformHost, force_status: bool) {
        let prev_branch = self.git_branch.clone();
        let prev_active = self.active_git_repo.clone();
        self.refresh_git_branch_sync();
        self.sync_fs_watch(host);
        if self.git_branch != prev_branch || self.active_git_repo != prev_active {
            self.refresh_git_head_for_active_doc();
            self.mark_dirty_rect(self.layout.status_bar);
            host.request_redraw();
        }
        let sidebar_root = self.sidebar.root().map(Path::to_path_buf);
        let mut targets: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
        if let Some(ref sr) = self.sidebar_git_repo {
            targets.push((sr.workdir.clone(), sidebar_root.clone()));
        }
        if let Some(ref ar) = self.active_git_repo {
            let already_listed = targets.iter().any(|(w, _)| w == &ar.workdir);
            let relevant_to_sidebar = match sidebar_root.as_deref() {
                None => true,
                Some(sr) => ar.workdir.starts_with(sr) || sr.starts_with(&ar.workdir),
            };
            if !already_listed && relevant_to_sidebar {
                targets.push((ar.workdir.clone(), sidebar_root));
            }
        }
        if targets.is_empty() {
            return;
        }
        let Some(services) = self.services.clone() else {
            return;
        };
        if self.git_status_in_flight {
            self.git_status_pending = true;
            return;
        }
        if !force_status && self.git_status_due_ms().is_some_and(|due| self.now_ms < due) {
            // Defer (never drop) the refresh; a `Wake` runs it once the cooldown elapses.
            self.git_status_pending = true;
            return;
        }
        self.git_status_in_flight = true;
        self.git_status_pending = false;
        self.last_git_status_ms = self.now_ms;
        let gen = self
            .git_status_gen
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        let gen_ref = Arc::clone(&self.git_status_gen);
        let slot: Arc<
            std::sync::Mutex<Option<(u64, Vec<(PathBuf, editor_platform::GitStatusMap)>, u64)>>,
        > = Arc::new(std::sync::Mutex::new(None));
        let slot_bg = Arc::clone(&slot);
        self.git_status_slot = Some(slot);
        let fs = Arc::clone(&self.fs);
        std::thread::spawn(move || {
            let started = std::time::Instant::now();
            let mut results = Vec::with_capacity(targets.len());
            for (workdir, scope) in targets {
                if gen_ref.load(std::sync::atomic::Ordering::Acquire) != gen {
                    break;
                }
                if let Some(status) =
                    editor_platform::git::query_status(fs.as_ref(), services.as_ref(), &workdir, scope.as_deref())
                {
                    results.push((workdir, status));
                }
            }
            let elapsed_ms = started.elapsed().as_millis() as u64;
            // Always deliver completion (even on empty/stale) so `git_status_in_flight` never sticks.
            if let Ok(mut g) = slot_bg.lock() {
                *g = Some((gen, results, elapsed_ms));
            }
            services.wake();
        });
    }

    /// Fetch `HEAD` line hashes for the active document off-main-thread and compute live gutter diff.
    pub fn refresh_git_head_for_active_doc(&mut self) {
        let Some(path) = self.doc.path().map(Path::to_path_buf) else {
            self.git_head_path = None;
            self.git_head_hashes = None;
            self.viewport.git_diff.clear();
            return;
        };
        if self.doc.len_bytes() > editor_platform::git::MAX_GIT_HEAD_FILE_BYTES as u64 {
            self.git_head_path = Some(path);
            self.git_head_hashes = None;
            self.viewport.git_diff.clear();
            return;
        }
        // Always discover the innermost repository enclosing `path` so nested repos and submodules
        // diff against their own `HEAD` instead of failing against an enclosing outer repository.
        let Some(repo) = editor_platform::git::discover_repo(self.fs.as_ref(), &path) else {
            self.git_head_path = Some(path);
            self.git_head_hashes = None;
            self.viewport.git_diff.clear();
            return;
        };
        let Some(services) = self.services.clone() else {
            if self.git_head_path.as_deref() != Some(path.as_path()) {
                self.viewport.git_diff.clear();
            }
            return;
        };
        self.git_head_path = Some(path.clone());
        let gen = self
            .git_head_gen
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        let gen_ref = Arc::clone(&self.git_head_gen);
        let slot: Arc<std::sync::Mutex<Option<(u64, PathBuf, Option<Vec<u64>>)>>> =
            Arc::new(std::sync::Mutex::new(None));
        let slot_bg = Arc::clone(&slot);
        self.git_head_slot = Some(slot);
        let workdir = repo.workdir;
        let fs = Arc::clone(&self.fs);
        std::thread::spawn(move || {
            let hashes = editor_platform::git::read_head_file(fs.as_ref(), services.as_ref(), &workdir, &path)
                .and_then(|bytes| editor_core::hash_lines_bytes(&bytes));
            if gen_ref.load(std::sync::atomic::Ordering::Acquire) == gen {
                if let Ok(mut g) = slot_bg.lock() {
                    *g = Some((gen, path, hashes));
                }
                services.wake();
            }
        });
    }

    /// Recompute live in-memory Myers gutter diff ticks from cached `HEAD` line hashes (`< 0.1 ms`).
    pub fn recompute_active_git_diff(&mut self) {
        let Some(ref head_hashes) = self.git_head_hashes else {
            if !self.viewport.git_diff.is_empty() {
                self.viewport.git_diff.clear();
            }
            return;
        };
        if self.git_head_path.as_deref() != self.doc.path() {
            self.viewport.git_diff.clear();
            return;
        }
        if let Some(cur_hashes) = editor_core::hash_document_lines(&mut self.doc) {
            self.viewport.git_diff = editor_core::compute_line_diff(head_hashes, &cur_hashes);
        } else {
            self.viewport.git_diff.clear();
        }
    }

    /// Test/headless hook: attach a `HEAD` baseline for the current document and recompute gutter diff.
    pub fn set_git_head_baseline(&mut self, baseline_bytes: &[u8]) {
        self.git_head_path = self.doc.path().map(Path::to_path_buf);
        self.git_head_hashes = editor_core::hash_lines_bytes(baseline_bytes);
        self.recompute_active_git_diff();
        self.mark_dirty();
    }

    /// Jump the caret to the start of the next or previous live Git diff hunk (wraps cleanly).
    fn jump_git_change(
        &mut self,
        forward: bool,
        rasterizer: &mut dyn GlyphRasterizer,
        host: &mut dyn PlatformHost,
    ) {
        if self.viewport.git_diff.is_empty() {
            self.set_notice("No Git changes in file", false);
            self.mark_dirty_rect(self.layout.status_bar);
            host.request_redraw();
            return;
        }
        let mut hunks: Vec<usize> = Vec::new();
        let mut prev_line: Option<usize> = None;
        for m in &self.viewport.git_diff {
            if prev_line.map_or(true, |p| m.line > p + 1) {
                hunks.push(m.line);
            }
            prev_line = Some(m.line);
        }
        let (cur_line, _) = self.doc.byte_to_line_col(self.caret);
        let target_line = if forward {
            hunks
                .iter()
                .copied()
                .find(|&l| l > cur_line)
                .unwrap_or(hunks[0])
        } else {
            hunks
                .iter()
                .copied()
                .rev()
                .find(|&l| l < cur_line)
                .unwrap_or(*hunks.last().unwrap())
        };
        if let Some((start, _, _)) = self.doc.line_byte_range(target_line) {
            self.caret = start;
            self.anchor = start;
            self.extra_cursors.clear();
            self.preferred_x_px = None;
            self.sidebar.set_focused(false);
            self.ensure_active_caret_visible(rasterizer);
            self.mark_dirty();
            host.request_redraw();
        }
    }

    /// When the git status cooldown (adaptive: 4x the last query time) ends.
    fn git_status_due_ms(&self) -> Option<u64> {
        (self.last_git_status_ms != 0)
            .then(|| self.last_git_status_ms + self.git_status_cooldown_ms)
    }

    fn poll_git_workers(&mut self, host: &mut dyn PlatformHost) {
        let status_res = self
            .git_status_slot
            .as_ref()
            .and_then(|s| s.lock().ok())
            .and_then(|mut g| g.take());
        if let Some((gen, results, elapsed_ms)) = status_res {
            self.git_status_slot = None;
            self.git_status_in_flight = false;
            self.git_status_cooldown_ms = elapsed_ms.saturating_mul(4).clamp(500, 10_000);
            if gen == self.git_status_gen.load(std::sync::atomic::Ordering::Acquire)
                && !results.is_empty()
            {
                for (workdir, map) in results {
                    self.git_status.upsert(workdir, map);
                }
                self.mark_dirty_rect(self.layout.sidebar);
                host.request_redraw();
            }
            if self.git_status_pending {
                self.git_status_pending = false;
                self.refresh_git_workspace(host, true);
            }
        }
        let head_res = self
            .git_head_slot
            .as_ref()
            .and_then(|s| s.lock().ok())
            .and_then(|mut g| g.take());
        if let Some((gen, path, hashes)) = head_res {
            self.git_head_slot = None;
            if gen == self.git_head_gen.load(std::sync::atomic::Ordering::Acquire)
                && self.doc.path() == Some(path.as_path())
            {
                self.git_head_path = Some(path);
                self.git_head_hashes = hashes;
                self.recompute_active_git_diff();
                self.mark_dirty();
                host.request_redraw();
            }
        }
    }

    /// Process coalesced OS filesystem change notifications lazily and with zero unnecessary work:
    /// - Only refreshes directories ALREADY loaded in `sidebar.dir_cache` (never scans collapsed dirs).
    /// - Silently reloads clean open/split/parked buffers whose on-disk identity changed.
    /// - Never overwrites dirty buffers (shows a quiet notice instead).
    /// Zero-waste external identity check + UTF-8/scroll-safe reload helper:
    /// checks `stat.rev` before touching `byte_to_line_col`, preserves `(line, col, scroll)`
    /// clamped to valid UTF-8 char boundaries with `anchor = caret`, and preserves `Language`.
    fn check_and_reload_preserving_view(
        fs: &dyn FileSystem,
        doc: &mut Document,
        caret: &mut u64,
        anchor: &mut u64,
        scroll_top_line: &mut usize,
        scroll_sub_y_px: &mut f32,
        scroll_x_px: &mut f32,
    ) -> IdentityCheck {
        let Some(path) = doc.path() else {
            return IdentityCheck::Unchanged;
        };
        match fs.stat(path) {
            Ok(st) if st.rev == doc.rev() => return IdentityCheck::Unchanged,
            Ok(_) if doc.is_dirty() => return IdentityCheck::StaleDirty,
            Err(_) => return IdentityCheck::Missing,
            Ok(_) => {}
        }
        let prev = Self::capture_view_pos(
            doc,
            *caret,
            *anchor,
            *scroll_top_line,
            *scroll_sub_y_px,
            *scroll_x_px,
        );
        if doc.reload(fs).is_ok() {
            let collapsed = SavedViewPos {
                anchor_line: prev.line,
                anchor_col: prev.col,
                ..prev
            };
            Self::apply_view_pos(
                doc,
                caret,
                anchor,
                scroll_top_line,
                scroll_sub_y_px,
                scroll_x_px,
                collapsed,
            );
            IdentityCheck::ReloadedClean
        } else {
            IdentityCheck::StaleDirty
        }
    }

    /// Unified external-document check across active pane, secondary split panes, and parked tabs.
    /// Returns `true` if any document changed or surfaced a status notice.
    fn refresh_external_documents(&mut self, notify_missing: bool, _host: &mut dyn PlatformHost) -> bool {
        let mut any_changed = false;
        let mut any_reloaded = false;

        // 1. Active pane.
        match Self::check_and_reload_preserving_view(
            self.fs.as_ref(),
            &mut self.doc,
            &mut self.caret,
            &mut self.anchor,
            &mut self.viewport.scroll_top_line,
            &mut self.viewport.scroll_sub_y_px,
            &mut self.viewport.scroll_x_px,
        ) {
            IdentityCheck::ReloadedClean => {
                self.extra_cursors.clear();
                self.working_set.set_undo_sig(self.active_buf_id, (0, false, 0));
                self.sync_active_buffer_meta();
                self.recompute_active_git_diff();
                if self.find_bar.visible {
                    self.refresh_search();
                }
                self.set_notice("Reloaded external changes", false);
                any_changed = true;
                any_reloaded = true;
            }
            IdentityCheck::StaleDirty => {
                self.set_notice("File changed on disk", true);
                any_changed = true;
            }
            IdentityCheck::Missing if notify_missing => {
                self.set_notice("File removed on disk", true);
                any_changed = true;
            }
            _ => {}
        }

        // 2. Secondary visible split panes.
        let mut reloaded_pane_ids: Vec<BufferId> = Vec::new();
        for pane in &mut self.other_panes {
            if Self::check_and_reload_preserving_view(
                self.fs.as_ref(),
                &mut pane.doc,
                &mut pane.caret,
                &mut pane.anchor,
                &mut pane.viewport.scroll_top_line,
                &mut pane.viewport.scroll_sub_y_px,
                &mut pane.viewport.scroll_x_px,
            ) == IdentityCheck::ReloadedClean
            {
                pane.extra_cursors.clear();
                reloaded_pane_ids.push(pane.buf_id);
                any_changed = true;
                any_reloaded = true;
            }
        }
        for bid in reloaded_pane_ids {
            self.working_set.set_undo_sig(bid, (0, false, 0));
        }

        // 3. Clean parked tabs in the working set.
        let parked_ids = self.working_set.parked_ids();
        let mut reloaded_parked_ids: Vec<BufferId> = Vec::new();
        for pid in parked_ids {
            if let Some(parked) = self.working_set.parked_mut(pid) {
                if Self::check_and_reload_preserving_view(
                    self.fs.as_ref(),
                    &mut parked.doc,
                    &mut parked.caret,
                    &mut parked.anchor,
                    &mut parked.scroll_top_line,
                    &mut parked.scroll_sub_y_px,
                    &mut parked.scroll_x_px,
                ) == IdentityCheck::ReloadedClean
                {
                    reloaded_parked_ids.push(pid);
                    any_changed = true;
                    any_reloaded = true;
                }
            }
        }
        for pid in reloaded_parked_ids {
            self.working_set.set_undo_sig(pid, (0, false, 0));
        }

        if any_reloaded {
            self.gc_undo_now();
        }
        any_changed
    }

    fn handle_fs_changed(&mut self, raw_paths: &[PathBuf], host: &mut dyn PlatformHost) {
        let mut any_changed = false;
        let mut workspace_files_changed = raw_paths.is_empty();
        let mut git_meta_changed = raw_paths.is_empty();
        let active_git_dir = self.active_git_repo.as_ref().map(|r| r.git_dir.clone());
        let sidebar_git_dir = self.sidebar_git_repo.as_ref().map(|r| r.git_dir.clone());

        // 1. Lazy sidebar refresh (strictly limited to already-loaded directories!).
        if raw_paths.is_empty() {
            self.sidebar.refresh(self.fs.as_ref());
            any_changed = true;
        } else {
            let mut dirs_to_check: Vec<PathBuf> = Vec::new();
            for p in raw_paths {
                let in_git_dir = p.components().any(|c| c.as_os_str() == ".git")
                    || active_git_dir.as_deref().is_some_and(|gd| p.starts_with(gd))
                    || sidebar_git_dir.as_deref().is_some_and(|gd| p.starts_with(gd));
                if in_git_dir {
                    let fname = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    let is_ref_or_head = matches!(
                        fname,
                        "HEAD" | "MERGE_HEAD" | "CHERRY_PICK_HEAD" | "packed-refs"
                    ) || p.components().any(|c| c.as_os_str() == "refs");
                    if is_ref_or_head || fname == "index" {
                        git_meta_changed = true;
                    }
                    if is_ref_or_head {
                        // A branch switch or commit may have added/removed tracked files.
                        workspace_files_changed = true;
                    }
                    continue;
                }
                let ignored_dir = p
                    .components()
                    .any(|c| matches!(c.as_os_str().to_str(), Some("target" | "node_modules")));
                let ignored_file = p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                    n == ".DS_Store" || editor_platform::is_editor_temp(n)
                });
                if ignored_dir || ignored_file {
                    continue;
                }
                workspace_files_changed = true;
                if !dirs_to_check.contains(p) {
                    dirs_to_check.push(p.clone());
                }
                if let Some(parent) = p.parent() {
                    let pb = parent.to_path_buf();
                    if !dirs_to_check.contains(&pb) {
                        dirs_to_check.push(pb);
                    }
                }
            }
            for dir in &dirs_to_check {
                if self.sidebar.refresh_dir(self.fs.as_ref(), dir) {
                    any_changed = true;
                }
            }
        }
        if workspace_files_changed {
            self.palette.invalidate_file_index();
            if self.refresh_external_documents(true, host) {
                any_changed = true;
            }
        }

        if git_meta_changed || any_changed {
            self.refresh_git_workspace(host, git_meta_changed);
            if git_meta_changed {
                self.refresh_git_head_for_active_doc();
            }
        }
        if any_changed {
            self.recompute_active_git_diff();
            self.mark_dirty();
            host.request_redraw();
        }
    }

    fn close_context_menu(&mut self) {
        self.context_menu.close();
        self.context_menu_actions.clear();
    }

    fn relative_path_in_workspace(&self, path: &Path) -> Option<PathBuf> {
        let root = self.sidebar.root()?;
        let rel = path.strip_prefix(root).ok()?;
        if rel.as_os_str().is_empty() {
            None
        } else {
            Some(rel.to_path_buf())
        }
    }

    fn path_for_buffer(&self, id: BufferId) -> Option<PathBuf> {
        if id == self.active_buf_id {
            return self.doc.path().map(Path::to_path_buf);
        }
        if let Some(p) = self.other_panes.iter().find(|p| p.buf_id == id) {
            return p.doc.path().map(Path::to_path_buf);
        }
        self.working_set
            .get_meta(id)
            .and_then(|m| m.path.clone())
    }

    fn copy_path_to_clipboard(&mut self, path: &Path, relative: bool, host: &mut dyn PlatformHost) {
        if relative {
            if let Some(rel) = self.relative_path_in_workspace(path) {
                host.clipboard_set(&display_path_string(&rel));
                self.set_notice("Copied relative path", false);
            } else {
                self.set_notice("File is outside the open folder", true);
            }
        } else {
            host.clipboard_set(&display_path_string(path));
            self.set_notice("Copied path", false);
        }
    }

    fn reveal_path_in_file_manager(&mut self, path: &Path, host: &mut dyn PlatformHost) {
        if self.fs.stat(path).is_err() {
            self.set_notice("File not found on disk", true);
            return;
        }
        let result = match &self.services {
            Some(services) => services.reveal(path),
            None => Err("Revealing files is unavailable here".to_string()),
        };
        if let Err(e) = result {
            self.set_notice(e, true);
            host.request_redraw();
        }
    }

    fn open_context_menu_at(&mut self, x_px: f32, y_px: f32) -> bool {
        let xi = x_px.round() as i32;
        let yi = y_px.round() as i32;
        let reveal_label = self.conv.reveal_label;
        let mut entries: Vec<ContextMenuEntry> = Vec::new();
        let mut actions: Vec<ContextMenuAction> = Vec::new();
        let push_item = |entries: &mut Vec<ContextMenuEntry>,
                         actions: &mut Vec<ContextMenuAction>,
                         label: &str,
                         danger: bool,
                         act: ContextMenuAction| {
            let id = actions.len() as u32;
            actions.push(act);
            entries.push(if danger {
                ContextMenuEntry::danger_item(id, label)
            } else {
                ContextMenuEntry::item(id, label)
            });
        };

        // 1. Sidebar row or empty sidebar space.
        if self.sidebar.is_visible() && self.layout.sidebar.contains(xi, yi) {
            match self.sidebar.select_at_for_context_menu(
                self.layout.sidebar,
                x_px,
                y_px,
                self.framebuffer.scale,
            ) {
                Some(Some(path)) => {
                    push_item(
                        &mut entries,
                        &mut actions,
                        "New File…",
                        false,
                        ContextMenuAction::SidebarNewFile,
                    );
                    push_item(
                        &mut entries,
                        &mut actions,
                        "New Folder…",
                        false,
                        ContextMenuAction::SidebarNewFolder,
                    );
                    entries.push(ContextMenuEntry::Separator);
                    push_item(
                        &mut entries,
                        &mut actions,
                        reveal_label,
                        false,
                        ContextMenuAction::RevealPath(path.clone()),
                    );
                    push_item(
                        &mut entries,
                        &mut actions,
                        "Copy Path",
                        false,
                        ContextMenuAction::CopyPath(path.clone()),
                    );
                    if self.relative_path_in_workspace(&path).is_some() {
                        push_item(
                            &mut entries,
                            &mut actions,
                            "Copy Relative Path",
                            false,
                            ContextMenuAction::CopyRelativePath(path),
                        );
                    }
                    entries.push(ContextMenuEntry::Separator);
                    push_item(
                        &mut entries,
                        &mut actions,
                        "Rename…",
                        false,
                        ContextMenuAction::SidebarRename,
                    );
                    push_item(
                        &mut entries,
                        &mut actions,
                        "Delete…",
                        true,
                        ContextMenuAction::SidebarDelete,
                    );
                }
                Some(None) => {
                    let Some(root) = self.sidebar.root().map(Path::to_path_buf) else {
                        return false;
                    };
                    push_item(
                        &mut entries,
                        &mut actions,
                        "New File…",
                        false,
                        ContextMenuAction::SidebarNewFile,
                    );
                    push_item(
                        &mut entries,
                        &mut actions,
                        "New Folder…",
                        false,
                        ContextMenuAction::SidebarNewFolder,
                    );
                    entries.push(ContextMenuEntry::Separator);
                    push_item(
                        &mut entries,
                        &mut actions,
                        reveal_label,
                        false,
                        ContextMenuAction::RevealPath(root.clone()),
                    );
                    push_item(
                        &mut entries,
                        &mut actions,
                        "Copy Path",
                        false,
                        ContextMenuAction::CopyPath(root),
                    );
                }
                None => return false,
            }
            self.context_menu_actions = actions;
            self.context_menu.open(x_px, y_px, entries);
            return self.context_menu.is_open();
        }

        // 2. Working-Set Strip tab or split-pane header (does NOT steal active tab focus).
        let tab_target: Option<(BufferId, Option<PaneId>)> = if self.layout.tab_strip.contains(xi, yi)
        {
            match self.tab_strip.hit_test(x_px, y_px) {
                TabStripHit::Tab(buf_id) | TabStripHit::CloseTab(buf_id) => Some((buf_id, None)),
                _ => None,
            }
        } else if !self.other_panes.is_empty() && !self.zoomed {
            self.layout
                .grid
                .panes()
                .iter()
                .find(|pr| pr.header.contains(xi, yi))
                .and_then(|pr| {
                    let buf_id = if pr.id == self.active_id {
                        Some(self.active_buf_id)
                    } else {
                        self.other_panes
                            .iter()
                            .find(|p| p.id == pr.id)
                            .map(|p| p.buf_id)
                    };
                    buf_id.map(|b| (b, Some(pr.id)))
                })
        } else {
            None
        };

        let Some((buf_id, pane_id)) = tab_target else {
            return false;
        };

        if let Some(path) = self.path_for_buffer(buf_id) {
            push_item(
                &mut entries,
                &mut actions,
                reveal_label,
                false,
                ContextMenuAction::RevealPath(path.clone()),
            );
            push_item(
                &mut entries,
                &mut actions,
                "Copy Path",
                false,
                ContextMenuAction::CopyPath(path.clone()),
            );
            if self.relative_path_in_workspace(&path).is_some() {
                push_item(
                    &mut entries,
                    &mut actions,
                    "Copy Relative Path",
                    false,
                    ContextMenuAction::CopyRelativePath(path),
                );
            }
            entries.push(ContextMenuEntry::Separator);
        }

        let pin_label = if self.working_set.is_pinned(buf_id) {
            "Unpin Tab"
        } else {
            "Pin Tab"
        };
        push_item(
            &mut entries,
            &mut actions,
            pin_label,
            false,
            ContextMenuAction::TogglePin(buf_id),
        );

        let target_pane = pane_id.unwrap_or(self.active_id);
        if self.arrangement.can_insert(target_pane, DropZone::Right) {
            push_item(
                &mut entries,
                &mut actions,
                "Split Right",
                false,
                ContextMenuAction::SplitBuffer {
                    target_pane,
                    zone: DropZone::Right,
                    buf_id,
                },
            );
        } else if self.arrangement.can_insert(target_pane, DropZone::Bottom) {
            push_item(
                &mut entries,
                &mut actions,
                "Split Down",
                false,
                ContextMenuAction::SplitBuffer {
                    target_pane,
                    zone: DropZone::Bottom,
                    buf_id,
                },
            );
        }

        entries.push(ContextMenuEntry::Separator);
        push_item(
            &mut entries,
            &mut actions,
            "Close",
            false,
            ContextMenuAction::CloseBuffer(buf_id),
        );

        self.context_menu_actions = actions;
        self.context_menu.open(x_px, y_px, entries);
        self.context_menu.is_open()
    }

    fn execute_context_menu_action(
        &mut self,
        act: ContextMenuAction,
        host: &mut dyn PlatformHost,
    ) {
        match act {
            ContextMenuAction::SidebarNewFile => {
                self.execute_sidebar_context_action(SidebarContextAction::NewFile, host);
            }
            ContextMenuAction::SidebarNewFolder => {
                self.execute_sidebar_context_action(
                    SidebarContextAction::NewFolder,
                    host,
                );
            }
            ContextMenuAction::SidebarRename => {
                self.execute_sidebar_context_action(SidebarContextAction::Rename, host);
            }
            ContextMenuAction::SidebarDelete => {
                self.execute_sidebar_context_action(SidebarContextAction::Delete, host);
            }
            ContextMenuAction::RevealPath(path) => {
                self.reveal_path_in_file_manager(&path, host);
                self.mark_dirty();
                host.request_redraw();
            }
            ContextMenuAction::CopyPath(path) => {
                self.copy_path_to_clipboard(&path, false, host);
                self.mark_dirty();
                host.request_redraw();
            }
            ContextMenuAction::CopyRelativePath(path) => {
                self.copy_path_to_clipboard(&path, true, host);
                self.mark_dirty();
                host.request_redraw();
            }
            ContextMenuAction::TogglePin(buf_id) => {
                self.toggle_pin_buffer(buf_id, host);
            }
            ContextMenuAction::SplitBuffer {
                target_pane,
                zone,
                buf_id,
            } => {
                self.split_buffer_at(target_pane, zone, buf_id, host);
            }
            ContextMenuAction::CloseBuffer(buf_id) => {
                self.request_close_buffer(buf_id, host);
            }
        }
    }

    fn execute_sidebar_context_action(
        &mut self,
        act: SidebarContextAction,
        host: &mut dyn PlatformHost,
    ) {
        if !self.sidebar.is_visible() {
            self.set_sidebar_visible_user(true, host);
        }
        match act {
            SidebarContextAction::NewFile => {
                if !self.sidebar.start_new_file(self.fs.as_ref()) {
                    self.set_notice("Open a folder first", true);
                }
            }
            SidebarContextAction::NewFolder => {
                if !self.sidebar.start_new_folder(self.fs.as_ref()) {
                    self.set_notice("Open a folder first", true);
                }
            }
            SidebarContextAction::RevealInFileManager => {
                let target = self
                    .sidebar
                    .selected_row()
                    .map(|r| r.path.clone())
                    .or_else(|| self.sidebar.root().map(Path::to_path_buf));
                if let Some(path) = target {
                    self.reveal_path_in_file_manager(&path, host);
                } else {
                    self.set_notice("Open a folder first", true);
                }
            }
            SidebarContextAction::CopyPath => {
                let target = self
                    .sidebar
                    .selected_row()
                    .map(|r| r.path.clone())
                    .or_else(|| self.sidebar.root().map(Path::to_path_buf));
                if let Some(path) = target {
                    self.copy_path_to_clipboard(&path, false, host);
                } else {
                    self.set_notice("Select a file or folder first", true);
                }
            }
            SidebarContextAction::CopyRelativePath => {
                if let Some(path) = self.sidebar.selected_row().map(|r| r.path.clone()) {
                    self.copy_path_to_clipboard(&path, true, host);
                } else {
                    self.set_notice("Select a file or folder first", true);
                }
            }
            SidebarContextAction::Rename => {
                if !self.sidebar.start_rename() {
                    self.set_notice("Select a file or folder first", true);
                }
            }
            SidebarContextAction::Delete => {
                if let Some(row) = self.sidebar.selected_row().cloned() {
                    self.request_delete_path(
                        row.path,
                        row.kind == editor_platform::EntryKind::Directory,
                        host,
                    );
                    return;
                } else {
                    self.set_notice("Select a file or folder first", true);
                }
            }
        }
        self.mark_dirty();
        host.request_redraw();
    }

    fn request_delete_path(&mut self, path: PathBuf, is_dir: bool, host: &mut dyn PlatformHost) {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("item")
            .to_string();
        self.pending_discard = Some(PendingDiscardAction::DeletePath { path, is_dir });
        self.confirm_modal.open_delete(&name, is_dir);
        self.mark_dirty();
        host.request_redraw();
    }

    fn show_toast(&mut self, msg: impl Into<String>, can_undo: bool, is_error: bool) {
        self.toast.show(msg, can_undo, is_error, self.now_ms);
        self.mark_dirty();
    }

    fn request_move_entry(
        &mut self,
        src: &Path,
        dst_dir: &Path,
        is_dir: bool,
        host: &mut dyn PlatformHost,
    ) {
        let Some(name) = src.file_name() else {
            return;
        };
        if src.parent() == Some(dst_dir) {
            return;
        }
        if is_dir && dst_dir.starts_with(src) {
            self.show_toast("Cannot move a folder into itself", false, true);
            host.request_redraw();
            return;
        }
        let dst = dst_dir.join(name);
        if self.fs.stat(&dst).is_ok() {
            let n = name.to_string_lossy();
            let d = dst_dir
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("folder");
            self.show_toast(format!("{n} already exists in {d}"), false, true);
            host.request_redraw();
            return;
        }
        if is_dir {
            let probe = probe_dir_size_bounded(
                self.fs.as_ref(),
                src,
                LARGE_FOLDER_ENTRY_THRESHOLD,
                LARGE_FOLDER_BYTE_THRESHOLD,
            );
            if probe.exceeded {
                let n = name.to_string_lossy().into_owned();
                let dest_name = dst_dir
                    .file_name()
                    .and_then(|s| s.to_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("/")
                    .to_string();
                let summary = if probe.entries >= LARGE_FOLDER_ENTRY_THRESHOLD {
                    format!("{}+ items", probe.entries)
                } else {
                    format!("{:.1}+ MB", probe.bytes as f64 / (1024.0 * 1024.0))
                };
                self.pending_discard = Some(PendingDiscardAction::MoveLargeFolder {
                    src: src.to_path_buf(),
                    dst_dir: dst_dir.to_path_buf(),
                });
                self.confirm_modal.open_confirm_move(&n, &dest_name, &summary);
                self.mark_dirty();
                host.request_redraw();
                return;
            }
        }
        self.execute_move_entry(src, &dst, is_dir, true, host);
    }

    fn execute_move_entry(
        &mut self,
        from: &Path,
        to: &Path,
        is_dir: bool,
        record_undo: bool,
        host: &mut dyn PlatformHost,
    ) -> bool {
        if self.fs.stat(to).is_ok() {
            let n = to.file_name().and_then(|s| s.to_str()).unwrap_or("item");
            self.show_toast(format!("{n} already exists"), false, true);
            host.request_redraw();
            return false;
        }
        match self.fs.rename(from, to) {
            Ok(()) => {
                self.update_buffers_after_rename(from, to, is_dir, host);
                if is_dir {
                    self.sidebar.invalidate_subtree(self.fs.as_ref(), from);
                }
                if let Some(p) = from.parent() {
                    let _ = self.sidebar.refresh_dir(self.fs.as_ref(), p);
                }
                if let Some(p) = to.parent() {
                    let _ = self.sidebar.refresh_dir(self.fs.as_ref(), p);
                }
                self.sidebar.set_selected(Some(to.to_path_buf()));
                self.palette.invalidate_file_index();
                let op = FsOp::Move {
                    from: from.to_path_buf(),
                    to: to.to_path_buf(),
                    is_dir,
                };
                let label = op.done_label();
                if record_undo {
                    self.fs_undo.push(op);
                    self.show_toast(label, true, false);
                } else {
                    self.show_toast(label, false, false);
                }
                self.mark_dirty();
                host.request_redraw();
                true
            }
            Err(e) => {
                self.show_toast(format!("Move failed: {e}"), false, true);
                host.request_redraw();
                false
            }
        }
    }

    pub fn undo_sidebar_fs_op(&mut self, host: &mut dyn PlatformHost) -> bool {
        let Some(op) = self.fs_undo.pop_undo() else {
            self.show_toast("Nothing to undo in sidebar", false, false);
            host.request_redraw();
            return false;
        };
        let undone_msg = op.undone_label();
        let ok = match &op {
            FsOp::Move { from, to, is_dir } => {
                if self.fs.stat(from).is_ok() {
                    self.show_toast("Cannot undo: original path already exists", false, true);
                    false
                } else if let Err(e) = self.fs.rename(to, from) {
                    self.show_toast(format!("Undo failed: {e}"), false, true);
                    false
                } else {
                    self.update_buffers_after_rename(to, from, *is_dir, host);
                    if *is_dir {
                        self.sidebar.invalidate_subtree(self.fs.as_ref(), to);
                    }
                    if let Some(p) = to.parent() {
                        let _ = self.sidebar.refresh_dir(self.fs.as_ref(), p);
                    }
                    if let Some(p) = from.parent() {
                        let _ = self.sidebar.refresh_dir(self.fs.as_ref(), p);
                    }
                    self.sidebar.set_selected(Some(from.clone()));
                    true
                }
            }
            FsOp::CreateFile { path } => {
                let has_unsaved_edits = self
                    .working_set
                    .find_by_path(path)
                    .is_some_and(|id| self.is_buffer_dirty(id));
                let is_empty = self
                    .fs
                    .stat(path)
                    .map(|st| st.is_file && st.rev.size == 0)
                    .unwrap_or(false);
                if has_unsaved_edits || !is_empty {
                    self.show_toast("Cannot undo create: file is no longer empty", false, true);
                    false
                } else if let Err(e) = self.fs.remove_file(path) {
                    self.show_toast(format!("Undo failed: {e}"), false, true);
                    false
                } else {
                    self.close_buffers_under_path(path, host);
                    self.sidebar.invalidate_subtree(self.fs.as_ref(), path);
                    true
                }
            }
            FsOp::CreateFolder { path } => {
                let is_empty = self
                    .fs
                    .read_dir(path)
                    .map(|entries| entries.is_empty())
                    .unwrap_or(false);
                if !is_empty {
                    self.show_toast("Cannot undo create: folder is not empty", false, true);
                    false
                } else if let Err(e) = self.fs.remove_dir_all(path) {
                    self.show_toast(format!("Undo failed: {e}"), false, true);
                    false
                } else {
                    self.sidebar.invalidate_subtree(self.fs.as_ref(), path);
                    true
                }
            }
            FsOp::DeleteFile { path, content } => {
                if self.fs.stat(path).is_ok() {
                    self.show_toast("Cannot restore: file already exists", false, true);
                    false
                } else if let Err(e) = self
                    .fs
                    .write_atomic(path, false, &mut |w| w.write_all(content))
                {
                    self.show_toast(format!("Restore failed: {e}"), false, true);
                    false
                } else {
                    if let Some(p) = path.parent() {
                        let _ = self.sidebar.refresh_dir(self.fs.as_ref(), p);
                    }
                    self.sidebar.set_selected(Some(path.clone()));
                    true
                }
            }
        };
        if ok {
            self.palette.invalidate_file_index();
            self.fs_undo.push_redo(op);
            self.show_toast(undone_msg, false, false);
        } else {
            self.fs_undo.push_undo_without_clearing_redo(op);
        }
        self.mark_dirty();
        host.request_redraw();
        ok
    }

    pub fn redo_sidebar_fs_op(&mut self, host: &mut dyn PlatformHost) -> bool {
        let Some(op) = self.fs_undo.pop_redo() else {
            self.show_toast("Nothing to redo in sidebar", false, false);
            host.request_redraw();
            return false;
        };
        let done_msg = op.done_label();
        let ok = match &op {
            FsOp::Move { from, to, is_dir } => {
                if self.fs.stat(to).is_ok() {
                    self.show_toast("Cannot redo: destination already exists", false, true);
                    false
                } else if let Err(e) = self.fs.rename(from, to) {
                    self.show_toast(format!("Redo failed: {e}"), false, true);
                    false
                } else {
                    self.update_buffers_after_rename(from, to, *is_dir, host);
                    if *is_dir {
                        self.sidebar.invalidate_subtree(self.fs.as_ref(), from);
                    }
                    if let Some(p) = from.parent() {
                        let _ = self.sidebar.refresh_dir(self.fs.as_ref(), p);
                    }
                    if let Some(p) = to.parent() {
                        let _ = self.sidebar.refresh_dir(self.fs.as_ref(), p);
                    }
                    self.sidebar.set_selected(Some(to.clone()));
                    true
                }
            }
            FsOp::CreateFile { path } => {
                if self.fs.stat(path).is_ok() {
                    self.show_toast("Cannot redo: file already exists", false, true);
                    false
                } else if let Err(e) = self.fs.write_atomic(path, false, &mut |_| Ok(())) {
                    self.show_toast(format!("Redo failed: {e}"), false, true);
                    false
                } else {
                    if let Some(p) = path.parent() {
                        let _ = self.sidebar.refresh_dir(self.fs.as_ref(), p);
                    }
                    self.sidebar.set_selected(Some(path.clone()));
                    true
                }
            }
            FsOp::CreateFolder { path } => {
                if let Err(e) = self.fs.create_dir(path, false) {
                    self.show_toast(format!("Redo failed: {e}"), false, true);
                    false
                } else {
                    if let Some(p) = path.parent() {
                        let _ = self.sidebar.refresh_dir(self.fs.as_ref(), p);
                    }
                    self.sidebar.set_selected(Some(path.clone()));
                    true
                }
            }
            FsOp::DeleteFile { path, content } => {
                let has_unsaved_edits = self
                    .working_set
                    .find_by_path(path)
                    .is_some_and(|id| self.is_buffer_dirty(id));
                let mut cur_bytes = Vec::new();
                let matches_snapshot = !has_unsaved_edits
                    && self
                        .fs
                        .read_prefix_into(path, content.len().saturating_add(1), &mut cur_bytes)
                        .ok()
                        .flatten()
                        .is_some_and(|total| total as usize == content.len() && cur_bytes == *content);
                if !matches_snapshot {
                    self.show_toast("Cannot redo delete: file was modified", false, true);
                    false
                } else if let Err(e) = self.fs.remove_file(path) {
                    self.show_toast(format!("Redo failed: {e}"), false, true);
                    false
                } else {
                    self.close_buffers_under_path(path, host);
                    self.sidebar.invalidate_subtree(self.fs.as_ref(), path);
                    true
                }
            }
        };
        if ok {
            self.palette.invalidate_file_index();
            self.fs_undo.push_undo_without_clearing_redo(op);
            self.show_toast(done_msg, true, false);
        } else {
            self.fs_undo.push_redo(op);
        }
        self.mark_dirty();
        host.request_redraw();
        ok
    }

    fn execute_delete_path(&mut self, path: &Path, is_dir: bool, host: &mut dyn PlatformHost) {
        // Snapshot small single-file deletes (<= 256 KB) in memory so Gmail-style Undo works cleanly!
        let snapshot: Option<Vec<u8>> = if !is_dir {
            self.fs
                .open_read(path)
                .ok()
                .filter(|h| (h.len() as usize) <= MAX_DELETE_SNAPSHOT_BYTES)
                .and_then(|h| {
                    let mut buf = vec![0u8; h.len() as usize];
                    let mut got = 0usize;
                    while got < buf.len() {
                        match h.read_at(got as u64, &mut buf[got..]) {
                            Ok(0) => break,
                            Ok(n) => got += n,
                            Err(_) => return None,
                        }
                    }
                    buf.truncate(got);
                    Some(buf)
                })
        } else {
            None
        };
        let res = if is_dir {
            self.fs.remove_dir_all(path)
        } else {
            self.fs.remove_file(path)
        };
        match res {
            Ok(()) => {
                self.forget_evicted_views_under(path, is_dir);
                self.close_buffers_under_path(path, host);
                self.sidebar.invalidate_subtree(self.fs.as_ref(), path);
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("item");
                if let Some(content) = snapshot {
                    let op = FsOp::DeleteFile {
                        path: path.to_path_buf(),
                        content,
                    };
                    let msg = op.done_label();
                    self.fs_undo.push(op);
                    self.show_toast(msg, true, false);
                } else {
                    self.show_toast(format!("Deleted {name}"), false, false);
                }
            }
            Err(e) => {
                self.show_toast(format!("Delete failed: {e}"), false, true);
            }
        }
        self.mark_dirty();
        host.request_redraw();
    }

    fn commit_sidebar_prompt(
        &mut self,
        kind: SidebarPromptKind,
        raw_name: &str,
        host: &mut dyn PlatformHost,
    ) {
        let name = raw_name.trim();
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.contains('\\')
            || name.contains('\0')
        {
            self.show_toast("Invalid file or folder name", false, true);
            self.mark_dirty();
            host.request_redraw();
            return;
        }
        match kind {
            SidebarPromptKind::NewFile { parent } => {
                let dst = parent.join(name);
                if self.fs.stat(&dst).is_ok() {
                    self.show_toast(format!("{name} already exists"), false, true);
                } else {
                    match self.fs.write_atomic(&dst, false, &mut |_w| Ok(())) {
                        Ok(_) => {
                            let _ = self.sidebar.refresh_dir(self.fs.as_ref(), &parent);
                            self.palette.invalidate_file_index();
                            self.sidebar.set_selected(Some(dst.clone()));
                            let _ = self.open_file_with_mode(&dst, OpenMode::Keep, host);
                            self.sidebar.set_focused(false);
                            let op = FsOp::CreateFile { path: dst };
                            let msg = op.done_label();
                            self.fs_undo.push(op);
                            self.show_toast(msg, true, false);
                        }
                        Err(e) => self.show_toast(format!("Create failed: {e}"), false, true),
                    }
                }
            }
            SidebarPromptKind::NewFolder { parent } => {
                let dst = parent.join(name);
                match self.fs.create_dir(&dst, false) {
                    Ok(()) => {
                        let _ = self.sidebar.refresh_dir(self.fs.as_ref(), &parent);
                        self.palette.invalidate_file_index();
                        self.sidebar.set_selected(Some(dst.clone()));
                        let op = FsOp::CreateFolder { path: dst };
                        let msg = op.done_label();
                        self.fs_undo.push(op);
                        self.show_toast(msg, true, false);
                    }
                    Err(e) => self.show_toast(format!("Create folder failed: {e}"), false, true),
                }
            }
            SidebarPromptKind::Rename { target, is_dir } => {
                let Some(parent) = target.parent().map(Path::to_path_buf) else {
                    return;
                };
                let dst = parent.join(name);
                if dst == target {
                    self.mark_dirty();
                    host.request_redraw();
                    return;
                }
                self.execute_move_entry(&target, &dst, is_dir, true, host);
                return;
            }
        }
        self.mark_dirty();
        host.request_redraw();
    }

    fn update_buffers_after_rename(
        &mut self,
        from: &Path,
        to: &Path,
        is_dir: bool,
        host: &mut dyn PlatformHost,
    ) {
        let remap = |p: &Path| -> Option<PathBuf> {
            if !is_dir {
                (p == from).then(|| to.to_path_buf())
            } else if p.starts_with(from) {
                let rel = p.strip_prefix(from).ok()?;
                Some(if rel.as_os_str().is_empty() {
                    to.to_path_buf()
                } else {
                    to.join(rel)
                })
            } else {
                None
            }
        };
        let refresh_rename_rev = |fs: &dyn FileSystem, doc: &mut Document, new_p: &Path| {
            let cur_rev = doc.rev();
            if let Ok(st) = fs.stat(new_p) {
                if st.rev.dev == cur_rev.dev
                    && st.rev.ino == cur_rev.ino
                    && st.rev.size == cur_rev.size
                    && st.rev.mtime_ns == cur_rev.mtime_ns
                {
                    doc.set_rev(st.rev);
                }
            }
        };
        if let Some(new_p) = self.doc.path().and_then(remap) {
            let old_default =
                Language::from_path_with_overrides(self.doc.path(), &self.syntax_ext_map);
            self.doc.set_path(new_p.clone());
            refresh_rename_rev(self.fs.as_ref(), &mut self.doc, &new_p);
            let new_default =
                Language::from_path_with_overrides(self.doc.path(), &self.syntax_ext_map);
            if old_default != new_default {
                self.doc.set_language(new_default);
            }
            self.working_set.set_undo_sig(self.active_buf_id, (0, false, 0));
            self.sync_active_buffer_meta();
            self.sync_title(host);
        }
        let mut remapped_pane_ids: Vec<BufferId> = Vec::new();
        for pane in &mut self.other_panes {
            if let Some(new_p) = pane.doc.path().and_then(remap) {
                let old_default =
                    Language::from_path_with_overrides(pane.doc.path(), &self.syntax_ext_map);
                pane.doc.set_path(new_p.clone());
                refresh_rename_rev(self.fs.as_ref(), &mut pane.doc, &new_p);
                let new_default =
                    Language::from_path_with_overrides(pane.doc.path(), &self.syntax_ext_map);
                if old_default != new_default {
                    pane.doc.set_language(new_default);
                }
                remapped_pane_ids.push(pane.buf_id);
            }
        }
        for bid in remapped_pane_ids {
            self.working_set.set_undo_sig(bid, (0, false, 0));
        }
        self.working_set
            .remap_paths(self.fs.as_ref(), from, to, is_dir, &self.syntax_ext_map);
        self.sync_wrap_for_panes();
        for (p, _) in &mut self.evicted_views {
            if let Some(next) = remap(p) {
                *p = next;
            }
        }
        if self.session_store.remap_paths(from, to, is_dir) {
            self.save_session_if_changed();
        }
        if self.draft_store.remap_paths(from, to, is_dir) {
            if let Some(ref sd) = self.state_dir {
                let _ = self.draft_store.commit_and_gc(self.fs.as_ref(), sd);
            }
        }
        if let Some(sd) = self.state_dir.clone() {
            self.sync_live_undo_files(&sd);
            self.gc_undo_now();
        }
    }

    fn close_buffers_under_path(&mut self, path: &Path, host: &mut dyn PlatformHost) {
        for id in self.working_set.ids_under_path(path) {
            self.force_close_buffer(id, host);
        }
    }

    fn doc_metrics(&mut self, rasterizer: &mut dyn GlyphRasterizer) -> editor_platform::FontMetrics {
        let font_px = self.viewport.font_px(self.framebuffer.scale);
        self.atlas.metrics(rasterizer, FontStyle::Mono, font_px)
    }

    /// Immediately refresh any clean sibling split panes viewing the exact same saved file path
    /// so split-view saves reflect across panes on the same frame without waiting for FSEvents.
    fn sync_clean_sibling_panes_for_active_path(&mut self) {
        let Some(active_p) = self.doc.path().map(Path::to_path_buf) else {
            return;
        };
        let active_len = self.doc.len_bytes();
        let mut active_fp: Option<[u8; 32]> = None;
        for pane in &mut self.other_panes {
            if pane.doc.path() != Some(active_p.as_path()) {
                continue;
            }
            if !pane.doc.is_dirty() {
                if Self::check_and_reload_preserving_view(
                    self.fs.as_ref(),
                    &mut pane.doc,
                    &mut pane.caret,
                    &mut pane.anchor,
                    &mut pane.viewport.scroll_top_line,
                    &mut pane.viewport.scroll_sub_y_px,
                    &mut pane.viewport.scroll_x_px,
                ) == IdentityCheck::ReloadedClean
                {
                    pane.extra_cursors.clear();
                }
            } else if pane.doc.len_bytes() == active_len {
                // If a sibling pane was cloned from the same dirty buffer (or edited to identical
                // bytes) and the active pane just saved those exact bytes to disk, mark the
                // sibling clean by reloading from disk while preserving its view & language!
                let fp = *active_fp.get_or_insert_with(|| self.doc.content_fingerprint());
                if pane.doc.content_fingerprint() == fp {
                    let prev_lang = pane.doc.language();
                    let view = Self::capture_view_pos(
                        &mut pane.doc,
                        pane.caret,
                        pane.anchor,
                        pane.viewport.scroll_top_line,
                        pane.viewport.scroll_sub_y_px,
                        pane.viewport.scroll_x_px,
                    );
                    if pane.doc.reload(self.fs.as_ref()).is_ok() {
                        pane.doc.set_language(prev_lang);
                        Self::apply_view_pos(
                            &mut pane.doc,
                            &mut pane.caret,
                            &mut pane.anchor,
                            &mut pane.viewport.scroll_top_line,
                            &mut pane.viewport.scroll_sub_y_px,
                            &mut pane.viewport.scroll_x_px,
                            view,
                        );
                        pane.extra_cursors.clear();
                    }
                }
            }
        }
    }

    fn save_current(&mut self, host: &mut dyn PlatformHost) -> bool {
        if self.doc.path().is_none() {
            return self.save_as_dialog(host);
        }
        match self.doc.save(self.fs.as_ref(), None, false) {
            Ok(report) => {
                // Saving NEVER removes a Kept tab from `open` or `pinned`!
                self.sync_clean_sibling_panes_for_active_path();
                self.sync_active_buffer_meta();
                let _ = self.sync_backups_now();
                self.gc_undo_now();
                self.sync_title(host);
                self.refresh_git_workspace(host, true);
                self.set_notice(format!("Saved ({})", report.method.as_str()), false);
                host.request_redraw();
                true
            }
            Err(editor_core::DocumentError::Conflict { .. }) => {
                let name = self.doc.file_name().to_string();
                self.pending_discard = Some(PendingDiscardAction::ConfirmSaveConflict);
                self.confirm_modal.open_save_conflict(&name);
                self.mark_dirty();
                host.request_redraw();
                false
            }
            Err(e) => {
                self.set_notice(format!("Save failed: {e}"), true);
                host.request_redraw();
                false
            }
        }
    }

    fn save_as_dialog(&mut self, host: &mut dyn PlatformHost) -> bool {
        let Some(dst) = host.save_file_dialog(Some(self.doc.file_name())) else {
            return false;
        };
        match self.doc.save_as(self.fs.as_ref(), &dst, None, false) {
            Ok(_) => {
                self.apply_language_override_to_active();
                self.sync_wrap_for_panes();
                self.working_set.set_undo_sig(self.active_buf_id, (0, false, 0));
                self.sync_active_buffer_meta();
                self.working_set.graduate_preview(self.active_buf_id);
                let _ = self.sync_backups_now();
                self.save_session_if_changed();
                self.gc_undo_now();
                self.sync_title(host);
                self.sidebar.refresh(self.fs.as_ref());
                if let Some(p) = self.doc.path().map(Path::to_path_buf) {
                    if self.sidebar.is_under_root(&p) {
                        self.sidebar.reveal(self.fs.as_ref(), &p);
                    }
                }
                self.refresh_git_workspace(host, true);
                self.refresh_git_head_for_active_doc();
                self.set_notice("Saved", false);
                host.request_redraw();
                true
            }
            Err(e) => {
                self.set_notice(format!("Save As failed: {e}"), true);
                host.request_redraw();
                false
            }
        }
    }

    fn jump_active_to_location(
        &mut self,
        line_0based: Option<usize>,
        col_bytes: Option<usize>,
        rasterizer: &mut dyn GlyphRasterizer,
    ) {
        if let Some(line) = line_0based {
            self.doc.tree_mut().ensure_indexed_for_line(line + 16);
            let clamped = line.min(self.doc.editable_line_count().saturating_sub(1));
            if let Some((start, content_end, _)) = self.doc.line_byte_range(clamped) {
                let raw_off = start + (col_bytes.unwrap_or(0) as u64).min(content_end - start);
                let off = Self::snap_doc_offset(&mut self.doc, raw_off);
                self.caret = off;
                self.anchor = off;
                self.extra_cursors.clear();
                self.viewport.scroll_top_line = clamped.saturating_sub(6);
                self.viewport.scroll_sub_y_px = 0.0;
            }
            self.ensure_active_caret_visible(rasterizer);
        }
    }

    fn open_at_location(
        &mut self,
        path: &Path,
        line_0based: Option<usize>,
        col_bytes: Option<usize>,
        rasterizer: &mut dyn GlyphRasterizer,
        host: &mut dyn PlatformHost,
    ) {
        let res = self.open_file_with_mode(path, OpenMode::Keep, host);
        match res {
            Ok(_) => {
                self.sidebar.set_focused(false);
                self.jump_active_to_location(line_0based, col_bytes, rasterizer);
                self.mark_dirty();
                host.request_redraw();
            }
            Err(e) => self.set_notice(e, true),
        }
    }

    fn palette_command_entries(&self) -> Vec<editor_render::PaletteCommandEntry> {
        let mut entries = Vec::with_capacity(76);
        for item in self.keymap.to_display_items() {
            if !item.runnable || item.id == "command-palette" {
                continue;
            }
            entries.push(editor_render::PaletteCommandEntry {
                id: item.id.to_string(),
                title: item.label.to_string(),
                category: item.category.to_string(),
                shortcut: item.keys,
            });
        }
        if let Some(active_path) = self.doc.path() {
            entries.push(editor_render::PaletteCommandEntry {
                id: "copy-path".to_string(),
                title: "Copy path".to_string(),
                category: "File & Navigation".to_string(),
                shortcut: String::new(),
            });
            if self.relative_path_in_workspace(active_path).is_some() {
                entries.push(editor_render::PaletteCommandEntry {
                    id: "copy-relative-path".to_string(),
                    title: "Copy relative path".to_string(),
                    category: "File & Navigation".to_string(),
                    shortcut: String::new(),
                });
            }
        }
        if self.doc.path().is_some() || self.sidebar.root().is_some() {
            entries.push(editor_render::PaletteCommandEntry {
                id: "reveal-in-file-manager".to_string(),
                title: self.conv.reveal_label.to_string(),
                category: "File & Navigation".to_string(),
                shortcut: String::new(),
            });
        }
        let extras: &[(&str, &str, &str)] = &[
            ("theme-system", "Use system theme", "Appearance"),
            ("theme-light", "Use light theme", "Appearance"),
            ("theme-dark", "Use dark theme", "Appearance"),
            ("syntax-style:editorial", "Syntax theme: Editorial", "Appearance"),
            ("syntax-style:monochrome", "Syntax theme: Monochrome", "Appearance"),
            ("syntax-style:studio", "Syntax theme: Studio", "Appearance"),
            ("syntax-style:warm", "Syntax theme: Warm", "Appearance"),
            ("toggle-syntax-style", "Cycle syntax colour style", "Appearance"),
            ("sidebar-left", "Move sidebar to left", "Panes & View"),
            ("sidebar-right", "Move sidebar to right", "Panes & View"),
            ("sidebar-width:reset", "Reset sidebar width to default", "Panes & View"),
            ("pane-ratio:reset", "Reset split pane sizes to 50/50", "Panes & View"),
            ("toggle-auto-pairs", "Toggle auto-pairs & smart indent", "Editing"),
            ("sidebar-new-file", "Sidebar: New file", "File & Navigation"),
            ("sidebar-new-folder", "Sidebar: New folder", "File & Navigation"),
            ("sidebar-rename", "Sidebar: Rename selected", "File & Navigation"),
            ("sidebar-delete", "Sidebar: Delete selected", "File & Navigation"),
            ("sidebar-undo", "Sidebar: Undo file action", "File & Navigation"),
            ("sidebar-redo", "Sidebar: Redo file action", "File & Navigation"),
            ("reload", "Reload file from disk", "File & Navigation"),
            ("check-updates", "Check for updates", "Application"),
            ("toggle-auto-updates", "Toggle automatic update checks", "Application"),
        ];
        for &(id, title, category) in extras {
            entries.push(editor_render::PaletteCommandEntry {
                id: id.to_string(),
                title: title.to_string(),
                category: category.to_string(),
                shortcut: String::new(),
            });
        }
        entries
    }

    fn dirty_open_files_snapshot(&mut self) -> Vec<(PathBuf, Vec<u8>)> {
        const MAX_DIRTY_BYTES: u64 = 1024 * 1024;
        let mut out = Vec::new();
        if self.doc.is_dirty() {
            if let Some(p) = self.doc.path().map(Path::to_path_buf) {
                let len = self.doc.len_bytes();
                if len <= MAX_DIRTY_BYTES {
                    let mut buf = Vec::with_capacity(len as usize);
                    self.doc.tree_mut().read_range(0, len as usize, &mut buf);
                    out.push((p, buf));
                }
            }
        }
        for pane in &mut self.other_panes {
            if pane.doc.is_dirty() {
                if let Some(p) = pane.doc.path().map(Path::to_path_buf) {
                    if !out.iter().any(|(ep, _)| ep == &p) {
                        let len = pane.doc.len_bytes();
                        if len <= MAX_DIRTY_BYTES {
                            let mut buf = Vec::with_capacity(len as usize);
                            pane.doc.tree_mut().read_range(0, len as usize, &mut buf);
                            out.push((p, buf));
                        }
                    }
                }
            }
        }
        for (p, buf) in self.working_set.dirty_parked_snapshots(MAX_DIRTY_BYTES) {
            if !out.iter().any(|(ep, _)| ep == &p) {
                out.push((p, buf));
            }
        }
        out
    }

    fn handle_palette_action(
        &mut self,
        act: PaletteAction,
        rasterizer: &mut dyn GlyphRasterizer,
        host: &mut dyn PlatformHost,
    ) {
        match act {
            PaletteAction::None => {}
            PaletteAction::Close | PaletteAction::Changed => {
                self.mark_dirty();
                host.request_redraw();
            }
            PaletteAction::Open {
                path,
                line_0based,
                col_bytes,
                target,
            } => {
                let opened_in_split = match target {
                    PaletteOpenTarget::Current => false,
                    PaletteOpenTarget::SplitRight => {
                        let a = self.active_id;
                        let zone = if self.arrangement.can_insert(a, DropZone::Right) {
                            DropZone::Right
                        } else {
                            DropZone::Bottom
                        };
                        self.split_pane_at(a, zone, Some(&path), host)
                    }
                    PaletteOpenTarget::SplitDown => {
                        let a = self.active_id;
                        let zone = if self.arrangement.can_insert(a, DropZone::Bottom) {
                            DropZone::Bottom
                        } else {
                            DropZone::Right
                        };
                        self.split_pane_at(a, zone, Some(&path), host)
                    }
                };
                if opened_in_split {
                    self.sidebar.set_focused(false);
                    self.jump_active_to_location(line_0based, col_bytes, rasterizer);
                    self.mark_dirty();
                    host.request_redraw();
                } else {
                    self.open_at_location(&path, line_0based, col_bytes, rasterizer, host);
                }
            }
            PaletteAction::RunCommand(id) => {
                if let Some(cmd) = self.keymap.command_for_id(&id) {
                    self.handle_command(cmd, rasterizer, host);
                } else {
                    let _ = self.execute_ipc(
                        &editor_platform::ipc::IpcCommand::Action(id),
                        rasterizer,
                        host,
                    );
                }
            }
            PaletteAction::RequestReplaceAll {
                query,
                replacement,
                options,
                files,
                match_count,
            } => {
                if match_count == 0 || files.is_empty() {
                    self.set_notice("No matches to replace", false);
                    self.mark_dirty();
                    host.request_redraw();
                } else {
                    let file_count = files.len();
                    self.palette.close();
                    self.pending_discard = Some(PendingDiscardAction::ConfirmReplaceInFiles {
                        query,
                        replacement,
                        options,
                        files,
                    });
                    self.confirm_modal
                        .open_confirm_replace_all(match_count, file_count);
                    self.mark_dirty();
                    host.request_redraw();
                }
            }
        }
    }

    fn handle_pins_action(&mut self, act: PinsAction, host: &mut dyn PlatformHost) {
        match act {
            PinsAction::None => {}
            PinsAction::Changed | PinsAction::Close => {
                self.mark_dirty();
                host.request_redraw();
            }
            PinsAction::JumpToBuffer { id, target } => match target {
                PaletteOpenTarget::Current => {
                    self.activate_buffer(id, host);
                }
                PaletteOpenTarget::SplitRight => {
                    let a = self.active_id;
                    let zone = if self.arrangement.can_insert(a, DropZone::Right) {
                        DropZone::Right
                    } else {
                        DropZone::Bottom
                    };
                    self.split_buffer_at(a, zone, id, host);
                }
                PaletteOpenTarget::SplitDown => {
                    let a = self.active_id;
                    let zone = if self.arrangement.can_insert(a, DropZone::Bottom) {
                        DropZone::Bottom
                    } else {
                        DropZone::Right
                    };
                    self.split_buffer_at(a, zone, id, host);
                }
            },
            PinsAction::JumpPin(slot) => {
                self.jump_to_pin(slot, host);
            }
            PinsAction::MovePin { slot_0based, delta } => {
                let id_before = self.working_set.pinned.get(slot_0based).copied();
                if self.working_set.nudge_pin(slot_0based, delta) {
                    self.refresh_pins_overlay(id_before);
                    self.mark_dirty();
                    host.request_redraw();
                }
            }
            PinsAction::TogglePin(id) => {
                self.toggle_pin_buffer(id, host);
                self.refresh_pins_overlay(Some(id));
                self.mark_dirty();
                host.request_redraw();
            }
            PinsAction::RemoveOrClose(id) => {
                if self.working_set.is_pinned(id) {
                    // In Pinned & Open Files modal, `d` on a pinned slot unpins it cleanly without losing the file.
                    let _ = self.working_set.toggle_pin(id);
                    self.refresh_pins_overlay(None);
                    self.mark_dirty();
                    host.request_redraw();
                } else {
                    if self.is_buffer_dirty(id) {
                        self.pins_overlay.close();
                        self.request_close_buffer(id, host);
                    } else {
                        self.force_close_buffer(id, host);
                        self.refresh_pins_overlay(None);
                        self.mark_dirty();
                        host.request_redraw();
                    }
                }
            }
        }
    }

    fn handle_shortcuts_action(
        &mut self,
        act: ShortcutsAction,
        rasterizer: &mut dyn GlyphRasterizer,
        host: &mut dyn PlatformHost,
    ) {
        match act {
            ShortcutsAction::None => {}
            ShortcutsAction::Changed | ShortcutsAction::Close => {
                self.mark_dirty();
                host.request_redraw();
            }
            ShortcutsAction::RunAction(id) => {
                let cmd = editor_platform::ipc::IpcCommand::Action(id.to_string());
                let _ = self.execute_ipc(&cmd, rasterizer, host);
                self.mark_dirty();
                host.request_redraw();
            }
        }
    }

    fn active_text_input_mut(&mut self) -> Option<&mut editor_render::TextInput> {
        if self.shortcuts.visible {
            Some(&mut self.shortcuts.input)
        } else if self.palette.is_open() {
            if self.palette.replace_input.focused {
                Some(&mut self.palette.replace_input)
            } else if self.palette.path_filter_input.focused {
                Some(&mut self.palette.path_filter_input)
            } else {
                Some(&mut self.palette.input)
            }
        } else if self.sidebar.is_prompt_open() {
            self.sidebar.active_prompt_input_mut()
        } else if self.goto_line.visible {
            Some(&mut self.goto_line.input)
        } else if self.find_bar.visible && self.find_bar.find_input.focused {
            Some(&mut self.find_bar.find_input)
        } else if self.find_bar.visible && self.find_bar.replace_input.focused {
            Some(&mut self.find_bar.replace_input)
        } else {
            None
        }
    }

    fn handle_command(
        &mut self,
        cmd: AppCommand,
        rasterizer: &mut dyn GlyphRasterizer,
        host: &mut dyn PlatformHost,
    ) {
        // A command from the menu bar while the window is closed or hidden brings it back,
        // unless it makes sense without a window.
        if !self.window_visible
            && !matches!(
                cmd,
                AppCommand::Quit
                    | AppCommand::CloseWindow
                    | AppCommand::CheckForUpdates
                    | AppCommand::SetTheme(_)
                    | AppCommand::ToggleSyntaxStyle
            )
        {
            host.show_window();
        }
        match cmd {
            AppCommand::NewFile | AppCommand::NewTab => {
                self.sidebar.set_focused(false);
                self.new_tab(host);
            }
            AppCommand::CloseTab => {
                if self.is_split() && !self.zoomed {
                    self.request_close_active_pane(host);
                } else if self.is_initial_empty_untitled() {
                    self.handle_command(AppCommand::CloseWindow, rasterizer, host);
                } else {
                    let cur = self.active_buf_id;
                    self.request_close_buffer(cur, host);
                }
            }
            AppCommand::CloseWindow => {
                if let Some(dirty_id) = self.first_dirty_buffer() {
                    if matches!(
                        self.sync_backups_now(),
                        Ok(BackupSyncOutcome::AllBackedUp)
                    ) {
                        self.save_session(host);
                        self.gc_undo_now();
                        self.trim_idle_caches();
                        self.close_window(host);
                    } else {
                        self.activate_buffer(dirty_id, host);
                        self.request_discard_or_run(PendingDiscardAction::CloseWindow, host);
                    }
                } else {
                    let _ = self.sync_backups_now();
                    self.save_session(host);
                    self.gc_undo_now();
                    self.trim_idle_caches();
                    self.close_window(host);
                }
            }
            AppCommand::OpenFile => {
                if let Some(path) = host.open_file_dialog() {
                    if let Err(e) = self.open_file(&path, host) {
                        self.set_notice(e, true);
                    }
                }
            }
            AppCommand::OpenFolder => {
                if let Some(dir) = host.open_folder_dialog() {
                    self.open_folder(&dir, host);
                }
            }
            AppCommand::Save => {
                self.save_current(host);
            }
            AppCommand::SaveAs => {
                self.save_as_dialog(host);
            }
            AppCommand::Reload => {
                self.request_discard_or_run(PendingDiscardAction::Reload, host);
            }
            AppCommand::Undo => {
                if self.sidebar.is_focused() && !self.sidebar.is_prompt_open() {
                    self.undo_sidebar_fs_op(host);
                    return;
                }
                self.extra_cursors.clear();
                if let Some(pos) = self.doc.undo() {
                    self.caret = pos.min(self.doc.len_bytes());
                    self.anchor = self.caret;
                    self.after_document_mutated(rasterizer, host);
                }
            }
            AppCommand::Redo => {
                if self.sidebar.is_focused() && !self.sidebar.is_prompt_open() {
                    self.redo_sidebar_fs_op(host);
                    return;
                }
                self.extra_cursors.clear();
                if let Some(pos) = self.doc.redo() {
                    self.caret = pos.min(self.doc.len_bytes());
                    self.anchor = self.caret;
                    self.after_document_mutated(rasterizer, host);
                }
            }
            AppCommand::Copy => {
                // Route menu Copy to focused TextInput when Find / Go-To-Line is active!
                if let Some(inp) = self.active_text_input_mut() {
                    if inp.has_selection() {
                        let s = inp.selected_text().to_string();
                        host.clipboard_set(&s);
                    }
                    return;
                }
                if !self.extra_cursors.is_empty() {
                    if let Some(joined) = self.multi_cursor_selected_text() {
                        host.clipboard_set(&joined);
                    }
                    return;
                }
                if let Some(text) = self.selected_text() {
                    host.clipboard_set(&text);
                }
            }
            AppCommand::Cut => {
                let in_shortcuts = self.shortcuts.visible;
                let in_find = self.find_bar.visible && self.find_bar.find_input.focused;
                let in_palette_query = self.palette.is_open() && !self.palette.replace_input.focused;
                if let Some(inp) = self.active_text_input_mut() {
                    if inp.has_selection() {
                        let s = inp.selected_text().to_string();
                        host.clipboard_set(&s);
                        inp.delete_selection();
                        if in_shortcuts {
                            self.shortcuts.refresh_filter();
                        } else if in_palette_query {
                            self.palette.refresh_results(self.fs.as_ref());
                        } else if in_find {
                            self.refresh_search();
                        }
                        self.mark_dirty();
                        host.request_redraw();
                    }
                    return;
                }
                if !self.extra_cursors.is_empty() {
                    if let Some(joined) = self.multi_cursor_selected_text() {
                        host.clipboard_set(&joined);
                        self.multi_cursor_apply_text("", rasterizer, host);
                    }
                    return;
                }
                if let Some(text) = self.selected_text() {
                    host.clipboard_set(&text);
                    let (a, b) = self.selection().unwrap();
                    if let Ok(pos) = self.doc.edit(a, b - a, "", self.now_ms, false) {
                        self.caret = pos;
                        self.anchor = pos;
                        self.after_document_mutated(rasterizer, host);
                    }
                }
            }
            AppCommand::Paste => {
                let in_shortcuts = self.shortcuts.visible;
                let in_find = self.find_bar.visible && self.find_bar.find_input.focused;
                let in_palette_query = self.palette.is_open() && !self.palette.replace_input.focused;
                if let Some(clip) = host.clipboard_get() {
                    if let Some(inp) = self.active_text_input_mut() {
                        inp.insert_str(&clip);
                        if in_shortcuts {
                            self.shortcuts.refresh_filter();
                        } else if in_palette_query {
                            self.palette.refresh_results(self.fs.as_ref());
                        } else if in_find {
                            self.refresh_search();
                        }
                        self.mark_dirty();
                        host.request_redraw();
                        return;
                    }
                    if !self.extra_cursors.is_empty() {
                        self.multi_cursor_paste(&clip, rasterizer, host);
                        return;
                    }
                    let (start, removed) = self
                        .selection()
                        .map(|(a, b)| (a, b - a))
                        .unwrap_or((self.caret, 0));
                    if let Ok(pos) = self.doc.edit(start, removed, &clip, self.now_ms, false) {
                        self.caret = pos;
                        self.anchor = pos;
                        self.after_document_mutated(rasterizer, host);
                    }
                }
            }
            AppCommand::SelectAll => {
                if let Some(inp) = self.active_text_input_mut() {
                    inp.select_all();
                    self.mark_dirty();
                    host.request_redraw();
                    return;
                }
                self.extra_cursors.clear();
                self.doc.tree_mut().ensure_fully_indexed();
                self.anchor = 0;
                self.caret = self.doc.len_bytes();
                self.mark_dirty();
                host.request_redraw();
            }
            AppCommand::Find => {
                self.goto_line.close();
                self.sidebar.set_focused(false);
                let seed = self.selected_text();
                self.find_bar.open(false, seed.as_deref());
                self.recompute_layout();
                self.refresh_search();
                self.mark_dirty();
                host.request_redraw();
            }
            AppCommand::Replace => {
                self.goto_line.close();
                self.sidebar.set_focused(false);
                let seed = self.selected_text();
                self.find_bar.open(true, seed.as_deref());
                self.recompute_layout();
                self.refresh_search();
                self.mark_dirty();
                host.request_redraw();
            }
            AppCommand::FindNext => {
                self.jump_search_match(true, rasterizer, host);
            }
            AppCommand::FindPrev => {
                self.jump_search_match(false, rasterizer, host);
            }
            AppCommand::GoToLine => {
                self.close_context_menu();
                self.find_bar.close();
                self.palette.close();
                self.sidebar.set_focused(false);
                let (line, _) = self.doc.byte_to_line_col(self.caret);
                self.goto_line.open(line + 1);
                self.recompute_layout();
                self.mark_dirty();
                host.request_redraw();
            }
            AppCommand::NextGitChange => {
                self.jump_git_change(true, rasterizer, host);
            }
            AppCommand::PrevGitChange => {
                self.jump_git_change(false, rasterizer, host);
            }
            AppCommand::QuickOpen => {
                self.close_context_menu();
                self.goto_line.close();
                self.sidebar.set_focused(false);
                self.palette.set_async_runtime(
                    self.services.clone().map(|w| (Arc::clone(&self.fs), w)),
                );
                let root = self
                    .sidebar
                    .root()
                    .map(Path::to_path_buf)
                    .or_else(|| self.doc.path().and_then(|p| p.parent()).map(Path::to_path_buf));
                let dirty = self.dirty_open_files_snapshot();
                self.palette
                    .open_quick_open_with_dirty(self.fs.as_ref(), root.as_deref(), dirty);
                self.mark_dirty();
                host.request_redraw();
            }
            AppCommand::CommandPalette => {
                self.close_context_menu();
                self.goto_line.close();
                self.shortcuts.close();
                self.pins_overlay.close();
                self.sidebar.set_focused(false);
                let entries = self.palette_command_entries();
                self.palette.open_commands(entries);
                self.mark_dirty();
                host.request_redraw();
            }
            AppCommand::ProjectSearch => {
                self.close_context_menu();
                self.goto_line.close();
                self.sidebar.set_focused(false);
                self.palette.set_async_runtime(
                    self.services.clone().map(|w| (Arc::clone(&self.fs), w)),
                );
                let seed = self.selected_text();
                let root = self
                    .sidebar
                    .root()
                    .map(Path::to_path_buf)
                    .or_else(|| self.doc.path().and_then(|p| p.parent()).map(Path::to_path_buf));
                let dirty = self.dirty_open_files_snapshot();
                self.palette.open_project_search_with_dirty(
                    self.fs.as_ref(),
                    root.as_deref(),
                    seed.as_deref(),
                    dirty,
                );
                self.mark_dirty();
                host.request_redraw();
            }
            AppCommand::DuplicateLine => {
                self.duplicate_current_line(rasterizer, host);
            }
            AppCommand::DeleteLine => {
                self.delete_current_line(rasterizer, host);
            }
            AppCommand::MoveLineUp => {
                self.move_current_line(true, rasterizer, host);
            }
            AppCommand::MoveLineDown => {
                self.move_current_line(false, rasterizer, host);
            }
            AppCommand::ToggleComment => {
                self.toggle_line_comment(rasterizer, host);
            }
            AppCommand::SelectNextOccurrence => {
                self.select_next_occurrence(rasterizer, host);
            }
            AppCommand::ToggleWrap => {
                self.viewport.toggle_wrap();
                let enabled = self.viewport.word_wrap;
                if let Some(ext) = file_ext_key(self.doc.path()) {
                    self.wrap_by_ext.insert(ext.clone(), enabled);
                    self.set_notice(
                        format!(
                            "Word wrap {} for .{ext}",
                            if enabled { "on" } else { "off" }
                        ),
                        false,
                    );
                } else {
                    self.default_word_wrap = enabled;
                    self.set_notice(
                        if enabled {
                            "Word wrap on (default)"
                        } else {
                            "Word wrap off (default)"
                        },
                        false,
                    );
                }
                self.sync_wrap_for_panes();
                self.save_preferences(host);
                self.mark_dirty();
                host.request_redraw();
            }
            AppCommand::ToggleSidebar => {
                self.toggle_sidebar(host);
            }
            AppCommand::FocusSidebar => {
                self.focus_sidebar(host);
            }
            AppCommand::ToggleSidebarSide => {
                self.toggle_sidebar_side(host);
            }
            AppCommand::SplitPane => {
                self.sidebar.set_focused(false);
                self.split_pane_with(None, host);
            }
            AppCommand::SplitPaneDown => {
                self.sidebar.set_focused(false);
                self.split_pane_down(None, host);
            }
            AppCommand::CloseSplit => {
                self.request_close_active_pane(host);
            }
            AppCommand::OnlyActivePane => {
                self.only_active_pane(host);
            }
            AppCommand::ToggleZoomPane => {
                self.toggle_zoom_pane(host);
            }
            AppCommand::TogglePin => {
                let id = self.active_buf_id;
                self.toggle_pin_buffer(id, host);
            }
            AppCommand::JumpPin(slot) => {
                self.sidebar.set_focused(false);
                self.jump_to_pin(slot, host);
            }
            AppCommand::ShowPins => {
                self.close_context_menu();
                if self.pins_overlay.visible {
                    self.pins_overlay.close();
                } else {
                    self.palette.close();
                    self.shortcuts.close();
                    self.goto_line.close();
                    self.sidebar.set_focused(false);
                    self.refresh_pins_overlay(None);
                }
                self.mark_dirty();
                host.request_redraw();
            }
            AppCommand::NextTab => {
                self.sidebar.set_focused(false);
                self.step_tab(1, host);
            }
            AppCommand::PrevTab => {
                self.sidebar.set_focused(false);
                self.step_tab(-1, host);
            }
            AppCommand::ToggleLastBuffer => {
                self.sidebar.set_focused(false);
                self.toggle_last_buffer(host);
            }
            AppCommand::SwapPanes => {
                self.sidebar.set_focused(false);
                self.swap_panes(host);
            }
            AppCommand::FocusLeftPane => {
                self.sidebar.set_focused(false);
                self.focus_direction(Direction::Left, host);
            }
            AppCommand::FocusRightPane => {
                self.sidebar.set_focused(false);
                self.focus_direction(Direction::Right, host);
            }
            AppCommand::FocusUpPane => {
                self.sidebar.set_focused(false);
                self.focus_direction(Direction::Up, host);
            }
            AppCommand::FocusDownPane => {
                self.sidebar.set_focused(false);
                self.focus_direction(Direction::Down, host);
            }
            AppCommand::FocusNextPane => {
                self.sidebar.set_focused(false);
                self.focus_next_pane(host);
            }
            AppCommand::ZoomIn => {
                self.viewport.zoom_in();
                for pane in &mut self.other_panes {
                    pane.viewport.zoom_in();
                }
                self.save_preferences(host);
                self.mark_dirty();
                host.request_redraw();
            }
            AppCommand::ZoomOut => {
                self.viewport.zoom_out();
                for pane in &mut self.other_panes {
                    pane.viewport.zoom_out();
                }
                self.save_preferences(host);
                self.mark_dirty();
                host.request_redraw();
            }
            AppCommand::ZoomReset => {
                self.viewport.zoom_reset();
                for pane in &mut self.other_panes {
                    pane.viewport.zoom_reset();
                }
                self.save_preferences(host);
                self.mark_dirty();
                host.request_redraw();
            }
            AppCommand::SetTheme(pref) => {
                self.theme_pref = pref;
                self.save_preferences(host);
                self.mark_dirty();
                host.request_redraw();
            }
            AppCommand::ToggleSyntaxStyle => {
                let next = match self.syntax_theme.preset {
                    SyntaxThemePreset::Monochrome => SyntaxThemePreset::Editorial,
                    _ => SyntaxThemePreset::Monochrome,
                };
                self.set_syntax_style(next, host);
            }
            AppCommand::ShowShortcuts => {
                if self.shortcuts.visible {
                    self.shortcuts.close();
                } else {
                    self.palette.close();
                    self.goto_line.close();
                    self.shortcuts.open(self.keymap.to_display_items());
                }
                self.mark_dirty();
                host.request_redraw();
            }
            AppCommand::ToggleVimMode => {
                let enabled = self.vim.toggle();
                self.save_preferences(host);
                self.set_notice(
                    if enabled {
                        "Vim mode enabled (Normal)"
                    } else {
                        "Vim mode disabled"
                    },
                    false,
                );
                self.mark_dirty();
                host.request_redraw();
            }
            AppCommand::ToggleViewMode => {
                self.toggle_view_mode(host);
            }
            AppCommand::CheckForUpdates => {
                self.check_for_updates(true, host);
            }
            AppCommand::Quit => {
                if let Some(dirty_id) = self.first_dirty_buffer() {
                    if matches!(
                        self.sync_backups_now(),
                        Ok(BackupSyncOutcome::AllBackedUp)
                    ) {
                        self.save_session(host);
                        self.gc_undo_now();
                        self.request_quit(host);
                    } else {
                        self.activate_buffer(dirty_id, host);
                        self.request_discard_or_run(PendingDiscardAction::Quit, host);
                    }
                } else {
                    let _ = self.sync_backups_now();
                    self.save_session(host);
                    self.gc_undo_now();
                    self.request_quit(host);
                }
            }
        }
    }

    fn handle_key_down(
        &mut self,
        key: Key,
        mods: Modifiers,
        text: Option<&str>,
        rasterizer: &mut dyn GlyphRasterizer,
        host: &mut dyn PlatformHost,
    ) {
        // 1. Context-scoped shortcut dispatch via single-source-of-truth `self.keymap`.
        if self.find_bar.visible {
            if let Some(cmd) = self.keymap.resolve(KeyScope::FindBar, key, mods) {
                self.handle_command(cmd, rasterizer, host);
                return;
            }
        }
        if let Some(cmd) = self.keymap.resolve(KeyScope::Global, key, mods) {
            self.handle_command(cmd, rasterizer, host);
            return;
        }

        // Route to Go-To-Line bar if open.
        if self.goto_line.visible {
            if key == Key::Escape {
                self.goto_line.close();
                self.recompute_layout();
                self.mark_dirty();
                host.request_redraw();
                return;
            }
            if key == Key::Enter {
                if let Some(line1) = self.goto_line.parsed_line_1based() {
                    let target = line1.saturating_sub(1);
                    self.doc.tree_mut().ensure_indexed_for_line(target);
                    let clamped = target.min(self.doc.editable_line_count().saturating_sub(1));
                    if let Some((start, _, _)) = self.doc.line_byte_range(clamped) {
                        self.caret = start;
                        self.anchor = start;
                        self.extra_cursors.clear();
                        let m = self.doc_metrics(rasterizer);
                        self.viewport
                            .ensure_caret_visible(&mut self.doc, self.caret, m, self.framebuffer.scale);
                    }
                }
                self.goto_line.close();
                self.recompute_layout();
                self.mark_dirty();
                host.request_redraw();
                return;
            }
            let clip = host.clipboard_get();
            let (_, copied) = self
                .goto_line
                .input
                .handle_key(key, mods, text, clip.as_deref());
            if let Some(c) = copied {
                host.clipboard_set(&c);
            }
            self.mark_dirty();
            host.request_redraw();
            return;
        }

        // Route to Find / Replace bar if focused.
        if self.find_bar.is_focused() {
            if mods.primary() && mods.alt && !mods.shift && !mods.ctrl {
                match key {
                    Key::Char('c') | Key::Char('C') => {
                        self.find_bar.case_sensitive = !self.find_bar.case_sensitive;
                        self.refresh_search();
                        self.mark_dirty();
                        host.request_redraw();
                        return;
                    }
                    Key::Char('w') | Key::Char('W') => {
                        self.find_bar.whole_word = !self.find_bar.whole_word;
                        self.refresh_search();
                        self.mark_dirty();
                        host.request_redraw();
                        return;
                    }
                    Key::Char('r') | Key::Char('R') => {
                        self.find_bar.regex = !self.find_bar.regex;
                        self.refresh_search();
                        self.mark_dirty();
                        host.request_redraw();
                        return;
                    }
                    _ => {}
                }
            }
            if key == Key::Escape {
                self.find_bar.close();
                self.search_matches.clear();
                self.active_match = None;
                self.recompute_layout();
                self.mark_dirty();
                host.request_redraw();
                return;
            }
            if key == Key::Tab && self.find_bar.show_replace {
                let f = self.find_bar.find_input.focused;
                self.find_bar.find_input.focused = !f;
                self.find_bar.replace_input.focused = f;
                self.mark_dirty();
                host.request_redraw();
                return;
            }
            if key == Key::Enter {
                if self.find_bar.find_input.focused {
                    self.jump_search_match(!mods.shift, rasterizer, host);
                } else if self.find_bar.replace_input.focused {
                    self.replace_active_match(rasterizer, host);
                }
                return;
            }
            let clip = host.clipboard_get();
            if self.find_bar.find_input.focused {
                let (changed, copied) = self
                    .find_bar
                    .find_input
                    .handle_key(key, mods, text, clip.as_deref());
                if let Some(c) = copied {
                    host.clipboard_set(&c);
                }
                if changed {
                    self.refresh_search();
                    if let Some(idx) = self.active_match {
                        self.select_match(idx, rasterizer);
                    }
                }
            } else {
                let (_, copied) = self
                    .find_bar
                    .replace_input
                    .handle_key(key, mods, text, clip.as_deref());
                if let Some(c) = copied {
                    host.clipboard_set(&c);
                }
            }
            self.mark_dirty();
            host.request_redraw();
            return;
        }

        // Route to Sidebar inline prompt (New File / New Folder / Rename) when active.
        if self.sidebar.is_prompt_open() {
            let clip = host.clipboard_get();
            let (act, copied) =
                self.sidebar
                    .handle_prompt_key(key, mods, text, clip.as_deref());
            if let Some(c) = copied {
                host.clipboard_set(&c);
            }
            match act {
                SidebarPromptAction::None => {}
                SidebarPromptAction::Changed | SidebarPromptAction::Cancel => {
                    self.mark_dirty_rect(self.layout.sidebar);
                    host.request_redraw();
                }
                SidebarPromptAction::Submit { kind, name } => {
                    self.commit_sidebar_prompt(kind, &name, host);
                }
            }
            return;
        }

        // Route to Sidebar if focused.
        if self.sidebar.is_focused() {
            // Scoped sidebar Undo / Redo (`⌘Z` / `⇧⌘Z`): reverts sidebar FS ops without touching open files!
            if let Some(cmd) = self.keymap.resolve(KeyScope::Document, key, mods) {
                if matches!(cmd, AppCommand::Undo | AppCommand::Redo) {
                    self.handle_command(cmd, rasterizer, host);
                    return;
                }
            }
            if key == Key::Escape {
                self.sidebar.set_focused(false);
                self.mark_dirty();
                host.request_redraw();
                return;
            }
            let root_before = self.sidebar.root().map(Path::to_path_buf);
            match self
                .sidebar
                .handle_key(self.fs.as_ref(), key, mods, self.layout.sidebar.h)
            {
                SidebarAction::PreviewFile(p) => {
                    // `Space` previews the selected file while keeping keyboard focus in the sidebar.
                    if let Err(e) = self.open_file_with_mode(&p, OpenMode::Preview, host) {
                        self.set_notice(e, true);
                    }
                }
                SidebarAction::OpenFile(p) => {
                    // 2-step `Enter` symmetrical with single- vs double-click:
                    // - 1st Enter on a non-active file opens Preview and keeps sidebar focus so
                    //   arrowing to browse more files works immediately.
                    // - 2nd Enter (when already the active file) graduates to Kept and focuses editor.
                    let already_active = self.doc.path() == Some(p.as_path());
                    if already_active {
                        if let Err(e) = self.open_file_with_mode(&p, OpenMode::Keep, host) {
                            self.set_notice(e, true);
                        } else {
                            self.sidebar.set_focused(false);
                        }
                    } else if let Err(e) = self.open_file_with_mode(&p, OpenMode::Preview, host) {
                        self.set_notice(e, true);
                    }
                }
                SidebarAction::DirectoryClicked(dir) => {
                    self.sidebar.toggle_expand(self.fs.as_ref(), &dir);
                    self.mark_dirty();
                    host.request_redraw();
                }
                SidebarAction::Minimize => {
                    self.set_sidebar_visible_user(false, host);
                }
                SidebarAction::StartNewFile => {
                    self.execute_sidebar_context_action(
                        SidebarContextAction::NewFile,
                        host,
                    );
                }
                SidebarAction::StartNewFolder => {
                    self.execute_sidebar_context_action(
                        SidebarContextAction::NewFolder,
                        host,
                    );
                }
                SidebarAction::StartRename => {
                    self.execute_sidebar_context_action(
                        SidebarContextAction::Rename,
                        host,
                    );
                }
                SidebarAction::RequestDelete { path, is_dir } => {
                    self.request_delete_path(path, is_dir, host);
                }
                SidebarAction::Changed => {
                    if self.sidebar.root() != root_before.as_deref() {
                        self.persist_last_folder(host);
                        self.refresh_git_workspace(host, true);
                    }
                    self.mark_dirty();
                    host.request_redraw();
                }
                SidebarAction::None => {}
            }
            return;
        }

        // Document-scoped shortcuts (Undo/Redo, comment, duplicate/delete/move line)
        // dispatched via the same unified `self.keymap`!
        if let Some(cmd) = self.keymap.resolve(KeyScope::Document, key, mods) {
            self.handle_command(cmd, rasterizer, host);
            return;
        }

        // Neovim modal editing when Vim mode is enabled and document is focused.
        if self.vim.enabled {
            let vim_act = self.vim.handle_key(key, mods, text);
            if vim_act != crate::vim::VimAction::PassThrough {
                self.execute_vim_action(vim_act, rasterizer, host);
                return;
            }
        }

        // Document navigation & text editing!
        self.handle_document_key(key, mods, text, rasterizer, host);
    }

    fn duplicate_current_line(
        &mut self,
        rasterizer: &mut dyn GlyphRasterizer,
        host: &mut dyn PlatformHost,
    ) {
        if !self.extra_cursors.is_empty() {
            let all = self.all_cursors_sorted();
            let mut line_entries: Vec<(usize, usize, bool)> = Vec::with_capacity(all.len());
            for (_, c, is_p) in all {
                let (line, col) = self.doc.byte_to_line_col(c);
                if let Some(last) = line_entries.last_mut() {
                    if last.0 == line {
                        last.2 |= is_p;
                        continue;
                    }
                }
                line_entries.push((line, col, is_p));
            }
            let mut edits: Vec<(u64, u64, String)> = Vec::with_capacity(line_entries.len());
            for &(line, _, _) in &line_entries {
                if let Some((_, content_end, _)) = self.doc.line_byte_range(line) {
                    let content = self.doc.line_content(line).unwrap_or_default();
                    edits.push((content_end, 0, format!("\n{content}")));
                }
            }
            if let Ok(ends) = self.doc.edit_multi(&edits, self.now_ms) {
                let mut next = Vec::with_capacity(ends.len());
                for (i, end) in ends.into_iter().enumerate() {
                    let (_, col, is_p) = line_entries[i];
                    let (new_line, _) = self.doc.byte_to_line_col(end);
                    let nc = self
                        .doc
                        .line_byte_range(new_line)
                        .map(|(s, e, _)| s + (col as u64).min(e - s))
                        .unwrap_or(end);
                    next.push((nc, nc, is_p));
                }
                self.set_cursors_from_list(next);
                self.after_document_mutated(rasterizer, host);
            }
            return;
        }
        let (line, col) = self.doc.byte_to_line_col(self.caret);
        let Some((_, content_end, _)) = self.doc.line_byte_range(line) else {
            return;
        };
        let content = self.doc.line_content(line).unwrap_or_default();
        let insert = format!("\n{content}");
        if self.doc.edit(content_end, 0, &insert, self.now_ms, false).is_ok() {
            if let Some((next_start, next_end, _)) = self.doc.line_byte_range(line + 1) {
                let clamped_col = (col as u64).min(next_end - next_start);
                self.caret = next_start + clamped_col;
                self.anchor = self.caret;
            }
            self.after_document_mutated(rasterizer, host);
        }
    }

    fn delete_current_line(
        &mut self,
        rasterizer: &mut dyn GlyphRasterizer,
        host: &mut dyn PlatformHost,
    ) {
        if !self.extra_cursors.is_empty() {
            let all = self.all_cursors_sorted();
            let mut lines: Vec<(usize, bool)> = Vec::with_capacity(all.len());
            for (_, c, is_p) in all {
                let (line, _) = self.doc.byte_to_line_col(c);
                if let Some(last) = lines.last_mut() {
                    if last.0 == line {
                        last.1 |= is_p;
                        continue;
                    }
                }
                lines.push((line, is_p));
            }
            let mut edits: Vec<(u64, u64, String)> = Vec::with_capacity(lines.len());
            let mut flags: Vec<bool> = Vec::with_capacity(lines.len());
            for &(line, is_p) in &lines {
                let Some((start, _, full_end)) = self.doc.line_byte_range(line) else {
                    continue;
                };
                let (ds, dl) = if full_end > start {
                    (start, full_end - start)
                } else if line > 0 {
                    let (_, prev_content_end, prev_full_end) =
                        self.doc.line_byte_range(line - 1).unwrap_or((0, 0, 0));
                    (prev_content_end, prev_full_end - prev_content_end)
                } else {
                    continue;
                };
                if let Some(last) = edits.last_mut() {
                    if ds <= last.0 + last.1 {
                        let end = (last.0 + last.1).max(ds + dl);
                        last.1 = end - last.0;
                        if let Some(lf) = flags.last_mut() {
                            *lf |= is_p;
                        }
                        continue;
                    }
                }
                edits.push((ds, dl, String::new()));
                flags.push(is_p);
            }
            if !edits.is_empty() {
                if let Ok(ends) = self.doc.edit_multi(&edits, self.now_ms) {
                    let next: Vec<(u64, u64, bool)> = ends
                        .into_iter()
                        .zip(flags)
                        .map(|(end, is_p)| (end, end, is_p))
                        .collect();
                    self.set_cursors_from_list(next);
                    self.after_document_mutated(rasterizer, host);
                }
            }
            return;
        }
        let (line, _) = self.doc.byte_to_line_col(self.caret);
        let Some((start, _, full_end)) = self.doc.line_byte_range(line) else {
            return;
        };
        let (del_start, del_len) = if full_end > start {
            (start, full_end - start)
        } else if line > 0 {
            let (_, prev_content_end, prev_full_end) =
                self.doc.line_byte_range(line - 1).unwrap_or((0, 0, 0));
            (prev_content_end, prev_full_end - prev_content_end)
        } else {
            return;
        };
        if let Ok(pos) = self.doc.edit(del_start, del_len, "", self.now_ms, false) {
            self.caret = pos;
            self.anchor = pos;
            self.after_document_mutated(rasterizer, host);
        }
    }

    fn move_current_line(
        &mut self,
        up: bool,
        rasterizer: &mut dyn GlyphRasterizer,
        host: &mut dyn PlatformHost,
    ) {
        let (line, col) = self.doc.byte_to_line_col(self.caret);
        let total = self.doc.editable_line_count();
        let target_line = if up {
            if line == 0 {
                return;
            }
            line - 1
        } else {
            if line + 1 >= total {
                return;
            }
            line + 1
        };
        let (a_line, b_line) = if up { (target_line, line) } else { (line, target_line) };
        let Some((a_start, _, _)) = self.doc.line_byte_range(a_line) else { return };
        let Some((_, b_content_end, _)) = self.doc.line_byte_range(b_line) else { return };
        let a_text = self.doc.line_content(a_line).unwrap_or_default();
        let b_text = self.doc.line_content(b_line).unwrap_or_default();
        let swapped = format!("{b_text}\n{a_text}");
        if self
            .doc
            .edit(a_start, b_content_end - a_start, &swapped, self.now_ms, false)
            .is_ok()
        {
            self.extra_cursors.clear();
            if let Some((ns, ne, _)) = self.doc.line_byte_range(target_line) {
                self.caret = Self::snap_doc_offset(&mut self.doc, ns + (col as u64).min(ne - ns));
                self.anchor = self.caret;
            }
            self.after_document_mutated(rasterizer, host);
        }
    }

    fn toggle_line_comment(
        &mut self,
        rasterizer: &mut dyn GlyphRasterizer,
        host: &mut dyn PlatformHost,
    ) {
        let prefix_trim = self.doc.language().line_comment().unwrap_or("//");
        let prefix_owned = format!("{prefix_trim} ");
        let prefix = prefix_owned.as_str();
        if !self.extra_cursors.is_empty() {
            let all = self.all_cursors_sorted();
            let mut lines: Vec<(usize, bool)> = Vec::with_capacity(all.len());
            for (a, c, is_p) in all {
                let (la, _) = self.doc.byte_to_line_col(a.min(c));
                let (mut lb, cb) = self.doc.byte_to_line_col(a.max(c));
                if lb > la && cb == 0 {
                    lb -= 1;
                }
                for l in la..=lb {
                    if let Some(last) = lines.last_mut() {
                        if last.0 == l {
                            last.1 |= is_p;
                            continue;
                        }
                    }
                    lines.push((l, is_p));
                }
            }
            lines.sort_by_key(|&(l, _)| l);
            let mut deduped: Vec<(usize, bool)> = Vec::with_capacity(lines.len());
            for (l, p) in lines {
                if let Some(last) = deduped.last_mut() {
                    if last.0 == l {
                        last.1 |= p;
                        continue;
                    }
                }
                deduped.push((l, p));
            }
            let contents: Vec<String> = deduped
                .iter()
                .map(|&(l, _)| self.doc.line_content(l).unwrap_or_default())
                .collect();
            let all_commented = contents
                .iter()
                .filter(|l| !l.trim().is_empty())
                .all(|l| l.trim_start().starts_with(prefix_trim));
            let mut edits: Vec<(u64, u64, String)> = Vec::with_capacity(deduped.len());
            let mut flags: Vec<bool> = Vec::with_capacity(deduped.len());
            for (&(l, is_p), line) in deduped.iter().zip(&contents) {
                let Some((s, e, _)) = self.doc.line_byte_range(l) else {
                    continue;
                };
                let indent_len = line.len() - line.trim_start().len();
                let rebuilt = if all_commented {
                    let rest = &line[indent_len..];
                    if let Some(stripped) = rest.strip_prefix(prefix) {
                        format!("{}{}", &line[..indent_len], stripped)
                    } else if let Some(stripped) = rest.strip_prefix(prefix_trim) {
                        format!("{}{}", &line[..indent_len], stripped)
                    } else {
                        line.clone()
                    }
                } else {
                    format!("{}{}{}", &line[..indent_len], prefix, &line[indent_len..])
                };
                edits.push((s, e - s, rebuilt));
                flags.push(is_p);
            }
            if let Ok(ends) = self.doc.edit_multi(&edits, self.now_ms) {
                let next: Vec<(u64, u64, bool)> = ends
                    .into_iter()
                    .zip(flags)
                    .map(|(end, is_p)| (end, end, is_p))
                    .collect();
                self.set_cursors_from_list(next);
                self.after_document_mutated(rasterizer, host);
            }
            return;
        }
        let (start_line, end_line) = self.selected_line_span();
        let Some((span_start, _, _)) = self.doc.line_byte_range(start_line) else { return };
        let Some((_, span_end, _)) = self.doc.line_byte_range(end_line) else { return };

        let mut lines = Vec::new();
        for l in start_line..=end_line {
            lines.push(self.doc.line_content(l).unwrap_or_default());
        }
        let all_commented = lines
            .iter()
            .filter(|l| !l.trim().is_empty())
            .all(|l| l.trim_start().starts_with(prefix_trim));

        let mut rebuilt = String::new();
        for (i, line) in lines.iter().enumerate() {
            if i > 0 {
                rebuilt.push('\n');
            }
            if all_commented {
                let indent_len = line.len() - line.trim_start().len();
                let rest = &line[indent_len..];
                if let Some(stripped) = rest.strip_prefix(prefix) {
                    rebuilt.push_str(&line[..indent_len]);
                    rebuilt.push_str(stripped);
                } else if let Some(stripped) = rest.strip_prefix(prefix_trim) {
                    rebuilt.push_str(&line[..indent_len]);
                    rebuilt.push_str(stripped);
                } else {
                    rebuilt.push_str(line);
                }
            } else {
                let indent_len = line.len() - line.trim_start().len();
                rebuilt.push_str(&line[..indent_len]);
                rebuilt.push_str(prefix);
                rebuilt.push_str(&line[indent_len..]);
            }
        }
        if let Ok(end_pos) = self
            .doc
            .edit(span_start, span_end - span_start, &rebuilt, self.now_ms, false)
        {
            if start_line == end_line {
                self.caret = end_pos;
                self.anchor = end_pos;
            } else {
                self.anchor = span_start;
                self.caret = end_pos;
            }
            self.after_document_mutated(rasterizer, host);
        }
    }

    fn selected_line_span(&mut self) -> (usize, usize) {
        if let Some((a, b)) = self.selection() {
            let (la, _) = self.doc.byte_to_line_col(a);
            let (mut lb, cb) = self.doc.byte_to_line_col(b);
            if lb > la && cb == 0 {
                lb -= 1;
            }
            (la, lb)
        } else {
            let (l, _) = self.doc.byte_to_line_col(self.caret);
            (l, l)
        }
    }

    fn indent_or_outdent_lines(
        &mut self,
        outdent: bool,
        rasterizer: &mut dyn GlyphRasterizer,
        host: &mut dyn PlatformHost,
    ) {
        let (start_line, end_line) = self.selected_line_span();
        let Some((span_start, _, _)) = self.doc.line_byte_range(start_line) else { return };
        let Some((_, span_end, _)) = self.doc.line_byte_range(end_line) else { return };
        let tab_spaces = " ".repeat(self.viewport.tab_width);

        let mut rebuilt = String::new();
        for l in start_line..=end_line {
            if l > start_line {
                rebuilt.push('\n');
            }
            let content = self.doc.line_content(l).unwrap_or_default();
            if outdent {
                if let Some(rest) = content.strip_prefix('\t') {
                    rebuilt.push_str(rest);
                } else {
                    let remove = content
                        .bytes()
                        .take(self.viewport.tab_width)
                        .take_while(|&b| b == b' ')
                        .count();
                    rebuilt.push_str(&content[remove..]);
                }
            } else {
                rebuilt.push_str(&tab_spaces);
                rebuilt.push_str(&content);
            }
        }
        if let Ok(end_pos) = self
            .doc
            .edit(span_start, span_end - span_start, &rebuilt, self.now_ms, false)
        {
            self.anchor = span_start;
            self.caret = end_pos;
            self.after_document_mutated(rasterizer, host);
        }
    }

    fn handle_document_key(
        &mut self,
        key: Key,
        mods: Modifiers,
        text: Option<&str>,
        rasterizer: &mut dyn GlyphRasterizer,
        host: &mut dyn PlatformHost,
    ) {
        let metrics = self.doc_metrics(rasterizer);
        let scale = self.framebuffer.scale;

        if !self.extra_cursors.is_empty() {
            if self.handle_multi_cursor_key(key, mods, text, metrics, scale, rasterizer, host) {
                return;
            }
        }

        match key {
            Key::Escape => {
                if self.find_bar.visible {
                    self.find_bar.close();
                    self.search_matches.clear();
                    self.active_match = None;
                    self.recompute_layout();
                } else {
                    self.anchor = self.caret;
                }
                self.mark_dirty();
                host.request_redraw();
            }
            Key::Left => {
                self.doc.break_undo_coalescing();
                self.preferred_x_px = None;
                if !mods.shift && self.selection().is_some() {
                    let (a, _) = self.selection().unwrap();
                    self.caret = a;
                    self.anchor = a;
                } else if mods.primary() {
                    let (line, _) = self.doc.byte_to_line_col(self.caret);
                    let (start, _, _) = self.doc.line_byte_range(line).unwrap_or((0, 0, 0));
                    self.caret = start;
                    if !mods.shift {
                        self.anchor = self.caret;
                    }
                } else {
                    self.caret = if mods.alt {
                        self.move_word_left(self.caret)
                    } else {
                        self.move_grapheme_left(self.caret)
                    };
                    if !mods.shift {
                        self.anchor = self.caret;
                    }
                }
                self.ensure_active_caret_visible(rasterizer);
                self.mark_dirty();
                host.request_redraw();
            }
            Key::Right => {
                self.doc.break_undo_coalescing();
                self.preferred_x_px = None;
                if !mods.shift && self.selection().is_some() {
                    let (_, b) = self.selection().unwrap();
                    self.caret = b;
                    self.anchor = b;
                } else if mods.primary() {
                    let (line, _) = self.doc.byte_to_line_col(self.caret);
                    let (_, end, _) = self.doc.line_byte_range(line).unwrap_or((0, 0, 0));
                    self.caret = end;
                    if !mods.shift {
                        self.anchor = self.caret;
                    }
                } else {
                    self.caret = if mods.alt {
                        self.move_word_right(self.caret)
                    } else {
                        self.move_grapheme_right(self.caret)
                    };
                    if !mods.shift {
                        self.anchor = self.caret;
                    }
                }
                self.ensure_active_caret_visible(rasterizer);
                self.mark_dirty();
                host.request_redraw();
            }
            Key::Up => {
                self.doc.break_undo_coalescing();
                if mods.primary() {
                    self.caret = 0;
                    self.preferred_x_px = None;
                } else {
                    self.move_vertical(-1, metrics, rasterizer);
                }
                if !mods.shift {
                    self.anchor = self.caret;
                }
                self.ensure_active_caret_visible(rasterizer);
                self.mark_dirty();
                host.request_redraw();
            }
            Key::Down => {
                self.doc.break_undo_coalescing();
                if mods.primary() {
                    self.doc.tree_mut().ensure_fully_indexed();
                    self.caret = self.doc.len_bytes();
                    self.preferred_x_px = None;
                } else {
                    self.move_vertical(1, metrics, rasterizer);
                }
                if !mods.shift {
                    self.anchor = self.caret;
                }
                self.ensure_active_caret_visible(rasterizer);
                self.mark_dirty();
                host.request_redraw();
            }
            Key::Home => {
                self.doc.break_undo_coalescing();
                self.preferred_x_px = None;
                if mods.primary() {
                    self.caret = 0;
                } else {
                    let (line, _) = self.doc.byte_to_line_col(self.caret);
                    let (start, _, _) = self.doc.line_byte_range(line).unwrap_or((0, 0, 0));
                    self.caret = start;
                }
                if !mods.shift {
                    self.anchor = self.caret;
                }
                self.ensure_active_caret_visible(rasterizer);
                self.mark_dirty();
                host.request_redraw();
            }
            Key::End => {
                self.doc.break_undo_coalescing();
                self.preferred_x_px = None;
                if mods.primary() {
                    self.doc.tree_mut().ensure_fully_indexed();
                    self.caret = self.doc.len_bytes();
                } else {
                    let (line, _) = self.doc.byte_to_line_col(self.caret);
                    let (_, end, _) = self.doc.line_byte_range(line).unwrap_or((0, 0, 0));
                    self.caret = end;
                }
                if !mods.shift {
                    self.anchor = self.caret;
                }
                self.ensure_active_caret_visible(rasterizer);
                self.mark_dirty();
                host.request_redraw();
            }
            Key::PageUp => {
                self.doc.break_undo_coalescing();
                let page = (self.layout.viewport.h / metrics.line_height.max(1) as i32).max(1) as isize;
                self.move_vertical(-page, metrics, rasterizer);
                if !mods.shift {
                    self.anchor = self.caret;
                }
                self.ensure_active_caret_visible(rasterizer);
                self.mark_dirty();
                host.request_redraw();
            }
            Key::PageDown => {
                self.doc.break_undo_coalescing();
                let page = (self.layout.viewport.h / metrics.line_height.max(1) as i32).max(1) as isize;
                self.move_vertical(page, metrics, rasterizer);
                if !mods.shift {
                    self.anchor = self.caret;
                }
                self.ensure_active_caret_visible(rasterizer);
                self.mark_dirty();
                host.request_redraw();
            }
            Key::Backspace => {
                self.preferred_x_px = None;
                let (del_start, del_len, coalescable) = if let Some((a, b)) = self.selection() {
                    (a, b - a, false)
                } else if self.caret > 0 {
                    // Paired Backspace: deleting inside empty `()`, `[]`, `{}`, `""`, `''`, `` `` `` removes both.
                    if self.auto_pairs && !mods.primary() && !mods.alt {
                        if let (Some(prev_b), Some(next_b)) =
                            (self.byte_at(self.caret - 1), self.byte_at(self.caret))
                        {
                            if autopairs::is_matching_pair(prev_b, next_b) {
                                if let Ok(pos) = self.doc.edit(self.caret - 1, 2, "", self.now_ms, false) {
                                    self.caret = pos;
                                    self.anchor = pos;
                                    self.after_document_mutated(rasterizer, host);
                                }
                                return;
                            }
                        }
                    }
                    let prev = if mods.primary() {
                        let (line, _) = self.doc.byte_to_line_col(self.caret);
                        self.doc.line_byte_range(line).map(|(s, _, _)| s).unwrap_or(0)
                    } else if mods.alt {
                        self.move_word_left(self.caret)
                    } else {
                        self.move_grapheme_left(self.caret)
                    };
                    (prev, self.caret - prev, !mods.alt && !mods.primary())
                } else {
                    return;
                };
                if let Ok(pos) = self.doc.edit(del_start, del_len, "", self.now_ms, coalescable) {
                    self.caret = pos;
                    self.anchor = pos;
                    self.after_document_mutated(rasterizer, host);
                }
            }
            Key::Delete => {
                self.preferred_x_px = None;
                let (del_start, del_len) = if let Some((a, b)) = self.selection() {
                    (a, b - a)
                } else if self.caret < self.doc.len_bytes() {
                    let next = if mods.alt {
                        self.move_word_right(self.caret)
                    } else {
                        self.move_grapheme_right(self.caret)
                    };
                    (self.caret, next - self.caret)
                } else {
                    return;
                };
                if let Ok(pos) = self.doc.edit(del_start, del_len, "", self.now_ms, false) {
                    self.caret = pos;
                    self.anchor = pos;
                    self.after_document_mutated(rasterizer, host);
                }
            }
            Key::Enter => {
                self.preferred_x_px = None;
                if !mods.shift
                    && !mods.alt
                    && self.try_markdown_table_key(MdTableKey::NextRow, rasterizer, host)
                {
                    return;
                }
                let (start, removed) = self
                    .selection()
                    .map(|(a, b)| (a, b - a))
                    .unwrap_or((self.caret, 0));
                let (line, col) = self.doc.byte_to_line_col(start);
                // Smart Markdown Enter: continues lists, tasks and quotes; an empty item steps out
                // a level (or ends the list); fenced code keeps code auto-indent.
                if removed == 0 && self.doc.language().id() == "markdown" {
                    if let Some(md_enter) = markdown_enter_at(&mut self.doc, line, col) {
                        let (at, len, text) = match md_enter {
                            MdSmartEnter::ReplaceLine(text) => {
                                let (ls, le, _) = self.doc.line_byte_range(line).unwrap_or((0, 0, 0));
                                (ls, le - ls, text)
                            }
                            MdSmartEnter::Continue(prefix) => (start, 0, format!("\n{prefix}")),
                        };
                        if let Ok(pos) = self.doc.edit(at, len, &text, self.now_ms, false) {
                            self.caret = pos;
                            self.anchor = pos;
                            self.after_document_mutated(rasterizer, host);
                        }
                        return;
                    }
                }
                let (end_line, end_col) = if removed > 0 {
                    self.doc.byte_to_line_col(start + removed)
                } else {
                    (line, col)
                };
                let (insert_str, caret_rel) = if self.auto_pairs {
                    let line_str = self.doc.line_content(line).unwrap_or_default();
                    let mut safe_col = col.min(line_str.len());
                    while safe_col > 0 && !line_str.is_char_boundary(safe_col) {
                        safe_col -= 1;
                    }
                    let before = &line_str[..safe_col];
                    let after_owned;
                    let after: &str = if end_line == line {
                        let mut safe_end = end_col.min(line_str.len());
                        while safe_end > 0 && !line_str.is_char_boundary(safe_end) {
                            safe_end -= 1;
                        }
                        &line_str[safe_end..]
                    } else {
                        after_owned = self.doc.line_content(end_line).unwrap_or_default();
                        let mut safe_end = end_col.min(after_owned.len());
                        while safe_end > 0 && !after_owned.is_char_boundary(safe_end) {
                            safe_end -= 1;
                        }
                        &after_owned[safe_end..]
                    };
                    autopairs::smart_enter_insert(before, after, self.viewport.tab_width)
                } else {
                    let indent: String = self
                        .doc
                        .line_content(line)
                        .map(|l| {
                            let mut safe_col = col.min(l.len());
                            while safe_col > 0 && !l.is_char_boundary(safe_col) {
                                safe_col -= 1;
                            }
                            l[..safe_col]
                                .chars()
                                .take_while(|&c| c == ' ' || c == '\t')
                                .collect()
                        })
                        .unwrap_or_default();
                    let s = format!("\n{indent}");
                    let r = s.len();
                    (s, r)
                };
                if self.doc.edit(start, removed, &insert_str, self.now_ms, false).is_ok() {
                    // Account for `\n` -> `\r\n` expansion in `Document::normalize_insert_eol` on CRLF files!
                    let eol_extra = if self.doc.eol() == editor_core::Eol::CrLf {
                        insert_str[..caret_rel]
                            .bytes()
                            .filter(|&b| b == b'\n')
                            .count()
                    } else {
                        0
                    };
                    let new_pos = start + (caret_rel + eol_extra) as u64;
                    self.caret = new_pos;
                    self.anchor = new_pos;
                    self.after_document_mutated(rasterizer, host);
                }
            }
            Key::Tab => {
                self.preferred_x_px = None;
                let table_key = if mods.shift {
                    MdTableKey::PrevCell
                } else {
                    MdTableKey::NextCell
                };
                if self.try_markdown_table_key(table_key, rasterizer, host) {
                    return;
                }
                let (la, lb) = self.selected_line_span();
                if mods.shift || la != lb {
                    self.indent_or_outdent_lines(mods.shift, rasterizer, host);
                    return;
                }
                let spaces = " ".repeat(self.viewport.tab_width);
                let (start, removed) = self
                    .selection()
                    .map(|(a, b)| (a, b - a))
                    .unwrap_or((self.caret, 0));
                if let Ok(pos) = self.doc.edit(start, removed, &spaces, self.now_ms, false) {
                    self.caret = pos;
                    self.anchor = pos;
                    self.after_document_mutated(rasterizer, host);
                }
            }
            Key::Char(_) => {
                if !mods.primary() && !mods.ctrl {
                    // A `|` typed inside a rendered table cell is cell content, not a column break.
                    let text = if text == Some("|") && self.caret_in_rendered_table_row() {
                        Some("\\|")
                    } else {
                        text
                    };
                    if let Some(s) = text {
                        if !s.is_empty()
                            && !s
                                .chars()
                                .all(|c| c.is_control() || matches!(c, '\u{F700}'..='\u{F8FF}'))
                        {
                            self.preferred_x_px = None;
                            if self.auto_pairs && s.len() == 1 {
                                let b = s.as_bytes()[0];
                                if let Some((a, sel_end)) = self.selection() {
                                    // Wrap active selection in matching delimiters when <= 256 KB.
                                    if let Some(close) = autopairs::closing_delimiter(b) {
                                        let sel_len = sel_end - a;
                                        if sel_len <= 256 * 1024 {
                                            let mut wrapped =
                                                Vec::with_capacity(sel_len as usize + 2);
                                            wrapped.push(b);
                                            self.doc.tree_mut().read_range(
                                                a,
                                                sel_len as usize,
                                                &mut wrapped,
                                            );
                                            wrapped.push(close);
                                            if wrapped.len() == sel_len as usize + 2 {
                                                if let Ok(wstr) = std::str::from_utf8(&wrapped) {
                                                    if let Ok(end_pos) = self.doc.edit(
                                                        a,
                                                        sel_len,
                                                        wstr,
                                                        self.now_ms,
                                                        false,
                                                    ) {
                                                        self.anchor = a + 1;
                                                        self.caret = end_pos.saturating_sub(1);
                                                        self.after_document_mutated(
                                                            rasterizer, host,
                                                        );
                                                        return;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                } else {
                                    // Skip-over when typing a closing delimiter that is already right under the caret.
                                    let next_b = self.byte_at(self.caret);
                                    if autopairs::is_closing_delimiter(b) && next_b == Some(b) {
                                        self.caret += 1;
                                        self.anchor = self.caret;
                                        self.viewport.ensure_caret_visible(
                                            &mut self.doc,
                                            self.caret,
                                            metrics,
                                            scale,
                                        );
                                        self.mark_dirty();
                                        host.request_redraw();
                                        return;
                                    }
                                    // Auto-close opening delimiter when context allows.
                                    let prev_b = if self.caret > 0 {
                                        self.byte_at(self.caret - 1)
                                    } else {
                                        None
                                    };
                                    if let Some(close) = autopairs::closing_delimiter(b) {
                                        if autopairs::should_auto_close(b, prev_b, next_b) {
                                            let pair = [b, close];
                                            let pair_str =
                                                std::str::from_utf8(&pair).unwrap_or(s);
                                            let start = self.caret;
                                            if self
                                                .doc
                                                .edit(start, 0, pair_str, self.now_ms, false)
                                                .is_ok()
                                            {
                                                self.caret = start + 1;
                                                self.anchor = start + 1;
                                                self.after_document_mutated(rasterizer, host);
                                                return;
                                            }
                                        }
                                    }
                                }
                            }
                            let (start, removed) = self
                                .selection()
                                .map(|(a, b)| (a, b - a))
                                .unwrap_or((self.caret, 0));
                            let coalescable = removed == 0 && s.len() <= 8;
                            if let Ok(pos) =
                                self.doc.edit(start, removed, s, self.now_ms, coalescable)
                            {
                                self.caret = pos;
                                self.anchor = pos;
                                self.after_document_mutated(rasterizer, host);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    #[inline]
    fn byte_at(&mut self, offset: u64) -> Option<u8> {
        if offset >= self.doc.len_bytes() {
            return None;
        }
        let mut b = Vec::with_capacity(1);
        self.doc.tree_mut().read_range(offset, 1, &mut b);
        b.first().copied()
    }

    // ------------------------------------------------------------------------
    // Multi-cursor & multi-selection helpers (`⌘D`, `⌥`-click)
    // ------------------------------------------------------------------------

    fn all_cursors_sorted(&self) -> Vec<(u64, u64, bool)> {
        let mut all = Vec::with_capacity(1 + self.extra_cursors.len());
        all.push((self.anchor, self.caret, true));
        for &(a, c) in &self.extra_cursors {
            all.push((a, c, false));
        }
        all.sort_by_key(|&(a, c, _)| (a.min(c), a.max(c)));
        all
    }

    fn set_cursors_from_list(&mut self, list: Vec<(u64, u64, bool)>) {
        if list.is_empty() {
            self.extra_cursors.clear();
            return;
        }
        let mut sorted = list;
        sorted.sort_by_key(|&(a, c, _)| (a.min(c), a.max(c)));
        // Merge overlapping or duplicate selections cleanly.
        let mut merged: Vec<(u64, u64, bool)> = Vec::with_capacity(sorted.len());
        for (a, c, is_prim) in sorted {
            let (s, e) = (a.min(c), a.max(c));
            if let Some(last) = merged.last_mut() {
                let (ls, le) = (last.0.min(last.1), last.0.max(last.1));
                let overlaps = if ls == le && s == e {
                    ls == s
                } else {
                    s < le
                };
                if overlaps {
                    let ns = ls.min(s);
                    let ne = le.max(e);
                    let forward = c >= a;
                    last.0 = if forward { ns } else { ne };
                    last.1 = if forward { ne } else { ns };
                    last.2 |= is_prim;
                    continue;
                }
            }
            merged.push((a, c, is_prim));
        }
        let prim_idx = merged.iter().position(|&(_, _, p)| p).unwrap_or(0);
        let (pa, pc, _) = merged.remove(prim_idx);
        self.anchor = pa;
        self.caret = pc;
        self.extra_cursors = merged.into_iter().map(|(a, c, _)| (a, c)).collect();
    }

    fn toggle_extra_cursor_at(&mut self, offset: u64) {
        if let Some(idx) = self
            .extra_cursors
            .iter()
            .position(|&(a, c)| offset >= a.min(c) && offset <= a.max(c))
        {
            self.extra_cursors.remove(idx);
            return;
        }
        let (ps, pe) = (self.anchor.min(self.caret), self.anchor.max(self.caret));
        if offset >= ps && offset <= pe {
            if !self.extra_cursors.is_empty() {
                let (na, nc) = self.extra_cursors.remove(0);
                self.anchor = na;
                self.caret = nc;
            }
            return;
        }
        self.extra_cursors.push((offset, offset));
        let all = self.all_cursors_sorted();
        self.set_cursors_from_list(all);
    }

    fn select_next_occurrence(
        &mut self,
        rasterizer: &mut dyn GlyphRasterizer,
        host: &mut dyn PlatformHost,
    ) {
        self.preferred_x_px = None;
        // First `⌘D` with no selection selects the word under the primary caret.
        if self.selection().is_none() && self.extra_cursors.is_empty() {
            let (line, col) = self.doc.byte_to_line_col(self.caret);
            let content = self.doc.line_content(line).unwrap_or_default();
            let (ws, we) = word_range_at(&content, col.min(content.len()));
            if we > ws {
                let (ls, _, _) = self.doc.line_byte_range(line).unwrap_or((0, 0, 0));
                self.anchor = ls + ws as u64;
                self.caret = ls + we as u64;
                self.mark_dirty();
                host.request_redraw();
            }
            return;
        }

        let Some(needle) = self.selected_text() else {
            return;
        };
        if needle.is_empty() {
            return;
        }
        let matches = self.doc.find_all(
            &needle,
            SearchOptions {
                case_sensitive: true,
                max_matches: 10_000,
                ..SearchOptions::default()
            },
        );
        if matches.is_empty() {
            return;
        }

        // Find the furthest end offset among current cursors, then pick the next uncovered match.
        let mut search_after = self.anchor.max(self.caret);
        for &(a, c) in &self.extra_cursors {
            search_after = search_after.max(a.max(c));
        }

        let is_covered = |s: u64, e: u64, app: &Self| -> bool {
            let (ps, pe) = (app.anchor.min(app.caret), app.anchor.max(app.caret));
            if s < pe && e > ps {
                return true;
            }
            app.extra_cursors
                .iter()
                .any(|&(a, c)| s < a.max(c) && e > a.min(c))
        };

        let next_match = matches
            .iter()
            .find(|m| m.start >= search_after && !is_covered(m.start, m.end, self))
            .or_else(|| {
                matches
                    .iter()
                    .find(|m| !is_covered(m.start, m.end, self))
            })
            .copied();

        if let Some(m) = next_match {
            self.extra_cursors.push((m.start, m.end));
            let all = self.all_cursors_sorted();
            self.set_cursors_from_list(all);
            self.ensure_active_offset_visible(m.end, rasterizer);
            self.mark_dirty();
            host.request_redraw();
        }
    }

    fn multi_cursor_selected_text(&mut self) -> Option<String> {
        let all = self.all_cursors_sorted();
        let mut parts = Vec::with_capacity(all.len());
        for (a, c, _) in all {
            let (s, e) = (a.min(c), a.max(c));
            if e > s {
                let bytes = self.doc.read_range(s, (e - s) as usize);
                parts.push(String::from_utf8_lossy(&bytes).into_owned());
            }
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join("\n"))
        }
    }

    fn multi_cursor_apply_text(
        &mut self,
        replacement: &str,
        rasterizer: &mut dyn GlyphRasterizer,
        host: &mut dyn PlatformHost,
    ) {
        let all = self.all_cursors_sorted();
        let edits: Vec<(u64, u64, String)> = all
            .iter()
            .map(|&(a, c, _)| {
                let s = a.min(c);
                let e = a.max(c);
                (s, e - s, replacement.to_string())
            })
            .collect();
        if let Ok(ends) = self.doc.edit_multi(&edits, self.now_ms) {
            let next: Vec<(u64, u64, bool)> = ends
                .into_iter()
                .zip(all.iter())
                .map(|(end, &(_, _, is_p))| (end, end, is_p))
                .collect();
            self.set_cursors_from_list(next);
            self.after_document_mutated(rasterizer, host);
        }
    }

    fn multi_cursor_paste(
        &mut self,
        clip: &str,
        rasterizer: &mut dyn GlyphRasterizer,
        host: &mut dyn PlatformHost,
    ) {
        let all = self.all_cursors_sorted();
        let lines: Vec<&str> = clip.lines().collect();
        let distribute = lines.len() == all.len() && !clip.ends_with('\n');
        let edits: Vec<(u64, u64, String)> = all
            .iter()
            .enumerate()
            .map(|(i, &(a, c, _))| {
                let s = a.min(c);
                let e = a.max(c);
                let txt = if distribute { lines[i] } else { clip };
                (s, e - s, txt.to_string())
            })
            .collect();
        if let Ok(ends) = self.doc.edit_multi(&edits, self.now_ms) {
            let next: Vec<(u64, u64, bool)> = ends
                .into_iter()
                .zip(all.iter())
                .map(|(end, &(_, _, is_p))| (end, end, is_p))
                .collect();
            self.set_cursors_from_list(next);
            self.after_document_mutated(rasterizer, host);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_multi_cursor_key(
        &mut self,
        key: Key,
        mods: Modifiers,
        text: Option<&str>,
        metrics: editor_platform::FontMetrics,
        _scale: f32,
        rasterizer: &mut dyn GlyphRasterizer,
        host: &mut dyn PlatformHost,
    ) -> bool {
        match key {
            Key::Escape => {
                self.extra_cursors.clear();
                self.mark_dirty();
                host.request_redraw();
                true
            }
            Key::Left | Key::Right | Key::Home | Key::End => {
                self.doc.break_undo_coalescing();
                self.preferred_x_px = None;
                let all = self.all_cursors_sorted();
                let mut next = Vec::with_capacity(all.len());
                for (a, c, is_p) in all {
                    let nc = match key {
                        Key::Left => {
                            if !mods.shift && a != c {
                                a.min(c)
                            } else if mods.primary() {
                                let (line, _) = self.doc.byte_to_line_col(c);
                                self.doc.line_byte_range(line).map(|(s, _, _)| s).unwrap_or(0)
                            } else if mods.alt {
                                self.move_word_left(c)
                            } else {
                                self.move_grapheme_left(c)
                            }
                        }
                        Key::Right => {
                            if !mods.shift && a != c {
                                a.max(c)
                            } else if mods.primary() {
                                let (line, _) = self.doc.byte_to_line_col(c);
                                self.doc.line_byte_range(line).map(|(_, e, _)| e).unwrap_or(0)
                            } else if mods.alt {
                                self.move_word_right(c)
                            } else {
                                self.move_grapheme_right(c)
                            }
                        }
                        Key::Home => {
                            let (line, _) = self.doc.byte_to_line_col(c);
                            self.doc.line_byte_range(line).map(|(s, _, _)| s).unwrap_or(0)
                        }
                        Key::End => {
                            let (line, _) = self.doc.byte_to_line_col(c);
                            self.doc.line_byte_range(line).map(|(_, e, _)| e).unwrap_or(0)
                        }
                        _ => c,
                    };
                    let na = if mods.shift { a } else { nc };
                    next.push((na, nc, is_p));
                }
                self.set_cursors_from_list(next);
                self.ensure_active_caret_visible(rasterizer);
                self.mark_dirty();
                host.request_redraw();
                true
            }
            Key::Up | Key::Down | Key::PageUp | Key::PageDown => {
                self.doc.break_undo_coalescing();
                self.preferred_x_px = None;
                let page_lines = ((self.layout.viewport.h / metrics.line_height.max(1) as i32)
                    .max(1) as isize)
                    .saturating_sub(1)
                    .max(1);
                let delta: isize = match key {
                    Key::Up => -1,
                    Key::Down => 1,
                    Key::PageUp => -page_lines,
                    Key::PageDown => page_lines,
                    _ => 0,
                };
                if mods.primary() && matches!(key, Key::Down) {
                    self.doc.tree_mut().ensure_fully_indexed();
                }
                let doc_end = self.doc.len_bytes();
                let all = self.all_cursors_sorted();
                let mut next = Vec::with_capacity(all.len());
                for (a, c, is_p) in all {
                    let nc = if mods.primary() && matches!(key, Key::Up) {
                        0
                    } else if mods.primary() && matches!(key, Key::Down) {
                        doc_end
                    } else {
                        self.move_offset_vertical(c, delta, None, metrics).0
                    };
                    let na = if mods.shift { a } else { nc };
                    next.push((na, nc, is_p));
                }
                self.set_cursors_from_list(next);
                self.ensure_active_caret_visible(rasterizer);
                self.mark_dirty();
                host.request_redraw();
                true
            }
            Key::Backspace => {
                self.preferred_x_px = None;
                let all = self.all_cursors_sorted();
                let mut edits: Vec<(u64, u64, String)> = Vec::with_capacity(all.len());
                let mut flags: Vec<bool> = Vec::with_capacity(all.len());
                for (a, c, is_p) in all {
                    let (s, e) = (a.min(c), a.max(c));
                    let (ds, dl) = if e > s {
                        (s, e - s)
                    } else if s > 0 {
                        let prev = if mods.primary() {
                            let (line, _) = self.doc.byte_to_line_col(s);
                            let line_start = self
                                .doc
                                .line_byte_range(line)
                                .map(|(ls, _, _)| ls)
                                .unwrap_or(0);
                            if line_start < s {
                                line_start
                            } else {
                                self.move_grapheme_left(s)
                            }
                        } else if mods.alt {
                            self.move_word_left(s)
                        } else {
                            self.move_grapheme_left(s)
                        };
                        (prev, s - prev)
                    } else {
                        (0, 0)
                    };
                    let mut merged = false;
                    while let Some(last) = edits.last_mut() {
                        if ds <= last.0 + last.1 && ds + dl >= last.0 {
                            let new_start = last.0.min(ds);
                            let new_end = (last.0 + last.1).max(ds + dl);
                            last.0 = new_start;
                            last.1 = new_end - new_start;
                            if let Some(lf) = flags.last_mut() {
                                *lf |= is_p;
                            }
                            merged = true;
                            // Continue collapsing if lowering `new_start` now overlaps an even earlier edit.
                            if edits.len() >= 2 {
                                let (cur_s, cur_l, _) = edits.pop().unwrap();
                                let cur_f = flags.pop().unwrap();
                                let prev = edits.last_mut().unwrap();
                                if cur_s <= prev.0 + prev.1 {
                                    let ps = prev.0.min(cur_s);
                                    let pe = (prev.0 + prev.1).max(cur_s + cur_l);
                                    prev.0 = ps;
                                    prev.1 = pe - ps;
                                    if let Some(pf) = flags.last_mut() {
                                        *pf |= cur_f;
                                    }
                                    continue;
                                } else {
                                    edits.push((cur_s, cur_l, String::new()));
                                    flags.push(cur_f);
                                }
                            }
                            break;
                        }
                        break;
                    }
                    if merged {
                        continue;
                    }
                    edits.push((ds, dl, String::new()));
                    flags.push(is_p);
                }
                if let Ok(ends) = self.doc.edit_multi(&edits, self.now_ms) {
                    let next: Vec<(u64, u64, bool)> = ends
                        .into_iter()
                        .zip(flags)
                        .map(|(end, is_p)| (end, end, is_p))
                        .collect();
                    self.set_cursors_from_list(next);
                    self.after_document_mutated(rasterizer, host);
                }
                true
            }
            Key::Delete => {
                self.preferred_x_px = None;
                let doc_len = self.doc.len_bytes();
                let all = self.all_cursors_sorted();
                let mut edits: Vec<(u64, u64, String)> = Vec::with_capacity(all.len());
                let mut flags: Vec<bool> = Vec::with_capacity(all.len());
                for (a, c, is_p) in all {
                    let (s, e) = (a.min(c), a.max(c));
                    let (ds, dl) = if e > s {
                        (s, e - s)
                    } else if s < doc_len {
                        let next_pos = if mods.alt {
                            self.move_word_right(s)
                        } else {
                            self.move_grapheme_right(s)
                        };
                        (s, next_pos - s)
                    } else {
                        (s, 0)
                    };
                    let mut merged = false;
                    while let Some(last) = edits.last_mut() {
                        if ds <= last.0 + last.1 && ds + dl >= last.0 {
                            let new_start = last.0.min(ds);
                            let new_end = (last.0 + last.1).max(ds + dl);
                            last.0 = new_start;
                            last.1 = new_end - new_start;
                            if let Some(lf) = flags.last_mut() {
                                *lf |= is_p;
                            }
                            merged = true;
                            // Continue collapsing if lowering `new_start` now overlaps an even earlier edit.
                            if edits.len() >= 2 {
                                let (cur_s, cur_l, _) = edits.pop().unwrap();
                                let cur_f = flags.pop().unwrap();
                                let prev = edits.last_mut().unwrap();
                                if cur_s <= prev.0 + prev.1 {
                                    let ps = prev.0.min(cur_s);
                                    let pe = (prev.0 + prev.1).max(cur_s + cur_l);
                                    prev.0 = ps;
                                    prev.1 = pe - ps;
                                    if let Some(pf) = flags.last_mut() {
                                        *pf |= cur_f;
                                    }
                                    continue;
                                } else {
                                    edits.push((cur_s, cur_l, String::new()));
                                    flags.push(cur_f);
                                }
                            }
                            break;
                        }
                        break;
                    }
                    if merged {
                        continue;
                    }
                    edits.push((ds, dl, String::new()));
                    flags.push(is_p);
                }
                if let Ok(ends) = self.doc.edit_multi(&edits, self.now_ms) {
                    let next: Vec<(u64, u64, bool)> = ends
                        .into_iter()
                        .zip(flags)
                        .map(|(end, is_p)| (end, end, is_p))
                        .collect();
                    self.set_cursors_from_list(next);
                    self.after_document_mutated(rasterizer, host);
                }
                true
            }
            Key::Enter => {
                self.preferred_x_px = None;
                self.multi_cursor_apply_text("\n", rasterizer, host);
                true
            }
            Key::Tab => {
                self.preferred_x_px = None;
                if mods.shift {
                    let all = self.all_cursors_sorted();
                    let mut lines: Vec<usize> = Vec::with_capacity(all.len());
                    for &(_, c, _) in &all {
                        let (line, _) = self.doc.byte_to_line_col(c);
                        if lines.last() != Some(&line) {
                            lines.push(line);
                        }
                    }
                    let tw = self.viewport.tab_width;
                    let mut edits: Vec<(u64, u64, String)> = Vec::with_capacity(lines.len());
                    let mut removed_spans: Vec<(u64, u64)> = Vec::with_capacity(lines.len());
                    for line in lines {
                        let Some((ls, _, _)) = self.doc.line_byte_range(line) else {
                            continue;
                        };
                        let content = self.doc.line_content(line).unwrap_or_default();
                        let strip = if content.starts_with('\t') {
                            1
                        } else {
                            content
                                .bytes()
                                .take(tw)
                                .take_while(|&b| b == b' ')
                                .count()
                        };
                        if strip > 0 {
                            edits.push((ls, strip as u64, String::new()));
                            removed_spans.push((ls, strip as u64));
                        }
                    }
                    if edits.is_empty() {
                        return true;
                    }
                    if self.doc.edit_multi(&edits, self.now_ms).is_ok() {
                        let adjust = |pos: u64| -> u64 {
                            let mut delta = 0u64;
                            for &(ls, strip) in &removed_spans {
                                if pos <= ls {
                                    break;
                                }
                                delta += strip.min(pos - ls);
                            }
                            pos.saturating_sub(delta)
                        };
                        let next: Vec<(u64, u64, bool)> = all
                            .into_iter()
                            .map(|(a, c, is_p)| (adjust(a), adjust(c), is_p))
                            .collect();
                        self.set_cursors_from_list(next);
                        self.after_document_mutated(rasterizer, host);
                    }
                } else {
                    let spaces = " ".repeat(self.viewport.tab_width);
                    self.multi_cursor_apply_text(&spaces, rasterizer, host);
                }
                true
            }
            Key::Char(_) => {
                if !mods.primary() && !mods.ctrl {
                    if let Some(s) = text {
                        if !s.is_empty()
                            && !s
                                .chars()
                                .all(|c| c.is_control() || matches!(c, '\u{F700}'..='\u{F8FF}'))
                        {
                            self.preferred_x_px = None;
                            self.multi_cursor_apply_text(s, rasterizer, host);
                            return true;
                        }
                    }
                }
                false
            }
            _ => false,
        }
    }

    /// Follow-up for an edit made at the caret: reveal the caret, then refresh derived state.
    fn after_document_mutated(
        &mut self,
        rasterizer: &mut dyn GlyphRasterizer,
        host: &mut dyn PlatformHost,
    ) {
        self.ensure_active_caret_visible(rasterizer);
        self.after_document_mutated_in_place(host);
    }

    /// Follow-up for an edit made away from the caret through a pointer control (task checkbox,
    /// table `+ Row` / `+ Col`): refresh derived state without scrolling, so the view stays
    /// exactly where the user clicked.
    fn after_document_mutated_in_place(&mut self, host: &mut dyn PlatformHost) {
        // A drag selection anchors on offsets captured at mouse-down; once the text changes
        // under it those offsets are stale, so the gesture ends here.
        self.dragging_selection = false;
        self.sync_active_buffer_meta();
        if !self.doc.is_dirty()
            && self
                .working_set
                .get_meta(self.active_buf_id)
                .is_some_and(|m| m.draft_id.is_some())
        {
            let _ = self.sync_backups_now();
            self.gc_undo_now();
        }
        self.recompute_active_git_diff();
        if self.find_bar.visible {
            self.refresh_search();
        }
        self.sync_title(host);
        self.mark_dirty();
        host.request_redraw();
    }

    fn move_grapheme_left(&mut self, offset: u64) -> u64 {
        if offset == 0 {
            return 0;
        }
        let (line, col) = self.doc.byte_to_line_col(offset);
        if col > 0 {
            let content = self.doc.line_content(line).unwrap_or_default();
            let prev = prev_grapheme_boundary(&content, col);
            let (start, _, _) = self.doc.line_byte_range(line).unwrap_or((0, 0, 0));
            start + prev as u64
        } else if line > 0 {
            let (_, prev_content_end, _) = self.doc.line_byte_range(line - 1).unwrap_or((0, 0, 0));
            prev_content_end
        } else {
            0
        }
    }

    fn move_grapheme_right(&mut self, offset: u64) -> u64 {
        let total = self.doc.len_bytes();
        if offset >= total {
            return total;
        }
        let (line, col) = self.doc.byte_to_line_col(offset);
        let (start, content_end, full_end) = self.doc.line_byte_range(line).unwrap_or((0, 0, 0));
        let content_len = (content_end - start) as usize;
        if col < content_len {
            let content = self.doc.line_content(line).unwrap_or_default();
            let next = next_grapheme_boundary(&content, col);
            start + next as u64
        } else {
            full_end
        }
    }

    fn move_word_left(&mut self, offset: u64) -> u64 {
        if offset == 0 {
            return 0;
        }
        let (line, col) = self.doc.byte_to_line_col(offset);
        if col > 0 {
            let content = self.doc.line_content(line).unwrap_or_default();
            let prev = prev_word_boundary(&content, col);
            let (start, _, _) = self.doc.line_byte_range(line).unwrap_or((0, 0, 0));
            start + prev as u64
        } else if line > 0 {
            let (_, prev_content_end, _) = self.doc.line_byte_range(line - 1).unwrap_or((0, 0, 0));
            prev_content_end
        } else {
            0
        }
    }

    fn move_word_right(&mut self, offset: u64) -> u64 {
        let total = self.doc.len_bytes();
        if offset >= total {
            return total;
        }
        let (line, col) = self.doc.byte_to_line_col(offset);
        let (start, content_end, full_end) = self.doc.line_byte_range(line).unwrap_or((0, 0, 0));
        let content_len = (content_end - start) as usize;
        if col < content_len {
            let content = self.doc.line_content(line).unwrap_or_default();
            let next = next_word_boundary(&content, col);
            start + next as u64
        } else {
            full_end
        }
    }

    /// Move `offset` vertically by `delta_lines`, preserving `target_x_px` (or measuring its
    /// current visual X coordinate). Shared by single-cursor and multi-cursor navigation.
    fn move_offset_vertical(
        &mut self,
        offset: u64,
        delta_lines: isize,
        target_x_px: Option<f32>,
        metrics: editor_platform::FontMetrics,
    ) -> (u64, f32) {
        let (line, col) = self.doc.byte_to_line_col(offset);
        let target_x = match target_x_px {
            Some(x) => x,
            None => {
                let text = self.doc.line_content(line).unwrap_or_default();
                self.viewport.measure_prefix_px(&text, col, metrics.cell_width)
            }
        };

        let target_line = if delta_lines < 0 {
            line.saturating_sub((-delta_lines) as usize)
        } else {
            let cand = line.saturating_add(delta_lines as usize);
            self.doc.tree_mut().ensure_indexed_for_line(cand);
            cand.min(self.doc.editable_line_count().saturating_sub(1))
        };

        let content = self.doc.line_content(target_line).unwrap_or_default();
        let (start, _, _) = self.doc.line_byte_range(target_line).unwrap_or((0, 0, 0));
        let mut best_col = content.len();
        let mut cur_cells = 0usize;
        for (off, cluster) in editor_core::grapheme_clusters(&content) {
            let cw = if cluster == "\t" {
                self.viewport.tab_width - (cur_cells % self.viewport.tab_width)
            } else {
                editor_core::cluster_cell_width(cluster) as usize
            };
            let x0 = cur_cells as f32 * metrics.cell_width;
            let mid = x0 + (cw as f32 * metrics.cell_width) * 0.5;
            if target_x < mid {
                best_col = off;
                break;
            }
            cur_cells += cw;
        }
        (start + best_col as u64, target_x)
    }

    fn move_vertical(
        &mut self,
        delta_lines: isize,
        metrics: editor_platform::FontMetrics,
        rasterizer: &mut dyn GlyphRasterizer,
    ) {
        if self.is_markdown_live_active() && (delta_lines == -1 || delta_lines == 1) {
            let scale = self.framebuffer.scale;
            let rect = self.layout.viewport;
            let theme = self.active_theme();
            if let Some(SpecializedView::Markdown(ref mut md)) = self.specialized_view {
                let next = md.move_vertical(
                    &mut self.doc,
                    &self.viewport,
                    rect,
                    scale,
                    self.anchor,
                    self.caret,
                    &self.extra_cursors,
                    delta_lines,
                    &mut self.preferred_x_px,
                    &theme,
                    &mut self.atlas,
                    rasterizer,
                );
                self.caret = next;
                return;
            }
        }
        let (next_caret, target_x) =
            self.move_offset_vertical(self.caret, delta_lines, self.preferred_x_px, metrics);
        self.preferred_x_px = Some(target_x);
        self.caret = next_caret;
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_mouse_down(
        &mut self,
        x_px: f32,
        y_px: f32,
        click_count: u8,
        mods: Modifiers,
        rasterizer: &mut dyn GlyphRasterizer,
        host: &mut dyn PlatformHost,
    ) {
        let scale = self.framebuffer.scale;
        let xi = x_px.round() as i32;
        let yi = y_px.round() as i32;

        // 0. Floating action toast (`Undo` / `×` dismiss, Gmail-style).
        if self.toast.visible {
            match self.toast.hit_test(x_px, y_px) {
                ToastHit::Undo => {
                    self.undo_sidebar_fs_op(host);
                    return;
                }
                ToastHit::Close => {
                    if self.toast.dismiss() {
                        self.mark_dirty();
                        host.request_redraw();
                    }
                    return;
                }
                ToastHit::Body => return,
                ToastHit::None => {}
            }
        }

        // 1. Sidebar resize edge or click (including in-place Rename / New File / New Folder input!).
        if self.sidebar.is_visible() {
            let sb_hit = self.sidebar.hit_test(self.layout.sidebar, x_px, y_px, scale);
            if self.sidebar.is_prompt_open() {
                if sb_hit == SidebarHit::InlineInput {
                    self.sidebar.prompt_mouse_down(
                        x_px,
                        scale,
                        mods.shift,
                        &mut self.atlas,
                        rasterizer,
                    );
                    self.dragging_sidebar_input = true;
                    self.mark_dirty_rect(self.layout.sidebar);
                    host.request_redraw();
                    return;
                }
                // Clicking outside the active inline input cancels cleanly.
                self.sidebar.cancel_prompt();
                self.mark_dirty_rect(self.layout.sidebar);
                host.request_redraw();
            }
            if sb_hit == SidebarHit::ResizeEdge {
                if click_count >= 2 {
                    self.dragging_sidebar_edge = false;
                    self.sidebar.set_edge_active(false);
                    self.sidebar.clear_hover();
                    self.set_sidebar_width_pt(editor_render::sidebar::SIDEBAR_DEFAULT_WIDTH_PT, host);
                    host.set_cursor(CursorShape::Arrow);
                    return;
                }
                self.dragging_sidebar_edge = true;
                self.sidebar.set_edge_active(true);
                host.set_cursor(CursorShape::ResizeHorizontal);
                self.mark_dirty_rect(self.layout.sidebar);
                host.request_redraw();
                return;
            }
            if sb_hit != SidebarHit::None {
                self.sidebar.set_focused(true);
                self.find_bar.find_input.focused = false;
                self.find_bar.replace_input.focused = false;
                let root_before = self.sidebar.root().map(Path::to_path_buf);
                match self
                    .sidebar
                    .handle_click(self.fs.as_ref(), self.layout.sidebar, x_px, y_px, scale)
                {
                    SidebarAction::OpenFile(p) => {
                        // Start a drag candidate: if released within 4pt it opens in Preview
                        // (single-click) or Kept (double-click); dragging beyond 4pt moves into a folder or opens in a pane!
                        self.begin_drag(DragPayload::File(p), x_px, y_px, false, click_count);
                        self.mark_dirty_rect(self.layout.sidebar);
                        host.request_redraw();
                    }
                    SidebarAction::DirectoryClicked(dir) => {
                        // Start a drag candidate: plain click toggles expand; dragging > 4pt moves folder!
                        self.begin_drag(DragPayload::Dir(dir), x_px, y_px, false, click_count);
                        self.mark_dirty_rect(self.layout.sidebar);
                        host.request_redraw();
                    }
                    SidebarAction::Minimize => {
                        self.set_sidebar_visible_user(false, host);
                    }
                    SidebarAction::Changed => {
                        if self.sidebar.root() != root_before.as_deref() {
                            self.persist_last_folder(host);
                            self.refresh_git_workspace(host, true);
                        }
                        self.mark_dirty();
                        host.request_redraw();
                    }
                    SidebarAction::PreviewFile(_)
                    | SidebarAction::StartNewFile
                    | SidebarAction::StartNewFolder
                    | SidebarAction::StartRename
                    | SidebarAction::RequestDelete { .. }
                    | SidebarAction::None => {}
                }
                return;
            }
            if self.layout.sidebar.contains(xi, yi) {
                self.sidebar.set_focused(true);
                self.find_bar.find_input.focused = false;
                self.find_bar.replace_input.focused = false;
                self.mark_dirty();
                host.request_redraw();
                return;
            }
        }

        // 1b. Unified Top Working-Set Strip (tabs, close `×`, `+`, zoom toggle, pinned/open menu).
        if self.layout.tab_strip.contains(xi, yi) {
            self.sidebar.set_focused(false);
            self.find_bar.find_input.focused = false;
            self.find_bar.replace_input.focused = false;
            match self.tab_strip.hit_test(x_px, y_px) {
                TabStripHit::ToggleSidebar => {
                    self.toggle_sidebar(host);
                }
                TabStripHit::Tab(buf_id) => {
                    self.begin_drag(DragPayload::Tab(buf_id), x_px, y_px, false, click_count);
                }
                TabStripHit::CloseTab(buf_id) => {
                    self.request_close_buffer(buf_id, host);
                }
                TabStripHit::ToggleViewMode => {
                    self.toggle_view_mode(host);
                }
                TabStripHit::NewTab => {
                    self.new_tab(host);
                }
                TabStripHit::ToggleZoom => {
                    self.toggle_zoom_pane(host);
                }
                TabStripHit::OpenMenu => {
                    self.refresh_pins_overlay(None);
                    self.mark_dirty();
                    host.request_redraw();
                }
                TabStripHit::None => {
                    if click_count >= 2 {
                        self.new_tab(host);
                    }
                }
            }
            return;
        }

        // 2. Find / Replace bar click (including mouse caret placement inside inputs!).
        if self.find_bar.visible && self.layout.find_bar.contains(xi, yi) {
            self.sidebar.set_focused(false);
            match self.find_bar.hit_test(x_px, y_px) {
                FindBarAction::FocusFind => {
                    self.find_bar.find_input.focused = true;
                    self.find_bar.replace_input.focused = false;
                    let rect = self.find_bar.layout.find_input;
                    self.find_bar.find_input.mouse_down(
                        rect,
                        x_px,
                        scale,
                        mods.shift,
                        &mut self.atlas,
                        rasterizer,
                    );
                    self.dragging_find_input = true;
                }
                FindBarAction::FocusReplace => {
                    self.find_bar.find_input.focused = false;
                    self.find_bar.replace_input.focused = true;
                    let rect = self.find_bar.layout.replace_input;
                    self.find_bar.replace_input.mouse_down(
                        rect,
                        x_px,
                        scale,
                        mods.shift,
                        &mut self.atlas,
                        rasterizer,
                    );
                    self.dragging_replace_input = true;
                }
                FindBarAction::ToggleCase => {
                    self.find_bar.case_sensitive = !self.find_bar.case_sensitive;
                    self.refresh_search();
                }
                FindBarAction::ToggleWholeWord => {
                    self.find_bar.whole_word = !self.find_bar.whole_word;
                    self.refresh_search();
                }
                FindBarAction::ToggleRegex => {
                    self.find_bar.regex = !self.find_bar.regex;
                    self.refresh_search();
                }
                FindBarAction::FindNext => {
                    self.jump_search_match(true, rasterizer, host);
                    return;
                }
                FindBarAction::FindPrev => {
                    self.jump_search_match(false, rasterizer, host);
                    return;
                }
                FindBarAction::ReplaceOne => {
                    self.replace_active_match(rasterizer, host);
                    return;
                }
                FindBarAction::ReplaceAll => {
                    self.replace_all_matches(rasterizer, host);
                    return;
                }
                FindBarAction::Close => {
                    self.find_bar.close();
                    self.search_matches.clear();
                    self.active_match = None;
                    self.recompute_layout();
                }
                FindBarAction::None => {}
            }
            self.mark_dirty();
            host.request_redraw();
            return;
        }

        // 3. Pane grid divider drag (or double-click to reset 50/50), pane header close (`×`) / zoom / drag, or focus switch!
        if !self.other_panes.is_empty() && !self.zoomed {
            let grab = (6.0 * scale).round() as i32;
            if let Some(div) = self.layout.grid.divider_at(xi, yi, grab) {
                if click_count >= 2 {
                    self.dragging_divider = None;
                    self.hovered_divider = None;
                    self.arrangement.reset_divider(div.axis);
                    self.recompute_layout();
                    self.save_session(host);
                    host.set_cursor(CursorShape::Arrow);
                    self.mark_dirty();
                    host.request_redraw();
                    return;
                }
                self.dragging_divider = Some(div);
                let cur = match div.axis {
                    DividerAxis::Columns => CursorShape::ResizeHorizontal,
                    DividerAxis::Rows(_) => CursorShape::ResizeVertical,
                };
                host.set_cursor(cur);
                self.mark_dirty();
                host.request_redraw();
                return;
            }
            let close_w = (24.0 * scale).round() as i32;
            if let Some(pr) = self.layout.grid.pane_at(xi, yi).copied() {
                if pr.header.contains(xi, yi) {
                    let close_rect = PixelRect::new(
                        pr.header.right() - close_w,
                        pr.header.y,
                        close_w,
                        pr.header.h,
                    );
                    if close_rect.contains(xi, yi) {
                        self.focus_pane_id(pr.id, host);
                        self.request_close_active_pane(host);
                        return;
                    }
                    // Quiet per-pane File-Type View toggle pill (e.g. `Source` / `Preview`)!
                    let toggle_lbl = if pr.id == self.active_id {
                        self.active_view_toggle_label()
                    } else {
                        self.other_panes
                            .iter()
                            .find(|p| p.id == pr.id)
                            .and_then(|p| p.view_toggle_label())
                    };
                    if let Some(lbl) = toggle_lbl {
                        let toggle_rect = pane_header_view_toggle_rect(
                            pr.header,
                            lbl,
                            scale,
                            &mut self.atlas,
                            rasterizer,
                        );
                        if toggle_rect.contains(xi, yi) {
                            self.toggle_pane_view_mode(pr.id, host);
                            return;
                        }
                    }
                    if click_count >= 2 {
                        self.focus_pane_id(pr.id, host);
                        self.toggle_zoom_pane(host);
                        return;
                    }
                    self.sidebar.set_focused(false);
                    self.find_bar.find_input.focused = false;
                    self.find_bar.replace_input.focused = false;
                    self.goto_line.close();
                    self.focus_pane_id(pr.id, host);
                    self.begin_drag(DragPayload::Pane(pr.id), x_px, y_px, false, click_count);
                    return;
                }
                if pr.id != self.active_id {
                    self.focus_pane_id(pr.id, host);
                }
            }
        }

        // 4. Document viewport (Markdown Live Preview OR Source Viewport).
        if self.layout.viewport.contains(xi, yi) {
            self.sidebar.set_focused(false);
            self.find_bar.find_input.focused = false;
            self.find_bar.replace_input.focused = false;
            self.goto_line.close();
            self.doc.break_undo_coalescing();

            let hit = if self.is_markdown_live_active() {
                let theme = self.active_theme();
                let vp_rect = self.layout.viewport;
                if self.specialized_view.is_none() {
                    self.specialized_view = Some(SpecializedView::new(FileViewKind::Markdown));
                }
                let md_hit = if let Some(SpecializedView::Markdown(ref mut md)) =
                    self.specialized_view
                {
                    md.hit_test_point(
                        x_px,
                        y_px,
                        &mut self.doc,
                        &self.viewport,
                        vp_rect,
                        scale,
                        self.anchor,
                        self.caret,
                        &self.extra_cursors,
                        true,
                        &theme,
                        &mut self.atlas,
                        rasterizer,
                    )
                } else {
                    return;
                };

                match md_hit.kind {
                    MarkdownHitKind::Scrollbar(sb_hit) => {
                        if let Some(SpecializedView::Markdown(ref mut md)) = self.specialized_view {
                            match sb_hit {
                                OverlayScrollbarHit::Thumb => {
                                    md.begin_scrollbar_drag(y_px, &self.viewport);
                                }
                                OverlayScrollbarHit::TrackAbove
                                | OverlayScrollbarHit::TrackBelow => {
                                    md.page_scrollbar(sb_hit, &self.doc, &mut self.viewport);
                                }
                                OverlayScrollbarHit::None => {}
                            }
                        }
                        self.mark_dirty();
                        host.request_redraw();
                        return;
                    }
                    MarkdownHitKind::Checkbox { line } => {
                        self.toggle_markdown_checkbox(line, host);
                        return;
                    }
                    MarkdownHitKind::CodeCopy { open_line } => {
                        self.copy_markdown_code_block(open_line, host);
                        return;
                    }
                    MarkdownHitKind::CodeToggleWrap { .. } => {
                        if let Some(SpecializedView::Markdown(ref mut md)) = self.specialized_view {
                            md.toggle_code_wrap();
                        }
                        self.mark_dirty();
                        host.request_redraw();
                        return;
                    }
                    MarkdownHitKind::TableAddRow { start_line } => {
                        self.markdown_table_insert(start_line, false, rasterizer, host);
                        return;
                    }
                    MarkdownHitKind::TableAddCol { start_line } => {
                        self.markdown_table_insert(start_line, true, rasterizer, host);
                        return;
                    }
                    MarkdownHitKind::Link { .. } if mods.primary() => {
                        if let Some(url) = md_hit.link_url {
                            self.open_markdown_link(&url, host);
                            return;
                        }
                        md_hit.doc_hit.unwrap_or(editor_render::DocHit {
                            byte_offset: 0,
                            line: 0,
                            col_bytes: 0,
                        })
                    }
                    _ => md_hit.doc_hit.unwrap_or(editor_render::DocHit {
                        byte_offset: 0,
                        line: 0,
                        col_bytes: 0,
                    }),
                }
            } else {
                let metrics = self.doc_metrics(rasterizer);
                let sb_hit = self.viewport.hit_test_scrollbar(x_px, y_px);
                match sb_hit {
                    ScrollbarHit::VerticalThumb | ScrollbarHit::HorizontalThumb => {
                        self.viewport.begin_scrollbar_drag(sb_hit, x_px, y_px, metrics);
                        self.mark_dirty();
                        host.request_redraw();
                        return;
                    }
                    ScrollbarHit::VerticalTrack => {
                        let page = self.viewport.layout.text.h as f32 * 0.85;
                        let dir = if yi < self.viewport.layout.v_thumb.y {
                            -page
                        } else {
                            page
                        };
                        self.viewport
                            .scroll_by(0.0, dir, &mut self.doc, metrics, scale);
                        self.mark_dirty();
                        host.request_redraw();
                        return;
                    }
                    ScrollbarHit::HorizontalTrack => {
                        let page = self.viewport.layout.text.w as f32 * 0.85;
                        let dir = if xi < self.viewport.layout.h_thumb.x {
                            -page
                        } else {
                            page
                        };
                        self.viewport
                            .scroll_by(dir, 0.0, &mut self.doc, metrics, scale);
                        self.mark_dirty();
                        host.request_redraw();
                        return;
                    }
                    ScrollbarHit::None => {}
                }

                // Gutter click selects the whole logical line!
                if self.viewport.layout.gutter.contains(xi, yi) {
                    self.extra_cursors.clear();
                    let line = self.viewport.hit_test_gutter(y_px, &mut self.doc, metrics, scale);
                    let (ls, _, l_full) = self.doc.line_byte_range(line).unwrap_or((0, 0, 0));
                    self.anchor = ls;
                    self.caret = l_full;
                    self.dragging_gutter_anchor_line = Some(line);
                    self.mark_dirty();
                    host.request_redraw();
                    return;
                }

                self.viewport
                    .hit_test_text(x_px, y_px, &mut self.doc, metrics, scale)
            };
            self.preferred_x_px = None;

            // Alt/Option-click toggles an extra cursor at the clicked position!
            if mods.alt && !mods.primary() && !mods.shift && click_count == 1 {
                self.toggle_extra_cursor_at(hit.byte_offset);
                self.mark_dirty();
                host.request_redraw();
                return;
            }

            self.extra_cursors.clear();
            self.dragging_selection = true;
            self.drag_click_count = click_count.clamp(1, 3);

            match self.drag_click_count {
                1 => {
                    self.caret = hit.byte_offset;
                    if !mods.shift {
                        self.anchor = hit.byte_offset;
                        if self.vim.enabled
                            && matches!(self.vim.mode, VimMode::Visual | VimMode::VisualLine)
                        {
                            self.vim.mode = VimMode::Normal;
                            self.vim.reset_pending();
                        }
                    }
                }
                2 => {
                    let content = self.doc.line_content(hit.line).unwrap_or_default();
                    let (ws, we) = word_range_at(&content, hit.col_bytes);
                    let (ls, _, _) = self.doc.line_byte_range(hit.line).unwrap_or((0, 0, 0));
                    self.anchor = ls + ws as u64;
                    self.caret = ls + we as u64;
                    self.drag_word_anchor = (self.anchor, self.caret);
                }
                _ => {
                    let (ls, _, l_full) = self.doc.line_byte_range(hit.line).unwrap_or((0, 0, 0));
                    self.anchor = ls;
                    self.caret = l_full;
                    self.drag_word_anchor = (ls, l_full);
                }
            }
            self.mark_dirty();
            host.request_redraw();
        }
    }

    fn handle_mouse_move(
        &mut self,
        x_px: f32,
        y_px: f32,
        rasterizer: &mut dyn GlyphRasterizer,
        host: &mut dyn PlatformHost,
    ) {
        let scale = self.framebuffer.scale;
        if self.drag.is_some() {
            self.update_drag(x_px, y_px, rasterizer, host);
            return;
        }
        if self.dragging_sidebar_edge {
            let new_w_pt = match self.sidebar.side() {
                SidebarSide::Left => x_px / scale,
                SidebarSide::Right => (self.framebuffer.width as f32 - x_px) / scale,
            };
            self.sidebar.set_width_pt(new_w_pt);
            self.recompute_layout();
            self.mark_dirty();
            host.request_redraw();
            return;
        }
        if let Some(div) = self.dragging_divider {
            self.arrangement.drag_divider(&div, x_px, y_px);
            self.recompute_layout();
            self.mark_dirty();
            host.request_redraw();
            return;
        }
        if self.dragging_sidebar_input {
            if self
                .sidebar
                .prompt_mouse_drag(x_px, scale, &mut self.atlas, rasterizer)
            {
                self.mark_dirty_rect(self.layout.sidebar);
                host.request_redraw();
            }
            return;
        }
        if self.dragging_find_input {
            let rect = self.find_bar.layout.find_input;
            self.find_bar
                .find_input
                .mouse_drag(rect, x_px, scale, &mut self.atlas, rasterizer);
            self.mark_dirty_rect(self.layout.find_bar);
            host.request_redraw();
            return;
        }
        if self.dragging_replace_input {
            let rect = self.find_bar.layout.replace_input;
            self.find_bar
                .replace_input
                .mouse_drag(rect, x_px, scale, &mut self.atlas, rasterizer);
            self.mark_dirty_rect(self.layout.find_bar);
            host.request_redraw();
            return;
        }
        if let Some(anchor_line) = self.dragging_gutter_anchor_line {
            let metrics = self.doc_metrics(rasterizer);
            let cur_line = self
                .viewport
                .hit_test_gutter(y_px, &mut self.doc, metrics, scale);
            let (low, high) = if cur_line < anchor_line {
                (cur_line, anchor_line)
            } else {
                (anchor_line, cur_line)
            };
            let (ls, _, _) = self.doc.line_byte_range(low).unwrap_or((0, 0, 0));
            let (_, _, he) = self.doc.line_byte_range(high).unwrap_or((0, 0, 0));
            if cur_line < anchor_line {
                self.anchor = he;
                self.caret = ls;
            } else {
                self.anchor = ls;
                self.caret = he;
            }
            self.mark_dirty();
            host.request_redraw();
            return;
        }
        if let Some(SpecializedView::Markdown(ref mut md)) = self.specialized_view {
            if md.scrollbar.is_dragging() {
                if md.drag_scrollbar(y_px, &self.doc, &mut self.viewport) {
                    self.mark_dirty();
                    host.request_redraw();
                }
                return;
            }
        }
        if self.viewport.v_bar_dragging || self.viewport.h_bar_dragging {
            let metrics = self.doc_metrics(rasterizer);
            if self
                .viewport
                .drag_scrollbar(x_px, y_px, &mut self.doc, metrics, scale)
            {
                self.mark_dirty();
                host.request_redraw();
            }
            return;
        }
        if self.dragging_selection {
            let hit = if self.is_markdown_live_active() {
                let theme = self.active_theme();
                let vp_rect = self.layout.viewport;
                if let Some(SpecializedView::Markdown(ref mut md)) = self.specialized_view {
                    md.hit_test_point(
                        x_px,
                        y_px,
                        &mut self.doc,
                        &self.viewport,
                        vp_rect,
                        scale,
                        self.anchor,
                        self.caret,
                        &self.extra_cursors,
                        true,
                        &theme,
                        &mut self.atlas,
                        rasterizer,
                    )
                    .doc_hit
                    .unwrap_or(editor_render::DocHit {
                        byte_offset: self.caret,
                        line: 0,
                        col_bytes: 0,
                    })
                } else {
                    let metrics = self.doc_metrics(rasterizer);
                    self.viewport
                        .hit_test_text(x_px, y_px, &mut self.doc, metrics, scale)
                }
            } else {
                let metrics = self.doc_metrics(rasterizer);
                self.viewport
                    .hit_test_text(x_px, y_px, &mut self.doc, metrics, scale)
            };
            match self.drag_click_count {
                1 => self.caret = hit.byte_offset,
                2 => {
                    let content = self.doc.line_content(hit.line).unwrap_or_default();
                    let (ws, we) = word_range_at(&content, hit.col_bytes);
                    let (ls, _, _) = self.doc.line_byte_range(hit.line).unwrap_or((0, 0, 0));
                    let (a0, b0) = self.drag_word_anchor;
                    let (cur_s, cur_e) = (ls + ws as u64, ls + we as u64);
                    if cur_s < a0 {
                        self.anchor = b0;
                        self.caret = cur_s;
                    } else {
                        self.anchor = a0;
                        self.caret = cur_e.max(b0);
                    }
                }
                _ => {
                    let (ls, _, l_full) = self.doc.line_byte_range(hit.line).unwrap_or((0, 0, 0));
                    let (a0, b0) = self.drag_word_anchor;
                    if ls < a0 {
                        self.anchor = b0;
                        self.caret = ls;
                    } else {
                        self.anchor = a0;
                        self.caret = l_full.max(b0);
                    }
                }
            }
            self.mark_dirty();
            host.request_redraw();
            return;
        }

        // Unconditional single-pass hover reconciliation across ALL hoverable surfaces
        // (sidebar, tab strip, scrollbars). Never early-return before reconciling every surface,
        // so moving between regions or out of the window can NEVER leave stale hover pixels on
        // a swapchain back-buffer!
        let xi = x_px.round() as i32;
        let yi = y_px.round() as i32;
        let overlay_open = self.confirm_modal.visible
            || self.palette.is_open()
            || self.shortcuts.visible
            || self.pins_overlay.visible;
        let mut needs_redraw = false;

        // 1. Sidebar hover (always reconciled so exiting to ResizeEdge, editor, or outside invalidates!)
        let sb_hit = if !overlay_open && self.sidebar.is_visible() {
            let (changed, hit) = self
                .sidebar
                .set_hovered(self.layout.sidebar, x_px, y_px, scale);
            if changed {
                self.mark_dirty_rect(self.layout.sidebar);
                needs_redraw = true;
            }
            hit
        } else {
            if self.sidebar.clear_hover() {
                self.mark_dirty_rect(self.layout.sidebar);
                needs_redraw = true;
            }
            SidebarHit::None
        };

        // 2. Working-Set Tab Strip hover
        let in_tab_strip =
            !overlay_open && sb_hit == SidebarHit::None && self.layout.tab_strip.contains(xi, yi);
        let tab_hit = if in_tab_strip {
            let (changed, hit) = self.tab_strip.set_hovered(x_px, y_px);
            if changed {
                self.mark_dirty_rect(self.layout.tab_strip);
                needs_redraw = true;
            }
            hit
        } else {
            if self.tab_strip.clear_hover() {
                self.mark_dirty_rect(self.layout.tab_strip);
                needs_redraw = true;
            }
            TabStripHit::None
        };

        // 3. Active viewport scrollbar hover (Markdown Live Preview OR Source Viewport)
        let mut md_sb_hovered = false;
        let mut md_sb_dirty = false;
        let mut md_control_hovered = false;
        let sb_scroll = if !overlay_open && sb_hit == SidebarHit::None && !in_tab_strip {
            if self.is_markdown_live_active() {
                if let Some(SpecializedView::Markdown(ref mut md)) = self.specialized_view {
                    md_sb_dirty = md.scrollbar.set_hover(x_px, y_px);
                    md_sb_hovered = md.scrollbar.is_hovered();
                    // Checkboxes, code Copy / Wrap and table `+ Row` / `+ Col`.
                    md_sb_dirty |= md.set_control_hover(x_px, y_px);
                    md_control_hovered = md.hovered_control().is_some();
                }
                ScrollbarHit::None
            } else {
                self.viewport.hit_test_scrollbar(x_px, y_px)
            }
        } else {
            if let Some(SpecializedView::Markdown(ref mut md)) = self.specialized_view {
                md_sb_dirty = md.scrollbar.clear_hover();
                md_sb_dirty |= md.clear_control_hover();
            }
            ScrollbarHit::None
        };
        if md_sb_dirty {
            self.mark_dirty_rect(self.layout.viewport);
            needs_redraw = true;
        }
        let prev_vh = self.viewport.v_bar_hovered;
        let prev_hh = self.viewport.h_bar_hovered;
        self.viewport.v_bar_hovered =
            matches!(sb_scroll, ScrollbarHit::VerticalThumb | ScrollbarHit::VerticalTrack);
        self.viewport.h_bar_hovered = matches!(
            sb_scroll,
            ScrollbarHit::HorizontalThumb | ScrollbarHit::HorizontalTrack
        );
        if prev_vh != self.viewport.v_bar_hovered || prev_hh != self.viewport.h_bar_hovered {
            self.mark_dirty_rect(self.layout.viewport);
            needs_redraw = true;
        }

        // 3b. Pane split divider handle hover (unconditionally reconciled so leaving clears cleanly!)
        let div_hit = if !overlay_open
            && sb_hit == SidebarHit::None
            && !in_tab_strip
            && !self.other_panes.is_empty()
            && !self.zoomed
        {
            self.layout
                .grid
                .divider_at(xi, yi, (6.0 * scale).round() as i32)
        } else {
            None
        };
        let new_div_axis = div_hit.map(|d| d.axis);
        if new_div_axis != self.hovered_divider {
            self.hovered_divider = new_div_axis;
            self.mark_dirty();
            needs_redraw = true;
        }

        // 3c. Floating action toast hover (reconciled unconditionally!).
        let toast_hit = if !overlay_open && self.toast.visible {
            let (changed, hit) = self.toast.set_hovered(x_px, y_px);
            if changed {
                self.mark_dirty();
                needs_redraw = true;
            }
            hit
        } else {
            if self.toast.clear_hover() {
                self.mark_dirty();
                needs_redraw = true;
            }
            ToastHit::None
        };

        // 4. Resolve cursor shape cleanly from active hit region.
        let cursor = if overlay_open {
            CursorShape::Arrow
        } else if matches!(toast_hit, ToastHit::Undo | ToastHit::Close) {
            CursorShape::Pointer
        } else if toast_hit == ToastHit::Body {
            CursorShape::Arrow
        } else if sb_hit == SidebarHit::ResizeEdge {
            CursorShape::ResizeHorizontal
        } else if sb_hit == SidebarHit::InlineInput {
            CursorShape::IBeam
        } else if sb_hit != SidebarHit::None {
            CursorShape::Pointer
        } else if in_tab_strip {
            if tab_hit != TabStripHit::None {
                CursorShape::Pointer
            } else {
                CursorShape::Arrow
            }
        } else if let Some(div) = div_hit {
            match div.axis {
                DividerAxis::Columns => CursorShape::ResizeHorizontal,
                DividerAxis::Rows(_) => CursorShape::ResizeVertical,
            }
        } else if !self.other_panes.is_empty()
            && !self.zoomed
            && self
                .layout
                .grid
                .pane_at(xi, yi)
                .is_some_and(|pr| pr.header.contains(xi, yi))
        {
            CursorShape::Pointer
        } else if sb_scroll != ScrollbarHit::None || md_sb_hovered {
            CursorShape::Arrow
        } else if md_control_hovered {
            CursorShape::Pointer
        } else if (self.is_markdown_live_active() && self.layout.viewport.contains(xi, yi))
            || self.viewport.layout.text.contains(xi, yi)
            || self.other_panes.iter().any(|p| {
                p.viewport.layout.text.contains(xi, yi)
                    || (p.is_markdown_live_active()
                        && self
                            .layout
                            .grid
                            .get(p.id)
                            .is_some_and(|pr| pr.body.contains(xi, yi)))
            })
        {
            CursorShape::IBeam
        } else {
            CursorShape::Arrow
        };
        host.set_cursor(cursor);

        if needs_redraw {
            host.request_redraw();
        }
    }

    fn handle_scroll(
        &mut self,
        dx_px: f32,
        dy_px: f32,
        x_px: f32,
        y_px: f32,
        rasterizer: &mut dyn GlyphRasterizer,
        host: &mut dyn PlatformHost,
    ) {
        let xi = x_px.round() as i32;
        let yi = y_px.round() as i32;
        if self.sidebar.is_visible() && self.layout.sidebar.contains(xi, yi) {
            self.sidebar.scroll_by(dy_px, self.layout.sidebar.h);
            self.mark_dirty_rect(self.layout.sidebar);
            host.request_redraw();
            return;
        }
        let metrics = self.doc_metrics(rasterizer);
        if self.layout.tab_strip.contains(xi, yi) {
            let delta = if dx_px.abs() > 0.1 { dx_px } else { dy_px };
            self.tab_strip.scroll_by(delta);
            self.mark_dirty_rect(self.layout.tab_strip);
            host.request_redraw();
            return;
        }
        let scale = self.framebuffer.scale;
        if !self.other_panes.is_empty() && !self.zoomed {
            if let Some(pr) = self.layout.grid.pane_at(xi, yi).copied() {
                if pr.id != self.active_id {
                    let theme = self.active_theme();
                    if let Some(sec) = self.other_panes.iter_mut().find(|p| p.id == pr.id) {
                        if sec.is_markdown_live_active() {
                            if let Some(SpecializedView::Markdown(ref mut md)) =
                                sec.specialized_view
                            {
                                if dx_px.abs() > dy_px.abs()
                                    && md.scroll_horizontal_at(dx_px, x_px, y_px, &mut sec.doc)
                                {
                                    self.mark_dirty_rect(pr.body);
                                    host.request_redraw();
                                    return;
                                }
                                md.scroll_by(
                                    dy_px,
                                    &mut sec.doc,
                                    &mut sec.viewport,
                                    pr.body,
                                    scale,
                                    &theme,
                                    &mut self.atlas,
                                    rasterizer,
                                );
                            }
                        } else {
                            sec.viewport
                                .scroll_by(dx_px, dy_px, &mut sec.doc, metrics, scale);
                        }
                        self.mark_dirty_rect(pr.body);
                        host.request_redraw();
                        return;
                    }
                }
            }
        }
        if self.is_markdown_live_active() {
            let theme = self.active_theme();
            let vp_rect = self.layout.viewport;
            if let Some(SpecializedView::Markdown(ref mut md)) = self.specialized_view {
                // Mostly-horizontal gestures pan an unwrapped code block under the pointer.
                if dx_px.abs() > dy_px.abs()
                    && md.scroll_horizontal_at(dx_px, x_px, y_px, &mut self.doc)
                {
                    self.mark_dirty_rect(self.layout.viewport);
                    host.request_redraw();
                    return;
                }
                md.scroll_by(
                    dy_px,
                    &mut self.doc,
                    &mut self.viewport,
                    vp_rect,
                    scale,
                    &theme,
                    &mut self.atlas,
                    rasterizer,
                );
            }
        } else {
            self.viewport
                .scroll_by(dx_px, dy_px, &mut self.doc, metrics, scale);
        }
        self.mark_dirty_rect(self.layout.viewport);
        host.request_redraw();
    }

    // ========================================================================
    // Find / Replace Helpers
    // ========================================================================

    pub fn refresh_search(&mut self) {
        let query = self.find_bar.find_input.text.clone();
        if query.is_empty() {
            self.search_matches.clear();
            self.active_match = None;
            self.find_bar.match_count = 0;
            self.find_bar.active_match = None;
            self.find_bar.regex_error = None;
            return;
        }
        let opts = SearchOptions {
            case_sensitive: self.find_bar.case_sensitive,
            whole_word: self.find_bar.whole_word,
            regex: self.find_bar.regex,
            max_matches: 10_000,
        };
        match self.doc.find_all_checked(&query, opts) {
            Ok(matches) => {
                self.find_bar.regex_error = None;
                self.search_matches = matches;
                self.find_bar.match_count = self.search_matches.len();
                self.active_match = if self.search_matches.is_empty() {
                    None
                } else {
                    self.search_matches
                        .iter()
                        .position(|m| m.start >= self.caret)
                        .or(Some(0))
                };
                self.find_bar.active_match = self.active_match;
            }
            Err(err) => {
                self.search_matches.clear();
                self.active_match = None;
                self.find_bar.match_count = 0;
                self.find_bar.active_match = None;
                self.find_bar.regex_error = Some(err.message);
            }
        }
    }

    fn select_match(&mut self, idx: usize, rasterizer: &mut dyn GlyphRasterizer) {
        if let Some(m) = self.search_matches.get(idx).copied() {
            self.active_match = Some(idx);
            self.find_bar.active_match = Some(idx);
            self.anchor = m.start;
            self.caret = m.end;
            self.ensure_active_caret_visible(rasterizer);
        }
    }

    fn jump_search_match(
        &mut self,
        forward: bool,
        rasterizer: &mut dyn GlyphRasterizer,
        host: &mut dyn PlatformHost,
    ) {
        if self.search_matches.is_empty() {
            self.refresh_search();
        }
        let len = self.search_matches.len();
        if len == 0 {
            return;
        }
        let next_idx = match self.active_match {
            Some(i) if forward => (i + 1) % len,
            Some(i) => (i + len - 1) % len,
            None => 0,
        };
        self.select_match(next_idx, rasterizer);
        self.mark_dirty();
        host.request_redraw();
    }

    fn replace_active_match(
        &mut self,
        rasterizer: &mut dyn GlyphRasterizer,
        host: &mut dyn PlatformHost,
    ) {
        let Some(idx) = self.active_match else {
            return;
        };
        let Some(m) = self.search_matches.get(idx).copied() else {
            return;
        };
        let query = self.find_bar.find_input.text.clone();
        let template = self.find_bar.replace_input.text.clone();
        let opts = SearchOptions {
            case_sensitive: self.find_bar.case_sensitive,
            whole_word: self.find_bar.whole_word,
            regex: self.find_bar.regex,
            max_matches: 10_000,
        };
        let replacement = self.doc.expand_replacement_at(&query, opts, m, &template);
        let was_zero_len = m.start == m.end;
        if let Ok(pos) = self
            .doc
            .edit(m.start, m.end - m.start, &replacement, self.now_ms, false)
        {
            self.extra_cursors.clear();
            self.caret = pos;
            self.anchor = pos;
            self.after_document_mutated(rasterizer, host);
            if was_zero_len && !self.search_matches.is_empty() {
                // Avoid re-matching the exact same position forever on zero-length regexes (`a*`, `^`).
                if let Some(next_idx) = self.search_matches.iter().position(|mm| mm.start > pos) {
                    self.active_match = Some(next_idx);
                    self.find_bar.active_match = Some(next_idx);
                    self.select_match(next_idx, rasterizer);
                } else {
                    self.active_match = None;
                    self.find_bar.active_match = None;
                }
            } else if let Some(next_idx) = self.active_match {
                self.select_match(next_idx, rasterizer);
            }
        }
    }

    fn replace_all_matches(
        &mut self,
        rasterizer: &mut dyn GlyphRasterizer,
        host: &mut dyn PlatformHost,
    ) {
        let query = self.find_bar.find_input.text.clone();
        if query.is_empty() {
            return;
        }
        let replacement = self.find_bar.replace_input.text.clone();
        let opts = SearchOptions {
            case_sensitive: self.find_bar.case_sensitive,
            whole_word: self.find_bar.whole_word,
            regex: self.find_bar.regex,
            max_matches: 100_000,
        };
        let count = self.doc.replace_all(&query, &replacement, opts, self.now_ms);
        self.extra_cursors.clear();
        self.caret = Self::snap_doc_offset(&mut self.doc, self.caret);
        self.anchor = self.caret;
        self.after_document_mutated(rasterizer, host);
        self.set_notice(format!("Replaced {count} occurrence(s)"), false);
    }

    /// Snap any byte offset to a valid UTF-8 character boundary within `doc`.
    fn snap_doc_offset(doc: &mut Document, offset: u64) -> u64 {
        let clamped = offset.min(doc.len_bytes());
        let (line, col) = doc.byte_to_line_col(clamped);
        let Some((ls, _, _)) = doc.line_byte_range(line) else {
            return clamped;
        };
        let Some(content) = doc.line_content(line) else {
            return clamped;
        };
        let mut safe_col = col.min(content.len());
        while safe_col > 0 && !content.is_char_boundary(safe_col) {
            safe_col -= 1;
        }
        ls + safe_col as u64
    }

    // ========================================================================
    // Full Live GUI Inspection & Control over IPC (Portable across all OSes!)
    // ========================================================================

    /// Emit a complete, deterministic JSON snapshot of the live editor state so
    /// the CLI and AI agents can inspect everything open and visible in the GUI.
    pub fn status_json(&mut self) -> String {
        let (line0, col) = self.doc.byte_to_line_col(self.caret);
        let sel = self.selection();
        let sel_text = self.selected_text();
        let line_count = self.doc.exact_line_count();
        let path_json = match self.doc.path() {
            Some(p) => json_quote(&p.to_string_lossy()),
            None => "null".to_string(),
        };
        let sb_root_json = match self.sidebar.root() {
            Some(p) => json_quote(&p.to_string_lossy()),
            None => "null".to_string(),
        };
        let sb_sel_json = match self.sidebar.selected() {
            Some(p) => json_quote(&p.to_string_lossy()),
            None => "null".to_string(),
        };
        let sel_json = match (sel, sel_text) {
            (Some((a, b)), Some(txt)) => {
                let preview: String = txt.chars().take(4096).collect();
                format!(
                    "{{\"start\":{a},\"end\":{b},\"bytes\":{},\"text\":{}}}",
                    b - a,
                    json_quote(&preview)
                )
            }
            _ => "null".to_string(),
        };
        let active_match_json = match self.active_match {
            Some(i) => i.to_string(),
            None => "null".to_string(),
        };
        let palette_mode = match self.palette.mode {
            editor_render::PaletteMode::Closed => "closed",
            editor_render::PaletteMode::QuickOpen => "quick_open",
            editor_render::PaletteMode::Commands => "commands",
            editor_render::PaletteMode::ProjectSearch => "project_search",
        };
        let theme_pref = match self.theme_pref {
            ThemePreference::System => "system",
            ThemePreference::Light => "light",
            ThemePreference::Dark => "dark",
        };
        let active_theme = if self.active_theme().is_dark {
            "dark"
        } else {
            "light"
        };
        let rev = self.doc.rev();

        let (ordered_ids, ordered_n) = self.arrangement.ordered();
        let mut panes_json = String::from("[");
        for (idx, &pid) in ordered_ids[..ordered_n].iter().enumerate() {
            if idx > 0 {
                panes_json.push(',');
            }
            let slot = self.arrangement.slot_of(pid).unwrap_or_default();
            let (p_json, fname, dirty) = if pid == self.active_id {
                (path_json.clone(), self.doc.file_name(), self.doc.is_dirty())
            } else if let Some(sec) = self.other_panes.iter().find(|p| p.id == pid) {
                let sp = match sec.doc.path() {
                    Some(p) => json_quote(&p.to_string_lossy()),
                    None => "null".to_string(),
                };
                (sp, sec.doc.file_name(), sec.doc.is_dirty())
            } else {
                ("null".to_string(), "Untitled", false)
            };
            let scale = self.framebuffer.scale.max(1.0);
            let frame_r = self.layout.grid.get(pid).map(|r| r.frame).unwrap_or_default();
            panes_json.push_str(&format!(
                "{{\"index\":{idx},\"col\":{},\"row\":{},\"path\":{},\"file_name\":{},\"dirty\":{},\"width_pt\":{:.0},\"height_pt\":{:.0}}}",
                slot.col,
                slot.row,
                p_json,
                json_quote(fname),
                dirty,
                frame_r.w as f32 / scale,
                frame_r.h as f32 / scale,
            ));
        }
        panes_json.push(']');

        let mut pins_json = String::from("[");
        for (i, &bid) in self.working_set.pinned.iter().enumerate() {
            if i > 0 {
                pins_json.push(',');
            }
            if let Some(m) = self.working_set.get_meta(bid) {
                let p_json = match &m.path {
                    Some(p) => json_quote(&p.to_string_lossy()),
                    None => "null".to_string(),
                };
                pins_json.push_str(&format!(
                    "{{\"slot\":{},\"id\":{bid},\"path\":{},\"file_name\":{},\"dirty\":{}}}",
                    i + 1,
                    p_json,
                    json_quote(&m.file_name),
                    self.is_buffer_dirty(bid)
                ));
            }
        }
        pins_json.push(']');

        let mut buffers_json = String::from("[");
        for (i, bid) in self.working_set.ordered_ids().into_iter().enumerate() {
            if i > 0 {
                buffers_json.push(',');
            }
            if let Some(m) = self.working_set.get_meta(bid) {
                let p_json = match &m.path {
                    Some(p) => json_quote(&p.to_string_lossy()),
                    None => "null".to_string(),
                };
                let pin_json = match self.working_set.pin_slot(bid) {
                    Some(s) => s.to_string(),
                    None => "null".to_string(),
                };
                buffers_json.push_str(&format!(
                    "{{\"id\":{bid},\"path\":{},\"file_name\":{},\"dirty\":{},\"pin_slot\":{},\"preview\":{},\"active\":{}}}",
                    p_json,
                    json_quote(&m.file_name),
                    self.is_buffer_dirty(bid),
                    pin_json,
                    self.working_set.is_preview(bid),
                    bid == self.active_buf_id
                ));
            }
        }
        buffers_json.push(']');

        format!(
            concat!(
                "{{\"running\":true,\"path\":{},\"file_name\":{},\"dirty\":{},",
                "\"split\":{},\"zoomed\":{},\"active_pane\":{},\"split_ratios\":{{\"col\":{:.3},\"rows\":[{:.3},{:.3}]}},\"panes\":{},",
                "\"pins\":{},\"buffers\":{},\"pins_open\":{},",
                "\"bytes\":{},\"line_count\":{},\"eol\":{},\"language\":{},\"language_id\":{},",
                "\"rev\":{{\"dev\":\"{}\",\"ino\":\"{}\",\"size\":\"{}\",\"mtime_ns\":\"{}\",\"ctime_ns\":\"{}\"}},",
                "\"can_undo\":{},\"can_redo\":{},",
                "\"cursor\":{{\"line\":{},\"col\":{},\"byte_offset\":{}}},",
                "\"selection\":{},",
                "\"scroll\":{{\"top_line\":{},\"scroll_x_px\":{:.1}}},",
                "\"sidebar\":{{\"visible\":{},\"side\":{},\"auto_minimized\":{},\"root\":{},\"width_pt\":{:.0},\"selected\":{}}},",
                "\"find\":{{\"visible\":{},\"show_replace\":{},\"query\":{},\"replace\":{},\"case_sensitive\":{},\"matches\":{},\"active_match\":{}}},",
                "\"palette\":{{\"mode\":{},\"query\":{},\"items\":{}}},",
                "\"shortcuts_open\":{},",
                "\"vim\":{{\"enabled\":{},\"mode\":{}}},",
                "\"confirm_modal_visible\":{},",
                "\"view\":{{\"word_wrap\":{},\"default_word_wrap\":{},\"word_wrap_by_ext\":{},\"font_size_pt\":{:.1},\"theme_preference\":{},\"active_theme\":{},\"syntax_style\":{},\"syntax_ext_map\":{},\"max_open_tabs\":{}}}}}"
            ),
            path_json,
            json_quote(self.doc.file_name()),
            self.doc.is_dirty(),
            self.is_split(),
            self.zoomed,
            self.active_pane_index(),
            self.arrangement.col_ratio,
            self.arrangement.row_ratio[0],
            self.arrangement.row_ratio[1],
            panes_json,
            pins_json,
            buffers_json,
            self.pins_overlay.visible,
            self.doc.len_bytes(),
            line_count,
            json_quote(self.doc.eol().as_str()),
            json_quote(self.doc.language().display_name()),
            json_quote(self.doc.language().id()),
            rev.dev,
            rev.ino,
            rev.size,
            rev.mtime_ns,
            rev.ctime_ns,
            self.doc.can_undo(),
            self.doc.can_redo(),
            line0 + 1,
            col,
            self.caret,
            sel_json,
            self.viewport.scroll_top_line + 1,
            self.viewport.scroll_x_px,
            self.sidebar.is_visible(),
            json_quote(self.sidebar.side().as_str()),
            self.sidebar_auto_minimized,
            sb_root_json,
            self.sidebar.width_pt(),
            sb_sel_json,
            self.find_bar.visible,
            self.find_bar.show_replace,
            json_quote(&self.find_bar.find_input.text),
            json_quote(&self.find_bar.replace_input.text),
            self.find_bar.case_sensitive,
            self.search_matches.len(),
            active_match_json,
            json_quote(palette_mode),
            json_quote(&self.palette.input.text),
            self.palette.items.len(),
            self.shortcuts.visible,
            self.vim.enabled,
            json_quote(self.vim.mode.label()),
            self.confirm_modal.visible,
            self.viewport.word_wrap,
            self.default_word_wrap,
            wrap_by_ext_json(&self.wrap_by_ext),
            self.viewport.font_size_pt,
            json_quote(theme_pref),
            json_quote(active_theme),
            json_quote(self.syntax_theme.preset.as_str()),
            str_map_json(&self.syntax_ext_map),
            self.max_open_tabs,
        )
    }

    fn resolve_line_col_offset(&mut self, line_1based: usize, col_bytes: usize) -> u64 {
        let target = line_1based.saturating_sub(1);
        self.doc.tree_mut().ensure_indexed_for_line(target + 16);
        let max_line = self.doc.editable_line_count().saturating_sub(1);
        let clamped = target.min(max_line);
        let (start, content_end, _) = self.doc.line_byte_range(clamped).unwrap_or((0, 0, 0));
        let raw_off = start + (col_bytes as u64).min(content_end - start);
        Self::snap_doc_offset(&mut self.doc, raw_off)
    }

    /// Execute any CLI/agent IPC command directly against this live `EditorApp`.
    /// Returns `(reply, should_activate_window, should_quit_immediately)`.
    pub fn execute_ipc(
        &mut self,
        cmd: &editor_platform::ipc::IpcCommand,
        rasterizer: &mut dyn GlyphRasterizer,
        host: &mut dyn PlatformHost,
    ) -> (editor_platform::ipc::IpcReply, bool, bool) {
        use editor_platform::ipc::{IpcCommand, IpcReply};
        match cmd {
            IpcCommand::Status => (IpcReply::Json(self.status_json()), false, false),
            IpcCommand::Open(path) => {
                self.handle_event(
                    InputEvent::OpenPath(path.clone()),
                    rasterizer,
                    host,
                );
                (IpcReply::Json(self.status_json()), true, false)
            }
            IpcCommand::OpenFolder(dir) => {
                self.open_folder(dir, host);
                (IpcReply::Json(self.status_json()), true, false)
            }
            IpcCommand::Goto {
                line_1based,
                col_bytes,
            } => {
                let off = self.resolve_line_col_offset(*line_1based, *col_bytes);
                self.caret = off;
                self.anchor = off;
                self.extra_cursors.clear();
                self.preferred_x_px = None;
                self.ensure_active_caret_visible(rasterizer);
                self.mark_dirty();
                host.request_redraw();
                (IpcReply::Json(self.status_json()), false, false)
            }
            IpcCommand::Select {
                start_line,
                start_col,
                end_line,
                end_col,
            } => {
                let a = self.resolve_line_col_offset(*start_line, *start_col);
                let b = self.resolve_line_col_offset(*end_line, *end_col);
                self.anchor = a;
                self.caret = b;
                self.extra_cursors.clear();
                self.ensure_active_caret_visible(rasterizer);
                self.mark_dirty();
                host.request_redraw();
                (IpcReply::Json(self.status_json()), false, false)
            }
            IpcCommand::Insert { text } => {
                self.extra_cursors.clear();
                let (start, removed) = self
                    .selection()
                    .map(|(a, b)| (a, b - a))
                    .unwrap_or((self.caret, 0));
                match self.doc.edit(start, removed, text, self.now_ms, false) {
                    Ok(pos) => {
                        self.caret = pos;
                        self.anchor = pos;
                        self.after_document_mutated(rasterizer, host);
                        (IpcReply::Json(self.status_json()), false, false)
                    }
                    Err(e) => (IpcReply::Error(e.to_string()), false, false),
                }
            }
            IpcCommand::Find {
                query,
                replace,
                case_sensitive,
                replace_all,
                close,
            } => {
                if *close {
                    self.find_bar.close();
                    self.search_matches.clear();
                    self.active_match = None;
                    self.recompute_layout();
                    self.mark_dirty();
                    host.request_redraw();
                    return (IpcReply::Json(self.status_json()), false, false);
                }
                self.goto_line.close();
                self.palette.close();
                self.find_bar.open(replace.is_some(), Some(query));
                self.find_bar.find_input.set_text(query.clone());
                self.find_bar.case_sensitive = *case_sensitive;
                if let Some(rep) = replace {
                    self.find_bar.replace_input.set_text(rep.clone());
                }
                self.recompute_layout();
                self.refresh_search();
                if *replace_all && replace.is_some() {
                    self.replace_all_matches(rasterizer, host);
                } else if let Some(idx) = self.active_match {
                    self.select_match(idx, rasterizer);
                }
                self.mark_dirty();
                host.request_redraw();
                (IpcReply::Json(self.status_json()), false, false)
            }
            IpcCommand::Save { as_path } => {
                let is_save_as = as_path.is_some();
                let res = match as_path {
                    Some(dst) => self.doc.save_as(self.fs.as_ref(), dst, None, false),
                    None => self.doc.save(self.fs.as_ref(), None, false),
                };
                match res {
                    Ok(rep) => {
                        if is_save_as {
                            self.apply_language_override_to_active();
                            self.sync_wrap_for_panes();
                            self.working_set.set_undo_sig(self.active_buf_id, (0, false, 0));
                            self.working_set.graduate_preview(self.active_buf_id);
                        }
                        self.sync_clean_sibling_panes_for_active_path();
                        self.sync_active_buffer_meta();
                        let _ = self.sync_backups_now();
                        if is_save_as {
                            self.save_session_if_changed();
                        }
                        self.gc_undo_now();
                        self.sync_title(host);
                        self.sidebar.refresh(self.fs.as_ref());
                        self.refresh_git_workspace(host, true);
                        if is_save_as {
                            self.refresh_git_head_for_active_doc();
                        }
                        self.set_notice(format!("Saved ({})", rep.method.as_str()), false);
                        host.request_redraw();
                        (IpcReply::Json(self.status_json()), false, false)
                    }
                    Err(e) => (IpcReply::Error(e.to_string()), false, false),
                }
            }
            IpcCommand::Split { path } => {
                self.split_pane_with(path.as_deref(), host);
                (IpcReply::Json(self.status_json()), true, false)
            }
            IpcCommand::Unsplit => {
                self.close_split(host);
                (IpcReply::Json(self.status_json()), false, false)
            }
            IpcCommand::FocusPane(idx) => {
                self.focus_pane(*idx, host);
                (IpcReply::Json(self.status_json()), false, false)
            }
            IpcCommand::Action(name) => {
                let mut activate = false;
                match name.as_str() {
                    "new" => self.handle_command(AppCommand::NewFile, rasterizer, host),
                    "new-tab" => self.handle_command(AppCommand::NewTab, rasterizer, host),
                    "close-tab" => self.handle_command(AppCommand::CloseTab, rasterizer, host),
                    "close-window" => {
                        self.handle_command(AppCommand::CloseWindow, rasterizer, host)
                    }
                    "pin" | "pin-file" | "toggle-pin" => {
                        self.handle_command(AppCommand::TogglePin, rasterizer, host)
                    }
                    "unpin" => {
                        let id = self.active_buf_id;
                        if self.working_set.is_pinned(id) {
                            self.toggle_pin_buffer(id, host);
                        }
                    }
                    "pinned-files" | "pins" => {
                        activate = true;
                        self.handle_command(AppCommand::ShowPins, rasterizer, host);
                    }
                    "next-tab" => self.handle_command(AppCommand::NextTab, rasterizer, host),
                    "prev-tab" => self.handle_command(AppCommand::PrevTab, rasterizer, host),
                    "last-buffer" => {
                        self.handle_command(AppCommand::ToggleLastBuffer, rasterizer, host)
                    }
                    "zoom" | "zoom-pane" | "toggle-zoom" => {
                        self.handle_command(AppCommand::ToggleZoomPane, rasterizer, host)
                    }
                    "only-pane" => {
                        self.handle_command(AppCommand::OnlyActivePane, rasterizer, host)
                    }
                    "jump-pin-1" => self.handle_command(AppCommand::JumpPin(1), rasterizer, host),
                    "jump-pin-2" => self.handle_command(AppCommand::JumpPin(2), rasterizer, host),
                    "jump-pin-3" => self.handle_command(AppCommand::JumpPin(3), rasterizer, host),
                    "jump-pin-4" => self.handle_command(AppCommand::JumpPin(4), rasterizer, host),
                    "jump-pin-5" => self.handle_command(AppCommand::JumpPin(5), rasterizer, host),
                    "jump-pin-6" => self.handle_command(AppCommand::JumpPin(6), rasterizer, host),
                    "jump-pin-7" => self.handle_command(AppCommand::JumpPin(7), rasterizer, host),
                    "jump-pin-8" => self.handle_command(AppCommand::JumpPin(8), rasterizer, host),
                    "jump-pin-9" => self.handle_command(AppCommand::JumpPin(9), rasterizer, host),
                    "reload" => {
                        self.handle_command(AppCommand::Reload, rasterizer, host)
                    }
                    "save" => self.handle_command(AppCommand::Save, rasterizer, host),
                    "undo" => self.handle_command(AppCommand::Undo, rasterizer, host),
                    "redo" => self.handle_command(AppCommand::Redo, rasterizer, host),
                    "cut" => self.handle_command(AppCommand::Cut, rasterizer, host),
                    "copy" => self.handle_command(AppCommand::Copy, rasterizer, host),
                    "paste" => self.handle_command(AppCommand::Paste, rasterizer, host),
                    "select-all" => {
                        self.handle_command(AppCommand::SelectAll, rasterizer, host)
                    }
                    "select-next-occurrence" => self.handle_command(
                        AppCommand::SelectNextOccurrence,
                        rasterizer,
                        host,
                    ),
                    "find" => {
                        activate = true;
                        self.handle_command(AppCommand::Find, rasterizer, host);
                    }
                    "replace" => {
                        activate = true;
                        self.handle_command(AppCommand::Replace, rasterizer, host);
                    }
                    "goto-line" => {
                        activate = true;
                        self.handle_command(AppCommand::GoToLine, rasterizer, host);
                    }
                    "quick-open" => {
                        activate = true;
                        self.handle_command(AppCommand::QuickOpen, rasterizer, host);
                    }
                    "command-palette" => {
                        activate = true;
                        self.handle_command(AppCommand::CommandPalette, rasterizer, host);
                    }
                    "project-search" => {
                        activate = true;
                        self.handle_command(AppCommand::ProjectSearch, rasterizer, host);
                    }
                    "toggle-wrap" => {
                        self.handle_command(AppCommand::ToggleWrap, rasterizer, host)
                    }
                    "toggle-auto-pairs" => {
                        self.auto_pairs = !self.auto_pairs;
                        self.save_preferences(host);
                        self.set_notice(
                            if self.auto_pairs {
                                "Auto-pairs enabled"
                            } else {
                                "Auto-pairs disabled"
                            },
                            false,
                        );
                        self.mark_dirty();
                        host.request_redraw();
                    }
                    "toggle-sidebar" => {
                        self.handle_command(AppCommand::ToggleSidebar, rasterizer, host)
                    }
                    "focus-sidebar" => {
                        self.handle_command(AppCommand::FocusSidebar, rasterizer, host)
                    }
                    "toggle-sidebar-side" => self.handle_command(
                        AppCommand::ToggleSidebarSide,
                        rasterizer,
                        host,
                    ),
                    "sidebar-left" => self.set_sidebar_side(SidebarSide::Left, host),
                    "sidebar-right" => self.set_sidebar_side(SidebarSide::Right, host),
                    "sidebar-show" => self.set_sidebar_visible_user(true, host),
                    "sidebar-hide" => self.set_sidebar_visible_user(false, host),
                    "sidebar-new-file" => {
                        self.execute_sidebar_context_action(
                            SidebarContextAction::NewFile,
                            host,
                        );
                    }
                    "sidebar-new-folder" => {
                        self.execute_sidebar_context_action(
                            SidebarContextAction::NewFolder,
                            host,
                        );
                    }
                    "copy-path" => {
                        if let Some(p) = self.doc.path().map(Path::to_path_buf) {
                            self.copy_path_to_clipboard(&p, false, host);
                        } else {
                            self.set_notice("Save file first", true);
                        }
                        self.mark_dirty();
                        host.request_redraw();
                    }
                    "copy-relative-path" => {
                        if let Some(p) = self.doc.path().map(Path::to_path_buf) {
                            self.copy_path_to_clipboard(&p, true, host);
                        } else {
                            self.set_notice("Save file first", true);
                        }
                        self.mark_dirty();
                        host.request_redraw();
                    }
                    "reveal-in-file-manager" => {
                        let target = self
                            .doc
                            .path()
                            .map(Path::to_path_buf)
                            .or_else(|| self.sidebar.root().map(Path::to_path_buf));
                        if let Some(p) = target {
                            self.reveal_path_in_file_manager(&p, host);
                        } else {
                            self.set_notice("Save file or open a folder first", true);
                        }
                        self.mark_dirty();
                        host.request_redraw();
                    }
                    "sidebar-reveal" => {
                        self.execute_sidebar_context_action(
                            SidebarContextAction::RevealInFileManager,
                            host,
                        );
                    }
                    "sidebar-copy-path" => {
                        self.execute_sidebar_context_action(
                            SidebarContextAction::CopyPath,
                            host,
                        );
                    }
                    "sidebar-copy-relative-path" => {
                        self.execute_sidebar_context_action(
                            SidebarContextAction::CopyRelativePath,
                            host,
                        );
                    }
                    "sidebar-rename" => {
                        self.execute_sidebar_context_action(
                            SidebarContextAction::Rename,
                            host,
                        );
                    }
                    "sidebar-delete" => {
                        self.execute_sidebar_context_action(
                            SidebarContextAction::Delete,
                            host,
                        );
                    }
                    "sidebar-undo" => {
                        self.undo_sidebar_fs_op(host);
                    }
                    "sidebar-redo" => {
                        self.redo_sidebar_fs_op(host);
                    }
                    act if act.starts_with("sidebar-move:") => {
                        let spec = &act["sidebar-move:".len()..];
                        if let Some((src_s, dst_s)) = spec.split_once('|') {
                            let src = PathBuf::from(src_s.trim());
                            let dst_dir = PathBuf::from(dst_s.trim());
                            let is_dir = self.fs.stat(&src).map(|s| s.is_dir).unwrap_or(false);
                            self.request_move_entry(&src, &dst_dir, is_dir, host);
                        }
                    }
                    "zoom-in" => {
                        self.handle_command(AppCommand::ZoomIn, rasterizer, host)
                    }
                    "zoom-out" => {
                        self.handle_command(AppCommand::ZoomOut, rasterizer, host)
                    }
                    "zoom-reset" => {
                        self.handle_command(AppCommand::ZoomReset, rasterizer, host)
                    }
                    "theme-system" => self.handle_command(
                        AppCommand::SetTheme(ThemePreference::System),
                        rasterizer,
                        host,
                    ),
                    "theme-light" => self.handle_command(
                        AppCommand::SetTheme(ThemePreference::Light),
                        rasterizer,
                        host,
                    ),
                    "theme-dark" => self.handle_command(
                        AppCommand::SetTheme(ThemePreference::Dark),
                        rasterizer,
                        host,
                    ),
                    "duplicate-line" => self.duplicate_current_line(rasterizer, host),
                    "delete-line" => self.delete_current_line(rasterizer, host),
                    "toggle-comment" => self.toggle_line_comment(rasterizer, host),
                    "shortcuts" => {
                        activate = true;
                        self.handle_command(AppCommand::ShowShortcuts, rasterizer, host);
                    }
                    "toggle-vim" => {
                        self.handle_command(AppCommand::ToggleVimMode, rasterizer, host);
                    }
                    "toggle-view-mode" => {
                        self.handle_command(AppCommand::ToggleViewMode, rasterizer, host);
                    }
                    "vim-on" => {
                        self.vim.set_enabled(true);
                        self.save_preferences(host);
                        self.mark_dirty();
                        host.request_redraw();
                    }
                    "vim-off" => {
                        self.vim.set_enabled(false);
                        self.save_preferences(host);
                        self.mark_dirty();
                        host.request_redraw();
                    }
                    "split" | "split-right" => {
                        self.handle_command(AppCommand::SplitPane, rasterizer, host)
                    }
                    "split-down" => {
                        self.handle_command(AppCommand::SplitPaneDown, rasterizer, host)
                    }
                    "unsplit" | "close-pane" => {
                        self.handle_command(AppCommand::CloseSplit, rasterizer, host)
                    }
                    "swap-panes" => self.handle_command(AppCommand::SwapPanes, rasterizer, host),
                    "focus-left" => self.handle_command(AppCommand::FocusLeftPane, rasterizer, host),
                    "focus-right" => self.handle_command(AppCommand::FocusRightPane, rasterizer, host),
                    "focus-up" => self.handle_command(AppCommand::FocusUpPane, rasterizer, host),
                    "focus-down" => self.handle_command(AppCommand::FocusDownPane, rasterizer, host),
                    "focus-next" => self.handle_command(AppCommand::FocusNextPane, rasterizer, host),
                    "find-next" => self.handle_command(AppCommand::FindNext, rasterizer, host),
                    "find-prev" => self.handle_command(AppCommand::FindPrev, rasterizer, host),
                    "move-line-up" => self.handle_command(AppCommand::MoveLineUp, rasterizer, host),
                    "move-line-down" => self.handle_command(AppCommand::MoveLineDown, rasterizer, host),
                    "open-dialog" => self.handle_command(AppCommand::OpenFile, rasterizer, host),
                    "open-folder" => self.handle_command(AppCommand::OpenFolder, rasterizer, host),
                    "save-as" => self.handle_command(AppCommand::SaveAs, rasterizer, host),
                    "check-updates" => {
                        self.handle_command(AppCommand::CheckForUpdates, rasterizer, host)
                    }
                    "toggle-auto-updates" => {
                        self.auto_check_updates = !self.auto_check_updates;
                        self.save_preferences(host);
                        self.set_notice(
                            if self.auto_check_updates {
                                "Automatic update checks enabled"
                            } else {
                                "Automatic update checks disabled"
                            },
                            false,
                        );
                        self.mark_dirty();
                        host.request_redraw();
                    }
                    "quit" => self.handle_command(AppCommand::Quit, rasterizer, host),
                    "focus" => activate = true,
                    other if other.starts_with("pin:") => {
                        let p = PathBuf::from(&other["pin:".len()..]);
                        match self.open_file_with_mode(&p, OpenMode::Keep, host) {
                            Ok(id) => {
                                if !self.working_set.is_pinned(id) {
                                    self.toggle_pin_buffer(id, host);
                                }
                            }
                            Err(e) => return (IpcReply::Error(e), false, false),
                        }
                    }
                    other if other.starts_with("unpin:") => {
                        let arg = &other["unpin:".len()..];
                        if let Ok(slot) = arg.parse::<usize>() {
                            if slot >= 1 && slot <= self.working_set.pinned.len() {
                                let id = self.working_set.pinned[slot - 1];
                                self.toggle_pin_buffer(id, host);
                            } else {
                                return (
                                    IpcReply::Error(format!("no pinned file in slot {slot}")),
                                    false,
                                    false,
                                );
                            }
                        } else {
                            let canonical = self
                                .fs
                                .canonicalize(Path::new(arg))
                                .unwrap_or_else(|_| PathBuf::from(arg));
                            if let Some(id) = self.working_set.find_by_path(&canonical) {
                                if self.working_set.is_pinned(id) {
                                    self.toggle_pin_buffer(id, host);
                                }
                            } else {
                                return (
                                    IpcReply::Error(format!("file not pinned: {arg}")),
                                    false,
                                    false,
                                );
                            }
                        }
                    }
                    other if other.starts_with("jump-pin:") => {
                        let arg = &other["jump-pin:".len()..];
                        match arg.parse::<u8>() {
                            Ok(slot @ 1..=9) => {
                                self.jump_to_pin(slot, host);
                            }
                            _ => {
                                return (
                                    IpcReply::Error(format!("pin slot must be 1..9, got `{arg}`")),
                                    false,
                                    false,
                                );
                            }
                        }
                    }
                    other if other.starts_with("split-down:") => {
                        let p = PathBuf::from(&other["split-down:".len()..]);
                        self.split_pane_down(Some(&p), host);
                        activate = true;
                    }
                    other if other.starts_with("drop:") => {
                        // drop:<target_idx>:<zone>:<path>
                        let rest = &other["drop:".len()..];
                        let mut parts = rest.splitn(3, ':');
                        let (Some(t_str), Some(z_str), Some(p_str)) =
                            (parts.next(), parts.next(), parts.next())
                        else {
                            return (
                                IpcReply::Error("usage: drop:<pane_idx>:<zone>:<path>".to_string()),
                                false,
                                false,
                            );
                        };
                        let Ok(target_idx) = t_str.parse::<usize>() else {
                            return (
                                IpcReply::Error(format!("invalid pane index `{t_str}`")),
                                false,
                                false,
                            );
                        };
                        let Some(zone) = DropZone::parse(z_str) else {
                            return (
                                IpcReply::Error(format!(
                                    "invalid drop zone `{z_str}` (use center|left|right|top|bottom)"
                                )),
                                false,
                                false,
                            );
                        };
                        let Some(plan) = self.plan_drop_on(target_idx, zone, None) else {
                            return (
                                IpcReply::Error(format!("pane index {target_idx} out of range")),
                                false,
                                false,
                            );
                        };
                        self.apply_drop(DragPayload::File(PathBuf::from(p_str)), plan, host);
                        activate = true;
                    }
                    other if other.starts_with("move-pane:") => {
                        // move-pane:<src_idx>:<target_idx>:<zone>
                        let rest = &other["move-pane:".len()..];
                        let mut parts = rest.splitn(3, ':');
                        let (Some(s_str), Some(t_str), Some(z_str)) =
                            (parts.next(), parts.next(), parts.next())
                        else {
                            return (
                                IpcReply::Error(
                                    "usage: move-pane:<src_idx>:<target_idx>:<zone>".to_string(),
                                ),
                                false,
                                false,
                            );
                        };
                        let (Ok(src_idx), Ok(target_idx)) =
                            (s_str.parse::<usize>(), t_str.parse::<usize>())
                        else {
                            return (
                                IpcReply::Error("invalid pane index".to_string()),
                                false,
                                false,
                            );
                        };
                        let Some(zone) = DropZone::parse(z_str) else {
                            return (
                                IpcReply::Error(format!(
                                    "invalid drop zone `{z_str}` (use center|left|right|top|bottom)"
                                )),
                                false,
                                false,
                            );
                        };
                        let Some(src_id) = self.arrangement.id_at_index(src_idx) else {
                            return (
                                IpcReply::Error(format!("source pane {src_idx} out of range")),
                                false,
                                false,
                            );
                        };
                        let Some(plan) = self.plan_drop_on(target_idx, zone, Some(src_id)) else {
                            return (
                                IpcReply::Error("illegal pane move".to_string()),
                                false,
                                false,
                            );
                        };
                        self.apply_drop(DragPayload::Pane(src_id), plan, host);
                    }
                    "toggle-syntax-style" => {
                        self.handle_command(
                            AppCommand::ToggleSyntaxStyle,
                            rasterizer,
                            host,
                        );
                    }
                    "syntax-list" => {
                        return (IpcReply::Json(Self::languages_json()), false, false);
                    }
                    "syntax-theme" => {
                        return (IpcReply::Json(self.syntax_theme_json()), false, false);
                    }
                    other if other.starts_with("syntax-set:") => {
                        let lang_id = &other["syntax-set:".len()..];
                        if let Err(e) = self.set_active_language(lang_id, host) {
                            return (IpcReply::Error(e), false, false);
                        }
                    }
                    other if other.starts_with("syntax-style:") || other.starts_with("syntax-theme-preset:") => {
                        let val = other
                            .strip_prefix("syntax-style:")
                            .or_else(|| other.strip_prefix("syntax-theme-preset:"))
                            .unwrap_or("");
                        match SyntaxThemePreset::parse(val) {
                            Some(style) => self.set_syntax_style(style, host),
                            None => {
                                return (
                                    IpcReply::Error(format!(
                                        "invalid syntax preset `{val}` (use editorial|monochrome|studio|warm)"
                                    )),
                                    false,
                                    false,
                                );
                            }
                        }
                        return (IpcReply::Json(self.syntax_theme_json()), false, false);
                    }
                    other if other.starts_with("syntax-theme-json:") => {
                        let json = &other["syntax-theme-json:".len()..];
                        if let Err(e) = self.apply_syntax_theme_json(json, host) {
                            return (IpcReply::Error(e), false, false);
                        }
                        return (IpcReply::Json(self.syntax_theme_json()), false, false);
                    }
                    other if other.starts_with("syntax-color:") => {
                        // syntax-color:<mode>:<token>:<color_or_reset>:<style_or_keep>
                        let rest = &other["syntax-color:".len()..];
                        let parts: Vec<&str> = rest.splitn(4, ':').collect();
                        if parts.len() < 3 {
                            return (
                                IpcReply::Error(
                                    "usage: syntax-color:<mode>:<token>:<#RRGGBB|reset>[:<normal|bold|italic|keep>]"
                                        .to_string(),
                                ),
                                false,
                                false,
                            );
                        }
                        let style_spec = parts.get(3).copied().unwrap_or("keep");
                        if let Err(e) =
                            self.set_syntax_token_override(parts[0], parts[1], parts[2], style_spec, host)
                        {
                            return (IpcReply::Error(e), false, false);
                        }
                        return (IpcReply::Json(self.syntax_theme_json()), false, false);
                    }
                    other if other.starts_with("syntax-reset:") => {
                        let mode = &other["syntax-reset:".len()..];
                        if let Err(e) = self.reset_syntax_overrides(mode, host) {
                            return (IpcReply::Error(e), false, false);
                        }
                        return (IpcReply::Json(self.syntax_theme_json()), false, false);
                    }
                    other if other.starts_with("syntax-map:") => {
                        let spec = &other["syntax-map:".len()..];
                        if let Some((ext, val)) = spec.split_once('=') {
                            let val_trim = val.trim();
                            let lang_opt = match val_trim.to_ascii_lowercase().as_str() {
                                "default" | "reset" | "none" | "" => None,
                                _ => Some(val_trim),
                            };
                            if let Err(e) = self.set_syntax_ext_map(ext, lang_opt, host) {
                                return (IpcReply::Error(e), false, false);
                            }
                        } else {
                            return (
                                IpcReply::Error(
                                    "usage: syntax-map:<ext>=<language_id|default>".to_string(),
                                ),
                                false,
                                false,
                            );
                        }
                    }
                    other if other.starts_with("sidebar-width:") => {
                        let raw = other["sidebar-width:".len()..].trim();
                        if raw.eq_ignore_ascii_case("reset") || raw.eq_ignore_ascii_case("default")
                        {
                            self.set_sidebar_width_pt(
                                editor_render::sidebar::SIDEBAR_DEFAULT_WIDTH_PT,
                                host,
                            );
                        } else if let Ok(w) = raw.parse::<f32>() {
                            if !w.is_finite() {
                                return (
                                    IpcReply::Error(format!(
                                        "invalid sidebar width `{raw}` (use 160..480 or `reset`)"
                                    )),
                                    false,
                                    false,
                                );
                            }
                            self.set_sidebar_width_pt(w, host);
                        } else {
                            return (
                                IpcReply::Error(format!(
                                    "invalid sidebar width `{raw}` (use 160..480 or `reset`)"
                                )),
                                false,
                                false,
                            );
                        }
                    }
                    other if other.starts_with("pane-ratio:") => {
                        let spec = other["pane-ratio:".len()..].trim();
                        if spec.eq_ignore_ascii_case("reset") {
                            self.reset_pane_ratios(host);
                        } else if let Some((target, val)) = spec.split_once('=') {
                            let parse_ratio = |s: &str| -> Result<f32, String> {
                                let t = s.trim();
                                if t.eq_ignore_ascii_case("reset") {
                                    return Ok(0.5);
                                }
                                if let Some(pct) = t.strip_suffix('%') {
                                    let v = pct.trim().parse::<f32>().map_err(|_| {
                                        format!("invalid ratio `{s}` (use 0.15..0.85, 15%..85%, or reset)")
                                    })?;
                                    if !v.is_finite() {
                                        return Err(format!(
                                            "invalid ratio `{s}` (use 0.15..0.85, 15%..85%, or reset)"
                                        ));
                                    }
                                    Ok(v / 100.0)
                                } else {
                                    let v = t.parse::<f32>().map_err(|_| {
                                        format!("invalid ratio `{s}` (use 0.15..0.85, 15%..85%, or reset)")
                                    })?;
                                    if !v.is_finite() {
                                        return Err(format!(
                                            "invalid ratio `{s}` (use 0.15..0.85, 15%..85%, or reset)"
                                        ));
                                    }
                                    Ok(if v > 1.0 { v / 100.0 } else { v })
                                }
                            };
                            match parse_ratio(val) {
                                Ok(r) => match target.trim().to_ascii_lowercase().as_str() {
                                    "col" | "cols" | "horizontal" | "h" => {
                                        self.set_pane_col_ratio(r, host);
                                    }
                                    "row" | "rows" | "row:0" | "rows:0" | "left" => {
                                        self.set_pane_row_ratio(0, r, host);
                                    }
                                    "row:1" | "rows:1" | "right" => {
                                        self.set_pane_row_ratio(1, r, host);
                                    }
                                    "rows:all" | "vertical" | "v" => {
                                        self.arrangement.set_row_ratio(0, r);
                                        self.set_pane_row_ratio(1, r, host);
                                    }
                                    other_t => {
                                        return (
                                            IpcReply::Error(format!(
                                                "unknown pane-ratio target `{other_t}` (use cols|rows:0|rows:1|rows:all|reset)"
                                            )),
                                            false,
                                            false,
                                        );
                                    }
                                },
                                Err(e) => return (IpcReply::Error(e), false, false),
                            }
                        } else {
                            return (
                                IpcReply::Error(
                                    "usage: pane-ratio:<cols=R|rows:0=R|rows:1=R|reset>".to_string(),
                                ),
                                false,
                                false,
                            );
                        }
                    }
                    other if other.starts_with("max-tabs:") => {
                        let raw = &other["max-tabs:".len()..];
                        match raw.trim().parse::<usize>() {
                            Ok(n) => self.set_max_open_tabs(n, host),
                            Err(_) => {
                                return (
                                    IpcReply::Error(format!(
                                        "invalid max-tabs value `{raw}` (use integer >= 0; 0 = unlimited)"
                                    )),
                                    false,
                                    false,
                                );
                            }
                        }
                    }
                    other if other.starts_with("wrap-ext:") => {
                        let spec = &other["wrap-ext:".len()..];
                        if let Some((ext, val)) = spec.split_once('=') {
                            let mode = match val.trim().to_ascii_lowercase().as_str() {
                                "1" | "on" | "true" => Some(Some(true)),
                                "0" | "off" | "false" => Some(Some(false)),
                                "default" | "reset" | "none" => Some(None),
                                _ => None,
                            };
                            if let Some(m) = mode {
                                self.set_word_wrap_for_ext(ext, m, host);
                            } else {
                                return (
                                    IpcReply::Error(format!(
                                        "invalid wrap value `{val}` (use on|off|default)"
                                    )),
                                    false,
                                    false,
                                );
                            }
                        } else {
                            return (
                                IpcReply::Error(
                                    "usage: wrap-ext:<ext>=<on|off|default>".to_string(),
                                ),
                                false,
                                false,
                            );
                        }
                    }
                    other => {
                        return (
                            IpcReply::Error(format!("unknown action: {other}")),
                            false,
                            false,
                        );
                    }
                }
                (IpcReply::Json(self.status_json()), activate, false)
            }
            IpcCommand::Quit { force } => {
                if *force || !self.any_buffer_dirty() {
                    let _ = self.sync_backups_now();
                    self.save_session(host);
                    self.gc_undo_now();
                    (IpcReply::Quitting, false, true)
                } else if matches!(
                    self.sync_backups_now(),
                    Ok(BackupSyncOutcome::AllBackedUp)
                ) {
                    self.save_session(host);
                    self.gc_undo_now();
                    (IpcReply::Quitting, false, true)
                } else {
                    self.handle_command(AppCommand::Quit, rasterizer, host);
                    (IpcReply::Prompting, true, false)
                }
            }
        }
    }
}

const DRAG_THRESHOLD_PT: f32 = 4.0;
const DRAG_CHIP_FONT_PT: f32 = 11.5;
const DRAG_CHIP_H_PT: f32 = 26.0;
const DRAG_CHIP_PAD_PT: f32 = 10.0;
const DRAG_CHIP_GAP_PT: f32 = 8.0;

/// Draw a quiet Build Useful split divider hairline + centered tactile grab handle pill.
fn draw_pane_divider(painter: &mut Painter, d: Divider, active: bool, theme: &Theme) {
    let scale = painter.scale();
    let hair = (1.0 * scale).round().max(1.0) as i32;
    let line_col = if active {
        theme.border_control
    } else {
        theme.border_subtle
    };
    let grip_col = if active {
        theme.text_muted
    } else {
        theme.border_control.with_alpha(130)
    };
    match d.axis {
        DividerAxis::Columns => {
            let lw = if active { (2.0 * scale).round().max(2.0) as i32 } else { hair };
            let lx = d.rect.x - (lw - d.rect.w) / 2;
            painter.fill_rect(PixelRect::new(lx, d.rect.y, lw, d.rect.h), line_col);
            if d.rect.h > (48.0 * scale) as i32 {
                let gw = if active {
                    (4.0 * scale).round().max(3.0) as i32
                } else {
                    (3.0 * scale).round().max(2.0) as i32
                };
                let gh = if active {
                    (32.0 * scale).round() as i32
                } else {
                    (24.0 * scale).round() as i32
                };
                let gx = d.rect.x + d.rect.w / 2 - gw / 2;
                let gy = d.rect.y + (d.rect.h - gh) / 2;
                painter.fill_rounded_rect(PixelRect::new(gx, gy, gw, gh), gw as f32 * 0.5, grip_col);
            }
        }
        DividerAxis::Rows(_) => {
            let lh = if active { (2.0 * scale).round().max(2.0) as i32 } else { hair };
            let ly = d.rect.y - (lh - d.rect.h) / 2;
            painter.fill_rect(PixelRect::new(d.rect.x, ly, d.rect.w, lh), line_col);
            if d.rect.w > (48.0 * scale) as i32 {
                let gw = if active {
                    (32.0 * scale).round() as i32
                } else {
                    (24.0 * scale).round() as i32
                };
                let gh = if active {
                    (4.0 * scale).round().max(3.0) as i32
                } else {
                    (3.0 * scale).round().max(2.0) as i32
                };
                let gx = d.rect.x + (d.rect.w - gw) / 2;
                let gy = d.rect.y + d.rect.h / 2 - gh / 2;
                painter.fill_rounded_rect(PixelRect::new(gx, gy, gw, gh), gh as f32 * 0.5, grip_col);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_drag_overlay(
    painter: &mut Painter,
    preview: Option<PixelRect>,
    chip: PixelRect,
    name: &str,
    action: &str,
    theme: &Theme,
    atlas: &mut GlyphAtlas,
    rasterizer: &mut dyn GlyphRasterizer,
) {
    let scale = painter.scale();
    let hairline = (1.0 * scale).round().max(1.0) as i32;
    let clip = painter.current_clip();

    if let Some(p) = preview {
        let inset = (6.0 * scale).round() as i32;
        let box_rect = PixelRect::new(
            p.x + inset,
            p.y + inset,
            (p.w - 2 * inset).max(0),
            (p.h - 2 * inset).max(0),
        );
        if !box_rect.is_empty() && !box_rect.intersect(clip).is_empty() {
            let radius = 6.0 * scale;
            let fill = theme.selection.with_alpha(if theme.is_dark { 145 } else { 155 });
            painter.fill_rounded_rect(box_rect, radius, fill);
            painter.stroke_rounded_rect(
                box_rect,
                radius,
                hairline as f32,
                theme.border_control,
            );
        }
    }

    if !chip.is_empty() && !chip.intersect(clip).is_empty() {
        let radius = 6.0 * scale;
        painter.fill_rounded_rect(chip, radius, theme.page.with_alpha(242));
        painter.stroke_rounded_rect(chip, radius, hairline as f32, theme.border_control);

        let fs = DRAG_CHIP_FONT_PT * scale;
        let m_bold = atlas.metrics(rasterizer, FontStyle::UiBold, fs);
        let baseline = chip.y as f32 + (chip.h as f32 + m_bold.ascent - m_bold.descent) * 0.5;
        let x0 = chip.x as f32 + DRAG_CHIP_PAD_PT * scale;
        let pen_after_name = painter.draw_text_ui(
            x0,
            baseline,
            name,
            FontStyle::UiBold,
            fs,
            theme.text,
            atlas,
            rasterizer,
        );
        painter.draw_text_ui(
            pen_after_name + DRAG_CHIP_GAP_PT * scale,
            baseline,
            action,
            FontStyle::Ui,
            fs,
            theme.text_muted,
            atlas,
            rasterizer,
        );
    }
}

fn replace_all_in_str(
    text: &str,
    compiled: &editor_core::CompiledQuery,
    template: &str,
) -> (String, usize) {
    let mut scratch = editor_core::SearchScratch::new();
    let mut hits: Vec<(usize, usize)> = Vec::new();
    compiled.find_in_bytes(text.as_bytes(), usize::MAX, &mut scratch, &mut hits);
    if hits.is_empty() {
        return (String::new(), 0);
    }
    let mut out = String::with_capacity(text.len());
    let mut last = 0usize;
    let mut count = 0usize;
    for (s, e) in hits {
        if s < last || e > text.len() || !text.is_char_boundary(s) || !text.is_char_boundary(e) {
            continue;
        }
        out.push_str(&text[last..s]);
        let expanded = compiled.expand_replacement(&text[s..e], template, &mut scratch);
        out.push_str(&expanded);
        last = e;
        count += 1;
    }
    out.push_str(&text[last..]);
    (out, count)
}

fn pane_header_view_toggle_rect(
    rect: PixelRect,
    label: &str,
    scale: f32,
    atlas: &mut GlyphAtlas,
    rasterizer: &mut dyn GlyphRasterizer,
) -> PixelRect {
    let close_w = (24.0 * scale).round() as i32;
    let vfs = 10.5 * scale;
    let vw = Painter::measure_text_ui(label, FontStyle::Ui, vfs, atlas, rasterizer).ceil() as i32;
    let pad_x = (6.0 * scale).round() as i32;
    let pill_w = vw + pad_x * 2;
    let pill_h = (16.0 * scale).round() as i32;
    PixelRect::new(
        rect.right() - close_w - pill_w - (4.0 * scale).round() as i32,
        rect.y + (rect.h - pill_h) / 2,
        pill_w,
        pill_h,
    )
}

#[allow(clippy::too_many_arguments)]
fn draw_pane_header(
    painter: &mut Painter,
    rect: PixelRect,
    file_name: &str,
    dirty: bool,
    active: bool,
    view_toggle_label: Option<&str>,
    theme: &Theme,
    atlas: &mut GlyphAtlas,
    rasterizer: &mut dyn GlyphRasterizer,
) {
    if rect.is_empty() {
        return;
    }
    let scale = painter.scale();
    let hairline = (1.0 * scale).round().max(1.0) as i32;
    let bg = if active { theme.surface } else { theme.page };
    painter.fill_rect(rect, bg);
    painter.fill_rect(
        PixelRect::new(rect.x, rect.bottom() - hairline, rect.w, hairline),
        theme.border_subtle,
    );
    let font_px = 11.5 * scale;
    let style = if active { FontStyle::UiBold } else { FontStyle::Ui };
    let color = if active { theme.text } else { theme.text_muted };
    let metrics = atlas.metrics(rasterizer, style, font_px);
    let baseline = rect.y as f32 + (rect.h as f32 + metrics.ascent - metrics.descent) * 0.5;
    let label = if dirty {
        format!("{file_name} •")
    } else {
        file_name.to_string()
    };
    let close_w = (24.0 * scale).round() as i32;
    let mut right_reserved = close_w;
    if let Some(toggle_lbl) = view_toggle_label {
        let pr = pane_header_view_toggle_rect(rect, toggle_lbl, scale, atlas, rasterizer);
        if pr.x > rect.x + (48.0 * scale).round() as i32 {
            right_reserved = rect.right() - pr.x + (6.0 * scale).round() as i32;
            let vfs = 10.5 * scale;
            let vm = atlas.metrics(rasterizer, FontStyle::Ui, vfs);
            painter.fill_rounded_rect(pr, 3.5 * scale, theme.page);
            painter.stroke_rounded_rect(pr, 3.5 * scale, hairline as f32, theme.border_subtle);
            let vbase = pr.y as f32 + (pr.h as f32 + vm.ascent - vm.descent) * 0.5;
            painter.draw_text_ui(
                pr.x as f32 + (6.0 * scale).round(),
                vbase,
                toggle_lbl,
                FontStyle::Ui,
                vfs,
                theme.text_muted,
                atlas,
                rasterizer,
            );
        }
    }
    let text_clip = PixelRect::new(rect.x, rect.y, (rect.w - right_reserved).max(0), rect.h);
    painter.push_clip(text_clip);
    painter.draw_text_ui(
        rect.x as f32 + (12.0 * scale),
        baseline,
        &label,
        style,
        font_px,
        color,
        atlas,
        rasterizer,
    );
    painter.pop_clip();

    // Quiet `×` close button on the right edge of each pane header.
    let close_glyph = "×";
    let cw = Painter::measure_text_ui(close_glyph, FontStyle::Ui, 13.0 * scale, atlas, rasterizer);
    let cm = atlas.metrics(rasterizer, FontStyle::Ui, 13.0 * scale);
    let cbase = rect.y as f32 + (rect.h as f32 + cm.ascent - cm.descent) * 0.5;
    painter.draw_text_ui(
        rect.right() as f32 - (close_w as f32 + cw) * 0.5,
        cbase,
        close_glyph,
        FontStyle::Ui,
        13.0 * scale,
        theme.text_muted,
        atlas,
        rasterizer,
    );
}

fn file_ext_key(path: Option<&Path>) -> Option<String> {
    let ext = path?.extension()?.to_str()?;
    let lower = ext.trim().to_ascii_lowercase();
    (!lower.is_empty()).then_some(lower)
}

fn default_wrap_by_ext() -> BTreeMap<String, bool> {
    let mut m = BTreeMap::new();
    m.insert("md".to_string(), true);
    m.insert("markdown".to_string(), true);
    m.insert("txt".to_string(), true);
    m
}

fn parse_wrap_by_ext(raw: &str) -> BTreeMap<String, bool> {
    let mut m = BTreeMap::new();
    for pair in raw.split(',') {
        let pair = pair.trim();
        if let Some((k, v)) = pair.split_once('=') {
            let ext = k.trim().trim_start_matches('.').to_ascii_lowercase();
            if !ext.is_empty() {
                m.insert(ext, v.trim() == "1" || v.trim().eq_ignore_ascii_case("true"));
            }
        }
    }
    m
}

fn format_wrap_by_ext(map: &BTreeMap<String, bool>) -> String {
    let mut out = String::new();
    for (idx, (k, &v)) in map.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(k);
        out.push('=');
        out.push(if v { '1' } else { '0' });
    }
    out
}

fn wrap_by_ext_json(map: &BTreeMap<String, bool>) -> String {
    let mut out = String::from("{");
    for (idx, (k, &v)) in map.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&json_quote(k));
        out.push(':');
        out.push_str(if v { "true" } else { "false" });
    }
    out.push('}');
    out
}

fn parse_str_map(raw: &str) -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    for pair in raw.split(',') {
        let pair = pair.trim();
        if let Some((k, v)) = pair.split_once('=') {
            let ext = k.trim().trim_start_matches('.').to_ascii_lowercase();
            let val = v.trim().to_ascii_lowercase();
            if !ext.is_empty() && !val.is_empty() {
                m.insert(ext, val);
            }
        }
    }
    m
}

fn format_str_map(map: &BTreeMap<String, String>) -> String {
    let mut out = String::new();
    for (idx, (k, v)) in map.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(k);
        out.push('=');
        out.push_str(v);
    }
    out
}

fn str_map_json(map: &BTreeMap<String, String>) -> String {
    let mut out = String::from("{");
    for (idx, (k, v)) in map.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&json_quote(k));
        out.push(':');
        out.push_str(&json_quote(v));
    }
    out.push('}');
    out
}

fn json_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
