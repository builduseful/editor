//! Portable, multi-monitor-aware window geometry persistence and placement resolution.
//!
//! Coordinates are expressed in **OS-neutral top-left logical points** (`i32` / `u32`,
//! Y growing downward, primary display origin at `(0, 0)`). Negative `x`/`y` are valid
//! for displays positioned left of or above the primary monitor.
//!
//! Each thin platform adapter (`editor-macos`, future `editor-windows`/`editor-linux`)
//! only converts between native screen coordinates and [`LogicalRect`] / [`DisplayInfo`].
//! All persistence encoding, multi-monitor matching, monitor-rearrangement handling,
//! and unplugged-monitor recovery live here in pure, unit-tested Rust.

/// Default initial window size in logical points when no saved geometry exists.
pub const DEFAULT_WINDOW_SIZE_PT: (u32, u32) = (1120, 740);
/// Minimum permitted window size in logical points.
pub const MIN_WINDOW_SIZE_PT: (u32, u32) = (380, 300);
/// Preference key used across all platforms via `PlatformHost::{load_pref, save_pref}`.
pub const WINDOW_GEOMETRY_PREF_KEY: &str = "WindowGeometry";

const MAX_WINDOW_DIM_PT: u32 = 16_384;

/// Axis-aligned rectangle in virtual-desktop logical points (top-left origin, Y downward).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogicalRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl LogicalRect {
    pub const fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    #[inline]
    pub fn right(self) -> i64 {
        self.x as i64 + self.width as i64
    }

    #[inline]
    pub fn bottom(self) -> i64 {
        self.y as i64 + self.height as i64
    }

    #[inline]
    pub fn area(self) -> u64 {
        self.width as u64 * self.height as u64
    }

    /// Intersection area in square logical points (`0` when disjoint).
    pub fn intersection_area(self, other: LogicalRect) -> u64 {
        let x0 = (self.x as i64).max(other.x as i64);
        let y0 = (self.y as i64).max(other.y as i64);
        let x1 = self.right().min(other.right());
        let y1 = self.bottom().min(other.bottom());
        if x1 <= x0 || y1 <= y0 {
            0
        } else {
            (x1 - x0) as u64 * (y1 - y0) as u64
        }
    }
}

/// Connected display's usable work area (excluding OS menu bar, Dock, or taskbar).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayInfo {
    /// Stable OS monitor identifier when available (`CGDirectDisplayID` on macOS,
    /// monitor handle/EDID hash on Windows/Linux), or `0` when unavailable.
    pub id: u64,
    /// Usable work area in virtual-desktop logical points.
    pub work_area: LogicalRect,
    /// Whether this is the OS primary display.
    pub is_primary: bool,
}

/// Window presentation state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WindowMode {
    #[default]
    Normal,
    Maximized,
    Fullscreen,
}

impl WindowMode {
    pub fn as_str(self) -> &'static str {
        match self {
            WindowMode::Normal => "normal",
            WindowMode::Maximized => "maximized",
            WindowMode::Fullscreen => "fullscreen",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "normal" => Some(WindowMode::Normal),
            "maximized" => Some(WindowMode::Maximized),
            "fullscreen" => Some(WindowMode::Fullscreen),
            _ => None,
        }
    }
}

/// Persisted window geometry snapshot.
///
/// `frame` always records the **normal** (non-fullscreen, non-maximized) outer window
/// rectangle so exiting fullscreen or maximized mode restores the user's preferred bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowGeometry {
    pub frame: LogicalRect,
    pub display_id: Option<u64>,
    pub saved_work_area: Option<LogicalRect>,
    pub mode: WindowMode,
}

impl WindowGeometry {
    /// Encode into a compact, self-validating single-line string:
    /// `v1 <x> <y> <w> <h> <mode> [<display_id> <wa_x> <wa_y> <wa_w> <wa_h>]`
    pub fn encode(&self) -> String {
        let f = self.frame;
        if let Some(wa) = self.saved_work_area {
            let did = self.display_id.unwrap_or(0);
            format!(
                "v1 {} {} {} {} {} {} {} {} {} {}",
                f.x,
                f.y,
                f.width,
                f.height,
                self.mode.as_str(),
                did,
                wa.x,
                wa.y,
                wa.width,
                wa.height
            )
        } else {
            format!(
                "v1 {} {} {} {} {}",
                f.x,
                f.y,
                f.width,
                f.height,
                self.mode.as_str()
            )
        }
    }

