//! Print-quality inline Markdown Live Preview renderer & bidirectional hit-testing engine.
//!
//! Architecture:
//! - Pure visual projection directly over `editor_core::Document`: zero shadow AST, zero sync
//!   bugs; all editing, Undo/Redo, Vim, multi-cursor, Find/Replace, Hot Exit, and Git diff stay
//!   100% native on `Document` byte offsets.
//! - Single-source-of-truth `LaidOutLine` backs painting, click/drag hit-testing, caret & Vim
//!   block-caret placement, selection & search highlights, and visual `↑`/`↓` movement.
//! - Shares `Viewport`'s `scroll_top_line`, `scroll_sub_y_px`, `font_size_pt`, and
//!   `last_caret_rect` so toggling `Live Preview ↔ Source` stays anchored on the exact same line
//!   and partial caret-blink redraws work automatically.

use std::collections::HashMap;

use editor_core::{
    classify_markdown_line, detect_code_block_at, detect_frontmatter, detect_table_at,
    grapheme_clusters, is_in_markdown_code_fence, parse_inline_spans, parse_table_cells,
    table_cell_index_at, table_vertical_cell, Document, LexState, LineEdit, MdBlockKind,
    MdCalloutKind,
    MdFrontmatterInfo, MdInlineKind, MdTableAlign, MdTableInfo, MdTableVertical, SearchMatch,
    TokenSpan,
};
use editor_platform::{FontMetrics, FontStyle, GlyphRasterizer, PixelRect};

use crate::atlas::GlyphAtlas;
use crate::chrome::ImeComposition;
use crate::code_line::{
    cluster_cells, draw_code_runs, resolve_styled_code_runs, text_cells, wrap_code_rows,
    StyledCodeRun,
};
use crate::painter::Painter;
use crate::scrollbar::{OverlayScrollbarHit, VerticalOverlayScrollbar};
use crate::theme::{px, Color, Theme};
use crate::viewport::{DocHit, Viewport};

/// Maximum readable column width in logical points.
const MAX_COLUMN_PT: f32 = 740.0;
const TOP_CANVAS_PAD_PT: f32 = 24.0;
const BOTTOM_CANVAS_PAD_PT: f32 = 64.0;
const MAX_LINE_CACHE_ENTRIES: usize = 512;
const MAX_EXACT_HEIGHT_LINES: usize = 4096;
/// Lines that may belong to YAML frontmatter (matches the core detector's scan bound).
const FRONTMATTER_SCAN_LINES: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkdownHitKind {
    Text,
    Checkbox { line: usize },
    Link { line: usize, url_start: usize, url_end: usize },
    CodeCopy { open_line: usize },
    CodeToggleWrap { open_line: usize },
    TableAddRow { start_line: usize },
    TableAddCol { start_line: usize },
    Scrollbar(OverlayScrollbarHit),
}

#[derive(Debug, Clone)]
pub struct MarkdownPointerHit {
    pub doc_hit: Option<DocHit>,
    pub kind: MarkdownHitKind,
    pub link_url: Option<String>,
}

/// Active cursor/selection ranges overlapping a single line (relative byte offsets within line).
#[derive(Debug, Clone, Default)]
struct LineActiveRanges {
    /// True if any cursor or selection touches this line.
    line_active: bool,
    /// Relative `[start, end]` inclusive-boundary ranges inside the line's byte length.
    ranges: Vec<(usize, usize)>,
    /// Compact hash signature so moving the cursor away/within a line only re-layouts changed lines.
    sig: u64,
}

impl LineActiveRanges {
    fn touches_span(&self, raw_start: usize, raw_end: usize) -> bool {
        self.ranges
            .iter()
            .any(|&(a, b)| a <= raw_end && b >= raw_start)
    }

    fn touches_prefix(&self, prefix_end: usize) -> bool {
        self.ranges.iter().any(|&(a, _)| a < prefix_end)
    }
}

/// Placement of a code run on the shared monospace grid (`code_line`): the run's first cluster
/// starts at grid column `col`, columns are `cell_w` wide, and tabs snap to `tab_width`.
#[derive(Debug, Clone, Copy)]
struct GridRun {
    col: u32,
    cell_w: f32,
    tab_width: u8,
}

#[derive(Debug, Clone)]
struct VisualRun {
    x: f32,
    width: f32,
    byte_start: usize,
    byte_end: usize,
    style: FontStyle,
    font_px: f32,
    color: Color,
    bg_pill: bool,
    strikethrough: bool,
    underline: bool,
    link_url: Option<(usize, usize)>,
    /// Optional synthetic display label (e.g. `"Note"` for standalone `> [!NOTE]` callout headers).
    display_text: Option<&'static str>,
    /// Collapsed syntax marker (0px width, skipped visually, preserves monotonic byte mapping).
    collapsed: bool,
    /// `Some` for code text laid out on the monospace grid; `None` for proportional prose.
    grid: Option<GridRun>,
}

impl VisualRun {
    /// Advance of `cluster` when it starts `col` grid columns into the run's grid (ignored for
    /// proportional runs).
    fn cluster_advance(
        &self,
        cluster: &str,
        col: usize,
        atlas: &mut GlyphAtlas,
        rasterizer: &mut dyn GlyphRasterizer,
    ) -> (f32, usize) {
        match self.grid {
            Some(g) => {
                let cells = cluster_cells(cluster, col, g.tab_width as usize);
                (cells as f32 * g.cell_w, cells)
            }
            None => (
                atlas.get_or_rasterize(rasterizer, self.style, self.font_px, cluster).advance,
                0,
            ),
        }
    }

    /// `(x, advance)` of the byte `at` inside this run: its pen position and the width of the
    /// cluster that starts there (for block carets). `at` is clamped into the run.
    fn x_at(
        &self,
        line: &str,
        at: usize,
        atlas: &mut GlyphAtlas,
        rasterizer: &mut dyn GlyphRasterizer,
    ) -> (f32, f32) {
        let text = slice(line, self.byte_start, self.byte_end);
        let rel_target = at.saturating_sub(self.byte_start);
        let mut pen = self.x;
        let mut col = self.grid.map_or(0, |g| g.col as usize);
        for (rel, cluster) in grapheme_clusters(text) {
            let (w, cells) = self.cluster_advance(cluster, col, atlas, rasterizer);
            if rel >= rel_target {
                return (pen, w);
            }
            pen += w;
            col += cells;
        }
        (pen, self.font_px * 0.55)
    }

    /// Byte offset nearest to `target_x` inside this run (cluster midpoints split left/right).
    fn hit(
        &self,
        line: &str,
        target_x: f32,
        atlas: &mut GlyphAtlas,
        rasterizer: &mut dyn GlyphRasterizer,
    ) -> usize {
        let text = slice(line, self.byte_start, self.byte_end);
        let mut pen = self.x;
        let mut col = self.grid.map_or(0, |g| g.col as usize);
        for (rel, cluster) in grapheme_clusters(text) {
            let (w, cells) = self.cluster_advance(cluster, col, atlas, rasterizer);
            if target_x < pen + w * 0.5 {
                return self.byte_start + rel;
            }
            pen += w;
            col += cells;
        }
        self.byte_end
    }
}

/// `line[start..end]`, or `""` if the range is not valid for `line`. Layouts are keyed by the
/// document's process-unique generation so this never triggers in practice; painting and
/// hit-testing still degrade gracefully instead of taking the editor down.
#[inline]
fn slice(line: &str, start: usize, end: usize) -> &str {
    line.get(start..end).unwrap_or("")
}

#[derive(Debug, Clone)]
struct HangingPrefix {
    x: f32,
    width: f32,
    byte_start: usize,
    byte_end: usize,
    font_px: f32,
}

#[derive(Debug, Clone)]
struct VisualRow {
    y_offset: f32,
    height: f32,
    baseline_offset: f32,
    byte_start: usize,
    byte_end: usize,
    runs: Vec<VisualRun>,
    hanging_prefix: Option<HangingPrefix>,
}

#[derive(Debug, Clone)]
struct TableCellLayout {
    x: f32,
    width: f32,
    cell_start: usize,
    cell_end: usize,
    rows: Vec<VisualRow>,
}

#[derive(Debug, Clone)]
enum LineDecoration {
    None,
    HeadingRule,
    HorizontalRule,
    Bullet {
        x: f32,
        cy_offset: f32,
        depth: u8,
    },
    OrderedNum {
        x: f32,
        baseline_offset: f32,
        text: String,
        font_px: f32,
    },
    Checkbox {
        x: f32,
        y_offset: f32,
        size: f32,
        checked: bool,
    },
    Blockquote {
        bar_xs: Vec<f32>,
        callout: Option<(MdCalloutKind, bool)>,
    },
    /// One line of a continuous monospace card (fenced code, or YAML frontmatter while editing).
    CodeCard {
        /// Opening-fence line of a fenced code block; enables the header's Wrap / Copy actions.
        block: Option<usize>,
        is_open: bool,
        is_close: bool,
        /// Quiet language label shown in the header while the fence itself is not being edited.
        label: Option<String>,
        wrapped: bool,
    },
    /// A table's `| --- |` separator row, revealed in place while the caret is on it.
    TableSeparator,
    FrontmatterSummary {
        entries: Vec<(String, String)>,
    },
    TableRow {
        table_start: usize,
        is_header: bool,
        is_last: bool,
        show_controls: bool,
        active_col: Option<usize>,
        col_x: f32,
        col_w: f32,
        cells: Vec<TableCellLayout>,
    },
}

#[derive(Debug, Clone)]
struct LaidOutLine {
    top_pad: f32,
    bottom_pad: f32,
    total_height: f32,
    /// Content left X for this line (after list/quote indent).
    content_x: f32,
    /// True when this logical line is visually collapsed (e.g. table separator or frontmatter body).
    collapsed: bool,
    visual_rows: Vec<VisualRow>,
    decoration: LineDecoration,
}

#[derive(Debug, Clone)]
struct CachedLine {
    active_sig: u64,
    layout: LaidOutLine,
}

/// Column geometry computed from the pane rect and display scale.
#[derive(Debug, Clone, Copy, Default)]
struct ColumnGeometry {
    rect: PixelRect,
    col_x: f32,
    col_w: f32,
    left_margin: f32,
    scale: f32,
    body_px: f32,
    body_line_h: f32,
    mono_px: f32,
    mono_line_h: f32,
    /// Monospace grid cell width for `mono_px` (code blocks share the Source view's grid rules).
    mono_cell_w: f32,
    /// Tab stop width in columns, mirrored from the pane's `Viewport::tab_width`.
    tab_width: usize,
}

/// Print-quality live Markdown editing view backed directly by `Document`.
///
/// All derived state (line layouts, heights, frontmatter, control rects) is keyed by the bound
/// document's process-unique `generation()`, and all per-document view state (code-block scroll
/// offsets, the `Copied` badge) is dropped whenever the pane shows a different `Document::id()`.
pub struct MarkdownLiveView {
    pub scrollbar: VerticalOverlayScrollbar,
    /// `Document::id()` this view's per-document state belongs to.
    doc_id: u64,
    last_rect: PixelRect,
    last_scale: f32,
    last_geom: ColumnGeometry,
    /// Per-line layout cache keyed by logical line index, validated by
    /// `(doc_gen, width, font_q, tab_width, active_sig)`.
    line_cache: HashMap<usize, CachedLine>,
    cache_doc_gen: u64,
    cache_rect_w: i32,
    cache_font_q: u32,
    cache_tab_width: usize,
    /// Cached frontmatter detection for current `doc_gen`.
    frontmatter_doc_gen: u64,
    frontmatter_cache: Option<MdFrontmatterInfo>,
    /// Resting (caret-independent) height of every line, for files <= 4,096 lines, plus the
    /// lexer start state each was measured with (to detect fences opening/closing after edits).
    heights: Vec<f32>,
    height_states: Vec<LexState>,
    /// Cumulative Y prefix over `heights` (`len == heights.len() + 1`, starts at the top pad).
    height_prefix: Vec<f32>,
    height_total: f32,
    /// Document generation `heights` reflects; 0 forces a full rebuild. Geometry changes reset
    /// it in [`Self::prepare`], so the table itself only tracks text.
    height_doc_gen: u64,
    /// Last line of the frontmatter `heights` was measured with (its lines lay out as one block).
    height_fm_end: Option<usize>,
    /// Reused token scratch for syntax-highlighted fenced code blocks.
    code_tokens_scratch: Vec<TokenSpan>,
    /// Reused styled code-run scratch (zero per-line heap allocation).
    code_runs_scratch: Vec<StyledCodeRun>,
    /// View preference: soft-wrap fenced code blocks (`true`) or keep lines intact and scroll
    /// each block horizontally (`false`). Toggled from any code block's `Wrap` / `No wrap` action.
    code_wrap: bool,
    /// Per-code-block horizontal scroll offsets (keyed by opening-fence line; only while unwrapped).
    code_scroll_x: HashMap<usize, f32>,
    /// Opening-fence line most recently copied via the `Copy` pill (quiet `"Copied"` feedback that
    /// clears as soon as the pointer leaves the pill — no timers).
    copied_code_block: Option<usize>,
    /// Last rendered interactive controls (checkboxes, code Copy/Wrap, table `+ Row` / `+ Col`).
    interactive_rects: Vec<(PixelRect, MarkdownHitKind)>,
    hovered_control: Option<MarkdownHitKind>,
    /// `Document::generation()` the current `interactive_rects` were painted from.
    controls_doc_gen: u64,
    /// Last rendered visible line geometry (`(line_idx, y_top, y_bot, open_code_line)`).
    visible_lines_rendered: Vec<(usize, f32, f32, Option<usize>)>,
}

impl Default for MarkdownLiveView {
    fn default() -> Self {
        Self::new()
    }
}

impl MarkdownLiveView {
    pub fn new() -> Self {
        Self {
            scrollbar: VerticalOverlayScrollbar::new(),
            doc_id: 0,
            last_rect: PixelRect::ZERO,
            last_scale: 1.0,
            last_geom: ColumnGeometry::default(),
            line_cache: HashMap::new(),
            cache_doc_gen: 0,
            cache_rect_w: 0,
            cache_font_q: 0,
            cache_tab_width: 0,
            frontmatter_doc_gen: 0,
            frontmatter_cache: None,
            heights: Vec::new(),
            height_states: Vec::new(),
            height_prefix: Vec::new(),
            height_total: 0.0,
            height_doc_gen: 0,
            height_fm_end: None,
            code_tokens_scratch: Vec::new(),
            code_runs_scratch: Vec::new(),
            code_wrap: true,
            code_scroll_x: HashMap::new(),
            copied_code_block: None,
            interactive_rects: Vec::new(),
            hovered_control: None,
            controls_doc_gen: 0,
            visible_lines_rendered: Vec::new(),
        }
    }

    /// Drop every piece of state derived from or belonging to the bound document.
    pub fn reset(&mut self) {
        self.line_cache.clear();
        self.cache_doc_gen = 0;
        self.clear_heights();
        self.height_total = 0.0;
        self.frontmatter_doc_gen = 0;
        self.frontmatter_cache = None;
        self.code_scroll_x.clear();
        self.copied_code_block = None;
        self.interactive_rects.clear();
        self.hovered_control = None;
        self.controls_doc_gen = 0;
        self.visible_lines_rendered.clear();
        self.scrollbar.reset();
    }

    /// Bind this view to `doc`, resetting all per-document state when the pane now shows a
    /// different document (e.g. switching pins or tabs inside a pane that stays in Live Preview).
    fn bind_document(&mut self, doc: &Document) {
        if self.doc_id != doc.id() {
            self.reset();
            self.doc_id = doc.id();
        }
    }

    pub fn clear_caches(&mut self) {
        self.line_cache.clear();
        self.line_cache.shrink_to_fit();
        self.clear_heights();
        self.heights.shrink_to_fit();
        self.height_states.shrink_to_fit();
        self.height_prefix.shrink_to_fit();
    }

    fn clear_heights(&mut self) {
        self.heights.clear();
        self.height_states.clear();
        self.height_prefix.clear();
        self.height_doc_gen = 0;
        self.height_fm_end = None;
    }

    /// Invalidate layout & cumulative heights after a view-only change (e.g. code wrap).
    fn invalidate_layout_only(&mut self) {
        self.line_cache.clear();
        self.clear_heights();
    }

    /// Whether fenced code blocks soft-wrap (`true`) or scroll horizontally (`false`).
    pub fn code_wrap(&self) -> bool {
        self.code_wrap
    }

    /// Flip the code-block wrap preference, returning the new value.
    pub fn toggle_code_wrap(&mut self) -> bool {
        self.code_wrap = !self.code_wrap;
        self.code_scroll_x.clear();
        self.invalidate_layout_only();
        self.code_wrap
    }

    pub fn mark_code_block_copied(&mut self, open_line: usize) {
        self.copied_code_block = Some(open_line);
    }

    pub fn interactive_control_rect(&self, kind: MarkdownHitKind) -> Option<PixelRect> {
        self.interactive_rects
            .iter()
            .find(|(_, k)| *k == kind)
            .map(|(r, _)| *r)
    }

    /// Hit-test interactive controls (checkboxes, code Copy/Wrap, table +Row/+Col/Raw).
    pub fn hit_test_control(&self, x_px: f32, y_px: f32) -> Option<MarkdownHitKind> {
        let xi = x_px.round() as i32;
        let yi = y_px.round() as i32;
        for &(r, kind) in self.interactive_rects.iter().rev() {
            if r.contains(xi, yi) {
                return Some(kind);
            }
        }
        None
    }

    /// Update the hovered control under the pointer; returns `true` when a repaint is needed.
    /// Leaving a `Copied` pill also retires its confirmation label (event-driven, no timers).
    pub fn set_control_hover(&mut self, x_px: f32, y_px: f32) -> bool {
        let hit = self.hit_test_control(x_px, y_px);
        let mut changed = hit != self.hovered_control;
        self.hovered_control = hit;
        if let Some(ol) = self.copied_code_block {
            if hit != Some(MarkdownHitKind::CodeCopy { open_line: ol }) {
                self.copied_code_block = None;
                changed = true;
            }
        }
        changed
    }

    pub fn clear_control_hover(&mut self) -> bool {
        let changed = self.hovered_control.is_some() || self.copied_code_block.is_some();
        self.hovered_control = None;
        self.copied_code_block = None;
        changed
    }

    /// The control currently under the pointer (for pointer-cursor feedback).
    pub fn hovered_control(&self) -> Option<MarkdownHitKind> {
        self.hovered_control
    }

    /// Horizontally scroll the unwrapped fenced code block under `(x_px, y_px)` by `dx_px`.
    /// Returns `true` when the offset changed (the caller repaints).
    pub fn scroll_horizontal_at(&mut self, dx_px: f32, x_px: f32, y_px: f32, doc: &mut Document) -> bool {
        self.bind_document(doc);
        if self.code_wrap || dx_px.abs() < 0.1 {
            return false;
        }
        let geom = self.last_geom;
        if x_px < geom.col_x || x_px > geom.col_x + geom.col_w {
            return false;
        }
        let Some(open_line) = self
            .visible_lines_rendered
            .iter()
            .find(|&&(_, y0, y1, _)| y_px >= y0 && y_px <= y1)
            .and_then(|&(_, _, _, ol)| ol)
        else {
            return false;
        };
        let cur = self.code_scroll_x.get(&open_line).copied().unwrap_or(0.0);
        self.set_code_scroll_x(doc, open_line, cur + dx_px)
    }

    /// Clamp and apply a code block's horizontal scroll offset; `true` when it changed.
    fn set_code_scroll_x(&mut self, doc: &mut Document, open_line: usize, target: f32) -> bool {
        let geom = self.last_geom;
        let max_scroll = (code_block_content_width(doc, open_line, geom) - code_inner_width(geom)).max(0.0);
        let cur = self.code_scroll_x.get(&open_line).copied().unwrap_or(0.0);
        let next = target.clamp(0.0, max_scroll);
        if (next - cur).abs() <= 0.25 {
            return false;
        }
        self.code_scroll_x.insert(open_line, next);
        // Only this block's lines depend on its offset; they re-layout on their next paint.
        let block = detect_code_block_at(doc, open_line);
        let last = block
            .and_then(|b| b.close_line)
            .unwrap_or_else(|| doc.editable_line_count());
        self.line_cache.retain(|&l, _| l < open_line || l > last);
        true
    }

