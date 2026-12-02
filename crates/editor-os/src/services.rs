//! `Services` for every OS: one implementation, with OS differences as `cfg` arms.

use editor_platform::{is_safe_external_url, Services, UpdateInfo, UpdateTarget};
use std::ffi::OsString;
use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;

type WakeFn = dyn Fn() + Send + Sync;

pub struct OsServices {
    wake: Box<WakeFn>,
}

/// `Services` whose `wake` calls the adapter's main-loop waker.
pub fn services(wake: impl Fn() + Send + Sync + 'static) -> Arc<dyn Services> {
    Arc::new(OsServices {
        wake: Box::new(wake),
    })
}

impl Services for OsServices {
    fn wake(&self) {
        (self.wake)();
    }

    fn http_get(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
        crate::update::https_get(url, max_bytes)
    }

    fn git(&self, args: &[OsString], max_stdout: usize) -> Option<Vec<u8>> {
        let mut cmd = Command::new("git");
        cmd.env("GIT_OPTIONAL_LOCKS", "0")
            // Never prompt (credentials, SSH host keys): there is no terminal to answer.
            .env("GIT_TERMINAL_PROMPT", "0")
            // Never fetch missing objects (partial clones) from a repo-chosen remote.
            .env("GIT_NO_LAZY_FETCH", "1")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        hide_console_window(&mut cmd);
        let mut child = cmd.spawn().ok()?;
        let out = read_capped(&mut child, max_stdout);
        let status = child.wait().ok()?;
        match out {
            Some(bytes) if status.success() => Some(bytes),
            _ => None,
        }
    }

    fn reveal(&self, path: &Path) -> Result<(), String> {
        if !path.is_absolute() {
            return Err("Only absolute paths can be revealed".to_string());
        }
        spawn_detached(reveal_command(path)?)
    }

    fn open_url(&self, url: &str) -> Result<(), String> {
        if !is_safe_external_url(url) {
            return Err("Only http:// and https:// URLs can be opened".to_string());
        }
        spawn_detached(open_url_command(url)?)
    }

    fn update_target(&self) -> Result<UpdateTarget, String> {
        update_target()
    }

    fn install_update(
        &self,
        target: &UpdateTarget,
        archive: &[u8],
        info: &UpdateInfo,
    ) -> Result<(), String> {
        install_update(target, archive, info)
    }

    fn relaunch_after_exit(&self, target: &UpdateTarget) {
        relaunch_after_exit(target);
    }
}

/// Read stdout up to `max` bytes; past the cap the child is killed and `None` returned.
fn read_capped(child: &mut Child, max: usize) -> Option<Vec<u8>> {
    let stdout = child.stdout.take()?;
    let mut buf = Vec::new();
    let read_ok = stdout
        .take(max as u64 + 1)
        .read_to_end(&mut buf)
        .is_ok();
    if !read_ok || buf.len() > max {
        let _ = child.kill();
        return None;
    }
    Some(buf)
}

/// Start a short-lived helper (file manager, browser) without blocking the UI; reaped in the
/// background so it never lingers as a zombie.
fn spawn_detached(mut cmd: Command) -> Result<(), String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    hide_console_window(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| format!("Could not start helper: {e}"))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[cfg(windows)]
fn hide_console_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_console_window(_cmd: &mut Command) {}

#[cfg(target_os = "macos")]
fn reveal_command(path: &Path) -> Result<Command, String> {
    let mut cmd = Command::new("/usr/bin/open");
    cmd.arg("-R").arg(path);
    Ok(cmd)
}

#[cfg(target_os = "macos")]
fn open_url_command(url: &str) -> Result<Command, String> {
    let mut cmd = Command::new("/usr/bin/open");
    cmd.arg(url);
    Ok(cmd)
}

#[cfg(windows)]
fn reveal_command(path: &Path) -> Result<Command, String> {
    let mut select = OsString::from("/select,");
    select.push(path.as_os_str());
    let mut cmd = Command::new("explorer.exe");
    cmd.arg(select);
    Ok(cmd)
}

#[cfg(windows)]
fn open_url_command(url: &str) -> Result<Command, String> {
    let mut cmd = Command::new("explorer.exe");
    cmd.arg(url);
    Ok(cmd)
}

/// Linux/BSD: open the containing folder (desktops have no portable "select" request).
#[cfg(not(any(target_os = "macos", windows)))]
fn reveal_command(path: &Path) -> Result<Command, String> {
    let dir = if path.is_dir() {
        path
    } else {
        path.parent().ok_or("Path has no parent folder")?
    };
    let mut cmd = Command::new("xdg-open");
    cmd.arg(dir);
    Ok(cmd)
}

#[cfg(not(any(target_os = "macos", windows)))]
fn open_url_command(url: &str) -> Result<Command, String> {
    let mut cmd = Command::new("xdg-open");
    cmd.arg(url);
    Ok(cmd)
}

#[cfg(target_os = "macos")]
fn update_target() -> Result<UpdateTarget, String> {
    Ok(UpdateTarget {
        app: crate::update::locate_app()?,
        asset_keys: crate::update::asset_keys(),
    })
}

fn install_update(target: &UpdateTarget, archive: &[u8], info: &UpdateInfo) -> Result<(), String> {
    crate::update::install_update_at(&target.app, archive, info)
}

#[cfg(target_os = "macos")]
fn relaunch_after_exit(target: &UpdateTarget) {
    let _ = crate::update::schedule_relaunch(&target.app);
}

#[cfg(not(target_os = "macos"))]
fn update_target() -> Result<UpdateTarget, String> {
    Err("In-app updates are currently supported on macOS only".to_string())
}

#[cfg(not(target_os = "macos"))]
fn relaunch_after_exit(_: &UpdateTarget) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_unsafe_requests_before_spawning_anything() {
        let s = services(|| {});
        assert!(s.open_url("file:///etc/passwd").is_err());
        assert!(s.open_url("javascript:alert(1)").is_err());
        assert!(s.open_url("https://a.example/x y").is_err());
        assert!(s.reveal(Path::new("relative/file")).is_err());
    }

    #[test]
    fn git_output_is_capped() {
        let s = services(|| {});
        // `git --version` prints ~20 bytes: fits in 1 KiB, not in 4 bytes. Skipped without git.
        let args = [OsString::from("--version")];
        if let Some(out) = s.git(&args, 1024) {
            assert!(out.starts_with(b"git version"));
            assert_eq!(s.git(&args, 4), None);
        }
    }
}
