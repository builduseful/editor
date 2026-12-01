//! The menu bar, defined once. Shortcuts come from the keymap, so menus always show the keys
//! that actually run each command on this OS.

use crate::keymap::Keymap;
use editor_platform::menu::{Menu, MenuItem, StandardItem};
use editor_platform::{AppCommand, Conventions, ThemePreference};

/// Items between separators.
type Section = &'static [(&'static str, AppCommand)];

const FILE: &[Section] = &[
    &[
        ("New Tab", AppCommand::NewTab),
        ("New", AppCommand::NewFile),
        ("Open…", AppCommand::OpenFile),
        ("Open Folder…", AppCommand::OpenFolder),
        ("Quick Open…", AppCommand::QuickOpen),
        ("Pinned & Open Files…", AppCommand::ShowPins),
        ("Pin / Unpin File", AppCommand::TogglePin),
    ],
    &[
        ("Close Tab / Pane", AppCommand::CloseTab),
        ("Save", AppCommand::Save),
        ("Save As…", AppCommand::SaveAs),
        ("Reload from Disk", AppCommand::Reload),
    ],
];

const EDIT: &[Section] = &[
    &[("Undo", AppCommand::Undo), ("Redo", AppCommand::Redo)],
    &[
        ("Cut", AppCommand::Cut),
        ("Copy", AppCommand::Copy),
        ("Paste", AppCommand::Paste),
        ("Select All", AppCommand::SelectAll),
        ("Select Next Occurrence", AppCommand::SelectNextOccurrence),
    ],
    &[
        ("Toggle Line Comment", AppCommand::ToggleComment),
        ("Duplicate Line", AppCommand::DuplicateLine),
        ("Delete Line", AppCommand::DeleteLine),
    ],
    &[
        ("Find…", AppCommand::Find),
        ("Search in Files…", AppCommand::ProjectSearch),
        ("Replace…", AppCommand::Replace),
        ("Go to Line…", AppCommand::GoToLine),
    ],
];

const VIEW: &[Section] = &[
    &[("Command Palette…", AppCommand::CommandPalette)],
    &[
        ("Toggle Sidebar", AppCommand::ToggleSidebar),
        ("Focus Sidebar", AppCommand::FocusSidebar),
        ("Move Sidebar Left / Right", AppCommand::ToggleSidebarSide),
        ("Toggle Word Wrap", AppCommand::ToggleWrap),
        ("Toggle Vim Mode", AppCommand::ToggleVimMode),
    ],
    &[
        ("Split Editor Right", AppCommand::SplitPane),
        ("Split Editor Down", AppCommand::SplitPaneDown),
        ("Toggle Fullscreen Zoom", AppCommand::ToggleZoomPane),
        ("Close Active Split Pane", AppCommand::CloseSplit),
        ("Swap Split Panes", AppCommand::SwapPanes),
    ],
    &[
        ("Previous Tab", AppCommand::PrevTab),
        ("Next Tab", AppCommand::NextTab),
        ("Switch to Previous File", AppCommand::ToggleLastBuffer),
        ("Focus Left Pane", AppCommand::FocusLeftPane),
        ("Focus Right Pane", AppCommand::FocusRightPane),
        ("Focus Upper Pane", AppCommand::FocusUpPane),
        ("Focus Lower Pane", AppCommand::FocusDownPane),
    ],
    &[
        ("Zoom In", AppCommand::ZoomIn),
        ("Zoom Out", AppCommand::ZoomOut),
        ("Reset Zoom", AppCommand::ZoomReset),
    ],
    &[
        ("Theme: System", AppCommand::SetTheme(ThemePreference::System)),
        ("Theme: Light", AppCommand::SetTheme(ThemePreference::Light)),
        ("Theme: Dark", AppCommand::SetTheme(ThemePreference::Dark)),
    ],
    &[("Toggle Syntax Colour", AppCommand::ToggleSyntaxStyle)],
];

