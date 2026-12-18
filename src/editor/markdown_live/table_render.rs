//! Winc-aligned table metrics and column-width allocation.
//!
//! The formulas mirror `winc-typeset::table` (`crates/winc-typeset/src/table.rs`):
//! - table text is one step smaller than body text (0.875×), rounded;
//! - horizontal cell padding is 0.8125× table text, vertical 0.5×;
//! - a wrapping column never gets narrower than `WRAP_MIN` em (10× text size)
//!   unless its single-line natural width is already below that;
//! - when the table does not fit the body column, columns share the remaining
//!   space evenly by water-filling between their minimum and natural widths;
//! - tables wider than the column may bleed into the side margins (centered,
//!   clamped by the left side), and only scroll horizontally when even the
//!   margins cannot hold them.

/// Table text scale relative to body text.
pub(crate) const TABLE_TEXT: f32 = 0.875;
/// Table outer frame corner radius (logical pixels).
pub(crate) const TABLE_RADIUS: f32 = 6.0;
/// Width of the fade on either side of a horizontally scrollable table.
pub(crate) const TABLE_FADE: f32 = 24.0;
/// Reserved height below a horizontally scrollable table for its scrollbar.
pub(crate) const SCROLL_BAR_ROOM: f32 = 10.0;
/// Minimum width of a wrapping column in table-text ems.
pub(crate) const WRAP_MIN: f32 = 10.0;
/// Extra pixel reserved per measured cell width so GPUI's pixel-snapped
/// wrapping never breaks a word that exactly fits its measured natural width.
pub(crate) const CELL_SLACK: f32 = 1.0;

/// Resolved table metrics for a body font size.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct TableMetrics {
    /// Table text size (already rounded).
    pub font: f32,
    /// Cell horizontal padding on one side.
    pub pad_x: f32,
    /// Cell vertical padding on one side.
    pub pad_y: f32,
    /// One text line height (`font * 1.5`).
    pub line_h: f32,
}

impl TableMetrics {
    pub(crate) fn from_base(base: f32) -> Self {
        let font = (base * TABLE_TEXT).round();
        Self {
            font,
            pad_x: (font * 0.8125).round(),
            pad_y: (font * 0.5).round(),
            line_h: font * 1.5,
        }
    }

    /// Horizontal padding for both sides of a cell.
    pub(crate) fn padding_x(self) -> f32 {
        self.pad_x * 2.0
    }

    /// Minimum row height with one text line.
    pub(crate) fn min_row_height(self) -> f32 {
        self.line_h.max(self.font * 1.5) + self.pad_y * 2.0
    }
}

/// Per-column minimum width returned by [`column_min_width`].
pub(crate) fn column_min_width(metrics: TableMetrics, line_width: f32, widest_atom: f32) -> f32 {
    let padding = metrics.padding_x();
    let floor = (metrics.font * WRAP_MIN).max(widest_atom).min(line_width);
    floor + padding
}

/// Split `width` among columns: first reserve every column's minimum width,
/// then share the remaining room evenly; columns that reach their natural
/// width drop out and leave the rest to the others. If even the minimum
/// widths do not fit, keep them and let the table scroll horizontally.
///
/// Mirrors `winc-typeset`'s `column_widths`.
pub(crate) fn column_widths(min: &[f32], max: &[f32], width: f32) -> Vec<f32> {
    if max.iter().sum::<f32>() <= width {
        return max.to_vec();
    }
    let mut room = width - min.iter().sum::<f32>();
    if room <= 0.0 {
        return min.to_vec();
    }
    let mut grow: Vec<_> = min.iter().zip(max).map(|(lo, hi)| hi - lo).collect();
    grow.sort_unstable_by(f32::total_cmp);
    let mut share = 0.0;
    for (i, &extra) in grow.iter().enumerate() {
        share = room / (grow.len() - i) as f32;
        if share <= extra {
            break;
        }
        room -= extra;
    }
    min.iter()
        .zip(max)
        .map(|(lo, hi)| (lo + share).min(*hi))
        .collect()
}

