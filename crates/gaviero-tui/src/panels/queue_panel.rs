//! QUEUE side panel (`Alt+u`): the project's prompt queue — state and
//! rendering. What the keys do and when an item runs is in
//! [`crate::app::queue_run`]; the queue itself is
//! [`gaviero_core::prompt_queue::PromptQueue`].
//!
//! Layout, top to bottom: a header (running or paused, waiting items, queue
//! reviews still open), one notice row, the item list, the prompt box (the
//! chat's own box: `@file`, `$skill`, Alt+Enter newlines) and a key footer.

use std::collections::HashSet;
use std::path::PathBuf;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};

use gaviero_core::prompt_queue::{ItemState, PromptQueue, QueueItem};

use crate::theme;
use crate::widgets::prompt_input::{self, PromptInput};
use crate::widgets::render_utils::write_text;

/// Where the panel's keys go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueFocus {
    List,
    Input,
}

/// What the panel shows besides the queue, read from `App` by the caller so
/// the render path never asks core anything.
#[derive(Debug, Default)]
pub struct QueueView {
    /// Turn ids whose TURN REVIEW is still open.
    pub reviews_open: HashSet<String>,
}

pub struct QueuePanelState {
    pub queue: PromptQueue,
    /// The folder holding `.gaviero/queue.json`; `None` = no queue (editor-only
    /// session, or no workspace root).
    pub root: Option<PathBuf>,
    /// The file could not be read: the queue is not used and never saved, so
    /// the file is not overwritten.
    pub load_error: Option<String>,
    /// Index into `queue.items`.
    pub selected: usize,
    /// First list row shown.
    pub scroll: usize,
    pub focus: QueueFocus,
    /// The item whose text is in the box; `None` while adding a new one.
    pub editing: Option<String>,
    pub prompt: PromptInput,
    /// The user's box size (`Alt+Up/Down`), 0 = fit the text.
    pub prompt_rows: u16,
    /// `d` was pressed once on this item; a second `d` deletes it.
    pub confirm_delete: Option<String>,
    /// The last thing the panel has to say, and whether it is a problem.
    pub notice: Option<(String, bool)>,
    /// The list's rows on screen, for clicks.
    pub list_rect: Rect,
}

impl QueuePanelState {
    /// No queue: what tests and editor-only sessions get.
    pub fn disabled() -> Self {
        Self {
            queue: PromptQueue::new(),
            root: None,
            load_error: None,
            selected: 0,
            scroll: 0,
            focus: QueueFocus::Input,
            editing: None,
            prompt: PromptInput::new(),
            prompt_rows: 0,
            confirm_delete: None,
            notice: None,
            list_rect: Rect::default(),
        }
    }

    /// Whether items can be added and run.
    pub fn usable(&self) -> bool {
        self.root.is_some() && self.load_error.is_none()
    }

    pub fn selected_item(&self) -> Option<&QueueItem> {
        self.queue.items.get(self.selected)
    }

    pub fn clamp_selection(&mut self) {
        let n = self.queue.items.len();
        if n == 0 {
            self.selected = 0;
        } else if self.selected >= n {
            self.selected = n - 1;
        }
    }

    pub fn set_notice(&mut self, text: impl Into<String>, problem: bool) {
        self.notice = Some((text.into(), problem));
    }

    /// The list row at a screen position, as an index into `queue.items`.
    pub fn item_at(&self, col: u16, row: u16) -> Option<usize> {
        let r = self.list_rect;
        if col < r.x || col >= r.right() || row < r.y || row >= r.bottom() {
            return None;
        }
        let index = self.scroll + (row - r.y) as usize;
        (index < self.queue.items.len()).then_some(index)
    }