    fn compute_geometry(
        rect: PixelRect,
        viewport: &Viewport,
        scale: f32,
        atlas: &mut GlyphAtlas,
        rasterizer: &mut dyn GlyphRasterizer,
    ) -> ColumnGeometry {
        let body_pt = (viewport.font_size_pt + 1.0).clamp(10.0, 44.0);
        let body_px = body_pt * scale;
        let bm = atlas.metrics(rasterizer, FontStyle::Ui, body_px);
        let body_line_h = ((bm.line_height as f32) * 1.32).round().max(body_px * 1.45);

        let mono_px = (body_pt * 0.90) * scale;
        let mm = atlas.metrics(rasterizer, FontStyle::Mono, mono_px);
        let mono_line_h = ((mm.line_height as f32) * 1.16).round().max(mono_px * 1.32);

        let scrollbar_w = px(10.0, scale) as f32;
        let avail_w = (rect.w as f32 - scrollbar_w).max(120.0 * scale);
        let min_pad = if avail_w < 520.0 * scale {
            20.0 * scale
        } else {
            36.0 * scale
        };
        let max_col = MAX_COLUMN_PT * scale;
        let col_w = (avail_w - min_pad * 2.0).clamp(100.0 * scale, max_col);
        let left_margin = ((avail_w - col_w) * 0.5).max(min_pad);
        let col_x = rect.x as f32 + left_margin;

        ColumnGeometry {
            rect,
            col_x,
            col_w,
            left_margin,
            scale,
            body_px,
            body_line_h,
            mono_px,
            mono_line_h,
            mono_cell_w: mm.cell_width.max(1.0),
            tab_width: viewport.tab_width.clamp(1, 16),
        }
    }

    /// Compute geometry for `rect`, bind `doc`, and validate the layout cache keys.
    fn prepare(
        &mut self,
        doc: &Document,
        rect: PixelRect,
        viewport: &Viewport,
        scale: f32,
        atlas: &mut GlyphAtlas,
        rasterizer: &mut dyn GlyphRasterizer,
    ) -> ColumnGeometry {
        self.bind_document(doc);
        let geom = Self::compute_geometry(rect, viewport, scale, atlas, rasterizer);
        let font_q = (geom.body_px * 4.0).round() as u32;
        let geometry_changed = self.cache_rect_w != rect.w
            || self.cache_font_q != font_q
            || self.cache_tab_width != geom.tab_width;
        if geometry_changed {
            self.clear_heights();
        }
        if geometry_changed || self.cache_doc_gen != doc.generation() {
            self.line_cache.clear();
            self.cache_doc_gen = doc.generation();
            self.cache_rect_w = rect.w;
            self.cache_font_q = font_q;
            self.cache_tab_width = geom.tab_width;
        }
        geom
    }

    fn frontmatter_for(&mut self, doc: &mut Document) -> Option<MdFrontmatterInfo> {
        let gen = doc.generation();
        if self.frontmatter_doc_gen != gen {
            self.frontmatter_cache = detect_frontmatter(doc);
            self.frontmatter_doc_gen = gen;
        }
        self.frontmatter_cache.clone()
    }

    /// Build active cursor/selection ranges for `line_idx` given all carets/selections.
    fn active_ranges_for_line(
        doc: &mut Document,
        line_idx: usize,
        anchor: u64,
        caret: u64,
        extra_cursors: &[(u64, u64)],
        is_focused_pane: bool,
    ) -> LineActiveRanges {
        if !is_focused_pane {
            return LineActiveRanges::default();
        }
        let Some((ls, le, _)) = doc.line_byte_range(line_idx) else {
            return LineActiveRanges::default();
        };
        let line_len = (le - ls) as usize;
        let mut out = LineActiveRanges::default();
        let mut sig = 0x9E37_79B9_7F4A_7C15u64;

        let mut push_pair = |a: u64, b: u64| {
            let (s, e) = if a <= b { (a, b) } else { (b, a) };
            // A range touches this line if it overlaps `[ls, le]` inclusively.
            if e < ls || s > le {
                return;
            }
            out.line_active = true;
            let rs = s.saturating_sub(ls).min(line_len as u64) as usize;
            let re = e.saturating_sub(ls).min(line_len as u64) as usize;
            out.ranges.push((rs, re));
            sig = sig.wrapping_mul(0x100000001b3) ^ ((rs as u64) << 20) ^ (re as u64);
        };

        push_pair(anchor, caret);
        for &(ea, ec) in extra_cursors {
            push_pair(ea, ec);
        }
        if out.line_active {
            out.sig = sig | 1;
        }
        out
    }

    /// True if any cursor or selection lies inside line range `[start_line..=end_line]`.
    fn any_cursor_in_lines(
        doc: &mut Document,
        start_line: usize,
        end_line: usize,
        anchor: u64,
        caret: u64,
        extra_cursors: &[(u64, u64)],
        is_focused_pane: bool,
    ) -> bool {
        if !is_focused_pane {
            return false;
        }
        let Some((block_start, _, _)) = doc.line_byte_range(start_line) else {
            return false;
        };
        let Some((_, block_end, _)) = doc.line_byte_range(end_line) else {
            return false;
        };
        let check = |a: u64, b: u64| {
            let (s, e) = if a <= b { (a, b) } else { (b, a) };
            !(e < block_start || s > block_end)
        };
        if check(anchor, caret) {
            return true;
        }
        extra_cursors.iter().any(|&(a, b)| check(a, b))
    }

    /// Measure and cache the layout of a single logical line.
    #[allow(clippy::too_many_arguments)]
    fn layout_line(
        &mut self,
        doc: &mut Document,
        line_idx: usize,
        geom: ColumnGeometry,
        anchor: u64,
        caret: u64,
        extra_cursors: &[(u64, u64)],
        is_focused_pane: bool,
        theme: &Theme,
        atlas: &mut GlyphAtlas,
        rasterizer: &mut dyn GlyphRasterizer,
    ) -> LaidOutLine {
        let active = Self::active_ranges_for_line(
            doc,
            line_idx,
            anchor,
            caret,
            extra_cursors,
            is_focused_pane,
        );

        // Frontmatter check (only the first few lines can ever be frontmatter).
        let fm = if line_idx < FRONTMATTER_SCAN_LINES {
            self.frontmatter_for(doc)
        } else {
            None
        };
        let fm_active = fm.as_ref().is_some_and(|info| {
            line_idx <= info.end_line
                && Self::any_cursor_in_lines(
                    doc,
                    info.start_line,
                    info.end_line,
                    anchor,
                    caret,
                    extra_cursors,
                    is_focused_pane,
                )
        });

        // Table check (only if line contains `|`).
        let line_text = doc.line_content(line_idx).unwrap_or_default();
        let table = if line_text.contains('|') {
            detect_table_at(doc, line_idx)
        } else {
            None
        };
        let table_active = table.as_ref().is_some_and(|t| {
            Self::any_cursor_in_lines(
                doc,
                t.start_line,
                t.end_line,
                anchor,
                caret,
                extra_cursors,
                is_focused_pane,
            )
        });

        // Combine block-active flags into the cache key so the caret entering/leaving a table
        // or the frontmatter immediately invalidates the block's cached layout.
        let mut combined_sig = active.sig;
        if fm.as_ref().is_some_and(|f| line_idx <= f.end_line) {
            combined_sig ^= if fm_active { 0x1111_0000 } else { 0x2222_0000 };
        }
        if table.is_some() {
            combined_sig ^= if table_active { 0x4444_0000 } else { 0x8888_0000 };
        }

        if let Some(cached) = self.line_cache.get(&line_idx) {
            if cached.active_sig == combined_sig {
                return cached.layout.clone();
            }
        }

        let layout = self.build_line_layout(
            doc,
            line_idx,
            &line_text,
            geom,
            &active,
            fm.as_ref(),
            fm_active,
            table.as_ref(),
            table_active,
            theme,
            atlas,
            rasterizer,
        );

        if self.line_cache.len() >= MAX_LINE_CACHE_ENTRIES {
            self.line_cache.clear();
        }
        self.line_cache.insert(
            line_idx,
            CachedLine {
                active_sig: combined_sig,
                layout: layout.clone(),
            },
        );
        layout
    }

