use ratatui::{buffer::Buffer as RataBuf, layout::Rect, style::Color};
use unicode_width::UnicodeWidthChar;

use crate::theme::{CURRENT_LINE_BG, SEARCH_HIGHLIGHT_BG, SELECTION_BG};

use gaviero_core::turn_capture::authors::Author;

use super::buffer::{Buffer, DiffMark};
use super::diff::DiffKind;
use super::fold::FoldMarker;
use super::highlight::{HighlightConfig, StyledSpan, run_highlights};
use crate::theme::Theme;

/// Per-line backgrounds used to tint a diff-view buffer's rendered lines (the
/// markdown preview of a diff tab uses the same ones).
pub(crate) const DIFF_ADD_BG: Color = Color::Rgb(40, 65, 42);
pub(crate) const DIFF_REM_BG: Color = Color::Rgb(65, 40, 40);
pub(crate) const DIFF_ADD_GUTTER_FG: Color = Color::Rgb(80, 200, 80);
pub(crate) const DIFF_REM_GUTTER_FG: Color = Color::Rgb(220, 80, 80);
/// The same for lines that somebody else than the turn's agent changed: blue
/// and violet.
pub(crate) const DIFF_OTHER_ADD_BG: Color = Color::Rgb(34, 54, 88);
pub(crate) const DIFF_OTHER_REM_BG: Color = Color::Rgb(66, 42, 88);
pub(crate) const DIFF_OTHER_ADD_GUTTER_FG: Color = Color::Rgb(96, 165, 250);
pub(crate) const DIFF_OTHER_REM_GUTTER_FG: Color = Color::Rgb(192, 132, 252);
/// Settings keys a more specific layer overrides: dimmed and struck out.
const SETTINGS_OVERRIDDEN_FG: Color = Color::Rgb(128, 134, 148);
/// Settings keys overriding a broader layer: amber, underlined.
const SETTINGS_OVERRIDES_FG: Color = Color::Rgb(222, 172, 92);

/// Column of the gutter that carries the clickable fold arrow, relative to the
/// editor area's left edge. The mouse handler hit-tests against this.
pub const FOLD_COLUMN_OFFSET: u16 = 0;
/// Arrow for a region whose body is on screen.
const FOLD_EXPANDED: char = '▾';
/// Arrow for a region whose body is hidden.
const FOLD_COLLAPSED: char = '▸';
/// Drawn after the text of a collapsed header line.
const FOLD_ELLIPSIS: &str = "⋯";

/// How an added or removed line of a diff tab is drawn.
pub(crate) struct DiffTint {
    pub bg: Color,
    pub gutter_fg: Color,
    pub sign: char,
}

/// `None` for the lines of a merge conflict, which have colours of their own.
pub(crate) fn diff_tint(mark: DiffMark) -> Option<DiffTint> {
    let (bg, gutter_fg, sign) = match (mark.kind, mark.by_other) {
        (DiffKind::Added, false) => (DIFF_ADD_BG, DIFF_ADD_GUTTER_FG, '+'),
        (DiffKind::Added, true) => (DIFF_OTHER_ADD_BG, DIFF_OTHER_ADD_GUTTER_FG, '+'),
        (DiffKind::Removed, false) => (DIFF_REM_BG, DIFF_REM_GUTTER_FG, '-'),
        (DiffKind::Removed, true) => (DIFF_OTHER_REM_BG, DIFF_OTHER_REM_GUTTER_FG, '-'),
        _ => return None,
    };
    Some(DiffTint { bg, gutter_fg, sign })
}

pub struct EditorView<'a> {
    pub buffer: &'a Buffer,
    pub theme: &'a Theme,
    pub highlight_config: Option<&'a HighlightConfig>,
    pub focused: bool,
}

impl<'a> EditorView<'a> {
    pub fn new(
        buffer: &'a Buffer,
        theme: &'a Theme,
        highlight_config: Option<&'a HighlightConfig>,
        focused: bool,
    ) -> Self {
        Self {
            buffer,
            theme,
            highlight_config,
            focused,
        }
    }

