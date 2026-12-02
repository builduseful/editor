use std::path::{Path, PathBuf};

use crate::input::CursorShape;

/// Main-thread operations the portable app asks of the window host. Every adapter implements
/// all of them except `now_ms`; `HeadlessHost` is the test and snapshot implementation.
pub trait PlatformHost {
    fn set_title(&mut self, title: &str);
    fn set_cursor(&mut self, cursor: CursorShape);
    fn open_file_dialog(&mut self) -> Option<PathBuf>;
    fn open_folder_dialog(&mut self) -> Option<PathBuf>;
    fn save_file_dialog(&mut self, default_name: Option<&str>) -> Option<PathBuf>;
    fn request_redraw(&mut self);
    fn request_quit(&mut self);
    /// Bring the window (and app) to the front, re-showing it if it was closed or hidden.
    fn show_window(&mut self);
    /// Hide the window but keep running (only called where
    /// `Conventions::keep_running_without_window`; elsewhere the app quits instead).
    fn hide_window(&mut self);
    /// Plain-text contents of the system clipboard.
    fn clipboard_get(&self) -> Option<String>;
    fn clipboard_set(&mut self, text: &str);
    /// Watch `roots` recursively with the OS's event-driven watcher; changes arrive as
    /// `InputEvent::FsChanged`. Replaces the previous set; empty stops watching. Watchers may
    /// over-report; those without native recursion can use `skip` to prune ignored folders.
    fn watch(&mut self, roots: &[PathBuf], skip: &crate::IgnoreRules);
    /// Monotonic milliseconds (deadlines from `EditorApp::next_wakeup_ms` use this clock).
    /// The default suits every OS; `HeadlessHost` overrides it with a settable test clock.
    fn now_ms(&self) -> u64 {
        static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
    }
}

/// Strict allowlist check for external URLs opened via `Services::open_url`.
pub fn is_safe_external_url(url: &str) -> bool {
    let rest = if let Some(r) = url.strip_prefix("https://") {
        r
    } else if let Some(r) = url.strip_prefix("http://") {
        r
    } else {
        return false;
    };
    if rest.is_empty() || url.len() > 4096 {
        return false;
    }
    // Controls, spaces and characters RFC 3986 never allows unescaped: some launchers (e.g.
    // Windows `explorer.exe`) re-parse their command line, so a quote must never get through.
    if url
        .bytes()
        .any(|b| b <= 0x20 || b == 0x7F || matches!(b, b'"' | b'<' | b'>' | b'\\' | b'`'))
    {
        return false;
    }
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    !host.is_empty()
}

/// Format a filesystem path for clipboard copy and user-facing display. Paths from
/// `FileSystem::canonicalize` are already display-clean (no Windows verbatim prefix).
pub fn display_path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[derive(Default)]
pub struct HeadlessHost {
    pub title: String,
    pub cursor: Option<CursorShape>,
    pub redraw_requests: u64,
    pub quit_requested: bool,
    /// Set by `hide_window`, cleared by `show_window`.
    pub window_hidden: bool,
    /// Roots from the last `watch` call.
    pub watched: Vec<PathBuf>,
    pub next_open_file: Option<PathBuf>,
    pub next_open_folder: Option<PathBuf>,
    pub next_save_file: Option<PathBuf>,
    pub clipboard: Option<String>,
    pub show_window_requests: u64,
    /// Test clock returned by `now_ms`.
    pub now_ms: u64,
}

impl std::fmt::Debug for HeadlessHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeadlessHost")
            .field("title", &self.title)
            .field("quit_requested", &self.quit_requested)
            .finish()
    }
}

impl HeadlessHost {
    pub fn new() -> Self {
        Self::default()
    }
}

impl PlatformHost for HeadlessHost {
    fn set_title(&mut self, title: &str) {
        self.title = title.to_string();
    }

    fn set_cursor(&mut self, cursor: CursorShape) {
        self.cursor = Some(cursor);
    }

    fn open_file_dialog(&mut self) -> Option<PathBuf> {
        self.next_open_file.take()
    }

    fn open_folder_dialog(&mut self) -> Option<PathBuf> {
        self.next_open_folder.take()
    }

    fn save_file_dialog(&mut self, _default_name: Option<&str>) -> Option<PathBuf> {
        self.next_save_file.take()
    }

    fn request_redraw(&mut self) {
        self.redraw_requests += 1;
    }

    fn request_quit(&mut self) {
        self.quit_requested = true;
    }

    fn now_ms(&self) -> u64 {
        self.now_ms
    }

    fn show_window(&mut self) {
        self.show_window_requests += 1;
        self.window_hidden = false;
    }

    fn hide_window(&mut self) {
        self.window_hidden = true;
    }

    fn clipboard_get(&self) -> Option<String> {
        self.clipboard.clone()
    }

    fn clipboard_set(&mut self, text: &str) {
        self.clipboard = Some(text.to_string());
    }

    fn watch(&mut self, roots: &[PathBuf], _skip: &crate::IgnoreRules) {
        self.watched = roots.to_vec();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_urls_are_strictly_vetted() {
        for ok in ["https://example.com", "http://example.com/a?b=c#d", "https://x.org/%22q%22"] {
            assert!(is_safe_external_url(ok), "{ok}");
        }
        for bad in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "https://",
            "https:///path",
            "-https://x.org",
            "https://x.org/a b",
            "https://x.org/\"onload",
            "https://x.org/<x>",
            "https://x.org\\..\\x",
            "https://x.org/`id`",
            "https://x.org/\u{7f}",
        ] {
            assert!(!is_safe_external_url(bad), "{bad}");
        }
    }

    #[test]
    fn display_path_string_preserves_unix_paths() {
        let p = Path::new("/workspace/src/lib.rs");
        assert_eq!(display_path_string(p), "/workspace/src/lib.rs");
    }
}