    #[allow(clippy::too_many_arguments)]
    fn build_line_layout(
        &mut self,
        doc: &mut Document,
        line_idx: usize,
        line: &str,
        geom: ColumnGeometry,
        active: &LineActiveRanges,
        frontmatter: Option<&MdFrontmatterInfo>,
        fm_active: bool,
        table: Option<&MdTableInfo>,
        table_active: bool,
        theme: &Theme,
        atlas: &mut GlyphAtlas,
        rasterizer: &mut dyn GlyphRasterizer,
    ) -> LaidOutLine {
        let scale = geom.scale;

        // 1. YAML Frontmatter block (line 0..=fm.end_line).
        if let Some(fm) = frontmatter {
            if line_idx <= fm.end_line {
                if !fm_active {
                    if line_idx == 0 {
                        let strip_h = px(28.0, scale) as f32;
                        let bot_pad = px(12.0, scale) as f32;
                        let row = VisualRow {
                            y_offset: 0.0,
                            height: strip_h,
                            baseline_offset: strip_h * 0.65,
                            byte_start: 0,
                            byte_end: line.len(),
                            runs: Vec::new(),
                            hanging_prefix: None,
                        };
                        return LaidOutLine {
                            top_pad: 0.0,
                            bottom_pad: bot_pad,
                            total_height: strip_h + bot_pad,
                            content_x: geom.col_x,
                            collapsed: false,
                            visual_rows: vec![row],
                            decoration: LineDecoration::FrontmatterSummary {
                                entries: fm.entries.clone(),
                            },
                        };
                    } else {
                        return LaidOutLine {
                            top_pad: 0.0,
                            bottom_pad: 0.0,
                            total_height: 0.0,
                            content_x: geom.col_x,
                            collapsed: true,
                            visual_rows: Vec::new(),
                            decoration: LineDecoration::None,
                        };
                    }
                } else {
                    // Active frontmatter: render cleanly in muted mono for editing.
                    return self.layout_mono_raw_line(
                        line,
                        geom,
                        geom.col_x + px(12.0, scale) as f32,
                        (geom.col_w - px(24.0, scale) as f32).max(40.0),
                        if line_idx == 0 { px(6.0, scale) as f32 } else { 0.0 },
                        if line_idx == fm.end_line {
                            px(10.0, scale) as f32
                        } else {
                            0.0
                        },
                        theme.text_muted,
                        LineDecoration::CodeCard {
                            block: None,
                            is_open: line_idx == 0,
                            is_close: line_idx == fm.end_line,
                            label: None,
                            wrapped: true,
                        },
                        None,
                        true,
                        0.0,
                        theme,
                        atlas,
                        rasterizer,
                    );
                }
            }
        }

        // 2. GFM table: always a printed grid, edited cell-by-cell in place. The `| --- |`
        //    separator row is hidden, and revealed in place only while the caret sits on it.
        if let Some(tbl) = table {
            if line_idx == tbl.sep_line {
                if !active.line_active {
                    return LaidOutLine {
                        top_pad: 0.0,
                        bottom_pad: 0.0,
                        total_height: 0.0,
                        content_x: geom.col_x,
                        collapsed: true,
                        visual_rows: Vec::new(),
                        decoration: LineDecoration::None,
                    };
                }
                let pad = px(10.0, scale) as f32;
                return self.layout_mono_raw_line(
                    line,
                    geom,
                    geom.col_x + pad,
                    (geom.col_w - pad * 2.0).max(40.0),
                    0.0,
                    0.0,
                    theme.text_muted,
                    LineDecoration::TableSeparator,
                    None,
                    true,
                    0.0,
                    theme,
                    atlas,
                    rasterizer,
                );
            }
            return self.layout_printed_table_row(
                doc,
                line_idx,
                line,
                tbl,
                active,
                table_active,
                geom,
                theme,
                atlas,
                rasterizer,
            );
        }

        // 3. Classify normal Markdown line using exact `MarkdownPlugin` `LexState`.
        let start_state = doc.line_syntax_start_state(line_idx);
        let block = classify_markdown_line(line, start_state);

        match block {
            MdBlockKind::Blank => {
                // Constant height whether or not the caret is here, so clicking into the space
                // between paragraphs never shifts the document (the caret is drawn at full
                // body height, centred on this row).
                let h = (geom.body_line_h * 0.5).round().max(px(10.0, scale) as f32);
                let bm = atlas.metrics(rasterizer, FontStyle::Ui, geom.body_px);
                let row = VisualRow {
                    y_offset: 0.0,
                    height: h,
                    baseline_offset: ((h - bm.line_height as f32) * 0.5).max(0.0) + bm.ascent,
                    byte_start: 0,
                    byte_end: line.len(),
                    runs: Vec::new(),
                    hanging_prefix: None,
                };
                LaidOutLine {
                    top_pad: 0.0,
                    bottom_pad: 0.0,
                    total_height: h,
                    content_x: geom.col_x,
                    collapsed: false,
                    visual_rows: vec![row],
                    decoration: LineDecoration::None,
                }
            }

            MdBlockKind::HorizontalRule => {
                let h = px(22.0, scale) as f32;
                if !active.line_active {
                    let row = VisualRow {
                        y_offset: 0.0,
                        height: h,
                        baseline_offset: h * 0.5,
                        byte_start: 0,
                        byte_end: line.len(),
                        runs: Vec::new(),
                        hanging_prefix: None,
                    };
                    LaidOutLine {
                        top_pad: 0.0,
                        bottom_pad: 0.0,
                        total_height: h,
                        content_x: geom.col_x,
                        collapsed: false,
                        visual_rows: vec![row],
                        decoration: LineDecoration::HorizontalRule,
                    }
                } else {
                    // Raw `---` in the same 22pt slot: no vertical shift on reveal.
                    let pad = ((h - geom.mono_line_h) * 0.5).max(0.0);
                    self.layout_mono_raw_line(
                        line,
                        geom,
                        geom.col_x,
                        geom.col_w,
                        pad,
                        (h - geom.mono_line_h - pad).max(0.0),
                        theme.text_muted,
                        LineDecoration::None,
                        None,
                        true,
                        0.0,
                        theme,
                        atlas,
                        rasterizer,
                    )
                }
            }

            MdBlockKind::CodeFenceOpen {
                lang_start,
                lang_end,
            } => {
                // Fixed 24pt header bar (language label + Wrap / Copy). While the caret is on
                // the fence, its raw text replaces the label in the same slot: zero jump.
                let top_pad = px(8.0, scale) as f32;
                let h = px(24.0, scale) as f32;
                let label = (!active.line_active && lang_end > lang_start)
                    .then(|| line[lang_start..lang_end].to_string());
                let row = self.fence_row(line, active.line_active, top_pad, h, geom, theme, atlas, rasterizer);
                LaidOutLine {
                    top_pad,
                    bottom_pad: 0.0,
                    total_height: top_pad + h,
                    content_x: geom.col_x + px(14.0, scale) as f32,
                    collapsed: false,
                    visual_rows: vec![row],
                    decoration: LineDecoration::CodeCard {
                        block: Some(line_idx),
                        is_open: true,
                        is_close: false,
                        label,
                        wrapped: self.code_wrap,
                    },
                }
            }

            MdBlockKind::CodeFenceClose => {
                let block = detect_code_block_at(doc, line_idx).map(|b| b.open_line);
                let h = px(12.0, scale) as f32;
                let bot_pad = px(8.0, scale) as f32;
                let row = self.fence_row(line, active.line_active, 0.0, h, geom, theme, atlas, rasterizer);
                LaidOutLine {
                    top_pad: 0.0,
                    bottom_pad: bot_pad,
                    total_height: h + bot_pad,
                    content_x: geom.col_x + px(14.0, scale) as f32,
                    collapsed: false,
                    visual_rows: vec![row],
                    decoration: LineDecoration::CodeCard {
                        block,
                        is_open: false,
                        is_close: true,
                        label: None,
                        wrapped: self.code_wrap,
                    },
                }
            }

            MdBlockKind::CodeFenceBody => {
                let open_line = detect_code_block_at(doc, line_idx).map(|b| b.open_line);
                let wrapped = self.code_wrap;
                let scroll_x = if wrapped {
                    0.0
                } else {
                    open_line
                        .and_then(|ol| self.code_scroll_x.get(&ol).copied())
                        .unwrap_or(0.0)
                };
                let mut tokens = std::mem::take(&mut self.code_tokens_scratch);
                tokens.clear();
                doc.lex_line(line_idx, line, &mut tokens);
                let out = self.layout_mono_raw_line(
                    line,
                    geom,
                    geom.col_x + px(14.0, scale) as f32,
                    (geom.col_w - px(28.0, scale) as f32).max(40.0),
                    0.0,
                    0.0,
                    theme.text,
                    LineDecoration::CodeCard {
                        block: open_line,
                        is_open: false,
                        is_close: false,
                        label: None,
                        wrapped,
                    },
                    Some(&tokens),
                    wrapped,
                    scroll_x,
                    theme,
                    atlas,
                    rasterizer,
                );
                self.code_tokens_scratch = tokens;
                out
            }

            MdBlockKind::Heading { level, prefix_end } => {
                let (size_mult, top_pt, bot_pt, col) = match level {
                    1 => (1.85, 20.0, 10.0, theme.text),
                    2 => (1.45, 16.0, 6.0, theme.text),
                    3 => (1.22, 12.0, 4.0, theme.text),
                    4 => (1.08, 8.0, 2.0, theme.text),
                    5 => (1.00, 6.0, 2.0, theme.text),
                    _ => (0.95, 6.0, 2.0, theme.text_muted),
                };
                let font_px = geom.body_px * size_mult;
                let hm = atlas.metrics(rasterizer, FontStyle::UiBold, font_px);
                let row_h = ((hm.line_height as f32) * 1.24).round().max(font_px * 1.32);
                let top_pad = if line_idx == 0 {
                    px(4.0, scale) as f32
                } else {
                    px(top_pt, scale) as f32
                };
                let bot_pad = px(bot_pt, scale) as f32;

                let (mut visual_rows, total_rows_h) = self.layout_rich_inline_rows(
                    line,
                    prefix_end,
                    geom.col_x,
                    geom.col_w,
                    top_pad,
                    FontStyle::UiBold,
                    font_px,
                    row_h,
                    hm,
                    col,
                    active,
                    geom,
                    theme,
                    atlas,
                    rasterizer,
                );

                // Zero-jump hanging active heading marker (`## ` in quiet left margin!).
                if active.line_active && prefix_end > 0 {
                    if let Some(first_row) = visual_rows.first_mut() {
                        let prefix_px = (font_px * 0.68).clamp(11.0 * scale, geom.body_px * 1.1);
                        let prefix_w = measure_str_width(
                            &line[..prefix_end],
                            FontStyle::Mono,
                            prefix_px,
                            atlas,
                            rasterizer,
                        );
                        let hang_gap = px(4.0, scale) as f32;
                        let can_hang = prefix_w + hang_gap <= geom.left_margin - px(4.0, scale) as f32;
                        if can_hang {
                            first_row.hanging_prefix = Some(HangingPrefix {
                                x: geom.col_x - prefix_w - hang_gap,
                                width: prefix_w,
                                byte_start: 0,
                                byte_end: prefix_end,
                                font_px: prefix_px,
                            });
                            first_row.byte_start = 0;
                        } else {
                            // Ultra-narrow pane fallback: inline muted prefix.
                            let shift = prefix_w;
                            for r in &mut first_row.runs {
                                r.x += shift;
                            }
                            first_row.runs.insert(
                                0,
                                VisualRun {
                                    x: geom.col_x,
                                    width: prefix_w,
                                    byte_start: 0,
                                    byte_end: prefix_end,
                                    style: FontStyle::Mono,
                                    font_px: prefix_px,
                                    color: theme.text_muted,
                                    bg_pill: false,
                                    strikethrough: false,
                                    underline: false,
                                    link_url: None,
                                    display_text: None,
                                    collapsed: false,
                                    grid: None,
                                },
                            );
                            first_row.byte_start = 0;
                        }
                    }
                } else if let Some(first_row) = visual_rows.first_mut() {
                    first_row.byte_start = 0;
                }

                LaidOutLine {
                    top_pad,
                    bottom_pad: bot_pad,
                    total_height: top_pad + total_rows_h + bot_pad,
                    content_x: geom.col_x,
                    collapsed: false,
                    visual_rows,
                    decoration: if level == 1 {
                        LineDecoration::HeadingRule
                    } else {
                        LineDecoration::None
                    },
                }
            }

            MdBlockKind::BulletList {
                depth, prefix_end, ..
            } => {
                let indent = (depth as f32) * px(20.0, scale) as f32;
                let marker_w = px(18.0, scale) as f32;
                let reveal_raw_prefix = active.line_active && active.touches_prefix(prefix_end);
                let bm = atlas.metrics(rasterizer, FontStyle::Ui, geom.body_px);
                let top_pad = px(1.5, scale) as f32;
                let bot_pad = px(1.5, scale) as f32;

                if reveal_raw_prefix {
                    let content_x = geom.col_x + indent;
                    let max_w = (geom.col_w - indent).max(60.0 * scale);
                    let (mut rows, rows_h) = self.layout_rich_inline_rows(
                        line,
                        prefix_end,
                        content_x,
                        max_w,
                        top_pad,
                        FontStyle::Ui,
                        geom.body_px,
                        geom.body_line_h,
                        bm,
                        theme.text,
                        active,
                        geom,
                        theme,
                        atlas,
                        rasterizer,
                    );
                    prepend_inline_muted_prefix(
                        &mut rows,
                        line,
                        prefix_end,
                        content_x,
                        geom.mono_px,
                        theme.text_muted,
                        atlas,
                        rasterizer,
                    );
                    return LaidOutLine {
                        top_pad,
                        bottom_pad: bot_pad,
                        total_height: top_pad + rows_h + bot_pad,
                        content_x,
                        collapsed: false,
                        visual_rows: rows,
                        decoration: LineDecoration::None,
                    };
                }

                let content_x = geom.col_x + indent + marker_w;
                let max_w = (geom.col_w - indent - marker_w).max(60.0 * scale);
                let (mut rows, rows_h) = self.layout_rich_inline_rows(
                    line,
                    prefix_end,
                    content_x,
                    max_w,
                    top_pad,
                    FontStyle::Ui,
                    geom.body_px,
                    geom.body_line_h,
                    bm,
                    theme.text,
                    active,
                    geom,
                    theme,
                    atlas,
                    rasterizer,
                );
                if let Some(first) = rows.first_mut() {
                    first.byte_start = 0;
                }
                let cy_offset = top_pad + geom.body_line_h * 0.5;
                LaidOutLine {
                    top_pad,
                    bottom_pad: bot_pad,
                    total_height: top_pad + rows_h + bot_pad,
                    content_x,
                    collapsed: false,
                    visual_rows: rows,
                    decoration: LineDecoration::Bullet {
                        x: geom.col_x + indent + px(6.0, scale) as f32,
                        cy_offset,
                        depth,
                    },
                }
            }

            MdBlockKind::OrderedList {
                depth,
                number_start,
                number_end,
                prefix_end,
                ..
            } => {
                let indent = (depth as f32) * px(20.0, scale) as f32;
                let num_text = line[number_start..number_end].to_string();
                let num_w =
                    measure_str_width(&num_text, FontStyle::Ui, geom.body_px, atlas, rasterizer);
                let marker_w = (num_w + px(8.0, scale) as f32).max(px(22.0, scale) as f32);
                let reveal_raw_prefix = active.line_active && active.touches_prefix(prefix_end);
                let bm = atlas.metrics(rasterizer, FontStyle::Ui, geom.body_px);
                let top_pad = px(1.5, scale) as f32;
                let bot_pad = px(1.5, scale) as f32;

                if reveal_raw_prefix {
                    let content_x = geom.col_x + indent;
                    let max_w = (geom.col_w - indent).max(60.0 * scale);
                    let (mut rows, rows_h) = self.layout_rich_inline_rows(
                        line,
                        prefix_end,
                        content_x,
                        max_w,
                        top_pad,
                        FontStyle::Ui,
                        geom.body_px,
                        geom.body_line_h,
                        bm,
                        theme.text,
                        active,
                        geom,
                        theme,
                        atlas,
                        rasterizer,
                    );
                    prepend_inline_muted_prefix(
                        &mut rows,
                        line,
                        prefix_end,
                        content_x,
                        geom.mono_px,
                        theme.text_muted,
                        atlas,
                        rasterizer,
                    );
                    return LaidOutLine {
                        top_pad,
                        bottom_pad: bot_pad,
                        total_height: top_pad + rows_h + bot_pad,
                        content_x,
                        collapsed: false,
                        visual_rows: rows,
                        decoration: LineDecoration::None,
                    };
                }

                let content_x = geom.col_x + indent + marker_w;
                let max_w = (geom.col_w - indent - marker_w).max(60.0 * scale);
                let (mut rows, rows_h) = self.layout_rich_inline_rows(
                    line,
                    prefix_end,
                    content_x,
                    max_w,
                    top_pad,
                    FontStyle::Ui,
                    geom.body_px,
                    geom.body_line_h,
                    bm,
                    theme.text,
                    active,
                    geom,
                    theme,
                    atlas,
                    rasterizer,
                );
                let baseline_offset = rows
                    .first()
                    .map(|r| r.y_offset + r.baseline_offset)
                    .unwrap_or(top_pad + bm.ascent);
                if let Some(first) = rows.first_mut() {
                    first.byte_start = 0;
                }
                LaidOutLine {
                    top_pad,
                    bottom_pad: bot_pad,
                    total_height: top_pad + rows_h + bot_pad,
                    content_x,
                    collapsed: false,
                    visual_rows: rows,
                    decoration: LineDecoration::OrderedNum {
                        x: geom.col_x + indent,
                        baseline_offset,
                        text: num_text,
                        font_px: geom.body_px,
                    },
                }
            }

            MdBlockKind::TaskList {
                depth,
                checked,
                prefix_end,
                ..
            } => {
                let indent = (depth as f32) * px(20.0, scale) as f32;
                let box_sz = px(13.0, scale) as f32;
                let marker_w = box_sz + px(9.0, scale) as f32;
                let reveal_raw_prefix = active.line_active && active.touches_prefix(prefix_end);
                let bm = atlas.metrics(rasterizer, FontStyle::Ui, geom.body_px);
                let top_pad = px(2.0, scale) as f32;
                let bot_pad = px(2.0, scale) as f32;

                if reveal_raw_prefix {
                    let content_x = geom.col_x + indent;
                    let max_w = (geom.col_w - indent).max(60.0 * scale);
                    let (mut rows, rows_h) = self.layout_rich_inline_rows(
                        line,
                        prefix_end,
                        content_x,
                        max_w,
                        top_pad,
                        FontStyle::Ui,
                        geom.body_px,
                        geom.body_line_h,
                        bm,
                        theme.text,
                        active,
                        geom,
                        theme,
                        atlas,
                        rasterizer,
                    );
                    prepend_inline_muted_prefix(
                        &mut rows,
                        line,
                        prefix_end,
                        content_x,
                        geom.mono_px,
                        theme.text_muted,
                        atlas,
                        rasterizer,
                    );
                    return LaidOutLine {
                        top_pad,
                        bottom_pad: bot_pad,
                        total_height: top_pad + rows_h + bot_pad,
                        content_x,
                        collapsed: false,
                        visual_rows: rows,
                        decoration: LineDecoration::None,
                    };
                }

                let content_x = geom.col_x + indent + marker_w;
                let max_w = (geom.col_w - indent - marker_w).max(60.0 * scale);
                let text_col = if checked {
                    theme.text_muted
                } else {
                    theme.text
                };
                let (mut rows, rows_h) = self.layout_rich_inline_rows(
                    line,
                    prefix_end,
                    content_x,
                    max_w,
                    top_pad,
                    FontStyle::Ui,
                    geom.body_px,
                    geom.body_line_h,
                    bm,
                    text_col,
                    active,
                    geom,
                    theme,
                    atlas,
                    rasterizer,
                );
                if checked {
                    for row in &mut rows {
                        for run in &mut row.runs {
                            if !run.bg_pill && !run.collapsed {
                                run.strikethrough = true;
                            }
                        }
                    }
                }
                if let Some(first) = rows.first_mut() {
                    first.byte_start = 0;
                }
                let box_y_off = top_pad + ((geom.body_line_h - box_sz) * 0.5).max(0.0);
                LaidOutLine {
                    top_pad,
                    bottom_pad: bot_pad,
                    total_height: top_pad + rows_h + bot_pad,
                    content_x,
                    collapsed: false,
                    visual_rows: rows,
                    decoration: LineDecoration::Checkbox {
                        x: geom.col_x + indent,
                        y_offset: box_y_off,
                        size: box_sz,
                        checked,
                    },
                }
            }

            MdBlockKind::Blockquote {
                depth,
                prefix_end,
                callout_header,
            } => {
                let bar_step = px(12.0, scale) as f32;
                let bar_xs: Vec<f32> = (0..depth)
                    .map(|d| geom.col_x + px(4.0, scale) as f32 + (d as f32) * bar_step)
                    .collect();
                let content_x = geom.col_x + (depth as f32) * bar_step + px(12.0, scale) as f32;
                let max_w = (geom.col_w - (content_x - geom.col_x) - px(8.0, scale) as f32)
                    .max(60.0 * scale);

                // Check if this blockquote line is part of a callout (either its header or continuation).
                let callout_ctx = if let Some((ck, _)) = callout_header {
                    Some((ck, true))
                } else {
                    detect_enclosing_callout(doc, line_idx).map(|ck| (ck, false))
                };

                let bm = atlas.metrics(rasterizer, FontStyle::Ui, geom.body_px);
                let top_pad = if matches!(callout_ctx, Some((_, true))) {
                    px(8.0, scale) as f32
                } else {
                    px(2.0, scale) as f32
                };
                let bot_pad = px(3.0, scale) as f32;

                // Callout header (`> [!NOTE] Optional title`): render clean bold callout title unless active!
                let (content_from, base_style, base_col) =
                    if let Some((ck, after_tag)) = callout_header {
                        if !active.line_active {
                            let col = callout_color(ck, theme);
                            (after_tag, FontStyle::UiBold, col)
                        } else {
                            (prefix_end, FontStyle::UiBold, callout_color(ck, theme))
                        }
                    } else {
                        let col = if callout_ctx.is_some() {
                            theme.text
                        } else {
                            theme.text_muted
                        };
                        (prefix_end, FontStyle::Ui, col)
                    };

                let (mut rows, rows_h) = if let Some((ck, _)) = callout_header {
                    if !active.line_active && line[content_from..].trim().is_empty() {
                        // Standalone `> [!NOTE]` with no trailing title: synthesize quiet bold label row.
                        let label = ck.label();
                        let lw = measure_str_width(
                            label,
                            FontStyle::UiBold,
                            geom.body_px,
                            atlas,
                            rasterizer,
                        );
                        let bmb = atlas.metrics(rasterizer, FontStyle::UiBold, geom.body_px);
                        let row = VisualRow {
                            y_offset: top_pad,
                            height: geom.body_line_h,
                            baseline_offset: ((geom.body_line_h - bmb.line_height as f32) * 0.5)
                                .max(0.0)
                                + bmb.ascent,
                            byte_start: 0,
                            byte_end: line.len(),
                            runs: vec![VisualRun {
                                x: content_x,
                                width: lw,
                                byte_start: 0,
                                byte_end: line.len(),
                                style: FontStyle::UiBold,
                                font_px: geom.body_px,
                                color: callout_color(ck, theme),
                                bg_pill: false,
                                strikethrough: false,
                                underline: false,
                                link_url: None,
                                display_text: Some(label),
                                collapsed: false,
                                grid: None,
                            }],
                            hanging_prefix: None,
                        };
                        (vec![row], geom.body_line_h)
                    } else {
                        self.layout_rich_inline_rows(
                            line,
                            content_from,
                            content_x,
                            max_w,
                            top_pad,
                            base_style,
                            geom.body_px,
                            geom.body_line_h,
                            bm,
                            base_col,
                            active,
                            geom,
                            theme,
                            atlas,
                            rasterizer,
                        )
                    }
                } else {
                    self.layout_rich_inline_rows(
                        line,
                        content_from,
                        content_x,
                        max_w,
                        top_pad,
                        base_style,
                        geom.body_px,
                        geom.body_line_h,
                        bm,
                        base_col,
                        active,
                        geom,
                        theme,
                        atlas,
                        rasterizer,
                    )
                };

                if active.line_active && prefix_end > 0 {
                    if let Some(first) = rows.first_mut() {
                        let pw = measure_str_width(
                            &line[..prefix_end],
                            FontStyle::Mono,
                            geom.mono_px,
                            atlas,
                            rasterizer,
                        );
                        let gap = px(4.0, scale) as f32;
                        if pw + gap <= geom.left_margin - px(4.0, scale) as f32 {
                            first.hanging_prefix = Some(HangingPrefix {
                                x: geom.col_x - pw - gap,
                                width: pw,
                                byte_start: 0,
                                byte_end: prefix_end,
                                font_px: geom.mono_px,
                            });
                        }
                        first.byte_start = 0;
                    }
                } else if let Some(first) = rows.first_mut() {
                    first.byte_start = 0;
                }

                LaidOutLine {
                    top_pad,
                    bottom_pad: bot_pad,
                    total_height: top_pad + rows_h + bot_pad,
                    content_x,
                    collapsed: false,
                    visual_rows: rows,
                    decoration: LineDecoration::Blockquote {
                        bar_xs,
                        callout: callout_ctx,
                    },
                }
            }

            MdBlockKind::Paragraph => {
                let bm = atlas.metrics(rasterizer, FontStyle::Ui, geom.body_px);
                let top_pad = px(1.0, scale) as f32;
                let bot_pad = px(2.0, scale) as f32;
                let (rows, rows_h) = self.layout_rich_inline_rows(
                    line,
                    0,
                    geom.col_x,
                    geom.col_w,
                    top_pad,
                    FontStyle::Ui,
                    geom.body_px,
                    geom.body_line_h,
                    bm,
                    theme.text,
                    active,
                    geom,
                    theme,
                    atlas,
                    rasterizer,
                );
                LaidOutLine {
                    top_pad,
                    bottom_pad: bot_pad,
                    total_height: top_pad + rows_h + bot_pad,
                    content_x: geom.col_x,
                    collapsed: false,
                    visual_rows: rows,
                    decoration: LineDecoration::None,
                }
            }
        }
    }

    /// Lay out one rendered GFM table row (header or body) with proportional column widths,
    /// multi-line wrapped formatted cells, and seamless in-cell live editing.
    #[allow(clippy::too_many_arguments)]
    fn layout_printed_table_row(
        &self,
        doc: &mut Document,
        line_idx: usize,
        line: &str,
        tbl: &MdTableInfo,
        active: &LineActiveRanges,
        table_active: bool,
        geom: ColumnGeometry,
        theme: &Theme,
        atlas: &mut GlyphAtlas,
        rasterizer: &mut dyn GlyphRasterizer,
    ) -> LaidOutLine {
        let scale = geom.scale;
        let is_header = line_idx == tbl.start_line;
        let is_last = line_idx == tbl.end_line;
        let ncols = tbl.alignments.len().max(1);
        let font_px = geom.body_px * 0.92;
        let cell_pad_x = px(10.0, scale) as f32;
        let cell_pad_y = px(6.0, scale) as f32;
        let col_widths =
            compute_table_col_widths(doc, tbl, ncols, geom, font_px, cell_pad_x, atlas, rasterizer);

        let parsed_cells = parse_table_cells(line);
        let active_col = if active.line_active {
            active
                .ranges
                .first()
                .map(|&(a, b)| table_cell_index_at(&parsed_cells, b.max(a)).min(ncols - 1))
        } else {
            None
        };
        let active_caret_col = active.ranges.first().map(|&(_, b)| b);

        let base_style = if is_header {
            FontStyle::UiBold
        } else {
            FontStyle::Ui
        };
        let bm = atlas.metrics(rasterizer, base_style, font_px);
        let cell_line_h = ((bm.line_height as f32) * 1.24).round().max(font_px * 1.32);
        // Constant 24pt top margin on header gives airy print rhythm AND hosts the active table's
        // quiet `+ Row · + Col · Raw` bar with zero vertical jump on click!
        let top_pad = if is_header { px(24.0, scale) as f32 } else { 0.0 };
        let bot_pad = if is_last { px(12.0, scale) as f32 } else { 0.0 };
        let empty_active = LineActiveRanges::default();

        let mut cells_layout = Vec::with_capacity(ncols);
        let mut all_visual_rows: Vec<VisualRow> = Vec::new();
        let mut max_cell_h = cell_line_h;
        let mut cur_x = geom.col_x;

        for c in 0..ncols {
            let align = tbl.alignments.get(c).copied().unwrap_or(MdTableAlign::Left);
            let cw = col_widths[c];
            let cx = cur_x;
            cur_x += cw;
            let inner_w = (cw - cell_pad_x * 2.0).max(16.0 * scale);
            let (cell_start, cell_end, mut cs, mut ce) = parsed_cells
                .get(c)
                .map(|cell| {
                    (
                        cell.cell_start,
                        cell.cell_end,
                        cell.content_start,
                        cell.content_end,
                    )
                })
                .unwrap_or((line.len(), line.len(), line.len(), line.len()));

            let is_active_cell = active_col == Some(c);
            let cell_active = if is_active_cell {
                // Keep trailing/leading typed whitespace inside the active cell visible while editing.
                if let Some(cc) = active_caret_col {
                    if cc >= cell_start && cc <= cell_end {
                        if cc < cs {
                            cs = cc;
                        }
                        if cc > ce {
                            ce = cc;
                        }
                    }
                }
                active
            } else {
                &empty_active
            };

            let (mut cell_rows, cell_h) = self.layout_rich_inline_rows_range(
                line,
                cs,
                ce,
                cx + cell_pad_x,
                inner_w,
                top_pad + cell_pad_y,
                base_style,
                font_px,
                cell_line_h,
                bm,
                theme.text,
                cell_active,
                geom,
                theme,
                atlas,
                rasterizer,
            );
            // Apply Center / Right alignment per wrapped row inside the cell!
            if align != MdTableAlign::Left {
                for r in &mut cell_rows {
                    let rw: f32 = r.runs.iter().map(|run| run.width).sum();
                    let shift = match align {
                        MdTableAlign::Center => ((inner_w - rw) * 0.5).max(0.0),
                        MdTableAlign::Right => (inner_w - rw).max(0.0),
                        MdTableAlign::Left => 0.0,
                    };
                    if shift > 0.0 {
                        for run in &mut r.runs {
                            run.x += shift;
                        }
                    }
                }
            }
            max_cell_h = max_cell_h.max(cell_h);
            for r in &cell_rows {
                all_visual_rows.push(r.clone());
            }
            cells_layout.push(TableCellLayout {
                x: cx,
                width: cw,
                cell_start,
                cell_end,
                rows: cell_rows,
            });
        }

        let row_h = (max_cell_h + cell_pad_y * 2.0).round();
        LaidOutLine {
            top_pad,
            bottom_pad: bot_pad,
            total_height: top_pad + row_h + bot_pad,
            content_x: geom.col_x,
            collapsed: false,
            visual_rows: all_visual_rows,
            decoration: LineDecoration::TableRow {
                table_start: tbl.start_line,
                is_header,
                is_last,
                show_controls: is_header && table_active,
                active_col,
                col_x: geom.col_x,
                col_w: geom.col_w,
                cells: cells_layout,
            },
        }
    }

    /// The single row of a code fence line. Inactive fences show nothing (the card draws the
    /// header); the caret's fence shows its raw text in small muted mono in the same slot.
    #[allow(clippy::too_many_arguments)]
    fn fence_row(
        &self,
        line: &str,
        reveal: bool,
        y_offset: f32,
        height: f32,
        geom: ColumnGeometry,
        theme: &Theme,
        atlas: &mut GlyphAtlas,
        rasterizer: &mut dyn GlyphRasterizer,
    ) -> VisualRow {
        let tag_px = fence_tag_px(geom.scale);
        let tm = atlas.metrics(rasterizer, FontStyle::Mono, tag_px);
        let baseline_offset = ((height - tm.line_height as f32) * 0.5).max(0.0) + tm.ascent;
        let mut runs = Vec::new();
        if reveal && !line.is_empty() {
            runs.push(VisualRun {
                x: geom.col_x + px(14.0, geom.scale) as f32,
                width: measure_str_width(line, FontStyle::Mono, tag_px, atlas, rasterizer),
                byte_start: 0,
                byte_end: line.len(),
                style: FontStyle::Mono,
                font_px: tag_px,
                color: theme.text_muted,
                bg_pill: false,
                strikethrough: false,
                underline: false,
                link_url: None,
                display_text: None,
                collapsed: false,
                grid: None,
            });
        }
        VisualRow {
            y_offset,
            height,
            baseline_offset,
            byte_start: 0,
            byte_end: line.len(),
            runs,
            hanging_prefix: None,
        }
    }

