//! Single source of truth for editor-owned sibling files (atomic-write temps, copy-on-write
//! save temps, and advisory lockfiles). Writers create names here and file-change filters
//! recognise them here, so the two can never drift apart.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Purpose of an editor-owned temporary sibling file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TempKind {
    /// Atomic write-then-rename temp.
    Write,
    /// Copy-on-write clone patched in place, then renamed over the target.
    Clone,
    /// Clone whose tail is rewritten, then renamed over the target.
    Tail,
}

impl TempKind {
    const ALL: [TempKind; 3] = [TempKind::Write, TempKind::Clone, TempKind::Tail];

    fn marker(self) -> &'static str {
        match self {
            TempKind::Write => ".editor-tmp-",
            TempKind::Clone => ".editor-cow-",
            TempKind::Tail => ".editor-tail-",
        }
    }
}

const LOCK_SUFFIX: &str = ".editor.lock";

/// Unique hidden sibling of `target`: `.{name}.editor-{kind}-{pid}-{nanos}-{seq}`.
/// The name prefix is capped at 80 bytes so the result stays well under `NAME_MAX`.
pub fn temp_sibling(target: &Path, kind: TempKind) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let raw = target.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let mut end = raw.len().min(80);
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    let base = if end == 0 { "file" } else { &raw[..end] };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(
        ".{base}{}{}-{nanos}-{seq}",
        kind.marker(),
        std::process::id()
    ))
}

/// Advisory lockfile path for `target`: `{target}.editor.lock`.
pub fn lock_path(target: &Path) -> PathBuf {
    let mut os = target.as_os_str().to_os_string();
    os.push(LOCK_SUFFIX);
    PathBuf::from(os)
}

/// Whether a file name is one of the editor's own temporaries or lockfiles.
pub fn is_editor_temp(name: &str) -> bool {
    name.ends_with(LOCK_SUFFIX) || TempKind::ALL.iter().any(|k| name.contains(k.marker()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_names_are_recognised_and_unique() {
        let target = Path::new("/w/src/main.rs");
        for kind in TempKind::ALL {
            let a = temp_sibling(target, kind);
            let b = temp_sibling(target, kind);
            assert_ne!(a, b);
            assert_eq!(a.parent(), target.parent());
            assert!(is_editor_temp(a.file_name().unwrap().to_str().unwrap()));
        }
        let lock = lock_path(target);
        assert_eq!(lock, Path::new("/w/src/main.rs.editor.lock"));
        assert!(is_editor_temp(lock.file_name().unwrap().to_str().unwrap()));
        assert!(!is_editor_temp("main.rs"));
        assert!(!is_editor_temp("editor-tmp.md"));
    }

    #[test]
    fn long_and_multibyte_names_stay_bounded() {
        let long = "é".repeat(200);
        let p = temp_sibling(&Path::new("/w").join(&long), TempKind::Write);
        assert!(p.file_name().unwrap().len() < 200);
    }
}