    /// Parse an encoded geometry string, rejecting malformed or extreme values.
    pub fn decode(raw: &str) -> Option<Self> {
        let parts: Vec<&str> = raw.split_whitespace().collect();
        if parts.len() != 6 && parts.len() != 11 {
            return None;
        }
        if parts[0] != "v1" {
            return None;
        }
        let x: i32 = parts[1].parse().ok()?;
        let y: i32 = parts[2].parse().ok()?;
        let width: u32 = parts[3].parse().ok()?;
        let height: u32 = parts[4].parse().ok()?;
        if width == 0 || height == 0 || width > MAX_WINDOW_DIM_PT || height > MAX_WINDOW_DIM_PT {
            return None;
        }
        let mode = WindowMode::parse(parts[5])?;
        let (display_id, saved_work_area) = if parts.len() == 11 {
            let did: u64 = parts[6].parse().ok()?;
            let wa_x: i32 = parts[7].parse().ok()?;
            let wa_y: i32 = parts[8].parse().ok()?;
            let wa_w: u32 = parts[9].parse().ok()?;
            let wa_h: u32 = parts[10].parse().ok()?;
            if wa_w == 0 || wa_h == 0 || wa_w > MAX_WINDOW_DIM_PT * 2 || wa_h > MAX_WINDOW_DIM_PT * 2
            {
                return None;
            }
            (
                (did != 0).then_some(did),
                Some(LogicalRect::new(wa_x, wa_y, wa_w, wa_h)),
            )
        } else {
            (None, None)
        };
        Some(Self {
            frame: LogicalRect::new(x, y, width, height),
            display_id,
            saved_work_area,
            mode,
        })
    }
}

/// Final validated placement ready to apply to the native OS window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedWindowPlacement {
    /// Validated outer window frame guaranteed to fit inside a connected display's work area.
    pub frame: LogicalRect,
    /// Target presentation mode to apply after setting `frame`.
    pub mode: WindowMode,
}

fn clamp_size_to_work_area(
    w: u32,
    h: u32,
    min_size: (u32, u32),
    wa: LogicalRect,
) -> (u32, u32) {
    let max_w = wa.width.max(1);
    let max_h = wa.height.max(1);
    let min_w = min_size.0.min(max_w).max(1);
    let min_h = min_size.1.min(max_h).max(1);
    (w.clamp(min_w, max_w), h.clamp(min_h, max_h))
}

fn clamp_rect_into_work_area(
    x: i64,
    y: i64,
    w: u32,
    h: u32,
    min_size: (u32, u32),
    wa: LogicalRect,
) -> LogicalRect {
    let (cw, ch) = clamp_size_to_work_area(w, h, min_size, wa);
    let max_x = wa.x as i64 + (wa.width as i64 - cw as i64).max(0);
    let max_y = wa.y as i64 + (wa.height as i64 - ch as i64).max(0);
    let cx = x.clamp(wa.x as i64, max_x) as i32;
    let cy = y.clamp(wa.y as i64, max_y) as i32;
    LogicalRect::new(cx, cy, cw, ch)
}

fn center_in_work_area(
    w: u32,
    h: u32,
    min_size: (u32, u32),
    wa: LogicalRect,
) -> LogicalRect {
    let (cw, ch) = clamp_size_to_work_area(w, h, min_size, wa);
    let x = wa.x as i64 + ((wa.width as i64 - cw as i64).max(0)) / 2;
    let y = wa.y as i64 + ((wa.height as i64 - ch as i64).max(0)) / 2;
    LogicalRect::new(x as i32, y as i32, cw, ch)
}

/// Map a rectangle proportionally from `old_wa` into `new_wa` when a monitor was unplugged
/// or changed resolution, keeping left/center/right and top/middle/bottom intent intact.
fn map_proportionally(
    saved: LogicalRect,
    old_wa: LogicalRect,
    new_wa: LogicalRect,
    min_size: (u32, u32),
) -> LogicalRect {
    let (cw, ch) = clamp_size_to_work_area(saved.width, saved.height, min_size, new_wa);
    let old_slack_x = (old_wa.width as i64 - saved.width as i64) as f64;
    let old_slack_y = (old_wa.height as i64 - saved.height as i64) as f64;
    let frac_x = if old_slack_x > 1.0 {
        ((saved.x as i64 - old_wa.x as i64) as f64 / old_slack_x).clamp(0.0, 1.0)
    } else {
        0.5
    };
    let frac_y = if old_slack_y > 1.0 {
        ((saved.y as i64 - old_wa.y as i64) as f64 / old_slack_y).clamp(0.0, 1.0)
    } else {
        0.5
    };
    let new_slack_x = (new_wa.width as i64 - cw as i64).max(0) as f64;
    let new_slack_y = (new_wa.height as i64 - ch as i64).max(0) as f64;
    let x = new_wa.x as i64 + (frac_x * new_slack_x).round() as i64;
    let y = new_wa.y as i64 + (frac_y * new_slack_y).round() as i64;
    clamp_rect_into_work_area(x, y, cw, ch, min_size, new_wa)
}