    /// Lay out a monospace line (fenced code body, active YAML frontmatter, revealed table
    /// separator or rule) on the shared code grid: identical tab stops and wide-glyph widths to
    /// the Source view, syntax colours from the shared `code_line` resolver, and either
    /// character-wrapping at the column edge or a single row shifted by `scroll_x_px`.
    #[allow(clippy::too_many_arguments)]
    fn layout_mono_raw_line(
        &mut self,
        line: &str,
        geom: ColumnGeometry,
        content_x: f32,
        max_w: f32,
        top_pad: f32,
        bottom_pad: f32,
        default_color: Color,
        decoration: LineDecoration,
        tokens: Option<&[TokenSpan]>,
        wrap_lines: bool,
        scroll_x_px: f32,
        theme: &Theme,
        atlas: &mut GlyphAtlas,
        rasterizer: &mut dyn GlyphRasterizer,
    ) -> LaidOutLine {
        let mm = atlas.metrics(rasterizer, FontStyle::Mono, geom.mono_px);
        let row_h = geom.mono_line_h;
        let baseline = ((row_h - mm.line_height as f32) * 0.5).max(0.0) + mm.ascent;
        let cell_w = geom.mono_cell_w;
        let tab_width = geom.tab_width;
        let origin_x = if wrap_lines { content_x } else { content_x - scroll_x_px };
        let max_cols = ((max_w / cell_w).floor() as usize).max(4);

        let mut runs_scratch = std::mem::take(&mut self.code_runs_scratch);
        resolve_styled_code_runs(line, tokens.unwrap_or(&[]), default_color, theme, &mut runs_scratch);

        let make_run = |seg: &StyledCodeRun, s: usize, e: usize, col0: usize, cols: usize| VisualRun {
            x: origin_x + col0 as f32 * cell_w,
            width: cols as f32 * cell_w,
            byte_start: s,
            byte_end: e,
            style: seg.style,
            font_px: geom.mono_px,
            color: seg.color,
            bg_pill: false,
            strikethrough: false,
            underline: false,
            link_url: None,
            display_text: None,
            collapsed: false,
            grid: Some(GridRun {
                col: col0 as u32,
                cell_w,
                tab_width: tab_width as u8,
            }),
        };
        let push_row = |rows: &mut Vec<VisualRow>, runs: Vec<VisualRun>, s: usize, e: usize| {
            rows.push(VisualRow {
                y_offset: top_pad + rows.len() as f32 * row_h,
                height: row_h,
                baseline_offset: baseline,
                byte_start: s,
                byte_end: e,
                runs,
                hanging_prefix: None,
            });
        };

        // Row boundaries come from the shared code wrap rule (identical to the Source view);
        // each row then takes the slices of the styled runs it covers.
        let mut bounds: Vec<(usize, usize)> = Vec::new();
        if wrap_lines {
            wrap_code_rows(line, max_cols, tab_width, |s, e, _| bounds.push((s, e)));
        } else {
            bounds.push((0, line.len()));
        }
        let mut rows = Vec::with_capacity(bounds.len());
        let mut seg_i = 0usize;
        for &(row_s, row_e) in &bounds {
            let mut runs = Vec::new();
            let mut col = 0usize;
            while seg_i < runs_scratch.len() && runs_scratch[seg_i].byte_end <= row_s {
                seg_i += 1;
            }
            for seg in runs_scratch[seg_i..].iter().take_while(|seg| seg.byte_start < row_e) {
                let (s, e) = (seg.byte_start.max(row_s), seg.byte_end.min(row_e));
                if e > s {
                    let cols = text_cells(&line[s..e], col, tab_width);
                    runs.push(make_run(seg, s, e, col, cols));
                    col += cols;
                }
            }
            push_row(&mut rows, runs, row_s, row_e);
        }
        self.code_runs_scratch = runs_scratch;

        let total_rows_h = rows.len() as f32 * row_h;
        LaidOutLine {
            top_pad,
            bottom_pad,
            total_height: top_pad + total_rows_h + bottom_pad,
            content_x: origin_x,
            collapsed: false,
            visual_rows: rows,
            decoration,
        }
    }

