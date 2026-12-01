//! Minimal, portable platform adapter interfaces.
//!
//! This crate defines the ONLY boundaries between the portable Rust editor
//! (`editor-core`, `editor-render`, `editor-app`) and any host operating system.
//! It has zero third-party dependencies and includes pure-Rust headless/mock
//! implementations so the entire application can be tested and benchmarked
//! without an OS windowing server.

#![forbid(unsafe_code)]

pub mod conventions;
pub mod fs;
pub mod git;
pub mod host;
pub mod ignore;
pub mod input;
pub mod ipc;
pub mod menu;
pub mod raster;
pub mod prefs;
pub mod services;
pub mod surface;
pub mod temp_names;
pub mod update;
pub mod version;
pub mod window;

pub use conventions::{Conventions, HostInfo, LabelStyle, Os};
pub use fs::{
    ensure_private_dir, DirEntry, EntryKind, FileHandle, FileLock,
    FileRev, FileStat, FileSystem, FsError, FsResult, MemoryFileSystem,
};
pub use git::{GitFileStatus, GitRepo, GitStatusCache, GitStatusMap};
pub use host::{display_path_string, is_safe_external_url, HeadlessHost, PlatformHost};
pub use ignore::{
    collect_ancestor_gitignores, is_gitignored, matches_path_filter, GitIgnoreLayer, IgnoreRules,
    IgnoreTables,
};
pub use input::{
    AppCommand, ConfirmChoice, CursorShape, DragPhase, InputEvent, Key, Modifiers, MouseButton,
    SystemTheme, ThemePreference,
};
pub use raster::{
    BuiltinBitmapRasterizer, FontMetrics, FontStyle, GlyphFormat, GlyphRasterizer, RasterizedGlyph,
};
pub use prefs::{Prefs, PrefsLoad, PREFS_FLUSH_DELAY_MS};
pub use services::{FakeServices, FakeServicesLog, Services, UpdateTarget};
pub use surface::{DirtyRegion, Framebuffer, PixelRect, SurfaceMut};
pub use temp_names::{is_editor_temp, lock_path, temp_sibling, TempKind};
pub use update::{
    check_manifest_bytes, sha256_bytes, sha256_hex, ReleaseAsset,
    ReleaseManifest, UpdateCheckOutcome, UpdateInfo, RELEASE_MANIFEST_URL,
};
pub use version::{compare_semver, SemVer, APP_VERSION, BUNDLE_IDENTIFIER};
pub use window::{
    ensure_frame_on_displays, resolve_window_placement, DisplayInfo, LogicalRect,
    ResolvedWindowPlacement, WindowGeometry, WindowMode, DEFAULT_WINDOW_SIZE_PT,
    MIN_WINDOW_SIZE_PT, WINDOW_GEOMETRY_PREF_KEY,
};
