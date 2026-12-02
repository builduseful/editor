//! `StdFileSystem`: the `FileSystem` contract over `std::fs`, with copy-on-write clones where
//! the OS offers them (APFS `clonefile`).

use editor_platform::{
    lock_path, temp_sibling, DirEntry, EntryKind, FileHandle, FileLock, FileRev, FileStat,
    FileSystem, FsError, FsResult, TempKind,
};
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// Drop the Windows verbatim prefix (`\\?\`, `\\?\UNC\`) that `std::fs::canonicalize` adds, so
/// canonical paths compare, display and paste like ordinary ones. std re-adds it internally when
/// a long path needs it. Pure string logic: a no-op for any path without the prefix.
pub(crate) fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    let Some(s) = path.to_str() else {
        return path;
    };
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path
    }
}

#[derive(Debug, Default)]
pub struct StdFileSystem;

struct StdFileHandle {
    file: File,
    len: u64,
    path: PathBuf,
}

fn map_io_err(path: &Path, err: io::Error) -> FsError {
    match err.kind() {
        io::ErrorKind::NotFound => FsError::NotFound(path.to_path_buf()),
        io::ErrorKind::AlreadyExists => FsError::AlreadyExists(path.to_path_buf()),
        io::ErrorKind::PermissionDenied => FsError::PermissionDenied(path.to_path_buf()),
        _ => FsError::Io(format!("{}: {}", path.display(), err)),
    }
}

fn metadata_to_stat(meta: &std::fs::Metadata) -> FileStat {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mtime_ns = (meta.mtime() as u64)
            .wrapping_mul(1_000_000_000)
            .wrapping_add(meta.mtime_nsec() as u64);
        let ctime_ns = (meta.ctime() as u64)
            .wrapping_mul(1_000_000_000)
            .wrapping_add(meta.ctime_nsec() as u64);
        FileStat {
            rev: FileRev {
                dev: meta.dev(),
                ino: meta.ino(),
                size: meta.len(),
                mtime_ns,
                ctime_ns,
            },
            mode: meta.mode(),
            is_file: meta.file_type().is_file(),
            is_dir: meta.file_type().is_dir(),
            is_symlink: meta.file_type().is_symlink(),
        }
    }
    #[cfg(not(unix))]
    {
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        FileStat {
            rev: FileRev {
                dev: 0,
                ino: 0,
                size: meta.len(),
                mtime_ns,
                ctime_ns: mtime_ns,
            },
            mode: 0o644,
            is_file: meta.file_type().is_file(),
            is_dir: meta.file_type().is_dir(),
            is_symlink: meta.file_type().is_symlink(),
        }
    }
}

impl FileHandle for StdFileHandle {
    fn len(&self) -> u64 {
        self.len
    }

    fn stat(&self) -> FsResult<FileStat> {
        let meta = self
            .file
            .metadata()
            .map_err(|e| map_io_err(&self.path, e))?;
        Ok(metadata_to_stat(&meta))
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> FsResult<usize> {
        if buf.is_empty() || offset >= self.len {
            return Ok(0);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            loop {
                match self.file.read_at(buf, offset) {
                    Ok(n) => return Ok(n),
                    Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(map_io_err(&self.path, e)),
                }
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::FileExt;
            self.file
                .seek_read(buf, offset)
                .map_err(|e| map_io_err(&self.path, e))
        }
    }
}

impl FileSystem for StdFileSystem {
    fn open_read(&self, path: &Path) -> FsResult<Arc<dyn FileHandle>> {
        let file = File::open(path).map_err(|e| map_io_err(path, e))?;
        let fmeta = file.metadata().map_err(|e| map_io_err(path, e))?;
        if !fmeta.file_type().is_file() {
            return Err(FsError::NotRegularFile(path.to_path_buf()));
        }
        Ok(Arc::new(StdFileHandle {
            file,
            len: fmeta.len(),
            path: path.to_path_buf(),
        }))
    }

    fn read_prefix_into(
        &self,
        path: &Path,
        max_bytes: usize,
        out: &mut Vec<u8>,
    ) -> FsResult<Option<u64>> {
        use std::io::Read;
        let mut file = File::open(path).map_err(|e| map_io_err(path, e))?;
        let fmeta = file.metadata().map_err(|e| map_io_err(path, e))?;
        if !fmeta.file_type().is_file() {
            return Ok(None);
        }
        let total = fmeta.len();
        let to_read = (total as usize).min(max_bytes);
        if out.len() < to_read {
            out.resize(to_read, 0);
        }
        let mut got = 0usize;
        while got < to_read {
            match file.read(&mut out[got..to_read]) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(map_io_err(path, e)),
            }
        }
        out.truncate(got);
        Ok(Some(total))
    }

    fn stat(&self, path: &Path) -> FsResult<FileStat> {
        let meta = std::fs::metadata(path).map_err(|e| map_io_err(path, e))?;
        Ok(metadata_to_stat(&meta))
    }

    fn canonicalize(&self, path: &Path) -> FsResult<PathBuf> {
        let resolved = if path.exists() {
            std::fs::canonicalize(path).map_err(|e| map_io_err(path, e))
        } else if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
            let resolved_parent = if parent.as_os_str().is_empty() {
                let cwd = std::env::current_dir().map_err(|e| map_io_err(path, e))?;
                std::fs::canonicalize(&cwd).unwrap_or(cwd)
            } else {
                std::fs::canonicalize(parent).map_err(|e| map_io_err(parent, e))?
            };
            Ok(resolved_parent.join(name))
        } else {
            Err(FsError::NotFound(path.to_path_buf()))
        };
        resolved.map(strip_verbatim_prefix)
    }

