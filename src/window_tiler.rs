//! Multi-client Roblox window tiling in a non-overlapping grid on the primary monitor's work area.
//! Pure grid math lives here; Win32 enumeration and placement live in `crate::win::tiler_win`.
use crate::log;
use crate::win::tiler_win;

const LOG_CAT: &str = "WindowTiler";

/// Screen rectangle in pixels (origin top-left).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    #[cfg(test)]
    pub fn right(self) -> i32 {
        self.x + self.w
    }

    #[cfg(test)]
    pub fn bottom(self) -> i32 {
        self.y + self.h
    }

    /// True when two non-empty rectangles overlap in area.
    #[cfg(test)]
    pub fn intersects(self, other: Rect) -> bool {
        self.w > 0
            && self.h > 0
            && other.w > 0
            && other.h > 0
            && self.x < other.right()
            && self.right() > other.x
            && self.y < other.bottom()
            && self.bottom() > other.y
    }
}

/// Supported tiling grids. Fixed layouts specify a target column count and grow rows on overflow.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TileLayout {
    #[default]
    Auto,
    Grid1x2,
    Grid2x1,
    Grid2x2,
    Grid1x3,
    Grid3x1,
    Grid3x3,
}

impl TileLayout {
    #[cfg(test)]
    pub const ALL: &'static [TileLayout] = &[
        TileLayout::Auto,
        TileLayout::Grid1x2,
        TileLayout::Grid2x1,
        TileLayout::Grid2x2,
        TileLayout::Grid1x3,
        TileLayout::Grid3x1,
        TileLayout::Grid3x3,
    ];

    pub fn label(self) -> &'static str {
        match self {
            TileLayout::Auto => "Auto",
            TileLayout::Grid1x2 => "1x2",
            TileLayout::Grid2x1 => "2x1",
            TileLayout::Grid2x2 => "2x2",
            TileLayout::Grid1x3 => "1x3",
            TileLayout::Grid3x1 => "3x1",
            TileLayout::Grid3x3 => "3x3",
        }
    }

    pub fn from_label(label: &str) -> Self {
        match label.trim().to_ascii_lowercase().as_str() {
            "1x2" | "grid1x2" => TileLayout::Grid1x2,
            "2x1" | "grid2x1" => TileLayout::Grid2x1,
            "2x2" | "grid2x2" => TileLayout::Grid2x2,
            "1x3" | "grid1x3" => TileLayout::Grid1x3,
            "3x1" | "grid3x1" => TileLayout::Grid3x1,
            "3x3" | "grid3x3" => TileLayout::Grid3x3,
            _ => TileLayout::Auto,
        }
    }
}

/// Computes `(rows, cols)` for `count` windows, expanding rows when `rows * cols < count` so
/// overflow windows always receive their own distinct cells instead of overlapping.
pub fn resolve_grid(layout: TileLayout, count: usize) -> (usize, usize) {
    if count == 0 {
        return (0, 0);
    }
    let (mut rows, cols) = match layout {
        TileLayout::Grid1x2 => (1, 2),
        TileLayout::Grid2x1 => (2, 1),
        TileLayout::Grid2x2 => (2, 2),
        TileLayout::Grid1x3 => (1, 3),
        TileLayout::Grid3x1 => (3, 1),
        TileLayout::Grid3x3 => (3, 3),
        TileLayout::Auto => {
            let cols = (count as f64).sqrt().ceil().max(1.0) as usize;
            let rows = count.div_ceil(cols).max(1);
            (rows, cols)
        }
    };
    if rows * cols < count {
        rows = count.div_ceil(cols);
    }
    (rows, cols)
}

/// Computes one cell `Rect` per window inside `work_area` for `count` windows.
pub fn compute_grid(layout: TileLayout, count: usize, work_area: Rect) -> Vec<Rect> {
    if count == 0 {
        return Vec::new();
    }
    let (rows, cols) = resolve_grid(layout, count);
    let cell_w = work_area.w / cols as i32;
    let cell_h = work_area.h / rows as i32;
    let mut rects = Vec::with_capacity(count);
    for i in 0..count {
        let row = i / cols;
        let col = i % cols;
        rects.push(Rect {
            x: work_area.x + col as i32 * cell_w,
            y: work_area.y + row as i32 * cell_h,
            w: cell_w,
            h: cell_h,
        });
    }
    rects
}

