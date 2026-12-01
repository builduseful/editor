//! Portability boundary guard (see AGENTS.md, "Portability boundary (strict)").
//!
//! Portable crates (`editor-platform`, `editor-core`, `editor-render`, `editor-app`) must not
//! touch the OS directly or depend on `editor-os` / adapters. This test scans their sources
//! and manifests; there are no exceptions.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

const PORTABLE_CRATES: &[&str] = &["editor-platform", "editor-core", "editor-render", "editor-app"];
const ALLOWED_DEPS: &[&str] = &["editor-platform", "editor-core", "editor-render"];
const SCANNED_DIRS: &[&str] = &["src", "tests", "examples", "benches"];

/// Rules applied to all code, including tests and examples.
fn everywhere_rules(line: &str) -> Vec<&'static str> {
    let mut hits = Vec::new();
    if (line.contains("cfg(") || line.contains("cfg!("))
        && ["target_os", "target_arch", "target_family", "unix", "windows"]
            .iter()
            .any(|k| cfg_mentions(line, k))
    {
        hits.push("cfg-os");
    }
    if line.contains("extern \"C\"") || line.contains("extern {") {
        hits.push("extern");
    }
    if line.contains("process::Command") || line.contains("Command::new(") {
        hits.push("process-command");
    }
    if line.contains("std::os::") || line.contains("std::os::{") {
        hits.push("std-os");
    }
    if line.contains("unsafe {") || line.contains("unsafe fn") || line.contains("unsafe impl") {
        hits.push("unsafe");
    }
    hits
}

/// Extra rules for non-test library code.
fn library_rules(line: &str) -> Vec<&'static str> {
    let mut hits = Vec::new();
    let std_group = line.contains("use std::{");
    if line.contains("std::fs") || (std_group && has_word(line, "fs")) {
        hits.push("std-fs");
    }
    if line.contains("env::var") {
        hits.push("env-var");
    }
    if line.contains("env::current_dir") || line.contains("env::home_dir") {
        hits.push("env-dirs");
    }
    if line.contains("env::consts") {
        hits.push("env-consts");
    }
    if line.contains("std::net") || (std_group && has_word(line, "net")) {
        hits.push("std-net");
    }
    if ["\"/usr/", "\"/bin/", "\"/tmp", "\"/Library", "\"C:\\\\"]
        .iter()
        .any(|p| line.contains(p))
    {
        hits.push("system-path");
    }
    hits
}

fn cfg_mentions(line: &str, key: &str) -> bool {
    let bytes = line.as_bytes();
    let mut start = 0;
    while let Some(pos) = line[start..].find(key) {
        let i = start + pos;
        let before_ok = i == 0 || !is_ident(bytes[i - 1]);
        let after = i + key.len();
        let after_ok = after >= bytes.len() || !is_ident(bytes[after]);
        if before_ok && after_ok {
            return true;
        }
        start = after;
    }
    false
}

/// Tracks `{`/`}` nesting across lines, ignoring braces inside string, raw-string and char
/// literals, so the scanner knows where a `#[cfg(test)]` item ends.
#[derive(Default)]
struct BraceDepth {
    depth: i64,
    /// Inside a string literal: `Some(hashes)` for raw strings, `Some(usize::MAX)` for normal.
    string: Option<usize>,
}