    pub fn render(&mut self, area: Rect, buf: &mut Buffer, focused: bool, view: &QueueView) {
        for y in area.y..area.bottom() {
            for x in area.x..area.right() {
                buf[(x, y)]
                    .set_char(' ')
                    .set_style(Style::default().bg(theme::PANEL_BG));
            }
        }
        if area.height < 4 || area.width < 8 {
            return;
        }
        let right = area.right();

        // Header.
        write_text(buf, area.x, area.y, right, &self.header(view), bold(theme::WARNING));

        // Notice.
        let notice_y = area.y + 1;
        if let Some(problem) = &self.load_error {
            let text = format!(" ⚠ queue file unreadable, not used: {problem}");
            write_text(buf, area.x, notice_y, right, &text, fg(theme::ERROR));
        } else if let Some((text, problem)) = &self.notice {
            let color = if *problem { theme::ERROR } else { theme::TEXT_DIM };
            write_text(buf, area.x, notice_y, right, &format!(" {text}"), fg(color));
        }

        // Footer and prompt box, from the bottom up.
        let footer_y = area.bottom() - 1;
        write_text(buf, area.x, footer_y, right, self.footer(), fg(theme::TEXT_DIM));

        let box_height = prompt_input::box_height(
            self.prompt_rows,
            self.prompt.visual_line_count(area.width),
            (area.height / 2).max(3),
        )
        .min(area.height.saturating_sub(4).max(1));
        let box_area = Rect {
            x: area.x,
            y: footer_y.saturating_sub(box_height),
            width: area.width,
            height: box_height,
        };

        // The list fills what is left between the notice and the box.
        let list_y = notice_y + 1;
        let list = Rect {
            x: area.x,
            y: list_y,
            width: area.width,
            height: box_area.y.saturating_sub(list_y),
        };
        self.list_rect = list;
        self.render_list(list, buf, focused && self.focus == QueueFocus::List, view);

        // Box last: its popup may cover the list.
        self.prompt.area = Some(box_area);
        for y in box_area.y..box_area.bottom() {
            for x in box_area.x..box_area.right() {
                buf[(x, y)]
                    .set_char(' ')
                    .set_style(Style::default().bg(theme::INPUT_BG));
            }
        }
        let editing_hint;
        let hint = match self.editing.as_deref().and_then(|id| self.queue.position(id)) {
            Some(pos) => {
                editing_hint = format!("Editing #{pos} — Enter saves, Esc cancels");
                editing_hint.as_str()
            }
            None if !self.usable() => "The queue is not available",
            None => "New queue item — Enter adds it, /reset starts the agent fresh",
        };
        let input_focused = focused && self.focus == QueueFocus::Input;
        prompt_input::render_input(
            box_area,
            buf,
            &prompt_input::InputView {
                input: &self.prompt.input,
                label: PromptInput::LABEL,
                hint: Some(hint),
                show_caret: input_focused,
            },
        );
        if input_focused
            && self.prompt.autocomplete.is_open()
            && let Some(popup) =
                prompt_input::popup_area(box_area, area, self.prompt.autocomplete.matches.len())
        {
            prompt_input::render_autocomplete(&self.prompt.autocomplete, popup, buf);
        }
    }

    fn header(&self, view: &QueueView) -> String {
        let state = if self.queue.running {
            "▶ running"
        } else {
            "⏸ paused"
        };
        let mut parts = vec![format!(" QUEUE  {state}")];
        let waiting = self.queue.waiting_count();
        parts.push(format!("{waiting} waiting"));
        let reviews = self
            .queue
            .items
            .iter()
            .filter_map(|i| i.turn_id.as_deref())
            .filter(|t| view.reviews_open.contains(*t))
            .count();
        if reviews > 0 {
            parts.push(format!(
                "{reviews} review{} open",
                if reviews == 1 { "" } else { "s" }
            ));
        }
        parts.join(" · ")
    }

    fn footer(&self) -> &'static str {
        match (self.focus, self.editing.is_some()) {
            (QueueFocus::Input, true) => " Enter save · Alt+Enter newline · Esc cancel",
            (QueueFocus::Input, false) => " Enter add · Alt+Enter newline · Tab list",
            (QueueFocus::List, _) => {
                " s start/pause · e edit · d delete · v review · Tab type"
            }
        }
    }

    fn render_list(&mut self, list: Rect, buf: &mut Buffer, focused: bool, view: &QueueView) {
        if list.height == 0 {
            return;
        }
        let items = &self.queue.items;
        if items.is_empty() {
            let text = " No items. Type a prompt below and press Enter.";
            write_text(buf, list.x, list.y, list.right(), text, fg(theme::TEXT_DIM));
            return;
        }
        // Keep the selection in view.
        let rows = list.height as usize;
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + rows {
            self.scroll = self.selected + 1 - rows;
        }
        self.scroll = self.scroll.min(items.len().saturating_sub(1));

        for (row, (index, item)) in items
            .iter()
            .enumerate()
            .skip(self.scroll)
            .take(rows)
            .enumerate()
        {
            let y = list.y + row as u16;
            let selected = index == self.selected;
            let bg = match (selected, focused) {
                (true, true) => theme::FOCUSED_SELECTION_BG,
                (true, false) => theme::DARK_BG,
                _ => theme::PANEL_BG,
            };
            for x in list.x..list.right() {
                buf[(x, y)].set_char(' ').set_style(Style::default().bg(bg));
            }
            let (glyph, color) = glyph(item.state);
            let head = format!(" #{:<2} {glyph} ", index + 1);
            let x = write_text(buf, list.x, y, list.right(), &head, fg(color).bg(bg));

            // Right-hand tag: the review still open, or why it stopped.
            let tag = item_tag(item, view);
            let tag_width = tag.as_ref().map_or(0, |(t, _)| t.chars().count() as u16 + 1);
            let text_end = list.right().saturating_sub(tag_width);
            let text = item_label(item);
            let style = if item.is_reset() {
                fg(theme::TEXT_DIM).bg(bg)
            } else if item.state == ItemState::Waiting || item.state == ItemState::Running {
                fg(theme::TEXT_BRIGHT).bg(bg)
            } else {
                fg(theme::TEXT_FG).bg(bg)
            };
            write_text(buf, x, y, text_end, &fit(&text, text_end.saturating_sub(x)), style);
            if let Some((tag, color)) = tag {
                write_text(buf, text_end + 1, y, list.right(), &tag, fg(color).bg(bg));
            }
            if self.confirm_delete.as_deref() == Some(item.id.as_str()) {
                let warn = " d again deletes ";
                let wx = list.right().saturating_sub(warn.chars().count() as u16);
                write_text(buf, wx, y, list.right(), warn, bold(Color::Black).bg(theme::WARNING));
            }
        }
    }
}

