# Changelog

All notable user-facing changes to `editor` are documented here.
The workspace version in `Cargo.toml` (`[workspace.package] version`) is the
single source of truth for `editor`, `editor-gui`, `Editor.app`, and GitHub Releases.

## [0.6.4] - 2026-12-01

### Changed
- **Menu shortcuts come from the keymap:** the menu bar and every shortcut label are generated from the one shortcut table, so they always show the keys that actually run each command.
- **Settings live in one small file** in the editor's private state folder, written in batches (about a second after the last change, and when the window loses focus, hides or quits). Settings from earlier versions are not carried over: this version starts with the defaults.
- **Mouse wheels scroll by the real line height** of the document instead of a fixed 18 points.
- Choosing a menu command while the window is closed or hidden brings the window back (except Quit, Check for Updates and theme changes).

### Fixed
- **Menu shortcuts respect context:** a shortcut that matches a menu item now goes through the same keymap as typing, so context-specific bindings and vim mode win. For example, `⌘G` with the find bar open finds the next match instead of opening Go to Line.
- **Opening the editor a second time hands over to the running window** (with any file or folder you passed) instead of starting a second copy that ignores CLI requests.
- **Timers no longer drift or spin:** the caret blink and every other deadline share one one-shot timer that fires only when something is due, and input events always read a fresh clock.
- **Git status no longer goes stale:** a file change during the git refresh cooldown is now deferred until the cooldown ends instead of being dropped.
- **File changes are never silently missed:** when the system drops or coalesces file events (bursts of more than 256 changes, or an overflowing event queue), the editor reconciles everything it shows. The editor's own save temporaries are recognised everywhere from one list, so they never trigger refreshes.
- **CLI requests that close or quit the editor always get their reply:** replies are written before the editor acts on them.

### Security
- The CLI socket lives in a private per-user folder rather than the shared temp folder (with the old owner-only `/tmp` path as a last resort).
- `git` runs without credential prompts or optional locks, with stdin closed and its output capped; oversized output stops the process.
- Revealing files and opening links only accept absolute paths and vetted `http(s)` URLs, checked again just before anything runs.
- Update downloads are unpacked into a freshly created owner-only folder.
- The editor's private state folder is made owner-only again if its permissions were loosened (symlinks are never followed).
- Links containing quotes, angle brackets, backslashes or backticks are refused before reaching the system's URL opener.
- Session state and hot-exit backups are owner-only from the moment they are created (`0600` files, `0700` directories), instead of being tightened after writing.
- **Opening an untrusted folder can no longer run its code through `git`:** the repository's config is read with Git's own grammar (line continuations, quoted section names, several headers per line, byte-order marks), so a hidden filter driver or include is always seen and the repository refused. Git is then pointed at exactly the repository that was checked, never one it finds on its own, and never fetches missing objects from a repository-chosen remote.
- Saving over an existing file writes through an owner-only temporary, so the new contents of a private file (such as `~/.netrc`) are never briefly readable by other users.
- Undoing a sidebar delete restores an owner-only file owner-only.
- The fast copy-on-write save is only used in folders other users cannot write to (or sticky ones like `/tmp`); in shared folders the editor saves with a full atomic rewrite, so nobody can redirect the write into another file.
- Updates are only downloaded from GitHub's release hosts, not its user-content hosts.
- The CLI socket bounds how many requests can wait for the editor and no longer echoes unrecognised input back to the client.
- Copy-on-write saves pass file paths to the system byte-for-byte, so names that are not valid UTF-8 are never mangled.

## [0.6.3] - 2026-11-29

### Changed
- **`Enter` on an empty nested list item steps out a level** instead of erasing the line: it becomes the parent list's next item (same bullet, the next number, or a fresh `- [ ] ` task), and a second `Enter` on the top-level item ends the list. Empty nested quotes step out one `>` at a time. Each step undoes on its own.

## [0.6.2] - 2026-11-29