    fn read_dir(&self, path: &Path) -> FsResult<Vec<DirEntry>> {
        let rd = std::fs::read_dir(path).map_err(|e| map_io_err(path, e))?;
        let mut entries = Vec::new();
        for item in rd {
            let entry = match item {
                Ok(e) => e,
                Err(_) => continue,
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            let full = entry.path();
            let ft = match entry.file_type() {
                Ok(ft) => ft,
                Err(_) => continue,
            };
            let kind = if ft.is_symlink() {
                EntryKind::Symlink
            } else if ft.is_dir() {
                EntryKind::Directory
            } else if ft.is_file() {
                EntryKind::File
            } else {
                EntryKind::Other
            };
            entries.push(DirEntry {
                name,
                path: full,
                kind,
            });
        }
        // Deterministic ordering: directories first, then ASCII case-insensitive name (zero-alloc), then byte name.
        entries.sort_unstable_by(|a, b| {
            let a_dir = a.kind == EntryKind::Directory;
            let b_dir = b.kind == EntryKind::Directory;
            b_dir
                .cmp(&a_dir)
                .then_with(|| {
                    a.name
                        .bytes()
                        .map(|c| c.to_ascii_lowercase())
                        .cmp(b.name.bytes().map(|c| c.to_ascii_lowercase()))
                })
                .then_with(|| a.name.cmp(&b.name))
        });
        Ok(entries)
    }

    fn write_atomic(
        &self,
        path: &Path,
        private: bool,
        write_fn: &mut dyn FnMut(&mut dyn io::Write) -> io::Result<()>,
    ) -> FsResult<FileStat> {
        let existing_perms = if private {
            None
        } else {
            std::fs::metadata(path).ok().map(|m| m.permissions())
        };
        let tmp_path = temp_sibling(path, TempKind::Write);
        let mut opts = OpenOptions::new();
        // `create_new` (O_EXCL) never follows a planted symlink at the temp name.
        opts.write(true).create_new(true);
        // Owner-only until the write is complete: replacing a private file (`~/.netrc`) must
        // never leave its new contents readable by other users, even briefly. Existing files
        // get their own permissions back below; new non-private files keep the umask default.
        #[cfg(unix)]
        if private || existing_perms.is_some() {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = private;
        let mut f = opts
            .open(&tmp_path)
            .map_err(|e| map_io_err(path, e))?;
        let write_result = (|| -> io::Result<()> {
            {
                let mut writer = io::BufWriter::with_capacity(64 * 1024, &mut f);
                write_fn(&mut writer)?;
                io::Write::flush(&mut writer)?;
            }
            if let Some(perms) = existing_perms {
                let _ = f.set_permissions(perms);
            }
            f.sync_data()?;
            Ok(())
        })();
        drop(f);

        if let Err(err) = write_result {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(map_io_err(path, err));
        }

        #[cfg(target_os = "windows")]
        let rename_res = {
            let mut last = std::fs::rename(&tmp_path, path);
            for delay_ms in [5u64, 15, 30] {
                match &last {
                    Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                        std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                        last = std::fs::rename(&tmp_path, path);
                    }
                    _ => break,
                }
            }
            last
        };
        #[cfg(not(target_os = "windows"))]
        let rename_res = std::fs::rename(&tmp_path, path);

        if let Err(err) = rename_res {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(map_io_err(path, err));
        }

        // Best-effort parent directory fsync for durability.
        #[cfg(unix)]
        if let Some(parent) = path.parent() {
            if let Ok(dir) = File::open(parent) {
                let _ = dir.sync_all();
            }
        }

        self.stat(path)
    }

    fn write_in_place(
        &self,
        path: &Path,
        ranges: &[(u64, &[u8])],
        new_len: Option<u64>,
    ) -> FsResult<FileStat> {
        let file = OpenOptions::new()
            .write(true)
            .open(path)
            .map_err(|e| map_io_err(path, e))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            for (offset, data) in ranges {
                let mut written = 0;
                while written < data.len() {
                    let n = match file.write_at(&data[written..], offset + written as u64) {
                        Ok(n) => n,
                        Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) => return Err(map_io_err(path, e)),
                    };
                    if n == 0 {
                        return Err(FsError::Io("short write_at".into()));
                    }
                    written += n;
                }
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::FileExt;
            for (offset, data) in ranges {
                let mut written = 0;
                while written < data.len() {
                    let n = file
                        .seek_write(&data[written..], offset + written as u64)
                        .map_err(|e| map_io_err(path, e))?;
                    if n == 0 {
                        return Err(FsError::Io("short seek_write".into()));
                    }
                    written += n;
                }
            }
        }
        if let Some(len) = new_len {
            file.set_len(len).map_err(|e| map_io_err(path, e))?;
        }
        file.sync_data().map_err(|e| map_io_err(path, e))?;
        let meta = file.metadata().map_err(|e| map_io_err(path, e))?;
        Ok(metadata_to_stat(&meta))
    }

