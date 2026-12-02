//! Lightweight, OS-agnostic, zero-idle-CPU Git awareness (`std` only).
//!
//! Design:
//! - Repo discovery (`discover_repo`) and branch detection (`read_branch_label`) are 100%
//!   pure Rust file reads (`< 50 µs`, zero subprocesses, works even without `git` installed,
//!   supports normal repos, worktrees, and submodules).
//! - Working-tree file status (`query_status`) and `HEAD` file baseline (`read_head_file`)
//!   run `git --no-optional-locks` (arguments built here, executed by `Services::git`) so
//!   `editor` NEVER races with the user's own `git commit`/`rebase` over `.git/index.lock`.
//! - Callers run `query_status` / `read_head_file` on short-lived background threads strictly
//!   in response to OS events (folder open, file open, save, focus, `FsChanged`) — zero timers.

use crate::fs::{FileSystem, FsError};
use crate::services::Services;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Maximum file size fetched from `git show HEAD:<rel>` for live gutter diff (2 MiB).
pub const MAX_GIT_HEAD_FILE_BYTES: usize = 2 * 1024 * 1024;

/// Largest `.git` metadata file read (`HEAD`, `config`, `gitdir:` pointers). Real ones are tiny;
/// anything bigger is hostile or corrupt and is treated as unreadable (untrusted for config).
const MAX_GIT_META_BYTES: usize = 1024 * 1024;

/// Outcome of reading a small `.git` metadata file.
enum Meta {
    Missing,
    /// Exists but is too large, not a regular file, or unreadable.
    Unreadable,
    Text(String),
}

fn read_meta(fs: &dyn FileSystem, path: &Path) -> Meta {
    let mut buf = Vec::new();
    match fs.read_prefix_into(path, MAX_GIT_META_BYTES + 1, &mut buf) {
        Err(FsError::NotFound(_)) => Meta::Missing,
        Ok(Some(_)) if buf.len() <= MAX_GIT_META_BYTES => {
            // Git config is bytes; lossy decoding keeps every ASCII keyword visible to checks.
            Meta::Text(String::from_utf8_lossy(&buf).into_owned())
        }
        _ => Meta::Unreadable,
    }
}

fn read_meta_text(fs: &dyn FileSystem, path: &Path) -> Option<String> {
    match read_meta(fs, path) {
        Meta::Text(t) => Some(t),
        _ => None,
    }
}

