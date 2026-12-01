//! Self-update: HTTPS download via the system `curl` (keeps TLS stacks out of the GUI process)
//! and, on macOS, verified in-place replacement of `Editor.app`.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Ordered candidate release asset keys for this OS and CPU architecture.
pub fn asset_keys() -> &'static [&'static str] {
    #[cfg(target_os = "macos")]
    {
        #[cfg(target_arch = "aarch64")]
        {
            &["macos-universal", "macos-arm64"]
        }
        #[cfg(target_arch = "x86_64")]
        {
            &["macos-universal", "macos-x86_64"]
        }
        #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
        {
            &["macos-universal"]
        }
    }
    #[cfg(target_os = "windows")]
    {
        #[cfg(target_arch = "aarch64")]
        {
            &["windows-arm64", "windows-x86_64"]
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            &["windows-x86_64"]
        }
    }
    #[cfg(target_os = "linux")]
    {
        #[cfg(target_arch = "aarch64")]
        {
            &["linux-arm64"]
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            &["linux-x86_64"]
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        &[]
    }
}

/// Resolve the OS-bundled `curl` executable using an absolute system path when available
/// to avoid `PATH` hijacking.
fn resolve_curl_binary() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        const SYS_CURL: &str = r"C:\Windows\System32\curl.exe";
        if Path::new(SYS_CURL).exists() {
            SYS_CURL
        } else {
            "curl.exe"
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        if Path::new("/usr/bin/curl").exists() {
            "/usr/bin/curl"
        } else {
            "curl"
        }
    }
}

