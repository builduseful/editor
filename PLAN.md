# editor — Rust v2 Architecture & Implementation Plan

> Zero-dependency, custom-drawn, ultra-fast native text editor in Rust following
> the **Build Useful** design system.
>
> This plan has been critically reviewed twice for architectural boundaries,
> performance bottlenecks, macOS event/menu nuances, pathological file inputs
> (100 MB single lines, multi-GB files), and cross-platform portability.

---

## 1. Core Architectural Decisions

| ID | Decision | Rationale |
| --- | --- | --- |
| R1 | **100% Pure Rust (`std` only), zero third-party crates.** | Full control, sub-second incremental compiles, tiny binaries, zero supply-chain bloat, offline builds. |
| R2 | **Strict Portability Boundary (`editor-platform` contract, `editor-os`, thin adapters).** | Portable crates never touch the OS: they use `FileSystem`, 2-method `GlyphRasterizer`, `PlatformHost` (main thread), `Services` (any thread, written once in `editor-os`), `HostInfo` / `Conventions` data and `IpcInbox`, enforced by the `boundary` test. A new OS is one adapter crate plus a few `cfg` arms in `editor-os` (see AGENTS.md). |
| R3 | **Custom CPU Software Rasterizer + Shelf-Packed Glyph Atlas (`editor-render`).** | Pixel-identical rendering across all OSes, zero native-control hybrids (`NSOutlineView`/`NSScrollView`/`NSTextField`), O(1) 96-entry direct-indexed ASCII table, sub-millisecond dirty-rect & scroll-blit frames. |
| R4 | **Monoid Order-Statistic B-Tree Piece Table (`editor-core`).** | Associative CRLF-aware `Summary { bytes, breaks, starts_with_lf, ends_with_cr }` keeps exact line counts across arbitrary edits in O(log N). Paged 512 KB base cache + 16 KB lazy SWAR indexing opens multi-GB files in < 1 ms. |
| R5 | **32-Byte SWAR & Linear-Time Regex in 100% Safe Rust.** | 4×`u64` unrolled SWAR scanning, rarest-pair byte filtering, and a ReDoS-proof Thompson NFA / PikeVM regex engine (`O(N × M)`) with literal/alternation prefilters and `$0`–`$9` capture replacement. |
| R6 | **Focused Unicode: UTF-8, English, Code, & Emoji Subset.** | Fast 1-byte ASCII path + clean UAX #29 Emoji subset (combining marks, VS15/VS16, skin tones, flag pairs, ZWJ chains, keycaps). |
| R7 | **Future-Ready IME & Accessibility Seams.** | `ImeComposition` (preedit + caret rect) and `A11yNode` snapshot live in the core render/app contracts without bloating v1. |
| R8 | **Build Useful Design System Tokens Only.** | Exact Light & Dark tokens in `editor-render::theme`; one ink, neutral grey ladder, 2px spacing rhythm, hairlines, colour strictly for state (danger/success/info). |
| R9 | **Single-Source Versioning & Self-Contained Distribution.** | `[workspace.package] version` in `Cargo.toml` feeds every binary and `Info.plist`. On macOS, `Editor.app` bundles both `editor-gui` and `editor` inside `Contents/MacOS/` so GUI and CLI stay atomically version-locked with a single symlink in `PATH`. |
| R10 | **Single `Document`, Pluggable File-Type Views (Zero WebView).** | Every file remains backed by one `editor-core::Document` (Undo/Redo, Hot Exit, Git diff, CLI/IPC). File-type-specific views sit behind a thin `FileViewKind` + per-pane `ViewMode` (`Source` \| `Specialized`) seam and render natively through `editor-render` using Build Useful tokens—zero embedded WebView or scripting VM. |

---

## 2. Workspace Crate Graph

