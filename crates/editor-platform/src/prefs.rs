//! Portable preferences: a small key/value map persisted as `<state_dir>/prefs` through
//! `FileSystem` (owner-only, atomically replaced). Writes are batched by the app: `set` only
//! marks the map dirty, and the app flushes ~1 s after the last change and on focus loss,
//! hide and exit.

use crate::fs::{ensure_private_dir, FileSystem, FsError};
use crate::ipc::{escape_field, unescape_field};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const PREFS_FILE_NAME: &str = "prefs";
const HEADER: &str = "editor-prefs 1";
/// Delay between the last change and the batched write.
pub const PREFS_FLUSH_DELAY_MS: u64 = 1_000;
/// After a failed write, wait this long before trying again.
const PREFS_RETRY_MS: u64 = 30_000;
/// Larger files are ignored (never loaded into memory).
const MAX_PREFS_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Prefs {
    values: BTreeMap<String, String>,
    /// When the next write is due (`None` = nothing to write).
    flush_at_ms: Option<u64>,
}

/// Outcome of reading the prefs file.
#[derive(Debug, PartialEq, Eq)]
pub enum PrefsLoad {
    Loaded(Prefs),
    /// No file yet (first run): callers may import legacy settings.
    Missing,
    /// Present but unreadable or oversized: start empty, never import over it.
    Unreadable,
}

fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

impl Prefs {
    pub fn path(state_dir: &Path) -> PathBuf {
        state_dir.join(PREFS_FILE_NAME)
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.values.get(key).map(String::as_str)
    }

    /// Store `value`; a real change schedules a write `PREFS_FLUSH_DELAY_MS` after `now_ms`.
    pub fn set(&mut self, key: &str, value: &str, now_ms: u64) {
        if !valid_key(key) || self.get(key) == Some(value) {
            return;
        }
        self.values.insert(key.to_string(), value.to_string());
        self.flush_at_ms = Some(now_ms + PREFS_FLUSH_DELAY_MS);
    }

    pub fn is_dirty(&self) -> bool {
        self.flush_at_ms.is_some()
    }

    /// When the batched write is due.
    pub fn flush_due_ms(&self) -> Option<u64> {
        self.flush_at_ms
    }

    pub fn encode(&self) -> String {
        let mut out = String::from(HEADER);
        out.push('\n');
        for (k, v) in &self.values {
            out.push_str(k);
            out.push('\t');
            out.push_str(&escape_field(v));
            out.push('\n');
        }
        out
    }

    /// Lenient: malformed lines and invalid keys are skipped; a wrong header yields nothing.
    pub fn decode(text: &str) -> Self {
        let mut lines = text.lines();
        let mut values = BTreeMap::new();
        if lines.next() == Some(HEADER) {
            for line in lines {
                if let Some((k, v)) = line.split_once('\t') {
                    if valid_key(k) {
                        values.insert(k.to_string(), unescape_field(v));
                    }
                }
            }
        }
        Self {
            values,
            flush_at_ms: None,
        }
    }

    pub fn load(fs: &dyn FileSystem, state_dir: &Path) -> PrefsLoad {
        let mut buf = Vec::new();
        match fs.read_prefix_into(&Self::path(state_dir), MAX_PREFS_BYTES + 1, &mut buf) {
            Err(FsError::NotFound(_)) => PrefsLoad::Missing,
            Ok(Some(_)) if buf.len() <= MAX_PREFS_BYTES => match std::str::from_utf8(&buf) {
                Ok(text) => PrefsLoad::Loaded(Self::decode(text)),
                Err(_) => PrefsLoad::Unreadable,
            },
            _ => PrefsLoad::Unreadable,
        }
    }

    /// Write now if dirty. On failure the write is retried after `PREFS_RETRY_MS`.
    pub fn flush(&mut self, fs: &dyn FileSystem, state_dir: &Path, now_ms: u64) -> Result<(), String> {
        if !self.is_dirty() {
            return Ok(());
        }
        let text = self.encode();
        let result = ensure_private_dir(fs, state_dir)
            .and_then(|()| {
                fs.write_atomic(&Self::path(state_dir), true, &mut |w| w.write_all(text.as_bytes()))
            })
            .map(|_| ())
            .map_err(|e| format!("Could not save preferences: {e}"));
        self.flush_at_ms = match result {
            Ok(()) => None,
            Err(_) => Some(now_ms + PREFS_RETRY_MS),
        };
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MemoryFileSystem;

    #[test]
    fn round_trips_any_value_and_batches_writes() {
        let fs = MemoryFileSystem::new();
        let dir = Path::new("/state");
        assert_eq!(Prefs::load(&fs, dir), PrefsLoad::Missing);

        let mut p = Prefs::default();
        p.set("Theme", "dark", 100);
        p.set("FolderSessions", "a\tb\nc\\d", 200);
        p.set("bad key", "x", 300);
        assert_eq!(p.flush_due_ms(), Some(200 + PREFS_FLUSH_DELAY_MS));
        p.flush(&fs, dir, 1_200).unwrap();
        assert!(!p.is_dirty());

        // Unchanged values never schedule a write.
        p.set("Theme", "dark", 2_000);
        assert!(!p.is_dirty());

        let PrefsLoad::Loaded(back) = Prefs::load(&fs, dir) else {
            panic!("prefs must load back");
        };
        assert_eq!(back.get("Theme"), Some("dark"));
        assert_eq!(back.get("FolderSessions"), Some("a\tb\nc\\d"));
        assert_eq!(back.get("bad key"), None);
        assert_eq!(back, Prefs { flush_at_ms: None, ..p });
    }

    #[test]
    fn foreign_or_corrupt_files_are_ignored() {
        assert_eq!(Prefs::decode("something else\nTheme\tdark\n"), Prefs::default());
        let fs = MemoryFileSystem::new();
        fs.add_file("/s/prefs", vec![0xff, 0xfe]);
        assert_eq!(Prefs::load(&fs, Path::new("/s")), PrefsLoad::Unreadable);
    }
}
