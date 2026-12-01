//! Starting the editor: one argument parser for live launches and headless snapshots, the
//! live startup sequence, and snapshot rendering. Adapters only add native setup.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use editor_platform::ipc::IpcCommand;
use editor_platform::{
    AppCommand, FileSystem, GlyphRasterizer, HeadlessHost, HostInfo, InputEvent, PlatformHost,
    Services, ThemePreference, DEFAULT_WINDOW_SIZE_PT,
};

use crate::EditorApp;

/// Parsed `editor-gui` command line. Unknown flags are ignored.
#[derive(Debug, Clone, PartialEq)]
pub struct LaunchConfig {
    /// `--version` / `-V`: print `version_line()` and exit.
    pub version: bool,
    pub smoke_test: bool,
    /// `--snapshot OUT.png`: render headlessly to a PNG instead of opening a window.
    pub snapshot: Option<PathBuf>,
    pub theme: Option<ThemePreference>,
    pub syntax_style: Option<editor_render::SyntaxStylePreference>,
    /// Window size in points, and whether `--size` set it explicitly.
    pub size: (u32, u32),
    pub size_explicit: bool,
    /// Snapshot backing scale (1.0–3.0).
    pub scale: f32,
    pub sidebar_root: Option<PathBuf>,
    /// File or folder to open.
    pub path: Option<PathBuf>,
    pub wrap: bool,
    // Snapshot-only staging flags.
    pub open_find: bool,
    pub open_quick: bool,
    pub project_search: Option<String>,
    pub split_file: Option<PathBuf>,
    pub grid_files: Vec<PathBuf>,
    pub drag_preview: Option<String>,
    pub shortcuts: bool,
    pub shortcuts_all: bool,
    pub vim: bool,
    pub pin_files: Vec<PathBuf>,
    pub preview_file: Option<PathBuf>,
    pub open_pins: bool,
    pub zoom_pane: bool,
    pub hide_sidebar: bool,
    pub sidebar_side: Option<editor_render::SidebarSide>,
}

impl Default for LaunchConfig {
    fn default() -> Self {
        Self {
            version: false,
            smoke_test: false,
            snapshot: None,
            theme: None,
            syntax_style: None,
            size: DEFAULT_WINDOW_SIZE_PT,
            size_explicit: false,
            scale: 2.0,
            sidebar_root: None,
            path: None,
            wrap: false,
            open_find: false,
            open_quick: false,
            project_search: None,
            split_file: None,
            grid_files: Vec::new(),
            drag_preview: None,
            shortcuts: false,
            shortcuts_all: false,
            vim: false,
            pin_files: Vec::new(),
            preview_file: None,
            open_pins: false,
            zoom_pane: false,
            hide_sidebar: false,
            sidebar_side: None,
        }
    }
}

fn parse_size(s: &str) -> Option<(u32, u32)> {
    let (w, h) = s.split_once('x')?;
    let w: u32 = w.parse().ok()?;
    let h: u32 = h.parse().ok()?;
    Some((w.clamp(1, 8192), h.clamp(1, 8192)))
}