    /// Lay out rich inline-formatted Markdown text with proportional word wrapping.
    #[allow(clippy::too_many_arguments)]
    fn layout_rich_inline_rows(
        &self,
        line: &str,
        from_byte: usize,
        content_x: f32,
        max_w: f32,
        top_pad: f32,
        base_style: FontStyle,
        font_px: f32,
        row_h: f32,
        base_metrics: FontMetrics,
        base_color: Color,
        active: &LineActiveRanges,
        geom: ColumnGeometry,
        theme: &Theme,
        atlas: &mut GlyphAtlas,
        rasterizer: &mut dyn GlyphRasterizer,
    ) -> (Vec<VisualRow>, f32) {
        self.layout_rich_inline_rows_range(
            line,
            from_byte,
            line.len(),
            content_x,
            max_w,
            top_pad,
            base_style,
            font_px,
            row_h,
            base_metrics,
            base_color,
            active,
            geom,
            theme,
            atlas,
            rasterizer,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn layout_rich_inline_rows_range(
        &self,
        line: &str,
        from_byte: usize,
        to_byte: usize,
        content_x: f32,
        max_w: f32,
        top_pad: f32,
        base_style: FontStyle,
        font_px: f32,
        row_h: f32,
        base_metrics: FontMetrics,
        base_color: Color,
        active: &LineActiveRanges,
        geom: ColumnGeometry,
        theme: &Theme,
        atlas: &mut GlyphAtlas,
        rasterizer: &mut dyn GlyphRasterizer,
    ) -> (Vec<VisualRow>, f32) {
        let baseline = ((row_h - base_metrics.line_height as f32) * 0.5).max(0.0)
            + base_metrics.ascent;
        let end = to_byte.min(line.len());
        let start = from_byte.min(end);
        if start >= end {
            let row = VisualRow {
                y_offset: top_pad,
                height: row_h,
                baseline_offset: baseline,
                byte_start: start,
                byte_end: end,
                runs: Vec::new(),
                hanging_prefix: None,
            };
            return (vec![row], row_h);
        }

        let flat_runs = build_inline_runs_single_line(
            line,
            start,
            end,
            base_style,
            font_px,
            base_color,
            active,
            geom,
            theme,
            atlas,
            rasterizer,
        );

        // Word-wrap `flat_runs` cleanly into proportional `VisualRow`s.
        let mut rows: Vec<VisualRow> = Vec::new();
        let mut cur_runs: Vec<VisualRun> = Vec::new();
        let mut row_byte_start = start;
        let mut pen_x = content_x;
        let right_limit = content_x + max_w;

        for run in flat_runs {
            if run.collapsed {
                let mut r = run;
                r.x = pen_x;
                r.width = 0.0;
                cur_runs.push(r);
                continue;
            }
            if pen_x + run.width <= right_limit || (pen_x == content_x && run.bg_pill) {
                let mut r = run;
                r.x = pen_x;
                pen_x += r.width;
                cur_runs.push(r);
                continue;
            }
            // Split this run word-by-word (falling back to grapheme-by-grapheme for ultra-long words).
            let mut seg_s = run.byte_start;
            let seg_end = run.byte_end;
            let pill_pad = if run.bg_pill {
                px(3.0, geom.scale) as f32
            } else {
                0.0
            };

            while seg_s < seg_end {
                let slice = &line[seg_s..seg_end];
                // Find the next word chunk (non-space followed by trailing spaces, or spaces).
                let mut next_break = slice.len();
                let mut seen_non_space = false;
                for (off, ch) in slice.char_indices() {
                    if ch == ' ' || ch == '\t' {
                        if seen_non_space {
                            next_break = off + ch.len_utf8();
                            break;
                        }
                    } else {
                        seen_non_space = true;
                    }
                }
                let word_end = seg_s + next_break;
                let word_w = measure_str_width(
                    &line[seg_s..word_end],
                    run.style,
                    run.font_px,
                    atlas,
                    rasterizer,
                ) + if seg_s == run.byte_start { pill_pad } else { 0.0 }
                    + if word_end == seg_end { pill_pad } else { 0.0 };

                if pen_x + word_w <= right_limit {
                    cur_runs.push(VisualRun {
                        x: pen_x,
                        width: word_w,
                        byte_start: seg_s,
                        byte_end: word_end,
                        style: run.style,
                        font_px: run.font_px,
                        color: run.color,
                        bg_pill: run.bg_pill,
                        strikethrough: run.strikethrough,
                        underline: run.underline,
                        link_url: run.link_url,
                        display_text: run.display_text,
                        collapsed: false,
                        grid: None,
                    });
                    pen_x += word_w;
                    seg_s = word_end;
                } else if pen_x > content_x {
                    // Wrap to next visual line before this word.
                    let y_off = top_pad + (rows.len() as f32) * row_h;
                    rows.push(VisualRow {
                        y_offset: y_off,
                        height: row_h,
                        baseline_offset: baseline,
                        byte_start: row_byte_start,
                        byte_end: seg_s,
                        runs: std::mem::take(&mut cur_runs),
                        hanging_prefix: None,
                    });
                    row_byte_start = seg_s;
                    pen_x = content_x;
                } else {
                    // Single word exceeds the entire column width: split cleanly by grapheme cluster.
                    let mut fit_end = seg_s;
                    let mut fit_w = 0.0f32;
                    for (rel, cluster) in grapheme_clusters(&line[seg_s..word_end]) {
                        let cw = atlas
                            .get_or_rasterize(rasterizer, run.style, run.font_px, cluster)
                            .advance;
                        if fit_end > seg_s && content_x + fit_w + cw > right_limit {
                            break;
                        }
                        fit_w += cw;
                        fit_end = seg_s + rel + cluster.len();
                    }
                    if fit_end == seg_s {
                        fit_end = word_end;
                        fit_w = word_w;
                    }
                    cur_runs.push(VisualRun {
                        x: pen_x,
                        width: fit_w,
                        byte_start: seg_s,
                        byte_end: fit_end,
                        style: run.style,
                        font_px: run.font_px,
                        color: run.color,
                        bg_pill: run.bg_pill,
                        strikethrough: run.strikethrough,
                        underline: run.underline,
                        link_url: run.link_url,
                        display_text: run.display_text,
                        collapsed: false,
                        grid: None,
                    });
                    pen_x += fit_w;
                    seg_s = fit_end;
                    if seg_s < seg_end {
                        let y_off = top_pad + (rows.len() as f32) * row_h;
                        rows.push(VisualRow {
                            y_offset: y_off,
                            height: row_h,
                            baseline_offset: baseline,
                            byte_start: row_byte_start,
                            byte_end: seg_s,
                            runs: std::mem::take(&mut cur_runs),
                            hanging_prefix: None,
                        });
                        row_byte_start = seg_s;
                        pen_x = content_x;
                    }
                }
            }
        }

        let y_off = top_pad + (rows.len() as f32) * row_h;
        rows.push(VisualRow {
            y_offset: y_off,
            height: row_h,
            baseline_offset: baseline,
            byte_start: row_byte_start,
            byte_end: end,
            runs: cur_runs,
            hanging_prefix: None,
        });
        let total_h = (rows.len() as f32) * row_h;
        (rows, total_h)
    }

    /// Ensure the exact cumulative height prefix for files `<= 4,096` lines, so scrollbar sizing
    /// and dragging are exact.
    ///
    /// Heights are measured from each line's *resting* layout (no caret), which keeps the table
    /// independent of caret movement: it is rebuilt only when the text, width, font or tab
    /// width change. Live Preview keeps active-line heights equal to resting heights wherever it
    /// can (blank lines, fences, rules, table rows), so the two agree everywhere except while
    /// editing frontmatter or a table separator; `ensure_caret_visible` measures those exactly.
    fn sync_height_table(
        &mut self,
        doc: &mut Document,
        geom: ColumnGeometry,
        theme: &Theme,
        atlas: &mut GlyphAtlas,
        rasterizer: &mut dyn GlyphRasterizer,
    ) {
        let total_lines = doc.editable_line_count().max(1);
        if total_lines > MAX_EXACT_HEIGHT_LINES {
            self.clear_heights();
            self.height_total = total_lines as f32 * geom.body_line_h
                + px(TOP_CANVAS_PAD_PT + BOTTOM_CANVAS_PAD_PT, geom.scale) as f32;
            return;
        }
        let doc_gen = doc.generation();
        if self.height_doc_gen == doc_gen && self.heights.len() == total_lines {
            return;
        }
        doc.prepare_syntax_to(total_lines);

        // After plain edits, re-measure only the touched lines; anything else rebuilds.
        let dirty = (self.height_doc_gen != 0)
            .then(|| doc.line_edits_since(self.height_doc_gen))
            .flatten()
            .and_then(|edits| {
                self.height_fm_end = self.height_fm_end.map(|l| map_line_through_edits(l, edits));
                splice_line_edits(&mut self.heights, &mut self.height_states, edits)
            })
            .filter(|_| self.heights.len() == total_lines);
        let (lo, hi) = dirty.unwrap_or_else(|| {
            self.heights.clear();
            self.heights.resize(total_lines, 0.0);
            self.height_states.clear();
            self.height_states.resize(total_lines, LexState::NORMAL);
            (0, total_lines)
        });
        // Frontmatter lines depend on each other; re-measure the block as it was and as it is.
        let fm_end = self.frontmatter_for(doc).map(|f| f.end_line);
        let fm_reach = self.height_fm_end.max(fm_end);
        self.height_fm_end = fm_end;
        self.remeasure_heights(doc, lo, hi, fm_reach, geom, theme, atlas, rasterizer);

        let top_canvas = px(TOP_CANVAS_PAD_PT, geom.scale) as f32;
        self.height_prefix.clear();
        self.height_prefix.reserve(total_lines + 1);
        let mut acc = top_canvas;
        self.height_prefix.push(acc);
        for &h in &self.heights {
            acc += h;
            self.height_prefix.push(acc);
        }
        self.height_total = acc + px(BOTTOM_CANVAS_PAD_PT, geom.scale) as f32;
        self.height_doc_gen = doc_gen;
    }

    /// Re-measure the resting heights of lines `[lo, hi)`, widened to every line whose layout
    /// can depend on them: the frontmatter block (`fm_reach`: its last line before or after
    /// the edit), contiguous table / quote rows on either
    /// side, and onward until the lexer start state matches what it was (so opening or closing
    /// a fence re-measures exactly the lines it re-classifies).
    #[allow(clippy::too_many_arguments)]
    fn remeasure_heights(
        &mut self,
        doc: &mut Document,
        lo: usize,
        hi: usize,
        fm_reach: Option<usize>,
        geom: ColumnGeometry,
        theme: &Theme,
        atlas: &mut GlyphAtlas,
        rasterizer: &mut dyn GlyphRasterizer,
    ) {
        let total = self.heights.len();
        let (mut lo, mut hi) = (lo.min(total), hi.min(total));
        if let Some(end) = fm_reach.filter(|&end| lo <= end + 1) {
            lo = 0;
            hi = hi.max((end + 2).min(total));
        }
        while lo > 0 && joins_neighbours(doc, lo - 1) {
            lo -= 1;
        }
        let mut prev_joins = false;
        for l in lo..total {
            let state = doc.line_syntax_start_state(l);
            let joins = joins_neighbours(doc, l);
            if l >= hi && state == self.height_states[l] && !(joins && (prev_joins || l == hi)) {
                break;
            }
            self.height_states[l] = state;
            self.heights[l] = self
                .layout_line(doc, l, geom, 0, 0, &[], false, theme, atlas, rasterizer)
                .total_height;
            prev_joins = joins;
        }
    }

    fn current_scroll_y(&self, viewport: &Viewport, geom: ColumnGeometry) -> f32 {
        if self.height_prefix.len() > viewport.scroll_top_line {
            let base = self.height_prefix[viewport.scroll_top_line]
                - self.height_prefix.first().copied().unwrap_or(0.0);
            (base + viewport.scroll_sub_y_px).max(0.0)
        } else {
            (viewport.scroll_top_line as f32 * geom.body_line_h + viewport.scroll_sub_y_px).max(0.0)
        }
    }

    /// Scroll vertically by `dy_px`, cleanly skipping zero-height collapsed lines (`|---|`, frontmatter).
    #[allow(clippy::too_many_arguments)]
    pub fn scroll_by(
        &mut self,
        dy_px: f32,
        doc: &mut Document,
        viewport: &mut Viewport,
        rect: PixelRect,
        scale: f32,
        theme: &Theme,
        atlas: &mut GlyphAtlas,
        rasterizer: &mut dyn GlyphRasterizer,
    ) {
        if rect.is_empty() || dy_px == 0.0 {
            return;
        }
        let geom = self.prepare(doc, rect, viewport, scale, atlas, rasterizer);
        self.sync_height_table(doc, geom, theme, atlas, rasterizer);

        let cur = self.current_scroll_y(viewport, geom);
        let max_scroll = (self.height_total - rect.h as f32).max(0.0);
        let target = (cur + dy_px).clamp(0.0, max_scroll);
        self.set_vertical_scroll_px(target, doc, viewport, geom);
    }

    fn set_vertical_scroll_px(
        &self,
        target_y: f32,
        doc: &Document,
        viewport: &mut Viewport,
        geom: ColumnGeometry,
    ) {
        let max_scroll = (self.height_total - geom.rect.h.max(1) as f32).max(0.0);
        let clamped = target_y.clamp(0.0, max_scroll);
        let total_lines = doc.editable_line_count().max(1);

        if self.height_prefix.len() == total_lines + 1 {
            let origin = self.height_prefix[0];
            let abs_target = origin + clamped;
            // Binary search for the last line whose top <= abs_target (skipping zero-height lines!).
            let idx = self
                .height_prefix
                .partition_point(|&y| y <= abs_target)
                .saturating_sub(1)
                .min(total_lines - 1);
            // If `idx` has height 0 (collapsed), advance forward to the next non-collapsed line if any.
            let mut line = idx;
            while line + 1 < total_lines
                && (self.height_prefix[line + 1] - self.height_prefix[line]) <= 0.0
            {
                line += 1;
            }
            viewport.scroll_top_line = line;
            viewport.scroll_sub_y_px = (abs_target - self.height_prefix[line]).max(0.0);
        } else {
            let line = ((clamped / geom.body_line_h.max(1.0)).floor() as usize)
                .min(total_lines.saturating_sub(1));
            viewport.scroll_top_line = line;
            viewport.scroll_sub_y_px = (clamped - line as f32 * geom.body_line_h).max(0.0);
        }
    }

    /// Ensure the primary caret is comfortably visible inside `rect`.
    #[allow(clippy::too_many_arguments)]
    pub fn ensure_caret_visible(
        &mut self,
        doc: &mut Document,
        viewport: &mut Viewport,
        rect: PixelRect,
        scale: f32,
        anchor: u64,
        caret: u64,
        extra_cursors: &[(u64, u64)],
        theme: &Theme,
        atlas: &mut GlyphAtlas,
        rasterizer: &mut dyn GlyphRasterizer,
    ) {
        if rect.is_empty() {
            return;
        }
        let geom = self.prepare(doc, rect, viewport, scale, atlas, rasterizer);
        self.sync_height_table(doc, geom, theme, atlas, rasterizer);

        let (line_idx, col_bytes) = doc.byte_to_line_col(caret);
        let laid = self.layout_line(
            doc,
            line_idx,
            geom,
            anchor,
            caret,
            extra_cursors,
            true,
            theme,
            atlas,
            rasterizer,
        );
        let line_text = doc.line_content(line_idx).unwrap_or_default();
        let (caret_x, row_y_rel, row_h, block_w) =
            caret_pos_in_laid_line(&laid, &line_text, col_bytes, geom, atlas, rasterizer);

        // Unwrapped code: keep the caret inside its block's horizontal window.
        if let LineDecoration::CodeCard {
            block: Some(open_line),
            wrapped: false,
            ..
        } = laid.decoration
        {
            self.last_geom = geom;
            let left = geom.col_x + px(14.0, scale) as f32;
            let right = left + code_inner_width(geom);
            let cur = self.code_scroll_x.get(&open_line).copied().unwrap_or(0.0);
            let pad = geom.mono_cell_w * 2.0;
            if caret_x < left {
                self.set_code_scroll_x(doc, open_line, cur - (left - caret_x) - pad);
            } else if caret_x + block_w > right {
                self.set_code_scroll_x(doc, open_line, cur + (caret_x + block_w - right) + pad);
            }
        }

        // Caret position relative to the current scroll position. Near the viewport, walk the
        // real (caret-aware) layouts exactly like `draw` does; far away, the resting prefix
        // table is exact enough to bring the caret into view.
        let cur_y = self.current_scroll_y(viewport, geom);
        let top_origin = if viewport.scroll_top_line == 0 {
            px(TOP_CANVAS_PAD_PT, scale) as f32
        } else {
            0.0
        };
        let view_h = rect.h as f32;
        let mut caret_top_rel = None;
        if line_idx >= viewport.scroll_top_line {
            let mut y = top_origin - viewport.scroll_sub_y_px;
            let mut l = viewport.scroll_top_line;
            while l < line_idx && y < view_h * 2.0 {
                y += self
                    .layout_line(doc, l, geom, anchor, caret, extra_cursors, true, theme, atlas, rasterizer)
                    .total_height;
                l += 1;
            }
            if l == line_idx {
                caret_top_rel = Some(y + row_y_rel);
            }
        }
        let caret_top_rel = caret_top_rel.unwrap_or_else(|| {
            let line_abs_y = if self.height_prefix.len() > line_idx {
                self.height_prefix[line_idx] - self.height_prefix[0]
            } else {
                line_idx as f32 * geom.body_line_h
            };
            line_abs_y + row_y_rel - cur_y
        });
        let caret_bot_rel = caret_top_rel + row_h;
        let margin = px(28.0, scale) as f32;

        if caret_top_rel < margin {
            self.set_vertical_scroll_px((cur_y + caret_top_rel - margin).max(0.0), doc, viewport, geom);
        } else if caret_bot_rel > view_h - margin {
            self.set_vertical_scroll_px(cur_y + caret_bot_rel + margin - view_h, doc, viewport, geom);
        }
    }

    /// Move caret 1 visual wrapped row up (`delta = -1`) or down (`delta = 1`) at `preferred_x_px`.
    #[allow(clippy::too_many_arguments)]
    pub fn move_vertical(
        &mut self,
        doc: &mut Document,
        viewport: &Viewport,
        rect: PixelRect,
        scale: f32,
        anchor: u64,
        caret: u64,
        extra_cursors: &[(u64, u64)],
        delta_rows: isize,
        preferred_x_px: &mut Option<f32>,
        theme: &Theme,
        atlas: &mut GlyphAtlas,
        rasterizer: &mut dyn GlyphRasterizer,
    ) -> u64 {
        let geom = self.prepare(doc, rect, viewport, scale, atlas, rasterizer);

        let (line_idx, col_bytes) = doc.byte_to_line_col(caret);
        let line_text = doc.line_content(line_idx).unwrap_or_default();
        let laid = self.layout_line(
            doc,
            line_idx,
            geom,
            anchor,
            caret,
            extra_cursors,
            true,
            theme,
            atlas,
            rasterizer,
        );
        let (cx, row_idx) =
            caret_x_and_row_in_laid_line(&laid, &line_text, col_bytes, geom, atlas, rasterizer);
        let target_x = *preferred_x_px.get_or_insert(cx);

        let total_lines = doc.editable_line_count().max(1);

        // Inside a printed GFM table row: step wrapped rows within the active cell first,
        // then jump cleanly to the same column in the row above/below (skipping `sep_line`).
        if let LineDecoration::TableRow { ref cells, .. } = laid.decoration {
            if let Some(tbl) = detect_table_at(doc, line_idx) {
                let cell_idx = cells
                    .iter()
                    .position(|c| col_bytes >= c.cell_start && col_bytes <= c.cell_end)
                    .unwrap_or_else(|| {
                        let parsed = parse_table_cells(&line_text);
                        table_cell_index_at(&parsed, col_bytes).min(cells.len().saturating_sub(1))
                    });
                if let Some(cell) = cells.get(cell_idx) {
                    let sub_idx = cell
                        .rows
                        .iter()
                        .enumerate()
                        .find(|(i, r)| col_bytes <= r.byte_end || *i + 1 == cell.rows.len())
                        .map(|(i, _)| i)
                        .unwrap_or(0);
                    if delta_rows < 0 && sub_idx > 0 {
                        let target_col = hit_test_row_x(
                            &cell.rows[sub_idx - 1],
                            &line_text,
                            target_x,
                            atlas,
                            rasterizer,
                        );
                        let (ls, _, _) = doc.line_byte_range(line_idx).unwrap_or((0, 0, 0));
                        return ls + target_col as u64;
                    }
                    if delta_rows > 0 && sub_idx + 1 < cell.rows.len() {
                        let target_col = hit_test_row_x(
                            &cell.rows[sub_idx + 1],
                            &line_text,
                            target_x,
                            atlas,
                            rasterizer,
                        );
                        let (ls, _, _) = doc.line_byte_range(line_idx).unwrap_or((0, 0, 0));
                        return ls + target_col as u64;
                    }
                }
                match table_vertical_cell(doc, &tbl, line_idx, col_bytes, delta_rows > 0) {
                    MdTableVertical::Cell { line, col } => {
                        let (ls, _, _) = doc.line_byte_range(line).unwrap_or((0, 0, 0));
                        return ls + col as u64;
                    }
                    MdTableVertical::ExitAbove => {
                        if tbl.start_line == 0 {
                            return 0;
                        }
                        let prev_line = tbl.start_line - 1;
                        let prev_text = doc.line_content(prev_line).unwrap_or_default();
                        let prev_laid = self.layout_line(
                            doc,
                            prev_line,
                            geom,
                            anchor,
                            caret,
                            extra_cursors,
                            true,
                            theme,
                            atlas,
                            rasterizer,
                        );
                        let target_col = hit_test_laid_line_edge(
                            &prev_laid, &prev_text, target_x, false, atlas, rasterizer,
                        );
                        let (ls, _, _) = doc.line_byte_range(prev_line).unwrap_or((0, 0, 0));
                        return ls + target_col as u64;
                    }
                    MdTableVertical::ExitBelow => {
                        let next_line = tbl.end_line + 1;
                        if next_line >= total_lines {
                            return doc.len_bytes();
                        }
                        let next_text = doc.line_content(next_line).unwrap_or_default();
                        let next_laid = self.layout_line(
                            doc,
                            next_line,
                            geom,
                            anchor,
                            caret,
                            extra_cursors,
                            true,
                            theme,
                            atlas,
                            rasterizer,
                        );
                        let target_col = hit_test_laid_line_edge(
                            &next_laid, &next_text, target_x, true, atlas, rasterizer,
                        );
                        let (ls, _, _) = doc.line_byte_range(next_line).unwrap_or((0, 0, 0));
                        return ls + target_col as u64;
                    }
                }
            }
        }

        if delta_rows < 0 {
            if row_idx > 0 {
                let target_col =
                    hit_test_row_x(&laid.visual_rows[row_idx - 1], &line_text, target_x, atlas, rasterizer);
                let (ls, _, _) = doc.line_byte_range(line_idx).unwrap_or((0, 0, 0));
                return ls + target_col as u64;
            }
            if line_idx == 0 {
                return 0;
            }
            let mut prev_line = line_idx - 1;
            let mut prev_text = doc.line_content(prev_line).unwrap_or_default();
            let mut prev_laid = self.layout_line(
                doc,
                prev_line,
                geom,
                anchor,
                caret,
                extra_cursors,
                true,
                theme,
                atlas,
                rasterizer,
            );
            while prev_laid.collapsed && prev_line > 0 {
                prev_line -= 1;
                prev_text = doc.line_content(prev_line).unwrap_or_default();
                prev_laid = self.layout_line(
                    doc,
                    prev_line,
                    geom,
                    anchor,
                    caret,
                    extra_cursors,
                    true,
                    theme,
                    atlas,
                    rasterizer,
                );
            }
            let target_col = hit_test_laid_line_edge(
                &prev_laid, &prev_text, target_x, false, atlas, rasterizer,
            );
            let (ls, _, _) = doc.line_byte_range(prev_line).unwrap_or((0, 0, 0));
            ls + target_col as u64
        } else {
            if row_idx + 1 < laid.visual_rows.len() {
                let target_col =
                    hit_test_row_x(&laid.visual_rows[row_idx + 1], &line_text, target_x, atlas, rasterizer);
                let (ls, _, _) = doc.line_byte_range(line_idx).unwrap_or((0, 0, 0));
                return ls + target_col as u64;
            }
            if line_idx + 1 >= total_lines {
                return doc.len_bytes();
            }
            let mut next_line = line_idx + 1;
            let mut next_text = doc.line_content(next_line).unwrap_or_default();
            let mut next_laid = self.layout_line(
                doc,
                next_line,
                geom,
                anchor,
                caret,
                extra_cursors,
                true,
                theme,
                atlas,
                rasterizer,
            );
            while next_laid.collapsed && next_line + 1 < total_lines {
                next_line += 1;
                next_text = doc.line_content(next_line).unwrap_or_default();
                next_laid = self.layout_line(
                    doc,
                    next_line,
                    geom,
                    anchor,
                    caret,
                    extra_cursors,
                    true,
                    theme,
                    atlas,
                    rasterizer,
                );
            }
            let target_col = hit_test_laid_line_edge(
                &next_laid, &next_text, target_x, true, atlas, rasterizer,
            );
            let (ls, _, _) = doc.line_byte_range(next_line).unwrap_or((0, 0, 0));
            ls + target_col as u64
        }
    }

    /// Hit-test a pointer position `(x_px, y_px)` against scrollbar, interactive block controls,
    /// checkboxes, links, and text.
    #[allow(clippy::too_many_arguments)]
    pub fn hit_test_point(
        &mut self,
        x_px: f32,
        y_px: f32,
        doc: &mut Document,
        viewport: &Viewport,
        rect: PixelRect,
        scale: f32,
        anchor: u64,
        caret: u64,
        extra_cursors: &[(u64, u64)],
        is_focused_pane: bool,
        theme: &Theme,
        atlas: &mut GlyphAtlas,
        rasterizer: &mut dyn GlyphRasterizer,
    ) -> MarkdownPointerHit {
        // Bind first: a pane that now shows another document must not hit last paint's controls.
        let geom = self.prepare(doc, rect, viewport, scale, atlas, rasterizer);

        let sb_hit = self.scrollbar.hit_test(x_px, y_px);
        if sb_hit != OverlayScrollbarHit::None {
            return MarkdownPointerHit {
                doc_hit: None,
                kind: MarkdownHitKind::Scrollbar(sb_hit),
                link_url: None,
            };
        }

        // Control rects are only trusted for the exact text they were painted from.
        if self.controls_doc_gen == doc.generation() {
            if let Some(ctrl_kind) = self.hit_test_control(x_px, y_px) {
                return MarkdownPointerHit {
                    doc_hit: None,
                    kind: ctrl_kind,
                    link_url: None,
                };
            }
        }

        let total_lines = doc.editable_line_count().max(1);
        let top_pad_origin = if viewport.scroll_top_line == 0 {
            px(TOP_CANVAS_PAD_PT, scale) as f32
        } else {
            0.0
        };
        let mut y = rect.y as f32 + top_pad_origin - viewport.scroll_sub_y_px;
        let mut line_idx = viewport.scroll_top_line.min(total_lines - 1);
        let mut last_non_empty_line = line_idx;

        while line_idx < total_lines {
            let laid = self.layout_line(
                doc,
                line_idx,
                geom,
                anchor,
                caret,
                extra_cursors,
                is_focused_pane,
                theme,
                atlas,
                rasterizer,
            );
            if laid.collapsed || laid.total_height <= 0.0 {
                line_idx += 1;
                continue;
            }
            let line_top = y;
            let line_bot = y + laid.total_height;
            last_non_empty_line = line_idx;

            if y_px < line_bot || line_idx + 1 >= total_lines {
                let line_text = doc.line_content(line_idx).unwrap_or_default();
                let (ls, _, _) = doc.line_byte_range(line_idx).unwrap_or((0, 0, 0));

                // 1. Check clickable task checkbox first!
                if let LineDecoration::Checkbox {
                    x, y_offset, size, ..
                } = laid.decoration
                {
                    let pad = px(4.0, scale) as f32;
                    let cy = line_top + y_offset;
                    if x_px >= x - pad
                        && x_px <= x + size + pad
                        && y_px >= cy - pad
                        && y_px <= cy + size + pad
                    {
                        return MarkdownPointerHit {
                            doc_hit: Some(DocHit {
                                byte_offset: ls,
                                line: line_idx,
                                col_bytes: 0,
                            }),
                            kind: MarkdownHitKind::Checkbox { line: line_idx },
                            link_url: None,
                        };
                    }
                }

                // 2. Check rendered table cell click -> map directly to that wrapped cell's byte offset!
                if let LineDecoration::TableRow { ref cells, .. } = laid.decoration {
                    let rel_y = y_px - line_top;
                    for cell in cells {
                        if x_px >= cell.x && x_px < cell.x + cell.width {
                            let target_row = cell
                                .rows
                                .iter()
                                .find(|r| rel_y < r.y_offset + r.height)
                                .or_else(|| cell.rows.last());
                            let col = if let Some(r) = target_row {
                                if r.runs.is_empty() {
                                    cell.cell_start
                                } else {
                                    // Check link hit inside this wrapped cell row!
                                    for run in &r.runs {
                                        if let Some((us, ue)) = run.link_url {
                                            if !run.collapsed
                                                && x_px >= run.x
                                                && x_px <= run.x + run.width
                                            {
                                                let lc = hit_test_runs_x(
                                                    &r.runs,
                                                    &line_text,
                                                    r.byte_start,
                                                    r.byte_end,
                                                    x_px,
                                                    atlas,
                                                    rasterizer,
                                                );
                                                return MarkdownPointerHit {
                                                    doc_hit: Some(DocHit {
                                                        byte_offset: ls + lc as u64,
                                                        line: line_idx,
                                                        col_bytes: lc,
                                                    }),
                                                    kind: MarkdownHitKind::Link {
                                                        line: line_idx,
                                                        url_start: us,
                                                        url_end: ue,
                                                    },
                                                    link_url: Some(slice(&line_text, us, ue).to_string()),
                                                };
                                            }
                                        }
                                    }
                                    hit_test_runs_x(
                                        &r.runs,
                                        &line_text,
                                        r.byte_start,
                                        r.byte_end,
                                        x_px,
                                        atlas,
                                        rasterizer,
                                    )
                                }
                            } else {
                                cell.cell_start
                            };
                            return MarkdownPointerHit {
                                doc_hit: Some(DocHit {
                                    byte_offset: ls + col as u64,
                                    line: line_idx,
                                    col_bytes: col,
                                }),
                                kind: MarkdownHitKind::Text,
                                link_url: None,
                            };
                        }
                    }
                }

                // 3. Find the matching visual row within this line.
                let rel_y = y_px - line_top;
                let row = laid
                    .visual_rows
                    .iter()
                    .find(|r| rel_y < r.y_offset + r.height)
                    .or_else(|| laid.visual_rows.last());
                if let Some(row) = row {
                    // Check link hit inside the row!
                    for run in &row.runs {
                        if let Some((us, ue)) = run.link_url {
                            if !run.collapsed && x_px >= run.x && x_px <= run.x + run.width {
                                let col = hit_test_row_x(row, &line_text, x_px, atlas, rasterizer);
                                return MarkdownPointerHit {
                                    doc_hit: Some(DocHit {
                                        byte_offset: ls + col as u64,
                                        line: line_idx,
                                        col_bytes: col,
                                    }),
                                    kind: MarkdownHitKind::Link {
                                        line: line_idx,
                                        url_start: us,
                                        url_end: ue,
                                    },
                                    link_url: Some(slice(&line_text, us, ue).to_string()),
                                };
                            }
                        }
                    }
                    let col = hit_test_row_x(row, &line_text, x_px, atlas, rasterizer);
                    return MarkdownPointerHit {
                        doc_hit: Some(DocHit {
                            byte_offset: ls + col as u64,
                            line: line_idx,
                            col_bytes: col,
                        }),
                        kind: MarkdownHitKind::Text,
                        link_url: None,
                    };
                }

                return MarkdownPointerHit {
                    doc_hit: Some(DocHit {
                        byte_offset: ls,
                        line: line_idx,
                        col_bytes: 0,
                    }),
                    kind: MarkdownHitKind::Text,
                    link_url: None,
                };
            }

            y = line_bot;
            if y > rect.bottom() as f32 + 200.0 {
                break;
            }
            line_idx += 1;
        }

        let (ls, le, _) = doc.line_byte_range(last_non_empty_line).unwrap_or((0, 0, 0));
        MarkdownPointerHit {
            doc_hit: Some(DocHit {
                byte_offset: le,
                line: last_non_empty_line,
                col_bytes: (le - ls) as usize,
            }),
            kind: MarkdownHitKind::Text,
            link_url: None,
        }
    }

    pub fn begin_scrollbar_drag(&mut self, y_px: f32, viewport: &Viewport) {
        let cur = self.current_scroll_y(viewport, self.last_geom);
        self.scrollbar.begin_drag(y_px, cur);
    }

    pub fn drag_scrollbar(&mut self, y_px: f32, doc: &Document, viewport: &mut Viewport) -> bool {
        self.bind_document(doc);
        if let Some(target) = self.scrollbar.drag_to(y_px) {
            self.set_vertical_scroll_px(target, doc, viewport, self.last_geom);
            true
        } else {
            false
        }
    }

    pub fn page_scrollbar(
        &mut self,
        hit: OverlayScrollbarHit,
        doc: &Document,
        viewport: &mut Viewport,
    ) -> bool {
        self.bind_document(doc);
        let cur = self.current_scroll_y(viewport, self.last_geom);
        if let Some(target) = self.scrollbar.page_scroll(hit, cur) {
            self.set_vertical_scroll_px(target, doc, viewport, self.last_geom);
            true
        } else {
            false
        }
    }

    /// Paint the Markdown Live Preview canvas into `painter`, updating `viewport.last_caret_rect`
    /// and `self.scrollbar`.
    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &mut self,
        painter: &mut Painter,
        rect: PixelRect,
        doc: &mut Document,
        viewport: &mut Viewport,
        anchor: u64,
        caret: u64,
        caret_visible: bool,
        is_focused_pane: bool,
        search_matches: &[SearchMatch],
        active_match: Option<usize>,
        ime: Option<&ImeComposition>,
        theme: &Theme,
        atlas: &mut GlyphAtlas,
        rasterizer: &mut dyn GlyphRasterizer,
    ) {
        if rect.is_empty() {
            return;
        }
        let scale = painter.scale();
        let clip = painter.current_clip().intersect(rect);
        if clip.is_empty() {
            return;
        }

        let geom = self.prepare(doc, rect, viewport, scale, atlas, rasterizer);
        self.last_rect = rect;
        self.last_scale = scale;
        self.last_geom = geom;
        self.sync_height_table(doc, geom, theme, atlas, rasterizer);

        painter.push_clip(rect);
        painter.fill_rect(clip, theme.surface);

        let total_lines = doc.editable_line_count().max(1);
        if viewport.scroll_top_line >= total_lines {
            viewport.scroll_top_line = total_lines - 1;
            viewport.scroll_sub_y_px = 0.0;
        }
        doc.prepare_syntax_to(viewport.scroll_top_line);

        let top_pad_origin = if viewport.scroll_top_line == 0 {
            px(TOP_CANVAS_PAD_PT, scale) as f32
        } else {
            0.0
        };
        let mut y = rect.y as f32 + top_pad_origin - viewport.scroll_sub_y_px;
        let mut line_idx = viewport.scroll_top_line;
        let mut caret_rect_out = PixelRect::ZERO;
        let extra_cursors = viewport.extra_cursors.clone();
        let rebuild_controls = clip.w >= rect.w / 2 && clip.h >= rect.h / 2;
        if rebuild_controls {
            self.visible_lines_rendered.clear();
            self.interactive_rects.clear();
            self.controls_doc_gen = doc.generation();
        }
        let hovered_control = self.hovered_control;
        let copied_code_block = self.copied_code_block;

        // Collect all selection byte ranges once for fast per-line overlap checks.
        let mut sel_ranges: Vec<(u64, u64)> = Vec::new();
        if anchor != caret {
            sel_ranges.push((anchor.min(caret), anchor.max(caret)));
        }
        for &(ea, ec) in &extra_cursors {
            if ea != ec {
                sel_ranges.push((ea.min(ec), ea.max(ec)));
            }
        }
        let hairline = (1.0 * scale).round().max(1.0) as i32;

        while line_idx < total_lines && y < rect.bottom() as f32 + 2.0 {
            let laid = self.layout_line(
                doc,
                line_idx,
                geom,
                anchor,
                caret,
                &extra_cursors,
                is_focused_pane,
                theme,
                atlas,
                rasterizer,
            );
            if laid.collapsed || laid.total_height <= 0.0 {
                line_idx += 1;
                continue;
            }
            let line_top = y;
            let line_bot = y + laid.total_height;
            let open_code_line = match &laid.decoration {
                LineDecoration::CodeCard { block, .. } => *block,
                _ => None,
            };
            if rebuild_controls {
                self.visible_lines_rendered
                    .push((line_idx, line_top, line_bot, open_code_line));
            }

            if line_bot >= clip.y as f32 && line_top <= clip.bottom() as f32 {
                let line_text = doc.line_content(line_idx).unwrap_or_default();
                let (ls, le, _) = doc.line_byte_range(line_idx).unwrap_or((0, 0, 0));

                // 1. Block decorations (backgrounds, code cards + Wrap/Copy pills, table grid + micro-bar,
                //    blockquote bars, rules, checkboxes).
                let mut line_controls = Vec::new();
                let scroll_x_for_block = open_code_line
                    .and_then(|ol| self.code_scroll_x.get(&ol).copied())
                    .unwrap_or(0.0);
                draw_line_decoration(
                    painter,
                    doc,
                    line_idx,
                    &laid,
                    line_top,
                    geom,
                    hairline,
                    hovered_control,
                    copied_code_block,
                    scroll_x_for_block,
                    if rebuild_controls {
                        Some(&mut line_controls)
                    } else {
                        None
                    },
                    theme,
                    atlas,
                    rasterizer,
                );
                if rebuild_controls && !line_controls.is_empty() {
                    self.interactive_rects.extend(line_controls);
                }

                // Clip unwrapped code-block body cleanly inside card borders so horizontal scroll never bleeds.
                let clip_unwrapped_code = matches!(
                    laid.decoration,
                    LineDecoration::CodeCard {
                        is_open: false,
                        is_close: false,
                        wrapped: false,
                        ..
                    }
                );
                if clip_unwrapped_code {
                    let pad_x = px(12.0, scale);
                    let card_clip = PixelRect::new(
                        geom.col_x.round() as i32 + pad_x,
                        line_top.floor() as i32,
                        (geom.col_w.round() as i32 - pad_x * 2).max(4),
                        laid.total_height.ceil() as i32 + 2,
                    );
                    painter.push_clip(card_clip);
                }

                // 2. Search match highlights on this line.
                for (mi, m) in search_matches.iter().enumerate() {
                    if m.end <= ls || m.start >= le {
                        continue;
                    }
                    let rs = m.start.saturating_sub(ls) as usize;
                    let re = m.end.saturating_sub(ls).min(le - ls) as usize;
                    let col = if active_match == Some(mi) {
                        theme.search_match_active
                    } else {
                        theme.search_match
                    };
                    paint_byte_range_highlight(
                        painter, &laid, &line_text, line_top, rs, re, col, atlas, rasterizer,
                    );
                }

                // 3. Selection highlights on this line.
                for &(ss, se) in &sel_ranges {
                    if se <= ls || ss > le {
                        continue;
                    }
                    let rs = ss.saturating_sub(ls).min(le - ls) as usize;
                    let re = se.saturating_sub(ls).min(le - ls) as usize;
                    paint_byte_range_highlight(
                        painter,
                        &laid,
                        &line_text,
                        line_top,
                        rs,
                        re,
                        theme.selection,
                        atlas,
                        rasterizer,
                    );
                }

                // 4. Text runs + hanging prefixes.
                for row in &laid.visual_rows {
                    let baseline_y = line_top + row.y_offset + row.baseline_offset;
                    if let Some(ref hp) = row.hanging_prefix {
                        painter.draw_text_ui(
                            hp.x,
                            baseline_y,
                            slice(&line_text, hp.byte_start, hp.byte_end),
                            FontStyle::Mono,
                            hp.font_px,
                            theme.text_muted,
                            atlas,
                            rasterizer,
                        );
                    }
                    for run in &row.runs {
                        if run.collapsed
                            || (run.display_text.is_none() && run.byte_end <= run.byte_start)
                        {
                            continue;
                        }
                        if let Some(g) = run.grid {
                            // Code text: paint cluster-by-cluster on the shared monospace grid.
                            let styled = [StyledCodeRun {
                                byte_start: run.byte_start,
                                byte_end: run.byte_end,
                                style: run.style,
                                color: run.color,
                            }];
                            draw_code_runs(
                                painter,
                                run.x - g.col as f32 * g.cell_w,
                                baseline_y,
                                &line_text,
                                &styled,
                                g.col as usize,
                                run.font_px,
                                g.cell_w,
                                g.tab_width as usize,
                                atlas,
                                rasterizer,
                            );
                            continue;
                        }
                        let text = run
                            .display_text
                            .unwrap_or_else(|| slice(&line_text, run.byte_start, run.byte_end));
                        let pad = if run.bg_pill {
                            let p = px(3.0, scale) as f32;
                            let pill_rect = PixelRect::new(
                                run.x.floor() as i32,
                                (line_top + row.y_offset + px(2.0, scale) as f32).floor() as i32,
                                run.width.ceil().max(4.0) as i32,
                                (row.height - px(4.0, scale) as f32).max(10.0).ceil() as i32,
                            );
                            painter.fill_rounded_rect(pill_rect, 3.0 * scale, theme.current_line);
                            painter.stroke_rounded_rect(
                                pill_rect,
                                3.0 * scale,
                                (1.0 * scale).max(1.0),
                                theme.border_subtle,
                            );
                            p
                        } else {
                            0.0
                        };

                        painter.draw_text_ui(
                            run.x + pad,
                            baseline_y,
                            text,
                            run.style,
                            run.font_px,
                            run.color,
                            atlas,
                            rasterizer,
                        );

                        if run.underline {
                            let uy = (baseline_y + px(2.0, scale) as f32).round();
                            painter.draw_line(
                                run.x,
                                uy,
                                run.x + run.width,
                                uy,
                                (1.0 * scale).max(1.0),
                                theme.border_control,
                            );
                        }
                        if run.strikethrough {
                            let sy = (baseline_y - run.font_px * 0.30).round();
                            painter.draw_line(
                                run.x,
                                sy,
                                run.x + run.width,
                                sy,
                                (1.0 * scale).max(1.0),
                                run.color,
                            );
                        }
                    }
                }

                // 5. Primary caret + IME preedit + extra carets on this line.
                if is_focused_pane {
                    let paint_caret_at = |painter: &mut Painter,
                                          off: u64,
                                          is_primary: bool,
                                          atlas: &mut GlyphAtlas,
                                          rasterizer: &mut dyn GlyphRasterizer|
                     -> Option<PixelRect> {
                        if off < ls || off > le {
                            return None;
                        }
                        let col_b = (off - ls) as usize;
                        let (cx, ry, rh, block_w) = caret_pos_in_laid_line(
                            &laid, &line_text, col_b, geom, atlas, rasterizer,
                        );
                        let cy = line_top + ry;
                        let cw = if viewport.block_caret {
                            block_w.ceil().max(px(7.0, scale) as f32) as i32
                        } else {
                            (1.75 * scale).round().max(2.0) as i32
                        };
                        let cr = PixelRect::new(
                            cx.floor() as i32,
                            (cy + px(1.0, scale) as f32).floor() as i32,
                            cw,
                            (rh - px(2.0, scale) as f32).max(10.0).ceil() as i32,
                        );
                        if caret_visible {
                            let col = if viewport.block_caret {
                                theme.text.with_alpha(150)
                            } else {
                                theme.text
                            };
                            painter.fill_rect(cr, col);
                        }
                        if is_primary {
                            if let Some(ime_comp) = ime {
                                if !ime_comp.preedit.is_empty() {
                                    let pw = measure_str_width(
                                        &ime_comp.preedit,
                                        FontStyle::Ui,
                                        geom.body_px,
                                        atlas,
                                        rasterizer,
                                    );
                                    let bm = atlas.metrics(rasterizer, FontStyle::Ui, geom.body_px);
                                    let bg = PixelRect::new(
                                        cr.x,
                                        cr.y,
                                        pw.ceil().max(4.0) as i32,
                                        cr.h,
                                    );
                                    painter.fill_rect(bg, theme.current_line);
                                    painter.draw_text_ui(
                                        cr.x as f32,
                                        cy + bm.ascent + px(2.0, scale) as f32,
                                        &ime_comp.preedit,
                                        FontStyle::Ui,
                                        geom.body_px,
                                        theme.text,
                                        atlas,
                                        rasterizer,
                                    );
                                    painter.draw_line(
                                        bg.x as f32,
                                        (bg.bottom() - 1) as f32,
                                        bg.right() as f32,
                                        (bg.bottom() - 1) as f32,
                                        (1.0 * scale).max(1.0),
                                        theme.text,
                                    );
                                }
                            }
                        }
                        Some(cr)
                    };

                    if let Some(cr) = paint_caret_at(painter, caret, true, atlas, rasterizer) {
                        caret_rect_out = cr;
                    }
                    for &(_, ec) in &extra_cursors {
                        let _ = paint_caret_at(painter, ec, false, atlas, rasterizer);
                    }
                }

                if clip_unwrapped_code {
                    painter.pop_clip();
                }
            }

            y = line_bot;
            line_idx += 1;
        }

        // Preserve `last_caret_rect` during partial dirty-rect redraws when caret wasn't in `clip`.
        if !caret_rect_out.is_empty() {
            viewport.last_caret_rect = caret_rect_out;
        } else if clip == rect {
            viewport.last_caret_rect = PixelRect::ZERO;
        }

        // Paint quiet vertical overlay scrollbar on the right edge of the pane.
        let cur_y = self.current_scroll_y(viewport, geom);
        self.scrollbar.update_and_draw(
            painter,
            rect,
            cur_y,
            rect.h as f32,
            self.height_total,
            theme,
        );

        painter.pop_clip();
    }
}

// ============================================================================
// Pure Layout & Painting Helpers
// ============================================================================

fn callout_color(kind: MdCalloutKind, theme: &Theme) -> Color {
    match kind {
        MdCalloutKind::Note | MdCalloutKind::Tip | MdCalloutKind::Important => theme.state_info,
        MdCalloutKind::Warning | MdCalloutKind::Caution => theme.state_danger,
    }
}

/// Compute smart proportional column widths for a GFM table: compact columns (like `ID`) keep
/// their crisp natural width, while wider prose columns share remaining width proportionally.
#[allow(clippy::too_many_arguments)]
fn compute_table_col_widths(
    doc: &mut Document,
    tbl: &MdTableInfo,
    ncols: usize,
    geom: ColumnGeometry,
    font_px: f32,
    cell_pad_x: f32,
    atlas: &mut GlyphAtlas,
    rasterizer: &mut dyn GlyphRasterizer,
) -> Vec<f32> {
    let min_col = (px(46.0, geom.scale) as f32).min(geom.col_w / (ncols as f32));
    let mut nat = vec![min_col; ncols];
    let scan_end = tbl.end_line.min(tbl.start_line + 64);
    for l in tbl.start_line..=scan_end {
        if l == tbl.sep_line {
            continue;
        }
        let Some(row_text) = doc.line_content(l) else {
            continue;
        };
        let style = if l == tbl.start_line {
            FontStyle::UiBold
        } else {
            FontStyle::Ui
        };
        let cells = parse_table_cells(&row_text);
        for (c, cell) in cells.iter().enumerate().take(ncols) {
            let s = &row_text[cell.content_start..cell.content_end];
            // Cap measured contribution per cell at `col_w` so one huge rationale cell doesn't crush sibling columns.
            let w = (measure_str_width(s, style, font_px, atlas, rasterizer) + cell_pad_x * 2.4)
                .min(geom.col_w * 0.65);
            if w > nat[c] {
                nat[c] = w;
            }
        }
    }

    let sum_nat: f32 = nat.iter().sum();
    if sum_nat <= 0.0 {
        return vec![geom.col_w / (ncols as f32); ncols];
    }
    if sum_nat <= geom.col_w {
        // Expand gracefully to fill the full column width while preserving relative proportions.
        let extra = geom.col_w - sum_nat;
        return nat
            .iter()
            .map(|&w| w + extra * (w / sum_nat))
            .collect();
    }

    // Overflowing table: lock compact columns (`nat <= fair_share`) at their exact natural width,
    // then distribute the remaining width proportionally across the wide columns!
    let fair = geom.col_w / (ncols as f32);
    let mut widths = vec![0.0f32; ncols];
    let mut fixed_sum = 0.0f32;
    let mut flex_nat_sum = 0.0f32;
    for c in 0..ncols {
        if nat[c] <= fair {
            widths[c] = nat[c];
            fixed_sum += nat[c];
        } else {
            flex_nat_sum += nat[c];
        }
    }
    let rem = (geom.col_w - fixed_sum).max(min_col);
    for c in 0..ncols {
        if widths[c] == 0.0 {
            let share = if flex_nat_sum > 0.0 {
                nat[c] / flex_nat_sum
            } else {
                1.0 / (ncols as f32)
            };
            widths[c] = (rem * share).max(min_col);
        }
    }
    // Normalize final sum exactly to `geom.col_w` so right border aligns pixel-perfectly.
    let final_sum: f32 = widths.iter().sum();
    if final_sum > 0.0 {
        let scale_f = geom.col_w / final_sum;
        for w in &mut widths {
            *w *= scale_f;
        }
    }
    widths
}

/// Apply journaled line `edits` to the per-line height tables, leaving placeholder entries for
/// the edited lines. Returns the dirty span `[lo, hi)` in post-edit coordinates, or `None` when
/// the edits do not fit the tables (the caller then rebuilds).
fn splice_line_edits(
    heights: &mut Vec<f32>,
    states: &mut Vec<LexState>,
    edits: &[LineEdit],
) -> Option<(usize, usize)> {
    let mut dirty: Option<(usize, usize)> = None;
    for e in edits {
        let old_end = e.first.checked_add(e.old_lines)?;
        if old_end > heights.len() {
            return None;
        }
        heights.splice(e.first..old_end, std::iter::repeat_n(0.0, e.new_lines));
        states.splice(e.first..old_end, std::iter::repeat_n(LexState::NORMAL, e.new_lines));
        let new_end = e.first + e.new_lines;
        dirty = Some(match dirty {
            None => (e.first, new_end),
            Some((lo, hi)) => {
                let hi = if hi >= old_end { hi - e.old_lines + e.new_lines } else { hi };
                (lo.min(e.first), hi.max(new_end))
            }
        });
    }
    Some(dirty.unwrap_or((0, 0)))
}

/// Where line `line` ends up after `edits`; a line inside a replaced span maps to that span's
/// last line (the furthest it can have moved).
fn map_line_through_edits(mut line: usize, edits: &[LineEdit]) -> usize {
    for e in edits {
        if line >= e.first + e.old_lines {
            line = line + e.new_lines - e.old_lines;
        } else if line >= e.first {
            line = e.first + e.new_lines - 1;
        }
    }
    line
}

/// Whether `line`'s layout can depend on its neighbours' text: table rows (column widths and
/// the separator) and blockquote rows (callout headers). Deliberately loose: a false positive
/// only re-measures a line that didn't need it.
fn joins_neighbours(doc: &mut Document, line: usize) -> bool {
    doc.line_content(line).is_some_and(|t| t.contains('|') || t.trim_start().starts_with('>'))
}

fn detect_enclosing_callout(doc: &mut Document, line_idx: usize) -> Option<MdCalloutKind> {
    let min_l = line_idx.saturating_sub(24);
    let mut l = line_idx;
    while l > min_l {
        l -= 1;
        let state = doc.line_syntax_start_state(l);
        if is_in_markdown_code_fence(state) {
            return None;
        }
        let text = doc.line_content(l)?;
        match classify_markdown_line(&text, state) {
            MdBlockKind::Blockquote {
                callout_header: Some((kind, _)),
                ..
            } => return Some(kind),
            MdBlockKind::Blockquote { .. } => continue,
            _ => return None,
        }
    }
    None
}

fn measure_str_width(
    s: &str,
    style: FontStyle,
    font_px: f32,
    atlas: &mut GlyphAtlas,
    rasterizer: &mut dyn GlyphRasterizer,
) -> f32 {
    Painter::measure_text_ui(s, style, font_px, atlas, rasterizer)
}

#[allow(clippy::too_many_arguments)]
fn prepend_inline_muted_prefix(
    rows: &mut [VisualRow],
    line: &str,
    prefix_end: usize,
    content_x: f32,
    mono_px: f32,
    muted: Color,
    atlas: &mut GlyphAtlas,
    rasterizer: &mut dyn GlyphRasterizer,
) {
    if prefix_end == 0 {
        return;
    }
    if let Some(first) = rows.first_mut() {
        let pw = measure_str_width(&line[..prefix_end], FontStyle::Mono, mono_px, atlas, rasterizer);
        for r in &mut first.runs {
            r.x += pw;
        }
        first.runs.insert(
            0,
            VisualRun {
                x: content_x,
                width: pw,
                byte_start: 0,
                byte_end: prefix_end,
                style: FontStyle::Mono,
                font_px: mono_px,
                color: muted,
                bg_pill: false,
                strikethrough: false,
                underline: false,
                link_url: None,
                display_text: None,
                collapsed: false,
                grid: None,
            },
        );
        first.byte_start = 0;
    }
}

#[allow(clippy::too_many_arguments)]
fn build_inline_runs_single_line(
    line: &str,
    from: usize,
    to: usize,
    base_style: FontStyle,
    font_px: f32,
    base_color: Color,
    active: &LineActiveRanges,
    geom: ColumnGeometry,
    theme: &Theme,
    atlas: &mut GlyphAtlas,
    rasterizer: &mut dyn GlyphRasterizer,
) -> Vec<VisualRun> {
    let mut out = Vec::new();
    let end = to.min(line.len());
    let start = from.min(end);
    if start >= end {
        return out;
    }
    let spans = parse_inline_spans(&line[..end], start);
    let mut pos = start;

    let push_plain = |out: &mut Vec<VisualRun>,
                      s: usize,
                      e: usize,
                      atlas: &mut GlyphAtlas,
                      rasterizer: &mut dyn GlyphRasterizer| {
        if e > s {
            let w = measure_str_width(&line[s..e], base_style, font_px, atlas, rasterizer);
            out.push(VisualRun {
                x: 0.0,
                width: w,
                byte_start: s,
                byte_end: e,
                style: base_style,
                font_px,
                color: base_color,
                bg_pill: false,
                strikethrough: false,
                underline: false,
                link_url: None,
                display_text: None,
                collapsed: false,
                grid: None,
            });
        }
    };

    for sp in spans {
        if sp.raw_start < pos || sp.raw_end > end {
            continue;
        }
        push_plain(&mut out, pos, sp.raw_start, atlas, rasterizer);
        let revealed = active.touches_span(sp.raw_start, sp.raw_end);

        // Leading syntax delimiter (`**`, `*`, `` ` ``, `[`, `~~`).
        if sp.content_start > sp.raw_start {
            let ds = sp.raw_start;
            let de = sp.content_start;
            if revealed {
                let w = measure_str_width(&line[ds..de], FontStyle::Mono, geom.mono_px, atlas, rasterizer);
                out.push(VisualRun {
                    x: 0.0,
                    width: w,
                    byte_start: ds,
                    byte_end: de,
                    style: FontStyle::Mono,
                    font_px: geom.mono_px,
                    color: theme.text_muted,
                    bg_pill: false,
                    strikethrough: false,
                    underline: false,
                    link_url: None,
                    display_text: None,
                    collapsed: false,
                    grid: None,
                });
            } else {
                out.push(VisualRun {
                    x: 0.0,
                    width: 0.0,
                    byte_start: ds,
                    byte_end: de,
                    style: base_style,
                    font_px,
                    color: theme.text_muted,
                    bg_pill: false,
                    strikethrough: false,
                    underline: false,
                    link_url: None,
                    display_text: None,
                    collapsed: true,
                    grid: None,
                });
            }
        }

        // Styled inner content.
        let (c_style, c_px, c_col, bg_pill, strike, underline, link_url) = match sp.kind {
            MdInlineKind::Bold => (FontStyle::UiBold, font_px, base_color, false, false, false, None),
            MdInlineKind::Italic => {
                let st = if base_style == FontStyle::UiBold {
                    FontStyle::UiBoldItalic
                } else {
                    FontStyle::UiItalic
                };
                (st, font_px, base_color, false, false, false, None)
            }
            MdInlineKind::BoldItalic => (
                FontStyle::UiBoldItalic,
                font_px,
                base_color,
                false,
                false,
                false,
                None,
            ),
            MdInlineKind::Strikethrough => (
                base_style,
                font_px,
                theme.text_muted,
                false,
                true,
                false,
                None,
            ),
            MdInlineKind::Code => (
                FontStyle::Mono,
                font_px * 0.88,
                theme.text,
                !revealed,
                false,
                false,
                None,
            ),
            MdInlineKind::Escape => (base_style, font_px, base_color, false, false, false, None),
            MdInlineKind::Link { url_start, url_end } => (
                base_style,
                font_px,
                theme.text,
                false,
                false,
                true,
                Some((url_start, url_end)),
            ),
        };
        if sp.content_end > sp.content_start {
            // Allow nested inline `` `code` `` pills inside `**bold**` / `*italic*` / `[link](url)`.
            if !revealed
                && !matches!(sp.kind, MdInlineKind::Code | MdInlineKind::Escape)
                && line[sp.content_start..sp.content_end].contains(['`', '\\'])
            {
                let mut inner = build_inline_runs_single_line(
                    line,
                    sp.content_start,
                    sp.content_end,
                    c_style,
                    c_px,
                    c_col,
                    active,
                    geom,
                    theme,
                    atlas,
                    rasterizer,
                );
                for r in &mut inner {
                    if strike {
                        r.strikethrough = true;
                    }
                    if underline {
                        r.underline = true;
                    }
                    if link_url.is_some() {
                        r.link_url = link_url;
                    }
                }
                out.extend(inner);
            } else {
                let pad = if bg_pill {
                    px(6.0, geom.scale) as f32
                } else {
                    0.0
                };
                let w = measure_str_width(
                    &line[sp.content_start..sp.content_end],
                    c_style,
                    c_px,
                    atlas,
                    rasterizer,
                ) + pad;
                out.push(VisualRun {
                    x: 0.0,
                    width: w,
                    byte_start: sp.content_start,
                    byte_end: sp.content_end,
                    style: c_style,
                    font_px: c_px,
                    color: c_col,
                    bg_pill,
                    strikethrough: strike,
                    underline,
                    link_url,
                    display_text: None,
                    collapsed: false,
                    grid: None,
                });
            }
        }

        // Trailing syntax delimiter (`**`, `*`, `` ` ``, `](url)`, `~~`).
        if sp.raw_end > sp.content_end {
            let ds = sp.content_end;
            let de = sp.raw_end;
            if revealed {
                let w = measure_str_width(&line[ds..de], FontStyle::Mono, geom.mono_px, atlas, rasterizer);
                out.push(VisualRun {
                    x: 0.0,
                    width: w,
                    byte_start: ds,
                    byte_end: de,
                    style: FontStyle::Mono,
                    font_px: geom.mono_px,
                    color: theme.text_muted,
                    bg_pill: false,
                    strikethrough: false,
                    underline: false,
                    link_url: None,
                    display_text: None,
                    collapsed: false,
                    grid: None,
                });
            } else {
                out.push(VisualRun {
                    x: 0.0,
                    width: 0.0,
                    byte_start: ds,
                    byte_end: de,
                    style: base_style,
                    font_px,
                    color: theme.text_muted,
                    bg_pill: false,
                    strikethrough: false,
                    underline: false,
                    link_url: None,
                    display_text: None,
                    collapsed: true,
                    grid: None,
                });
            }
        }
        pos = sp.raw_end;
    }

    push_plain(&mut out, pos, end, atlas, rasterizer);
    out
}

/// Font size of the code-card header label and of revealed fence text.
#[inline]
fn fence_tag_px(scale: f32) -> f32 {
    10.5 * scale
}

/// Visible width of a code card's text area (column minus 14pt insets on both sides).
#[inline]
fn code_inner_width(geom: ColumnGeometry) -> f32 {
    (geom.col_w - px(28.0, geom.scale) as f32).max(40.0)
}

/// Width of the widest line of the fenced code block opened at `open_line` on the code grid
/// (plus one cell for an end-of-line caret), capped at 512 body lines.
fn code_block_content_width(doc: &mut Document, open_line: usize, geom: ColumnGeometry) -> f32 {
    let Some(info) = detect_code_block_at(doc, open_line) else {
        return 0.0;
    };
    let body_start = info.open_line + 1;
    let body_end = info
        .close_line
        .unwrap_or_else(|| doc.editable_line_count())
        .min(body_start + 512);
    let max_cols = (body_start..body_end)
        .filter_map(|l| doc.line_content(l))
        .map(|t| text_cells(&t, 0, geom.tab_width))
        .max()
        .unwrap_or(0);
    (max_cols + 1) as f32 * geom.mono_cell_w
}

/// Paint a quiet Build Useful inline action pill (used for code `Unwrap`/`Wrap`/`Copy` and
/// table `+ Row`/`+ Col`/`Raw`/`Table`) right-aligned ending at `right_x`, returning the pill's
/// `PixelRect` and the new `right_x` for the next pill to its left.
#[allow(clippy::too_many_arguments)]
fn draw_quiet_action_pill(
    painter: &mut Painter,
    label: &str,
    right_x: i32,
    center_y: f32,
    scale: f32,
    hovered: bool,
    success: bool,
    theme: &Theme,
    atlas: &mut GlyphAtlas,
    rasterizer: &mut dyn GlyphRasterizer,
) -> (PixelRect, i32) {
    let font_px = 10.5 * scale;
    let tm = atlas.metrics(rasterizer, FontStyle::Ui, font_px);
    let tw = measure_str_width(label, FontStyle::Ui, font_px, atlas, rasterizer);
    let pad_x = px(6.0, scale);
    let pill_h = px(18.0, scale).max((tm.line_height as i32 + px(4.0, scale)).max(16));
    let pill_w = tw.ceil() as i32 + pad_x * 2;
    let rect = PixelRect::new(
        right_x - pill_w,
        (center_y - pill_h as f32 * 0.5).round() as i32,
        pill_w,
        pill_h,
    );
    let rad = 3.0 * scale;
    if hovered {
        painter.fill_rounded_rect(rect, rad, theme.surface);
        painter.stroke_rounded_rect(rect, rad, (1.0 * scale).max(1.0), theme.border_control);
    }
    let ink = if success {
        theme.state_success
    } else if hovered {
        theme.text
    } else {
        theme.text_muted
    };
    let base_y = rect.y as f32 + (rect.h as f32 + tm.ascent - tm.descent) * 0.5;
    painter.draw_text_ui(
        (rect.x + pad_x) as f32,
        base_y,
        label,
        FontStyle::Ui,
        font_px,
        ink,
        atlas,
        rasterizer,
    );
    (rect, rect.x - px(4.0, scale))
}

#[allow(clippy::too_many_arguments)]
fn draw_line_decoration(
    painter: &mut Painter,
    doc: &mut Document,
    line_idx: usize,
    laid: &LaidOutLine,
    line_top: f32,
    geom: ColumnGeometry,
    hairline: i32,
    hovered_control: Option<MarkdownHitKind>,
    copied_code_block: Option<usize>,
    code_scroll_x: f32,
    mut controls_out: Option<&mut Vec<(PixelRect, MarkdownHitKind)>>,
    theme: &Theme,
    atlas: &mut GlyphAtlas,
    rasterizer: &mut dyn GlyphRasterizer,
) {
    let scale = geom.scale;
    match &laid.decoration {
        LineDecoration::None => {}
        LineDecoration::HeadingRule => {
            let y = (line_top + laid.total_height - px(4.0, scale) as f32).round() as i32;
            painter.fill_rect(
                PixelRect::new(geom.col_x.round() as i32, y, geom.col_w.round() as i32, hairline),
                theme.border_subtle,
            );
        }
        LineDecoration::HorizontalRule => {
            let y = (line_top + laid.total_height * 0.5).round() as i32;
            painter.fill_rect(
                PixelRect::new(geom.col_x.round() as i32, y, geom.col_w.round() as i32, hairline),
                theme.border_subtle,
            );
        }
        LineDecoration::Bullet { x, cy_offset, depth } => {
            let cy = line_top + *cy_offset;
            let sz = px(5.0, scale).max(4);
            let r = PixelRect::new(
                (*x - sz as f32 * 0.5).round() as i32,
                (cy - sz as f32 * 0.5).round() as i32,
                sz,
                sz,
            );
            match depth % 3 {
                0 => painter.fill_rounded_rect(r, sz as f32 * 0.5, theme.text_muted),
                1 => painter.stroke_rounded_rect(
                    r,
                    sz as f32 * 0.5,
                    (1.2 * scale).max(1.0),
                    theme.text_muted,
                ),
                _ => painter.fill_rect(r, theme.text_muted),
            }
        }
        LineDecoration::OrderedNum {
            x,
            baseline_offset,
            text,
            font_px,
        } => {
            painter.draw_text_ui(
                *x,
                line_top + *baseline_offset,
                text,
                FontStyle::Ui,
                *font_px,
                theme.text_muted,
                atlas,
                rasterizer,
            );
        }
        LineDecoration::Checkbox {
            x,
            y_offset,
            size,
            checked,
        } => {
            let box_rect = PixelRect::new(
                x.round() as i32,
                (line_top + *y_offset).round() as i32,
                size.round() as i32,
                size.round() as i32,
            );
            let hit_pad = px(4.0, scale);
            let hit_rect = PixelRect::new(
                box_rect.x - hit_pad,
                box_rect.y - hit_pad,
                box_rect.w + hit_pad * 2,
                box_rect.h + hit_pad * 2,
            );
            let kind = MarkdownHitKind::Checkbox { line: line_idx };
            let hovered = hovered_control == Some(kind);
            if let Some(ref mut out) = controls_out {
                out.push((hit_rect, kind));
            }

            let rad = 3.0 * scale;
            if *checked {
                painter.fill_rounded_rect(box_rect, rad, theme.text);
                // Crisp checkmark stroke in surface ink.
                let x0 = box_rect.x as f32 + box_rect.w as f32 * 0.24;
                let y0 = box_rect.y as f32 + box_rect.h as f32 * 0.53;
                let x1 = box_rect.x as f32 + box_rect.w as f32 * 0.44;
                let y1 = box_rect.y as f32 + box_rect.h as f32 * 0.74;
                let x2 = box_rect.x as f32 + box_rect.w as f32 * 0.78;
                let y2 = box_rect.y as f32 + box_rect.h as f32 * 0.30;
                let thick = (1.5 * scale).max(1.2);
                painter.draw_line(x0, y0, x1, y1, thick, theme.surface);
                painter.draw_line(x1, y1, x2, y2, thick, theme.surface);
            } else {
                painter.fill_rounded_rect(box_rect, rad, theme.surface);
                painter.stroke_rounded_rect(
                    box_rect,
                    rad,
                    (1.25 * scale).max(1.0),
                    if hovered {
                        theme.text
                    } else {
                        theme.border_control
                    },
                );
            }
        }
        LineDecoration::Blockquote { bar_xs, callout } => {
            let y0 = line_top.floor() as i32;
            let h = laid.total_height.ceil() as i32;
            if let Some((ck, is_header)) = *callout {
                let card_rect = PixelRect::new(
                    geom.col_x.round() as i32,
                    y0,
                    geom.col_w.round() as i32,
                    h,
                );
                painter.fill_rect(card_rect, theme.page);
                let accent = callout_color(ck, theme);
                let bar_w = px(3.0, scale).max(2);
                painter.fill_rect(PixelRect::new(card_rect.x, y0, bar_w, h), accent);
                if is_header {
                    painter.fill_rect(
                        PixelRect::new(card_rect.x, y0, card_rect.w, hairline),
                        theme.border_subtle,
                    );
                }
            } else {
                let bar_w = px(2.0, scale).max(2);
                for &bx in bar_xs {
                    painter.fill_rect(
                        PixelRect::new(bx.round() as i32, y0, bar_w, h),
                        theme.border_control,
                    );
                }
            }
        }
        LineDecoration::CodeCard {
            block,
            is_open,
            is_close,
            label,
            wrapped,
        } => {
            let x = geom.col_x.round() as i32;
            let w = geom.col_w.round() as i32;
            let top_y = (line_top + laid.top_pad).floor() as i32;
            let bot_y = (line_top + laid.total_height - laid.bottom_pad).ceil() as i32;
            let h = (bot_y - top_y).max(1);
            painter.fill_rect(PixelRect::new(x, top_y, w, h), theme.page);
            // Left & right hairline edges of the continuous code card.
            painter.fill_rect(PixelRect::new(x, top_y, hairline, h), theme.border_subtle);
            painter.fill_rect(PixelRect::new(x + w - hairline, top_y, hairline, h), theme.border_subtle);
            if *is_open {
                painter.fill_rect(PixelRect::new(x, top_y, w, hairline), theme.border_subtle);
            }
            if let (true, Some(ol)) = (*is_open, *block) {
                // Header bar: quiet language label, divider, and right-aligned Wrap / Copy actions.
                let header_cy = top_y as f32 + h as f32 * 0.5;
                if let Some(lang_tag) = label {
                    let tag_px = fence_tag_px(scale);
                    let tm = atlas.metrics(rasterizer, FontStyle::Mono, tag_px);
                    painter.draw_text_ui(
                        (x + px(14.0, scale)) as f32,
                        header_cy + (tm.ascent - tm.descent) * 0.5,
                        lang_tag,
                        FontStyle::Mono,
                        tag_px,
                        theme.text_muted,
                        atlas,
                        rasterizer,
                    );
                }
                painter.fill_rect(
                    PixelRect::new(x + hairline, bot_y - hairline, (w - hairline * 2).max(0), hairline),
                    theme.border_subtle.with_alpha(140),
                );
                let copy_kind = MarkdownHitKind::CodeCopy { open_line: ol };
                let wrap_kind = MarkdownHitKind::CodeToggleWrap { open_line: ol };
                let is_copied = copied_code_block == Some(ol);
                let (copy_rect, next_right) = draw_quiet_action_pill(
                    painter,
                    if is_copied { "Copied" } else { "Copy" },
                    x + w - px(8.0, scale),
                    header_cy,
                    scale,
                    hovered_control == Some(copy_kind),
                    is_copied,
                    theme,
                    atlas,
                    rasterizer,
                );
                let (wrap_rect, _) = draw_quiet_action_pill(
                    painter,
                    if *wrapped { "Unwrap" } else { "Wrap" },
                    next_right,
                    header_cy,
                    scale,
                    hovered_control == Some(wrap_kind),
                    false,
                    theme,
                    atlas,
                    rasterizer,
                );
                if let Some(ref mut out) = controls_out {
                    out.push((wrap_rect, wrap_kind));
                    out.push((copy_rect, copy_kind));
                }
            }
            if *is_close {
                // Thin horizontal position indicator under an unwrapped block that overflows.
                if let (false, Some(ol)) = (*wrapped, *block) {
                    let inner_w = code_inner_width(geom);
                    let content_w = code_block_content_width(doc, ol, geom);
                    let max_scroll = (content_w - inner_w).max(0.0);
                    if max_scroll > 1.0 {
                        let track_x = x + px(14.0, scale);
                        let track_w = (w - px(28.0, scale)).max(24);
                        let thumb_h = (2.5 * scale).round().max(2.0) as i32;
                        let thumb_y = bot_y - px(5.0, scale) - thumb_h;
                        let ratio = (inner_w / content_w).clamp(0.12, 0.92);
                        let thumb_w = ((track_w as f32) * ratio).round().max(24.0) as i32;
                        let frac = (code_scroll_x / max_scroll).clamp(0.0, 1.0);
                        let thumb_x = track_x + (((track_w - thumb_w) as f32) * frac).round() as i32;
                        painter.fill_rounded_rect(
                            PixelRect::new(thumb_x, thumb_y, thumb_w, thumb_h),
                            thumb_h as f32 * 0.5,
                            theme.border_control,
                        );
                    }
                }
                painter.fill_rect(PixelRect::new(x, bot_y - hairline, w, hairline), theme.border_subtle);
            }
        }
        LineDecoration::TableSeparator => {
            // Revealed `| --- |` row: same outer frame as the grid around it, quiet page tint.
            let x = geom.col_x.round() as i32;
            let w = geom.col_w.round() as i32;
            let y0 = line_top.floor() as i32;
            let h = laid.total_height.ceil() as i32;
            painter.fill_rect(PixelRect::new(x, y0, w, h), theme.page);
            painter.fill_rect(PixelRect::new(x, y0, hairline, h), theme.border_subtle);
            painter.fill_rect(PixelRect::new(x + w - hairline, y0, hairline, h), theme.border_subtle);
            painter.fill_rect(PixelRect::new(x, y0 + h - hairline, w, hairline), theme.border_subtle);
        }
        LineDecoration::FrontmatterSummary { entries } => {
            let strip_h = (laid.total_height - laid.bottom_pad).round() as i32;
            let r = PixelRect::new(
                geom.col_x.round() as i32,
                line_top.round() as i32,
                geom.col_w.round() as i32,
                strip_h.max(16),
            );
            painter.fill_rounded_rect(r, 4.0 * scale, theme.page);
            painter.stroke_rounded_rect(r, 4.0 * scale, (1.0 * scale).max(1.0), theme.border_subtle);
            let tag_px = 11.0 * scale;
            let tm = atlas.metrics(rasterizer, FontStyle::Ui, tag_px);
            let base_y = r.y as f32 + (r.h as f32 + tm.ascent - tm.descent) * 0.5;
            let summary = entries
                .iter()
                .take(4)
                .map(|(k, v)| {
                    if v.is_empty() {
                        k.clone()
                    } else {
                        format!("{k}: {v}")
                    }
                })
                .collect::<Vec<_>>()
                .join("  ·  ");
            painter.push_clip(PixelRect::new(
                r.x + px(10.0, scale),
                r.y,
                (r.w - px(20.0, scale)).max(0),
                r.h,
            ));
            painter.draw_text_ui(
                (r.x + px(10.0, scale)) as f32,
                base_y,
                &summary,
                FontStyle::Ui,
                tag_px,
                theme.text_muted,
                atlas,
                rasterizer,
            );
            painter.pop_clip();
        }
        LineDecoration::TableRow {
            table_start,
            is_header,
            is_last,
            show_controls,
            active_col,
            col_x,
            col_w,
            cells,
        } => {
            let x = col_x.round() as i32;
            let w = col_w.round() as i32;
            let y0 = (line_top + laid.top_pad).floor() as i32;
            let y1 = (line_top + laid.total_height - laid.bottom_pad).ceil() as i32;
            let h = (y1 - y0).max(1);
            let row_rect = PixelRect::new(x, y0, w, h);

            if *is_header {
                painter.fill_rect(row_rect, theme.page);
                painter.fill_rect(PixelRect::new(x, y0, w, hairline), theme.border_subtle);
            }

            // Quiet right-aligned `+ Row` / `+ Col` actions in the header's (always reserved)
            // top margin while the caret is in the table: appearing never shifts the grid.
            if *is_header && *show_controls {
                let bar_cy = line_top + laid.top_pad * 0.5;
                let col_kind = MarkdownHitKind::TableAddCol {
                    start_line: *table_start,
                };
                let row_kind = MarkdownHitKind::TableAddRow {
                    start_line: *table_start,
                };
                let (col_rect, rx) = draw_quiet_action_pill(
                    painter,
                    "+ Col",
                    x + w,
                    bar_cy,
                    scale,
                    hovered_control == Some(col_kind),
                    false,
                    theme,
                    atlas,
                    rasterizer,
                );
                let (row_rect, _) = draw_quiet_action_pill(
                    painter,
                    "+ Row",
                    rx,
                    bar_cy,
                    scale,
                    hovered_control == Some(row_kind),
                    false,
                    theme,
                    atlas,
                    rasterizer,
                );
                if let Some(ref mut out) = controls_out {
                    out.push((row_rect, row_kind));
                    out.push((col_rect, col_kind));
                }
            }

            // Outer left & right borders + internal column hairlines.
            painter.fill_rect(PixelRect::new(x, y0, hairline, h), theme.border_subtle);
            painter.fill_rect(
                PixelRect::new(x + w - hairline, y0, hairline, h),
                theme.border_subtle,
            );
            for cell in cells.iter().skip(1) {
                painter.fill_rect(
                    PixelRect::new(cell.x.round() as i32, y0, hairline, h),
                    theme.border_subtle,
                );
            }
            let bottom_col = if *is_header {
                theme.border_control
            } else {
                theme.border_subtle
            };
            painter.fill_rect(PixelRect::new(x, y1 - hairline, w, hairline), bottom_col);

            // Subtle neutral focus wash + 1px inner frame around the active cell being edited!
            if let Some(ac) = *active_col {
                if let Some(cell) = cells.get(ac) {
                    let cx = cell.x.round() as i32 + hairline;
                    let cw = (cell.width.round() as i32 - hairline * 2).max(2);
                    let cy = y0 + hairline;
                    let ch = (h - hairline * 2).max(2);
                    let cell_rect = PixelRect::new(cx, cy, cw, ch);
                    painter.fill_rect(cell_rect, theme.current_line.with_alpha(95));
                    painter.fill_rect(PixelRect::new(cx, cy, cw, hairline), theme.border_control);
                    painter.fill_rect(
                        PixelRect::new(cx, cy + ch - hairline, cw, hairline),
                        theme.border_control,
                    );
                    painter.fill_rect(PixelRect::new(cx, cy, hairline, ch), theme.border_control);
                    painter.fill_rect(
                        PixelRect::new(cx + cw - hairline, cy, hairline, ch),
                        theme.border_control,
                    );
                }
            }
            let _ = is_last;
        }
    }
}

/// Pixel X of byte `col_bytes` inside `row`, plus the advance of the cluster there.
fn x_for_byte_in_row(
    row: &VisualRow,
    line_text: &str,
    col_bytes: usize,
    content_x: f32,
    atlas: &mut GlyphAtlas,
    rasterizer: &mut dyn GlyphRasterizer,
) -> (f32, f32) {
    if let Some(ref hp) = row.hanging_prefix {
        if col_bytes < hp.byte_end {
            let clamped = snap_char_boundary(line_text, col_bytes).clamp(hp.byte_start, hp.byte_end);
            let pre = measure_str_width(
                slice(line_text, hp.byte_start, clamped),
                FontStyle::Mono,
                hp.font_px,
                atlas,
                rasterizer,
            );
            let next_w = grapheme_clusters(slice(line_text, clamped, hp.byte_end))
                .next()
                .map(|(_, cl)| {
                    atlas
                        .get_or_rasterize(rasterizer, FontStyle::Mono, hp.font_px, cl)
                        .advance
                })
                .unwrap_or(hp.font_px * 0.6);
            return (hp.x + pre, next_w);
        }
    }

    for run in &row.runs {
        if col_bytes <= run.byte_start {
            return (run.x, run.font_px * 0.55);
        }
        if col_bytes < run.byte_end {
            if run.collapsed {
                return (run.x, run.font_px * 0.55);
            }
            return run.x_at(line_text, snap_char_boundary(line_text, col_bytes), atlas, rasterizer);
        }
    }

    if let Some(last) = row.runs.last() {
        (last.x + last.width, last.font_px * 0.55)
    } else {
        (content_x, 8.0)
    }
}

fn find_table_cell_row<'a>(
    cells: &'a [TableCellLayout],
    col_bytes: usize,
    scale: f32,
) -> Option<(&'a VisualRow, f32)> {
    let cell = cells
        .iter()
        .find(|c| col_bytes >= c.cell_start && col_bytes <= c.cell_end)
        .or_else(|| cells.iter().rev().find(|c| col_bytes >= c.cell_start))
        .or_else(|| cells.first())?;
    let row = cell
        .rows
        .iter()
        .enumerate()
        .find(|(idx, r)| col_bytes <= r.byte_end || (*idx + 1 == cell.rows.len()))
        .map(|(_, r)| r)
        .or_else(|| cell.rows.last())?;
    let pad_x = px(10.0, scale) as f32;
    Some((row, cell.x + pad_x))
}