impl BraceDepth {
    fn feed(&mut self, line: &str) {
        let b = line.as_bytes();
        let mut i = 0;
        while i < b.len() {
            if let Some(hashes) = self.string {
                if hashes == usize::MAX {
                    match b[i] {
                        b'\\' => i += 1,
                        b'"' => self.string = None,
                        _ => {}
                    }
                } else if b[i] == b'"' && b[i + 1..].iter().take(hashes).filter(|&&c| c == b'#').count() == hashes {
                    self.string = None;
                    i += hashes;
                }
                i += 1;
                continue;
            }
            match b[i] {
                b'/' if b.get(i + 1) == Some(&b'/') => return,
                b'"' => self.string = Some(usize::MAX),
                b'r' if (i == 0 || !is_ident(b[i - 1]))
                    && matches!(b.get(i + 1), Some(b'"') | Some(b'#')) =>
                {
                    let hashes = b[i + 1..].iter().take_while(|&&c| c == b'#').count();
                    if b.get(i + 1 + hashes) == Some(&b'"') {
                        self.string = Some(hashes);
                        i += 1 + hashes;
                    }
                }
                // Char literals ('{', '\'', '\u{7b}'); lifetimes have no closing quote nearby.
                b'\'' => {
                    if b.get(i + 1) == Some(&b'\\') {
                        if let Some(end) = line[i + 2..].find('\'') {
                            i += 2 + end;
                        }
                    } else if b.get(i + 2) == Some(&b'\'') {
                        i += 2;
                    } else if let Some(c) = line[i + 1..].chars().next() {
                        if line[i + 1 + c.len_utf8()..].starts_with('\'') {
                            i += c.len_utf8() + 1;
                        }
                    }
                }
                b'{' => self.depth += 1,
                b'}' => self.depth -= 1,
                _ => {}
            }
            i += 1;
        }
    }
}

fn has_word(line: &str, word: &str) -> bool {
    cfg_mentions(line, word)
}

fn is_ident(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf()
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

fn rel(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn scan() -> BTreeSet<(String, &'static str)> {
    let root = workspace_root();
    let mut found = BTreeSet::new();
    for krate in PORTABLE_CRATES {
        let crate_dir = root.join("crates").join(krate);
        for sub in SCANNED_DIRS {
            let mut files = Vec::new();
            rust_files(&crate_dir.join(sub), &mut files);
            for file in files {
                if file.ends_with("editor-platform/tests/boundary.rs") {
                    continue; // this file spells out the patterns it searches for
                }
                let text = fs::read_to_string(&file).expect("read source");
                let rel_path = rel(&root, &file);
                let test_dir = *sub != "src";
                // A `#[cfg(test)]` item: brace depth where it started, once its body opened.
                let mut test_item: Option<(i64, bool)> = None;
                let mut braces = BraceDepth::default();
                for raw in text.lines() {
                    let line = raw.trim_start();
                    let was_in_string = braces.string.is_some();
                    let before = braces.depth;
                    braces.feed(raw);
                    if !was_in_string && line.starts_with("#[cfg(test)]") {
                        test_item = Some((before, false));
                        continue;
                    }
                    let in_tests = test_dir || test_item.is_some();
                    if let Some((start, opened)) = test_item.as_mut() {
                        if braces.depth > *start {
                            *opened = true;
                        } else if *opened || line.ends_with(';') {
                            test_item = None; // the item closed (or was a one-line item)
                        }
                    }
                    if was_in_string || line.starts_with("//") {
                        continue;
                    }
                    for rule in everywhere_rules(line) {
                        found.insert((rel_path.clone(), rule));
                    }
                    if !in_tests {
                        for rule in library_rules(line) {
                            found.insert((rel_path.clone(), rule));
                        }
                    }
                }
            }
        }

        let manifest_path = crate_dir.join("Cargo.toml");
        let manifest = fs::read_to_string(&manifest_path).expect("read Cargo.toml");
        let mut in_deps = false;
        for line in manifest.lines().map(str::trim) {
            if line.starts_with('[') {
                in_deps = line == "[dependencies]";
                continue;
            }
            if in_deps && !line.is_empty() && !line.starts_with('#') {
                let name = line.split('=').next().unwrap_or("").trim();
                if !ALLOWED_DEPS.contains(&name) {
                    found.insert((rel(&root, &manifest_path), "forbidden-dependency"));
                }
            }
        }
    }
    found
}

#[test]
fn portable_crates_respect_the_os_boundary() {
    let found = scan();
    let mut msg = String::new();
    if !found.is_empty() {
        msg.push_str("OS access in portable code (route it through the contract instead):\n");
        for (p, r) in &found {
            msg.push_str(&format!("    {p}: {r}\n"));
        }
    }
    assert!(msg.is_empty(), "{msg}");
}
