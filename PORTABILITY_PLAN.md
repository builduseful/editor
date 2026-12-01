# Portability Boundary Refactor — Final Plan

Status: approved design, ready to implement. Baseline: v0.6.3.
Line references (`file:line`) are as of v0.6.3 and will drift as work lands.

> **Temporary file.** Delete this plan once step 6 is complete. By then the durable rules
> live in AGENTS.md, and the architecture is recorded in ARCHITECTURE.md and PLAN.md.

## 1. Goal

Make `editor` extremely portable: supporting a new OS must require **one adapter crate plus a
few `cfg` arms in `editor-os`**, and nothing else. Portable crates never contain OS-specific
code. Every existing feature is preserved. Backwards compatibility of stored state is not
required (preferences start fresh).

### Principles

- **Put code in the highest layer that can hold it:**
  portable app → pure contract helper → `editor-os` → adapter.
- **Adapters translate; the app decides.** Adapters convert native input (and its OS-defined
  meanings), coordinates and units; respond to OS-initiated lifecycle; and manage native
  resource lifetimes. Everything else is portable Rust.
- **One source of truth.** Anything both an adapter and portable code need is defined once in
  portable Rust and handed to the adapter as data.
- **Small contract.** Capabilities, not mechanisms. Written once (`Services`) beats written
  per OS (`PlatformHost`).

## 2. Current state (why this refactor)

- `editor-core` / `editor-render` are almost free of OS access; the boundary has eroded
  elsewhere:
  - `editor-platform` (meant to be the OS contract) contains 58 `cfg` lines, a Unix socket
    server, `getuid` FFI, curl/git/tar/codesign subprocesses, and `std::fs` use that bypasses
    the `FileSystem` trait (`git.rs`, `session.rs` perms, `surface.rs` `save_png`).
  - `editor-app` has `cfg(target_os)` (`keymap.rs:77,440`; updater at `lib.rs:6181-6230`),
    calls `git`/updater free functions directly, `std::fs::remove_dir` in `session.rs:742,1050`,
    and an `unsafe` split borrow (`lib.rs:4102`).
  - `editor-cli` has macOS-only GUI launch and self-update `cfg` blocks, three copies of
    “find the installed bundle”, and does not compile on Windows (unconditional Unix-only
    `send_command`, `ipc.rs:481`).
- `mac_adapter.m` (~2.0k lines) holds app policy: a hardcoded menu duplicating `keymap.rs`
  (titles, shortcuts, numeric tags mirrored by `decode_menu_cmd` in `main.rs:652`), an FS-event
  noise filter, a 530 ms blink timer (duplicated in Rust `lib.rs:4640`), window/watch
  lifecycle decisions, and a native `NSAlert` (banned by AGENTS.md).
- `editor-macos/src/main.rs` (~1.7k lines) contains ~450 lines of portable startup, argument
  parsing and snapshot setup; `MacFileSystem` is 70 lines of forwarding to add `clonefile`;
  `MacHost` has a smoke-test mode checked in ~12 methods.

### Bugs found during review (fixed by this plan)

1. Temp files are not filtered in Rust: `lib.rs:6799` checks `.editor.tmp`, but real names are
   `.editor-tmp-` (`fs.rs:386`), `.editor-cow-` / `.editor-tail-` (`document.rs:1307,1336`).
   Only the ObjC filter and `kFSEventStreamCreateFlagIgnoreSelf` hide them today.
2. IPC reply can be lost on quit: `PendingIpc::respond` only signals a condvar (`ipc.rs:313`);
   the accept thread writes later (`ipc.rs:452`), possibly after the process exits.
3. Git changes dropped during cooldown: `refresh_git_workspace` returns without setting
   `git_status_pending` (`lib.rs:6407`).
4. A second GUI instance silently starts without IPC (`main.rs:1626` swallows `AddrInUse`).
5. Native menu key equivalents fire before the keymap, bypassing `KeyScope` and vim mode.
6. Stale clock: input handlers set `last_blink_ms = self.now_ms` (`lib.rs:4797…5261`) but
   `now_ms` only advances on `Tick`.