```text
crates/
├── editor-platform/   # The contract: traits (FileSystem, GlyphRasterizer, PlatformHost, Services),
│                      # plain data (InputEvent, HostInfo, Conventions, Menu, Prefs), wire
│                      # protocols (IPC, update manifest), pure helpers (ignore rules, git
│                      # parsing, SemVer, SHA-256) and headless fakes. No OS access.
├── editor-core/       # PieceTree, 32-byte SWAR, linear-time Regex, Search,
│                      # Myers line diff, Grapheme/Emoji, Undo, Syntax plugins, Document
├── editor-render/     # Build Useful Theme, GlyphAtlas, Painter, Viewport, Sidebar,
│                      # TabStrip, TextInput, Find/Replace, Two-Pane Palette & SearchSlab,
│                      # Pins, Shortcuts Overlay, Modal Confirm, Status Bar
├── editor-app/        # Platform-agnostic App controller (Keymap, menu model, launch,
│                      # Buffers, 2×2 Panes, Multi-Cursor, Vim mode, Session store,
│                      # AutoPairs, FS Undo, prefs, wakeup deadlines, a11y snapshot)
├── editor-os/         # OS code shared by every binary: StdFileSystem, app paths, IPC
│                      # socket, Services (HTTPS, git, reveal/open-URL), updater, launch
├── editor-cli/        # Deterministic JSON CLI (`editor` binary): read, write, edit,
│                      # info, validate, batch, live IPC commands, version, schema
└── editor-macos/      # macOS adapter (ObjC/C via build.rs): window and event loop,
                       # CoreText rasterizer, IOSurface zero-copy blit, FSEvents, native
                       # menu drawn from `menu()`, file panels, drag-and-drop,
                       # + Editor.app packager with pure-Rust icon
scripts/
└── install-macos.sh   # Minimal atomic macOS installer & uninstaller (zero scattered files)
```

---

## 3. Completed Milestones

### Chunk 1 — Archive + Plan + Foundation
- [x] Archive original C++ v1 implementation (subsequently removed; preserved in git history).
- [x] Establish 6-crate Rust workspace with zero external crates.
- [x] Commit archived original implementation, `PLAN.md`, and initial 6-crate foundation.

### Chunk 2 — Core Engine Hardening (`editor-core` + `editor-platform`)
- [x] **Lockfile + APFS Tail CoW Save**: advisory lockfile (`<path>.editor.lock`, `O_CREAT|O_EXCL`) and `clone_pwrite_tail` CoW save path.
- [x] **External Mutation Detection**: `Document::check_identity(fs)` returning `Unchanged | ReloadedClean | StaleDirty`, wired into `FocusChanged(true)` and `FSEvents`.
- [x] **Pathological Single-Line Protection**: `Document::read_line_window(line, byte_start, max_bytes)` + `line_byte_len(line)`.
- [x] **Multi-Line Bracket Matching + Tree Hygiene**: `find_matching_bracket` (up to 32 KB scan) + leaf-merging on sparse B-tree deletes.
- [x] **Expanded Stress & Fuzz Tests**: randomized PieceTree oracle, heavy delete compaction, lockfile tests, external mutation tests, 2 MB single-line window tests.

### Chunk 3 — Renderer & Custom UI (`editor-render` + `editor-app`)
- [x] **True Dirty-Rect Partial Redraws**: caret blink marks only the caret line rect dirty (`~5–10 µs` frames).
- [x] **Huge Single-Line Viewport Fast Path**: O(1) ASCII column calculation + windowed line reading.
- [x] **Custom-Drawn In-App Confirm Modal**: pure-Rust modal overlay ("Save Changes to …?") with keyboard shortcuts.
- [x] **Editor Ergonomics**: matching bracket highlight, indent guides, gutter line selection, multi-line Tab/Shift+Tab, Duplicate/Move/Delete Line, Toggle Line Comment, multi-cursor (`⌘D`, `⌥`+Click, vertical/horizontal arrows), 2×2 split panes with drag-and-drop, pinned working set (`⌘1`–`⌘9`), Vim mode + leader chords, and data-driven `Keymap` + `⌘K` Shortcuts overlay.

