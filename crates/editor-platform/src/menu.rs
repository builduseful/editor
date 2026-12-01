//! The application menu as plain data. The app builds it (titles, commands, shortcuts from its
//! keymap); an adapter with a native menu bar draws it and reports clicks as
//! `InputEvent::Command`. A menu item triggered by a key press must forward that key to the
//! keymap instead (`InputEvent::KeyDown`), so shortcuts resolve in one place.

use crate::input::{AppCommand, Key, Modifiers};

#[derive(Debug, Clone, PartialEq)]
pub struct Menu {
    pub title: String,
    pub items: Vec<MenuItem>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MenuItem {
    Command {
        title: String,
        command: AppCommand,
        /// Physical modifiers (`meta` / `ctrl`, never `primary`) as the OS should display them.
        shortcut: Option<(Key, Modifiers)>,
    },
    Separator,
    /// An item the OS implements itself (only where `Conventions::app_menu` is set).
    Standard(StandardItem),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StandardItem {
    About,
    Hide,
    HideOthers,
    ShowAll,
}
