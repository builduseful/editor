//! The 12 methods every adapter writes for `PlatformHost` (AGENTS.md, "Porting checklist").
//! A new required method stops this compiling: update the checklist and this test together.

use editor_platform::input::CursorShape;
use editor_platform::{IgnoreRules, PlatformHost};
use std::path::PathBuf;

/// A host that implements only what the contract requires.
#[derive(Default)]
struct MinimalHost {
    calls: Vec<&'static str>,
}

impl PlatformHost for MinimalHost {
    fn set_title(&mut self, _title: &str) {
        self.calls.push("set_title");
    }
    fn set_cursor(&mut self, _cursor: CursorShape) {
        self.calls.push("set_cursor");
    }
    fn open_file_dialog(&mut self) -> Option<PathBuf> {
        self.calls.push("open_file_dialog");
        None
    }
    fn open_folder_dialog(&mut self) -> Option<PathBuf> {
        self.calls.push("open_folder_dialog");
        None
    }
    fn save_file_dialog(&mut self, _default_name: Option<&str>) -> Option<PathBuf> {
        self.calls.push("save_file_dialog");
        None
    }
    fn request_redraw(&mut self) {
        self.calls.push("request_redraw");
    }
    fn request_quit(&mut self) {
        self.calls.push("request_quit");
    }
    fn show_window(&mut self) {
        self.calls.push("show_window");
    }
    fn hide_window(&mut self) {
        self.calls.push("hide_window");
    }
    fn clipboard_get(&self) -> Option<String> {
        None
    }
    fn clipboard_set(&mut self, _text: &str) {
        self.calls.push("clipboard_set");
    }
    fn watch(&mut self, _roots: &[PathBuf], _skip: &IgnoreRules) {
        self.calls.push("watch");
    }
}

#[test]
fn a_minimal_host_needs_exactly_twelve_methods_and_gets_a_monotonic_clock() {
    let mut host = MinimalHost::default();
    let host_dyn: &mut dyn PlatformHost = &mut host;
    // The default clock is monotonic.
    let a = host_dyn.now_ms();
    let b = host_dyn.now_ms();
    assert!(b >= a);
    host_dyn.show_window();
    host_dyn.hide_window();
    host_dyn.watch(&[], &IgnoreRules::default());
    assert_eq!(host.calls, ["show_window", "hide_window", "watch"]);
}