### Chunk 4 — Deterministic CLI (`editor-cli`)
- [x] Hand-rolled strict zero-dependency JSON parser (`json_parse.rs`) with unit tests.
- [x] Global `--root DIR` symlink-safe confinement (`E_OUTSIDE_ROOT`), `read` line & byte axes, `edit` match & positional forms with `--dry-run`, transactional `batch` JSON-lines with `--check` and rollback.
- [x] Per-user `0600` Unix-socket IPC (`status`, `open`, `split`, `pin`, `goto`, `select`, `insert`, `find`, `save`, `syntax`, `action`, `close`/`quit`) and enclosing-bundle launch resolution.

### Chunk 5 — macOS Adapter, Preferences, Drag-and-Drop & `Editor.app` Bundle (`editor-macos`)
- [x] `IOSurface` zero-copy dirty-rect presentation, `FSEvents` directory watcher, `keyDown:` modifier-safe + UTF-8/emoji dispatch (blocking AppKit PUA function keys from text entry), `NSUserDefaults` preferences, drag-and-drop, Finder Open With (`CFBundleDocumentTypes`), and standard macOS App Menu (`About editor`, Hide, Quit).
- [x] Pure-Rust Build Useful `.icns` generator + `bundle-app` packager embedding both `editor-gui` and `editor` inside `Editor.app/Contents/MacOS/`.

### Chunk 6 — Search Engine, Huge-Folder Streaming, Versioning & Distribution
- [x] **32-Byte SWAR & Linear-Time Regex**: rarest-pair SWAR scanning, branchless ASCII CI search, ReDoS-proof Thompson NFA / PikeVM regex engine, `$0`–`$9` capture replacement, and Find/Replace `W` & `.*` toggles.
- [x] **Two-Pane Quick Open (`⌘P`) & Search in Files (`⇧⌘F`)**: live syntax-highlighted preview, automatic resume, bounded 20 MB modal-lifetime `SearchSlab` (100% freed on close).
- [x] **Per-OS Ignore Rules, `.gitignore`, & Hybrid Streaming**: declarative per-OS ignore tables + hierarchical `.gitignore` in `editor-platform::ignore`; 8 ms sync head-start → cancellable background streaming via `MainLoopWaker` so huge directories like `$HOME` stay instant and 0% idle CPU.
- [x] **Sidebar Polish**: lazy tree, drag-resizable width, left/right dock, keyboard navigation, and right-click `Copy Path` / `Copy Relative Path`.
- [x] **Single-Source Versioning, Minimal macOS Installer & GitHub Releases Auto-Updater**: `editor-platform::{version, update}` (SemVer, pure-Rust SHA-256, CDN `release.json` manifest, host allowlist, App Translocation/dev guards, atomic bundle swap), `NSURLSession` native HTTPS check (once per 24h on launch + manual **Check for Updates…** / `editor update`), `scripts/install-macos.sh` (source build, `--from-release`, and standalone `curl | sh`), `.github/workflows/{ci,release}.yml`, `README.md`, and updated `ARCHITECTURE.md` / `PLAN.md`.

### Chunk 7 — Zero-Idle-CPU Git Awareness, Monorepo/Nested-Repo Support & Search/Multi-Cursor Polish
- [x] **OS-Agnostic Git Awareness (`editor-platform::git` + `editor-core::diff`)**: pure-Rust `.git/HEAD` branch display (supporting worktrees, submodules, detached HEAD, rebase/merge/cherry-pick), live in-memory Myers O(ND) gutter diff ticks over FNV-1a line hashes with `⌥F5`/`⇧⌥F5` hunk navigation, lazy sidebar `.gitignore` dimming and `M`/`A`/`U`/`!` + folder dirty-dot cues via single-flight, pathspec-scoped, lock-free `git --no-optional-locks status` with adaptive backoff.
- [x] **Monorepos & Repos-within-Repos**: innermost-repo resolution for active file branch & gutter diff, bounded 4-repo `GitStatusCache`, ancestor `.gitignore` loading with exact Git anchoring (`LayerScope::Ancestor`), nested `.git` boundary isolation in sidebar and workspace walker, and dual-path single-stream `FSEvents` watching of external `.git` directories with C-level filtering.
- [x] **Multi-Cursor Completion & Search in Files Polish**: atomic `Document::edit_multi` for `⌘⌫`, `Shift+Tab`, `⇧⌘D`, `⇧⌘K`, and `⌘/` across all carets; opt-in `Paths` glob/negation filter (`*.rs, crates/, !tests/`) and opt-in `Replace` in Files gated by custom `ConfirmModal` (updating open/split/parked buffers in-memory + undoable, unopened files atomically).

