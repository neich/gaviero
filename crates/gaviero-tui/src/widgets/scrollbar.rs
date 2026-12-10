//! Shared scrollbar rendering for all panels.

use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Style},
};

const TRACK_FG: Color = Color::Rgb(60, 65, 75);
const TRACK_BG: Color = Color::Rgb(36, 40, 47);
const THUMB_FG: Color = Color::Rgb(110, 118, 135);
const THUMB_BG: Color = Color::Rgb(80, 86, 100);
pub(crate) const DIFF_MARKER_FG: Color = Color::Rgb(220, 80, 80);

/// Render a vertical scrollbar on the right edge of `area`.
///
/// - `total_items`: total number of scrollable units (lines, entries, etc.)
/// - `visible_items`: how many units fit in the viewport
/// - `scroll_offset`: index of the first visible unit
///
/// The scrollbar occupies the rightmost column of `area`.
/// If all content is visible (`total_items <= visible_items`), a subtle
/// full-height track is still drawn for visual consistency.
pub fn render_scrollbar(
    area: Rect,
    buf: &mut Buffer,
    total_items: usize,
    visible_items: usize,
    scroll_offset: usize,
) {
    render_scrollbar_inner(area, buf, total_items, visible_items, scroll_offset, &[]);
}

/// Render a vertical scrollbar with red marks at the rows that map to
/// `diff_indices` (item indices that contain a diff change). The marks make it
/// easy to navigate to changes that lie outside the current viewport.
///
/// `diff_indices` count in the same unit as `total_items` and `scroll_offset`:
/// the rows the panel draws. A panel that wraps or folds has to translate its
/// changed lines into those rows first, or the marks drift away from the
/// thumb that scrolls over them.
pub fn render_scrollbar_with_diff_markers(
    area: Rect,
    buf: &mut Buffer,
    total_items: usize,
    visible_items: usize,
    scroll_offset: usize,
    diff_indices: &[usize],
) {
    render_scrollbar_inner(
        area,
        buf,
        total_items,
        visible_items,
        scroll_offset,
        diff_indices,
    );
}

fn render_scrollbar_inner(
    area: Rect,
    buf: &mut Buffer,
    total_items: usize,
    visible_items: usize,
    scroll_offset: usize,
    diff_indices: &[usize],
) {
    if area.height == 0 || area.width == 0 {
        return;
    }

    let x = area.x + area.width.saturating_sub(1);
    let track_height = area.height as usize;

    let track_style = Style::default().fg(TRACK_FG).bg(TRACK_BG);
    let thumb_style = Style::default().fg(THUMB_FG).bg(THUMB_BG);
    let diff_track_style = Style::default().fg(DIFF_MARKER_FG).bg(TRACK_BG);
    let diff_thumb_style = Style::default().fg(DIFF_MARKER_FG).bg(THUMB_BG);

    let (thumb_start, thumb_size) = if total_items <= visible_items {
        (0, track_height)
    } else {
        let size = ((visible_items as f64 / total_items as f64) * track_height as f64)
            .round()
            .max(1.0) as usize;
        let max_scroll = total_items.saturating_sub(visible_items);
        let fraction = scroll_offset as f64 / max_scroll.max(1) as f64;
        let start = (fraction * track_height.saturating_sub(size).max(1) as f64).round() as usize;
        (start, size)
    };

    let thumb_end = thumb_start + thumb_size;

    let mut rows_with_diff = vec![false; track_height];
    for &idx in diff_indices {
        if let Some(row) = marker_row(idx, total_items, visible_items, track_height) {
            rows_with_diff[row] = true;
        }
    }

    for (row, &has_diff) in rows_with_diff.iter().enumerate() {
        let y = area.y + row as u16;
        if x < buf.area.right() && y < buf.area.bottom() {
            let in_thumb = row >= thumb_start && row < thumb_end;

            match (in_thumb, has_diff) {
                (true, true) => {
                    buf[(x, y)].set_char('█').set_style(diff_thumb_style);
                }
                (true, false) => {
                    buf[(x, y)].set_char('█').set_style(thumb_style);
                }
                (false, true) => {
                    buf[(x, y)].set_char('▎').set_style(diff_track_style);
                }
                (false, false) => {
                    buf[(x, y)].set_char('│').set_style(track_style);
                }
            }
        }
    }
}

/// Track row of the mark for item `idx`, `None` when there is no such item.
///
/// Scrollable content is mapped onto the whole track, like the thumb. Content
/// that fits is not stretched: the track then stands for the viewport, so the
/// mark sits beside the row the item is drawn on.
fn marker_row(
    idx: usize,
    total_items: usize,
    visible_items: usize,
    track_height: usize,
) -> Option<usize> {
    if idx >= total_items || track_height == 0 {
        return None;
    }
    let span = total_items.max(visible_items);
    Some((idx * track_height / span).min(track_height - 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(area: Rect, buf: &Buffer) -> String {
        let x = area.right() - 1;
        (area.y..area.bottom()).map(|y| buf[(x, y)].symbol().to_string()).collect()
    }

    #[test]
    fn scrollable_content_is_mapped_onto_the_whole_track() {
        assert_eq!(marker_row(0, 100, 20, 20), Some(0));
        assert_eq!(marker_row(50, 100, 20, 20), Some(10));
        assert_eq!(marker_row(99, 100, 20, 20), Some(19));
        assert_eq!(marker_row(100, 100, 20, 20), None, "past the last item");
    }

    #[test]
    fn content_that_fits_marks_the_row_it_is_drawn_on() {
        // Ten rows in a twenty-row pane: item 5 is drawn on row 5, not row 10.
        assert_eq!(marker_row(5, 10, 20, 20), Some(5));
        assert_eq!(marker_row(9, 10, 20, 20), Some(9));
        assert_eq!(marker_row(0, 0, 20, 20), None, "nothing to mark");
        assert_eq!(marker_row(0, 10, 20, 0), None, "no track");
    }

    #[test]
    fn marks_are_drawn_on_track_and_thumb() {
        let area = Rect::new(0, 0, 1, 10);
        let mut buf = Buffer::empty(area);
        // 100 rows, 10 visible, scrolled to the top: rows 0 and 95 changed.
        render_scrollbar_with_diff_markers(area, &mut buf, 100, 10, 0, &[0, 95]);
        assert_eq!(column(area, &buf), "█││││││││▎");
        assert_eq!(buf[(0, 0)].fg, DIFF_MARKER_FG, "a mark under the thumb stays red");
        assert_eq!(buf[(0, 9)].fg, DIFF_MARKER_FG);
    }
}