    /// Render the editor into the given area.
    pub fn render(&self, area: Rect, buf: &mut RataBuf) {
        if area.width == 0 || area.height == 0 {
            return;
        }

        let line_count = self.buffer.line_count();
        let gutter_width = gutter_width(line_count);
        // Reserve 1 column on the right for the scrollbar
        let scrollbar_width: u16 = 1;
        let code_area = Rect {
            x: area.x + gutter_width,
            y: area.y,
            width: area.width.saturating_sub(gutter_width + scrollbar_width),
            height: area.height,
        };

        let content_width = code_area.width as usize;
        let layout = self.buffer.wrap_layout(content_width);
        let scroll_lines = layout.len();

        // Compute highlights for visible range
        let spans = self.compute_highlights(code_area.height as usize, content_width);

        // Render each visible line (logical or wrapped visual row)
        let top = self.buffer.scroll.top_line;
        let default_style = self.theme.default_style();
        for row in 0..area.height as usize {
            let visual_idx = top + row;
            let y = area.y + row as u16;

            if visual_idx >= scroll_lines {
                for col in 0..area.width {
                    let cx = area.x + col;
                    if cx < buf.area().right() {
                        buf[(cx, y)].set_char(' ').set_style(default_style);
                    }
                }
                continue;
            }

            let seg = &layout.segments[visual_idx];
            self.render_gutter(
                seg.logical_line,
                seg.start_col == 0,
                area.x,
                y,
                gutter_width,
                buf,
            );
            self.render_code_line(
                seg.logical_line,
                seg.start_col,
                seg.end_col,
                &spans,
                code_area.x,
                y,
                code_area.width,
                buf,
            );
        }

        // Render cursor if focused
        if self.focused {
            self.render_cursor(code_area, &layout, buf);
        }

        // Render scrollbar on the right edge. In diff-view mode, mark the rows
        // that contain Added/Removed lines in red so the user can navigate to
        // changes that lie outside the current viewport.
        if self.buffer.diff_view.is_some() {
            crate::widgets::scrollbar::render_scrollbar_with_diff_markers(
                area,
                buf,
                scroll_lines,
                area.height as usize,
                self.buffer.scroll.top_line,
                &diff_marked_rows(self.buffer, &layout),
            );
        } else {
            crate::widgets::scrollbar::render_scrollbar(
                area,
                buf,
                scroll_lines,
                area.height as usize,
                self.buffer.scroll.top_line,
            );
        }
    }

