//! Shared monospace code-line primitives: the one definition of code-grid geometry and syntax
//! run styling used by the Source `Viewport`, Markdown Live Preview code blocks, and the
//! `CommandPalette` preview — so a fenced ```rust block lexes, colours, aligns tabs, and sizes
//! wide glyphs exactly like the same text in a `.rs` file.

use editor_core::{cluster_cell_width, grapheme_clusters, TokenSpan};
use editor_platform::{FontStyle, GlyphRasterizer};

use crate::atlas::GlyphAtlas;
use crate::painter::Painter;
use crate::theme::{Color, Theme};

/// Grid cells occupied by `cluster` when it starts at grid column `col`.
///
/// Tabs advance to the next multiple of `tab_width`; wide glyphs (CJK, emoji) take two cells;
/// everything else takes one.
#[inline]
pub fn cluster_cells(cluster: &str, col: usize, tab_width: usize) -> usize {
    if cluster == "\t" {
        let tw = tab_width.max(1);
        tw - (col % tw)
    } else {
        cluster_cell_width(cluster) as usize
    }
}

/// One contiguous syntax-styled slice of a monospace code line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StyledCodeRun {
    pub byte_start: usize,
    pub byte_end: usize,
    pub style: FontStyle,
    pub color: Color,
}

/// Resolve `tokens` (sorted non-overlapping `TokenSpan`s from `Document::lex_line` / `SyntaxCache`)
/// into contiguous `StyledCodeRun`s covering `0..line.len()` using `theme.syntax_font_style`.
pub fn resolve_styled_code_runs(
    line: &str,
    tokens: &[TokenSpan],
    default_color: Color,
    theme: &Theme,
    out: &mut Vec<StyledCodeRun>,
) {
    out.clear();
    let len = line.len();
    if len == 0 {
        return;
    }
    let mut pos = 0usize;
    let push_plain = |out: &mut Vec<StyledCodeRun>, s: usize, e: usize| {
        if e > s {
            out.push(StyledCodeRun {
                byte_start: s,
                byte_end: e,
                style: FontStyle::Mono,
                color: default_color,
            });
        }
    };
    for tok in tokens {
        let ts = (tok.start as usize).clamp(pos, len);
        let te = (tok.end as usize).clamp(ts, len);
        push_plain(out, pos, ts);
        if te > ts {
            let (fg, fstyle) = theme.syntax_font_style(tok.kind);
            out.push(StyledCodeRun {
                byte_start: ts,
                byte_end: te,
                style: fstyle,
                color: fg,
            });
        }
        pos = pos.max(te);
    }
    push_plain(out, pos, len);
}

/// Grid columns spanned by `text` when it starts at column `start_col`.
pub fn text_cells(text: &str, start_col: usize, tab_width: usize) -> usize {
    let mut col = start_col;
    for (_, cluster) in grapheme_clusters(text) {
        col += cluster_cells(cluster, col, tab_width);
    }
    col - start_col
}

/// Soft-wrap a monospace line on the cell grid — the one wrap rule shared by the Source viewport
/// and Markdown code blocks. A row breaks after the last space or tab that still fits, or mid-word
/// when a single word is wider than the row; each row restarts at column 0 (tabs re-align per row).
/// Calls `row(byte_start, byte_end, cells)` for every row, always at least once.
pub fn wrap_code_rows(
    text: &str,
    max_cells: usize,
    tab_width: usize,
    mut row: impl FnMut(usize, usize, usize),
) {
    let max_cells = max_cells.max(1);
    let mut row_start = 0usize;
    let mut col = 0usize;
    // Byte just after the last whitespace on this row, and the row's width up to it.
    let mut last_break: Option<(usize, usize)> = None;
    for (off, cluster) in grapheme_clusters(text) {
        let mut cells = cluster_cells(cluster, col, tab_width);
        if col > 0 && col + cells > max_cells {
            match last_break.take() {
                Some((brk, brk_cells)) if brk > row_start => {
                    row(row_start, brk, brk_cells);
                    row_start = brk;
                    col = text_cells(&text[brk..off], 0, tab_width);
                }
                _ => {
                    row(row_start, off, col);
                    row_start = off;
                    col = 0;
                }
            }
            cells = cluster_cells(cluster, col, tab_width);
            if col > 0 && col + cells > max_cells {
                row(row_start, off, col);
                row_start = off;
                col = 0;
                cells = cluster_cells(cluster, 0, tab_width);
            }
        }
        col += cells;
        if cluster == " " || cluster == "\t" {
            last_break = Some((off + cluster.len(), col));
        }
    }
    row(row_start, text.len(), col);
}