    fn clone_file(&self, src: &Path, dst: &Path) -> FsResult<()> {
        clone_file(src, dst)
    }

    fn create_dir(&self, path: &Path, private: bool) -> FsResult<()> {
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        #[cfg(not(unix))]
        let _ = private;
        match builder.create(path) {
            Err(e) if private && e.kind() == std::io::ErrorKind::AlreadyExists => {
                // Tighten an existing real directory we own (never follow a symlink).
                #[cfg(unix)]
                {
                    use std::os::unix::fs::{MetadataExt, PermissionsExt};
                    if let Ok(meta) = std::fs::symlink_metadata(path) {
                        let ours = meta.uid() == crate::ipc::current_uid();
                        if meta.is_dir() && ours && meta.mode() & 0o077 != 0 {
                            let _ = std::fs::set_permissions(
                                path,
                                std::fs::Permissions::from_mode(0o700),
                            );
                        }
                    }
                }
                Err(map_io_err(path, e))
            }
            other => other.map_err(|e| map_io_err(path, e)),
        }
    }

    fn rename(&self, from: &Path, to: &Path) -> FsResult<()> {
        std::fs::rename(from, to).map_err(|e| map_io_err(to, e))
    }

    fn remove_file(&self, path: &Path) -> FsResult<()> {
        std::fs::remove_file(path).map_err(|e| map_io_err(path, e))
    }

    fn remove_dir(&self, path: &Path) -> FsResult<()> {
        std::fs::remove_dir(path).map_err(|e| map_io_err(path, e))
    }

    fn remove_dir_all(&self, path: &Path) -> FsResult<()> {
        std::fs::remove_dir_all(path).map_err(|e| map_io_err(path, e))
    }

    fn lock_file(&self, path: &Path) -> FsResult<FileLock> {
        let lock_path = lock_path(path);
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
            .map_err(|e| {
                if e.kind() == io::ErrorKind::AlreadyExists {
                    FsError::Locked(path.to_path_buf())
                } else {
                    map_io_err(&lock_path, e)
                }
            })?;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let _ = io::Write::write_all(&mut f, format!("pid={}\nts={}\n", std::process::id(), nanos).as_bytes());
        drop(f);
        Ok(FileLock::new(move || {
            let _ = std::fs::remove_file(&lock_path);
        }))
    }
}


/// Whether only the owner can access `path` (`Some(true)` for `0700`/`0600`), or `None` where
/// the OS has no Unix permission bits.
pub fn is_owner_only(path: &Path) -> Option<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path).ok()?.permissions().mode();
        Some(mode & 0o077 == 0)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// APFS copy-on-write clone: O(1) regardless of file size. `dst` must not exist.
#[cfg(target_os = "macos")]
fn clone_file(src: &Path, dst: &Path) -> FsResult<()> {
    use std::ffi::CString;
    use std::os::raw::{c_char, c_int};
    use std::os::unix::ffi::OsStrExt;
    extern "C" {
        fn clonefile(src: *const c_char, dst: *const c_char, flags: u32) -> c_int;
    }
    let cstr = |p: &Path| {
        CString::new(p.as_os_str().as_bytes())
            .map_err(|_| FsError::Io("path contains a NUL byte".into()))
    };
    let (s, d) = (cstr(src)?, cstr(dst)?);
    // SAFETY: both pointers are valid NUL-terminated strings that outlive the call.
    if unsafe { clonefile(s.as_ptr(), d.as_ptr(), 0) } == 0 {
        Ok(())
    } else {
        Err(FsError::Unsupported(io::Error::last_os_error().to_string()))
    }
}