fn hit_test_laid_line_edge(
    laid: &LaidOutLine,
    line_text: &str,
    target_x: f32,
    from_top: bool,
    atlas: &mut GlyphAtlas,
    rasterizer: &mut dyn GlyphRasterizer,
) -> usize {
    if let LineDecoration::TableRow { ref cells, .. } = laid.decoration {
        let cell = cells
            .iter()
            .find(|c| target_x >= c.x && target_x < c.x + c.width)
            .or_else(|| {
                if cells.first().is_some_and(|c| target_x < c.x) {
                    cells.first()
                } else {
                    cells.last()
                }
            });
        if let Some(cell) = cell {
            let row = if from_top {
                cell.rows.first()
            } else {
                cell.rows.last()
            };
            if let Some(r) = row {
                return if r.runs.is_empty() {
                    cell.cell_start
                } else {
                    hit_test_row_x(r, line_text, target_x, atlas, rasterizer)
                };
            }
            return cell.cell_start;
        }
    }
    let row = if from_top {
        laid.visual_rows.first()
    } else {
        laid.visual_rows.last()
    };
    row.map(|r| hit_test_row_x(r, line_text, target_x, atlas, rasterizer))
        .unwrap_or(0)
}

fn caret_x_and_row_in_laid_line(
    laid: &LaidOutLine,
    line_text: &str,
    col_bytes: usize,
    geom: ColumnGeometry,
    atlas: &mut GlyphAtlas,
    rasterizer: &mut dyn GlyphRasterizer,
) -> (f32, usize) {
    if let LineDecoration::TableRow { ref cells, .. } = laid.decoration {
        if let Some((row, cell_cx)) = find_table_cell_row(cells, col_bytes, geom.scale) {
            let (x, _) = x_for_byte_in_row(row, line_text, col_bytes, cell_cx, atlas, rasterizer);
            return (x, 0);
        }
    }
    if laid.visual_rows.is_empty() {
        return (laid.content_x, 0);
    }
    let row_idx = laid
        .visual_rows
        .iter()
        .enumerate()
        .find(|(idx, r)| col_bytes < r.byte_end || (*idx + 1 == laid.visual_rows.len()))
        .map(|(i, _)| i)
        .unwrap_or(laid.visual_rows.len() - 1);
    let (x, _) = x_for_byte_in_row(
        &laid.visual_rows[row_idx],
        line_text,
        col_bytes,
        laid.content_x,
        atlas,
        rasterizer,
    );
    (x, row_idx)
}

