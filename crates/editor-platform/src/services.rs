//! `Services`: OS capabilities usable from any thread, implemented once for every OS in
//! `editor-os`. The app holds `Option<Arc<dyn Services>>`; `None` (headless tests, snapshots)
//! keeps everything deterministic and offline.

use crate::update::UpdateInfo;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// An installed app the updater can replace, and the release asset keys that fit this build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateTarget {
    pub app: PathBuf,
    /// Candidate release asset keys in preference order (e.g. `macos-universal`, `macos-arm64`).
    pub asset_keys: &'static [&'static str],
}

pub trait Services: Send + Sync {
    /// Wake the main loop; the adapter then delivers `InputEvent::Wake`.
    fn wake(&self);
    /// HTTPS GET of an allowlisted release URL, capped at `max_bytes`.
    fn http_get(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, String>;
    /// Run `git` with portable-built `args` (see `git::status_args`); stdin and stderr closed,
    /// stdout capped at `max_stdout` (`None` past the cap, on failure, or without git).
    fn git(&self, args: &[OsString], max_stdout: usize) -> Option<Vec<u8>>;
    /// Show `path` in the system file manager.
    fn reveal(&self, path: &Path) -> Result<(), String>;
    /// Open an `http(s)` URL in the default browser. Callers validate with
    /// `is_safe_external_url`; implementations check again.
    fn open_url(&self, url: &str) -> Result<(), String>;
    /// The installed app this process can update in place.
    fn update_target(&self) -> Result<UpdateTarget, String> {
        Err("In-app updates are not available on this system".to_string())
    }
    /// Verify `archive` against `info` and swap it in for `target.app`.
    fn install_update(
        &self,
        _target: &UpdateTarget,
        _archive: &[u8],
        _info: &UpdateInfo,
    ) -> Result<(), String> {
        Err("In-app updates are not available on this system".to_string())
    }
    /// Launch `target.app` once this process has exited.
    fn relaunch_after_exit(&self, _target: &UpdateTarget) {}
}

type HttpFn = dyn Fn(&str, usize) -> Result<Vec<u8>, String> + Send + Sync;

/// Recording `Services` for headless tests: no network, no processes.
#[derive(Default)]
pub struct FakeServices {
    pub http: Option<Box<HttpFn>>,
    pub update_target: Option<UpdateTarget>,
    pub log: Mutex<FakeServicesLog>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FakeServicesLog {
    pub wakes: u64,
    pub revealed: Vec<PathBuf>,
    pub opened_urls: Vec<String>,
    pub installed: Vec<String>,
    pub relaunched: Option<PathBuf>,
}

impl FakeServices {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn log(&self) -> FakeServicesLog {
        self.log.lock().unwrap().clone()
    }
}

impl Services for FakeServices {
    fn wake(&self) {
        self.log.lock().unwrap().wakes += 1;
    }
    fn http_get(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
        match &self.http {
            Some(f) => f(url, max_bytes),
            None => Err("offline".to_string()),
        }
    }
    fn git(&self, _args: &[OsString], _max_stdout: usize) -> Option<Vec<u8>> {
        None
    }
    fn reveal(&self, path: &Path) -> Result<(), String> {
        self.log.lock().unwrap().revealed.push(path.to_path_buf());
        Ok(())
    }
    fn open_url(&self, url: &str) -> Result<(), String> {
        if !crate::is_safe_external_url(url) {
            return Err("Only http:// and https:// URLs can be opened".to_string());
        }
        self.log.lock().unwrap().opened_urls.push(url.to_string());
        Ok(())
    }
    fn update_target(&self) -> Result<UpdateTarget, String> {
        self.update_target
            .clone()
            .ok_or_else(|| "In-app updates are not available on this system".to_string())
    }
    fn install_update(
        &self,
        _target: &UpdateTarget,
        _archive: &[u8],
        info: &UpdateInfo,
    ) -> Result<(), String> {
        self.log.lock().unwrap().installed.push(info.version.clone());
        Ok(())
    }
    fn relaunch_after_exit(&self, target: &UpdateTarget) {
        self.log.lock().unwrap().relaunched = Some(target.app.clone());
    }
}
