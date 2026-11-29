//! Pluggable File-Type View seam (`FileViewKind`, `ViewMode`, `SpecializedView`).
//!
//! Every file remains backed by a single `editor_core::Document`. File types that register a
//! specialized view (Markdown Live Preview now; future OpenCollection/OpenAPI request runner,
//! SQL query runner, and out-of-process Rust binary extensions) share one per-pane toggle seam:
//! - `ViewMode::Source`: universal monospace code `Viewport` (always available).
//! - `ViewMode::Specialized`: the file type's native custom-drawn view.
//!
//! Files without a registered `FileViewKind` stay in `Source` with zero extra chrome and
//! `Option<SpecializedView>::None` (8 bytes, zero layout cache allocation).

use std::path::Path;

use crate::markdown_live::MarkdownLiveView;

/// Registered file-type specialized views.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileViewKind {
    /// Print-quality inline Live Preview for Markdown (`.md`, `.markdown`, `.mdx`).
    Markdown,
}

impl FileViewKind {
    /// Detect whether `path` has a specialized file-type view.
    pub fn for_path(path: Option<&Path>) -> Option<Self> {
        let ext = path?.extension()?.to_str()?;
        if ext.eq_ignore_ascii_case("md")
            || ext.eq_ignore_ascii_case("markdown")
            || ext.eq_ignore_ascii_case("mdx")
        {
            Some(FileViewKind::Markdown)
        } else {
            None
        }
    }

    #[inline]
    pub fn id(self) -> &'static str {
        match self {
            FileViewKind::Markdown => "markdown",
        }
    }

    /// Short Build Useful label for the specialized view state.
    #[inline]
    pub fn specialized_label(self) -> &'static str {
        match self {
            FileViewKind::Markdown => "Preview",
        }
    }

    /// Quiet status-bar mode tag.
    #[inline]
    pub fn status_tag(self, mode: ViewMode) -> &'static str {
        match (self, mode) {
            (FileViewKind::Markdown, ViewMode::Specialized) => "Live",
            (FileViewKind::Markdown, ViewMode::Source) => "Source",
        }
    }

    /// Default `ViewMode` when opening a file of this kind.
    #[inline]
    pub fn default_mode(self) -> ViewMode {
        match self {
            FileViewKind::Markdown => ViewMode::Specialized,
        }
    }
}

/// Active rendering & editing mode for a pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ViewMode {
    #[default]
    Source,
    Specialized,
}

impl ViewMode {
    #[inline]
    pub fn toggle(self) -> Self {
        match self {
            ViewMode::Source => ViewMode::Specialized,
            ViewMode::Specialized => ViewMode::Source,
        }
    }

    #[inline]
    pub fn as_str(self) -> &'static str {
        match self {
            ViewMode::Source => "source",
            ViewMode::Specialized => "specialized",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "source" | "text" | "code" => Some(ViewMode::Source),
            "specialized" | "live" | "preview" => Some(ViewMode::Specialized),
            _ => None,
        }
    }
}

/// Action returned by specialized-view pointer interactions back to `EditorApp`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileViewAction {
    None,
    Redraw,
    ToggleCheckbox { line: usize },
    OpenLink(String),
}

/// Lazy per-pane state for an active specialized view (boxed so `Option<SpecializedView>` is 8 B).
pub enum SpecializedView {
    Markdown(Box<MarkdownLiveView>),
}

impl SpecializedView {
    pub fn new(kind: FileViewKind) -> Self {
        match kind {
            FileViewKind::Markdown => SpecializedView::Markdown(Box::new(MarkdownLiveView::new())),
        }
    }

    pub fn kind(&self) -> FileViewKind {
        match self {
            SpecializedView::Markdown(_) => FileViewKind::Markdown,
        }
    }

    pub fn as_markdown(&self) -> Option<&MarkdownLiveView> {
        match self {
            SpecializedView::Markdown(v) => Some(v),
        }
    }

    pub fn as_markdown_mut(&mut self) -> Option<&mut MarkdownLiveView> {
        match self {
            SpecializedView::Markdown(v) => Some(v),
        }
    }
}
