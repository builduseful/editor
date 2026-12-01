# AGENTS.md

## Project

`editor` — an ultra-lightweight, zero-dependency, custom-drawn native text editor
implemented in **Rust** (`std` only, zero third-party crates), with a minimal
platform adapter boundary (`editor-platform`) and a deterministic CLI (`editor`).
`PLAN.md` and `ARCHITECTURE.md` are the sources of truth for scope, decisions,
and architecture.

## Design and brand

This app follows the **Build Useful design system** for brand consistency: one ink,
a short ladder of greys, the operating system's UI typeface, a 2px spacing rhythm,
quiet controls, and colour only for state (danger / success / info). It is a brand
reference, not a component library.

- **Do not vendor the design system's web CSS/JS into this native app.** Implement
  the look natively in our pure-Rust custom renderer (`editor-render`).
- Use its tokens as the reference: ink and grey palette, light/dark themes, spacing
  scale, type ramp, subtle borders, minimal chrome. No accent hue.
- The resolved colour tokens live in one place:
  `crates/editor-render/src/theme.rs` (`Theme::light()` / `Theme::dark()`).
  Keep them in sync with the design system's colour tokens; never hard-code a
  colour elsewhere. The app offers System / Light / Dark and applies the matching
  theme.
- Use the system UI font (`FontStyle::Ui` / `UiBold`) for chrome; the system
  fixed-pitch mono face (`FontStyle::Mono` / `MonoBold`) for the document and
  technical values.
- Never commit local paths, personal data, or proprietary design-system files.
- `LICENSE` follows the design system's app-licence template.

### UI & interaction rules

- **Tokens for every value.** Colours come from `editor-render::theme`; spacing
  follows the 2px ladder; borders are hairlines.
- **No accent hue.** Colour marks state only (danger / success / info). Selection,
  current line, gutter and scrollbars are neutral greys — not blue.
- **Both themes, always.** Anything drawn must look right in light and dark;
  verify both (`editor-gui --snapshot OUT.png --theme light|dark`).
- **Quiet, minimal chrome.** No gradients, spinners, illustrations or decorative
  motion.
- **Copy style:** actions in sentence case starting with a verb; headings in Title
  Case; no exclamation marks.
- **100% custom-drawn controls** — zero native-control hybrids (`NSOutlineView`,
  `NSScrollView`, `NSTextField`, `NSAlert`). Every widget (viewport, gutter,
  overlay scrollbars, lazy sidebar, find/replace bar, go-to-line bar, quick open,
  project search, status bar, confirmation modal) is rasterized by `editor-render`.
- **The horizontal scrollbar keeps its own space** (`H_SCROLLBAR_STRIP_PT = 9.0`),
  clipping text cleanly so rows never collide with the thumb. Vertical scrolling
  clamps flush to the bottom of the viewport with no excess whitespace.
- **The file sidebar is lazy by construction.** Directories are read only when
  expanded or navigated into; selection is held by `PathBuf`; opening a file never
  re-roots the sidebar; left chevron expands inline, right chevron enters folder,
  breadcrumbs navigate back; right edge is drag-resizable (160–480 pt, persisted
  under `SidebarWidth`).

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
  portable crates. It has no exceptions; never add one.

### Porting checklist (all a new OS should need)
- **Adapter:** translate events to `InputEvent`; present `SurfaceMut` damage; set one one-shot
  timer to `next_wakeup_ms()`; provide `wake`; implement `GlyphRasterizer` and the 12
  `PlatformHost` methods (`watch` is recursive and may over-report; use `skip` to prune);
  report displays for `initial_placement`; optionally draw a native menu from `menu()`.
- **`editor-os` `cfg` branches:** fast file clone, app directory, IPC transport, updater,
  reveal / open-URL / launch commands, memory footprint.

If a port needs more than this, the interface is missing something: refine it.

Open decisions for the first Linux / Windows ports (the contract already allows each):
- Vim Ctrl-keys vs Ctrl-as-primary shortcuts (e.g. the vim scope wins while vim mode is on).
- Windows IPC transport: a named pipe in `editor-os`, or localhost TCP with a token in a
  private file.
- Linux recursive watching: inotify per directory, pruned with `skip`.
- Self-update: `Services` reports it unsupported until packaging decides.

## Engineering

- **Rust 2021, zero external crates (`std` only).** No third-party crates in
  `Cargo.toml`.