#[cfg(not(target_os = "macos"))]
fn clone_file(_src: &Path, _dst: &Path) -> FsResult<()> {
    Err(FsError::Unsupported("clone_file not supported".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use editor_platform::ensure_private_dir;

    #[test]
    fn verbatim_prefix_is_stripped() {
        let strip = |s: &str| strip_verbatim_prefix(PathBuf::from(s));
        assert_eq!(strip(r"\\?\C:\src\main.rs"), PathBuf::from(r"C:\src\main.rs"));
        assert_eq!(strip(r"\\?\UNC\server\share\f.txt"), PathBuf::from(r"\\server\share\f.txt"));
        assert_eq!(strip(r"C:\plain\path.rs"), PathBuf::from(r"C:\plain\path.rs"));
        assert_eq!(strip("/workspace/src/main.rs"), PathBuf::from("/workspace/src/main.rs"));
    }

    #[test]
    fn std_private_files_and_dirs_are_owner_only_from_creation() {
        let fs = StdFileSystem;
        let root = std::env::temp_dir().join(format!("editor-fs-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("state").join("sub");
        ensure_private_dir(&fs, &dir).unwrap();
        let file = dir.join("s.bin");
        fs.write_atomic(&file, true, &mut |w| w.write_all(b"secret")).unwrap();
        // Replacing keeps it private and leaves no temp siblings behind.
        fs.write_atomic(&file, true, &mut |w| w.write_all(b"secret2")).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"secret2");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        for p in [&file, &dir, &root.join("state")] {
            assert_ne!(is_owner_only(p), Some(false), "{p:?}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&file), 0o600);
            assert_eq!(mode(&dir), 0o700);
        }
        fs.remove_file(&file).unwrap();
        fs.remove_dir(&dir).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Replacing a file never exposes its new contents through a more permissive temp: the
    /// temp is owner-only while written, and the original mode is restored on the result.
    #[cfg(unix)]
    #[test]
    fn replacing_a_file_writes_through_an_owner_only_temp_and_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let fs = StdFileSystem;
        let root = std::env::temp_dir().join(format!("editor-temp-mode-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        for original in [0o600, 0o640, 0o644, 0o755] {
            let file = root.join(format!("f{original:o}"));
            std::fs::write(&file, "old").unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(original)).unwrap();
            let dir = root.clone();
            fs.write_atomic(&file, false, &mut |w| {
                // Mid-write: the only other entry in the directory is our temp.
                for e in std::fs::read_dir(&dir).unwrap().flatten() {
                    if e.file_name().to_string_lossy().contains("editor-tmp") {
                        assert_eq!(mode(&e.path()), 0o600, "temp for {original:o}");
                    }
                }
                w.write_all(b"new")
            })
            .unwrap();
            assert_eq!(std::fs::read(&file).unwrap(), b"new");
            assert_eq!(mode(&file), original);
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn existing_private_dirs_are_tightened_but_symlinks_never_followed() {
        use std::os::unix::fs::PermissionsExt;
        let fs = StdFileSystem;
        let root = std::env::temp_dir().join(format!("editor-tighten-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let loose = root.join("loose");
        std::fs::create_dir_all(&loose).unwrap();
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o755)).unwrap();
        ensure_private_dir(&fs, &loose).unwrap();
        assert_eq!(mode(&loose), 0o700, "an existing state dir is made owner-only again");

        // A symlink to someone else's directory is never chmod-ed through.
        let target = root.join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let _ = ensure_private_dir(&fs, &link);
        assert_eq!(mode(&target), 0o755);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn clone_is_exact_or_cleanly_unsupported() {
        let fs = StdFileSystem;
        let root = std::env::temp_dir().join(format!("editor-clone-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        fs.create_dir(&root, true).unwrap();
        let (a, b) = (root.join("a.txt"), root.join("b.txt"));
        fs.write_atomic(&a, false, &mut |w| w.write_all(b"hello")).unwrap();
        match fs.clone_file(&a, &b) {
            Ok(()) => assert_eq!(std::fs::read(&b).unwrap(), b"hello"),
            Err(FsError::Unsupported(_)) => assert!(fs.stat(&b).is_err()),
            Err(e) => panic!("unexpected {e:?}"),
        }
        // Never clobbers an existing destination.
        if fs.stat(&b).is_ok() {
            assert!(fs.clone_file(&a, &b).is_err());
        }
        std::fs::remove_dir_all(&root).unwrap();
    }
}
