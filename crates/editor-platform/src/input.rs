use std::path::PathBuf;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Modifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    /// Command on macOS, Super/Meta on Linux/Windows.
    pub meta: bool,
    /// The platform's main shortcut modifier (Command on macOS, Ctrl elsewhere). Adapters
    /// report physical keys only; the app fills this from `Conventions` on event entry.
    pub primary: bool,
}

impl Modifiers {
    pub const NONE: Self = Self {
        shift: false,
        ctrl: false,
        alt: false,
        meta: false,
        primary: false,
    };

    /// Primary shortcut modifier (Cmd on macOS, Ctrl elsewhere); see the `primary` field.
    #[inline]
    pub fn primary(self) -> bool {
        self.primary
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Key {
    Char(char),
    Enter,
    Tab,
    Backspace,
    Delete,
    Escape,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
    F(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CursorShape {
    Arrow,
    IBeam,
    Pointer,
    ResizeHorizontal,
    ResizeVertical,
    Grabbing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DragPhase {
    Enter,
    Move,
    Exit,
    Drop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SystemTheme {
    Light,
    Dark,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ThemePreference {
    System,
    Light,
    Dark,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConfirmChoice {
    Save,
    Discard,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AppCommand {
    NewFile,
    NewTab,
    CloseTab,
    CloseWindow,
    OpenFile,
    OpenFolder,
    Save,
    SaveAs,
    Reload,
    Undo,
    Redo,
    Cut,
    Copy,
    Paste,
    SelectAll,
    Find,
    Replace,
    FindNext,
    FindPrev,
    GoToLine,
    NextGitChange,
    PrevGitChange,
    QuickOpen,
    CommandPalette,
    ProjectSearch,
    DuplicateLine,
    DeleteLine,
    MoveLineUp,
    MoveLineDown,
    ToggleComment,
    SelectNextOccurrence,
    ToggleWrap,
    ToggleSidebar,
    FocusSidebar,
    ToggleSidebarSide,
    SplitPane,
    SplitPaneDown,
    CloseSplit,
    OnlyActivePane,
    SwapPanes,
    FocusLeftPane,
    FocusRightPane,
    FocusUpPane,
    FocusDownPane,
    FocusNextPane,
    ToggleZoomPane,
    TogglePin,
    JumpPin(u8),
    ShowPins,
    NextTab,
    PrevTab,
    ToggleLastBuffer,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    SetTheme(ThemePreference),
    ToggleSyntaxStyle,
    ShowShortcuts,
    ToggleVimMode,
    ToggleViewMode,
    CheckForUpdates,
    Quit,
}

/// Platform-neutral input & lifecycle events delivered from the host to `editor-app`.
#[derive(Debug, Clone, PartialEq)]
pub enum InputEvent {
    Resize {
        width_px: u32,
        height_px: u32,
        scale: f32,
    },
    KeyDown {
        key: Key,
        mods: Modifiers,
        /// Committed UTF-8 text if this keystroke inserts characters (future IME hook compatible).
        text: Option<String>,
    },
    MouseDown {
        x_px: f32,
        y_px: f32,
        button: MouseButton,
        click_count: u8,
        mods: Modifiers,
    },
    MouseMove {
        x_px: f32,
        y_px: f32,
        mods: Modifiers,
    },
    MouseUp {
        x_px: f32,
        y_px: f32,
        button: MouseButton,
        mods: Modifiers,
    },
    Scroll {
        dx_px: f32,
        dy_px: f32,
        x_px: f32,
        y_px: f32,
        mods: Modifiers,
    },
    /// Wheel scrolling in whole lines (mice without precise deltas). The app converts it to
    /// `Scroll` with the document's real line height.
    ScrollLines {
        dx: f32,
        dy: f32,
        x_px: f32,
        y_px: f32,
        mods: Modifiers,
    },
    FocusChanged(bool),
    SystemThemeChanged(SystemTheme),
    OpenPath(PathBuf),
    /// Coalesced filesystem change notifications delivered by the OS event watcher.
    /// Empty list requests a lightweight reconciliation of currently loaded directories and open buffers.
    FsChanged(Vec<PathBuf>),
    Command(AppCommand),
    /// The adapter's one-shot timer reached `EditorApp::next_wakeup_ms`, or `Services::wake`
    /// was called (a background result is ready).
    Wake,
    /// The user moved, resized, or changed the mode of the window (persisted by the app).
    WindowGeometry(crate::WindowGeometry),
    /// The window was shown (`true`) or hidden, minimized or closed (`false`). While hidden
    /// the app watches nothing, trims caches and never wakes.
    WindowVisible(bool),
    /// The process is about to exit: persist everything now.
    WillTerminate,
    /// External OS file drag lifecycle (e.g. Finder file dragged over the window).
    ExternalDrag {
        phase: DragPhase,
        x_px: f32,
        y_px: f32,
        path: Option<PathBuf>,
    },
}
