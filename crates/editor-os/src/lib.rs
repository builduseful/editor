//! Shared OS code for every binary (GUI adapters and the CLI): the std filesystem, host facts,
//! `Services` (HTTP, `git`, reveal/open-URL, self-update), the IPC transport and process
//! metrics. Implements the `editor-platform` contract once, so each OS adapter only handles its
//! native UI toolkit.
//!
//! OS differences live here as `cfg` arms; portable crates never see them.

pub mod fs;
mod host_info;
pub mod ipc;
mod launch;
mod memory;
mod services;
pub mod update;

pub use fs::StdFileSystem;
pub use host_info::host_info;
pub use launch::launch_gui;
pub use memory::process_memory_footprint_bytes;
pub use services::{services, OsServices};