/// Hardened, cross-platform one-shot HTTPS GET via the OS-bundled `curl` subprocess.
///
/// Running HTTPS fetches out-of-process keeps TLS/HTTP frameworks (`CFNetwork`, `Security`,
/// `libboringssl`, `WinHTTP`, `OpenSSL`) out of the long-lived GUI process (~4–10 MB saved
/// permanently) while sharing one audited implementation across GUI and CLI:
/// - Strict host/scheme allowlist (`validate_release_url`)
/// - `-q` (`--disable`) first to ignore user `~/.curlrc`
/// - `--proto =https --proto-redir =https --max-redirs 5` (never downgrades off HTTPS)
/// - Bounded stdout read (`max_bytes + 1`) even on chunked transfers without `Content-Length`
pub fn https_get(url: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
    editor_platform::update::validate_release_url(url)?;
    let curl = resolve_curl_binary();
    let max_size_str = max_bytes.to_string();

    let mut cmd = Command::new(curl);
    cmd.args([
        "-q",
        "-fsSL",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--max-redirs",
        "5",
        "--connect-timeout",
        "15",
        "--max-time",
        "60",
        "--user-agent",
        "editor-updater/1",
        "--max-filesize",
        &max_size_str,
        "--",
        url,
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to execute {curl}: {e}"))?;

    let mut body = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    if let Some(stdout) = child.stdout.take() {
        stdout
            .take(limit)
            .read_to_end(&mut body)
            .map_err(|e| format!("failed to read download stream: {e}"))?;
    }

    if body.len() > max_bytes {
        let _ = child.kill();
        let _ = child.wait();
        return Err("downloaded payload exceeded size limit".to_string());
    }

    let mut err_buf = Vec::new();
    if let Some(stderr) = child.stderr.take() {
        let _ = stderr.take(4096).read_to_end(&mut err_buf);
    }

    let status = child
        .wait()
        .map_err(|e| format!("failed waiting for {curl}: {e}"))?;

    if !status.success() {
        let stderr_str = String::from_utf8_lossy(&err_buf);
        let msg = stderr_str.trim();
        return Err(if msg.is_empty() {
            format!("download failed with status {status}")
        } else {
            msg.to_string()
        });
    }

    Ok(body)
}

/// If `exe_path` is inside `<bundle>.app/Contents/MacOS/<bin>`, return `<bundle>.app`.
pub fn enclosing_app_bundle(exe_path: &Path) -> Option<PathBuf> {
    let macos_dir = exe_path.parent()?;
    if macos_dir.file_name().and_then(|n| n.to_str()) != Some("MacOS") {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name().and_then(|n| n.to_str()) != Some("Contents") {
        return None;
    }
    let app_dir = contents_dir.parent()?;
    let ext = app_dir.extension().and_then(|e| e.to_str())?;
    if ext.eq_ignore_ascii_case("app") {
        Some(app_dir.to_path_buf())
    } else {
        None
    }
}

/// Returns true if `path` is running under macOS Gatekeeper App Translocation
/// (a read-only randomized path created when launched directly from `Downloads`).
pub fn is_app_translocated(path: &Path) -> bool {
    path.to_string_lossy().contains("/AppTranslocation/")
}

/// Returns true if `path` appears to be a Cargo build output inside a source checkout.
pub fn is_dev_build_path(path: &Path) -> bool {
    let s = path.to_string_lossy();
    s.contains("/target/debug/")
        || s.contains("/target/release/")
        || s.contains("\\target\\debug\\")
        || s.contains("\\target\\release\\")
}

/// Probe whether `dir` is genuinely writable by the current user (respecting ACLs/SIP).
pub fn is_dir_writable(dir: &Path) -> bool {
    use std::sync::atomic::{AtomicU64, Ordering};
    static PROBE_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let probe = dir.join(format!(".editor-write-probe-{}-{seq}", std::process::id()));
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// The installed `Editor.app` this executable runs from, if it can be updated in place: not a
/// development build and not App-Translocated. (Writability is checked when installing, so
/// locating never touches the disk beyond resolving the executable.)
pub fn locate_app() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot locate executable: {e}"))?;
    let canonical = fs::canonicalize(&exe).unwrap_or(exe);
    if is_dev_build_path(&canonical) {
        return Err("Running from a development build — install Editor.app to update".to_string());
    }
    let Some(app) = enclosing_app_bundle(&canonical) else {
        return Err("Running outside Editor.app — install Editor.app to enable in-app updates"
            .to_string());
    };
    if is_app_translocated(&app) {
        return Err(
            "Move Editor.app to /Applications or ~/Applications before updating".to_string(),
        );
    }
    Ok(app)
}

/// Installed `Editor.app` candidates in preference order: the bundle this executable runs from
/// (also via a `/usr/local/bin/editor` symlink), a sibling `Editor.app`, then the standard
/// install locations. Only existing bundles are returned.
pub fn installed_app_candidates() -> Vec<PathBuf> {
    let exe = std::env::current_exe()
        .ok()
        .map(|p| fs::canonicalize(&p).unwrap_or(p));
    let mut out: Vec<PathBuf> = Vec::new();
    if let Some(exe) = &exe {
        out.extend(enclosing_app_bundle(exe));
        out.extend(exe.parent().map(|d| d.join("Editor.app")));
    }
    out.push(PathBuf::from("/Applications/Editor.app"));
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from).filter(|h| h.is_absolute()) {
        out.push(home.join("Applications").join("Editor.app"));
    }
    out.retain(|p| p.is_dir());
    out.dedup();
    out
}

/// The `Editor.app` the CLI should update: `override_app` if given, else the first installed
/// candidate that is not a development build or App-Translocated.
pub fn find_app_to_update(override_app: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(p) = override_app {
        return Ok(p.to_path_buf());
    }
    installed_app_candidates()
        .into_iter()
        .find(|p| !is_dev_build_path(p) && !is_app_translocated(p))
        .ok_or_else(|| "Editor.app not found (pass --app PATH or run scripts/install-macos.sh)".to_string())
}

/// Verify and install `archive` over `app` (macOS only).
#[cfg(target_os = "macos")]
pub fn install_update_at(app: &Path, archive: &[u8], info: &editor_platform::UpdateInfo) -> Result<(), String> {
    ensure_parent_writable(app)?;
    install_tar_gz(archive, &info.sha256, &info.version, app)
}

#[cfg(not(target_os = "macos"))]
pub fn install_update_at(_app: &Path, _archive: &[u8], _info: &editor_platform::UpdateInfo) -> Result<(), String> {
    Err("automatic install is currently supported on macOS; pass --check to inspect available releases".to_string())
}

/// Fail early with an actionable message when the app's folder is not writable.
pub fn ensure_parent_writable(app: &Path) -> Result<(), String> {
    let parent = app
        .parent()
        .ok_or_else(|| "cannot resolve Editor.app parent directory".to_string())?;
    if is_dir_writable(parent) {
        Ok(())
    } else {
        Err(format!(
            "{} is not writable — run `sudo editor update` or reinstall with `--user`",
            parent.display()
        ))
    }
}

/// Atomically replace `target_app` with `staged_app` (both must be on the same filesystem).
/// If replacing fails after moving `target_app` aside, restores the previous bundle.
pub fn atomic_swap_bundle(target_app: &Path, staged_app: &Path) -> Result<(), String> {
    let parent = target_app
        .parent()
        .ok_or_else(|| "invalid target app path".to_string())?;
    let name = target_app
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("Editor.app");
    let prev_app = parent.join(format!(".{name}.old.{}", std::process::id()));
    if prev_app.exists() {
        let _ = fs::remove_dir_all(&prev_app);
    }

    let had_existing = fs::symlink_metadata(target_app).is_ok();
    if had_existing {
        fs::rename(target_app, &prev_app)
            .map_err(|e| format!("failed to move current bundle aside: {e}"))?;
    }

    if let Err(e) = fs::rename(staged_app, target_app) {
        if had_existing {
            let _ = fs::rename(&prev_app, target_app);
        }
        return Err(format!("failed to move updated bundle into place: {e}"));
    }

    if had_existing {
        let _ = fs::remove_dir_all(&prev_app);
    }
    Ok(())
}

/// Extract, cryptographically verify, code-signature verify, version-verify, and atomically
/// swap a downloaded macOS `Editor.app` `.tar.gz` archive into `target_app`.
#[cfg(target_os = "macos")]
pub fn install_tar_gz(
    archive_bytes: &[u8],
    expected_sha256: &str,
    expected_version: &str,
    target_app: &Path,
) -> Result<(), String> {
    let expected = editor_platform::update::normalize_sha256(expected_sha256)?;
    let actual = editor_platform::sha256_hex(archive_bytes);
    if actual != expected {
        return Err(format!(
            "SHA-256 mismatch (expected {}, got {})",
            &expected[..12],
            &actual[..12]
        ));
    }

    let parent = target_app
        .parent()
        .ok_or_else(|| "invalid target app path".to_string())?;
    if !is_dir_writable(parent) {
        return Err(format!("{} is not writable", parent.display()));
    }

    // Created exclusively and owner-only: never reuse (or follow a link at) a pre-existing path
    // in a possibly shared folder like /Applications.
    let staging_root = parent.join(format!(
        ".Editor.app.staging.{}.{}",
        std::process::id(),
        editor_platform::update::unix_now_secs()
    ));
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&staging_root)
            .map_err(|e| format!("failed to create staging directory: {e}"))?;
    }

    struct StagingCleanup(PathBuf);
    impl Drop for StagingCleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = StagingCleanup(staging_root.clone());

    let archive_path = staging_root.join("update.tar.gz");
    fs::write(&archive_path, archive_bytes)
        .map_err(|e| format!("failed to write staged archive: {e}"))?;

    let tar_status = Command::new("/usr/bin/tar")
        .args(["-xzf"])
        .arg(&archive_path)
        .arg("-C")
        .arg(&staging_root)
        .status()
        .map_err(|e| format!("failed to run tar: {e}"))?;
    let _ = fs::remove_file(&archive_path);
    if !tar_status.success() {
        return Err("failed to extract update archive".to_string());
    }

    let staged_app = staging_root.join("Editor.app");
    let meta = fs::symlink_metadata(&staged_app)
        .map_err(|_| "update archive does not contain Editor.app".to_string())?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err("staged Editor.app is not a valid directory".to_string());
    }

    let staged_gui = staged_app.join("Contents/MacOS/editor-gui");
    let staged_cli = staged_app.join("Contents/MacOS/editor");
    for bin in [&staged_gui, &staged_cli] {
        let bm = fs::symlink_metadata(bin)
            .map_err(|_| format!("update bundle missing {}", bin.display()))?;
        if !bm.is_file() || bm.file_type().is_symlink() {
            return Err(format!("invalid binary in update bundle: {}", bin.display()));
        }
    }

    // Verify bundle code signature integrity.
    let cs = Command::new("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict"])
        .arg(&staged_app)
        .output()
        .map_err(|e| format!("failed to invoke codesign: {e}"))?;
    if !cs.status.success() {
        return Err("update bundle failed code signature verification".to_string());
    }

    // If the currently installed app has a Developer ID TeamIdentifier, require the update
    // to match it (allows ad-hoc -> ad-hoc and ad-hoc -> Developer ID, blocks downgrade).
    if target_app.exists() {
        if let Some(cur_team) = codesign_team_id(target_app) {
            let new_team = codesign_team_id(&staged_app);
            if new_team.as_deref() != Some(cur_team.as_str()) {
                return Err("update bundle signing team does not match installed app".to_string());
            }
        }
    }

    // Smoke-test the staged binary and verify it reports the expected version before swapping!
    let ver_out = Command::new(&staged_cli)
        .arg("--version")
        .output()
        .map_err(|e| format!("failed to execute staged CLI: {e}"))?;
    if !ver_out.status.success() {
        return Err("staged binary failed version self-check".to_string());
    }
    let ver_stdout = String::from_utf8_lossy(&ver_out.stdout);
    let norm_expected = expected_version.trim_start_matches('v');
    let expected_needle = format!("\"version\":\"{norm_expected}\"");
    if !ver_stdout.contains(&expected_needle) {
        return Err(format!(
            "staged bundle version does not match manifest ({expected_version})"
        ));
    }

    atomic_swap_bundle(target_app, &staged_app)?;

    // Best-effort refresh of macOS LaunchServices metadata.
    let _ = Command::new(
        "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister",
    )
    .args(["-f"])
    .arg(target_app)
    .status();

    Ok(())
}