const APP_NAME: &str = "editor";

fn command(keymap: &Keymap, title: &str, command: AppCommand) -> MenuItem {
    MenuItem::Command {
        title: title.to_string(),
        command,
        shortcut: keymap.shortcut_for(command),
    }
}

fn sections(keymap: &Keymap, sections: &[Section]) -> Vec<MenuItem> {
    let mut items = Vec::new();
    for (i, section) in sections.iter().enumerate() {
        if i > 0 {
            items.push(MenuItem::Separator);
        }
        items.extend(section.iter().map(|&(t, c)| command(keymap, t, c)));
    }
    items
}

/// The full menu bar for `conv`.
pub fn menu_bar(keymap: &Keymap, conv: &Conventions) -> Vec<Menu> {
    let quit_title = format!("Quit {APP_NAME}");
    let updates = command(keymap, "Check for Updates…", AppCommand::CheckForUpdates);
    let mut bar = Vec::new();
    let mut file = sections(keymap, FILE);
    let mut help = vec![command(keymap, "Keyboard Shortcuts", AppCommand::ShowShortcuts)];
    if conv.app_menu {
        bar.push(Menu {
            title: APP_NAME.to_string(),
            items: vec![
                MenuItem::Standard(StandardItem::About),
                updates,
                MenuItem::Separator,
                MenuItem::Standard(StandardItem::Hide),
                MenuItem::Standard(StandardItem::HideOthers),
                MenuItem::Standard(StandardItem::ShowAll),
                MenuItem::Separator,
                command(keymap, &quit_title, AppCommand::Quit),
            ],
        });
    } else {
        file.push(MenuItem::Separator);
        file.push(command(keymap, &quit_title, AppCommand::Quit));
        help.push(MenuItem::Separator);
        help.push(updates);
    }
    bar.push(Menu { title: "File".into(), items: file });
    bar.push(Menu { title: "Edit".into(), items: sections(keymap, EDIT) });
    bar.push(Menu { title: "View".into(), items: sections(keymap, VIEW) });
    bar.push(Menu { title: "Help".into(), items: help });
    bar
}

#[cfg(test)]
mod tests {
    use super::*;
    use editor_platform::{Key, Modifiers, Os};

    fn flat(bar: &[Menu]) -> Vec<(String, AppCommand, Option<(Key, Modifiers)>)> {
        bar.iter()
            .flat_map(|m| m.items.iter())
            .filter_map(|i| match i {
                MenuItem::Command { title, command, shortcut } => {
                    Some((title.clone(), *command, *shortcut))
                }
                _ => None,
            })
            .collect()
    }

    /// `c` Command, `s` Shift, `o` Option, `t` Control.
    fn chord(key: Key, m: &str) -> Option<(Key, Modifiers)> {
        Some((
            key,
            Modifiers {
                meta: m.contains('c'),
                shift: m.contains('s'),
                alt: m.contains('o'),
                ctrl: m.contains('t'),
                primary: false,
            },
        ))
    }

