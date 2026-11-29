//! Pure, zero-dependency Markdown structure & inline parser for print-quality Live Preview
//! and smart Markdown editing (`Enter` continuation, checkbox toggling).
//!
//! Design invariants:
//! - Zero full-file AST rebuilds: block classification reuses `MarkdownPlugin`'s O(1)
//!   `LexState` for fenced code blocks, and multi-line constructs (tables, YAML frontmatter)
//!   use strictly bounded (`<= 64` lines) local scans.
//! - Every span carries exact UTF-8 byte ranges inside the logical line so rendering,
//!   hit-testing, carets, selections, and edits stay 100% consistent with `Document`.

use crate::document::Document;
use crate::syntax::LexState;

const MAX_FRONTMATTER_LINES: usize = 64;
const MAX_TABLE_SCAN_LINES: usize = 64;

/// Matches `MarkdownPlugin`'s `MODE_FENCE_BACKTICK` (1) and `MODE_FENCE_TILDE` (2).
#[inline]
pub fn is_in_markdown_code_fence(state: LexState) -> bool {
    matches!(state.mode(), 1 | 2)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MdCalloutKind {
    Note,
    Tip,
    Important,
    Warning,
    Caution,
}

impl MdCalloutKind {
    pub fn label(self) -> &'static str {
        match self {
            MdCalloutKind::Note => "Note",
            MdCalloutKind::Tip => "Tip",
            MdCalloutKind::Important => "Important",
            MdCalloutKind::Warning => "Warning",
            MdCalloutKind::Caution => "Caution",
        }
    }

    pub fn parse_tag(tag: &str) -> Option<Self> {
        match tag.to_ascii_uppercase().as_str() {
            "NOTE" => Some(MdCalloutKind::Note),
            "TIP" => Some(MdCalloutKind::Tip),
            "IMPORTANT" => Some(MdCalloutKind::Important),
            "WARNING" => Some(MdCalloutKind::Warning),
            "CAUTION" => Some(MdCalloutKind::Caution),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MdTableAlign {
    Left,
    Center,
    Right,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MdBlockKind {
    Blank,
    Paragraph,
    Heading {
        level: u8,
        /// Byte index immediately after `#...# ` (start of heading content).
        prefix_end: usize,
    },
    BulletList {
        indent_cols: usize,
        depth: u8,
        prefix_end: usize,
    },
    OrderedList {
        indent_cols: usize,
        depth: u8,
        number_start: usize,
        number_end: usize,
        prefix_end: usize,
    },
    TaskList {
        indent_cols: usize,
        depth: u8,
        checked: bool,
        /// Exact byte index of `' '` / `'x'` / `'X'` inside `[ ]` / `[x]`.
        check_byte: usize,
        prefix_end: usize,
    },
    Blockquote {
        depth: u8,
        prefix_end: usize,
        /// Optional `[!NOTE]` / `[!WARNING]` callout tag on the first line of a callout.
        callout_header: Option<(MdCalloutKind, usize)>,
    },
    HorizontalRule,
    CodeFenceOpen {
        lang_start: usize,
        lang_end: usize,
    },
    CodeFenceClose,
    CodeFenceBody,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MdInlineKind {
    Bold,
    Italic,
    BoldItalic,
    Strikethrough,
    Code,
    Link {
        url_start: usize,
        url_end: usize,
    },
    /// Backslash escape (`\*`, `\|`): the `\` is syntax, the escaped character is content.
    Escape,
}

/// One parsed inline formatting span inside a single logical line.
/// Byte offsets satisfy `raw_start <= content_start <= content_end <= raw_end <= line.len()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MdInlineSpan {
    pub raw_start: usize,
    pub content_start: usize,
    pub content_end: usize,
    pub raw_end: usize,
    pub kind: MdInlineKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MdTableCell {
    /// Byte right after the leading `|` (or start of line) for empty-cell clicks & Backspace guard.
    pub cell_start: usize,
    /// Byte immediately before the trailing `|` (or end of line) for Delete guard.
    pub cell_end: usize,
    /// Trimmed content byte range `[content_start, content_end)` inside the line.
    pub content_start: usize,
    pub content_end: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MdCodeBlockInfo {
    pub open_line: usize,
    pub close_line: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MdTableVertical {
    Cell { line: usize, col: usize },
    ExitAbove,
    ExitBelow,
}

/// One atomic, undoable document edit plus where the caret lands afterwards.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MdEdit {
    pub start: u64,
    pub removed: u64,
    pub text: String,
    pub caret: u64,
}

/// Keyboard intents a rendered GFM table handles itself (`Tab`, `Shift+Tab`, `Enter`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MdTableKey {
    NextCell,
    PrevCell,
    NextRow,
}

/// Result of [`table_key_action`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MdTableAction {
    /// Move the caret to this document offset (no edit).
    MoveTo(u64),
    /// Apply this edit (append a row, or end the table from an empty last row).
    Edit(MdEdit),
    /// Not a table gesture here; fall back to normal key handling.
    Ignore,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MdTableInfo {
    pub start_line: usize,
    pub sep_line: usize,
    pub end_line: usize,
    pub alignments: Vec<MdTableAlign>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MdFrontmatterInfo {
    pub start_line: usize,
    pub end_line: usize,
    pub entries: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MdSmartEnter {
    /// Insert `\n` followed by this prefix at the caret.
    Continue(String),
    /// Replace the whole current line with this text and put the caret at its end: `""` ends
    /// an empty top-level list or quote; a shallower prefix steps out of a nested one.
    ReplaceLine(String),
}

fn leading_indent(line: &str) -> (usize, usize) {
    let mut bytes = 0usize;
    let mut cols = 0usize;
    for &b in line.as_bytes() {
        match b {
            b' ' => {
                bytes += 1;
                cols += 1;
            }
            b'\t' => {
                bytes += 1;
                cols += 2;
            }
            _ => break,
        }
    }
    (bytes, cols)
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    if trimmed.len() < 3 {
        return false;
    }
    let first = trimmed.as_bytes()[0];
    if !matches!(first, b'-' | b'*' | b'_') {
        return false;
    }
    let mut count = 0usize;
    for &b in trimmed.as_bytes() {
        if b == first {
            count += 1;
        } else if b != b' ' && b != b'\t' {
            return false;
        }
    }
    count >= 3
}

/// Classify a single Markdown line given its syntax entry `LexState`.
pub fn classify_markdown_line(line: &str, start_state: LexState) -> MdBlockKind {
    let (indent_bytes, indent_cols) = leading_indent(line);
    let trimmed = &line[indent_bytes..];

    // 1. Inside an open fenced code block.
    if is_in_markdown_code_fence(start_state) {
        let is_tilde = start_state.mode() == 2;
        if (!is_tilde && trimmed.starts_with("```")) || (is_tilde && trimmed.starts_with("~~~")) {
            return MdBlockKind::CodeFenceClose;
        }
        return MdBlockKind::CodeFenceBody;
    }

    if trimmed.is_empty() {
        return MdBlockKind::Blank;
    }

    // 2. Opening fenced code block (` ```lang ` or ` ~~~lang `).
    if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
        let fc = trimmed.as_bytes()[0];
        let fence_len = trimmed.bytes().take_while(|&b| b == fc).count();
        let after_fence = indent_bytes + fence_len;
        let rest = &line[after_fence..];
        let trim_start = rest.len() - rest.trim_start().len();
        let info = rest.trim();
        let tag = info.split_whitespace().next().unwrap_or("");
        let (lang_start, lang_end) = if tag.is_empty() {
            (after_fence, after_fence)
        } else {
            let s = after_fence + trim_start;
            (s, s + tag.len())
        };
        return MdBlockKind::CodeFenceOpen {
            lang_start,
            lang_end,
        };
    }

    // 3. ATX Headings (`# `..`###### `).
    if trimmed.starts_with('#') {
        let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hashes) {
            if hashes == trimmed.len() {
                return MdBlockKind::Heading {
                    level: hashes as u8,
                    prefix_end: line.len(),
                };
            } else if matches!(trimmed.as_bytes()[hashes], b' ' | b'\t') {
                return MdBlockKind::Heading {
                    level: hashes as u8,
                    prefix_end: indent_bytes + hashes + 1,
                };
            }
        }
    }

    // 4. Horizontal rule (`---`, `***`, `___`).
    if is_horizontal_rule(trimmed) {
        return MdBlockKind::HorizontalRule;
    }

    // 5. Blockquote (`> `, `>> `, and optional `[!NOTE]` callout header).
    if trimmed.starts_with('>') {
        let mut pos = indent_bytes;
        let bytes = line.as_bytes();
        let mut depth = 0u8;
        while pos < bytes.len() {
            while pos < bytes.len() && bytes[pos] == b' ' {
                pos += 1;
            }
            if pos < bytes.len() && bytes[pos] == b'>' {
                depth = depth.saturating_add(1);
                pos += 1;
                if pos < bytes.len() && bytes[pos] == b' ' {
                    pos += 1;
                }
            } else {
                break;
            }
        }
        let body = &line[pos..];
        let callout_header = if depth == 1 && body.starts_with("[!") {
            if let Some(close_rel) = body[2..].find(']') {
                let tag = &body[2..2 + close_rel];
                MdCalloutKind::parse_tag(tag).map(|kind| {
                    let after_bracket = pos + 2 + close_rel + 1;
                    let after_ws = if line.as_bytes().get(after_bracket) == Some(&b' ') {
                        after_bracket + 1
                    } else {
                        after_bracket
                    };
                    (kind, after_ws)
                })
            } else {
                None
            }
        } else {
            None
        };
        return MdBlockKind::Blockquote {
            depth: depth.max(1),
            prefix_end: pos,
            callout_header,
        };
    }

    // 6. Task list (`- [ ] `, `- [x] `, `* [ ] `, `+ [ ] `) and unordered bullet list (`- `, `* `, `+ `).
    if trimmed.len() >= 2
        && matches!(trimmed.as_bytes()[0], b'-' | b'*' | b'+')
        && matches!(trimmed.as_bytes()[1], b' ' | b'\t')
    {
        let depth = ((indent_cols / 2).min(6)) as u8;
        let after_bullet = indent_bytes + 2;
        let rest = &line[after_bullet..];
        if rest.len() >= 3
            && rest.as_bytes()[0] == b'['
            && matches!(rest.as_bytes()[1], b' ' | b'x' | b'X')
            && rest.as_bytes()[2] == b']'
            && (rest.len() == 3 || matches!(rest.as_bytes()[3], b' ' | b'\t'))
        {
            let checked = rest.as_bytes()[1] != b' ';
            let prefix_end = if rest.len() > 3 {
                after_bullet + 4
            } else {
                after_bullet + 3
            };
            return MdBlockKind::TaskList {
                indent_cols,
                depth,
                checked,
                check_byte: after_bullet + 1,
                prefix_end,
            };
        }
        return MdBlockKind::BulletList {
            indent_cols,
            depth,
            prefix_end: after_bullet,
        };
    }

    // 7. Ordered list (`1. `, `23. `).
    let digits = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if (1..=9).contains(&digits)
        && trimmed.as_bytes().get(digits) == Some(&b'.')
        && matches!(trimmed.as_bytes().get(digits + 1), Some(b' ' | b'\t'))
    {
        let depth = ((indent_cols / 2).min(6)) as u8;
        return MdBlockKind::OrderedList {
            indent_cols,
            depth,
            number_start: indent_bytes,
            number_end: indent_bytes + digits + 1,
            prefix_end: indent_bytes + digits + 2,
        };
    }

    MdBlockKind::Paragraph
}

/// Detect valid YAML frontmatter anchored strictly at line 0 (`---` ... `---` within 64 lines).
pub fn detect_frontmatter(doc: &mut Document) -> Option<MdFrontmatterInfo> {
    let total = doc.editable_line_count();
    if total < 3 {
        return None;
    }
    let first = doc.line_content(0)?;
    if first.trim() != "---" {
        return None;
    }
    let max_end = total.min(MAX_FRONTMATTER_LINES);
    let mut entries = Vec::new();
    for line_idx in 1..max_end {
        let line = doc.line_content(line_idx)?;
        let t = line.trim();
        if t == "---" || t == "..." {
            if entries.is_empty() {
                return None;
            }
            return Some(MdFrontmatterInfo {
                start_line: 0,
                end_line: line_idx,
                entries,
            });
        }
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = t.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if !key.is_empty()
                && key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b' '))
            {
                if entries.len() < 8 {
                    entries.push((key.to_string(), val.to_string()));
                }
            } else if !line.starts_with(' ') && !line.starts_with('\t') && !t.starts_with('-') {
                return None;
            }
        } else if !line.starts_with(' ') && !line.starts_with('\t') && !t.starts_with('-') {
            return None;
        }
    }
    None
}

/// Parse a GFM table separator row (e.g. `| :--- | :---: | ---: |`) into column alignments.
pub fn parse_table_separator(line: &str) -> Option<Vec<MdTableAlign>> {
    let trimmed = line.trim();
    if !trimmed.contains('|') || !trimmed.contains('-') {
        return None;
    }
    let inner = trimmed
        .strip_prefix('|')
        .unwrap_or(trimmed);
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    let mut aligns = Vec::new();
    for part in inner.split('|') {
        let cell = part.trim();
        if cell.is_empty() {
            return None;
        }
        let left_colon = cell.starts_with(':');
        let right_colon = cell.ends_with(':');
        let core = cell
            .strip_prefix(':')
            .unwrap_or(cell);
        let core = core.strip_suffix(':').unwrap_or(core);
        if core.is_empty() || !core.bytes().all(|b| b == b'-') {
            return None;
        }
        let align = match (left_colon, right_colon) {
            (true, true) => MdTableAlign::Center,
            (false, true) => MdTableAlign::Right,
            _ => MdTableAlign::Left,
        };
        aligns.push(align);
    }
    if aligns.is_empty() {
        None
    } else {
        Some(aligns)
    }
}

/// Split a Markdown table row into cells with exact byte ranges inside `line`,
/// ignoring escaped `\|` and pipes inside backtick inline code spans.
pub fn parse_table_cells(line: &str) -> Vec<MdTableCell> {
    let bytes = line.as_bytes();
    let mut start = 0usize;
    let mut end = bytes.len();
    while start < end && matches!(bytes[start], b' ' | b'\t') {
        start += 1;
    }
    while end > start && matches!(bytes[end - 1], b' ' | b'\t') {
        end -= 1;
    }
    if start < end && bytes[start] == b'|' {
        start += 1;
    }
    if end > start && bytes[end - 1] == b'|' {
        // Only strip trailing pipe if it is not escaped (`\|`).
        let mut backslashes = 0usize;
        let mut k = end - 1;
        while k > start && bytes[k - 1] == b'\\' {
            backslashes += 1;
            k -= 1;
        }
        if backslashes % 2 == 0 {
            end -= 1;
        }
    }

    let mut cells = Vec::new();
    let mut seg_start = start;
    let mut i = start;
    let mut in_code = false;
    while i <= end {
        let is_split = if i == end {
            true
        } else if bytes[i] == b'\\' && i + 1 < end {
            i += 2;
            continue;
        } else if bytes[i] == b'`' {
            in_code = !in_code;
            false
        } else {
            !in_code && bytes[i] == b'|'
        };

        if is_split {
            let mut cs = seg_start;
            let mut ce = i;
            while cs < ce && matches!(bytes[cs], b' ' | b'\t') {
                cs += 1;
            }
            while ce > cs && matches!(bytes[ce - 1], b' ' | b'\t') {
                ce -= 1;
            }
            cells.push(MdTableCell {
                cell_start: seg_start,
                cell_end: i,
                content_start: cs,
                content_end: ce,
            });
            seg_start = i + 1;
        }
        i += 1;
    }
    cells
}

fn looks_like_table_row(line: &str) -> bool {
    let t = line.trim();
    !t.is_empty() && t.contains('|') && !t.starts_with("```") && !t.starts_with("~~~")
}

/// Bounded O(1) (`<= 64` lines up/down) detection of a GFM table containing `line_idx`.
pub fn detect_table_at(doc: &mut Document, line_idx: usize) -> Option<MdTableInfo> {
    let state = doc.line_syntax_start_state(line_idx);
    if is_in_markdown_code_fence(state) {
        return None;
    }
    let cur = doc.line_content(line_idx)?;
    if !looks_like_table_row(&cur) {
        return None;
    }

    // Walk upward (bounded) to find the top of this contiguous pipe-row run.
    let mut start = line_idx;
    let min_start = line_idx.saturating_sub(MAX_TABLE_SCAN_LINES);
    while start > min_start {
        let prev_idx = start - 1;
        if is_in_markdown_code_fence(doc.line_syntax_start_state(prev_idx)) {
            break;
        }
        let Some(prev) = doc.line_content(prev_idx) else {
            break;
        };
        if !looks_like_table_row(&prev) {
            break;
        }
        start = prev_idx;
    }

    let total = doc.editable_line_count();
    if start + 1 >= total {
        return None;
    }
    let sep_line_str = doc.line_content(start + 1)?;
    let alignments = parse_table_separator(&sep_line_str)?;
    let header_str = doc.line_content(start)?;
    let header_cells = parse_table_cells(&header_str);
    if header_cells.is_empty() {
        return None;
    }

    // Walk downward (bounded) across table body rows.
    let mut end = start + 1;
    let max_end = (start + 1 + MAX_TABLE_SCAN_LINES).min(total.saturating_sub(1));
    while end < max_end {
        let next_idx = end + 1;
        if is_in_markdown_code_fence(doc.line_syntax_start_state(next_idx)) {
            break;
        }
        let Some(next) = doc.line_content(next_idx) else {
            break;
        };
        if !looks_like_table_row(&next) {
            break;
        }
        end = next_idx;
    }

    if line_idx < start || line_idx > end {
        return None;
    }
    Some(MdTableInfo {
        start_line: start,
        sep_line: start + 1,
        end_line: end,
        alignments,
    })
}

const MAX_CODE_BLOCK_SCAN_LINES: usize = 512;

/// Detect the enclosing fenced code block `(open_line, close_line)` for any fence or body line.
pub fn detect_code_block_at(doc: &mut Document, line_idx: usize) -> Option<MdCodeBlockInfo> {
    let total = doc.editable_line_count();
    if line_idx >= total {
        return None;
    }
    let state = doc.line_syntax_start_state(line_idx);
    let line = doc.line_content(line_idx)?;
    let kind = classify_markdown_line(&line, state);

    let open_line = match kind {
        MdBlockKind::CodeFenceOpen { .. } => line_idx,
        MdBlockKind::CodeFenceBody | MdBlockKind::CodeFenceClose => {
            let min_l = line_idx.saturating_sub(MAX_CODE_BLOCK_SCAN_LINES);
            let mut l = line_idx;
            let mut found = None;
            while l > min_l {
                l -= 1;
                let st = doc.line_syntax_start_state(l);
                let Some(txt) = doc.line_content(l) else {
                    break;
                };
                if matches!(classify_markdown_line(&txt, st), MdBlockKind::CodeFenceOpen { .. }) {
                    found = Some(l);
                    break;
                }
            }
            found?
        }
        _ => return None,
    };

    let max_l = (open_line + MAX_CODE_BLOCK_SCAN_LINES).min(total);
    let mut close_line = None;
    for l in (open_line + 1)..max_l {
        let st = doc.line_syntax_start_state(l);
        let Some(txt) = doc.line_content(l) else {
            break;
        };
        if matches!(classify_markdown_line(&txt, st), MdBlockKind::CodeFenceClose) {
            close_line = Some(l);
            break;
        }
    }

    Some(MdCodeBlockInfo {
        open_line,
        close_line,
    })
}

/// Extract the raw inner body of a fenced code block starting at `open_line` (excluding fences).
pub fn extract_code_block_body(doc: &mut Document, open_line: usize) -> Option<String> {
    let info = detect_code_block_at(doc, open_line)?;
    let total = doc.editable_line_count();
    let end_excl = info.close_line.unwrap_or(total);
    let mut out = String::new();
    for l in (info.open_line + 1)..end_excl {
        if l > info.open_line + 1 {
            out.push('\n');
        }
        if let Some(txt) = doc.line_content(l) {
            out.push_str(&txt);
        }
    }
    Some(out)
}

/// Return the 0-based column index inside `cells` containing `col_bytes`.
pub fn table_cell_index_at(cells: &[MdTableCell], col_bytes: usize) -> usize {
    if cells.is_empty() {
        return 0;
    }
    for (idx, c) in cells.iter().enumerate() {
        if col_bytes <= c.cell_end {
            return idx;
        }
    }
    cells.len() - 1
}

/// Safe caret byte inside `cell` (prefers `content_end`, falls back to padded space after `|`).
#[inline]
pub fn table_cell_caret_col(cell: &MdTableCell) -> usize {
    if cell.content_end > cell.content_start {
        cell.content_end
    } else if cell.cell_end > cell.cell_start {
        cell.cell_start + 1
    } else {
        cell.cell_start
    }
}

/// Next/previous content row of `tbl` from `line`, skipping the separator row.
fn table_row_step(tbl: &MdTableInfo, line: usize, down: bool) -> Option<usize> {
    let mut l = if down { line.checked_add(1)? } else { line.checked_sub(1)? };
    if l == tbl.sep_line {
        l = if down { l + 1 } else { l.checked_sub(1)? };
    }
    (tbl.start_line..=tbl.end_line).contains(&l).then_some(l)
}

/// Document offset of the caret slot for cell `idx` (clamped to the row's last cell) on `line`.
fn table_cell_offset(doc: &mut Document, line: usize, idx: usize) -> u64 {
    let (ls, _, _) = doc.line_byte_range(line).unwrap_or((0, 0, 0));
    let text = doc.line_content(line).unwrap_or_default();
    let cells = parse_table_cells(&text);
    let col = cells
        .get(idx)
        .or_else(|| cells.last())
        .map(table_cell_caret_col)
        .unwrap_or(0);
    ls + col as u64
}

/// A blank row with `ncols` padded cells (`|  |  |`).
fn table_blank_row(ncols: usize) -> String {
    let mut s = String::with_capacity(ncols.max(1) * 3 + 1);
    s.push('|');
    for _ in 0..ncols.max(1) {
        s.push_str("  |");
    }
    s
}

/// Resolve `Tab` / `Shift+Tab` / `Enter` inside a rendered table row:
/// - `NextCell` moves right, wrapping to the next row and appending a row after the last cell.
/// - `PrevCell` moves left, wrapping to the previous row (ignored in the very first cell).
/// - `NextRow` moves to the same column one row down, appending a row at the end; on an empty
///   last row it removes that row instead, ending the table just like `Enter` on an empty list item.
pub fn table_key_action(
    doc: &mut Document,
    tbl: &MdTableInfo,
    line: usize,
    col_bytes: usize,
    key: MdTableKey,
) -> MdTableAction {
    if line == tbl.sep_line || line < tbl.start_line || line > tbl.end_line {
        return MdTableAction::Ignore;
    }
    let text = doc.line_content(line).unwrap_or_default();
    let cells = parse_table_cells(&text);
    let idx = table_cell_index_at(&cells, col_bytes);
    match key {
        MdTableKey::NextCell => {
            if idx + 1 < cells.len() {
                return MdTableAction::MoveTo(table_cell_offset(doc, line, idx + 1));
            }
            match table_row_step(tbl, line, true) {
                Some(next) => MdTableAction::MoveTo(table_cell_offset(doc, next, 0)),
                None => table_insert_row(doc, tbl, line, 0).map_or(MdTableAction::Ignore, MdTableAction::Edit),
            }
        }
        MdTableKey::PrevCell => {
            if idx > 0 {
                return MdTableAction::MoveTo(table_cell_offset(doc, line, idx - 1));
            }
            match table_row_step(tbl, line, false) {
                Some(prev) => MdTableAction::MoveTo(table_cell_offset(doc, prev, usize::MAX)),
                None => MdTableAction::Ignore,
            }
        }
        MdTableKey::NextRow => {
            let row_empty = cells.iter().all(|c| c.content_end == c.content_start);
            if line == tbl.end_line && line != tbl.start_line && row_empty {
                // Drop the empty trailing row, leaving the caret on a blank line below the table.
                let (ls, le, _) = doc.line_byte_range(line).unwrap_or((0, 0, 0));
                return MdTableAction::Edit(MdEdit {
                    start: ls,
                    removed: le - ls,
                    text: String::new(),
                    caret: ls,
                });
            }
            match table_row_step(tbl, line, true) {
                Some(next) => MdTableAction::MoveTo(table_cell_offset(doc, next, idx)),
                None => table_insert_row(doc, tbl, line, idx).map_or(MdTableAction::Ignore, MdTableAction::Edit),
            }
        }
    }
}

/// Insert a blank row below `line` (below the separator when `line` is the header), placing the
/// caret in cell `cell_idx` of the new row.
pub fn table_insert_row(
    doc: &mut Document,
    tbl: &MdTableInfo,
    line: usize,
    cell_idx: usize,
) -> Option<MdEdit> {
    let anchor = if line <= tbl.sep_line { tbl.sep_line } else { line.min(tbl.end_line) };
    let (_, anchor_end, _) = doc.line_byte_range(anchor)?;
    let row = table_blank_row(tbl.alignments.len());
    let cells = parse_table_cells(&row);
    let caret_col = cells
        .get(cell_idx)
        .or_else(|| cells.last())
        .map(table_cell_caret_col)
        .unwrap_or(1);
    Some(MdEdit {
        start: anchor_end,
        removed: 0,
        caret: anchor_end + 1 + caret_col as u64,
        text: format!("\n{row}"),
    })
}

/// Insert an empty column to the right of the cell containing `col_bytes` on `line`, in every
/// row of `tbl` as one atomic edit, keeping the caret on `line` inside the new cell.
pub fn table_insert_column(
    doc: &mut Document,
    tbl: &MdTableInfo,
    line: usize,
    col_bytes: usize,
) -> Option<MdEdit> {
    let caret_text = doc.line_content(line)?;
    let after = table_cell_index_at(&parse_table_cells(&caret_text), col_bytes);
    let (start, _, _) = doc.line_byte_range(tbl.start_line)?;
    let (_, end, _) = doc.line_byte_range(tbl.end_line)?;
    let mut out = String::with_capacity((end - start) as usize + 8 * (tbl.end_line - tbl.start_line + 1));
    let mut caret = start;
    for l in tbl.start_line..=tbl.end_line {
        if l > tbl.start_line {
            out.push('\n');
        }
        let raw = doc.line_content(l).unwrap_or_default();
        let cells = parse_table_cells(&raw);
        let at = cells
            .get(after)
            .or_else(|| cells.last())
            .map_or(raw.len(), |c| c.cell_end);
        let piece = if l == tbl.sep_line { "| --- " } else { "|  " };
        let row_start = out.len();
        out.push_str(&raw[..at]);
        out.push_str(piece);
        out.push_str(&raw[at..]);
        if l == line {
            caret = start + (row_start + at + 2) as u64;
        }
    }
    Some(MdEdit {
        start,
        removed: end - start,
        text: out,
        caret,
    })
}

/// Move vertically to the same column in the next/previous row (skipping the separator row).
pub fn table_vertical_cell(
    doc: &mut Document,
    tbl: &MdTableInfo,
    line_idx: usize,
    col_bytes: usize,
    down: bool,
) -> MdTableVertical {
    let line = doc.line_content(line_idx).unwrap_or_default();
    let idx = table_cell_index_at(&parse_table_cells(&line), col_bytes);
    match table_row_step(tbl, line_idx, down) {
        Some(target) => {
            let (ls, _, _) = doc.line_byte_range(target).unwrap_or((0, 0, 0));
            let off = table_cell_offset(doc, target, idx);
            MdTableVertical::Cell {
                line: target,
                col: (off - ls) as usize,
            }
        }
        None if down => MdTableVertical::ExitBelow,
        None => MdTableVertical::ExitAbove,
    }
}

#[inline]
fn is_ascii_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric()
}

/// Parse inline Markdown formatting spans starting at `from_byte` within `line`.
/// Enforces CommonMark intraword `_` rules (`foo_bar_baz` stays plain), backslash escapes,
/// and strict matching closing delimiters on the same line.
pub fn parse_inline_spans(line: &str, from_byte: usize) -> Vec<MdInlineSpan> {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut out = Vec::new();
    let mut i = from_byte.min(len);

    while i < len {
        let b = bytes[i];

        // Backslash escape of ASCII punctuation: `\` is syntax, the next byte is literal content.
        if b == b'\\' && i + 1 < len && bytes[i + 1].is_ascii_punctuation() {
            out.push(MdInlineSpan {
                raw_start: i,
                content_start: i + 1,
                content_end: i + 2,
                raw_end: i + 2,
                kind: MdInlineKind::Escape,
            });
            i += 2;
            continue;
        }

        // 1. Inline code span (`...` or ``...``).
        if b == b'`' {
            let mut ticks = 1usize;
            while i + ticks < len && bytes[i + ticks] == b'`' {
                ticks += 1;
            }
            let content_start = i + ticks;
            let mut j = content_start;
            let mut found = None;
            while j < len {
                if bytes[j] == b'`' {
                    let mut close_ticks = 1usize;
                    while j + close_ticks < len && bytes[j + close_ticks] == b'`' {
                        close_ticks += 1;
                    }
                    if close_ticks == ticks {
                        found = Some(j);
                        break;
                    }
                    j += close_ticks;
                } else {
                    j += 1;
                }
            }
            if let Some(close_pos) = found {
                if close_pos > content_start {
                    out.push(MdInlineSpan {
                        raw_start: i,
                        content_start,
                        content_end: close_pos,
                        raw_end: close_pos + ticks,
                        kind: MdInlineKind::Code,
                    });
                    i = close_pos + ticks;
                    continue;
                }
            }
            i += ticks;
            continue;
        }

        // 2. Markdown link `[label](url)` (skip images `![alt](...)` for now; keep clean text).
        if b == b'[' && (i == 0 || bytes[i - 1] != b'!') {
            if let Some(span) = try_parse_link(bytes, i) {
                i = span.raw_end;
                out.push(span);
                continue;
            }
        }

        // 3. Strikethrough `~~text~~`.
        if b == b'~' && i + 1 < len && bytes[i + 1] == b'~' {
            if let Some(close_pos) = find_delim_close(bytes, i + 2, b"~~", false) {
                if close_pos > i + 2 {
                    out.push(MdInlineSpan {
                        raw_start: i,
                        content_start: i + 2,
                        content_end: close_pos,
                        raw_end: close_pos + 2,
                        kind: MdInlineKind::Strikethrough,
                    });
                    i = close_pos + 2;
                    continue;
                }
            }
        }

        // 4. Emphasis / Strong: `***`, `**`, `__`, `*`, `_`.
        if b == b'*' || b == b'_' {
            let is_under = b == b'_';
            // CommonMark intraword underscore guard: do not open `_` / `__` immediately after a word char.
            let prev_is_word = i > from_byte && is_ascii_word_byte(bytes[i - 1]);
            if is_under && prev_is_word {
                i += 1;
                continue;
            }

            let mut run = 1usize;
            while i + run < len && bytes[i + run] == b {
                run += 1;
            }

            // Try 3 (`***` / `___`), then 2 (`**` / `__`), then 1 (`*` / `_`).
            if run >= 3 {
                let delim = if is_under { b"___" } else { b"***" };
                if let Some(close_pos) = find_delim_close(bytes, i + 3, delim, is_under) {
                    if close_pos > i + 3 && !bytes[i + 3].is_ascii_whitespace() {
                        out.push(MdInlineSpan {
                            raw_start: i,
                            content_start: i + 3,
                            content_end: close_pos,
                            raw_end: close_pos + 3,
                            kind: MdInlineKind::BoldItalic,
                        });
                        i = close_pos + 3;
                        continue;
                    }
                }
            }
            if run >= 2 {
                let delim = if is_under { b"__" } else { b"**" };
                if let Some(close_pos) = find_delim_close(bytes, i + 2, delim, is_under) {
                    if close_pos > i + 2 && !bytes[i + 2].is_ascii_whitespace() {
                        out.push(MdInlineSpan {
                            raw_start: i,
                            content_start: i + 2,
                            content_end: close_pos,
                            raw_end: close_pos + 2,
                            kind: MdInlineKind::Bold,
                        });
                        i = close_pos + 2;
                        continue;
                    }
                }
            }
            if run == 1 {
                let delim = if is_under { b"_" } else { b"*" };
                if let Some(close_pos) = find_delim_close(bytes, i + 1, delim, is_under) {
                    if close_pos > i + 1 && !bytes[i + 1].is_ascii_whitespace() {
                        out.push(MdInlineSpan {
                            raw_start: i,
                            content_start: i + 1,
                            content_end: close_pos,
                            raw_end: close_pos + 1,
                            kind: MdInlineKind::Italic,
                        });
                        i = close_pos + 1;
                        continue;
                    }
                }
            }
            i += run;
            continue;
        }

        i += 1;
    }

    out
}

fn find_delim_close(
    bytes: &[u8],
    start: usize,
    delim: &[u8],
    is_underscore: bool,
) -> Option<usize> {
    let dlen = delim.len();
    let len = bytes.len();
    let mut j = start;
    let mut in_code = false;
    while j + dlen <= len {
        if bytes[j] == b'\\' && j + 1 < len {
            j += 2;
            continue;
        }
        if bytes[j] == b'`' {
            in_code = !in_code;
            j += 1;
            continue;
        }
        if !in_code && &bytes[j..j + dlen] == delim {
            // Closing delimiter must not immediately follow whitespace.
            if j > start && !bytes[j - 1].is_ascii_whitespace() {
                // Intraword underscore guard: do not close `_` if immediately followed by a word char.
                let next_is_word = j + dlen < len && is_ascii_word_byte(bytes[j + dlen]);
                if !(is_underscore && next_is_word) {
                    return Some(j);
                }
            }
        }
        j += 1;
    }
    None
}

fn try_parse_link(bytes: &[u8], start: usize) -> Option<MdInlineSpan> {
    let len = bytes.len();
    let mut j = start + 1;
    let mut in_code = false;
    let mut close_bracket = None;
    while j < len {
        if bytes[j] == b'\\' && j + 1 < len {
            j += 2;
            continue;
        }
        if bytes[j] == b'`' {
            in_code = !in_code;
            j += 1;
            continue;
        }
        if !in_code && bytes[j] == b']' {
            close_bracket = Some(j);
            break;
        }
        if !in_code && bytes[j] == b'[' {
            return None;
        }
        j += 1;
    }
    let cb = close_bracket?;
    if cb == start + 1 || cb + 1 >= len || bytes[cb + 1] != b'(' {
        return None;
    }
    let url_start = cb + 2;
    let mut k = url_start;
    let mut paren_depth = 0usize;
    while k < len {
        if bytes[k] == b'\\' && k + 1 < len {
            k += 2;
            continue;
        }
        match bytes[k] {
            b'(' => paren_depth += 1,
            b')' => {
                if paren_depth == 0 {
                    let url_end = k;
                    if url_end > url_start {
                        return Some(MdInlineSpan {
                            raw_start: start,
                            content_start: start + 1,
                            content_end: cb,
                            raw_end: k + 1,
                            kind: MdInlineKind::Link { url_start, url_end },
                        });
                    }
                    return None;
                }
                paren_depth -= 1;
            }
            _ => {}
        }
        k += 1;
    }
    None
}

/// If `line` is a Markdown task list item (`- [ ] ...` or `- [x] ...`), return the exact byte
/// offset inside `line` and the toggled byte (`b'x'` or `b' '`).
pub fn markdown_toggle_checkbox(line: &str) -> Option<(usize, u8)> {
    match classify_markdown_line(line, LexState::NORMAL) {
        MdBlockKind::TaskList {
            checked,
            check_byte,
            ..
        } => Some((check_byte, if checked { b' ' } else { b'x' })),
        _ => None,
    }
}

/// Smart `Enter` continuation for Markdown lists, task lists, and blockquotes.
/// Returns `None` inside fenced code blocks (so code auto-indent takes over cleanly).
pub fn markdown_smart_enter(
    line: &str,
    col_bytes: usize,
    in_code_fence: bool,
) -> Option<MdSmartEnter> {
    if in_code_fence {
        return None;
    }
    let col = col_bytes.min(line.len());
    let kind = classify_markdown_line(line, LexState::NORMAL);
    match kind {
        MdBlockKind::TaskList { prefix_end, .. } => {
            if col < prefix_end {
                return None;
            }
            if line[prefix_end..].trim().is_empty() && col >= prefix_end {
                return Some(MdSmartEnter::ReplaceLine(String::new()));
            }
            let (indent_bytes, _) = leading_indent(line);
            let bullet = line.as_bytes()[indent_bytes] as char;
            let prefix = format!("{}{bullet} [ ] ", &line[..indent_bytes]);
            Some(MdSmartEnter::Continue(prefix))
        }
        MdBlockKind::BulletList { prefix_end, .. } => {
            if col < prefix_end {
                return None;
            }
            if line[prefix_end..].trim().is_empty() && col >= prefix_end {
                return Some(MdSmartEnter::ReplaceLine(String::new()));
            }
            Some(MdSmartEnter::Continue(line[..prefix_end].to_string()))
        }
        MdBlockKind::OrderedList {
            number_start,
            number_end,
            prefix_end,
            ..
        } => {
            if col < prefix_end {
                return None;
            }
            if line[prefix_end..].trim().is_empty() && col >= prefix_end {
                return Some(MdSmartEnter::ReplaceLine(String::new()));
            }
            let num_str = &line[number_start..number_end.saturating_sub(1)];
            let next_num = num_str.parse::<u64>().unwrap_or(1).saturating_add(1);
            let prefix = format!("{}{next_num}. ", &line[..number_start]);
            Some(MdSmartEnter::Continue(prefix))
        }
        MdBlockKind::Blockquote {
            depth,
            prefix_end,
            callout_header,
        } => {
            if col < prefix_end {
                return None;
            }
            if callout_header.is_none() && line[prefix_end..].trim().is_empty() {
                // Step out one quote level (`> > ` -> `> `), ending the quote from the outermost.
                let (indent_bytes, _) = leading_indent(line);
                let outer = "> ".repeat(depth.saturating_sub(1) as usize);
                let text = if outer.is_empty() { outer } else { format!("{}{outer}", &line[..indent_bytes]) };
                return Some(MdSmartEnter::ReplaceLine(text));
            }
            Some(MdSmartEnter::Continue(line[..prefix_end].to_string()))
        }
        _ => None,
    }
}

/// Smart `Enter` at `(line_idx, col_bytes)` of `doc`: [`markdown_smart_enter`] plus the context
/// one line cannot give — inside fenced code it defers to code auto-indent, and an empty *nested*
/// list item steps out to its parent list, becoming that list's next item (same marker, next
/// number, `- [ ] ` for tasks) instead of erasing the line.
pub fn markdown_enter_at(doc: &mut Document, line_idx: usize, col_bytes: usize) -> Option<MdSmartEnter> {
    let in_fence = is_in_markdown_code_fence(doc.line_syntax_start_state(line_idx));
    let line = doc.line_content(line_idx)?;
    let action = markdown_smart_enter(&line, col_bytes, in_fence)?;
    if !matches!(&action, MdSmartEnter::ReplaceLine(t) if t.is_empty()) {
        return Some(action);
    }
    let Some(indent) = list_item_indent(&line) else {
        return Some(action);
    };
    if indent == 0 {
        return Some(action);
    }
    let Some(parent) = parent_list_item(doc, line_idx, indent) else {
        return Some(action);
    };
    let next = match markdown_smart_enter(&parent, parent.len(), false) {
        Some(MdSmartEnter::Continue(prefix)) => prefix,
        // The parent is itself an empty item: its whole line is its prefix.
        _ => parent,
    };
    Some(MdSmartEnter::ReplaceLine(next))
}

/// Indent columns of a list item line (bullet, task or ordered), or `None` for any other line.
fn list_item_indent(line: &str) -> Option<usize> {
    match classify_markdown_line(line, LexState::NORMAL) {
        MdBlockKind::BulletList { indent_cols, .. }
        | MdBlockKind::TaskList { indent_cols, .. }
        | MdBlockKind::OrderedList { indent_cols, .. } => Some(indent_cols),
        _ => None,
    }
}

/// Text of the nearest list item above `line_idx` indented less than `indent` columns, scanning
/// across sibling items, deeper items, blank lines and indented continuation text; any other
/// unindented line (or a code fence) ends the list.
fn parent_list_item(doc: &mut Document, line_idx: usize, indent: usize) -> Option<String> {
    const MAX_PARENT_SCAN_LINES: usize = 512;
    let mut l = line_idx;
    while l > line_idx.saturating_sub(MAX_PARENT_SCAN_LINES) {
        l -= 1;
        if is_in_markdown_code_fence(doc.line_syntax_start_state(l)) {
            return None;
        }
        let text = doc.line_content(l)?;
        if text.trim().is_empty() {
            continue;
        }
        match list_item_indent(&text) {
            Some(i) if i < indent => return Some(text),
            Some(_) => {}
            None if leading_indent(&text).1 > 0 => {}
            None => return None,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::Language;

    #[test]
    fn classifies_headings_lists_tasks_quotes_callouts_rules_and_fences() {
        assert_eq!(
            classify_markdown_line("## Hello", LexState::NORMAL),
            MdBlockKind::Heading {
                level: 2,
                prefix_end: 3
            }
        );
        assert_eq!(
            classify_markdown_line("  - [x] Ship it", LexState::NORMAL),
            MdBlockKind::TaskList {
                indent_cols: 2,
                depth: 1,
                checked: true,
                check_byte: 5,
                prefix_end: 8,
            }
        );
        assert_eq!(
            classify_markdown_line("12. Step twelve", LexState::NORMAL),
            MdBlockKind::OrderedList {
                indent_cols: 0,
                depth: 0,
                number_start: 0,
                number_end: 3,
                prefix_end: 4,
            }
        );
        assert_eq!(
            classify_markdown_line("> [!WARNING] Watch out", LexState::NORMAL),
            MdBlockKind::Blockquote {
                depth: 1,
                prefix_end: 2,
                callout_header: Some((MdCalloutKind::Warning, 13)),
            }
        );
        assert_eq!(
            classify_markdown_line("---", LexState::NORMAL),
            MdBlockKind::HorizontalRule
        );
        assert_eq!(
            classify_markdown_line("```rust", LexState::NORMAL),
            MdBlockKind::CodeFenceOpen {
                lang_start: 3,
                lang_end: 7
            }
        );
        let in_fence = LexState::new(1, 0, 0, 0);
        assert_eq!(
            classify_markdown_line("let x = 1;", in_fence),
            MdBlockKind::CodeFenceBody
        );
        assert_eq!(
            classify_markdown_line("```", in_fence),
            MdBlockKind::CodeFenceClose
        );
    }

    #[test]
    fn inline_parser_handles_commonmark_intraword_underscores_escapes_and_links() {
        let s = r"Keep foo_bar_baz plain, **bold**, *em*, ***bi***, ~~del~~, `code`, \*esc\*, [docs](https://example.com/a(b))";
        let all = parse_inline_spans(s, 0);
        let escapes: Vec<_> = all.iter().filter(|sp| sp.kind == MdInlineKind::Escape).collect();
        assert_eq!(escapes.len(), 2, "`\\*esc\\*` yields two escape spans: {all:?}");
        assert!(escapes.iter().all(|e| &s[e.content_start..e.content_end] == "*"));
        let spans: Vec<_> = all.into_iter().filter(|sp| sp.kind != MdInlineKind::Escape).collect();
        assert_eq!(spans.len(), 6, "got {spans:?}");
        assert_eq!(spans[0].kind, MdInlineKind::Bold);
        assert_eq!(&s[spans[0].content_start..spans[0].content_end], "bold");
        assert_eq!(spans[1].kind, MdInlineKind::Italic);
        assert_eq!(&s[spans[1].content_start..spans[1].content_end], "em");
        assert_eq!(spans[2].kind, MdInlineKind::BoldItalic);
        assert_eq!(&s[spans[2].content_start..spans[2].content_end], "bi");
        assert_eq!(spans[3].kind, MdInlineKind::Strikethrough);
        assert_eq!(&s[spans[3].content_start..spans[3].content_end], "del");
        assert_eq!(spans[4].kind, MdInlineKind::Code);
        assert_eq!(&s[spans[4].content_start..spans[4].content_end], "code");
        match spans[5].kind {
            MdInlineKind::Link { url_start, url_end } => {
                assert_eq!(&s[spans[5].content_start..spans[5].content_end], "docs");
                assert_eq!(&s[url_start..url_end], "https://example.com/a(b)");
            }
            other => panic!("expected link, got {other:?}"),
        }
    }

    #[test]
    fn detects_frontmatter_and_gfm_tables_with_code_pipes() {
        let md = "---\ntitle: Spec\nauthor: Team\n---\n\n| Name | Value | Note |\n| :--- | :---: | ---: |\n| A | `x | y` | 10 |\n| B | **ok** | 20 |\n";
        let mut doc = Document::from_str(md, Some(std::path::PathBuf::from("spec.md")));
        doc.set_language(Language::from_id("markdown").unwrap());

        let fm = detect_frontmatter(&mut doc).expect("frontmatter");
        assert_eq!(fm.start_line, 0);
        assert_eq!(fm.end_line, 3);
        assert_eq!(fm.entries.len(), 2);

        let tbl = detect_table_at(&mut doc, 7).expect("table");
        assert_eq!(tbl.start_line, 5);
        assert_eq!(tbl.sep_line, 6);
        assert_eq!(tbl.end_line, 8);
        assert_eq!(
            tbl.alignments,
            vec![MdTableAlign::Left, MdTableAlign::Center, MdTableAlign::Right]
        );

        let row = doc.line_content(7).unwrap();
        let cells = parse_table_cells(&row);
        assert_eq!(cells.len(), 3);
        assert_eq!(&row[cells[1].content_start..cells[1].content_end], "`x | y`");
    }

    #[test]
    fn smart_enter_and_checkbox_toggle() {
        assert_eq!(
            markdown_toggle_checkbox("  - [ ] todo"),
            Some((5, b'x'))
        );
        assert_eq!(
            markdown_toggle_checkbox("- [x] done"),
            Some((3, b' '))
        );
        assert_eq!(
            markdown_smart_enter("  - [x] finished", 16, false),
            Some(MdSmartEnter::Continue("  - [ ] ".to_string()))
        );
        assert_eq!(
            markdown_smart_enter("  - [ ] ", 8, false),
            Some(MdSmartEnter::ReplaceLine(String::new()))
        );
        assert_eq!(
            markdown_smart_enter("> > ", 4, false),
            Some(MdSmartEnter::ReplaceLine("> ".to_string()))
        );
        assert_eq!(
            markdown_smart_enter("> ", 2, false),
            Some(MdSmartEnter::ReplaceLine(String::new()))
        );
        assert_eq!(
            markdown_smart_enter("2. second", 9, false),
            Some(MdSmartEnter::Continue("3. ".to_string()))
        );
        assert_eq!(markdown_smart_enter("- inside code", 13, true), None);
    }

    #[test]
    fn enter_on_empty_nested_item_steps_out_to_the_parent_list() {
        let md = "- top\n  - child\n  - \n1. one\n   1. inner\n   \n   1. \n- [x] task\n    - \n\nPara\n  - orphan\n  - \n- a\n\n  continuation\n  - \n```\n- in code\n  - \n```\n";
        let mut doc = Document::from_str(md, Some(std::path::PathBuf::from("t.md")));
        let mut enter = |l: usize| {
            let len = doc.line_content(l).unwrap().len();
            markdown_enter_at(&mut doc, l, len)
        };
        let replace = |t: &str| Some(MdSmartEnter::ReplaceLine(t.to_string()));
        assert_eq!(enter(2), replace("- "), "bullet child -> next top-level bullet");
        assert_eq!(enter(6), replace("2. "), "ordered child -> parent's next number (across a blank)");
        assert_eq!(enter(8), replace("- [ ] "), "task parent continues as a fresh task");
        assert_eq!(enter(12), replace(""), "an indented item under a paragraph has no parent: clear");
        assert_eq!(enter(16), replace("- "), "continuation text does not end the list");
        assert_eq!(enter(19), None, "inside fenced code Enter is code auto-indent");
        assert_eq!(enter(0), Some(MdSmartEnter::Continue("- ".to_string())));
    }

    #[test]
    fn code_block_extract_and_table_keys_rows_and_columns() {
        let md = "# Doc\n\n```rust\nlet a = 1;\nlet b = 2;\n```\n\n| A | B |\n| :--- | :--- |\n| one | two |\n";
        let mut doc = Document::from_str(md, Some(std::path::PathBuf::from("test.md")));
        doc.set_language(Language::from_id("markdown").unwrap());

        let cb = detect_code_block_at(&mut doc, 3).expect("code block");
        assert_eq!(cb.open_line, 2);
        assert_eq!(cb.close_line, Some(5));
        assert_eq!(
            extract_code_block_body(&mut doc, cb.open_line).as_deref(),
            Some("let a = 1;\nlet b = 2;")
        );

        let tbl = detect_table_at(&mut doc, 7).expect("table");
        assert_eq!(tbl.start_line, 7);
        assert_eq!(tbl.sep_line, 8);
        assert_eq!(tbl.end_line, 9);

        let at = |doc: &mut Document, line: usize, col: usize| {
            doc.line_byte_range(line).unwrap().0 + col as u64
        };
        let apply = |doc: &mut Document, a: MdTableAction| match a {
            MdTableAction::Edit(e) => {
                doc.edit(e.start, e.removed, &e.text, 0, false).unwrap();
                e.caret
            }
            other => panic!("expected an edit, got {other:?}"),
        };

        // Tab: header A -> header B -> body `one` (skipping the separator) -> `two` -> new row.
        assert_eq!(
            table_key_action(&mut doc, &tbl, 7, 2, MdTableKey::NextCell),
            MdTableAction::MoveTo(at(&mut doc, 7, 7))
        );
        assert_eq!(
            table_key_action(&mut doc, &tbl, 7, 7, MdTableKey::NextCell),
            MdTableAction::MoveTo(at(&mut doc, 9, 5)),
            "Tab must skip separator row 8"
        );
        assert_eq!(
            table_key_action(&mut doc, &tbl, 9, 5, MdTableKey::NextCell),
            MdTableAction::MoveTo(at(&mut doc, 9, 11))
        );
        let append = table_key_action(&mut doc, &tbl, 9, 11, MdTableKey::NextCell);
        let caret = apply(&mut doc, append);
        assert_eq!(doc.line_content(10).as_deref(), Some("|  |  |"));
        assert_eq!(caret, at(&mut doc, 10, 2), "caret lands in the new row's first cell");

        // Shift+Tab: body first cell -> header last cell; first header cell is not a table gesture.
        let tbl = detect_table_at(&mut doc, 7).expect("table");
        assert_eq!(
            table_key_action(&mut doc, &tbl, 9, 2, MdTableKey::PrevCell),
            MdTableAction::MoveTo(at(&mut doc, 7, 7))
        );
        assert_eq!(
            table_key_action(&mut doc, &tbl, 7, 2, MdTableKey::PrevCell),
            MdTableAction::Ignore
        );

        // Enter: header -> same column in the first body row; Enter on the empty last row ends the table.
        assert_eq!(
            table_key_action(&mut doc, &tbl, 7, 5, MdTableKey::NextRow),
            MdTableAction::MoveTo(at(&mut doc, 9, 11))
        );
        let end = table_key_action(&mut doc, &tbl, 10, 2, MdTableKey::NextRow);
        let caret = apply(&mut doc, end);
        assert_eq!(doc.line_content(10).as_deref(), Some(""));
        assert_eq!(caret, at(&mut doc, 10, 0));
        let tbl = detect_table_at(&mut doc, 7).expect("table");
        assert_eq!(tbl.end_line, 9);

        // Vertical down from header col 0 skips sep_line to body col 0; down from last row exits.
        assert!(matches!(
            table_vertical_cell(&mut doc, &tbl, 7, 2, true),
            MdTableVertical::Cell { line: 9, .. }
        ));
        assert_eq!(table_vertical_cell(&mut doc, &tbl, 9, 2, true), MdTableVertical::ExitBelow);

        // Insert row below the header lands under the separator, caret in the same column.
        let e = table_insert_row(&mut doc, &tbl, 7, 1).expect("insert row");
        let caret = apply(&mut doc, MdTableAction::Edit(e));
        assert_eq!(doc.line_content(9).as_deref(), Some("|  |  |"));
        assert_eq!(doc.line_content(10).as_deref(), Some("| one | two |"));
        assert_eq!(caret, at(&mut doc, 9, 5));
        doc.undo();

        // Insert column right of `A` edits every row atomically and keeps the caret on its row.
        let tbl = detect_table_at(&mut doc, 7).expect("table");
        let e = table_insert_column(&mut doc, &tbl, 9, 2).expect("insert column");
        let caret = apply(&mut doc, MdTableAction::Edit(e));
        assert_eq!(doc.line_content(7).as_deref(), Some("| A |  | B |"));
        assert_eq!(doc.line_content(8).as_deref(), Some("| :--- | --- | :--- |"));
        assert_eq!(doc.line_content(9).as_deref(), Some("| one |  | two |"));
        assert_eq!(caret, at(&mut doc, 9, 8));
    }
}