7. Private state files are chmod-ed after writing (`session.rs:680,753,931`), briefly readable.
8. Shortcut labels are hand-written macOS glyphs (e.g. `keymap.rs:458`) shown on every OS.
9. Docs claim an `A11yNode` seam that does not exist in code (`ImeComposition` does).

## 3. Target architecture

### Crates

| Crate | Contents | OS access | May depend on |
|---|---|---|---|
| `editor-platform` | Contract: traits, plain data, `Conventions`, IPC wire protocol, pure helpers (gitignore matching, git porcelain parsing + repo discovery/branch/trust check over `FileSystem`, window placement, SHA-256, manifest JSON, semver, PNG encode→bytes, temp names, prefs encoding), `HeadlessHost`, `MemoryFileSystem` | Never | — |
| `editor-core`, `editor-render`, `editor-app` | Portable editor | Never | `editor-platform`, each other; `editor-os` as **dev-dependency only** |
| `editor-os` (new) | `StdFileSystem` (+ `clonefile` on macOS), `host_info()`, the `Services` implementation (curl, `git` process, reveal/open-URL, updater), IPC transport (claim-or-forward, client), GUI launch + bundle locate for the CLI, process memory footprint | Yes (`cfg`, `extern`) | `editor-platform` |
| `editor-macos` | Adapter: window, event loop, IOSurface presentation, CoreText rasterizer, pasteboard, file dialogs, FSEvents, native menu, smoke test, `bundle-app`. Whole crate gated to macOS (stub `main` elsewhere) | Yes | all |
| `editor-cli` | Binary | No `cfg` | `editor-platform`, `editor-core`, `editor-os` |

### Contract (`editor-platform`)

```rust
pub enum Os { Mac, Windows, Linux, OtherUnix }

pub struct HostInfo {                 // built by editor_os::host_info(); default = Mac, no dirs
    pub os: Os,
    pub home_dir: Option<PathBuf>,
    pub state_dir: Option<PathBuf>,
}

pub struct Conventions {              // Conventions::for_os(os) is the ONLY `match` on Os
    pub primary_is_meta: bool,        // ⌘ (Mac) vs Ctrl
    pub shortcut_labels: LabelStyle,  // glyphs "⌥⌘\" vs text "Ctrl+Alt+\"
    pub keep_running_without_window: bool,
    pub reveal_label: &'static str,   // "Reveal in Finder" / "Reveal in File Explorer" / "Open Containing Folder"
    pub ignore: IgnoreTables,         // existing macos / linux / windows / unix_generic tables
}

pub trait PlatformHost {              // main thread; each adapter implements 12 methods
    fn set_title(&mut self, title: &str);
    fn set_cursor(&mut self, cursor: CursorShape);
    fn request_redraw(&mut self);
    fn show_window(&mut self);
    fn hide_window(&mut self);
    fn request_quit(&mut self);
    fn open_file_dialog(&mut self) -> Option<PathBuf>;
    fn open_folder_dialog(&mut self) -> Option<PathBuf>;
    fn save_file_dialog(&mut self, default_name: Option<&str>) -> Option<PathBuf>;
    /// Recursive; may over-report. `skip` lets adapters without native recursive
    /// watching (Linux inotify) prune ignored directories. Empty `roots` stops watching.
    fn watch(&mut self, roots: &[PathBuf], skip: &IgnoreRules);
    fn clipboard_get(&self) -> Option<String>;
    fn clipboard_set(&mut self, text: &str);
    /// Monotonic milliseconds. Default uses `Instant`; adapters normally keep it.
    /// HeadlessHost exposes a settable clock for tests.
    fn now_ms(&self) -> u64 { /* Instant since process start */ }
}

pub trait GlyphRasterizer {           // unchanged: 2 methods
    fn metrics(&mut self, style: FontStyle, size_px: f32) -> FontMetrics;
    fn rasterize(&mut self, style: FontStyle, size_px: f32, cluster: &str) -> RasterizedGlyph;
}

pub trait Services: Send + Sync {     // implemented ONCE in editor-os; `None` = headless/snapshot
    fn wake(&self);                   // wake the main loop -> InputEvent::Wake
    fn http_get(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, String>;
    /// Run `git` with portable-built args (hardening flags, `-C workdir`); stdin/stderr null,
    /// stdout capped (child killed past the cap), no console window on Windows.
    fn git(&self, args: &[&OsStr], max_stdout: usize) -> Option<Vec<u8>>;
    fn reveal(&self, path: &Path) -> Result<(), String>;
    fn open_url(&self, url: &str) -> Result<(), String>;   // caller validates http(s) first
    fn update_target(&self) -> Result<UpdateTarget, String> { Err("unsupported".into()) }
    fn install_update(&self, t: &UpdateTarget, archive: &[u8], info: &UpdateInfo)
        -> Result<(), String> { Err("unsupported".into()) }
    fn relaunch_after_exit(&self, _t: &UpdateTarget) {}
}
pub struct UpdateTarget { pub app: PathBuf, pub asset_keys: &'static [&'static str] }

pub struct IpcInbox {                 // dropping it removes the socket
    pub rx: std::sync::mpsc::Receiver<PendingIpc>,
    guard: Box<dyn Send>,
}
pub struct PendingIpc {
    pub cmd: IpcCommand,
    out: Box<dyn std::io::Write + Send>,  // respond() writes the reply synchronously
}
// IpcCommand gains `Activate` (show the window).
```