- **Clean, simple, refined over feature-bloated.** Always prefer a small,
  cohesive, deeply thought-through design over a clunky "has all the features"
  approach. Learn from great tools' core ideas and refine them to fit this
  editor rather than copying complexity or adding overlapping modes, shortcuts,
  or caches that don't clearly earn their keep.
- **Architectural craftsmanship over surface hacks.** Treat every feature,
  refinement, and bug fix as an opportunity to strengthen the underlying
  architecture — module boundaries, data flow, clarity, maintainability,
  extensibility, and performance — rather than bolting on workarounds or
  duplicating logic across layers.
- **Performance, memory, CPU, and battery first.** Every feature must stay
  extremely lightweight and resource-efficient across all platforms:
  - **Zero idle CPU and battery-friendly by design.** Never add busy loops,
    background polling timers, or speculative filesystem scans. Prefer OS
    event-driven primitives, coalesce bursty events, and stay completely idle
    when unfocused or hidden.
  - **Minimal memory footprint.** Prefer lazy loading/paging, compact flat
    tables, bounded caches, and zero unnecessary allocations on hot paths
    (typing, scrolling, lexing, layout, painting).
  - **Sub-millisecond hot paths and incremental rendering.** Redraw only
    damaged regions, keep edit/search/render latency flat even on very large or
    pathological files, and verify with benchmarks.
  - **Minimal disk and install footprint.** Keep binaries small and avoid
    scattering caches, metadata, or state files across the user's machine.
- **Strict portability boundary.** All OS access goes through the contract in
  `crates/editor-platform`; see **Portability boundary (strict)** below. The macOS
  adapter (`crates/editor-macos/`, ObjC/C compiled by system `clang` via `build.rs`)
  uses `IOSurface` for zero-copy dirty-rect compositing and CoreText strictly on
  glyph-atlas misses.
- **Focused Unicode**: strict UTF-8, English, programming languages, and an Emoji
  grapheme cluster subset (combining marks, VS15/VS16, skin tones, flag pairs,
  ZWJ chains, keycaps). `ImeComposition` and `A11yNode` seams keep future IME and
  accessibility integration clean.
- **Build, test, bundle, and benchmark commands**:
  - `cargo test --workspace` — run all unit, property/oracle, render, app, CLI,
    and live macOS window (`--gui-smoke-test`) tests (must compile with zero warnings).
  - `cargo build --release --workspace --bins` — build `target/release/editor`
    (CLI) and `target/release/editor-gui` (GUI).
  - `./target/release/bundle-app` — render the Build Useful `.icns` icon in pure
    Rust and package + ad-hoc sign `target/release/Editor.app`.
  - `cargo run --release -p editor-app --example perf_bench` — run the 60 MB / 1M
    line + 10 MB single-line + Retina frame + macOS `phys_footprint` benchmark.
  - `./target/release/editor-gui --snapshot OUT.png --theme light|dark --size WxH --sidebar-root DIR [FILE]`
    — headless CoreText Retina PNG snapshot for visual verification.

## Versioning & changelog

- **Single source of truth:** `[workspace.package] version` in `Cargo.toml`
  propagates automatically to `editor`, `editor-gui`, `Editor.app` (`Info.plist`),
  and `.github/workflows/release.yml` (which verifies that pushed `vX.Y.Z` tags
  match `Cargo.toml`).
- **Bump SemVer on user-facing changes:**
  - Bump **PATCH** (`X.Y.Z+1`) for bug fixes, performance/memory optimizations,
    and UI polish.
  - Bump **MINOR** (`X.Y+1.0`) for new user-facing features.
  - Bump **MAJOR** (`X+1.0.0`) for breaking CLI/IPC schema changes or major
    milestones.
  - Do not bump on doc-only, CI-only, or purely internal refactor commits with no
    user-facing change.
- **Update `CHANGELOG.md`** with concise entries under the matching version
  whenever bumping `Cargo.toml`, and rebuild `Editor.app` (`./target/release/bundle-app`)
  when packaging locally.

## Repo hygiene

- **Never add or commit personal information.** No personal paths (`/Users/...`,
  home directories, usernames), local machine details, emails, tokens, or
  secrets in any tracked file, test, comment, or commit message.
- Keep tracked files minimal and commit in clean, logical chunks.
