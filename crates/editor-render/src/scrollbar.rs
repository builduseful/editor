//! Shared custom-drawn quiet vertical overlay scrollbar used across modals and panels.
//!
//! Matches `Viewport`'s Build Useful styling: neutral grey `4pt` rounded pill inset inside
//! an `8pt` right-edge hit strip (`alpha 105` idle, `190` hovered/dragging), hidden whenever
//! content fits within the visible container.

use editor_platform::PixelRect;

use crate::painter::Painter;
use crate::theme::{px, Theme};

/// Logical hit-strip width along the right edge of a scrollable container.
pub const V_SCROLLBAR_TRACK_PT: f32 = 8.0;
/// Logical visual pill width for the vertical scrollbar thumb.
pub const V_SCROLLBAR_THUMB_PT: f32 = 4.0;
/// Minimum logical thumb height so very long files/lists stay easy to grab.
pub const V_SCROLLBAR_MIN_THUMB_PT: f32 = 24.0;
/// Logical right inset from container edge to the thumb pill.
pub const V_SCROLLBAR_RIGHT_INSET_PT: f32 = 2.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayScrollbarHit {
    None,
    Thumb,
    TrackAbove,
    TrackBelow,
}

/// Compute the right-edge track strip (`8pt` wide) for a scrollable container.
#[inline]
pub fn vertical_track_rect(container: PixelRect, scale: f32) -> PixelRect {
    let track_w = px(V_SCROLLBAR_TRACK_PT, scale).min(container.w.max(0));
    PixelRect::new(container.right() - track_w, container.y, track_w, container.h.max(0))
}

/// Compute the vertical thumb pill inside `track`, or `PixelRect::ZERO` when content fits.
pub fn compute_v_thumb(
    track: PixelRect,
    scroll_pos: f32,
    visible_span: f32,
    total_span: f32,
    scale: f32,
) -> PixelRect {
    if track.h <= 0 || track.w <= 0 || visible_span <= 0.0 || total_span <= visible_span {
        return PixelRect::ZERO;
    }
    let max_scroll = (total_span - visible_span).max(1.0);
    let frac = (scroll_pos / max_scroll).clamp(0.0, 1.0);
    let thumb_w = px(V_SCROLLBAR_THUMB_PT, scale).min(track.w).max(2);
    let inset_r = px(V_SCROLLBAR_RIGHT_INSET_PT, scale).min((track.w - thumb_w).max(0));
    let thumb_h = ((track.h as f32 * visible_span) / total_span)
        .max(V_SCROLLBAR_MIN_THUMB_PT * scale)
        .min(track.h as f32)
        .round() as i32;
    let travel = (track.h - thumb_h).max(0);
    let thumb_y = track.y + (frac * travel as f32).round() as i32;
    PixelRect::new(track.right() - thumb_w - inset_r, thumb_y, thumb_w, thumb_h)
}

/// Stateful, interactive vertical overlay scrollbar (zero heap allocations).
#[derive(Debug, Clone, Default)]
pub struct VerticalOverlayScrollbar {
    track: PixelRect,
    thumb: PixelRect,
    visible_span: f32,
    max_scroll: f32,
    hovered: bool,
    dragging: bool,
    drag_anchor_y: f32,
    drag_start_scroll: f32,
}

impl VerticalOverlayScrollbar {
    pub const fn new() -> Self {
        Self {
            track: PixelRect::ZERO,
            thumb: PixelRect::ZERO,
            visible_span: 0.0,
            max_scroll: 0.0,
            hovered: false,
            dragging: false,
            drag_anchor_y: 0.0,
            drag_start_scroll: 0.0,
        }
    }

    pub fn reset(&mut self) {
        self.track = PixelRect::ZERO;
        self.thumb = PixelRect::ZERO;
        self.visible_span = 0.0;
        self.max_scroll = 0.0;
        self.hovered = false;
        self.dragging = false;
        self.drag_anchor_y = 0.0;
        self.drag_start_scroll = 0.0;
    }

    pub fn clear_geometry(&mut self) {
        self.track = PixelRect::ZERO;
        self.thumb = PixelRect::ZERO;
        self.visible_span = 0.0;
        self.max_scroll = 0.0;
        self.dragging = false;
    }

