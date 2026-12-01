//! Fast live-AppKit macOS window smoke test (~150 ms).
//!
//! Exercises the real `NSWindow` + `EditorSurfaceView` + AppKit `_NSViewBackingLayer` +
//! `updateLayer` + `IOSurface` presentation pipeline across initial launch, live resize
//! (grow & shrink), hide/close GPU release, reopen, and `WindowGeometry` persistence.
#![cfg(target_os = "macos")]

use std::process::Command;

#[test]
fn macos_live_window_render_resize_reopen_and_geometry_smoke() {
    let bin = env!("CARGO_BIN_EXE_editor-gui");
    let out = Command::new(bin)
        .arg("--gui-smoke-test")
        .output()
        .expect("failed to execute editor-gui --gui-smoke-test");

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        panic!(
            "editor-gui --gui-smoke-test failed (status {:?}):\n{}",
            out.status.code(),
            stderr
        );
    }
}
