//! Ultra-fast, zero-dependency text engine for `editor`.
//!
//! Architecture highlights:
//! - Monoid order-statistic B-tree piece table (`piece_tree`) with lazy multi-GB base backing
//! - 64-bit SWAR (SIMD-within-a-register) byte scanning (`swar`) in 100% safe Rust
//! - UTF-8, programming-language, and Emoji grapheme cluster engine (`grapheme`)
//! - Coalescing undo/redo history (`undo`)
//! - Streaming literal search (`search`)
//! - 1-byte-state incremental lexical syntax highlighter (`syntax`)
//! - Atomic + APFS-CoW document persistence (`document`)
#![forbid(unsafe_code)]

pub mod diff;
pub mod document;
pub mod grapheme;
pub mod markdown;
pub mod piece_tree;
pub mod regex;
pub mod search;
pub mod swar;
pub mod syntax;
pub mod undo;

pub use diff::{
    compute_line_diff, hash_document_lines, hash_lines_bytes, lookup_line_diff, LineDiffKind,
    LineDiffMark,
};

pub use document::{
    Document, DocumentError, DocumentInfo, Eol, IdentityCheck, LineEdit, SaveMethod, SaveReport,
};
pub use grapheme::{
    cluster_cell_width, grapheme_clusters, next_grapheme_boundary, next_word_boundary,
    prev_grapheme_boundary, prev_word_boundary, validate_utf8_offset, word_range_at,
};
pub use markdown::{
    classify_markdown_line, detect_code_block_at, detect_frontmatter, detect_table_at,
    extract_code_block_body, is_in_markdown_code_fence, markdown_enter_at, markdown_smart_enter,
    markdown_toggle_checkbox, parse_inline_spans, parse_table_cells, parse_table_separator,
    table_cell_caret_col, table_cell_index_at, table_insert_column, table_insert_row,
    table_key_action, table_vertical_cell, MdBlockKind, MdCalloutKind, MdCodeBlockInfo, MdEdit,
    MdFrontmatterInfo, MdInlineKind, MdInlineSpan, MdSmartEnter, MdTableAction, MdTableAlign,
    MdTableCell, MdTableInfo, MdTableKey, MdTableVertical,
};
pub use piece_tree::{PieceTree, Summary};
pub use regex::{is_word_char, Captures, PikeVmScratch, Regex, RegexError};
pub use search::{
    find_all_matches, find_all_matches_checked, find_next_match, utf8_floor, CompiledQuery,
    SearchMatch, SearchOptions, SearchScratch,
};
pub use syntax::{
    Language, LanguageMeta, LanguageRegistry, LexState, LineState, SyntaxCache, SyntaxPlugin,
    TokenKind, TokenSpan,
};
pub use undo::{EditOp, UndoStack};