    #[inline]
    pub fn is_visible(&self) -> bool {
        !self.thumb.is_empty()
    }

    #[inline]
    pub fn is_dragging(&self) -> bool {
        self.dragging
    }

    #[inline]
    pub fn is_hovered(&self) -> bool {
        self.hovered
    }

    #[inline]
    pub fn track_rect(&self) -> PixelRect {
        self.track
    }

    #[inline]
    pub fn thumb_rect(&self) -> PixelRect {
        self.thumb
    }

    #[inline]
    pub fn max_scroll(&self) -> f32 {
        self.max_scroll
    }

    /// Recompute track and thumb rectangles from the latest container bounds and scroll state.
    pub fn update_geometry(
        &mut self,
        container: PixelRect,
        scroll_pos: f32,
        visible_span: f32,
        total_span: f32,
        scale: f32,
    ) {
        if container.is_empty() || visible_span <= 0.0 || total_span <= visible_span {
            self.track = PixelRect::ZERO;
            self.thumb = PixelRect::ZERO;
            self.visible_span = visible_span.max(0.0);
            self.max_scroll = 0.0;
            self.hovered = false;
            return;
        }
        let track = vertical_track_rect(container, scale);
        let thumb = compute_v_thumb(track, scroll_pos, visible_span, total_span, scale);
        self.track = track;
        self.thumb = thumb;
        self.visible_span = visible_span;
        self.max_scroll = (total_span - visible_span).max(0.0);
    }

    /// Paint the thumb pill using Build Useful neutral tokens (quiet idle, brighter hovered/dragged).
    pub fn draw(&self, painter: &mut Painter, theme: &Theme) {
        if self.thumb.is_empty() {
            return;
        }
        let alpha = if self.dragging || self.hovered {
            190
        } else {
            105
        };
        painter.fill_rounded_rect(
            self.thumb,
            self.thumb.w as f32 * 0.5,
            theme.border_control.with_alpha(alpha),
        );
    }

    /// Update geometry and paint in one call.
    pub fn update_and_draw(
        &mut self,
        painter: &mut Painter,
        container: PixelRect,
        scroll_pos: f32,
        visible_span: f32,
        total_span: f32,
        theme: &Theme,
    ) {
        let scale = painter.scale();
        self.update_geometry(container, scroll_pos, visible_span, total_span, scale);
        self.draw(painter, theme);
    }

    /// Hit-test a pointer coordinate against the active scrollbar track and thumb.
    /// Uses the full `8pt` track width for thumb grabs so the visual `4pt` pill is effortless to hit.
    pub fn hit_test(&self, x_px: f32, y_px: f32) -> OverlayScrollbarHit {
        if self.thumb.is_empty() || self.track.is_empty() {
            return OverlayScrollbarHit::None;
        }
        let xi = x_px.round() as i32;
        let yi = y_px.round() as i32;
        if !self.track.contains(xi, yi) {
            return OverlayScrollbarHit::None;
        }
        if yi >= self.thumb.y && yi < self.thumb.bottom() {
            OverlayScrollbarHit::Thumb
        } else if yi < self.thumb.y {
            OverlayScrollbarHit::TrackAbove
        } else {
            OverlayScrollbarHit::TrackBelow
        }
    }

    /// Update hover state from pointer position. Returns `true` if hover visibility changed.
    pub fn set_hover(&mut self, x_px: f32, y_px: f32) -> bool {
        let next = self.hit_test(x_px, y_px) != OverlayScrollbarHit::None;
        if next != self.hovered {
            self.hovered = next;
            true
        } else {
            false
        }
    }

    pub fn clear_hover(&mut self) -> bool {
        if self.hovered {
            self.hovered = false;
            true
        } else {
            false
        }
    }

    /// Start a smooth delta-based thumb drag anchored at `y_px` and `current_scroll`.
    pub fn begin_drag(&mut self, y_px: f32, current_scroll: f32) {
        self.dragging = true;
        self.drag_anchor_y = y_px;
        self.drag_start_scroll = current_scroll.clamp(0.0, self.max_scroll);
    }