/// Finds visible `RobloxPlayerBeta.exe` main windows and arranges them into `layout` on the primary
/// monitor's work area. Returns the number of windows tiled.
pub fn tile_roblox_windows(layout: TileLayout) -> usize {
    let windows = tiler_win::find_roblox_windows();
    if windows.is_empty() {
        log::line(LOG_CAT, "No visible Roblox windows found to tile.");
        return 0;
    }
    let area = tiler_win::primary_work_area();
    let (rows, cols) = resolve_grid(layout, windows.len());
    let rects = compute_grid(layout, windows.len(), area);
    log::line(LOG_CAT, &format!("Tiling {} Roblox window(s) into {rows}x{cols} ({}).", windows.len(), layout.label()));
    let mut placed = 0usize;
    for (hwnd, rect) in windows.into_iter().zip(rects) {
        if tiler_win::place_window(hwnd, rect) {
            placed += 1;
        }
    }
    placed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_non_overlapping_within(rects: &[Rect], area: Rect) {
        for (i, &r) in rects.iter().enumerate() {
            assert!(r.w > 0 && r.h > 0, "rect {i} must have positive size: {r:?}");
            assert!(r.x >= area.x && r.y >= area.y, "rect {i} left/top out of work area: {r:?}");
            assert!(r.right() <= area.right() && r.bottom() <= area.bottom(), "rect {i} right/bottom out of work area: {r:?}");
            for (j, &other) in rects.iter().enumerate().skip(i + 1) {
                assert!(!r.intersects(other), "rect {i} ({r:?}) overlaps rect {j} ({other:?})");
            }
        }
    }

    #[test]
    fn grid_2x2_overflow_expands_to_3x2_without_overlap() {
        let area = Rect { x: 0, y: 0, w: 1920, h: 1040 };
        assert_eq!(resolve_grid(TileLayout::Grid2x2, 6), (3, 2));
        let rects = compute_grid(TileLayout::Grid2x2, 6, area);
        assert_eq!(rects.len(), 6);
        assert_non_overlapping_within(&rects, area);
        // Verify exact 3 rows x 2 cols distinct coordinates
        let unique: std::collections::HashSet<(i32, i32)> = rects.iter().map(|r| (r.x, r.y)).collect();
        assert_eq!(unique.len(), 6);
        assert_eq!(rects[0], Rect { x: 0, y: 0, w: 960, h: 346 });
        assert_eq!(rects[5], Rect { x: 960, y: 692, w: 960, h: 346 });
    }

    #[test]
    fn auto_layout_dimensions_for_1_2_4_5_windows() {
        let area = Rect { x: 40, y: 20, w: 1800, h: 1000 };
        assert_eq!(resolve_grid(TileLayout::Auto, 0), (0, 0));
        assert!(compute_grid(TileLayout::Auto, 0, area).is_empty());

        assert_eq!(resolve_grid(TileLayout::Auto, 1), (1, 1));
        assert_eq!(resolve_grid(TileLayout::Auto, 2), (1, 2));
        assert_eq!(resolve_grid(TileLayout::Auto, 4), (2, 2));
        assert_eq!(resolve_grid(TileLayout::Auto, 5), (2, 3));

        for count in [1, 2, 4, 5] {
            let rects = compute_grid(TileLayout::Auto, count, area);
            assert_eq!(rects.len(), count);
            assert_non_overlapping_within(&rects, area);
        }
    }

    #[test]
    fn layout_label_roundtrip() {
        for &layout in TileLayout::ALL {
            assert_eq!(TileLayout::from_label(layout.label()), layout);
        }
        assert_eq!(TileLayout::from_label("unknown"), TileLayout::Auto);
    }
}
