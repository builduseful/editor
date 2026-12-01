//! Starting the GUI from the CLI.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Command;

/// Launch a new GUI with `args` (e.g. `--sidebar-root DIR FILE`): through the installed
/// `Editor.app` on macOS (so it gets a Dock icon and LaunchServices state), else the sibling
/// `editor-gui` binary.
pub fn launch_gui(args: &[OsString]) -> Result<(), String> {
    if cfg!(target_os = "macos") {
        if let Some(app) = crate::update::installed_app_candidates().into_iter().next() {
            let mut cmd = Command::new("/usr/bin/open");
            cmd.arg("-n").arg(&app);
            if !args.is_empty() {
                cmd.arg("--args").args(args);
            }
            let status = cmd.status().map_err(|e| e.to_string())?;
            return if status.success() {
                Ok(())
            } else {
                Err(format!("open failed with status {status}"))
            };
        }
    }
    let exe_dir = std::env::current_exe()
        .ok()
        .map(|p| std::fs::canonicalize(&p).unwrap_or(p))
        .and_then(|p| p.parent().map(PathBuf::from));
    let gui = exe_dir
        .map(|d| d.join(if cfg!(windows) { "editor-gui.exe" } else { "editor-gui" }))
        .filter(|p| p.is_file())
        .ok_or_else(|| "editor-gui not found next to the editor CLI".to_string())?;
    Command::new(&gui)
        .args(args)
        .spawn()
        .map_err(|e| format!("failed to launch {}: {e}", gui.display()))?;
    Ok(())
}