    /// Recompute the clamped scroll position while dragging to `y_px`.
    pub fn drag_to(&self, y_px: f32) -> Option<f32> {
        if !self.dragging || self.max_scroll <= 0.0 {
            return None;
        }
        let travel = (self.track.h - self.thumb.h).max(1) as f32;
        let dy = y_px - self.drag_anchor_y;
        let target = (self.drag_start_scroll + (dy / travel) * self.max_scroll)
            .clamp(0.0, self.max_scroll);
        Some(target)
    }

    /// End an active drag. Returns `true` if a drag was active.
    pub fn end_drag(&mut self) -> bool {
        if self.dragging {
            self.dragging = false;
            true
        } else {
            false
        }
    }

    /// Compute the target scroll position for a track click above/below the thumb (`0.85 * page`).
    pub fn page_scroll(&self, hit: OverlayScrollbarHit, current_scroll: f32) -> Option<f32> {
        if self.max_scroll <= 0.0 || self.visible_span <= 0.0 {
            return None;
        }
        let page = (self.visible_span * 0.85).max(1.0);
        let next = match hit {
            OverlayScrollbarHit::TrackAbove => (current_scroll - page).clamp(0.0, self.max_scroll),
            OverlayScrollbarHit::TrackBelow => (current_scroll + page).clamp(0.0, self.max_scroll),
            _ => return None,
        };
        Some(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumb_hidden_when_content_fits_and_proportional_when_overflowing() {
        let container = PixelRect::new(0, 0, 200, 400);
        let mut sb = VerticalOverlayScrollbar::new();

        sb.update_geometry(container, 0.0, 20.0, 20.0, 2.0);
        assert!(!sb.is_visible());
        assert_eq!(sb.hit_test(196.0, 50.0), OverlayScrollbarHit::None);

        // 40 visible out of 160 total -> 25% of 400px = 100px thumb.
        sb.update_geometry(container, 0.0, 40.0, 160.0, 2.0);
        assert!(sb.is_visible());
        assert_eq!(sb.thumb_rect().h, 100);
        assert_eq!(sb.thumb_rect().y, 0);
        assert_eq!(sb.thumb_rect().w, 8); // 4pt @ 2x
        assert_eq!(sb.thumb_rect().right(), 196); // 2pt inset @ 2x

        // At max scroll (120), thumb sits flush at bottom (y = 300).
        sb.update_geometry(container, 120.0, 40.0, 160.0, 2.0);
        assert_eq!(sb.thumb_rect().y, 300);

        // Very large file clamps thumb height to minimum 24pt @ 2x = 48px.
        sb.update_geometry(container, 0.0, 25.0, 100_000.0, 2.0);
        assert_eq!(sb.thumb_rect().h, 48);
    }

    #[test]
    fn drag_and_track_paging_map_smoothly_and_clamp() {
        let container = PixelRect::new(100, 50, 200, 400);
        let mut sb = VerticalOverlayScrollbar::new();
        // visible = 20, total = 100 -> max_scroll = 80, thumb_h = 80, travel = 320.
        sb.update_geometry(container, 0.0, 20.0, 100.0, 1.0);
        assert_eq!(sb.thumb_rect().h, 80);
        assert_eq!(sb.hit_test(296.0, 70.0), OverlayScrollbarHit::Thumb);
        assert_eq!(sb.hit_test(296.0, 250.0), OverlayScrollbarHit::TrackBelow);

        // Drag halfway down travel (160px) -> scroll = 40.
        sb.begin_drag(70.0, 0.0);
        assert_eq!(sb.drag_to(70.0), Some(0.0));
        assert_eq!(sb.drag_to(230.0), Some(40.0));
        assert_eq!(sb.drag_to(1000.0), Some(80.0));
        assert_eq!(sb.drag_to(-500.0), Some(0.0));
        assert!(sb.end_drag());
        assert!(!sb.end_drag());

        // Track click below pages by 0.85 * 20 = 17.
        let paged = sb.page_scroll(OverlayScrollbarHit::TrackBelow, 0.0).unwrap();
        assert!((paged - 17.0).abs() < 0.01);
    }
}
