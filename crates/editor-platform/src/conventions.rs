//! Host operating system identity and its user-facing conventions, as plain data.
//!
//! `Conventions::for_os` is the only `match` on `Os` in the codebase: everything else reads
//! convention fields, so supporting a new OS never adds branches to portable code.

use crate::ignore::IgnoreTables;
use crate::input::{Key, Modifiers};
use std::path::PathBuf;

/// The operating system the editor runs on (reported by the host, never detected here).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Os {
    #[default]
    Mac,
    Windows,
    Linux,
    OtherUnix,
}

impl Os {
    pub const ALL: [Os; 4] = [Os::Mac, Os::Windows, Os::Linux, Os::OtherUnix];
}

/// Facts about the host the app needs at startup. The default (no directories) keeps headless
/// hosts, tests and snapshots isolated from real user state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostInfo {
    pub os: Os,
    /// The user's home directory, canonicalized.
    pub home_dir: Option<PathBuf>,
    /// Per-user private app state directory (sessions, hot-exit drafts, preferences).
    pub state_dir: Option<PathBuf>,
}

/// How keyboard shortcuts are written for the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LabelStyle {
    /// macOS symbols in Apple's order, no separators: `⌃⌥⇧⌘K`.
    Glyphs,
    /// Words joined by `+`: `Ctrl+Alt+Shift+K`.
    Text,
}

impl LabelStyle {
    /// Modifier prefix for a chord. `primary` is the platform's main shortcut modifier.
    pub fn modifiers(self, primary: bool, ctrl: bool, alt: bool, shift: bool) -> String {
        let mut out = String::new();
        match self {
            LabelStyle::Glyphs => {
                for (on, g) in [(ctrl, "⌃"), (alt, "⌥"), (shift, "⇧"), (primary, "⌘")] {
                    if on {
                        out.push_str(g);
                    }
                }
            }
            LabelStyle::Text => {
                for (on, w) in [(ctrl || primary, "Ctrl+"), (alt, "Alt+"), (shift, "Shift+")] {
                    if on {
                        out.push_str(w);
                    }
                }
            }
        }
        out
    }

    /// Name of a single key.
    pub fn key(self, key: Key) -> String {
        let glyphs = self == LabelStyle::Glyphs;
        let s = match key {
            Key::Char(c) => return c.to_ascii_uppercase().to_string(),
            Key::F(n) => return format!("F{n}"),
            Key::Left => if glyphs { "←" } else { "Left" },
            Key::Right => if glyphs { "→" } else { "Right" },
            Key::Up => if glyphs { "↑" } else { "Up" },
            Key::Down => if glyphs { "↓" } else { "Down" },
            Key::Enter => if glyphs { "↵" } else { "Enter" },
            Key::Tab => if glyphs { "⇥" } else { "Tab" },
            Key::Backspace => if glyphs { "⌫" } else { "Backspace" },
            Key::Delete => if glyphs { "⌦" } else { "Delete" },
            Key::Escape => "Esc",
            Key::Home => "Home",
            Key::End => "End",
            Key::PageUp => "PgUp",
            Key::PageDown => "PgDn",
        };
        s.to_string()
    }

    /// Several keys sharing one modifier prefix: `↑↓` / `Up/Down`.
    pub fn keys(self, keys: &[Key]) -> String {
        let sep = if self == LabelStyle::Glyphs { "" } else { "/" };
        keys.iter().map(|&k| self.key(k)).collect::<Vec<_>>().join(sep)
    }

    /// Full label for a chord, e.g. `⇧⌘P` / `Ctrl+Shift+P`.
    pub fn chord(self, key: Key, primary: bool, ctrl: bool, alt: bool, shift: bool) -> String {
        let mut out = self.modifiers(primary, ctrl, alt, shift);
        out.push_str(&self.key(key));
        out
    }
}