### Fixed
- **Syntax highlighting could go stale after edits:** when an edit landed above a region the incremental lexer had only partly re-lexed (for example typing ```` ``` ```` to open a fence, then editing a line above it before scrolling), lines after the fence could keep their old highlighting and Markdown block styling. The syntax cache now never trusts convergence before its re-lex frontier, shifts pending edit bounds with later line-count changes, and `Document::lex_line` always lexes from an up-to-date start state.
- **Line edit journal is exact for CR and CRLF files:** edits that split or join a `\r\n` pair, or land in CR-only files, now always re-measure the right Markdown lines, at no extra cost per keystroke.
- **Frontmatter re-measures precisely:** editing near the top of a Markdown file without frontmatter no longer re-lays out its first 64 lines, and lines inserted inside frontmatter always re-measure its moved closing `---`.
- `Shift` + scroll and horizontal trackpad gestures now pan unwrapped code blocks in inactive split panes too.

## [0.6.1] - 2026-11-29

### Added
- **`Shift` + scroll scrolls sideways** in the Source view and over unwrapped Markdown code blocks (gestures the OS already turned horizontal pass through unchanged).

### Fixed
- **Flat typing latency in long Markdown files:** Live Preview now updates its height table only for the lines an edit touches (plus the table, quote, frontmatter or fence they belong to), using a small line-edit journal in `Document`. A keystroke in a 4,000-line file drops from ~45 ms to under 1 ms.
- **Drag-selecting while editing can no longer leave the caret past the end of the document:** any edit ends an in-progress drag selection.
- Changing the tab width now re-measures Live Preview line heights.

### Changed
- Wrapped Markdown code blocks break at word boundaries, exactly like the Source view: both now share one code wrap rule (`wrap_code_rows`).

## [0.6.0] - 2026-11-29

### Added
- **Print-quality Markdown Live Preview (default for `.md` / `.markdown` / `.mdx`):** renders Markdown directly over `Document` in a centered `740pt` reading column with proportional UI typography (`Ui`, `UiBold`, `UiItalic`, `UiBoldItalic`), H1–H6 hierarchy, bold/italic/strikethrough/inline-code pills, hidden-URL links (`⌘+Click` opens local `.md` files in `editor` and `http(s)://` URLs in your default browser), nested lists with hanging wrap indent, clickable undoable task checkboxes (`[ ]` ↔ `[x]`), continuous blockquote bars and callout cards (`> [!NOTE|TIP|IMPORTANT|WARNING|CAUTION]`), horizontal rules, syntax-highlighted fenced code cards with collapsed fences, formatted GFM grid tables, compact YAML frontmatter strips, hanging zero-jump active block markers, per-span inline reveal, fenced-code-aware smart `Enter`, and `VerticalOverlayScrollbar`.
- **Delightful table editing in Live Preview:** tables stay a printed grid while you edit cell-by-cell; `Tab` / `Shift+Tab` move between cells (appending a row after the last cell), `Enter` moves down a row (appending at the end, and ending the table from an empty last row), quiet `+ Row` / `+ Col` actions insert next to the caret's cell as one undo step, a typed `|` becomes an escaped `\|`, and the `| --- |` row reveals in place only when the caret reaches it.
- **Code block actions:** every fenced code block has quiet `Copy` (copies the body without fences, confirming with `Copied`) and `Wrap` / `Unwrap` actions; unwrapped blocks scroll horizontally with the trackpad and follow the caret.
- **Pluggable File-Type View seam (`FileViewKind` + per-pane `ViewMode`):** adds a quiet `Source` / `Preview` toggle pill in the Working-Set Tab Strip (single pane) or each matching pane's header (split panes, enabling side-by-side Live Preview + Source on the same file), `⌥⌘E` shortcut, Command Palette action, status-bar mode badge (`Markdown · Live` / `Source`), and per-buffer toggle memory with zero memory overhead on non-matching code files.

### Fixed
- **Crash when switching between pinned Markdown files:** every `Document` now draws its `generation()` from one process-wide counter (plus a stable `id()`), so no layout cache can mistake one buffer's text for another's; Live Preview also drops per-document view state whenever its pane shows a different document.
- **Clicking a task checkbox only toggles it:** no caret move, no scroll back to the caret.
- **Zero-jump caret movement:** blank lines, code fences and horizontal rules keep the same height whether or not the caret is on them.

### Changed
- Fenced code blocks lay out on the Source view's code grid (shared `code_line`: same lexers, colours, tab width and wide-glyph cells); the palette preview uses the same primitive.
- Backslash escapes (`\*`, `\|`) render as their literal character, revealing the `\` only under the caret.

## [0.5.2] - 2026-11-29

### Changed
- **Idle memory reclamation & glyph atlas shrinking:** `GlyphAtlas::clear()` now shrinks its alpha backing buffer back to `256×256` (`64 KB`) and frees the color emoji atlas (`0 B`) instead of retaining high-water allocations; added a cross-OS `EditorApp::trim_idle_caches()` hook invoked on window close, hide (`⌘H`), and minimize (`⌘M`) to release reconstructible page caches, closed Quick Open file lists, word-wrap caches, and oversized glyph atlases without disturbing edits, undo history, scroll position, or open modals.
- **macOS minimize lifecycle & Objective-C size:** added `windowDidMiniaturize:` / `windowDidDeminiaturize:` parity with hide/unhide (stopping timers/FSEvents and releasing `IOSurface`s while minimized, then restoring cleanly on deminiaturize) and compiled the Objective-C adapter with `-Os`.

## [0.5.1] - 2026-11-29

### Fixed
- **Quick Open, Search in Files & Command Palette scrollbars:** added a shared quiet vertical overlay scrollbar (`VerticalOverlayScrollbar`) with hover highlight, smooth thumb dragging, and track page-clicking to both the results list (across `⌘P`, `⇧⌘F`, and `⇧⌘P`) and the live syntax-highlighted file preview pane (`⌘P` and `⇧⌘F`), hidden whenever content fits.
- **Full-file preview scrolling for longer files:** kept initial file selection O(1)-fast (`16 KB` window with proportional scrollbar sizing and on-demand visible-line syntax lexing) while lazily promoting files up to `2 MB` to full-file scrolling the first time you scroll or drag the preview scrollbar—preserving the visible line around Search in Files matches with zero jump, and displaying a quiet `Excerpt (size)` indicator for >`2 MB` files.

## [0.5.0] - 2026-11-29

### Added
- **Window size & position persistence:** remembers window bounds, fullscreen state, and display identity across restarts with multi-monitor support and safe clamping/re-centering when an external display is rearranged or unplugged.
- **Live macOS window smoke test:** added `editor-gui --gui-smoke-test` (and `crates/editor-macos/tests/gui_smoke.rs`) to verify real `NSWindow` + `IOSurface` rendering, live resize, hide/reopen, and window geometry persistence in ~0.2 s with zero Dock bounce or focus steal.

### Changed
- **Top-left sidebar toggle:** moved the left-docked sidebar toggle button to the top-left corner so opening and minimizing share the exact same pointer target.

### Fixed
- **Live window resize flicker:** eliminated black flashes during live window resizing on macOS by avoiding premature `IOSurfaceSetPurgeable` on in-use surfaces, synchronizing backing-view redraws through `updateLayer`, and matching the window background color to the active theme surface.

## [0.4.3] - 2026-11-28

### Fixed
- **Split-pane focus & Quick Open split:** clicking a split pane's header now clears sidebar, Find/Replace, and Go-To-Line focus so keyboard and Vim shortcuts (`<Space>1`–`9`, `g1`–`g9`) route immediately to the clicked pane; Quick Open and Search in Files split actions (`⌃V` / `⌃X`) now open already-open files directly in the new split pane instead of teleporting back to the existing pane.

## [0.4.2] - 2026-11-28

### Fixed
- **macOS FFI & adapter hardening:** added null/nil guards for UTF-8 strings, preferences, window titles, discard alerts, and FSEvents watchers in `mac_adapter.m`, clamped `IOSurface` and framebuffer dimensions (`<= 16384` / `--size <= 8192`), forwarded `rightMouseUp:`, added `@autoreleasepool` and bounds checks in `fsevents_callback`, and cleared callbacks/timers/FSEvents on teardown.
- **Core engine, search, diff & syntax:** indexed lazy piece-tree regions before sampling `lines_before` in `Document::edit` so `SyntaxCache` stays aligned, preserved adjacent regex match context and CRLF `$` capture expansion in `Document::replace_all`, matched `PieceTree` line breaks (including lone `\r`) in `diff::hash_lines_bytes`, added a 4096-byte overlap window to `find_regex_in_tree` for >256 KB single-line and multiline matches, and preserved multiline lexer state across multi-line HTML `<script>`/`<style>` tags, Markdown fenced C++ raw strings, and JS block comments inside `${ ... }`.
- **Split panes, multi-cursor, Vim & keymap:** prevented same-buffer split-pane data loss across Hot Exit backups, undo sync, and pane closing, wired full post-save housekeeping for `IpcCommand::Save`, cancelled in-flight drags on focus loss, propagated zoom changes to all split panes, synced word-wrap on file rename, included 0-byte dirty files in Project Search overrides, fixed multi-cursor `Shift+Tab` (preserving per-cursor columns and leaving clean unindented files untouched), fixed rightward tab-drag off-by-one, snapped UTF-8 carets on parked `replace_all` and `move_current_line`, cleared `extra_cursors` on Go-To-Line and IPC navigation/insert, exited Vim Visual mode on unmodified single-click, fixed Vim `2d3w`, `Vjj`/`Vjk`, `dd` at EOF, and linewise `p` at EOF, and resolved the non-macOS `swap-panes` chord collision.
- **Renderer, theme tokens & overlays:** moved modal scrim colors into `Theme::scrim`, made `SyntaxThemeConfig::apply_json` atomic on error, fixed windowed >16 KB line caret/selection boundaries, clamped horizontal scroll on zoom-out and window widen, preserved `last_caret_rect` during partial redraws, added vertical scrolling and scrollbar to `PinsOverlay`, fixed Project Search >4 KB single-line previews, indentation highlight end-offsets, chunk-overlap deduplication, glyph advance, and narrow-window card clipping across `CommandPalette`, `TabStrip`, `FindBarState`, and `ShortcutsOverlay`.

## [0.4.1] - 2026-11-28

### Fixed
- **Security hardening:** prevented untrusted Git repositories from executing repo-configured programs on folder open by passing `-c core.fsmonitor=false -c core.untrackedCache=false`, switching `HEAD` reads to filter-free `git cat-file blob`, and skipping Git queries when repo-local config defines `[include]`/`[includeIf]` or non-LFS `[filter]` drivers; restricted updater release URL hostnames to strict ASCII hostname characters; verified Unix IPC socket type and UID ownership in `/tmp` on both client and server.
- **Regex & CLI:** fixed `$` matching twice per CRLF line ending (between `\r` and `\n`), fixed `editor batch` applying multiple operations on the same file sequentially and aborting cleanly if backup read fails, enforced `--expect REV` in `editor edit --dry-run`, and fixed `editor-cli` compilation on Linux and Windows.

## [0.4.0] - 2026-11-27

### Added
- Hot Exit: unsaved `Untitled` drafts and modified files persist cleanly across app quit, Dock quit, window close, and folder switches via integrity-verified (`SHA-256`) immutable backups in the OS application state directory, with zero idle CPU, zero leftover files once saved, and a 3-button Save Conflict modal (`Overwrite` / `Reload` / `Cancel`) if a file changed on disk.
- Persistent open-tab Undo/Redo history across restarts and folder switches (even across `⌘S` saves and `⌘Z`-to-clean), stored in manifest-free, `SHA-256` and content-fingerprint verified bounded `.undo` snapshots (`256` steps / `512 KiB` per tab, `8 MiB` total cap) that are deleted immediately on `⌘W` or reload.
- Exact cursor, selection anchor, and vertical/horizontal scroll memory for open tabs and split panes across tab switches, folder switches, and full app restarts (automatically dropped on `⌘W` with zero closed-file accumulation on disk).
- Unified custom-drawn right-click context menus across the sidebar (rows and empty space), Working-Set tabs, and split-pane headers — plus Command Palette entries — with `Copy Path`, `Copy Relative Path`, and OS-idiomatic file manager reveal (`Reveal in Finder` on macOS, `Reveal in File Explorer` on Windows, `Open Containing Folder` on Linux/BSD), dynamic menu width sizing, and keyboard navigation (`↑`/`↓`/`Enter`/`Esc`).

### Fixed
- **Save integrity & core text engine:** gated APFS CoW and in-place delta save fast paths strictly on file-backed, non-forced documents so recovered Hot Exit drafts and forced overwrites always write full atomic contents; fixed `\r\n` straddling 16 KiB lazy-index boundaries, multi-byte UTF-8 escape lexing across syntax plugins, Markdown fenced embedded states, regex CRLF `$` / `[\W]` / `[\S]` / `\B` capture replacement, and `utf8_floor` / grapheme boundary edge cases.
- **Platform, Git, ignore & macOS adapter:** fixed UTF-8 directory-name panics in macOS bundle-suffix checks, `.gitignore` `foo/**` / `/**/foo` / root `.git/info/exclude` / Unicode `?` globs, atomic temp-path uniqueness and `EINTR` retries, capped Git `HEAD` reads and untracked-directory status tracking, eliminated Objective-C `CTFontRef` ARC lifetime hazards and re-entrant `Bridge` aliasing on macOS, added multi-monitor Retina backing-scale updates, guaranteed IPC socket cleanup on quit, and preserved non-US keyboard layouts.
- **Renderer, editing, Vim & CLI:** fixed word-wrap hit-testing on the last logical line and stale wrap-cache invalidation, oversized glyph atlas fallback, manual scroll preservation in `TabStrip` and `ShortcutsOverlay`, `CommandPalette` wheel scroll direction and search-slab epoch isolation, CRLF `Enter` caret placement, multi-cursor cleanup across tab/pane transitions, zero-length regex replace advancement, Vim visual-line (`Vd`/`Vy`/`Vc`) / `dt<ch>` / UTF-8 text-object and paste edge cases, non-macOS `Ctrl+Tab` matching, and CLI directory launch / `--root` flag parsing / `utf8_floor` byte reads.

## [0.3.0] - 2026-11-26

### Added
- Zero-idle-CPU Git awareness: branch indicator in the status bar, sidebar status cues, monorepo/nested-repo & worktree support, and live Myers gutter diff ticks.
- Multi-cursor editing operations (`⌘D`, `⌥Click`, atomic duplicate/delete/comment/outdent/paste/undo).
- Workspace Search & Replace in Files with path glob/exclusion filters and confirmation modal.
- Split-pane layout persistence (grid arrangement, split ratios, zoom state, and per-pane cursors) across restarts.

### Fixed
- Vertical scrollbar thumb sizing, wheel scrolling, and caret auto-scroll in word-wrap and lazy-indexed large-file modes.
- macOS `IOSurface` retention leak on window close (`⌘W`), app hide (`⌘H`), and window resize.

### Changed
- Reduced steady focused memory footprint and idle CPU by settling the caret solidly visible after 10 s of inactivity (pausing the periodic blink timer when no toast or notice is active).
- Moved the 24-hour GitHub Releases update check onto one shared, hardened out-of-process `curl` helper in `editor-platform`, removing in-process `NSURLSession` glue so TLS/HTTP frameworks never load into `editor-gui`.
- Eliminated per-frame heap allocations in `GlyphAtlas` lookups (`ClusterKey` + ASCII UI fast loop), compacted `CommandPalette` file index entries (`Box<str>`), evicted base `PageCache` buffers on parked tabs, made `Viewport::wrap_cache` lazy, and enabled fat LTO (`editor` 735 KB, `editor-gui` 1.5 MB).

## [0.2.0] - 2026-11-26

### Added
- Pure-Rust (`std`-only, zero external crates) native text editor (`editor-gui`) and deterministic CLI (`editor`).
- Monoid B-tree piece table with lazy multi-GB file opening, 32-byte SWAR search, and linear-time Thompson NFA / PikeVM regex engine.
- 17-language incremental syntax highlighting, custom-drawn Build Useful light/dark UI, lazy file sidebar with FSEvents watcher, Quick Open, Command Palette, Working-Set pins/tabs, split panes, and Vim mode.
- Single-source SemVer versioning, self-contained `Editor.app` packager, macOS installer, and GitHub Releases auto-updater (`editor update`).