fn exists(fs: &dyn FileSystem, path: &Path) -> bool {
    fs.stat(path).is_ok()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitRepo {
    /// Canonicalized working-tree root directory containing `.git`.
    pub workdir: PathBuf,
    /// Resolved `.git` metadata directory (handles both normal dirs and worktree `gitdir:` files).
    pub git_dir: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GitFileStatus {
    Modified,
    Added,
    Untracked,
    Conflicted,
}

#[derive(Debug, Clone, Default)]
pub struct GitStatusMap {
    pub files: HashMap<PathBuf, GitFileStatus>,
    /// Ancestor directories containing at least one modified/untracked/conflicted file.
    pub dirty_dirs: HashSet<PathBuf>,
}

impl GitStatusMap {
    pub fn file_status(&self, path: &Path) -> Option<GitFileStatus> {
        self.files.get(path).copied()
    }

    pub fn dir_has_changes(&self, dir: &Path) -> bool {
        self.dirty_dirs.contains(dir)
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

/// Bounded multi-repo Git status cache (at most 4 active repositories).
///
/// Handles single repos, monorepo subdirectories, nested repos/submodules, and multi-repo parent
/// workspaces cleanly by resolving every lookup to the deepest enclosing cached repository.
#[derive(Debug, Clone, Default)]
pub struct GitStatusCache {
    repos: Vec<(PathBuf, GitStatusMap)>,
}

const MAX_CACHED_GIT_REPOS: usize = 4;

impl GitStatusCache {
    pub fn is_empty(&self) -> bool {
        self.repos.is_empty()
    }

    pub fn clear(&mut self) {
        self.repos.clear();
    }

    pub fn contains_repo(&self, workdir: &Path) -> bool {
        self.repos.iter().any(|(w, _)| w == workdir)
    }

    pub fn upsert(&mut self, workdir: PathBuf, map: GitStatusMap) {
        self.repos.retain(|(w, _)| w != &workdir);
        self.repos.insert(0, (workdir, map));
        if self.repos.len() > MAX_CACHED_GIT_REPOS {
            self.repos.truncate(MAX_CACHED_GIT_REPOS);
        }
    }

    fn deepest_for(&self, path: &Path) -> Option<&(PathBuf, GitStatusMap)> {
        self.repos
            .iter()
            .filter(|(w, _)| path.starts_with(w))
            .max_by_key(|(w, _)| w.as_os_str().len())
    }

    /// Look up the Git status of `path` using the deepest enclosing cached repository.
    pub fn file_status(&self, path: &Path) -> Option<GitFileStatus> {
        let (_, map) = self.deepest_for(path)?;
        map.file_status(path)
    }

    /// Return true if directory `dir` contains changes in its own deepest repository, is flagged
    /// as a modified submodule by an enclosing outer repository, or is a non-repo ancestor folder
    /// containing a cached dirty child repository.
    pub fn dir_has_changes(&self, dir: &Path) -> bool {
        if let Some((workdir, map)) = self.deepest_for(dir) {
            if map.dir_has_changes(dir) {
                return true;
            }
            // If `dir` is a nested repo/submodule root itself, also check whether an outer repo
            // recorded a changed submodule HEAD pointer for `dir`.
            if dir == workdir {
                if let Some((_, outer)) = self
                    .repos
                    .iter()
                    .filter(|(w, _)| w != dir && dir.starts_with(w))
                    .max_by_key(|(w, _)| w.as_os_str().len())
                {
                    if outer.file_status(dir).is_some() {
                        return true;
                    }
                }
            }
            // Also roll up any cached dirty nested repo strictly beneath `dir`.
            return self
                .repos
                .iter()
                .any(|(w, m)| w != dir && w.starts_with(dir) && !m.is_empty());
        }
        // Non-repo parent directory (e.g. multi-repo workspace folder): roll up dirty child repos.
        self.repos
            .iter()
            .any(|(w, m)| w.starts_with(dir) && !m.is_empty())
    }
}

/// Walk upward from `start` looking for a `.git` directory or worktree/submodule `.git` file.
pub fn discover_repo(fs: &dyn FileSystem, start: &Path) -> Option<GitRepo> {
    let canonical_start = fs.canonicalize(start).unwrap_or_else(|_| start.to_path_buf());
    let mut cur = if fs.stat(&canonical_start).is_ok_and(|s| s.is_file) {
        canonical_start.parent()?.to_path_buf()
    } else {
        canonical_start
    };

    loop {
        let dot_git = cur.join(".git");
        if let Ok(meta) = fs.stat(&dot_git) {
            if meta.is_dir {
                return Some(GitRepo {
                    workdir: cur,
                    git_dir: dot_git,
                });
            }
            if meta.is_file {
                if let Some(raw) = read_meta_text(fs, &dot_git) {
                    if let Some(rest) = raw
                        .lines()
                        .next()
                        .and_then(|l| l.trim().strip_prefix("gitdir:"))
                    {
                        let p = PathBuf::from(rest.trim());
                        let resolved = if p.is_absolute() { p } else { cur.join(p) };
                        let git_dir = fs.canonicalize(&resolved).unwrap_or(resolved);
                        return Some(GitRepo {
                            workdir: cur,
                            git_dir,
                        });
                    }
                }
            }
        }
        if !cur.pop() {
            return None;
        }
    }
}

/// Parse `<git_dir>/HEAD` directly in pure Rust (`< 50 µs`, zero subprocesses).
/// Returns a concise status-bar label such as `"main"`, `"feat/x"`, `"6b66e84"`, or `"main (rebase)"`.
pub fn read_branch_label(fs: &dyn FileSystem, git_dir: &Path) -> Option<String> {
    let head = read_meta_text(fs, &git_dir.join("HEAD"))?;
    let mut label = parse_head_contents(&head)?;
    if exists(fs, &git_dir.join("rebase-merge")) || exists(fs, &git_dir.join("rebase-apply")) {
        label.push_str(" (rebase)");
    } else if exists(fs, &git_dir.join("MERGE_HEAD")) {
        label.push_str(" (merge)");
    } else if exists(fs, &git_dir.join("CHERRY_PICK_HEAD")) {
        label.push_str(" (cherry-pick)");
    }
    Some(label)
}

pub fn parse_head_contents(raw: &str) -> Option<String> {
    let line = raw.lines().next()?.trim();
    if line.is_empty() {
        return None;
    }
    if let Some(ref_path) = line.strip_prefix("ref:") {
        let r = ref_path.trim();
        let name = r
            .strip_prefix("refs/heads/")
            .or_else(|| r.strip_prefix("refs/tags/"))
            .unwrap_or(r);
        if name.is_empty() {
            return None;
        }
        return Some(name.to_string());
    }
    // Detached HEAD commit hash -> short 7-char prefix.
    if line.len() >= 7 && line.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(line[..7].to_string());
    }
    Some(line.to_string())
}

/// Convert `path` inside `workdir` into Git's canonical forward-slash relative path (`a/b/c.rs`).
/// `None` for paths outside `workdir`, the root itself, or anything that is not plain UTF-8
/// names (Git would otherwise be handed a lossy or `..`-escaping pathspec).
pub fn repo_relative_slash_path(fs: &dyn FileSystem, workdir: &Path, path: &Path) -> Option<String> {
    let owned_canonical: PathBuf;
    let rel = match path.strip_prefix(workdir) {
        Ok(r) => r,
        Err(_) => {
            owned_canonical = fs.canonicalize(path).ok()?;
            owned_canonical.strip_prefix(workdir).ok()?
        }
    };
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            std::path::Component::Normal(name) => parts.push(name.to_str()?),
            _ => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// Parse `git status --porcelain=v1 -z` raw NUL-delimited output into a [`GitStatusMap`].
pub fn parse_porcelain_z(workdir: &Path, bytes: &[u8]) -> GitStatusMap {
    let mut map = GitStatusMap::default();
    let mut i = 0usize;
    while i < bytes.len() {
        let end = bytes[i..]
            .iter()
            .position(|&b| b == 0)
            .map(|rel| i + rel)
            .unwrap_or(bytes.len());
        let entry = &bytes[i..end];
        i = (end + 1).min(bytes.len());

        if entry.len() < 4 || entry[2] != b' ' {
            continue;
        }
        let x = entry[0];
        let y = entry[1];
        let path_bytes = &entry[3..];

        // Renames/copies (`R` or `C` in X or Y) emit a second NUL-terminated old-path token;
        // always consume it before any UTF-8 early `continue` so subsequent records stay aligned.
        if matches!(x, b'R' | b'C') || matches!(y, b'R' | b'C') {
            if i < bytes.len() {
                let next_end = bytes[i..]
                    .iter()
                    .position(|&b| b == 0)
                    .map(|rel| i + rel)
                    .unwrap_or(bytes.len());
                i = (next_end + 1).min(bytes.len());
            }
        }

        let Ok(rel_str) = std::str::from_utf8(path_bytes) else {
            continue;
        };

        let status = classify_xy(x, y);
        let Some(status) = status else {
            continue;
        };

        let is_untracked_dir = rel_str.ends_with('/');
        let rel_trimmed = rel_str.trim_end_matches('/');
        if rel_trimmed.is_empty() {
            continue;
        }
        let mut full = workdir.to_path_buf();
        for seg in rel_trimmed.split('/') {
            if !seg.is_empty() {
                full.push(seg);
            }
        }
        map.files.insert(full.clone(), status);
        if is_untracked_dir {
            map.dirty_dirs.insert(full.clone());
        }

        // Roll up dirty indicator to ancestor directories up to `workdir`.
        let mut anc = full.parent();
        while let Some(dir) = anc {
            if !dir.starts_with(workdir) {
                break;
            }
            if !map.dirty_dirs.insert(dir.to_path_buf()) {
                break;
            }
            if dir == workdir {
                break;
            }
            anc = dir.parent();
        }
    }
    map
}

fn classify_xy(x: u8, y: u8) -> Option<GitFileStatus> {
    if matches!(
        (x, y),
        (b'U', _) | (_, b'U') | (b'A', b'A') | (b'D', b'D')
    ) {
        return Some(GitFileStatus::Conflicted);
    }
    if x == b'?' && y == b'?' {
        return Some(GitFileStatus::Untracked);
    }
    if x == b'!' && y == b'!' {
        return None;
    }
    if x == b'A' && y == b' ' {
        return Some(GitFileStatus::Added);
    }
    if x != b' ' || y != b' ' {
        return Some(GitFileStatus::Modified);
    }
    None
}

/// Config overrides that neutralise repo-controlled command execution (`core.fsmonitor` runs an
/// arbitrary program on every `git status`). `-c` takes precedence over repo-local config.
const HARDENING_ARGS: [&str; 4] = ["-c", "core.fsmonitor=false", "-c", "core.untrackedCache=false"];

/// Opening an untrusted folder must never run code. Besides the `-c` overrides above, refuse to
/// run `git` at all when the repo-local config (or `info/attributes`) could make Git spawn a
/// repo-chosen program: `[include]` / `[includeIf]` (can pull in unscanned files) and `[filter]`
/// drivers whose `clean` / `smudge` / `process` command is not exactly Git LFS's. Normal
/// repositories are unaffected; hostile ones simply get no Git decorations. Fails closed: a
/// config file that exists but cannot be read in full counts as untrusted.
pub fn repo_config_is_trusted(fs: &dyn FileSystem, workdir: &Path) -> bool {
    // No repository we can see: never let Git go looking for one on its own.
    discover_repo(fs, workdir).is_some_and(|repo| repo_is_trusted(fs, &repo))
}

/// [`repo_config_is_trusted`] for an already discovered repository. Git is then pointed at
/// exactly this repository (see [`base_args`]), so what was checked is what Git reads.
fn repo_is_trusted(fs: &dyn FileSystem, repo: &GitRepo) -> bool {
    let mut dirs = vec![repo.git_dir.clone()];
    match read_meta(fs, &repo.git_dir.join("commondir")) {
        Meta::Missing => {}
        Meta::Unreadable => return false,
        Meta::Text(raw) => {
            let p = PathBuf::from(raw.trim());
            dirs.push(if p.is_absolute() { p } else { repo.git_dir.join(p) });
        }
    }
    for dir in dirs {
        for name in ["config", "config.worktree"] {
            match read_meta(fs, &dir.join(name)) {
                Meta::Missing => {}
                Meta::Unreadable => return false,
                Meta::Text(text) if !config_text_is_trusted(&text) => return false,
                Meta::Text(_) => {}
            }
        }
        match read_meta(fs, &dir.join("info").join("attributes")) {
            Meta::Missing => {}
            Meta::Unreadable => return false,
            Meta::Text(text) if !attributes_text_is_trusted(&text) => return false,
            Meta::Text(_) => {}
        }
    }
    true
}

/// Every `filter=<driver>` in an attributes file must name Git LFS.
fn attributes_text_is_trusted(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.match_indices("filter=").all(|(i, m)| {
        let driver = &lower[i + m.len()..];
        let end = driver
            .find(|c: char| c.is_whitespace())
            .unwrap_or(driver.len());
        &driver[..end] == "lfs"
    })
}

/// The exact commands `git lfs install` writes; filters run through a shell, so anything else
/// (including extra arguments or `;`) is refused.
const LFS_FILTER_COMMANDS: [&str; 3] = [
    "git-lfs clean -- %f",
    "git-lfs smudge -- %f",
    "git-lfs filter-process",
];

/// One `section[.subsection].key = value` entry as Git itself reads it.
struct ConfigEntry {
    /// Lowercased section name (deprecated `[a.b]` headers keep the dot: `a.b`).
    section: String,
    /// Subsection exactly as written (case-sensitive), if quoted.
    subsection: Option<String>,
    /// Lowercased key.
    key: String,
    /// Value after Git's unquoting and escape processing (`None` for a bare boolean key).
    value: Option<String>,
}

/// Parse a Git config file with Git's own grammar (`config.c`): headers with quoted
/// subsections, keys on header lines, comments, quoting, escapes and backslash line
/// continuation. Returns `None` for anything Git would reject or this parser does not fully
/// understand, so callers can fail closed instead of guessing what Git would run.
fn parse_git_config(text: &str) -> Option<Vec<ConfigEntry>> {
    // Git skips a UTF-8 BOM and treats CRLF as LF.
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let b: Vec<u8> = text.bytes().filter(|&c| c != b'\r').collect();
    let mut i = 0;
    let mut entries = Vec::new();
    let mut section: Option<(String, Option<String>)> = None;
    let is_key_char = |c: u8| c.is_ascii_alphanumeric() || c == b'-';
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == b'#' || c == b';' {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if c == b'[' {
            i += 1;
            let start = i;
            while i < b.len() && (is_key_char(b[i]) || b[i] == b'.') {
                i += 1;
            }
            let name = std::str::from_utf8(&b[start..i]).ok()?.to_ascii_lowercase();
            let mut sub = None;
            if i < b.len() && (b[i] == b' ' || b[i] == b'\t') {
                while i < b.len() && (b[i] == b' ' || b[i] == b'\t') {
                    i += 1;
                }
                if b.get(i) != Some(&b'"') {
                    return None;
                }
                i += 1;
                let mut raw = Vec::new();
                loop {
                    match *b.get(i)? {
                        b'"' => break,
                        b'\n' => return None,
                        b'\\' => {
                            i += 1;
                            match *b.get(i)? {
                                b'\n' => return None,
                                other => raw.push(other),
                            }
                        }
                        other => raw.push(other),
                    }
                    i += 1;
                }
                i += 1; // closing quote
                sub = Some(String::from_utf8(raw).ok()?);
            }
            if b.get(i) != Some(&b']') || name.is_empty() {
                return None;
            }
            i += 1;
            section = Some((name, sub));
            continue;
        }
        if !c.is_ascii_alphabetic() {
            return None;
        }
        let (sec, sub) = section.clone()?; // a key before any section is an error in Git
        let start = i;
        while i < b.len() && is_key_char(b[i]) {
            i += 1;
        }
        let key = std::str::from_utf8(&b[start..i]).ok()?.to_ascii_lowercase();
        while i < b.len() && (b[i] == b' ' || b[i] == b'\t') {
            i += 1;
        }
        let value = match b.get(i) {
            None | Some(b'\n') => None,
            Some(b'=') => {
                i += 1;
                let mut out = Vec::new();
                // Internal unquoted whitespace is kept as written; leading and trailing is dropped.
                let (mut quote, mut comment) = (false, false);
                let mut pending: Vec<u8> = Vec::new();
                loop {
                    let Some(&ch) = b.get(i) else {
                        if quote {
                            return None;
                        }
                        break;
                    };
                    i += 1;
                    if ch == b'\n' {
                        if quote {
                            return None;
                        }
                        break;
                    }
                    if comment {
                        continue;
                    }
                    if ch.is_ascii_whitespace() && !quote {
                        if !out.is_empty() {
                            pending.push(ch);
                        }
                        continue;
                    }
                    if !quote && (ch == b'#' || ch == b';') {
                        comment = true;
                        continue;
                    }
                    out.append(&mut pending);
                    match ch {
                        b'\\' => {
                            let esc = *b.get(i)?;
                            i += 1;
                            match esc {
                                b'\n' => continue, // line continuation
                                b't' => out.push(b'\t'),
                                b'b' => out.push(8),
                                b'n' => out.push(b'\n'),
                                b'\\' | b'"' => out.push(esc),
                                _ => return None,
                            }
                        }
                        b'"' => quote = !quote,
                        other => out.push(other),
                    }
                }
                Some(String::from_utf8(out).ok()?)
            }
            Some(_) => return None,
        };
        entries.push(ConfigEntry { section: sec, subsection: sub, key, value });
    }
    Some(entries)
}

/// Whether a repo-local config is safe to run `git status` / `git cat-file` under. Refuses
/// includes (unscanned files), filter drivers other than Git LFS (they run on `status`), and
/// partial-clone setups (missing objects would be fetched through a repo-chosen remote).
fn config_text_is_trusted(text: &str) -> bool {
    let Some(entries) = parse_git_config(text) else {
        return false;
    };
    entries.iter().all(|e| {
        // Deprecated `[filter.x]` headers name the section `filter.x`.
        let base = e.section.split('.').next().unwrap_or("");
        match (base, e.key.as_str()) {
            ("include" | "includeif", _) => false,
            ("filter", "clean" | "smudge" | "process") => {
                e.subsection.is_some() || e.section.contains('.')
            }
            .then(|| {
                e.value
                    .as_deref()
                    .is_some_and(|v| LFS_FILTER_COMMANDS.contains(&v))
            })
            .unwrap_or(false),
            ("extensions", "partialclone") => false,
            ("remote", "promisor") => false,
            _ => true,
        }
    })
}

/// Largest `git status` output accepted (a huge untracked tree just loses decorations).
pub const MAX_GIT_STATUS_BYTES: usize = 32 * 1024 * 1024;

/// Arguments common to every `git` run: never take optional locks (so we never race the user's
/// own commits over `.git/index.lock`), neutralise repo-controlled program execution, and name
/// the repository explicitly. Without `--git-dir`, Git would do its own discovery and could
/// skip an invalid `.git` to use an enclosing repository whose config was never checked.
fn base_args(repo: &GitRepo) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec!["--no-optional-locks".into()];
    args.extend(HARDENING_ARGS.iter().map(OsString::from));
    let mut git_dir = OsString::from("--git-dir=");
    git_dir.push(repo.git_dir.as_os_str());
    let mut work_tree = OsString::from("--work-tree=");
    work_tree.push(repo.workdir.as_os_str());
    args.extend([git_dir, work_tree, "-C".into(), repo.workdir.as_os_str().to_owned()]);
    args
}

/// `git status --porcelain=v1 -z --untracked-files=normal --ignore-submodules=dirty`, limited to
/// `scope` when it is a strict subdirectory of the repo (e.g. a monorepo package folder).
pub fn status_args(fs: &dyn FileSystem, repo: &GitRepo, scope: Option<&Path>) -> Vec<OsString> {
    let mut args = base_args(repo);
    args.extend(
        [
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=normal",
            "--ignore-submodules=dirty",
        ]
        .map(OsString::from),
    );
    if let Some(rel_scope) = scope.and_then(|s| repo_relative_slash_path(fs, &repo.workdir, s)) {
        args.push("--".into());
        args.push(rel_scope.into());
    }
    args
}

/// `git cat-file blob HEAD:<rel>` (unlike `show`, never applies textconv or filters).
pub fn head_blob_args(fs: &dyn FileSystem, repo: &GitRepo, path: &Path) -> Option<Vec<OsString>> {
    let rel = repo_relative_slash_path(fs, &repo.workdir, path)?;
    let mut args = base_args(repo);
    args.extend(["cat-file".into(), "blob".into(), format!("HEAD:{rel}").into()]);
    Some(args)
}

/// Working-tree status of `workdir` (see [`status_args`]); `None` for untrusted repos or when
/// `git` is unavailable or fails.
pub fn query_status(
    fs: &dyn FileSystem,
    services: &dyn Services,
    workdir: &Path,
    scope: Option<&Path>,
) -> Option<GitStatusMap> {
    let repo = discover_repo(fs, workdir).filter(|r| repo_is_trusted(fs, r))?;
    let out = services.git(&status_args(fs, &repo, scope), MAX_GIT_STATUS_BYTES)?;
    Some(parse_porcelain_z(workdir, &out))
}

/// `HEAD` content of `path`, capped at [`MAX_GIT_HEAD_FILE_BYTES`]. `None` for untrusted repos,
/// untracked or oversized files, or when `git` is unavailable.
pub fn read_head_file(
    fs: &dyn FileSystem,
    services: &dyn Services,
    workdir: &Path,
    path: &Path,
) -> Option<Vec<u8>> {
    let repo = discover_repo(fs, workdir).filter(|r| repo_is_trusted(fs, r))?;
    services.git(&head_blob_args(fs, &repo, path)?, MAX_GIT_HEAD_FILE_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_head_refs_and_detached_shas() {
        assert_eq!(
            parse_head_contents("ref: refs/heads/main\n"),
            Some("main".to_string())
        );
        assert_eq!(
            parse_head_contents("ref: refs/heads/feat/git-gutter\n"),
            Some("feat/git-gutter".to_string())
        );
        assert_eq!(
            parse_head_contents("6b66e84f1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d\n"),
            Some("6b66e84".to_string())
        );
        assert_eq!(parse_head_contents(""), None);
    }

    #[test]
    fn parses_porcelain_z_statuses_renames_and_ancestor_dirs() {
        let root = PathBuf::from("/mock/repo");
        let raw = b" M crates/editor-app/src/lib.rs\0?? notes.txt\0A  new.rs\0R  dst.rs\0src.rs\0UU conflict.rs\0";
        let st = parse_porcelain_z(&root, raw);

        assert_eq!(
            st.file_status(&root.join("crates/editor-app/src/lib.rs")),
            Some(GitFileStatus::Modified)
        );
        assert_eq!(
            st.file_status(&root.join("notes.txt")),
            Some(GitFileStatus::Untracked)
        );
        assert_eq!(
            st.file_status(&root.join("new.rs")),
            Some(GitFileStatus::Added)
        );
        assert_eq!(
            st.file_status(&root.join("dst.rs")),
            Some(GitFileStatus::Modified)
        );
        assert_eq!(st.file_status(&root.join("src.rs")), None);
        assert_eq!(
            st.file_status(&root.join("conflict.rs")),
            Some(GitFileStatus::Conflicted)
        );
        assert!(st.dir_has_changes(&root.join("crates/editor-app/src")));
        assert!(st.dir_has_changes(&root.join("crates/editor-app")));
        assert!(st.dir_has_changes(&root.join("crates")));
        assert!(!st.dir_has_changes(&root.join("docs")));
    }

    #[test]
    fn discovers_worktree_gitdir_file_and_reads_branch() {
        let fs = crate::MemoryFileSystem::new();
        fs.add_file("/base/real_git/HEAD", b"ref: refs/heads/dev\n".to_vec());
        fs.add_file("/base/worktree/.git", b"gitdir: /base/real_git\n".to_vec());
        fs.add_file("/base/worktree/src/main.rs", b"".to_vec());

        let repo = discover_repo(&fs, Path::new("/base/worktree/src/main.rs"))
            .expect("should discover worktree repo");
        assert_eq!(repo.workdir, PathBuf::from("/base/worktree"));
        assert_eq!(read_branch_label(&fs, &repo.git_dir), Some("dev".to_string()));
        fs.add_file("/base/real_git/MERGE_HEAD", b"0123456789abcdef\n".to_vec());
        assert_eq!(
            read_branch_label(&fs, &repo.git_dir),
            Some("dev (merge)".to_string())
        );
        // An absurdly large HEAD is ignored, not read into memory.
        fs.add_file("/base/real_git/HEAD", vec![b'a'; MAX_GIT_META_BYTES + 1]);
        assert_eq!(read_branch_label(&fs, &repo.git_dir), None);
    }

    #[test]
    fn git_status_cache_handles_nested_repos_submodules_and_multi_repo_workspaces() {
        let outer = PathBuf::from("/ws/outer");
        let inner = PathBuf::from("/ws/outer/sub");
        let sibling = PathBuf::from("/ws/other");

        let outer_map = parse_porcelain_z(&outer, b" M README.md\0 M sub\0");
        let inner_map = parse_porcelain_z(&inner, b" M src/lib.rs\0?? scratch.txt\0");
        let sibling_map = parse_porcelain_z(&sibling, b"A  new.rs\0");

        let mut cache = GitStatusCache::default();
        cache.upsert(outer.clone(), outer_map);
        cache.upsert(inner.clone(), inner_map);
        cache.upsert(sibling.clone(), sibling_map);

        // Deepest repo wins for files inside nested repo `outer/sub`.
        assert_eq!(
            cache.file_status(&outer.join("README.md")),
            Some(GitFileStatus::Modified)
        );
        assert_eq!(
            cache.file_status(&inner.join("src/lib.rs")),
            Some(GitFileStatus::Modified)
        );
        assert_eq!(
            cache.file_status(&inner.join("scratch.txt")),
            Some(GitFileStatus::Untracked)
        );
        assert!(cache.dir_has_changes(&inner.join("src")));
        assert!(cache.dir_has_changes(&inner));
        // Non-repo ancestor `/ws` rolls up dirty child repos cleanly.
        assert!(cache.dir_has_changes(Path::new("/ws")));
        assert_eq!(
            cache.file_status(&sibling.join("new.rs")),
            Some(GitFileStatus::Added)
        );

        // Even if `inner` working tree is clean, outer repo's modified submodule pointer marks `inner` dirty.
        cache.upsert(inner.clone(), GitStatusMap::default());
        assert!(!cache.dir_has_changes(&inner.join("src")));
        assert!(cache.dir_has_changes(&inner));
    }

    #[test]
    fn security_untrusted_repo_config_never_reaches_git() {
        // Repo-chosen programs (fsmonitor is overridden via -c; filters/includes make us skip git).
        assert!(config_text_is_trusted("[core]\n\trepositoryformatversion = 0\n[remote \"origin\"]\n\turl = x\n"));
        assert!(!config_text_is_trusted("[include]\n\tpath = ../evil\n"));
        assert!(!config_text_is_trusted("[includeIf \"gitdir:/\"]\n\tpath = x\n"));
        assert!(!config_text_is_trusted("[filter \"x\"]\n\tclean = sh -c 'touch /tmp/pwn'\n"));
        assert!(!config_text_is_trusted("[filter \"x\"]\n\tSmudge=/tmp/evil\n"));
        assert!(config_text_is_trusted(
            "[filter \"lfs\"]\n\tclean = git-lfs clean -- %f\n\tsmudge = git-lfs smudge -- %f\n\tprocess = git-lfs filter-process\n\trequired = true\n"
        ));
        // Regressions: a key on the header line, shell metacharacters after an LFS prefix,
        // quoted values and malformed headers.
        assert!(!config_text_is_trusted("[filter \"x\"] clean = evil\n"));
        // `;` starts a comment, so Git runs exactly the LFS command here.
        assert!(config_text_is_trusted("[filter \"lfs\"]\n\tclean = git-lfs clean -- %f; evil\n"));
        assert!(!config_text_is_trusted("[filter \"lfs\"]\n\tclean = \"git-lfs clean -- %f; evil\"\n"));
        // Bypasses of a line-based scan, each confirmed to run the command with real Git:
        // backslash continuation hides a header, `]` inside a quoted subsection, deprecated
        // `[filter.x]` headers, escapes and quotes splitting the value, comments and CRLF.
        assert!(!config_text_is_trusted("[filter \"e\"]\n\tdummy = x\\\n[core]\n\tclean = touch p\n"));
        assert!(!config_text_is_trusted("[filter \"]e\"] clean = touch p\n"));
        assert!(!config_text_is_trusted("[filter.e]\n\tclean = touch p\n"));
        assert!(!config_text_is_trusted("[core][filter \"e\"]\n\tclean = touch p\n"));
        assert!(!config_text_is_trusted("\u{feff}[filter \"e\"]\n\tclean = touch p\n"));
        assert!(!config_text_is_trusted("[core][include]\n\tpath = x\n"));
        assert!(!config_text_is_trusted("[filter \"e\"]\n\tclean = git-lfs \"clean\" -- %f \\\n; x\n"));
        assert!(!config_text_is_trusted("[filter \"e\"]\r\n\tclean = touch p\r\n"));
        assert!(!config_text_is_trusted("[core]\n# [filter \"e\"]\n[filter \"e\"] # c\n\tclean = touch p\n"));
        assert!(!config_text_is_trusted("[filter \"e\"]\n\tclean\n"));
        assert!(!config_text_is_trusted("[extensions]\n\tpartialClone = origin\n"));
        // Anything this parser does not fully understand is refused, never guessed at.
        assert!(!config_text_is_trusted("[filter \"e\"\n"));
        assert!(!config_text_is_trusted("[core]\n\tx = \"open\n"));
        assert!(!config_text_is_trusted("[core]\n\tx = a\\q\n"));
        assert!(!config_text_is_trusted("key = before-any-section\n"));
        assert!(!config_text_is_trusted("[filter \"lfs\"]\n\tclean = \"git-lfs x ; evil\"\n"));
        assert!(config_text_is_trusted("[filter \"lfs\"]\n\tclean = \"git-lfs clean -- %f\"\n"));
        assert!(!config_text_is_trusted("[include\n\tpath = x\n"));
        assert!(!config_text_is_trusted("[core] fsmonitor = x\n[Include] path = y\n"));
        assert!(attributes_text_is_trusted("*.bin filter=lfs diff=lfs\n"));
        assert!(!attributes_text_is_trusted("*.bin filter=lfs\n*.rs filter=evil\n"));
        assert!(HARDENING_ARGS.contains(&"core.fsmonitor=false"));

        let fs = crate::MemoryFileSystem::new();
        fs.add_file(
            "/r/.git/config",
            b"[core]\n\tfsmonitor = touch /tmp/pwned\n[filter \"a\"]\n\tclean = evil\n".to_vec(),
        );
        let base = Path::new("/r");
        assert!(!repo_config_is_trusted(&fs, base));
        // `FakeServices::git` would answer `None` anyway; the trust check must stop us first.
        struct PanicGit;
        impl Services for PanicGit {
            fn wake(&self) {}
            fn http_get(&self, _: &str, _: usize) -> Result<Vec<u8>, String> {
                unreachable!()
            }
            fn git(&self, _: &[OsString], _: usize) -> Option<Vec<u8>> {
                panic!("git must never run for an untrusted repo")
            }
            fn reveal(&self, _: &Path) -> Result<(), String> {
                unreachable!()
            }
            fn open_url(&self, _: &str) -> Result<(), String> {
                unreachable!()
            }
        }
        assert!(query_status(&fs, &PanicGit, base, None).is_none());
        assert!(read_head_file(&fs, &PanicGit, base, &base.join("f.txt")).is_none());

        // Invalid UTF-8 must not hide an include (it used to make the file look unreadable).
        fs.add_file("/u/.git/config", b"[core]\n\tx = \xff\n[include]\n\tpath = ../evil\n".to_vec());
        assert!(!repo_config_is_trusted(&fs, Path::new("/u")));
        // A config too large to scan is untrusted.
        let mut huge = b"[core]\n".to_vec();
        huge.resize(MAX_GIT_META_BYTES + 10, b' ');
        fs.add_file("/h/.git/config", huge);
        assert!(!repo_config_is_trusted(&fs, Path::new("/h")));
        // A plain repo is trusted.
        fs.add_file("/ok/.git/config", b"[core]\n\tbare = false\n".to_vec());
        assert!(repo_config_is_trusted(&fs, Path::new("/ok")));
    }

    #[test]
    fn git_args_are_hardened_and_scoped() {
        let fs = crate::MemoryFileSystem::new();
        let w = &GitRepo { workdir: PathBuf::from("/r"), git_dir: PathBuf::from("/r/.git") };
        let args = status_args(&fs, w, Some(Path::new("/r/pkg/a")));
        let s: Vec<_> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(&s[..5], ["--no-optional-locks", "-c", "core.fsmonitor=false", "-c", "core.untrackedCache=false"]);
        // Git is told exactly which repository to use: never its own discovery.
        assert_eq!(&s[5..9], ["--git-dir=/r/.git", "--work-tree=/r", "-C", "/r"]);
        assert_eq!(&s[s.len() - 2..], ["--", "pkg/a"]);
        // Scope equal to or outside the workdir is never passed; `..` never reaches git.
        assert!(!status_args(&fs, w, Some(&w.workdir)).iter().any(|a| a == "--"));
        assert_eq!(head_blob_args(&fs, w, Path::new("/r/../etc/passwd")), None);
        let blob = head_blob_args(&fs, w, Path::new("/r/src/main.rs")).unwrap();
        assert_eq!(blob.last().unwrap(), "HEAD:src/main.rs");
    }

    #[test]
    fn audit_regressions_untracked_dir_and_non_utf8_rename() {
        let root = PathBuf::from("/ws/repo");
        // Untracked directory entry (`?? new_dir/`) marks `new_dir` itself in `dirty_dirs`.
        let m1 = parse_porcelain_z(&root, b"?? new_dir/\0");
        assert!(m1.dirty_dirs.contains(&root.join("new_dir")));
        assert!(m1.dirty_dirs.contains(&root));

        // Non-UTF-8 rename still consumes its second NUL-delimited old-path token so subsequent
        // entries parse cleanly without desynchronizing.
        let m2 = parse_porcelain_z(&root, b"R  \xff\xfe\0old_name.rs\0 M after.rs\0");
        assert_eq!(
            m2.files.get(&root.join("after.rs")),
            Some(&GitFileStatus::Modified)
        );
    }
}