fn glyph(state: ItemState) -> (&'static str, Color) {
    match state {
        ItemState::Waiting => ("·", theme::TEXT_FG),
        ItemState::Running => ("▶", theme::ACCENT),
        ItemState::Done => ("✓", theme::SUCCESS),
        ItemState::Failed => ("✗", theme::ERROR),
        ItemState::Cancelled => ("⊘", theme::WARNING),
    }
}

/// The item's first line, or what a `/reset` item does.
fn item_label(item: &QueueItem) -> String {
    if item.is_reset() {
        return "↺ /reset — fresh agent session".to_string();
    }
    let mut lines = item.text.lines();
    let first = lines.next().unwrap_or("").trim().to_string();
    if lines.next().is_some() {
        format!("{first} …")
    } else {
        first
    }
}

fn item_tag(item: &QueueItem, view: &QueueView) -> Option<(String, Color)> {
    if item
        .turn_id
        .as_deref()
        .is_some_and(|t| view.reviews_open.contains(t))
    {
        return Some(("review".to_string(), theme::WARNING));
    }
    match item.state {
        ItemState::Failed | ItemState::Cancelled => item
            .note
            .as_deref()
            .map(|n| (fit(n, 24), theme::TEXT_DIM)),
        _ => None,
    }
}

/// `text` cut to `width` cells with a trailing `…`.
fn fit(text: &str, width: u16) -> String {
    let width = width as usize;
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let mut out: String = chars[..width - 1].iter().collect();
    out.push('…');
    out
}

fn fg(color: Color) -> Style {
    Style::default().fg(color)
}

fn bold(color: Color) -> Style {
    Style::default().fg(color).add_modifier(Modifier::BOLD)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(state: &mut QueuePanelState, view: &QueueView, w: u16, h: u16) -> Vec<String> {
        let area = Rect::new(0, 0, w, h);
        let mut buf = Buffer::empty(area);
        state.render(area, &mut buf, true, view);
        (0..h)
            .map(|y| (0..w).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>())
            .collect()
    }

    fn usable() -> QueuePanelState {
        let mut s = QueuePanelState::disabled();
        s.root = Some(PathBuf::from("/nonexistent"));
        s
    }

    #[test]
    fn empty_queue_explains_how_to_add() {
        let mut s = usable();
        let rows = screen(&mut s, &QueueView::default(), 70, 12);
        assert!(rows[0].contains("QUEUE  ⏸ paused · 0 waiting"), "{rows:?}");
        assert!(rows.iter().any(|r| r.contains("No items.")), "{rows:?}");
        assert!(rows.iter().any(|r| r.contains("New queue item")), "{rows:?}");
    }

    #[test]
    fn items_show_their_state_number_and_open_review() {
        let mut s = usable();
        let a = s.queue.add("fix the login bug\nwith details", 1).unwrap();
        s.queue.add("/reset", 2).unwrap();
        let c = s.queue.add("add tests", 3).unwrap();
        s.queue.start_item(&a, Some("t-a".into()), 4);
        s.queue.finish_item(&a, ItemState::Done, None, 5);
        s.queue.start_item(&c, Some("t-c".into()), 6);
        s.queue.running = true;
        let view = QueueView {
            reviews_open: ["t-a".to_string()].into_iter().collect(),
        };
        let rows = screen(&mut s, &view, 70, 12);
        assert!(rows[0].contains("▶ running · 1 waiting · 1 review open"), "{rows:?}");
        let list = rows.join("\n");
        assert!(list.contains("#1  ✓ fix the login bug …"), "{list}");
        assert!(list.contains("review"), "{list}");
        assert!(list.contains("#2  · ↺ /reset — fresh agent session"), "{list}");
        assert!(list.contains("#3  ▶ add tests"), "{list}");
    }

    #[test]
    fn an_unreadable_file_is_reported_in_the_notice_row() {
        let mut s = usable();
        s.load_error = Some("parsing queue.json".into());
        let rows = screen(&mut s, &QueueView::default(), 70, 10);
        assert!(rows[1].contains("queue file unreadable"), "{rows:?}");
        assert!(rows.iter().any(|r| r.contains("not available")), "{rows:?}");
    }

    #[test]
    fn clicks_map_to_items_below_the_header() {
        let mut s = usable();
        s.queue.add("one", 1).unwrap();
        s.queue.add("two", 1).unwrap();
        let _ = screen(&mut s, &QueueView::default(), 60, 12);
        let y = s.list_rect.y;
        assert_eq!(s.item_at(3, y), Some(0));
        assert_eq!(s.item_at(3, y + 1), Some(1));
        assert_eq!(s.item_at(3, y + 2), None);
        assert_eq!(s.item_at(3, 0), None);
    }
}