### Chunk 7½ — Portability Boundary
- [x] **Strict OS boundary**: `editor-os` crate for shared OS code; `Services` contract (git, HTTPS, updater, reveal/open-URL, wake); `Conventions::for_os` as the only OS switch (shortcut matching and labels, menu layout, close-window behaviour, ignore tables); portable prefs file, launch sequence, menu model, one-shot wakeup timer, IPC drain and watch decisions in `editor-app`; FFI layout asserts; `boundary` test with an empty allowlist; Linux and Windows CI.

---

## 4. Next Planned Milestones

### Chunk 8 — File-Type View Seam & Print-Quality Markdown Live Preview
- [x] **Phase 1 — View Mode Seam & Proportional Italic Fonts (`editor-platform`, `editor-render`, `editor-app`, `editor-macos`)**:
  - Add `FontStyle::UiItalic` and `FontStyle::UiBoldItalic` to `editor-platform::raster` and `mac_adapter.m`, plus scheme-allowlisted (`http://`/`https://` only) `PlatformHost::open_url`.
  - Add `crates/editor-render/src/view.rs` defining `FileViewKind` (`Markdown` now; extensible for future views), per-pane `ViewMode` (`Source` \| `Specialized`), `FileViewAction`, and lazy `Option<SpecializedView>` (`None` / zero layout memory for non-matching files and parked tabs).
  - Default `.md`, `.markdown`, and `.mdx` files to `ViewMode::Specialized` (Live Preview); remember explicit per-tab toggles in `BufferMeta`, and auto-activate when saving an `Untitled` buffer as `.md`.
  - Add a quiet Build Useful toggle pill (`Source` / `Preview`) in `TabStrip` (single pane) or each matching pane's `24pt` header (split panes, allowing Live Preview and Source side-by-side on the same live-synced file), plus `⌥⌘E` and Command Palette command.