/// Resolve the initial or restored window frame against the currently connected monitors.
///
/// Guarantees:
/// - Restores exact `(x, y, width, height)` when the saved monitor is still present and the
///   window fits inside its work area.
/// - Preserves relative position on the same monitor if monitors were rearranged in OS settings
///   (matched via `display_id`).
/// - Gracefully recovers onto the primary display when an external monitor was unplugged,
///   shrinking oversized windows to fit and preserving proportional placement (left/center/right).
/// - Guarantees the entire window (including title bar) is reachable inside a connected display's
///   work area — never off-screen or trapped behind the menu bar/taskbar.
pub fn resolve_window_placement(
    saved: Option<&WindowGeometry>,
    displays: &[DisplayInfo],
    default_size: (u32, u32),
    min_size: (u32, u32),
) -> ResolvedWindowPlacement {
    let primary = displays
        .iter()
        .find(|d| d.is_primary)
        .or_else(|| displays.first())
        .copied();

    let Some(primary) = primary else {
        // Fallback if OS reports no displays (e.g. headless/virtual session).
        let (w, h) = saved
            .map(|g| (g.frame.width.max(min_size.0), g.frame.height.max(min_size.1)))
            .unwrap_or((default_size.0.max(min_size.0), default_size.1.max(min_size.1)));
        let (x, y) = saved.map(|g| (g.frame.x, g.frame.y)).unwrap_or((0, 0));
        return ResolvedWindowPlacement {
            frame: LogicalRect::new(x, y, w, h),
            mode: saved.map(|g| g.mode).unwrap_or(WindowMode::Normal),
        };
    };

    let Some(saved) = saved else {
        return ResolvedWindowPlacement {
            frame: center_in_work_area(default_size.0, default_size.1, min_size, primary.work_area),
            mode: WindowMode::Normal,
        };
    };

    let f = saved.frame;
    let total_area = f.area().max(1);

    // 1. If the exact display ID is still connected:
    if let Some(did) = saved.display_id {
        if let Some(disp) = displays.iter().find(|d| d.id == did) {
            let wa = disp.work_area;
            let overlap = f.intersection_area(wa);
            // Still substantially on the same monitor -> preserve exact coordinates (clamped safely).
            if overlap >= (total_area / 4).max(1) {
                return ResolvedWindowPlacement {
                    frame: clamp_rect_into_work_area(
                        f.x as i64,
                        f.y as i64,
                        f.width,
                        f.height,
                        min_size,
                        wa,
                    ),
                    mode: saved.mode,
                };
            }
            // Monitor is still connected, but its virtual desktop coordinates or resolution shifted
            // (e.g. user moved the external monitor from left to right in Display Settings).
            let frame = if let Some(old_wa) = saved.saved_work_area {
                if old_wa.width == wa.width && old_wa.height == wa.height {
                    let dx = f.x as i64 - old_wa.x as i64;
                    let dy = f.y as i64 - old_wa.y as i64;
                    clamp_rect_into_work_area(
                        wa.x as i64 + dx,
                        wa.y as i64 + dy,
                        f.width,
                        f.height,
                        min_size,
                        wa,
                    )
                } else {
                    map_proportionally(f, old_wa, wa, min_size)
                }
            } else {
                center_in_work_area(f.width, f.height, min_size, wa)
            };
            return ResolvedWindowPlacement {
                frame,
                mode: saved.mode,
            };
        }
    }

    // 2. Otherwise pick whichever connected display has the largest intersection with `saved.frame`.
    let best_overlap = displays
        .iter()
        .map(|d| (d.work_area.intersection_area(f), d))
        .max_by_key(|&(ov, _)| ov);

    if let Some((ov, disp)) = best_overlap {
        // Require a meaningful overlap (>= 25% of window area or >= 120x80 pt) so a window from
        // an unplugged monitor barely grazing 1px of a neighbour doesn't glue to the edge.
        let min_meaningful = (total_area / 4).min(120 * 80).max(1);
        if ov >= min_meaningful {
            return ResolvedWindowPlacement {
                frame: clamp_rect_into_work_area(
                    f.x as i64,
                    f.y as i64,
                    f.width,
                    f.height,
                    min_size,
                    disp.work_area,
                ),
                mode: saved.mode,
            };
        }
    }

    // 3. Saved display was unplugged (frame is off-screen) -> recover cleanly onto primary display!
    let frame = if let Some(old_wa) = saved.saved_work_area {
        map_proportionally(f, old_wa, primary.work_area, min_size)
    } else {
        center_in_work_area(f.width, f.height, min_size, primary.work_area)
    };
    ResolvedWindowPlacement {
        frame,
        mode: saved.mode,
    }
}