#[cfg(target_os = "macos")]
fn codesign_team_id(app_path: &Path) -> Option<String> {
    let out = std::process::Command::new("/usr/bin/codesign")
        .args(["-dvv"])
        .arg(app_path)
        .output()
        .ok()?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    for line in stderr.lines() {
        if let Some(rest) = line.strip_prefix("TeamIdentifier=") {
            let t = rest.trim();
            if !t.is_empty() && t != "not set" {
                return Some(t.to_string());
            }
        }
    }
    None
}

/// Spawn a detached helper that waits for the current process to exit, then launches `app_bundle`.
#[cfg(target_os = "macos")]
pub fn schedule_relaunch(app_bundle: &Path) -> Result<(), String> {
    let pid = std::process::id().to_string();
    std::process::Command::new("/bin/sh")
        .args([
            "-c",
            "while kill -0 \"$1\" 2>/dev/null; do sleep 0.1; done; /usr/bin/open -n \"$2\"",
            "_",
        ])
        .arg(&pid)
        .arg(app_bundle)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to schedule relaunch: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundle_guards_and_atomic_swap_work_cleanly() {
        assert_eq!(
            enclosing_app_bundle(Path::new("/Applications/Editor.app/Contents/MacOS/editor")),
            Some(PathBuf::from("/Applications/Editor.app"))
        );
        assert_eq!(enclosing_app_bundle(Path::new("/usr/local/bin/editor")), None);
        assert!(is_app_translocated(Path::new(
            "/private/var/folders/xx/AppTranslocation/1234/d/Editor.app"
        )));
        assert!(is_dev_build_path(Path::new(
            "/mock/project/target/release/Editor.app"
        )));
        assert!(!is_dev_build_path(Path::new("/Applications/Editor.app")));

        let root = std::env::temp_dir().join(format!("editor_swap_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let cur = root.join("Editor.app");
        let staged = root.join(".Editor.app.new");
        fs::create_dir_all(&cur).unwrap();
        fs::create_dir_all(&staged).unwrap();
        fs::write(cur.join("ver.txt"), "0.2.0").unwrap();
        fs::write(staged.join("ver.txt"), "0.3.0").unwrap();

        atomic_swap_bundle(&cur, &staged).unwrap();
        assert_eq!(fs::read_to_string(cur.join("ver.txt")).unwrap(), "0.3.0");
        assert!(!staged.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn https_get_enforces_url_allowlist_before_spawning() {
        assert!(!resolve_curl_binary().is_empty());
        assert!(https_get("http://github.com/builduseful/editor", 1024).is_err());
        assert!(https_get("file:///etc/passwd", 1024).is_err());
        assert!(https_get("https://evil.example/release.json", 1024).is_err());
        assert!(https_get("--config=/tmp/evil", 1024).is_err());
    }

}