/// User-facing conventions of an operating system.
#[derive(Debug, Clone, Copy)]
pub struct Conventions {
    /// The main shortcut modifier is Command/Super (`true`) rather than Ctrl.
    pub primary_is_meta: bool,
    pub shortcut_labels: LabelStyle,
    /// Closing the window keeps the app running (macOS Dock semantics).
    pub keep_running_without_window: bool,
    /// The menu bar starts with an application menu (About, Hide, Quit) instead of putting
    /// Quit under File.
    pub app_menu: bool,
    /// Menu label for showing a file in the system file manager.
    pub reveal_label: &'static str,
    /// System directories and files skipped when walking a workspace.
    pub ignore: &'static IgnoreTables,
}

impl Conventions {
    pub fn for_os(os: Os) -> Self {
        match os {
            Os::Mac => Self {
                primary_is_meta: true,
                shortcut_labels: LabelStyle::Glyphs,
                keep_running_without_window: true,
                app_menu: true,
                reveal_label: "Reveal in Finder",
                ignore: &IgnoreTables::MACOS,
            },
            Os::Windows => Self {
                primary_is_meta: false,
                shortcut_labels: LabelStyle::Text,
                keep_running_without_window: false,
                app_menu: false,
                reveal_label: "Reveal in File Explorer",
                ignore: &IgnoreTables::WINDOWS,
            },
            Os::Linux => Self {
                primary_is_meta: false,
                shortcut_labels: LabelStyle::Text,
                keep_running_without_window: false,
                app_menu: false,
                reveal_label: "Open Containing Folder",
                ignore: &IgnoreTables::LINUX,
            },
            Os::OtherUnix => Self {
                primary_is_meta: false,
                shortcut_labels: LabelStyle::Text,
                keep_running_without_window: false,
                app_menu: false,
                reveal_label: "Open Containing Folder",
                ignore: &IgnoreTables::UNIX_GENERIC,
            },
        }
    }

    /// Fill `mods.primary` from the physical modifiers an adapter reported.
    #[inline]
    pub fn resolve_primary(&self, mut mods: Modifiers) -> Modifiers {
        mods.primary = if self.primary_is_meta {
            mods.meta
        } else {
            mods.ctrl
        };
        mods
    }
}

impl Default for Conventions {
    fn default() -> Self {
        Self::for_os(Os::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_os_has_conventions() {
        for os in Os::ALL {
            let c = Conventions::for_os(os);
            assert!(!c.reveal_label.is_empty());
            // A platform that names the primary key in text must map it to Ctrl.
            assert_eq!(c.primary_is_meta, c.shortcut_labels == LabelStyle::Glyphs);
            assert_eq!(c.keep_running_without_window, os == Os::Mac);
            assert_eq!(c.app_menu, os == Os::Mac);
        }
    }

    #[test]
    fn primary_follows_the_platform_modifier() {
        let cmd = Modifiers { meta: true, ..Modifiers::NONE };
        let ctrl = Modifiers { ctrl: true, ..Modifiers::NONE };
        let mac = Conventions::for_os(Os::Mac);
        assert!(mac.resolve_primary(cmd).primary);
        assert!(!mac.resolve_primary(ctrl).primary);
        for os in [Os::Windows, Os::Linux, Os::OtherUnix] {
            let c = Conventions::for_os(os);
            assert!(c.resolve_primary(ctrl).primary);
            assert!(!c.resolve_primary(cmd).primary);
        }
    }

    #[test]
    fn labels_follow_the_style() {
        let g = LabelStyle::Glyphs;
        let t = LabelStyle::Text;
        assert_eq!(g.chord(Key::Char('p'), true, false, false, true), "⇧⌘P");
        assert_eq!(t.chord(Key::Char('p'), true, false, false, true), "Ctrl+Shift+P");
        assert_eq!(g.chord(Key::F(5), false, false, true, true), "⌥⇧F5");
        assert_eq!(t.chord(Key::Left, true, false, true, false), "Ctrl+Alt+Left");
        assert_eq!(g.chord(Key::Tab, false, true, false, false), "⌃⇥");
        assert_eq!(t.chord(Key::Tab, false, true, false, false), "Ctrl+Tab");
    }
}
