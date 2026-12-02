//! Opening an untrusted folder must never run code through `git`. Each repository below
//! carries a filter driver that `git status` would run (tracked files whose stat data no longer
//! matches the index are re-hashed through the `clean` filter); the editor must either refuse
//! the repository or point Git somewhere the filter is never read. Skipped without `git`.

use editor_os::{services, StdFileSystem};
use editor_platform::git::{query_status, read_head_file};
use std::path::{Path, PathBuf};
use std::process::Command;

fn git(dir: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("editor-git-untrusted-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::canonicalize(&dir).unwrap()
}

/// A committed repo at `dir` whose working tree is then made stale, so `status` re-hashes it.
fn repo_with_tracked_file(dir: &Path) -> bool {
    std::fs::write(dir.join("a.txt"), "one\n").unwrap();
    std::fs::write(dir.join(".gitattributes"), "* filter=x\n").unwrap();
    let ok = git(dir, &["init", "-q"])
        && git(dir, &["add", "."])
        && git(dir, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "c"]);
    // Same size, new mtime and content: the index entry is stale.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    std::fs::write(dir.join("a.txt"), "two\n").unwrap();
    ok
}

fn append_config(git_dir: &Path, text: &str) {
    let path = git_dir.join("config");
    let mut cfg = std::fs::read_to_string(&path).unwrap();
    cfg.push_str(text);
    std::fs::write(path, cfg).unwrap();
}

#[test]
fn hostile_repositories_never_run_their_filters() {
    if !git(Path::new("."), &["--version"]) {
        return;
    }
    let fs = StdFileSystem::default();
    let services = services(|| {});
    let base = scratch("cfg");
    let payloads = [
        // Line-based scans of the config are fooled by each of these; Git is not.
        ("continuation", "[filter \"x\"]\n\tdummy = y\\\n[core]\n\tclean = touch PWNED\n"),
        ("bracket", "[filter \"]x\"] clean = touch PWNED\n"),
        ("two-headers", "[core][filter \"x\"]\n\tclean = touch PWNED\n"),
        ("bom", "\u{feff}[filter \"x\"]\n\tclean = touch PWNED\n"),
        ("deprecated", "[filter.x]\n\tclean = touch PWNED\n"),
        ("plain", "[filter \"x\"]\n\tclean = touch PWNED\n"),
    ];
    for (name, cfg) in payloads {
        let dir = base.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        if !repo_with_tracked_file(&dir) {
            return; // git present but unusable here
        }
        let attrs = if name == "bracket" { "* filter=]x\n" } else { "* filter=x\n" };
        std::fs::write(dir.join(".gitattributes"), attrs).unwrap();
        if name == "bom" {
            // The BOM must start the file for Git to skip it.
            let path = dir.join(".git").join("config");
            let old = std::fs::read_to_string(&path).unwrap();
            std::fs::write(&path, format!("{cfg}{old}")).unwrap();
        } else {
            append_config(&dir.join(".git"), cfg);
        }
        assert!(query_status(&fs, services.as_ref(), &dir, None).is_none(), "{name}");
        assert!(read_head_file(&fs, services.as_ref(), &dir, &dir.join("a.txt")).is_none(), "{name}");
        assert!(!dir.join("PWNED").exists(), "{name}: filter ran");
    }

    // An invalid `.git` inside a hostile repo: Git's own discovery would skip it and use the
    // outer repository; the editor points Git at the inner one, which then simply fails.
    let outer = base.join("outer");
    let inner = outer.join("inner");
    std::fs::create_dir_all(inner.join(".git")).unwrap();
    std::fs::create_dir_all(&inner).unwrap();
    std::fs::write(inner.join("c.txt"), "one\n").unwrap();
    assert!(repo_with_tracked_file(&outer));
    std::fs::write(inner.join("c.txt"), "two\n").unwrap();
    append_config(&outer.join(".git"), "[filter \"x\"]\n\tclean = touch PWNED\n");
    let _ = query_status(&fs, services.as_ref(), &inner, None);
    let _ = read_head_file(&fs, services.as_ref(), &inner, &inner.join("c.txt"));
    assert!(!inner.join("PWNED").exists() && !outer.join("PWNED").exists(), "nested: filter ran");

    // A normal repository still gets its status (Unix: Windows' canonical `\\?\` paths are
    // not checked here).
    #[cfg(unix)]
    {
    let ok = base.join("ok");
    std::fs::create_dir_all(&ok).unwrap();
    assert!(repo_with_tracked_file(&ok));
    std::fs::remove_file(ok.join(".gitattributes")).unwrap();
    let status = query_status(&fs, services.as_ref(), &ok, None).expect("trusted repo status");
    assert!(status.file_status(&ok.join("a.txt")).is_some());
    assert_eq!(read_head_file(&fs, services.as_ref(), &ok, &ok.join("a.txt")).as_deref(), Some(&b"one\n"[..]));
    }

    let _ = std::fs::remove_dir_all(&base);
}