Other contract changes:

- **`FileSystem`:** remove `lstat`, `temp_dir` (no production callers); add `remove_dir`;
  `create_dir` and `write_atomic` take `private: bool` (0700 / 0600 at creation, replacing
  `ensure_private_dir` / `set_private_file_permissions`); `canonicalize` returns display-clean
  paths (no Windows `\\?\` prefix), so `display_path_string` becomes plain.
- **Pure helpers:** `temp_sibling(target, tag)` and `is_editor_temp(name)` — the single source
  for `.editor-tmp-` / `-cow-` / `-tail-` / lock names.
- **`InputEvent`:** `Tick { now_ms }` → `Wake`; add `WindowVisible(bool)`,
  `WindowGeometry(WindowGeometry)`, `WillTerminate`; `Scroll` gains
  `unit: ScrollUnit { Pixels, Lines }` (the app converts lines with the real line height,
  replacing the ObjC ×18 multiplier).
- **`Modifiers`:** adapters fill physical fields only; a new `primary` field is set by the app
  on event entry from `Conventions`. `Modifiers::primary()` loses its `cfg`.
- **Removed:** `Clipboard` trait, `MemoryClipboard`, `confirm_discard`, `load_pref` /
  `save_pref`, `watch_directory` / `watch_extra_directory`, `request_close_window`,
  `main_loop_waker`, `http_fetcher`, `relaunch_after_update`, `state_dir`,
  `reveal_in_file_manager_label`, `reveal_in_file_manager`, `open_url` (host),
  `default_app_state_dir`, `IgnoreRules::for_current_os`, `platform_asset_keys`,
  `Framebuffer::as_bgra_bytes`, `save_png`, every `cfg`.

### App API used by adapters (complete)

| Call | Purpose |
|---|---|
| `LaunchConfig::parse(args)` | One parser for live launch and snapshot flags (moved from `editor-macos/src/main.rs`) |
| `EditorApp::launch(Env { fs, info, services, ipc }, config)` | Builds the app and runs today's startup sequence (`main.rs:1643-1655`): load prefs, overrides, open path, watch, git refresh, update check |
| `handle_event(ev, rasterizer, host) -> bool` | `true` = consumed (adapters pass unconsumed keys to the OS default) |
| `needs_render() -> Option<(w, h, scale)>` | Pull: does a frame need presenting |
| `render_into(surface, rasterizer, extra_damage, force_full) -> Option<PixelRect>` | Zero-copy paint into an adapter surface; returns painted rect |
| `next_wakeup_ms() -> Option<u64>` | Earliest deadline (caret blink, toast, notice, prefs flush, git cooldown) in `host.now_ms()` clock; `None` when idle/hidden/unfocused |
| `initial_placement(displays) -> ResolvedWindowPlacement` | Uses saved geometry from prefs |
| `window_background() -> [u8; 3]` | Native window fill during live resize |
| `menu() -> &[MenuSection]` | Titles, commands, shortcut labels (from keymap + `Conventions`) |
| `editor_app::snapshot(config, rasterizer, fs) -> Result<Vec<u8>, String>` | Headless PNG bytes |

`EditorApp::new(fs, w, h, scale)` stays as the headless test constructor (default `HostInfo`,
no services, no IPC), so existing tests keep working.

Event semantics the app owns:

- **Clock:** the app reads `host.now_ms()` at the start of every `handle_event`.
- **Wake:** drains finished worker slots and the `IpcInbox` (execute, respond, then
  `request_quit` if asked).
- **`WindowVisible(false)`:** stop watching, trim caches, flush prefs, no wakeups.
  **`WindowVisible(true)`:** re-watch and reconcile (today's `FsChanged([])`).
- **`WindowGeometry`:** update prefs. **`WillTerminate`:** hot-exit flush, prefs flush, drop
  `IpcInbox`.
- **Close window:** `Conventions.keep_running_without_window` → `hide_window()`, else
  `request_quit()`.
- **Commands that open content while hidden** (New, Open, Open Folder, New Tab, IPC open,
  `Activate`) call `show_window()`.
- **Prefs:** in-memory map, flushed via `write_atomic(private)` to `state_dir/prefs` ~1 s after
  the last change, on focus loss, on hide and on terminate. No `state_dir` → memory only.

Future seams follow the same pull/push pattern (no contract redesign): IME preedit/commit
arrive as `InputEvent` variants and the adapter pulls the caret rect; accessibility is an
`a11y_snapshot()` pull.

### `editor-os`

- `StdFileSystem` (moved), with `clonefile(2)` via libSystem `extern` on macOS (deletes
  `MacFileSystem` and `mac_clone_file`; the CLI gains the clone fast path).
- `host_info()` — OS, home dir, state dir (macOS `~/Library/Application Support/<bundle id>`,
  Linux `$XDG_STATE_HOME/editor`, Windows `%LOCALAPPDATA%\BuildUseful\editor`).
- `services(wake) -> Arc<dyn Services>` — curl (`System32\curl.exe` on Windows), `git`
  runner, reveal/open-URL (`open -R` / `open`, `explorer /select,`, `xdg-open`), updater
  (macOS: locate bundle with translocation/dev-build guards, tar, codesign team check, atomic
  swap, relaunch; others: unsupported).
- `ipc::claim_or_forward(request) -> Claim::{Primary(IpcInbox), Forwarded}` — bind the per-user
  socket, or forward `Open`/`Activate` to the running instance; `ipc::send_command` for the
  CLI. Accept loop backs off on persistent errors. Unix socket on macOS/Linux; Windows arm
  returns unsupported until the Windows port.
- CLI helpers: `launch_gui(paths)`, `locate_app(override)` (the single bundle locator).
- `process_memory_footprint()` for `perf_bench`.

### macOS adapter after the refactor

Keeps: window and event loop, keycode/modifier/scroll/mouse translation (incl. Ctrl-click =
secondary click), IOSurface double-buffering and presentation, CoreText rasterizer, pasteboard,
file panels, FSEvents (0.25 s kernel coalescing), window geometry batching (0.25 s) and
off-screen recovery (pure `ensure_frame_on_displays`), Dock reopen / hide / miniaturize →
`WindowVisible`, a generic menu builder from `menu()`, one one-shot timer, smoke test,
`bundle-app`.

Removes: hardcoded menu + `decode_menu_cmd`, FS noise filter and extra-dir C string, blink
timer and `mac_ensure_blink_timer` calls, `monotonic_ms`, `NSAlert`, `NSUserDefaults` prefs,
`NSWorkspace` reveal/open-URL, watcher start/stop decisions, `MacFileSystem`, `MacHost` smoke
mode, IPC drain, startup sequence, argument parsing and snapshot setup.

Bridge rules: every callback runs through one `with_bridge` that (1) calls the app, (2) if
`needs_render()` schedules a redraw, (3) re-arms the one-shot timer only when
`next_wakeup_ms()` changed (delay computed with `host.now_ms()`), (4) updates the window
background only when it changed. A menu item triggered by a key press (`[NSApp currentEvent]`
is a key-down) forwards that key as `KeyDown`; mouse-chosen items send `Command(menu[i])`.

Expected size: `mac_adapter.m` ≈ 1.7k lines (all genuine OS glue); `main.rs` bridge only.

## 4. Implementation steps

Every step leaves `cargo test --workspace` green with zero warnings. Steps that change
behaviour or fix bugs bump PATCH and add a `CHANGELOG.md` entry; step 0 and pure internal
moves do not bump.

| # | Work | Done when |
|---|---|---|
| **0** | **Guardrails.** Update AGENTS.md (§6); fix docs (`A11yNode` claim, “~500 lines of ObjC”). Add `editor-platform/tests/boundary.rs` with a shrink-only allowlist of today's violations (§5). Remove the `unsafe` in `EditorApp::render` (`std::mem::take` the pixel `Vec`); add `#![forbid(unsafe_code)]` to `editor-core`, `editor-render`, `editor-app`. Gate `editor-macos` to macOS (stub `main`s, gated tests). Add a Linux CI job running `cargo test --workspace`. | Linux CI green; boundary test passes with the allowlist |
| **1** | **Correctness and deletions.** `temp_sibling` / `is_editor_temp` used by `fs.rs`, `document.rs` and the Rust FS filter, **then** delete the ObjC filter. Git cooldown sets `git_status_pending`. `PendingIpc` owns the stream; synchronous `respond`. Delete `confirm_discard`, `mac_confirm_discard` (`NSAlert`), `use_in_app_modal`, `next_confirm` (tests drive the in-app modal). `FileSystem` changes (§3). Delete `as_bgra_bytes`; `display_path_string` plain. | Bugs 1, 2, 3, 7 fixed with tests; allowlist shrinks |
| **2** | **Conventions.** `Os`, `HostInfo`, `Conventions::for_os`. Keymap matching and generated labels from `Conventions` (hand-written label strings deleted); `Modifiers.primary` set on event entry; `IgnoreRules` built from `Conventions` + `home_dir` and passed to the palette; reveal label from `Conventions`. Tests replace `cfg` with explicit `Os` and cover every `Os` (`app_tests.rs:192,724,2900,3965,4088`, `render_tests.rs:125`). `HostInfo` temporarily built in `editor-macos` until 3a. | No `cfg` in portable sources or tests; bug 8 fixed |
| **3a** | **`editor-os` (mechanical).** Create the crate; move `StdFileSystem` (+ `clonefile`; delete `MacFileSystem`), state/home dirs (`host_info()`), IPC transport + client, memory footprint (`perf_bench` uses it). `editor-cli` and `editor-macos` switch to `editor-os`; portable tests/examples use it as a dev-dependency. Git discovery/branch/trust check take `&dyn FileSystem`. | No `std::fs`/`env`/`extern` left in `editor-platform` src |
| **3b** | **`Services`.** Implement in `editor-os` (curl, `git`, reveal/open-URL, updater with one `locate_app`); the app uses `services` for git status/HEAD blob, update check/install/relaunch, reveal, open-URL (removes `lib.rs:6181-6230` `cfg`). CLI update/launch via `editor-os` (removes its `cfg`). `claim_or_forward` + `IpcCommand::Activate` (bug 4). Fold `Clipboard` into `PlatformHost` (`lib.rs`, `vim_exec.rs`). Add Windows CI. `#![forbid(unsafe_code)]` in `editor-platform`. | Portable crates and `editor-cli` contain no OS access; Windows CI green |
| **4a** | **Time.** `PlatformHost::now_ms`, `Wake`, app stamps the clock per event (bug 6), `next_wakeup_ms` over all deadlines; ObjC repeating blink timer → one one-shot timer re-armed by `with_bridge`. Tests set `HeadlessHost` clock (10 `Tick` sites). | `wants_tick_timer`, `mac_ensure_blink_timer`, `monotonic_ms` gone |
| **4b** | **Launch.** `LaunchConfig::parse`, `EditorApp::launch`, `editor_app::snapshot`; macOS `main.rs` keeps only adapter setup and the bridge. | Snapshot flags unchanged and verified in light/dark |
| **4c** | **Lifecycle, prefs, IPC, scroll.** `WindowVisible` / `WindowGeometry` / `WillTerminate` events (replace `trim_idle_caches`, `handle_will_terminate`, three geometry callbacks); portable prefs file with batched flush; window geometry saved by the app; app drains `IpcInbox`; `watch(roots, skip)` replaces both watch methods (app decides stop/resync); `ScrollUnit`. Smoke test asserts persisted geometry via app prefs. | `load_pref`/`save_pref`, `NSUserDefaults`, adapter IPC drain gone |
| **5** | **Menu and window.** `menu()` model; generic ObjC builder (native About/Hide/Hide Others/Show All kept); key-triggered menu items forward keys (bug 5); `show_window` / `hide_window` via `Conventions`. | `decode_menu_cmd` and hardcoded menu gone |
| **6** | **Hygiene.** C/Rust FFI struct size asserts (`_Static_assert` + `const` asserts); smoke test uses the live host with `MemoryFileSystem` (no smoke mode); final AGENTS.md/ARCHITECTURE.md/PLAN.md sync; delete `PORTABILITY_PLAN.md`. | Boundary allowlist empty; this plan file removed |

Visual changes (labels, menu) are verified with
`editor-gui --snapshot OUT.png --theme light|dark`.

## 5. Enforcement

- `#![forbid(unsafe_code)]` in `editor-platform`, `editor-core`, `editor-render`,
  `editor-app` (examples/tests are separate targets and are covered by the boundary test).
- CI: `cargo test --workspace` on macOS and Linux (from step 0) and Windows (from 3b).
  Adapters are gated to their OS.
- `editor-platform/tests/boundary.rs` scans `crates/editor-{platform,core,render,app}` —
  `src/`, `tests/`, `examples/`, `benches/` — skipping comment lines, and fails on:
  - `cfg(target_os`, `cfg(target_arch`, `cfg(unix`, `cfg(windows`, `cfg(not(unix`,
    `cfg(not(windows`; `extern "C"` / `extern {`; `process::Command`; `std::os::`;
  - in `src/` only: `std::fs`, `env::var`, `env::vars`, `current_dir`, `env::consts`,
    `std::net`, and string literals starting with `/usr/`, `/bin/`, `/tmp`, `/Library`,
    `C:\`;
  - any `[dependencies]` entry in those crates other than `editor-platform`, `editor-core`,
    `editor-render`.
  The allowlist (`path:pattern` pairs) may only shrink; it is empty after step 6.

## 6. AGENTS.md text (replaces the “Minimal platform adapter” bullet)

Also: update the Unicode bullet to mention `ImeComposition` only (accessibility seam:
planned); remove the trait list and line counts from the Engineering section; state that
internal refactors with no user-facing change do not bump the version.

```markdown
## Portability boundary (strict)

A new OS is supported by one adapter crate plus a few `cfg` arms in `editor-os` — never by
changing portable code. This is a hard rule. If a feature seems to need OS-specific code in a
portable crate, refine the interface instead.

### Layers
| Crate | Role | OS access |
|---|---|---|
| `editor-platform` | Contract: traits, plain data, `Conventions`, wire protocols, pure helpers, headless fakes | Never |
| `editor-core`, `editor-render`, `editor-app` | The portable editor | Never |
| `editor-os` | Shared OS code for every binary: files, IPC transport, app paths, HTTP, `git` process, updater, reveal/open-URL/launch. Implements `Services` once. | Yes |
| `editor-macos` (future `editor-windows`, `editor-linux`) | Adapter: window, event loop, presentation, glyphs, clipboard, file dialogs, file watching, native menu. Gated to its OS. | Yes |
| `editor-cli` | Binary built on `editor-os` | No `cfg` |

Portable crates depend only on each other and `editor-platform` (`editor-os` as a dev-dependency).

**OS access** = `std::fs`, `std::env::{var, vars, current_dir, consts}`, `std::net`,
`std::os`, `std::process::Command`, `extern`, `unsafe`,
`cfg(target_os | target_arch | unix | windows)`, and system paths or program names.
**Allowed in portable crates:** `std` collections, `sync`, `thread`, `time`, `process::id`,
and compile-time `env!`. Tests and examples follow the same rules, but may use `editor-os`
and real files.

### Where code goes
Put code in the highest layer that can hold it:
portable app → pure contract helper → `editor-os` → adapter.
Code belongs in an adapter only if it must call the native UI toolkit.

### Rules
1. **Portable code reaches the OS only through the contract:** `FileSystem`,
   `GlyphRasterizer`, `PlatformHost` (main thread), `Services` (any thread), `HostInfo`
   and `IpcInbox`.
2. **Adapters translate; the app decides.** Adapters convert native events, OS-defined input
   meanings (e.g. macOS Ctrl-click = secondary click), keycodes, coordinates and units to
   contract types. They respond to OS-initiated lifecycle (Dock reopen, system hide) and
   manage native resource lifetimes (surfaces, native-event batching). Timing, filtering,
   menus, shortcuts, preferences, user-facing text and app-initiated window/watch lifecycle
   live in portable Rust. An `if` about editor behaviour in an adapter is a bug.
3. **Every key goes through the portable keymap.** A native menu shows shortcuts and handles
   clicks; a menu item triggered by a key press forwards that key to the keymap.
4. **OS conventions are data.** `Conventions::for_os` is the only `match` on `Os`. Code reads
   convention fields; it never branches on the OS and never uses `cfg`. Tests cover every
   `Os`.
5. **Methods name capabilities, not mechanisms:** `watch` not FSEvents, `http_get` not curl.
   Policy that can be pure — git arguments and the repo trust check, ignore rules, temp
   names, preferences — stays portable and is tested on `FileSystem`.
6. **Adding a capability:**
   (a) build it on the existing contract if at all possible;
   (b) otherwise add the smallest method — to `Services` (written once in `editor-os`)
       before `PlatformHost` (written for every OS);
   (c) give it a degraded default so headless hosts and snapshots still work;
   (d) fake and test it headlessly;
   (e) implement it in every adapter in the same change.
7. **Keep the contract small.** Delete methods with no production caller and merge
   overlapping ones. A change that grows the contract must say why in its commit message.
8. **One source of truth.** Commands, menu, shortcuts, temp-file names, ignore rules and
   preference keys are defined once in portable Rust and passed to adapters as data.
9. **Adapters pull; the app never calls native code directly.** Adapters read what they need
   from the app (`needs_render`, `next_wakeup_ms`, `menu`, `window_background`,
   `initial_placement`) and deliver everything else as `InputEvent`s.
10. **The only native UI is the system file dialogs.** Everything inside the window is drawn
    by `editor-render`.

### Enforcement
- `#![forbid(unsafe_code)]` in `editor-platform`, `editor-core`, `editor-render` and
  `editor-app`.
- CI runs `cargo test --workspace` on macOS, Linux and Windows. Adapters are gated to their
  own OS.
- The `boundary` test rejects OS access in portable sources and forbidden dependencies in
  portable crates. Its allowlist may only shrink; never add to it.

### Porting checklist (all a new OS should need)
- **Adapter:** translate events to `InputEvent`; present `SurfaceMut` damage; set one one-shot
  timer to `next_wakeup_ms()`; provide `wake`; implement `GlyphRasterizer` and the 12
  `PlatformHost` methods (`watch` is recursive and may over-report; use `skip` to prune);
  report displays for `initial_placement`; optionally draw a native menu from `menu()`.
- **`editor-os` `cfg` branches:** fast file clone, app directory, IPC transport, updater,
  reveal / open-URL / launch commands, memory footprint.

If a port needs more than this, the interface is missing something: refine it.
```

## 7. Decisions deferred to the ports (contract unaffected)

| Item | When | Options |
|---|---|---|
| Vim Ctrl-keys vs Ctrl-primary shortcuts | Linux/Windows port | e.g. vim scope wins while vim mode is on |
| Windows IPC transport | Windows port | named pipe via `extern` in `editor-os`, or localhost TCP + token in a private file |
| Linux recursive watching | Linux port | inotify per directory, pruned with `skip` (already in the contract) |
| Self-update on Linux/Windows | those ports | `Services` defaults to unsupported; packaging decides |

## 8. Out of scope

- The Linux and Windows adapters themselves.
- Removing `request_redraw` (244 call sites) in favour of dirty tracking — an app-code
  cleanup with no portability gain.
- Clippy lints — the boundary test plus cross-OS CI cover the same ground.
- Considered and rejected: injecting the rasterizer into the app (borrow conflicts across
  112 internal sites); moving US-punctuation normalization out of the macOS key decoder
  (needs physical keycodes); collapsing the C callbacks into one (macOS-only churn); a
  generic subprocess capability (specific capabilities keep policy portable and testable).
