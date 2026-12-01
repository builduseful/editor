//! Facts about the running host: which OS, the home directory, and the app state directory.

use editor_platform::{HostInfo, Os, BUNDLE_IDENTIFIER};
use std::path::PathBuf;

pub fn host_info() -> HostInfo {
    HostInfo {
        os: current_os(),
        home_dir: home_dir(),
        state_dir: state_dir(),
    }
}

fn current_os() -> Os {
    if cfg!(target_os = "macos") {
        Os::Mac
    } else if cfg!(target_os = "windows") {
        Os::Windows
    } else if cfg!(target_os = "linux") {
        Os::Linux
    } else {
        Os::OtherUnix
    }
}

fn absolute_env(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// The user's home directory, canonicalized so home-relative ignore rules match real paths.
fn home_dir() -> Option<PathBuf> {
    let raw = if cfg!(windows) {
        absolute_env("USERPROFILE")
    } else {
        absolute_env("HOME")
    }?;
    let canonical = std::fs::canonicalize(&raw).unwrap_or(raw);
    // Keep paths display-clean (no Windows verbatim prefix), matching `FileSystem::canonicalize`.
    Some(crate::fs::strip_verbatim_prefix(canonical))
}

/// Per-user private state directory (created on first write, `0700`):
/// - macOS: `~/Library/Application Support/<bundle id>`
/// - Windows: `%LOCALAPPDATA%\BuildUseful\editor`
/// - Linux/BSD: `$XDG_STATE_HOME/editor`, else `~/.local/state/editor`
fn state_dir() -> Option<PathBuf> {
    if cfg!(target_os = "macos") {
        Some(
            absolute_env("HOME")?
                .join("Library")
                .join("Application Support")
                .join(BUNDLE_IDENTIFIER),
        )
    } else if cfg!(windows) {
        let base = absolute_env("LOCALAPPDATA").or_else(|| absolute_env("APPDATA"))?;
        Some(base.join("BuildUseful").join("editor"))
    } else if let Some(xdg) = absolute_env("XDG_STATE_HOME") {
        Some(xdg.join("editor"))
    } else {
        Some(absolute_env("HOME")?.join(".local").join("state").join("editor"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_this_os_with_absolute_dirs() {
        let info = host_info();
        assert_eq!(info.os == Os::Mac, cfg!(target_os = "macos"));
        for dir in [&info.home_dir, &info.state_dir].into_iter().flatten() {
            assert!(dir.is_absolute(), "{dir:?}");
        }
    }
}