/// Paint the byte ranges covered by `runs` on the monospace grid, cluster by cluster. The first
/// run starts at grid column `start_col`; column `c` has its left edge at `origin_x + c * cell_w`.
/// Styling comes from `runs` (see [`resolve_styled_code_runs`]); glyphs outside the clip are skipped.
#[allow(clippy::too_many_arguments)]
pub fn draw_code_runs(
    painter: &mut Painter,
    origin_x: f32,
    baseline: f32,
    line: &str,
    runs: &[StyledCodeRun],
    start_col: usize,
    font_px: f32,
    cell_w: f32,
    tab_width: usize,
    atlas: &mut GlyphAtlas,
    rasterizer: &mut dyn GlyphRasterizer,
) {
    let clip = painter.current_clip();
    let clip_left = clip.x as f32 - cell_w * 2.0;
    let clip_right = clip.right() as f32;
    let mut col = start_col;
    for run in runs {
        let Some(text) = line.get(run.byte_start..run.byte_end) else {
            continue;
        };
        for (_, cluster) in grapheme_clusters(text) {
            let x = origin_x + col as f32 * cell_w;
            if x > clip_right {
                return;
            }
            let cells = cluster_cells(cluster, col, tab_width);
            if cluster != "\t" && x >= clip_left {
                let glyph = atlas.get_or_rasterize(rasterizer, run.style, font_px, cluster);
                painter.draw_glyph(x, baseline, glyph, run.color, atlas);
            }
            col += cells;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use editor_core::TokenKind;

    #[test]
    fn tabs_snap_to_grid_and_wide_glyphs_take_two_cells() {
        assert_eq!(cluster_cells("\t", 0, 4), 4);
        assert_eq!(cluster_cells("\t", 1, 4), 3);
        assert_eq!(cluster_cells("\t", 5, 2), 1);
        assert_eq!(cluster_cells("a", 3, 4), 1);
        assert_eq!(cluster_cells("界", 0, 4), 2);
    }

    fn rows(text: &str, max: usize) -> Vec<&str> {
        let mut out = Vec::new();
        wrap_code_rows(text, max, 4, |s, e, _| out.push(&text[s..e]));
        out
    }

    #[test]
    fn code_rows_break_at_whitespace_then_mid_word() {
        assert_eq!(rows("", 10), vec![""]);
        assert_eq!(rows("short", 10), vec!["short"]);
        assert_eq!(rows("let a = 1; let b = 2;", 12), vec!["let a = 1; ", "let b = 2;"]);
        assert_eq!(rows("abcdefghijklmnop", 6), vec!["abcdef", "ghijkl", "mnop"]);
        assert_eq!(rows("ab cdefghijklmnop", 6), vec!["ab ", "cdefgh", "ijklmn", "op"]);
        assert_eq!(rows("界界界界", 5), vec!["界界", "界界"]);
        // Every byte lands in exactly one row, in order, and no row exceeds the width.
        let text = "\tfn main() { println!(\"{greeting}, world — 🚀 a fairly long line\"); }";
        let mut next = 0;
        wrap_code_rows(text, 11, 4, |s, e, cells| {
            assert_eq!(s, next);
            assert!(cells <= 11, "{cells}");
            assert_eq!(cells, text_cells(&text[s..e], 0, 4));
            next = e;
        });
        assert_eq!(next, text.len());
    }

    #[test]
    fn styled_runs_cover_the_line_even_with_overlapping_or_out_of_range_tokens() {
        let theme = Theme::light();
        let line = "let x = 1;";
        let toks = [
            TokenSpan { start: 0, end: 3, kind: TokenKind::Keyword },
            TokenSpan { start: 2, end: 5, kind: TokenKind::Plain },
            TokenSpan { start: 8, end: 99, kind: TokenKind::Number },
        ];
        let mut runs = Vec::new();
        resolve_styled_code_runs(line, &toks, theme.text, &theme, &mut runs);
        let mut pos = 0;
        for r in &runs {
            assert_eq!(r.byte_start, pos);
            assert!(r.byte_end > r.byte_start);
            pos = r.byte_end;
        }
        assert_eq!(pos, line.len());
    }
}