impl LaunchConfig {
    /// Parse arguments (without the program name).
    pub fn parse(args: &[String]) -> Self {
        let mut c = Self::default();
        if matches!(args.first().map(String::as_str), Some("--version" | "-V")) {
            c.version = true;
            return c;
        }
        let value = |i: usize| args.get(i + 1);
        let mut i = 0;
        while i < args.len() {
            let mut step = 1;
            match (args[i].as_str(), value(i)) {
                ("--gui-smoke-test", _) => c.smoke_test = true,
                ("--snapshot", Some(v)) => {
                    c.snapshot = Some(PathBuf::from(v));
                    step = 2;
                }
                ("--theme", Some(v)) => {
                    c.theme = Some(match v.as_str() {
                        "light" => ThemePreference::Light,
                        "dark" => ThemePreference::Dark,
                        _ => ThemePreference::System,
                    });
                    step = 2;
                }
                ("--syntax-style" | "--syntax-theme", Some(v)) => {
                    c.syntax_style = editor_render::SyntaxThemePreset::parse(v);
                    step = 2;
                }
                ("--size", Some(v)) => {
                    if let Some(sz) = parse_size(v) {
                        c.size = sz;
                        c.size_explicit = true;
                    }
                    step = 2;
                }
                ("--scale", Some(v)) => {
                    if let Ok(sc) = v.parse::<f32>() {
                        c.scale = sc.clamp(1.0, 3.0);
                    }
                    step = 2;
                }
                ("--sidebar-root", Some(v)) => {
                    c.sidebar_root = Some(PathBuf::from(v));
                    step = 2;
                }
                ("--wrap", _) => c.wrap = true,
                ("--find", _) => c.open_find = true,
                ("--quick-open", _) => c.open_quick = true,
                ("--project-search", Some(v)) => {
                    c.project_search = Some(v.clone());
                    step = 2;
                }
                ("--split", Some(v)) => {
                    c.split_file = Some(PathBuf::from(v));
                    step = 2;
                }
                ("--grid-2x2", _) if i + 3 < args.len() => {
                    c.grid_files = args[i + 1..=i + 3].iter().map(PathBuf::from).collect();
                    step = 4;
                }
                ("--drag-preview", Some(v)) => {
                    c.drag_preview = Some(v.clone());
                    step = 2;
                }
                ("--shortcuts", _) => c.shortcuts = true,
                ("--shortcuts-all", _) => {
                    c.shortcuts = true;
                    c.shortcuts_all = true;
                }
                ("--vim", _) => c.vim = true,
                ("--pin", Some(v)) => {
                    c.pin_files.push(PathBuf::from(v));
                    step = 2;
                }
                ("--preview", Some(v)) => {
                    c.preview_file = Some(PathBuf::from(v));
                    step = 2;
                }
                ("--pins", _) => c.open_pins = true,
                ("--zoom", _) => c.zoom_pane = true,
                ("--no-sidebar", _) => c.hide_sidebar = true,
                ("--sidebar-side", Some(v)) => {
                    c.sidebar_side = editor_render::SidebarSide::parse(v);
                    step = 2;
                }
                (arg, _) if !arg.starts_with('-') => c.path = Some(PathBuf::from(arg)),
                _ => {}
            }
            i += step;
        }
        c
    }

    /// What `--version` prints.
    pub fn version_line() -> String {
        format!(
            "editor-gui {} (build {})",
            editor_platform::APP_VERSION,
            editor_platform::version::build_number()
        )
    }

    /// Requests to hand to an already running instance: this launch's folder and path,
    /// made absolute (the other instance has its own working directory).
    pub fn forward_requests(&self, fs: &dyn FileSystem) -> Vec<IpcCommand> {
        let mut out = Vec::new();
        // Only paths that exist, as absolute paths with their kind.
        let resolve = |p: &Path| {
            let abs = fs.canonicalize(p).ok()?;
            let is_dir = fs.stat(&abs).ok()?.is_dir;
            Some((abs, is_dir))
        };
        if let Some((dir, true)) = self.sidebar_root.as_deref().and_then(resolve) {
            out.push(IpcCommand::OpenFolder(dir));
        }
        if let Some((p, is_dir)) = self.path.as_deref().and_then(resolve) {
            out.push(if is_dir {
                IpcCommand::OpenFolder(p)
            } else {
                IpcCommand::Open(p)
            });
        }
        out
    }
}

/// What a live editor runs on.
pub struct Env {
    pub fs: Arc<dyn FileSystem>,
    pub info: HostInfo,
    pub services: Option<Arc<dyn Services>>,
    /// Settings written by an earlier version, imported once if no prefs file exists yet.
    pub import_prefs: Option<crate::PrefsImport>,
    /// Commands from local clients (`editor_os::ipc::claim_or_forward`).
    pub ipc: Option<editor_platform::ipc::IpcInbox>,
}