/// Place a table of width `total` in a body column of width `width`.
///
/// `x` is the table's left edge relative to the body column left (`0` for a
/// table at the column start). Returns the adjusted left edge and, only when
/// the table must scroll, the visible strip width. When wider than the column
/// the table uses the surrounding margins (`bleed`) first: centered around the
/// column, shifting further left when the right margin runs out, but never
/// past the left margin. Otherwise it is left aligned.
pub(crate) fn table_place(x: f32, width: f32, total: f32, bleed: (f32, f32)) -> (f32, Option<f32>) {
    if total <= width + 0.5 {
        return (x, None);
    }
    let (left, right) = table_bleed(x, bleed);
    let extra = total - width;
    if extra <= left + right + 0.5 {
        let least = (extra - right).clamp(0.0, left);
        let shift = (extra / 2.0).clamp(least, left).round();
        return (x - shift, None);
    }
    (x - left, Some(width + left + right))
}

/// Margins a table may occupy: an indented table leaves its left edge alone
/// and only grows rightwards.
pub(crate) fn table_bleed(x: f32, bleed: (f32, f32)) -> (f32, f32) {
    (if x <= 0.0 { bleed.0 } else { 0.0 }, bleed.1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_match_winc_scale() {
        let m = TableMetrics::from_base(15.0);
        assert_eq!(m.font, 13.0);
        assert_eq!(m.pad_x, 11.0);
        assert_eq!(m.pad_y, 7.0);
        assert_eq!(m.line_h, 19.5);
        assert_eq!(m.min_row_height(), 33.5);
    }

    #[test]
    fn natural_width_fits_without_allocation() {
        let min = [50.0, 50.0];
        let max = [120.0, 80.0];
        assert_eq!(column_widths(&min, &max, 300.0), vec![120.0, 80.0]);
    }

    #[test]
    fn minimum_widths_survive_when_too_narrow() {
        let min = [100.0, 100.0];
        let max = [300.0, 300.0];
        assert_eq!(column_widths(&min, &max, 150.0), vec![100.0, 100.0]);
    }

    #[test]
    fn equal_extra_is_shared_evenly() {
        let min = [100.0, 100.0];
        let max = [200.0, 200.0];
        assert_eq!(column_widths(&min, &max, 300.0), vec![150.0, 150.0]);
    }

    #[test]
    fn narrow_natural_column_caps_and_passes_room_on() {
        // grow = [20, 200]; room = 100 -> first gets 50 share but caps at 120,
        // the rest (80) goes to the second column.
        let min = [100.0, 100.0];
        let max = [120.0, 300.0];
        let out = column_widths(&min, &max, 300.0);
        assert_eq!(out, vec![120.0, 180.0]);
    }

    #[test]
    fn table_place_left_aligns_when_fitting() {
        assert_eq!(table_place(0.0, 716.0, 400.0, (300.0, 300.0)), (0.0, None));
    }

    #[test]
    fn table_place_bleeds_centered_into_margins() {
        let bleed = (300.0, 300.0);
        // total 900 -> extra 184; centered shift 92.
        let (x, scroll) = table_place(0.0, 716.0, 900.0, bleed);
        assert_eq!(x, -92.0);
        assert!(scroll.is_none());
    }

    #[test]
    fn table_place_clamps_shift_when_right_margin_is_smaller() {
        let bleed = (300.0, 20.0);
        // total 900 -> extra 184, least=(184-20)=164, centered 92 clamped to 164.
        let (x, scroll) = table_place(0.0, 716.0, 900.0, bleed);
        assert_eq!(x, -164.0);
        assert!(scroll.is_none());
    }

    #[test]
    fn table_place_scrolls_when_margins_cannot_hold_it() {
        let bleed = (100.0, 100.0);
        let (x, scroll) = table_place(0.0, 716.0, 1200.0, bleed);
        assert_eq!(x, -100.0);
        assert_eq!(scroll, Some(916.0));
    }

    #[test]
    fn table_bleed_disabled_for_indented_table_left_side() {
        assert_eq!(table_bleed(12.0, (300.0, 200.0)), (0.0, 200.0));
        assert_eq!(table_bleed(0.0, (300.0, 200.0)), (300.0, 200.0));
    }
}