- [x] **Phase 2 — Pure Markdown Parser & Smart Editing (`editor-core::markdown`)**:
  - Expose `SyntaxCache::line_start_state(line)` for O(1) fenced-code state parity with `MarkdownPlugin`.
  - Pure, zero-dependency block classifier (headings `H1`–`H6`, paragraphs, nested bullet/ordered/task lists, multi-line blockquotes, callouts `> [!NOTE|TIP|IMPORTANT|WARNING|CAUTION]`, horizontal rules, fenced code blocks, bounded `<= 64`-line GFM table detection with column alignments, and line-0 YAML frontmatter).
  - CommonMark-safe inline span parser (`***`, `**`/`__`, `*`/`_` with intraword `_` guard so `foo_bar_baz` stays plain, `~~`, `` ` `` / `` `` ``, `[label](url)`, backslash escapes).
  - Pure helpers for single-byte undoable checkbox toggle (`[ ]` ↔ `[x]`) and fenced-code-aware smart `Enter` (continues lists/tasks/blockquotes outside code fences, clears empty prefix cleanly, preserves code auto-indent inside fenced code blocks).
- [x] **Phase 3 — Print-Quality Live Preview Renderer (`editor-render::markdown_live`)**:
  - Centered readable column (`~740pt` max width, Build Useful Light & Dark tokens, proportional UI typography for prose/headings, mono for inline code pills and syntax-highlighted fenced code cards, zero line-number gutter).
  - Print-identical presentation when not editing: formatted grid tables (header tint, hairlines, column alignment, inline formatting), collapsed code-fence padding with quiet language label, compact YAML frontmatter strip, callout cards using semantic state tokens, continuous blockquote bars, hanging wrap indent on nested lists/checkboxes, hidden link URLs, and clean horizontal rules.
  - Calm, zero-jump editing: hanging active block markers (`## `, `> `) in the left margin so clicking/double-clicking never shifts headings horizontally; bullets/numbers/clickable checkboxes stay rendered unless the caret enters the prefix bytes; inline delimiters reveal only on the individual touched span; YAML frontmatter reveals raw text while the cursor is inside; tables stay printed while editing cell-by-cell (`Tab`/`Shift+Tab`/`Enter` navigation, `+ Row`/`+ Col`, escaped `|`), revealing only the `| --- |` row in place when the caret reaches it; explicit `\n` stays a visual line break.
  - Single-source-of-truth `LaidOutLine` backing paint, bidirectional `offset ↔ (x, y)` hit-testing, caret & Vim proportional block caret, multi-cursor/selections, search match highlights, and visual `↑`/`↓` movement; O(1) incremental line layout cache keyed by `(doc_gen, width, font_q, active_sig)`.
  - Shares `Viewport`'s `scroll_top_line`, `scroll_sub_y_px`, `font_size_pt`, and `last_caret_rect` (keeping `Live Preview ↔ Source` anchored on the exact same line and preserving partial caret-blink redraws), with `VerticalOverlayScrollbar`, exact cumulative height prefix table (`<= 4,096` lines) + large-file fallback, and explicit zero-height scroll stepping over collapsed separator/frontmatter lines.
- [x] **Phase 4 — `EditorApp` Integration & Verification**:
  - Route through a clean 8-method view dispatch in `EditorApp` (`draw`, `ensure_caret_visible`, `hit_test`, `move_vertical`, `mouse_down`, `mouse_move`, `mouse_up`, `scroll_by`), plus `⌘+Click` on local `.md` links (opens in `editor`) and `http(s)://` links (opens in default browser).
  - Unit & integration tests (parser, tables, frontmatter, callouts, intraword `_`, smart `Enter`, checkbox toggles, bidirectional hit-testing, split-pane live sync), Light & Dark Retina snapshots, and `--gui-smoke-test`.

### Future Milestones
- [ ] **Additional Built-In File-Type Views** (plugging into `FileViewKind` + `ViewMode` + `SpecializedView`):
  - **API Collection & OpenAPI View**: default structured request-runner view for OpenCollection files (`https://spec.opencollection.com/`), plus optional OpenAPI spec detection offering a conversion prompt into an OpenCollection view (with `Source` always one toggle away).
  - **SQL Query Runner View**: default lightweight query-runner view for `.sql` files (query execution, results table, connection selector) backed by the same `Document`.
- [ ] **Rust-Only View Extensions (Zero WebView, Zero `.dylib` Risk)**:
  - Out-of-process compiled Rust binary extensions plugged into the same `FileView` seam via a lazy `ExternalViewHost` adapter (spawned only while a matching file is open, terminated on close for 0% idle CPU, crash-isolated, and OS-sandboxable with declared capabilities).
  - Extensions speak a compact local pipe protocol emitting a declarative **Build Useful UI tree** (`Split`, `Stack`, `Row`, `Heading`, `Text`, `CodeView`, `Input`, `Button`, `Table`, `Badge`, `Divider`) + `Document` edits, rasterized natively by `editor-render` in both Light & Dark themes with no Rust ABI fragility or embedded runtime bloat.
- [ ] **Cross-Platform Adapters & Native Seams**: Linux (`editor-linux`; consider static `musl` for the CLI and an older LTS `glibc` baseline like `ubuntu-22.04` or `debian:bookworm-slim` for GUI release portability) and Windows (`editor-windows`) adapters behind `editor-platform`, plus native `NSTextInputClient` (IME) and `NSAccessibility` wired to the existing `ImeComposition` / `A11yNode` seams.
- [ ] **Distribution Polish (Optional)**: Apple Developer ID signing & notarization in `.github/workflows/release.yml` and Homebrew cask.