impl EditorApp {
    /// Build the live editor and run the startup sequence: preferences, command-line
    /// overrides, the requested folder/file, file watching, git, and the update check.
    pub fn launch(env: Env, cfg: &LaunchConfig, host: &mut dyn PlatformHost) -> Self {
        let (w, h) = cfg.size;
        let mut app = EditorApp::new_zero_copy(env.fs, w * 2, h * 2, 2.0);
        app.set_host_info(env.info);
        app.set_services(env.services);
        app.set_prefs_import(env.import_prefs);
        app.set_ipc_inbox(env.ipc);
        app.launch_size = cfg.size_explicit.then_some(cfg.size);
        app.load_preferences();
        if let Some(pref) = cfg.theme {
            app.set_theme_preference(pref);
        }
        if let Some(style) = cfg.syntax_style {
            app.set_syntax_preset_headless(style);
        }
        if cfg.wrap {
            app.viewport.word_wrap = true;
        }
        if let Some(dir) = &cfg.sidebar_root {
            app.set_sidebar_root(dir);
            app.save_preferences(host);
        }
        if let Some(p) = &cfg.path {
            if let Err(e) = app.open_path_or_dir(p, host) {
                app.set_notice(e, true);
            }
        }
        app.sync_fs_watch(host);
        app.refresh_git_workspace(host, true);
        app.refresh_git_head_for_active_doc();
        app.maybe_start_auto_update_check(host);
        app
    }
}