    #[test]
    fn mac_menu_shortcuts_come_from_the_keymap() {
        use AppCommand as A;
        let conv = Conventions::for_os(Os::Mac);
        let keymap = Keymap::with_conventions(conv);
        let items = flat(&menu_bar(&keymap, &conv));
        let c = |ch| Key::Char(ch);
        let expected = [
            (A::NewTab, chord(c('t'), "c")),
            (A::NewFile, chord(c('n'), "c")),
            (A::OpenFile, chord(c('o'), "c")),
            (A::OpenFolder, chord(c('o'), "cs")),
            (A::QuickOpen, chord(c('p'), "c")),
            (A::ShowPins, chord(c('e'), "c")),
            (A::TogglePin, chord(c('m'), "c")),
            (A::CloseTab, chord(c('w'), "c")),
            (A::Save, chord(c('s'), "c")),
            (A::SaveAs, chord(c('s'), "cs")),
            (A::Undo, chord(c('z'), "c")),
            (A::Redo, chord(c('z'), "cs")),
            (A::Cut, chord(c('x'), "c")),
            (A::Copy, chord(c('c'), "c")),
            (A::Paste, chord(c('v'), "c")),
            (A::SelectAll, chord(c('a'), "c")),
            (A::SelectNextOccurrence, chord(c('d'), "c")),
            (A::ToggleComment, chord(c('/'), "c")),
            (A::DuplicateLine, chord(c('d'), "cs")),
            (A::DeleteLine, chord(c('k'), "cs")),
            (A::Find, chord(c('f'), "c")),
            (A::ProjectSearch, chord(c('f'), "cs")),
            (A::Replace, chord(c('f'), "co")),
            (A::GoToLine, chord(c('g'), "c")),
            (A::CommandPalette, chord(c('p'), "cs")),
            (A::ToggleSidebar, chord(c('b'), "c")),
            (A::FocusSidebar, chord(c('e'), "cs")),
            (A::ToggleSidebarSide, chord(c('b'), "co")),
            (A::ToggleWrap, chord(c('z'), "o")),
            (A::ToggleVimMode, chord(c('v'), "cs")),
            (A::SplitPane, chord(c('\\'), "c")),
            (A::SplitPaneDown, chord(c('\\'), "co")),
            (A::ToggleZoomPane, chord(Key::Enter, "cs")),
            (A::CloseSplit, chord(c('\\'), "cs")),
            (A::SwapPanes, chord(c('\\'), "ct")),
            (A::PrevTab, chord(c('['), "cs")),
            (A::NextTab, chord(c(']'), "cs")),
            (A::ToggleLastBuffer, chord(Key::Tab, "t")),
            (A::FocusLeftPane, chord(Key::Left, "co")),
            (A::FocusRightPane, chord(Key::Right, "co")),
            (A::FocusUpPane, chord(Key::Up, "co")),
            (A::FocusDownPane, chord(Key::Down, "co")),
            (A::ZoomIn, chord(c('+'), "c")), // ⌘= still reaches the keymap as a key press
            (A::ZoomOut, chord(c('-'), "c")),
            (A::ZoomReset, chord(c('0'), "c")),
            (A::ShowShortcuts, chord(c('k'), "c")),
            (A::Quit, chord(c('q'), "c")),
        ];
        let mut diffs = Vec::new();
        for (cmd, want) in expected {
            let got = items.iter().find(|i| i.1 == cmd).map(|i| i.2);
            if got != Some(want) {
                diffs.push(format!("{cmd:?}: want {want:?}, got {got:?}"));
            }
        }
        assert!(diffs.is_empty(), "{}", diffs.join("\n"));
        assert_eq!(items.iter().filter(|i| i.1 == A::Quit).count(), 1);
    }

    #[test]
    fn every_os_gets_a_complete_menu_with_one_quit() {
        for os in Os::ALL {
            let conv = Conventions::for_os(os);
            let bar = menu_bar(&Keymap::with_conventions(conv), &conv);
            let items = flat(&bar);
            assert_eq!(items.iter().filter(|i| i.1 == AppCommand::Quit).count(), 1);
            assert_eq!(items.iter().filter(|i| i.1 == AppCommand::CheckForUpdates).count(), 1);
            let standard = bar
                .iter()
                .flat_map(|m| &m.items)
                .any(|i| matches!(i, MenuItem::Standard(_)));
            assert_eq!(standard, conv.app_menu, "{os:?}");
            // No shortcut needs the primary flag: menus get physical modifiers.
            assert!(items.iter().all(|i| i.2.is_none_or(|(_, m)| !m.primary)));
            if !conv.primary_is_meta {
                assert!(items.iter().all(|i| i.2.is_none_or(|(_, m)| !m.meta)), "{os:?}");
            }
        }
    }
}