    fn render_gutter(
        &self,
        line_idx: usize,
        show_line_number: bool,
        x: u16,
        y: u16,
        gutter_width: u16,
        buf: &mut RataBuf,
    ) {
        let is_current = line_idx == self.buffer.cursor.line;
        let tint = self.diff_tint(line_idx);

        // In diff view, recolor the gutter and replace the trailing space
        // with a `+` / `-` / ` ` indicator. Regular gutter otherwise.
        let style = match &tint {
            Some(tint) => ratatui::style::Style::default().fg(tint.gutter_fg),
            None if is_current => self.theme.ui_style("line_number.active"),
            None => self.theme.ui_style("line_number"),
        };

        let x_max = (x + gutter_width).min(buf.area().right());
        if !show_line_number {
            // Continuation row of a wrapped line: no number, no arrow.
            for cx in x..x_max {
                buf[(cx, y)].set_char(' ').set_style(style);
            }
            return;
        }

        // The arrow owns the leftmost cell; the number is right-aligned in what
        // is left once the trailing separator is reserved.
        let marker = self.buffer.fold_marker(line_idx);
        let (arrow, arrow_style) = match marker {
            FoldMarker::None => (' ', style),
            FoldMarker::Expanded => (FOLD_EXPANDED, style),
            // A collapsed block is the one gutter state worth spotting from
            // across the screen, so it borrows the active line-number colour.
            FoldMarker::Collapsed => (FOLD_COLLAPSED, self.theme.ui_style("line_number.active")),
        };
        if x < x_max {
            buf[(x + FOLD_COLUMN_OFFSET, y)]
                .set_char(arrow)
                .set_style(arrow_style);
        }

        let separator = tint.map_or(' ', |tint| tint.sign);
        let num_str = format!(
            "{:>width$}{separator}",
            line_idx + 1,
            width = (gutter_width as usize) - 2
        );
        for (i, ch) in num_str.chars().enumerate() {
            let cx = x + FOLD_COLUMN_OFFSET + 1 + i as u16;
            if cx < x_max {
                buf[(cx, y)].set_char(ch).set_style(style);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_code_line(
        &self,
        line_idx: usize,
        segment_start: usize,
        segment_end: usize,
        spans: &[StyledSpan],
        x: u16,
        y: u16,
        width: u16,
        buf: &mut RataBuf,
    ) {
        let line = self.buffer.text.line(line_idx);
        let left_col = if self.buffer.word_wrap {
            0
        } else {
            self.buffer.scroll.left_col
        };
        let is_current = line_idx == self.buffer.cursor.line;

        // Diff-view tint takes precedence over the current-line highlight.
        let tint = self.diff_tint(line_idx);

        // Background for current line / diff line
        let line_bg = match &tint {
            Some(tint) => Some(tint.bg),
            None if is_current => Some(CURRENT_LINE_BG),
            None => None,
        };

        // Determine the effective background for this row
        let row_bg = line_bg.unwrap_or(Color::Reset);

        // Clear the entire row with the base style so old chars don't linger
        let base_style = self.theme.default_style().bg(row_bg);
        for col in 0..width {
            let cell_x = x + col;
            if cell_x < buf.area().right() {
                buf[(cell_x, y)].set_char(' ').set_style(base_style);
            }
        }

        // Compute line byte start for span matching
        let line_byte_start = self.buffer.text.line_to_byte(line_idx);

        let tab_width = self.buffer.tab_width as usize;
        let mut char_idx: usize = 0; // index into rope chars (for selection/byte offset)
        // Wrapped segments always start at display column 0; non-wrap uses absolute
        // visual columns so horizontal scroll (left_col) can offset the line.
        let mut visual_col: usize = 0;

        for ch in line.chars() {
            if ch == '\n' || ch == '\r' {
                break;
            }
            if char_idx < segment_start {
                if !self.buffer.word_wrap {
                    if ch == '\t' {
                        visual_col = (visual_col / tab_width + 1) * tab_width;
                    } else {
                        visual_col += UnicodeWidthChar::width(ch).unwrap_or(1);
                    }
                }
                char_idx += 1;
                continue;
            }
            if char_idx >= segment_end {
                break;
            }

            let byte_offset = line_byte_start + line.char_to_byte(char_idx);

            // Compute style for this character
            let mut style = self.theme.default_style();
            for span in spans.iter() {
                if span.start_byte <= byte_offset && byte_offset < span.end_byte {
                    if let Some(fg) = span.style.fg {
                        style = style.fg(fg);
                    }
                    if span
                        .style
                        .add_modifier
                        .contains(ratatui::style::Modifier::BOLD)
                    {
                        style = style.add_modifier(ratatui::style::Modifier::BOLD);
                    }
                    if span
                        .style
                        .add_modifier
                        .contains(ratatui::style::Modifier::UNDERLINED)
                    {
                        style = style.add_modifier(ratatui::style::Modifier::UNDERLINED);
                    }
                }
            }

            // Settings layer highlights: the key text only, so selection and
            // search backgrounds still show through.
            if let Some(overridden) = self.settings_mark_at(line_idx, char_idx) {
                style = if overridden {
                    style
                        .fg(SETTINGS_OVERRIDDEN_FG)
                        .add_modifier(ratatui::style::Modifier::CROSSED_OUT)
                } else {
                    style
                        .fg(SETTINGS_OVERRIDES_FG)
                        .add_modifier(ratatui::style::Modifier::UNDERLINED)
                };
            }

            // Search highlight (orange background for matching chars)
            let in_search_match = self.is_in_search_match(line_idx, char_idx);
            let in_conflict = self.buffer.is_line_in_conflict(line_idx);

            if self.is_selected(line_idx, char_idx) {
                style = style.bg(SELECTION_BG);
            } else if in_search_match {
                style = style.bg(SEARCH_HIGHLIGHT_BG);
            } else if in_conflict {
                style = style.bg(crate::theme::CONFLICT_MARKER_BG);
            } else {
                style = style.bg(row_bg);
            }

            if ch == '\t' {
                // Expand tab to spaces up to next tab stop
                let next_stop = (visual_col / tab_width + 1) * tab_width;
                let spaces = next_stop - visual_col;
                for _ in 0..spaces {
                    if visual_col >= left_col {
                        let display_col = (visual_col - left_col) as u16;
                        if display_col < width {
                            let cell_x = x + display_col;
                            if cell_x < buf.area().right() {
                                buf[(cell_x, y)].set_char(' ').set_style(style);
                            }
                        }
                    }
                    visual_col += 1;
                }
            } else {
                let ch_w = UnicodeWidthChar::width(ch).unwrap_or(1);
                if visual_col >= left_col {
                    let display_col = (visual_col - left_col) as u16;
                    if display_col + (ch_w as u16) <= width {
                        let cell_x = x + display_col;
                        if cell_x < buf.area().right() {
                            buf[(cell_x, y)].set_char(ch).set_style(style);
                        }
                    }
                }
                visual_col += ch_w;
            }

            char_idx += 1;
        }

        // Mark a collapsed header so the hidden body is visible as content, not
        // just as a gutter state. Only on the row that ends the logical line.
        if self.buffer.fold_marker(line_idx) == FoldMarker::Collapsed
            && segment_end >= self.buffer.line_len(line_idx)
        {
            let ellipsis_col = visual_col + 1;
            if ellipsis_col >= left_col {
                let display_col = (ellipsis_col - left_col) as u16;
                if display_col < width {
                    let cell_x = x + display_col;
                    if cell_x < buf.area().right() {
                        let style = self
                            .theme
                            .ui_style("line_number.active")
                            .bg(line_bg.unwrap_or(Color::Reset));
                        buf[(cell_x, y)].set_symbol(FOLD_ELLIPSIS).set_style(style);
                    }
                }
            }
        }

        // A note after the last row of the line.
        if segment_end >= self.buffer.line_len(line_idx)
            && let Some((hint, fg)) = self.line_hint(line_idx, tint)
        {
            let style = self
                .theme
                .default_style()
                .fg(fg)
                .bg(row_bg)
                .add_modifier(ratatui::style::Modifier::ITALIC);
            let gap = if self.buffer.fold_marker(line_idx) == FoldMarker::Collapsed {
                4
            } else {
                2
            };
            let mut col = visual_col + gap;
            for ch in hint.chars() {
                let ch_w = UnicodeWidthChar::width(ch).unwrap_or(1);
                if col >= left_col {
                    let display_col = (col - left_col) as u16;
                    if display_col + ch_w as u16 > width {
                        break;
                    }
                    let cell_x = x + display_col;
                    if cell_x < buf.area().right() {
                        buf[(cell_x, y)].set_char(ch).set_style(style);
                    }
                }
                col += ch_w;
            }
        }
    }

    /// How line `line` of a diff tab is drawn; `None` when it is not changed.
    fn diff_tint(&self, line: usize) -> Option<DiffTint> {
        diff_tint(self.buffer.diff_view.as_ref()?.mark(line)?)
    }

    /// The note at the end of `line` and its colour: who changed it, in a diff
    /// of changes by several authors, or in a settings file which layers its
    /// keys override or are overridden by.
    fn line_hint(&self, line: usize, tint: Option<DiffTint>) -> Option<(String, Color)> {
        if let Some(dv) = &self.buffer.diff_view {
            let who = match dv.author(line)? {
                Author::Own => "this agent",
                Author::Other(label) => label,
            };
            return Some((format!("← {who}"), tint?.gutter_fg));
        }
        let (hint, overridden) = self.settings_hint(line)?;
        let fg = if overridden { SETTINGS_OVERRIDDEN_FG } else { SETTINGS_OVERRIDES_FG };
        Some((hint, fg))
    }

    /// `Some(overridden)` when `(line, col)` is inside a highlighted settings
    /// key; `overridden` = a more specific layer overrides it.
    fn settings_mark_at(&self, line: usize, col: usize) -> Option<bool> {
        let overlay = self.buffer.settings.as_ref()?;
        overlay
            .marks_on(line)
            .find(|m| col >= m.start_col && col < m.end_col)
            .map(|m| !m.overridden_by.is_empty())
    }

    /// The end-of-line note for `line`'s highlighted keys, and whether any of
    /// them is overridden.
    fn settings_hint(&self, line: usize) -> Option<(String, bool)> {
        let overlay = self.buffer.settings.as_ref()?;
        let marks: Vec<_> = overlay.marks_on(line).collect();
        if marks.is_empty() {
            return None;
        }
        let hint = marks
            .iter()
            .map(|m| m.hint())
            .collect::<Vec<_>>()
            .join(" | ");
        Some((hint, marks.iter().any(|m| !m.overridden_by.is_empty())))
    }

    fn render_cursor(&self, code_area: Rect, layout: &super::wrap::WrapLayout, buf: &mut RataBuf) {
        let cursor_line = self.buffer.cursor.line;
        let cursor_col = self.buffer.cursor.col;
        let top = self.buffer.scroll.top_line;
        let left = if self.buffer.word_wrap {
            0
        } else {
            self.buffer.scroll.left_col
        };

        let vline = layout.cursor_segment(cursor_line, cursor_col);
        if vline < top || vline >= top + code_area.height as usize {
            return;
        }

        let seg = match layout.segment_at(vline) {
            Some(s) => s,
            None => return,
        };
        // Column within the row as drawn: wrapped rows restart tab stops at
        // their own left edge, so measure from the segment start rather than
        // subtracting two whole-line visual columns.
        let rel_visual = self.buffer.segment_char_col_to_visual(seg, cursor_col);
        if rel_visual < left {
            return;
        }

        let screen_row = (vline - top) as u16;
        let screen_col = (rel_visual - left) as u16;

        if screen_col < code_area.width {
            let x = code_area.x + screen_col;
            let y = code_area.y + screen_row;
            if x < buf.area().right() && y < buf.area().bottom() {
                let cursor_style = self.theme.ui_style("cursor");
                let cell = &mut buf[(x, y)];
                cell.set_style(cursor_style);
            }
        }
    }

    fn compute_highlights(&self, viewport_height: usize, content_width: usize) -> Vec<StyledSpan> {
        let Some((start_byte, end_byte)) = self
            .buffer
            .highlight_viewport_byte_range(viewport_height, content_width)
        else {
            return Vec::new();
        };

        // Use regex-based markdown highlighter when there's no tree-sitter config
        if self.buffer.lang_name.as_deref() == Some("markdown") && self.highlight_config.is_none() {
            let source = self.buffer.text.to_string();
            return super::markdown::highlight_markdown(&source, self.theme, start_byte..end_byte);
        }

        let config = match self.highlight_config {
            Some(c) => c,
            None => return Vec::new(),
        };
        let tree = match &self.buffer.tree {
            Some(t) => t,
            None => return Vec::new(),
        };

        // Diff-view buffers concatenate old + new lines so tree-sitter
        // (correctly) emits ERROR nodes throughout — suppress the parse-error
        // underline overlay there.
        let with_errors = self.buffer.diff_view.is_none();
        run_highlights(
            tree,
            &self.buffer.text,
            config,
            self.theme,
            start_byte..end_byte,
            with_errors,
        )
    }

    /// Check if a character position is within the selection.
    fn is_selected(&self, line: usize, col: usize) -> bool {
        let anchor = match self.buffer.cursor.anchor {
            Some(a) => a,
            None => return false,
        };

        let head = (self.buffer.cursor.line, self.buffer.cursor.col);
        let (start, end) = if anchor <= head {
            (anchor, head)
        } else {
            (head, anchor)
        };

        if line < start.0 || line > end.0 {
            return false;
        }
        if line == start.0 && line == end.0 {
            return col >= start.1 && col < end.1;
        }
        if line == start.0 {
            return col >= start.1;
        }
        if line == end.0 {
            return col < end.1;
        }
        true
    }

    /// Check if a character position falls within a pre-computed search match.
    fn is_in_search_match(&self, line: usize, col: usize) -> bool {
        if self.buffer.search_highlight.is_none() {
            return false;
        }
        // Binary search or linear scan on pre-computed matches
        self.buffer
            .search_matches
            .iter()
            .any(|&(l, start, end)| l == line && col >= start && col < end)
    }
}

/// Visual rows of `layout` drawn from a changed line of a diff-view buffer.
///
/// The scrollbar counts rows, not file lines: with word wrap a line takes
/// several rows, so its file-line number would mark a spot above it.
fn diff_marked_rows(buffer: &Buffer, layout: &super::wrap::WrapLayout) -> Vec<usize> {
    let Some(dv) = buffer.diff_view.as_ref() else {
        return Vec::new();
    };
    layout
        .segments
        .iter()
        .enumerate()
        .filter(|(_, seg)| {
            dv.kinds
                .get(seg.logical_line)
                .is_some_and(|k| !matches!(k, DiffKind::Context))
        })
        .map(|(row, _)| row)
        .collect()
}

/// Calculate gutter width based on total line count.
///
/// Layout is `[fold arrow][line number][separator]`. The arrow column is always
/// reserved, even for a buffer with nothing foldable, so the code area never
/// shifts sideways as the user edits.
pub fn gutter_width(line_count: usize) -> u16 {
    let digits = if line_count == 0 {
        1
    } else {
        ((line_count as f64).log10().floor() as u16) + 1
    };
    digits + 3 // arrow + digits + space + separator
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_gutter_width() {
        // One column per digit, plus the fold arrow and the separator.
        assert_eq!(gutter_width(1), 4);
        assert_eq!(gutter_width(9), 4);
        assert_eq!(gutter_width(10), 5);
        assert_eq!(gutter_width(99), 5);
        assert_eq!(gutter_width(100), 6);
        assert_eq!(gutter_width(1000), 7);
    }

    #[test]
    fn settings_marks_strike_the_key_and_print_the_hint() {
        use gaviero_core::settings_overrides::KeyMark;
        let mut buffer = Buffer::empty();
        buffer.text = ropey::Rope::from_str("{
  \"a\": 1
}
");
        buffer.settings = Some(super::super::buffer::SettingsOverlay {
            global: true,
            marks: vec![KeyMark {
                line: 1,
                start_col: 2,
                end_col: 5,
                path: "a".into(),
                overrides: vec![],
                overridden_by: vec!["repo app".into()],
                extends: vec![],
                extended_by: vec![],
            }],
            text_hash: None,
        });
        let theme = Theme::builtin_default();
        let area = Rect::new(0, 0, 60, 4);
        let mut out = RataBuf::empty(area);
        EditorView::new(&buffer, &theme, None, false).render(area, &mut out);
        let row: String = (0..area.width).map(|x| out[(x, 1)].symbol()).collect();
        assert!(row.contains("\"a\": 1  ← overridden by repo app"), "{row:?}");
        let key_x = row.find('"').unwrap() as u16;
        assert!(out[(key_x, 1)].modifier.contains(ratatui::style::Modifier::CROSSED_OUT));
        assert_eq!(out[(key_x, 1)].fg, SETTINGS_OVERRIDDEN_FG);
    }

    /// Rows of the scrollbar column (the area's last) that carry a diff mark.
    fn marked_rows(area: Rect, out: &RataBuf) -> Vec<u16> {
        let x = area.right() - 1;
        (area.y..area.bottom())
            .filter(|&y| out[(x, y)].fg == crate::widgets::scrollbar::DIFF_MARKER_FG)
            .map(|y| y - area.y)
            .collect()
    }

    fn render_marks(buffer: &Buffer, area: Rect) -> Vec<u16> {
        let theme = Theme::builtin_default();
        let mut out = RataBuf::empty(area);
        EditorView::new(buffer, &theme, None, false).render(area, &mut out);
        marked_rows(area, &out)
    }

    #[test]
    fn diff_marks_stay_beside_the_change_with_word_wrap() {
        // Thirty long lines that wrap to several rows each, then one added
        // line at the end: its mark belongs at the bottom of the bar whether
        // or not the lines wrap.
        let long = "word ".repeat(30);
        let old: String = (0..30).map(|i| format!("{i} {long}\n")).collect();
        let new = format!("{old}added tail line\n");
        let mut buffer = Buffer::open_diff_view(std::path::Path::new("x.txt"), old, new).unwrap();
        let area = Rect::new(0, 0, 40, 20);

        buffer.word_wrap = false;
        assert_eq!(render_marks(&buffer, area), vec![18]);

        buffer.word_wrap = true;
        assert_eq!(render_marks(&buffer, area), vec![19], "file line 30 is visual row ~150");
    }

    #[test]
    fn a_wrapped_changed_line_is_marked_beside_every_row_it_takes() {
        // Short enough to fit the pane, so each mark sits on its own row.
        let long = "word ".repeat(15);
        let old = "keep\n".to_string();
        let new = format!("keep\n{long}\n");
        let mut buffer = Buffer::open_diff_view(std::path::Path::new("x.txt"), old, new).unwrap();
        buffer.word_wrap = true;
        let area = Rect::new(0, 0, 30, 20);
        let layout = buffer.wrap_layout((30 - gutter_width(buffer.line_count()) - 1) as usize);
        let changed: Vec<u16> = layout
            .segments
            .iter()
            .enumerate()
            .filter(|(_, s)| s.logical_line == 1)
            .map(|(row, _)| row as u16)
            .collect();
        assert!(changed.len() > 1, "the added line wraps: {changed:?}");
        assert_eq!(render_marks(&buffer, area), changed);
    }

    #[test]
    fn fold_column_is_the_leftmost_gutter_cell() {
        // The click handler treats `area.x` as the arrow column; that only
        // holds while the arrow is drawn first.
        assert_eq!(FOLD_COLUMN_OFFSET, 0);
        assert!(gutter_width(1) > FOLD_COLUMN_OFFSET + 1);
    }
}