fn caret_pos_in_laid_line(
    laid: &LaidOutLine,
    line_text: &str,
    col_bytes: usize,
    geom: ColumnGeometry,
    atlas: &mut GlyphAtlas,
    rasterizer: &mut dyn GlyphRasterizer,
) -> (f32, f32, f32, f32) {
    if let LineDecoration::TableRow { ref cells, .. } = laid.decoration {
        if let Some((row, cell_cx)) = find_table_cell_row(cells, col_bytes, geom.scale) {
            let (x, block_w) =
                x_for_byte_in_row(row, line_text, col_bytes, cell_cx, atlas, rasterizer);
            return (x, row.y_offset, row.height, block_w);
        }
    }
    if laid.visual_rows.is_empty() {
        return (
            laid.content_x,
            laid.top_pad,
            geom.body_line_h,
            geom.body_px * 0.55,
        );
    }
    let row_idx = laid
        .visual_rows
        .iter()
        .enumerate()
        .find(|(idx, r)| col_bytes < r.byte_end || (*idx + 1 == laid.visual_rows.len()))
        .map(|(i, _)| i)
        .unwrap_or(laid.visual_rows.len() - 1);
    let row = &laid.visual_rows[row_idx];
    let (x, block_w) =
        x_for_byte_in_row(row, line_text, col_bytes, laid.content_x, atlas, rasterizer);
    // Short rows (blank-line spacing, fence bars) still get a full-height caret, centred.
    let min_h = if row.runs.is_empty() { geom.body_line_h } else { geom.mono_line_h };
    let h = row.height.max(min_h);
    (x, row.y_offset - (h - row.height) * 0.5, h, block_w)
}