/// Check whether an existing visible/reopened window frame is off-screen (e.g. after a monitor
/// was unplugged while the window was hidden in the macOS Dock) and return a corrected frame only
/// if recovery is needed.
pub fn ensure_frame_on_displays(
    current: LogicalRect,
    displays: &[DisplayInfo],
    min_size: (u32, u32),
) -> Option<LogicalRect> {
    if displays.is_empty() {
        return None;
    }
    let min_visible = (current.area() / 4).min(120 * 80).max(1);
    let has_visible_home = displays.iter().any(|d| {
        let wa = d.work_area;
        wa.intersection_area(current) >= min_visible
            && (current.y as i64) >= (wa.y as i64)
            && (current.y as i64) < wa.bottom() - 24
    });
    if has_visible_home {
        return None;
    }
    let geom = WindowGeometry {
        frame: current,
        display_id: None,
        saved_work_area: None,
        mode: WindowMode::Normal,
    };
    Some(resolve_window_placement(Some(&geom), displays, DEFAULT_WINDOW_SIZE_PT, min_size).frame)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn laptop_display() -> DisplayInfo {
        DisplayInfo {
            id: 1,
            work_area: LogicalRect::new(0, 38, 1728, 1017),
            is_primary: true,
        }
    }

    fn external_right_4k() -> DisplayInfo {
        DisplayInfo {
            id: 2,
            work_area: LogicalRect::new(1728, 25, 2560, 1415),
            is_primary: false,
        }
    }

    fn external_left_1080p() -> DisplayInfo {
        DisplayInfo {
            id: 3,
            work_area: LogicalRect::new(-1920, 25, 1920, 1055),
            is_primary: false,
        }
    }

    #[test]
    fn encode_decode_round_trip_and_rejects_corrupt() {
        let g = WindowGeometry {
            frame: LogicalRect::new(-1600, 120, 1280, 820),
            display_id: Some(69733382),
            saved_work_area: Some(LogicalRect::new(-1920, 25, 1920, 1055)),
            mode: WindowMode::Normal,
        };
        let enc = g.encode();
        assert_eq!(WindowGeometry::decode(&enc), Some(g));

        let g2 = WindowGeometry {
            frame: LogicalRect::new(100, 50, 1000, 700),
            display_id: None,
            saved_work_area: None,
            mode: WindowMode::Fullscreen,
        };
        assert_eq!(WindowGeometry::decode(&g2.encode()), Some(g2));

        assert_eq!(WindowGeometry::decode(""), None);
        assert_eq!(WindowGeometry::decode("v2 0 0 100 100 normal"), None);
        assert_eq!(WindowGeometry::decode("v1 0 0 0 100 normal"), None);
        assert_eq!(WindowGeometry::decode("v1 0 0 999999 100 normal"), None);
        assert_eq!(WindowGeometry::decode("v1 0 0 800 600 bogus"), None);
    }

    #[test]
    fn first_launch_centers_on_primary_display() {
        let displays = [laptop_display(), external_right_4k()];
        let res = resolve_window_placement(
            None,
            &displays,
            DEFAULT_WINDOW_SIZE_PT,
            MIN_WINDOW_SIZE_PT,
        );
        assert_eq!(res.mode, WindowMode::Normal);
        assert_eq!(res.frame.width, 1120);
        assert_eq!(res.frame.height, 740);
        assert_eq!(res.frame.x, (1728 - 1120) / 2);
        assert_eq!(res.frame.y, 38 + (1017 - 740) / 2);
    }

    #[test]
    fn restores_exact_position_on_secondary_negative_x_monitor() {
        let displays = [laptop_display(), external_left_1080p()];
        let saved = WindowGeometry {
            frame: LogicalRect::new(-1700, 100, 1200, 800),
            display_id: Some(3),
            saved_work_area: Some(external_left_1080p().work_area),
            mode: WindowMode::Normal,
        };
        let res = resolve_window_placement(
            Some(&saved),
            &displays,
            DEFAULT_WINDOW_SIZE_PT,
            MIN_WINDOW_SIZE_PT,
        );
        assert_eq!(res.frame, saved.frame);
    }

    #[test]
    fn follows_same_display_when_monitors_rearranged() {
        // User moved external monitor #3 from left of laptop (-1920) to right of laptop (+1728).
        let moved_ext = DisplayInfo {
            id: 3,
            work_area: LogicalRect::new(1728, 25, 1920, 1055),
            is_primary: false,
        };
        let displays = [laptop_display(), moved_ext];
        let saved = WindowGeometry {
            frame: LogicalRect::new(-1920 + 200, 25 + 80, 1200, 800),
            display_id: Some(3),
            saved_work_area: Some(LogicalRect::new(-1920, 25, 1920, 1055)),
            mode: WindowMode::Normal,
        };
        let res = resolve_window_placement(
            Some(&saved),
            &displays,
            DEFAULT_WINDOW_SIZE_PT,
            MIN_WINDOW_SIZE_PT,
        );
        assert_eq!(res.frame, LogicalRect::new(1728 + 200, 25 + 80, 1200, 800));
    }

    #[test]
    fn unplugged_4k_monitor_recovers_oversized_window_cleanly_onto_laptop() {
        // Window was 2200x1200 on the right-hand 4K monitor, which is now unplugged!
        let displays = [laptop_display()];
        let saved = WindowGeometry {
            frame: LogicalRect::new(1900, 100, 2200, 1200),
            display_id: Some(2),
            saved_work_area: Some(external_right_4k().work_area),
            mode: WindowMode::Normal,
        };
        let res = resolve_window_placement(
            Some(&saved),
            &displays,
            DEFAULT_WINDOW_SIZE_PT,
            MIN_WINDOW_SIZE_PT,
        );
        // Must shrink to fit inside laptop work area (1728x1017) and sit cleanly inside it!
        assert_eq!(res.frame, LogicalRect::new(0, 38, 1728, 1017));
    }

    #[test]
    fn unplugged_monitor_preserves_left_right_proportional_intent() {
        // Window was flush-right on external 4K monitor, now unplugged -> lands flush-right on laptop!
        let ext_wa = external_right_4k().work_area;
        let saved = WindowGeometry {
            frame: LogicalRect::new(ext_wa.x + (ext_wa.width - 1000) as i32, ext_wa.y, 1000, 700),
            display_id: Some(2),
            saved_work_area: Some(ext_wa),
            mode: WindowMode::Normal,
        };
        let laptop = laptop_display();
        let res = resolve_window_placement(
            Some(&saved),
            &[laptop],
            DEFAULT_WINDOW_SIZE_PT,
            MIN_WINDOW_SIZE_PT,
        );
        assert_eq!(res.frame.width, 1000);
        assert_eq!(res.frame.height, 700);
        assert_eq!(res.frame.x, laptop.work_area.x + (laptop.work_area.width - 1000) as i32);
        assert_eq!(res.frame.y, laptop.work_area.y);
    }

    #[test]
    fn ensure_frame_on_displays_catches_hidden_window_on_unplugged_monitor() {
        let laptop = laptop_display();
        // Currently sitting on unplugged monitor #2 at x = 2000:
        let recovered = ensure_frame_on_displays(
            LogicalRect::new(2000, 100, 1100, 720),
            &[laptop],
            MIN_WINDOW_SIZE_PT,
        )
        .expect("off-screen frame must be recovered");
        assert!(recovered.x >= laptop.work_area.x);
        assert!(recovered.right() <= laptop.work_area.right());
        assert!(recovered.y >= laptop.work_area.y);
        assert!(recovered.bottom() <= laptop.work_area.bottom());

        // Already visible on laptop -> returns None (no movement!).
        assert_eq!(
            ensure_frame_on_displays(
                LogicalRect::new(100, 100, 1100, 720),
                &[laptop],
                MIN_WINDOW_SIZE_PT,
            ),
            None
        );
    }
}