/// Render `cfg` headlessly (no state dir, no services) and return PNG bytes.
pub fn snapshot(
    cfg: &LaunchConfig,
    rasterizer: &mut dyn GlyphRasterizer,
    fs: Arc<dyn FileSystem>,
    info: HostInfo,
) -> Vec<u8> {
    let mut host = HeadlessHost::new();
    let w_px = (cfg.size.0 as f32 * cfg.scale).round() as u32;
    let h_px = (cfg.size.1 as f32 * cfg.scale).round() as u32;
    let mut app = EditorApp::new(Arc::clone(&fs), w_px, h_px, cfg.scale);
    // Snapshots never touch real user state.
    app.set_host_info(HostInfo {
        state_dir: None,
        ..info
    });
    if let Some(pref) = cfg.theme {
        app.set_theme_preference(pref);
    }
    if let Some(style) = cfg.syntax_style {
        app.set_syntax_preset_headless(style);
    }
    if cfg.wrap {
        app.viewport.word_wrap = true;
    }
    if let Some(dir) = &cfg.sidebar_root {
        app.set_sidebar_root(dir);
    }
    if let Some(p) = &cfg.path {
        if let Err(e) = app.open_path_or_dir(p, &mut host) {
            eprintln!("warning: could not open {}: {e}", p.display());
        }
    }
    for pf in &cfg.pin_files {
        if let Ok(id) = app.open_file_with_mode(pf, crate::OpenMode::Keep, &mut host) {
            if !app.working_set.is_pinned(id) {
                app.toggle_pin_buffer(id, &mut host);
            }
        }
    }
    if let Some(pv) = &cfg.preview_file {
        let _ = app.open_file_with_mode(pv, crate::OpenMode::Preview, &mut host);
    } else if !cfg.pin_files.is_empty() {
        // Focus pin 1 by default so snapshots highlight slot 1 cleanly.
        app.jump_to_pin(1, &mut host);
    }
    if let Some(sp) = &cfg.split_file {
        app.split_pane_with(Some(sp), &mut host);
    }
    if cfg.grid_files.len() == 3 {
        app.split_pane_with(Some(&cfg.grid_files[0]), &mut host);
        app.focus_pane(0, &mut host);
        app.split_pane_down(Some(&cfg.grid_files[1]), &mut host);
        app.focus_pane(1, &mut host);
        app.split_pane_down(Some(&cfg.grid_files[2]), &mut host);
    }
    if cfg.zoom_pane {
        app.toggle_zoom_pane(&mut host);
    }
    if let Some(side) = cfg.sidebar_side {
        app.set_sidebar_side(side, &mut host);
    }
    if cfg.hide_sidebar {
        app.set_sidebar_visible_user(false, &mut host);
    }
    if let Some(spec) = &cfg.drag_preview {
        // Format: <pane_idx>:<zone>:<path>
        let mut parts = spec.splitn(3, ':');
        if let (Some(idx_s), Some(z_s), Some(p_s)) = (parts.next(), parts.next(), parts.next())
        {
            if let (Ok(idx), Some(zone)) =
                (idx_s.parse::<usize>(), crate::DropZone::parse(z_s))
            {
                if let Some(plan) = app.plan_drop_on(idx, zone, None) {
                    let cx = (plan.preview.x + plan.preview.w / 2) as f32;
                    let cy = (plan.preview.y + plan.preview.h / 2) as f32;
                    let p = PathBuf::from(p_s);
                    app.handle_event(
                        InputEvent::ExternalDrag {
                            phase: editor_platform::DragPhase::Enter,
                            x_px: cx,
                            y_px: cy,
                            path: Some(p),
                        },
                        rasterizer,
                        &mut host,
                    );
                    // Position pointer at the chosen zone of target pane:
                    let t_frame = app
                        .layout
                        .grid
                        .get(plan.target)
                        .map(|r| r.frame)
                        .unwrap_or(plan.preview);
                    let (px, py) = match zone {
                        crate::DropZone::Center => {
                            (t_frame.x + t_frame.w / 2, t_frame.y + t_frame.h / 2)
                        }
                        crate::DropZone::Left => {
                            (t_frame.x + t_frame.w / 8, t_frame.y + t_frame.h / 2)
                        }
                        crate::DropZone::Right => {
                            (t_frame.right() - t_frame.w / 8, t_frame.y + t_frame.h / 2)
                        }
                        crate::DropZone::Top => {
                            (t_frame.x + t_frame.w / 2, t_frame.y + t_frame.h / 8)
                        }
                        crate::DropZone::Bottom => {
                            (t_frame.x + t_frame.w / 2, t_frame.bottom() - t_frame.h / 8)
                        }
                    };
                    app.handle_event(
                        InputEvent::ExternalDrag {
                            phase: editor_platform::DragPhase::Move,
                            x_px: px as f32,
                            y_px: py as f32,
                            path: None,
                        },
                        rasterizer,
                        &mut host,
                    );
                }
            }
        }
    }
    if cfg.open_find {
        app.find_bar.open(true, Some("fn"));
        app.refresh_search();
    }
    if cfg.open_quick {
        let root = app.sidebar.root().map(Path::to_path_buf);
        app.palette.open_quick_open(fs.as_ref(), root.as_deref());
    } else if let Some(q) = &cfg.project_search {
        let root = app.sidebar.root().map(Path::to_path_buf);
        app.palette
            .open_project_search(fs.as_ref(), root.as_deref(), Some(q));
    }
    if cfg.vim {
        app.vim.set_enabled(true);
    }
    if cfg.shortcuts {
        app.shortcuts.open(app.keymap.to_display_items());
        if cfg.shortcuts_all {
            app.shortcuts.toggle_expanded();
        }
    }
    if cfg.open_pins {
        app.handle_event(
            InputEvent::Command(AppCommand::ShowPins),
            rasterizer,
            &mut host,
        );
    }
    app.mark_dirty();
    app.render(rasterizer);
    app.framebuffer.encode_png()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn parses_live_and_snapshot_flags() {
        let c = LaunchConfig::parse(&args(
            "--snapshot out.png --theme dark --size 900x600 --scale 9 --sidebar-root /p --wrap \
             --grid-2x2 a b c --pin x --pin y --bogus main.rs",
        ));
        assert_eq!(c.snapshot, Some(PathBuf::from("out.png")));
        assert_eq!(c.theme, Some(ThemePreference::Dark));
        assert_eq!((c.size, c.size_explicit, c.scale), ((900, 600), true, 3.0));
        assert_eq!(c.sidebar_root, Some(PathBuf::from("/p")));
        assert!(c.wrap);
        assert_eq!(c.grid_files.len(), 3);
        assert_eq!(c.pin_files, vec![PathBuf::from("x"), PathBuf::from("y")]);
        assert_eq!(c.path, Some(PathBuf::from("main.rs")));
        assert!(LaunchConfig::parse(&args("-V")).version);
        assert_eq!(LaunchConfig::parse(&[]), LaunchConfig::default());
        // A flag missing its value is ignored, not mistaken for a path.
        assert_eq!(LaunchConfig::parse(&args("--theme")).path, None);
    }

    #[test]
    fn forwards_absolute_paths_only_when_they_exist() {
        let fs = editor_platform::MemoryFileSystem::new();
        fs.add_file("/w/a.rs", b"x".to_vec());
        let mut c = LaunchConfig::parse(&args("--sidebar-root /w /w/a.rs"));
        assert_eq!(
            c.forward_requests(&fs),
            vec![
                IpcCommand::OpenFolder(PathBuf::from("/w")),
                IpcCommand::Open(PathBuf::from("/w/a.rs"))
            ]
        );
        c.path = Some(PathBuf::from("/missing.rs"));
        assert_eq!(c.forward_requests(&fs).len(), 1);
    }
}