fn hit_test_runs_x(
    runs: &[VisualRun],
    line_text: &str,
    default_start: usize,
    default_end: usize,
    target_x: f32,
    atlas: &mut GlyphAtlas,
    rasterizer: &mut dyn GlyphRasterizer,
) -> usize {
    let mut visible_seen = false;
    for run in runs {
        if run.collapsed {
            continue;
        }
        visible_seen = true;
        if target_x <= run.x {
            return run.byte_start;
        }
        if target_x < run.x + run.width {
            return run.hit(line_text, target_x, atlas, rasterizer);
        }
    }
    if visible_seen {
        runs.iter()
            .rev()
            .find(|r| !r.collapsed)
            .map_or(default_end, |r| r.byte_end)
    } else {
        default_start
    }
}

fn hit_test_row_x(
    row: &VisualRow,
    line_text: &str,
    target_x: f32,
    atlas: &mut GlyphAtlas,
    rasterizer: &mut dyn GlyphRasterizer,
) -> usize {
    if let Some(ref hp) = row.hanging_prefix {
        if target_x < hp.x + hp.width {
            if target_x <= hp.x {
                return hp.byte_start;
            }
            let mut pen = hp.x;
            for (rel, cluster) in grapheme_clusters(slice(line_text, hp.byte_start, hp.byte_end)) {
                let cw = atlas
                    .get_or_rasterize(rasterizer, FontStyle::Mono, hp.font_px, cluster)
                    .advance;
                if target_x < pen + cw * 0.5 {
                    return hp.byte_start + rel;
                }
                pen += cw;
            }
            return hp.byte_end;
        }
    }
    hit_test_runs_x(
        &row.runs,
        line_text,
        row.byte_start,
        row.byte_end,
        target_x,
        atlas,
        rasterizer,
    )
}

#[allow(clippy::too_many_arguments)]
fn paint_byte_range_highlight(
    painter: &mut Painter,
    laid: &LaidOutLine,
    line_text: &str,
    line_top: f32,
    rs: usize,
    re: usize,
    color: Color,
    atlas: &mut GlyphAtlas,
    rasterizer: &mut dyn GlyphRasterizer,
) {
    if re <= rs {
        return;
    }
    for row in &laid.visual_rows {
        let ov_s = rs.max(row.byte_start);
        let ov_e = re.min(row.byte_end);
        if ov_e <= ov_s {
            continue;
        }
        let (x0, _) = x_for_byte_in_row(row, line_text, ov_s, laid.content_x, atlas, rasterizer);
        let (x1, _) = x_for_byte_in_row(row, line_text, ov_e, laid.content_x, atlas, rasterizer);
        if x1 > x0 {
            let r = PixelRect::new(
                x0.floor() as i32,
                (line_top + row.y_offset).floor() as i32,
                (x1 - x0).ceil().max(2.0) as i32,
                row.height.ceil().max(8.0) as i32,
            );
            painter.fill_rect(r, color);
        }
    }
}

#[inline]
fn snap_char_boundary(s: &str, mut byte: usize) -> usize {
    byte = byte.min(s.len());
    while byte > 0 && !s.is_char_boundary(byte) {
        byte -= 1;
    }
    byte
}

#[cfg(test)]
mod tests {
    use super::*;
    use editor_platform::BuiltinBitmapRasterizer;

    /// Tiny deterministic PRNG (no external crates).
    struct Rng(u64);
    impl Rng {
        fn next(&mut self, n: usize) -> usize {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((self.0 >> 33) as usize) % n.max(1)
        }
    }

    const SEED_DOC: &str = "---\ntitle: T\ntags: a\n---\n\n# Head\n\nPara with **bold** and `code` that is long enough to wrap across the narrow column width here.\n\n\
> [!NOTE]\n> callout body\n> more\n\n| A | B |\n| --- | :-: |\n| 1 | 2 |\n| long cell text that wraps | x |\n\n\
```rust\nfn main() {\n    let s = \"a very long string literal that should wrap when code wrap is enabled\";\n}\n```\n\n- [ ] task\n- item\n\n~~~\ntilde\n~~~\n\nEnd\n";

    /// Fragments that open/close/split every block kind the height table depends on.
    const FRAGMENTS: &[&str] = &[
        "x", " ", "\n", "\n\n", "```", "```rust\n", "~~~", "|", "| a | b |\n", "| --- | --- |\n", "> ", "> [!TIP]\n",
        "---\n", "---", "# ", "- [ ] ", "**", "`", "\t", "界", "🚀", "word word word word word word word word ",
    ];

    fn heights_of(
        view: &mut MarkdownLiveView,
        doc: &mut Document,
        rect: PixelRect,
        vp: &Viewport,
        atlas: &mut GlyphAtlas,
        raster: &mut BuiltinBitmapRasterizer,
    ) -> (Vec<f32>, Vec<f32>, f32) {
        let theme = Theme::light();
        let geom = view.prepare(doc, rect, vp, 2.0, atlas, raster);
        view.sync_height_table(doc, geom, &theme, atlas, raster);
        (view.heights.clone(), view.height_prefix.clone(), view.height_total)
    }

    fn assert_incremental_matches_full(text: &str, edits: &[(&str, &str)]) {
        let mut atlas = GlyphAtlas::new();
        let mut raster = BuiltinBitmapRasterizer;
        let vp = Viewport::new();
        let rect = PixelRect { x: 0, y: 0, w: 600, h: 600 };
        let mut doc = Document::from_str(text, Some("t.md".into()));
        let mut view = MarkdownLiveView::new();
        heights_of(&mut view, &mut doc, rect, &vp, &mut atlas, &mut raster);
        for (i, (find, replace)) in edits.iter().enumerate() {
            let len = doc.len_bytes() as usize;
            let cur = String::from_utf8(doc.read_range(0, len)).unwrap();
            let at = cur.find(find).unwrap_or_else(|| panic!("edit {i}: {find:?} not found"));
            doc.edit(at as u64, find.len() as u64, replace, i as u64, false).unwrap();
            let incremental = heights_of(&mut view, &mut doc, rect, &vp, &mut atlas, &mut raster);
            let full = heights_of(&mut MarkdownLiveView::new(), &mut doc, rect, &vp, &mut atlas, &mut raster);
            assert_eq!(incremental.0, full.0, "edit {i} ({find:?} -> {replace:?})");
            assert_eq!(incremental.2, full.2, "edit {i}: total");
        }
    }

    /// Edits whose effect reaches lines they never touched: a table's separator or one cell
    /// re-lays out the whole table; a callout header restyles the quote below it; a fence
    /// re-classifies everything after it.
    #[test]
    fn incremental_heights_follow_block_context_beyond_the_edited_line() {
        let pad = "Intro line\n".repeat(70);
        let table = format!(
            "{pad}\n| Name | Notes |\n| --- | --- |\n| a | short |\n| b | short |\n\nAfter\n"
        );
        // Removing the separator turns every row back into a paragraph (rows above and below).
        assert_incremental_matches_full(&table, &[("| --- | --- |\n", "")]);
        // A long header cell widens its column, re-wrapping cells in other rows.
        let long = "an extremely long header cell that takes up most of the column width ".repeat(2);
        assert_incremental_matches_full(&table, &[("| Name |", &format!("| {long} |"))]);
        assert_incremental_matches_full(&table, &[("| b | short |", &format!("| b | {long} |"))]);
        // Breaking the header row off the table.
        assert_incremental_matches_full(&table, &[("| Name | Notes |", "Name Notes")]);

        let quote = format!("{pad}\n> [!WARNING]\n> body one\n> body two\n\nAfter\n");
        assert_incremental_matches_full(&quote, &[("> [!WARNING]", "> plain"), ("> plain", "> [!TIP]")]);

        let fence = format!("{pad}\nText\n\n# Heading\n\n- item\n\n```\nbody\n```\n\nTail **bold**\n");
        assert_incremental_matches_full(&fence, &[("Text", "```"), ("```\n\n# Heading", "x\n\n# Heading")]);

        let fm = "---\ntitle: x\n---\n\nBody\n";
        assert_incremental_matches_full(fm, &[("---\nt", "t"), ("title", "---\ntitle")]);
        // Lines inserted inside the frontmatter move its closing `---` (now a rule) down.
        let fm2 = "---\ntitle: T\ntags: a\n---\n\n# Head\n\nBody\n";
        assert_incremental_matches_full(fm2, &[("title: ", "title: \n\n")]);
        // A fence typed above, then an edit further up before the lexer caught up past it.
        let late = format!("# T\n\ntext\n\n~~~ w\n{}~~~\n\nEnd\n", "body\n".repeat(8));
        assert_incremental_matches_full(&late, &[("text", "```text"), ("# T", "# xT")]);
    }

    /// The incrementally maintained height table must equal a from-scratch rebuild after every
    /// kind of edit (typing, splitting/joining lines, multi-line deletes, multi-cursor batches,
    /// undo/redo, fences/tables/quotes/frontmatter opening and closing, width/wrap changes).
    #[test]
    fn incremental_heights_match_full_rebuild_under_random_edits() {
        let mut atlas = GlyphAtlas::new();
        let mut raster = BuiltinBitmapRasterizer;
        let vp = Viewport::new();
        for seed in 1..=24u64 {
            let mut rng = Rng(seed);
            let mut doc = Document::from_str(SEED_DOC, Some("t.md".into()));
            let mut view = MarkdownLiveView::new();
            let mut rect = PixelRect { x: 0, y: 0, w: 700, h: 600 };
            heights_of(&mut view, &mut doc, rect, &vp, &mut atlas, &mut raster);
            for step in 0..250 {
                let len = doc.len_bytes() as usize;
                let text = String::from_utf8(doc.read_range(0, len)).unwrap();
                let boundary = |rng: &mut Rng| {
                    let mut o = rng.next(len + 1);
                    while !text.is_char_boundary(o) {
                        o -= 1;
                    }
                    o as u64
                };
                match rng.next(12) {
                    0..=4 => {
                        let o = boundary(&mut rng);
                        doc.edit(o, 0, FRAGMENTS[rng.next(FRAGMENTS.len())], step, rng.next(2) == 0).unwrap();
                    }
                    5..=6 => {
                        let a = boundary(&mut rng);
                        let mut b = (a as usize + rng.next(40)).min(len);
                        while !text.is_char_boundary(b) {
                            b += 1;
                        }
                        doc.edit(a, b as u64 - a, "", step, false).unwrap();
                    }
                    7 => {
                        let (a, b) = (boundary(&mut rng), boundary(&mut rng));
                        let (a, b) = (a.min(b), a.max(b));
                        let edits = if a == b {
                            vec![(a, 0, "|".to_string())]
                        } else {
                            vec![(a, 0, "\n".to_string()), (b, 0, "```\n".to_string())]
                        };
                        doc.edit_multi(&edits, step).unwrap();
                    }
                    8 => {
                        doc.undo();
                    }
                    9 => {
                        doc.redo();
                    }
                    10 => {
                        if rng.next(4) == 0 {
                            rect.w = 500 + rng.next(400) as i32;
                        } else if rng.next(3) == 0 {
                            view.toggle_code_wrap();
                        }
                    }
                    _ => {
                        let o = boundary(&mut rng);
                        doc.edit(o, 0, "\n", step, false).unwrap();
                    }
                }
                // Several edits between frames (the journal composes them).
                if rng.next(3) != 0 {
                    let incremental = heights_of(&mut view, &mut doc, rect, &vp, &mut atlas, &mut raster);
                    let mut fresh = MarkdownLiveView::new();
                    fresh.code_wrap = view.code_wrap;
                    let full = heights_of(&mut fresh, &mut doc, rect, &vp, &mut atlas, &mut raster);
                    assert_eq!(incremental.0.len(), full.0.len(), "seed {seed} step {step}: line count");
                    for (l, (a, b)) in incremental.0.iter().zip(&full.0).enumerate() {
                        assert_eq!(
                            a,
                            b,
                            "seed {seed} step {step}: line {l} {:?}",
                            doc.line_content(l)
                        );
                    }
                    assert_eq!(incremental.1, full.1, "seed {seed} step {step}: prefix");
                    assert_eq!(incremental.2, full.2, "seed {seed} step {step}: total");
                }
            }
        }
    }
}
