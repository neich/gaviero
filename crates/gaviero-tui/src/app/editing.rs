use super::*;

pub(super) fn handle_find_bar_action(app: &mut App, action: Action) {
    match action {
        Action::InsertChar(ch) => {
            app.find_input.insert_char(ch);
            app.update_find_highlight();
        }
        Action::Backspace => {
            app.find_input.backspace();
            app.update_find_highlight();
        }
        Action::Delete => {
            app.find_input.delete();
            app.update_find_highlight();
        }
        Action::DeleteWordBack => {
            app.find_input.delete_word_back();
            app.update_find_highlight();
        }
        Action::CursorLeft => app.find_input.move_left(),
        Action::CursorRight => app.find_input.move_right(),
        Action::WordLeft => app.find_input.move_word_left(),
        Action::WordRight => app.find_input.move_word_right(),
        Action::SelectLeft => app.find_input.select_left(),
        Action::SelectRight => app.find_input.select_right(),
        Action::SelectWordLeft => app.find_input.select_word_left(),
        Action::SelectWordRight => app.find_input.select_word_right(),
        Action::Home => app.find_input.move_home(),
        Action::End => app.find_input.move_end(),
        Action::SelectAll => app.find_input.select_all(),
        Action::Paste => {
            let text = app.get_clipboard();
            if !text.is_empty() {
                app.find_input.insert_str(&text);
                app.update_find_highlight();
            }
        }
        Action::Enter | Action::CursorDown => find_next(app),
        Action::CursorUp => {
            if preview_owns_find(app) {
                step_preview_find(app, PreviewFindStep::Prev);
                return;
            }
            if let Some(buf) = app.buffers.get_mut(app.active_buffer) {
                buf.find_prev_match();
            }
            app.ensure_editor_cursor_visible();
        }
        Action::Quit | Action::Escape | Action::FindInBuffer => close_find_bar(app),
        _ => {}
    }
}

/// Enter / Down in the find bar, and the workspace-search key while it is open.
pub(super) fn find_next(app: &mut App) {
    if preview_owns_find(app) {
        step_preview_find(app, PreviewFindStep::Next);
        return;
    }
    if let Some(buf) = app.buffers.get_mut(app.active_buffer) {
        buf.find_next_match();
    }
    app.ensure_editor_cursor_visible();
}

pub(super) fn close_find_bar(app: &mut App) {
    app.find_bar_active = false;
    app.preview_find_current = None;
    if let Some(buf) = app.buffers.get_mut(app.active_buffer) {
        buf.set_search_highlight(None);
    }
}

/// Whether the find bar searches the rendered preview instead of the source:
/// only when the preview is all there is on screen.
pub(super) fn preview_owns_find(app: &App) -> bool {
    preview_owns_folding(app)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum PreviewFindStep {
    /// The query changed: stay on the current match if it still matches,
    /// else the next one; with no current match, the first from the top of
    /// the view down.
    Refresh,
    Next,
    Prev,
}

/// Pick the match to move to. `current` is the last match jumped to;
/// `top` is the first preview line on screen. Wraps at both ends.
pub(super) fn pick_preview_match(
    matches: &[crate::panels::chat_markdown::PreviewMatch],
    current: Option<(usize, usize)>,
    top: usize,
    step: PreviewFindStep,
) -> Option<(usize, usize)> {
    let pos = |m: &crate::panels::chat_markdown::PreviewMatch| (m.line, m.start);
    let first = matches.first().map(pos)?;
    let last = matches.last().map(pos)?;
    let picked = match (step, current) {
        (PreviewFindStep::Refresh, Some(cur)) => matches.iter().map(pos).find(|&p| p >= cur),
        (PreviewFindStep::Next, Some(cur)) => matches.iter().map(pos).find(|&p| p > cur),
        (PreviewFindStep::Prev, Some(cur)) => matches.iter().map(pos).rev().find(|&p| p < cur),
        (PreviewFindStep::Prev, None) => matches.iter().map(pos).rev().find(|&(l, _)| l < top),
        (_, None) => matches.iter().map(pos).find(|&(l, _)| l >= top),
    };
    Some(picked.unwrap_or(if step == PreviewFindStep::Prev { last } else { first }))
}

/// Move the preview-only find to a match and scroll it into view.
fn step_preview_find(app: &mut App, step: PreviewFindStep) {
    use crate::panels::chat_markdown::preview_find_matches;

    let query = app.find_input.text.clone();
    let mut matches = preview_find_matches(&app.preview_lines, &query);
    if matches.is_empty() && unfold_preview_for_query(app, &query) {
        matches = preview_find_matches(&app.preview_lines, &query);
    }
    let picked = pick_preview_match(&matches, app.preview_find_current, app.preview_scroll(), step);
    app.preview_find_current = picked;
    let Some((line, _)) = picked else {
        return;
    };
    let top = app.preview_scroll();
    let rows = app.preview_viewport_lines.max(1);
    if line < top || line >= top + rows {
        app.set_preview_scroll(line.saturating_sub(rows / 3));
        super::render::clamp_preview_scroll(app, app.preview_lines.len());
    }
}

/// When `query` only matches inside collapsed preview sections, expand them
/// all and lay the preview out again. True when that happened.
fn unfold_preview_for_query(app: &mut App, query: &str) -> bool {
    use crate::panels::chat_markdown::preview_find_matches;

    let Some(preview) = app.layout.preview_area else {
        return false;
    };
    let inner = super::render::markdown_preview_inner(preview, app.preview_mode());
    let width = super::render::preview_content_width(inner);
    let style = app.theme.default_style();
    let Some(buf) = app.buffers.get_mut(app.active_buffer) else {
        return false;
    };
    if buf.preview_folds.is_empty() {
        return false;
    }
    let expanded =
        super::render::buffer_preview(buf, &Default::default(), width, style, &app.pictures);
    if preview_find_matches(&expanded.lines, query).is_empty() {
        return false;
    }
    buf.preview_folds.clear();
    buf.preview_outline = None;
    app.preview_line_count = expanded.lines.len();
    app.preview_lines = expanded.lines;
    app.preview_headings = expanded.headings;
    app.status_message = Some((
        "Expanded collapsed sections to show matches".to_string(),
        std::time::Instant::now(),
    ));
    true
}

pub(super) fn update_find_highlight(app: &mut App) {
    let query = app.find_input.text.clone();
    if preview_owns_find(app) {
        // Keep the source highlight for when the view goes back to split,
        // but leave the source cursor where it is.
        if let Some(buf) = app.buffers.get_mut(app.active_buffer) {
            buf.set_search_highlight((!query.is_empty()).then_some(query));
        }
        step_preview_find(app, PreviewFindStep::Refresh);
        return;
    }
    if let Some(buf) = app.buffers.get_mut(app.active_buffer) {
        if query.is_empty() {
            buf.set_search_highlight(None);
        } else {
            buf.set_search_highlight(Some(query));
            buf.find_next_match();
        }
    }
    app.ensure_editor_cursor_visible();
}

/// Viewport height and code-area width (gutter + scrollbar excluded).
pub(super) fn editor_viewport(buf_line_count: usize, area: Rect) -> (usize, usize) {
    let gutter_w = gutter_width(buf_line_count) as usize;
    let vp_h = area.height as usize;
    let vp_w = (area.width as usize).saturating_sub(gutter_w + 1);
    (vp_h, vp_w)
}

pub(super) fn ensure_editor_cursor_visible(app: &mut App) {
    let area = app.layout.editor_area;
    if let Some(buf) = app.buffers.get_mut(app.active_buffer) {
        let (vp_h, vp_w) = editor_viewport(buf.line_count(), area);
        buf.ensure_cursor_visible(vp_h, vp_w);
    }
}

pub(super) fn scroll_preview_lines(app: &mut App, delta: i32) {
    let step = delta.unsigned_abs() as usize;
    if delta < 0 {
        app.set_preview_scroll(app.preview_scroll().saturating_sub(step));
    } else {
        let max = app
            .preview_line_count
            .saturating_sub(app.preview_viewport_lines);
        app.set_preview_scroll((app.preview_scroll() + step).min(max));
    }
    if let Some((col, row)) = app.last_mouse {
        update_preview_hover(app, col, row);
    }
}

pub(super) fn handle_editor_action(app: &mut App, action: Action) {
    let read_only = app
        .buffers
        .get(app.active_buffer)
        .map(|b| b.read_only)
        .unwrap_or(false);

    if !read_only {
        match action {
            Action::NextConflict | Action::PrevConflict => {
                let forward = matches!(action, Action::NextConflict);
                if let Some(buf) = app.buffers.get_mut(app.active_buffer) {
                    if buf.jump_to_conflict(forward) {
                        let n = buf.conflict_regions.len();
                        app.status_message = Some((
                            format!(
                                "Conflict {}/{}  F8 next  F9 previous",
                                buf.conflict_index + 1,
                                n
                            ),
                            std::time::Instant::now(),
                        ));
                    } else {
                        app.status_message = Some((
                            "No merge conflicts in this file".to_string(),
                            std::time::Instant::now(),
                        ));
                    }
                }
                ensure_editor_cursor_visible(app);
                return;
            }
            _ => {}
        }
    }

    if app.preview_mode() == MarkdownPreviewMode::PreviewOnly && current_buffer_has_preview(app) {
        match action {
            Action::PageUp => {
                scroll_preview_lines(app, -(app.preview_viewport_lines as i32));
                return;
            }
            Action::PageDown => {
                scroll_preview_lines(app, app.preview_viewport_lines as i32);
                return;
            }
            Action::CursorUp => {
                scroll_preview_lines(app, -1);
                return;
            }
            Action::CursorDown => {
                scroll_preview_lines(app, 1);
                return;
            }
            // A document has no cursor to move: its top and bottom.
            Action::Home if active_document(app).is_some() => {
                scroll_preview_lines(app, -(app.preview_line_count as i32));
                return;
            }
            Action::End if active_document(app).is_some() => {
                scroll_preview_lines(app, app.preview_line_count as i32);
                return;
            }
            Action::InsertChar('o') if active_document(app).is_some() => {
                open_document_elsewhere(app);
                return;
            }
            _ => {}
        }
    }

    // A preview selection lives until the user does something else.
    if !matches!(action, Action::Copy) {
        app.preview_selection = None;
    }

    match action {
        Action::Copy => {
            app.clipboard_copy();
            return;
        }
        Action::Cut if !read_only => {
            app.clipboard_cut();
        }
        Action::Paste if !read_only => {
            app.clipboard_paste();
        }
        Action::SelectAll => {
            if let Some(buf) = app.buffers.get_mut(app.active_buffer) {
                buf.select_all();
            }
        }
        Action::InsertChar('m') if active_labelled_diff(app) => switch_own_only(app),
        Action::FormatBuffer if !read_only => {
            if let Some(buf) = app.buffers.get_mut(app.active_buffer) {
                let msg = if buf.selection_range().is_some() {
                    buf.format_selection()
                } else {
                    buf.format()
                };
                app.status_message = Some((msg, std::time::Instant::now()));
            }
        }
        Action::CycleFormatLevel if !read_only => {
            if let Some(buf) = app.buffers.get_mut(app.active_buffer) {
                let msg = buf.cycle_format_level();
                app.status_message = Some((msg, std::time::Instant::now()));
            }
        }
        _ if read_only => {
            // Read-only buffer: only allow non-mutating navigation / selection.
            let area = app.layout.editor_area;
            let Some(buf) = app.buffers.get_mut(app.active_buffer) else {
                return;
            };
            let (vp_h, vp_w) = editor_viewport(buf.line_count(), area);
            match action {
                Action::CursorUp => buf.move_cursor_up(vp_w),
                Action::CursorDown => buf.move_cursor_down(vp_w),
                Action::CursorLeft => buf.move_cursor_left(),
                Action::CursorRight => buf.move_cursor_right(),
                Action::WordLeft => buf.move_word_left(),
                Action::WordRight => buf.move_word_right(),
                Action::SelectLeft => buf.select_left(),
                Action::SelectRight => buf.select_right(),
                Action::SelectUp => buf.select_up(vp_w),
                Action::SelectDown => buf.select_down(vp_w),
                Action::SelectWordLeft => buf.select_word_left(),
                Action::SelectWordRight => buf.select_word_right(),
                Action::PageUp => buf.page_up(vp_h, vp_w),
                Action::PageDown => buf.page_down(vp_h, vp_w),
                Action::Home => buf.move_cursor_home(),
                Action::End => buf.move_cursor_end(),
                Action::GoToLineEnd => buf.move_cursor_end(),
                _ => {}
            }
            buf.ensure_cursor_visible(vp_h, vp_w);
        }
        _ => {
            let area = app.layout.editor_area;
            let Some(buf) = app.buffers.get_mut(app.active_buffer) else {
                return;
            };
            let (vp_h, vp_w) = editor_viewport(buf.line_count(), area);
            match action {
                Action::Tab => buf.insert_tab(),
                Action::InsertChar(ch) => buf.insert_char(ch),
                Action::Backspace => {
                    buf.backspace();
                }
                Action::Delete => {
                    buf.delete();
                }
                Action::Enter => buf.insert_newline(),
                Action::CursorUp => buf.move_cursor_up(vp_w),
                Action::CursorDown => buf.move_cursor_down(vp_w),
                Action::CursorLeft => buf.move_cursor_left(),
                Action::CursorRight => buf.move_cursor_right(),
                Action::WordLeft => buf.move_word_left(),
                Action::WordRight => buf.move_word_right(),
                Action::SelectLeft => buf.select_left(),
                Action::SelectRight => buf.select_right(),
                Action::SelectUp => buf.select_up(vp_w),
                Action::SelectDown => buf.select_down(vp_w),
                Action::SelectWordLeft => buf.select_word_left(),
                Action::SelectWordRight => buf.select_word_right(),
                Action::PageUp => buf.page_up(vp_h, vp_w),
                Action::PageDown => buf.page_down(vp_h, vp_w),
                Action::Home => buf.move_cursor_home(),
                Action::End => buf.move_cursor_end(),
                Action::Undo => {
                    buf.undo();
                }
                Action::Redo => {
                    buf.redo();
                }
                Action::DeleteLine => buf.delete_line(),
                Action::DuplicateLine => buf.duplicate_line(),
                Action::MoveLineUp => buf.move_line_up(),
                Action::MoveLineDown => buf.move_line_down(),
                Action::GoToLineEnd => buf.move_cursor_end(),
                Action::DeleteToLineEnd => buf.delete_to_line_end(),
                Action::DeleteWordBack => buf.delete_word_back(),
                _ => {}
            }
            buf.ensure_cursor_visible(vp_h, vp_w);
        }
    }

    ensure_editor_cursor_visible(app);
}

/// Ctrl+C in the editor: a markdown-preview selection wins (it is the newest —
/// any other click or editor key drops it), else the source selection.
pub(super) fn clipboard_copy(app: &mut App) {
    if let Some(text) = preview_selected_text(app) {
        copy_with_status(app, &text);
        return;
    }
    let Some(buf) = app.buffers.get(app.active_buffer) else {
        return;
    };
    let text = buf.selected_text();
    if text.is_empty() {
        return;
    }
    copy_with_status(app, &text);
}

/// Put `text` on the clipboard and say how it got there.
fn copy_with_status(app: &mut App, text: &str) {
    let n = text.chars().count();
    let suffix = if n == 1 { "" } else { "s" };
    let msg = match app.set_clipboard(text) {
        ClipboardResult::System => format!("Copied {} char{}", n, suffix),
        ClipboardResult::Osc52 => format!("Copied {} char{} (via terminal)", n, suffix),
        ClipboardResult::Unavailable => format!(
            "Copied {} char{} (internal only — terminal does not support OSC 52)",
            n, suffix
        ),
    };
    app.status_message = Some((msg, std::time::Instant::now()));
}

/// A code block's `[copy]` button in the chat was clicked: copy the block's
/// source exactly and say so in the status bar.
fn copy_chat_code_block(app: &mut App, text: &str) {
    app.chat_state.clear_text_selection();
    let lines = text.lines().count();
    let noun = if lines == 1 { "line" } else { "lines" };
    let msg = match app.set_clipboard(text) {
        ClipboardResult::System => format!("Copied code block ({lines} {noun})"),
        ClipboardResult::Osc52 => format!("Copied code block ({lines} {noun}, via terminal)"),
        ClipboardResult::Unavailable => {
            format!("Copied code block ({lines} {noun}) to the internal clipboard only")
        }
    };
    app.status_message = Some((msg, std::time::Instant::now()));
}

pub(super) fn clipboard_cut(app: &mut App) {
    let Some(buf) = app.buffers.get_mut(app.active_buffer) else {
        return;
    };
    let text = buf.delete_selection();
    if text.is_empty() {
        return;
    }
    let n = text.chars().count();
    let suffix = if n == 1 { "" } else { "s" };
    let msg = match app.set_clipboard(&text) {
        ClipboardResult::System => format!("Cut {} char{}", n, suffix),
        ClipboardResult::Osc52 => format!("Cut {} char{} (via terminal)", n, suffix),
        ClipboardResult::Unavailable => format!(
            "Cut {} char{} (internal only — terminal does not support OSC 52)",
            n, suffix
        ),
    };
    app.status_message = Some((msg, std::time::Instant::now()));
}

pub(super) fn clipboard_paste(app: &mut App) {
    let text = app.get_clipboard();
    if text.is_empty() {
        return;
    }
    if should_skip_duplicate_text_paste(app) {
        return;
    }
    if let Some(buf) = app.buffers.get_mut(app.active_buffer) {
        buf.paste_text(&text);
    }
    note_text_paste(app);
}

pub(super) fn set_clipboard(app: &mut App, text: &str) -> ClipboardResult {
    app.internal_clipboard = text.to_string();
    if let Some(cb) = &mut app.clipboard {
        if cb.set_text(text).is_ok() {
            // ConPTY / host clipboard bridges have been observed to truncate
            // at `~` (CSI final). Verify the round-trip; if the OS copy is a
            // strict prefix of what we wrote and the missing tail starts with
            // `~`, trust internal on read and treat the write as failed.
            match cb.get_text() {
                Ok(got) if got == text => return ClipboardResult::System,
                Ok(got) if clipboard_looks_tilde_truncated(&got, text) => {
                    tracing::warn!(
                        "system clipboard truncated at '~' after set_text ({} → {} chars); using internal",
                        text.len(),
                        got.len()
                    );
                    return ClipboardResult::Unavailable;
                }
                Ok(_) => return ClipboardResult::System,
                Err(_) => return ClipboardResult::System,
            }
        }
        tracing::warn!("arboard set_text failed");
    }
    // Windows: prefer arboard only. OSC 52 through ConPTY/Windows Terminal has
    // been a source of clipboard corruption; keep the internal buffer rather
    // than writing a host sequence that may not round-trip reliably.
    if cfg!(windows) {
        tracing::warn!("system clipboard write failed; using internal clipboard only");
        return ClipboardResult::Unavailable;
    }
    tracing::warn!("falling back to OSC 52");
    if osc52_copy(text) {
        ClipboardResult::Osc52
    } else {
        ClipboardResult::Unavailable
    }
}

/// True when `got` is a proper prefix of `want` and the first missing character
/// is `~` — the failure mode reported when copying `topology: ~600 tok` etc.
fn clipboard_looks_tilde_truncated(got: &str, want: &str) -> bool {
    if got.is_empty() || got.len() >= want.len() || !want.starts_with(got) {
        return false;
    }
    want[got.len()..].starts_with('~')
}

pub(super) fn get_clipboard(app: &mut App) -> String {
    if let Some(cb) = &mut app.clipboard
        && let Ok(text) = cb.get_text()
    {
        let internal = &app.internal_clipboard;
        // If the OS clipboard was truncated at `~` but we still hold the
        // full copy from [`set_clipboard`], prefer the internal buffer so
        // paste (and Windows Event::Paste clipboard substitution) sees the
        // complete payload.
        if clipboard_looks_tilde_truncated(&text, internal) {
            return internal.clone();
        }
        return text;
    }
    app.internal_clipboard.clone()
}

/// A preview as it was when a link in it was followed: where [`follow_link_back`]
/// goes back to.
#[derive(Clone, Debug, PartialEq)]
pub struct LinkOrigin {
    path: std::path::PathBuf,
    /// Whether it was the path's diff tab; the file's own tab can be open too.
    diff: bool,
    mode: MarkdownPreviewMode,
    preview_scroll: usize,
    /// A jump into a collapsed section expands them all.
    folds: std::collections::HashSet<crate::editor::preview_fold::HeadingKey>,
    outline: Option<u8>,
    /// The line of `App::preview_synced_top`. Without it the split view would
    /// scroll the preview back to the source's top line.
    synced_top: Option<usize>,
    /// Line and column in the source.
    cursor: (usize, usize),
    /// Top row and left column of the source.
    source_scroll: (usize, usize),
}

impl LinkOrigin {
    /// What the active tab shows; `None` when it has no file.
    fn of_active(app: &App) -> Option<Self> {
        let buf = app.buffers.get(app.active_buffer)?;
        Some(Self {
            path: buf.path.clone()?,
            diff: buf.diff_view.is_some(),
            mode: buf.preview_mode,
            preview_scroll: buf.preview_scroll,
            folds: buf.preview_folds.clone(),
            outline: buf.preview_outline,
            synced_top: app.preview_synced_top.map(|(_, line)| line),
            cursor: (buf.cursor.line, buf.cursor.col),
            source_scroll: (buf.scroll.top_line, buf.scroll.left_col),
        })
    }

    fn is_tab(&self, buf: &Buffer) -> bool {
        buf.path.as_deref() == Some(&self.path) && buf.diff_view.is_some() == self.diff
    }
}

/// Go back to where the last link was followed from, shown as it was then. A
/// tab closed since is opened again.
pub(super) fn follow_link_back(app: &mut App) {
    let Some(origin) = app.link_trail.pop() else {
        app.status_message =
            Some(("No followed link to go back from".to_string(), std::time::Instant::now()));
        return;
    };
    if let Some(tab) = app.buffers.iter().position(|buf| origin.is_tab(buf)) {
        app.active_buffer = tab;
    } else if !try_open_file(app, &origin.path) {
        return;
    }
    let Some(buf) = app.buffers.get_mut(app.active_buffer) else {
        return;
    };
    buf.preview_mode = origin.mode;
    buf.preview_scroll = origin.preview_scroll;
    buf.preview_folds = origin.folds;
    buf.preview_outline = origin.outline;
    // The text can be shorter now. The scroll rows, the preview's and the
    // source's, are bounded by the next render.
    let (line, col) = origin.cursor;
    buf.cursor.line = line.min(buf.line_count().saturating_sub(1));
    buf.cursor.col = col.min(buf.line_len(buf.cursor.line));
    buf.cursor.anchor = None;
    (buf.scroll.top_line, buf.scroll.left_col) = origin.source_scroll;
    buf.request_scroll_clamp();
    sync_preview_mode_for_active_buffer(app);
    app.preview_synced_top = origin.synced_top.map(|line| (app.active_buffer, line));
    app.focus = Focus::Editor;
}

/// Follow a markdown-preview link under `(col, row)`: http(s)/mailto open in
/// the OS handler, local paths open in the editor — at the line a `#L<n>`
/// fragment names — and any other `#fragment` scrolls the preview to the
/// matching heading. A link that leads somewhere else in the editor is noted
/// in `App::link_trail`.
fn follow_preview_link_at(app: &mut App, col: u16, row: u16) {
    use crate::editor::markdown::{MarkdownLinkTarget, classify_markdown_link};

    let Some(href) = preview_href_under_pointer(app, col, row).map(str::to_owned) else {
        return;
    };
    let Some(target) = classify_markdown_link(&href) else {
        app.status_message = Some((
            format!("Cannot follow link: {href}"),
            std::time::Instant::now(),
        ));
        return;
    };
    let origin = LinkOrigin::of_active(app);
    match target {
        MarkdownLinkTarget::External(url) => open_external_link(app, &url),
        MarkdownLinkTarget::Fragment(frag) => scroll_preview_to_fragment(app, &frag),
        MarkdownLinkTarget::Local { path, fragment } => {
            let base_dir = app
                .buffers
                .get(app.active_buffer)
                .and_then(|b| b.path.as_ref())
                .and_then(|p| p.parent())
                .map(|p| p.to_path_buf());
            follow_local_link(app, &path, fragment.as_deref(), base_dir.as_deref());
        }
    }
    if let Some(origin) = origin {
        // The sync line alone is no place: following a link resets it.
        let here = LinkOrigin::of_active(app)
            .map(|here| LinkOrigin { synced_top: origin.synced_top, ..here });
        if here.as_ref() != Some(&origin) {
            app.link_trail.push(origin);
        }
    }
}

/// Follow a link clicked in the agent chat transcript — a markdown link or a
/// file reference (`src/app.rs:42` arrives as `src/app.rs#L42`). An opened
/// file takes the focus.
pub(super) fn follow_chat_link(app: &mut App, href: &str) {
    use crate::editor::markdown::{MarkdownLinkTarget, classify_markdown_link};

    match classify_markdown_link(href) {
        Some(MarkdownLinkTarget::External(url)) => open_external_link(app, &url),
        Some(MarkdownLinkTarget::Local { path, fragment }) => {
            follow_chat_file(app, &path, fragment);
        }
        Some(MarkdownLinkTarget::Fragment(_)) | None => {
            app.status_message = Some((
                format!("Cannot follow link: {href}"),
                std::time::Instant::now(),
            ));
        }
    }
}

/// How long a click may look for a file the workspace's file list lacks.
const CHAT_FILE_SEARCH: std::time::Duration = std::time::Duration::from_secs(1);

/// Open the file an agent named. A path that exists as written — from the
/// first workspace folder, the agents' working directory, or else another one
/// — is that file. Any other is searched for: one file found opens, several
/// are listed for the user to pick from.
fn follow_chat_file(app: &mut App, path: &Path, fragment: Option<String>) {
    use super::nav::{Location, LocationPicker, LocationTarget};

    // The line in `[app.rs](src/app.rs:42)`.
    let written = path.to_str().and_then(crate::panels::file_refs::split_line_suffix);
    let (path, fragment) = match written {
        Some((file, Some(line))) if fragment.is_none() => {
            (Path::new(file), Some(format!("L{line}")))
        }
        _ => (path, fragment),
    };

    let as_written = {
        let roots = app.workspace.roots();
        let first = roots.first().copied();
        crate::editor::markdown::resolve_local_markdown_path(path, first, &roots)
    };
    let as_written = as_written.exists().then_some(as_written);
    let lone_name = path.parent() == Some(Path::new(""));
    if let Some(file) = &as_written
        && !lone_name
    {
        open_chat_file(app, file, fragment.as_deref());
        return;
    }

    let ChatFiles { mut files, shared, all } = find_chat_files(app, path, as_written.as_deref());
    let whole_path = shared == shared_tail(path, path);
    let named = files_named_in_chat(app, &files, shared);
    let opens = match &as_written {
        // A lone name is also the whole path of the file at the top, which it
        // means unless the conversation talks about another one.
        Some(top) if named.iter().all(|file| file == top) => {
            files.iter().find(|hit| hit.abs_path == *top)
        }
        _ if all && files.len() == 1 => files.first(),
        _ => None,
    };
    if let Some(hit) = opens {
        // Say which file it is when another could have been meant.
        let message = match (whole_path, files.len()) {
            (true, 1) => None,
            (true, _) => Some(format!("Opened {}", hit.path.display())),
            (false, _) => Some(format!("No {}: opened {}", path.display(), hit.path.display())),
        };
        if open_chat_file(app, &hit.abs_path, fragment.as_deref())
            && let Some(message) = message
        {
            app.status_message = Some((message, std::time::Instant::now()));
        }
        return;
    }

    let found = !files.is_empty();
    if !found || !all {
        let what = if found { "There may be more files" } else { "Link target not found" };
        let why = if all { "" } else { " (the search took too long)" };
        app.status_message = Some((
            format!("{what}: {}{why}", path.display()),
            std::time::Instant::now(),
        ));
    }
    if !found {
        return;
    }
    files.sort_by_key(|hit| !named.contains(&hit.abs_path));
    let items = files
        .into_iter()
        .map(|hit| Location {
            label: hit.path.display().to_string(),
            path: hit.abs_path,
            target: LocationTarget::FileLink { fragment: fragment.clone() },
        })
        .collect();
    let title = if whole_path {
        format!("FILES — {}", path.display())
    } else {
        format!("NO {} — CLOSEST FILES", path.display())
    };
    app.location_picker = Some(LocationPicker { title, items, selected: 0 });
}

/// What the path in a chat link can mean.
struct ChatFiles {
    files: Vec<crate::panels::search::SearchResult>,
    /// How much of their path's end they share with the link ([`shared_tail`]).
    shared: usize,
    /// Whether the search ran to its end.
    all: bool,
}

/// The files called as `path` is, whose own paths agree with the longest end
/// of it: all of it, or less when the agent wrote it from a folder that only
/// it knows. Looks beyond the workspace's file list only for what is not
/// there. `as_written` is the file at `path` itself.
fn find_chat_files(app: &mut App, path: &Path, as_written: Option<&Path>) -> ChatFiles {
    use crate::panels::search::{SearchResult, find_files_named};

    let Some(name) = path.file_name() else {
        return ChatFiles { files: Vec::new(), shared: 0, all: true };
    };
    let roots = app.workspace.roots();
    let mut files = app.search_panel.files_named(name, &roots, &app.file_tree.exclude_patterns);
    if let Some(file) = as_written
        && !files.iter().any(|hit| hit.abs_path == file)
    {
        files.push(SearchResult {
            path: path.to_path_buf(),
            abs_path: file.to_path_buf(),
            line_number: 0,
            line_text: String::new(),
        });
    }

    let longest = |files: &[SearchResult]| {
        files.iter().map(|hit| shared_tail(path, &hit.abs_path)).max().unwrap_or(0)
    };
    let mut all = true;
    if longest(&files) < shared_tail(path, path) {
        let more;
        let deadline = std::time::Instant::now() + CHAT_FILE_SEARCH;
        (more, all) = find_files_named(name, agent_folders(app), &roots, deadline);
        // The same file can be reached by two paths.
        let real = |hit: &SearchResult| {
            std::fs::canonicalize(&hit.abs_path).unwrap_or_else(|_| hit.abs_path.clone())
        };
        let mut known: std::collections::HashSet<_> = files.iter().map(real).collect();
        files.extend(more.into_iter().filter(|hit| known.insert(real(hit))));
    }
    let shared = longest(&files);
    files.retain(|hit| shared_tail(path, &hit.abs_path) == shared);
    files.sort_by(|a, b| a.path.cmp(&b.path));
    ChatFiles { files, shared, all }
}

/// Where the files an agent names can be: the workspace folders, the
/// repositories they are only a part of, and the folders outside the
/// workspace the active conversation's agent may use.
fn agent_folders(app: &App) -> Vec<std::path::PathBuf> {
    use gaviero_core::agent_guard::{read_only_folders_for, scratch_folders_for};

    let roots = app.workspace.roots();
    let mut folders: Vec<_> = roots.iter().map(|root| root.to_path_buf()).collect();
    folders.extend(roots.iter().filter_map(|root| crate::panels::search::enclosing_repo(root)));
    folders.extend_from_slice(&app.chat_state.active_conversation().session_read_folders);
    if let Some((first, rest)) = roots.split_first() {
        folders.extend(read_only_folders_for(first, rest));
        folders.extend(scratch_folders_for(first, rest));
    }
    folders
}

/// Which of `files`, whose paths agree with a chat link's in `shared`
/// components, the active conversation names: by a longer path that fits that
/// one only.
fn files_named_in_chat(
    app: &App,
    files: &[crate::panels::search::SearchResult],
    shared: usize,
) -> std::collections::HashSet<std::path::PathBuf> {
    let mut named = std::collections::HashSet::new();
    let name = files.first().and_then(|hit| hit.abs_path.file_name()).and_then(|n| n.to_str());
    let Some(name) = name else {
        return named;
    };
    for message in &app.chat_state.active_conversation().messages {
        if !message.content.contains(name) {
            continue;
        }
        for found in crate::panels::file_refs::find_file_refs(&message.content) {
            let written = Path::new(found.href.split('#').next().unwrap_or_default());
            let depth = shared_tail(written, written);
            if depth <= shared {
                continue;
            }
            let mut fitting =
                files.iter().filter(|hit| shared_tail(written, &hit.abs_path) == depth);
            if let (Some(hit), None) = (fitting.next(), fitting.next()) {
                named.insert(hit.abs_path.clone());
            }
        }
    }
    named
}

/// How many components, from the file name up, two paths have in common. A
/// path and itself: all those it ends with that are names, so neither the
/// `../` nor the `/` at its start.
fn shared_tail(a: &Path, b: &Path) -> usize {
    a.components()
        .rev()
        .zip(b.components().rev())
        .take_while(|(a, b)| a == b && matches!(a, std::path::Component::Normal(_)))
        .count()
}

/// Open a file an agent named, and give it the focus.
pub(super) fn open_chat_file(app: &mut App, path: &Path, fragment: Option<&str>) -> bool {
    let opened = open_link_target(app, path, fragment);
    if opened {
        app.focus = Focus::Editor;
    }
    opened
}

/// Hand an http(s)/mailto link to the OS handler.
fn open_external_link(app: &mut App, url: &str) {
    let message = match crate::platform::open_external(url) {
        Ok(()) => format!("Opened {url}"),
        Err(e) => format!("Failed to open {url}: {e}"),
    };
    app.status_message = Some((message, std::time::Instant::now()));
}

/// Open a local link target relative to `base_dir` (then the workspace
/// roots). Returns whether a file was opened.
fn follow_local_link(
    app: &mut App,
    path: &Path,
    fragment: Option<&str>,
    base_dir: Option<&Path>,
) -> bool {
    let resolved = {
        let roots = app.workspace.roots();
        crate::editor::markdown::resolve_local_markdown_path(path, base_dir, &roots)
    };
    open_link_target(app, &resolved, fragment)
}

/// Open the file a link leads to. `#L<n>` / `#L<n>-L<m>` places the cursor on
/// that line; any other fragment is a heading in the opened markdown preview.
/// Returns whether a file was opened.
fn open_link_target(app: &mut App, resolved: &Path, fragment: Option<&str>) -> bool {
    use crate::editor::markdown::line_fragment;

    if !resolved.exists() {
        app.status_message = Some((
            format!("Link target not found: {}", resolved.display()),
            std::time::Instant::now(),
        ));
        return false;
    }
    if resolved.is_dir() {
        app.status_message = Some((
            format!("Link target is a directory: {}", resolved.display()),
            std::time::Instant::now(),
        ));
        return false;
    }
    match fragment {
        Some(frag) => match line_fragment(frag) {
            Some(line) => super::nav::open_file_at(app, resolved, line, 0, None),
            None => {
                let opened = try_open_file(app, resolved);
                scroll_preview_to_fragment(app, frag);
                opened
            }
        },
        None => try_open_file(app, resolved),
    }
}

fn preview_href_under_pointer(app: &App, col: u16, row: u16) -> Option<&str> {
    let preview = app.layout.preview_area?;
    if !preview.contains((col, row).into()) {
        return None;
    }
    let scrollbar_x = preview.x + preview.width.saturating_sub(1);
    if col == scrollbar_x {
        return None;
    }
    let inner = super::render::markdown_preview_inner(preview, app.preview_mode());
    crate::panels::chat_markdown::preview_link_at(
        &app.preview_lines,
        app.preview_scroll(),
        inner.x.saturating_add(1),
        inner,
        col,
        row,
    )
}

fn update_preview_hover(app: &mut App, col: u16, row: u16) {
    let href = preview_href_under_pointer(app, col, row).map(str::to_owned);
    if app.preview_hover_href != href {
        app.preview_hover_href = href;
        app.needs_immediate_render = true;
    }
}

pub(super) fn clear_preview_link_hover(app: &mut App) {
    if app.preview_hover_href.is_some() {
        app.needs_immediate_render = true;
    }
    app.preview_hover_href = None;
    app.preview_lines.clear();
}

fn scroll_preview_to_fragment(app: &mut App, fragment: &str) {
    use crate::panels::chat_markdown;

    if !current_buffer_has_preview(app) {
        return;
    }
    let Some(preview) = app.layout.preview_area else {
        return;
    };
    let inner = super::render::markdown_preview_inner(preview, app.preview_mode());
    let width = super::render::preview_content_width(inner);
    let style = app.theme.default_style();
    let Some(buf) = app.buffers.get_mut(app.active_buffer) else {
        return;
    };
    let mut lines =
        super::render::buffer_preview(buf, &buf.preview_folds, width, style, &app.pictures).lines;
    let mut idx = chat_markdown::preview_line_for_fragment(&lines, fragment);
    if idx.is_none() && !buf.preview_folds.is_empty() {
        // The target may sit inside a collapsed section: expand to reach it.
        let expanded =
            super::render::buffer_preview(buf, &Default::default(), width, style, &app.pictures);
        idx = chat_markdown::preview_line_for_fragment(&expanded.lines, fragment);
        if idx.is_some() {
            buf.preview_folds.clear();
            buf.preview_outline = None;
            lines = expanded.lines;
        }
    }
    if let Some(idx) = idx {
        app.preview_line_count = lines.len();
        app.set_preview_scroll(idx);
        super::render::clamp_preview_scroll(app, lines.len());
        app.preview_synced_top = None;
    }
}

/// Index into `app.preview_headings` of the heading under `(col, row)`.
fn preview_heading_under_pointer(app: &App, col: u16, row: u16) -> Option<usize> {
    let preview = app.layout.preview_area?;
    let inner = super::render::markdown_preview_inner(preview, app.preview_mode());
    if !inner.contains((col, row).into()) {
        return None;
    }
    let line = app.preview_scroll() + (row - inner.y) as usize;
    app.preview_headings
        .iter()
        .position(|h| h.start <= line && line < h.end)
}

/// `(rendered line, char)` under `(col, row)`, when that cell is inside the
/// preview's text rows (scrollbar excluded by the caller).
fn preview_text_pos_under_pointer(app: &App, col: u16, row: u16) -> Option<(usize, usize)> {
    let preview = app.layout.preview_area?;
    let inner = super::render::markdown_preview_inner(preview, app.preview_mode());
    if !inner.contains((col, row).into()) {
        return None;
    }
    let line = app.preview_scroll() + (row - inner.y) as usize;
    // Text starts one column in, like `chat_markdown::render_lines_to_buffer`.
    let visual_col = col.saturating_sub(inner.x.saturating_add(1)) as usize;
    Some(crate::panels::chat_markdown::preview_text_pos(
        &app.preview_lines,
        line,
        visual_col,
    ))
}

/// Left press on the preview text: start a (still empty) selection there.
fn start_preview_selection(app: &mut App, col: u16, row: u16) {
    let Some(pos) = preview_text_pos_under_pointer(app, col, row) else {
        return;
    };
    let Some(preview) = app.layout.preview_area else {
        return;
    };
    let inner = super::render::markdown_preview_inner(preview, app.preview_mode());
    let layout = (
        app.active_buffer,
        super::render::preview_content_width(inner),
        app.preview_lines.len(),
    );
    app.preview_selection = Some(crate::panels::chat_markdown::PreviewSelection {
        anchor: pos,
        end: pos,
        dragging: true,
        moved: false,
        press: (col, row),
        layout,
    });
}

/// Drag with a preview selection in progress. Above or below the text the
/// preview scrolls a line per event and the selection follows to the edge row.
fn extend_preview_selection(app: &mut App, col: u16, row: u16) {
    let Some(preview) = app.layout.preview_area else {
        return;
    };
    let inner = super::render::markdown_preview_inner(preview, app.preview_mode());
    if inner.is_empty() {
        return;
    }
    let edge_row = if row < inner.y {
        scroll_preview_lines(app, -1);
        inner.y
    } else if row >= inner.bottom() {
        scroll_preview_lines(app, 1);
        inner.bottom() - 1
    } else {
        row
    };
    let edge_col = col.clamp(inner.x, inner.right() - 1);
    let Some(pos) = preview_text_pos_under_pointer(app, edge_col, edge_row) else {
        return;
    };
    if let Some(sel) = app.preview_selection.as_mut() {
        if (col, row) != sel.press {
            sel.moved = true;
        }
        sel.end = pos;
    }
}

/// Left release ending a preview press. Without movement it was a click: a
/// link is followed, else a heading's section folds (links win, a heading can
/// carry one). A drag copies what it selected and leaves it highlighted.
fn end_preview_press(app: &mut App) {
    let Some(sel) = app.preview_selection.as_mut() else {
        return;
    };
    sel.dragging = false;
    if !sel.moved {
        let (col, row) = sel.press;
        app.preview_selection = None;
        if preview_href_under_pointer(app, col, row).is_none()
            && let Some(idx) = preview_heading_under_pointer(app, col, row)
        {
            toggle_preview_fold(app, idx);
            return;
        }
        follow_preview_link_at(app, col, row);
        return;
    }
    match preview_selected_text(app) {
        Some(text) => copy_with_status(app, &text),
        None => app.preview_selection = None,
    }
}

/// What the preview selection copies; `None` without a non-empty selection.
fn preview_selected_text(app: &App) -> Option<String> {
    let selection = app.preview_selection.as_ref()?;
    if selection.is_empty() {
        return None;
    }
    crate::panels::chat_markdown::preview_selection_text(&app.preview_lines, selection)
}

/// Collapse or expand the preview section `app.preview_headings[idx]`.
fn toggle_preview_fold(app: &mut App, idx: usize) {
    let Some(heading) = app.preview_headings.get(idx).cloned() else {
        return;
    };
    let Some(buf) = app.buffers.get_mut(app.active_buffer) else {
        return;
    };
    let message = if heading.body_lines == 0 {
        format!("\"{}\" has nothing to fold", heading.key.title)
    } else if buf.preview_folds.remove(&heading.key) {
        format!("Expanded \"{}\"", heading.key.title)
    } else {
        buf.preview_folds.insert(heading.key.clone());
        format!("Collapsed \"{}\"", heading.key.title)
    };
    buf.preview_outline = None;
    app.status_message = Some((message, std::time::Instant::now()));
}

/// F10 in preview-only mode: fold the section the top of the preview is in.
/// Scrolls the heading to the top so a collapse never leaves the view past
/// the end of the shortened document.
pub(super) fn toggle_preview_fold_at_top(app: &mut App) {
    let top = app.preview_scroll();
    let bottom = top + app.preview_viewport_lines;
    let idx = app
        .preview_headings
        .iter()
        .rposition(|h| h.start <= top)
        .or_else(|| app.preview_headings.iter().position(|h| h.start < bottom));
    let Some(idx) = idx else {
        app.status_message = Some((
            "No # – ### heading to fold here".to_string(),
            std::time::Instant::now(),
        ));
        return;
    };
    let start = app.preview_headings[idx].start;
    toggle_preview_fold(app, idx);
    if start < top {
        app.set_preview_scroll(start);
    }
}

/// Shift+F10 in preview-only mode: step the outline depth — `#` only, down
/// to `##`, down to `###`, then everything expanded. Levels with nothing to
/// fold are skipped.
pub(super) fn cycle_preview_outline(app: &mut App) {
    use crate::editor::preview_fold::{folds_for_depth, next_outline_depth, preview_headings};

    let Some(buf) = app.buffers.get_mut(app.active_buffer) else {
        return;
    };
    let headings = preview_headings(&buf.preview_source(app.pictures.on()).text);
    let next = next_outline_depth(&headings, buf.preview_outline);
    let message = match next {
        None if buf.preview_outline.is_none() && buf.preview_folds.is_empty() => {
            "No # – ### sections to fold".to_string()
        }
        None => "Preview outline: all sections expanded".to_string(),
        Some(level) => format!(
            "Preview outline: down to {} (Shift+F10 for more)",
            "#".repeat(level as usize)
        ),
    };
    buf.preview_folds = next.map(|level| folds_for_depth(&headings, level)).unwrap_or_default();
    buf.preview_outline = next;
    app.set_preview_scroll(0);
    app.status_message = Some((message, std::time::Instant::now()));
}

/// Whether F10 / Shift+F10 act on the preview instead of the source folds:
/// only when the preview is all there is on screen.
pub(super) fn preview_owns_folding(app: &App) -> bool {
    app.preview_mode() == MarkdownPreviewMode::PreviewOnly && current_buffer_has_preview(app)
}

pub(super) fn handle_mouse(app: &mut App, mouse: crossterm::event::MouseEvent) {
    let col = mouse.column;
    let row = mouse.row;
    app.last_mouse = Some((col, row));

    if app.has_active_review() {
        handle_mouse_review(app, mouse);
        return;
    }

    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            // Any press drops the preview selection; one inside the preview
            // text starts a new one below.
            app.preview_selection = None;
            if let Some(ref mut review) = app.diff_review
                && app.layout.editor_area.contains((col, row).into())
                && col < app.layout.editor_area.x + DIFF_GUTTER_WIDTH
            {
                let relative_row = (row - app.layout.editor_area.y) as usize;
                if let Some(hunk_idx) = diff_overlay::hunk_at_row(review, relative_row) {
                    let current = review
                        .proposal
                        .structural_hunks
                        .get(hunk_idx)
                        .map(|h| h.status.clone());
                    match current {
                        Some(gaviero_core::types::HunkStatus::Accepted) => {
                            review.reject_hunk(hunk_idx);
                        }
                        _ => {
                            review.accept_hunk(hunk_idx);
                        }
                    }
                    return;
                }
            }

            if let Some(hdr) = app.layout.left_header_area
                && hdr.contains((col, row).into())
            {
                let arrow_zone = hdr.x + hdr.width.saturating_sub(3);
                if col >= arrow_zone {
                    app.focus = Focus::FileTree;
                    app.left_panel = match app.left_panel {
                        LeftPanelMode::FileTree => LeftPanelMode::Search,
                        LeftPanelMode::Search => LeftPanelMode::Review,
                        LeftPanelMode::Review => LeftPanelMode::Changes,
                        LeftPanelMode::Changes if !app.pending_turn_reviews.is_empty() => {
                            LeftPanelMode::TurnReview
                        }
                        LeftPanelMode::Changes | LeftPanelMode::TurnReview => {
                            LeftPanelMode::FileTree
                        }
                    };
                    return;
                }
                app.focus = Focus::FileTree;
                return;
            }

            if let Some(hdr) = app.layout.side_header_area
                && hdr.contains((col, row).into())
            {
                let arrow_zone = hdr.x + hdr.width.saturating_sub(3);
                if col >= arrow_zone {
                    app.focus = Focus::SidePanel;
                    app.side_panel = app.side_panel.next_in_header_cycle();
                    if app.side_panel == SidePanelMode::HistoryPanel {
                        app.refresh_history_panel();
                    }
                    return;
                }
                app.focus = Focus::SidePanel;
                return;
            }

            if let Some(area) = app.layout.file_tree_area
                && area.contains((col, row).into())
            {
                app.focus = Focus::FileTree;

                let scrollbar_x = area.x + area.width.saturating_sub(1);
                if col == scrollbar_x {
                    app.scrollbar_dragging = Some(ScrollbarTarget::LeftPanel);
                    app.scroll_panel_to_row(ScrollbarTarget::LeftPanel, row);
                    return;
                }

                let relative_row = (row - area.y) as usize;

                match app.left_panel {
                    LeftPanelMode::FileTree => {
                        app.file_tree.click_row(relative_row);
                        let is_file = app.file_tree.selected_is_file();
                        if is_file {
                            if let Some(path) = app.file_tree.selected_path() {
                                let path = path.to_path_buf();
                                click_tree_file(app, path);
                            }
                        } else {
                            app.file_tree.toggle_expand();
                        }
                    }
                    LeftPanelMode::Search => {
                        if relative_row == 0 {
                            app.search_panel.editing = true;
                            return;
                        }
                        type Search = crate::panels::search::SearchPanelState;
                        if relative_row == Search::MODE_ROW {
                            let rel_col = (col - area.x) as usize;
                            if let Some(mode) = Search::mode_at_column(rel_col)
                                && mode != app.search_panel.mode
                            {
                                app.search_panel.toggle_mode();
                                app.search_panel.editing = true;
                                app.run_search_from_input();
                            }
                            return;
                        }
                        let header = Search::HEADER_ROWS;
                        if relative_row < header {
                            return;
                        }
                        let idx = app.search_panel.scroll.offset + relative_row - header;
                        if idx < app.search_panel.results.len() {
                            app.search_panel.scroll.selected = idx;
                            let result = app.search_panel.results[idx].clone();
                            if result.abs_path.exists() {
                                app.open_file(&result.abs_path);
                                app.focus = Focus::Editor;
                                if let Some(buf) = app.buffers.get_mut(app.active_buffer) {
                                    let target = result.line_number.saturating_sub(1);
                                    let max = buf.line_count().saturating_sub(1);
                                    buf.cursor.line = target.min(max);
                                    buf.cursor.col = 0;
                                    buf.cursor.anchor = None;
                                    buf.scroll.top_line = target.saturating_sub(10);
                                }
                            }
                        }
                    }
                    LeftPanelMode::Review => {
                        if let Some(ref mut br) = app.batch_review {
                            let idx = br.scroll_offset + relative_row;
                            if idx < br.proposals.len() {
                                br.selected_index = idx;
                                br.diff_scroll = 0;
                            }
                        }
                    }
                    LeftPanelMode::Changes => {
                        if let Some(ref mut cs) = app.changes_state {
                            let idx = cs.scroll_offset + relative_row;
                            if idx < cs.entries.len() {
                                cs.selected_index = idx;
                                cs.diff_scroll = 0;
                            }
                        }
                    }
                    LeftPanelMode::TurnReview => {
                        // Click selects; clicking the already-selected row opens
                        // its diff, matching the git and history panels.
                        if let Some((_, was_selected)) =
                            super::turn_review::click_row(app, relative_row)
                            && was_selected
                        {
                            super::turn_review::open_selected_change(app);
                        }
                    }
                }
                return;
            }
            if let Some(preview) = app.layout.preview_area
                && preview.contains((col, row).into())
            {
                app.focus = Focus::Editor;
                let scrollbar_x = preview.x + preview.width.saturating_sub(1);
                if col == scrollbar_x {
                    app.scrollbar_dragging = Some(ScrollbarTarget::MarkdownPreview);
                    app.scroll_panel_to_row(ScrollbarTarget::MarkdownPreview, row);
                    return;
                }
                // The press may start a text selection: a link or a heading
                // fold acts on release, and only when the pointer did not move.
                start_preview_selection(app, col, row);
                return;
            }
            if app.layout.editor_area.contains((col, row).into()) {
                app.focus = Focus::Editor;

                let scrollbar_x =
                    app.layout.editor_area.x + app.layout.editor_area.width.saturating_sub(1);
                if col == scrollbar_x {
                    app.scrollbar_dragging = Some(ScrollbarTarget::Editor);
                    app.scroll_panel_to_row(ScrollbarTarget::Editor, row);
                    return;
                }

                // Fold arrow: leftmost gutter column, and only when the row
                // actually carries one. Otherwise fall through so a click on
                // the gutter of a non-foldable line still places the cursor.
                if app.diff_review.is_none()
                    && col == app.layout.editor_area.x + crate::editor::view::FOLD_COLUMN_OFFSET
                    && toggle_fold_at_screen_row(app, row)
                {
                    return;
                }

                // Ctrl+click: go to the definition of the word under the
                // pointer. Gutter, scrollbar, and fold-column clicks returned
                // above, so this only sees real text.
                if app.diff_review.is_none()
                    && mouse
                        .modifiers
                        .contains(crossterm::event::KeyModifiers::CONTROL)
                {
                    app.set_cursor_from_mouse(col, row);
                    super::nav::goto_definition(app);
                    return;
                }

                if app.diff_review.is_none() {
                    let is_double_click = app
                        .last_click
                        .map(|(lc, lr, lt)| {
                            lc == col && lr == row && lt.elapsed().as_millis() < 400
                        })
                        .unwrap_or(false);

                    if is_double_click {
                        app.last_click = None;
                        if let Some(buf) = app.buffers.get_mut(app.active_buffer) {
                            buf.select_word_at_cursor();
                        }
                    } else {
                        app.last_click = Some((col, row, std::time::Instant::now()));
                        app.set_cursor_from_mouse(col, row);
                        if let Some(buf) = app.buffers.get_mut(app.active_buffer) {
                            buf.cursor.anchor = None;
                        }
                        app.mouse_dragging = true;
                    }
                }
                return;
            }
            if let Some(area) = app.layout.side_panel_area
                && area.contains((col, row).into())
            {
                app.focus = Focus::SidePanel;

                if app.side_panel == SidePanelMode::SwarmDashboard {
                    if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) {
                        super::swarm_run::click(app, col, row);
                    }
                    return;
                }
                if app.side_panel == SidePanelMode::Queue {
                    if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) {
                        super::queue_run::click(app, col, row);
                    }
                    return;
                }

                // Must run before the chat scrollbar branch below, or a click
                // in the panel's rightmost column is routed to the chat.
                if app.side_panel == SidePanelMode::CodeGraph
                    && matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left))
                {
                    let body = crate::panels::code_graph_panel::CodeGraphPanel::geometry(area).body;
                    if col == body.x + body.width.saturating_sub(1)
                        && body.contains((col, row).into())
                    {
                        app.scrollbar_dragging = Some(ScrollbarTarget::CodeGraph);
                        app.scroll_panel_to_row(ScrollbarTarget::CodeGraph, row);
                        return;
                    }
                    super::side_panel::click_code_graph(app, area, col, row);
                    return;
                }

                if app.side_panel == SidePanelMode::AgentChat && row == area.y {
                    let tab_area_x = area.x + 1;
                    if let Some(idx) = app.chat_state.conv_tab_at_x(col, tab_area_x) {
                        if idx == app.chat_state.conversations.len() {
                            app.chat_state.new_conversation();
                        } else if idx != app.chat_state.active_conv {
                            app.chat_state.switch_conversation(idx);
                        }
                        return;
                    }
                }

                if app.side_panel == SidePanelMode::AgentChat
                    && let Some(index) = app.chat_state.attachment_close_at(col, row)
                {
                    if let Some(name) = app.chat_state.remove_attachment_at(index) {
                        app.chat_state
                            .add_system_message(&format!("Removed: {}", name));
                    }
                    return;
                }

                if app.side_panel == SidePanelMode::GitPanel {
                    // A click that enters the panel only reloads it: the rows
                    // can shift, so the file under the cursor may not be the
                    // one the user saw.
                    if super::side_panel::sync_git_panel_entry(app) {
                        return;
                    }
                    let rel_y = row.saturating_sub(area.y);
                    // A repository title selects it (the target of commit and
                    // the branch picker); a file also opens its diff.
                    if let Some(row) = app.git_panel.hit_test_file(rel_y, area.height) {
                        app.git_panel.select(row);
                        super::side_panel::open_selected_git_file(app);
                        return;
                    }
                }

                // History: same contract as the git panel — a click on a FILES
                // row both picks it and opens its diff; a click on the turn list
                // only moves the selection.
                if app.side_panel == SidePanelMode::HistoryPanel {
                    if let Some(idx) = app.history_panel.hit_test_file(area, col, row) {
                        app.history_panel.select_file(idx);
                        super::turn_review::open_history_file_diff(app);
                        return;
                    }
                    if let Some(pos) = app.history_panel.hit_test_turn(area, col, row) {
                        app.history_panel.select_turn(pos);
                        return;
                    }
                }

                let scrollbar_x = area.x + area.width.saturating_sub(1);
                if col == scrollbar_x {
                    app.scrollbar_dragging = Some(ScrollbarTarget::Chat);
                    app.scroll_panel_to_row(ScrollbarTarget::Chat, row);
                    return;
                }

                if app.side_panel == SidePanelMode::AgentChat {
                    // Prompt input: place cursor / start drag-select.
                    if !app.chat_state.active_conv_busy()
                        && app
                            .chat_state
                            .input_area_cache
                            .is_some_and(|a| a.contains((col, row).into()))
                    {
                        if let Some(ci) = app.chat_state.screen_to_input_char(col, row) {
                            app.chat_state.start_input_mouse_selection(ci);
                        }
                        return;
                    }

                    if let Some(text) = app.chat_state.copy_button_at(col, row).map(str::to_owned) {
                        copy_chat_code_block(app, &text);
                        return;
                    }

                    if let Some((line, ci)) = app.chat_state.screen_to_text_pos(col, row) {
                        app.chat_state.start_text_selection(line, ci);
                    } else {
                        app.chat_state.clear_text_selection();
                    }
                }
                return;
            }
            if let Some(area) = app.layout.terminal_area
                && area.contains((col, row).into())
            {
                app.focus = Focus::Terminal;
                app.terminal_selection.clear();
                let tab_count = app.terminal_manager.tab_count();
                if let Some(idx) = super::render::terminal_tab_at(area, tab_count, col, row) {
                    if let Some(&id) = app.terminal_manager.tab_order().get(idx) {
                        app.terminal_manager.switch_tab(id);
                    }
                    return;
                }
                let content_y_start = area.y + 1;
                if row >= content_y_start
                    && row < area.y + area.height
                    && col == area.right().saturating_sub(1)
                {
                    app.scrollbar_dragging = Some(ScrollbarTarget::Terminal);
                    app.scroll_panel_to_row(ScrollbarTarget::Terminal, row);
                    return;
                }
                if row >= content_y_start && row < area.y + area.height {
                    let vt_row = row - content_y_start;
                    let vt_col = col.saturating_sub(area.x);
                    if let Some(inst) = app.terminal_manager.active_instance() {
                        app.terminal_selection.start(vt_row, vt_col, inst.screen());
                    }
                }
                return;
            }
            if app.layout.tab_area.contains((col, row).into()) {
                let titles = super::render::tab_titles(app);
                let tab_bar = TabBar {
                    titles: &titles,
                    active: app.active_buffer,
                    closable: false,
                    badges: None,
                    palette: crate::widgets::tabs::EDITOR_PALETTE,
                };
                if let Some(idx) = tab_bar.tab_at_x(col, app.layout.tab_area.x)
                    && idx < app.buffers.len()
                    && idx != app.active_buffer
                {
                    app.active_buffer = idx;
                    app.focus = Focus::Editor;
                    sync_preview_mode_for_active_buffer(app);
                }
            }
        }
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
            let up = matches!(mouse.kind, MouseEventKind::ScrollUp);
            match wheel_target(app.focus, &app.panel_visible, app.fullscreen_panel) {
                WheelTarget::FileTree => {
                    scroll_left_panel(app, up);
                    return;
                }
                WheelTarget::Editor => {
                    scroll_editor_group(app, up);
                    return;
                }
                WheelTarget::SidePanel => {
                    scroll_side_panel(app, up, col, row);
                    return;
                }
                WheelTarget::Terminal => {
                    scroll_terminal_scrollback(app, up);
                    return;
                }
                WheelTarget::Hover => {}
            }
            // Stale focus (the focused panel is hidden): route by pointer.
            if let Some(area) = app.layout.file_tree_area
                && area.contains((col, row).into())
            {
                scroll_left_panel(app, up);
                return;
            }
            if let Some(area) = app.layout.side_panel_area
                && area.contains((col, row).into())
            {
                scroll_side_panel(app, up, col, row);
                return;
            }
            // Source and preview are one wheel target: the preview follows the
            // editor, so both halves of the split take the same path.
            let over_preview = app
                .layout
                .preview_area
                .is_some_and(|preview| preview.contains((col, row).into()));
            if over_preview || app.layout.editor_area.contains((col, row).into()) {
                scroll_editor_group(app, up);
                return;
            }
            if let Some(area) = app.layout.terminal_area
                && area.contains((col, row).into())
            {
                scroll_terminal_scrollback(app, up);
            }
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            if let Some(target) = app.scrollbar_dragging {
                app.scroll_panel_to_row(target, row);
                return;
            }
            if super::swarm_run::drag(app, col, row) {
                return;
            }
            if app.preview_selection.as_ref().is_some_and(|s| s.dragging) {
                extend_preview_selection(app, col, row);
                return;
            }
            if app.chat_state.input_dragging {
                if let Some(ci) = app.chat_state.screen_to_input_char(col, row) {
                    app.chat_state.extend_input_mouse_selection(ci);
                } else if let Some(area) = app.chat_state.input_area_cache {
                    // Dragged above/below the prompt box: clamp to ends.
                    if row < area.y {
                        app.chat_state.extend_input_mouse_selection(0);
                    } else {
                        let end = app.chat_state.text_input.char_count();
                        app.chat_state.extend_input_mouse_selection(end);
                    }
                }
                return;
            }
            if app.chat_state.chat_dragging {
                // Auto-scroll if dragging above/below the chat area, then extend
                // the selection to the top/bottom visible line.
                if let Some(area) = app.chat_state.conv_area_cache {
                    if row < area.y {
                        app.chat_state.scroll_offset =
                            app.chat_state.scroll_offset.saturating_sub(1);
                        let line = app.chat_state.scroll_offset;
                        let col_in_line = col.saturating_sub(area.x) as usize;
                        let line_len = app
                            .chat_state
                            .rendered_lines_cache
                            .get(line)
                            .map(|(l, _)| l.chars().count())
                            .unwrap_or(0);
                        app.chat_state
                            .extend_text_selection(line, col_in_line.min(line_len));
                        return;
                    } else if row >= area.y + area.height {
                        let total = app.chat_state.rendered_lines_cache.len();
                        let viewport = area.height as usize;
                        let max_scroll = total.saturating_sub(viewport);
                        if app.chat_state.scroll_offset < max_scroll {
                            app.chat_state.scroll_offset += 1;
                        }
                        let line = (app.chat_state.scroll_offset + viewport)
                            .min(total)
                            .saturating_sub(1);
                        let col_in_line = col.saturating_sub(area.x) as usize;
                        let line_len = app
                            .chat_state
                            .rendered_lines_cache
                            .get(line)
                            .map(|(l, _)| l.chars().count())
                            .unwrap_or(0);
                        app.chat_state
                            .extend_text_selection(line, col_in_line.min(line_len));
                        return;
                    }
                }
                if let Some((line, ci)) = app.chat_state.screen_to_text_pos(col, row) {
                    app.chat_state.extend_text_selection(line, ci);
                }
                return;
            }
            if app.terminal_selection.dragging {
                if let Some(area) = app.layout.terminal_area {
                    let content_y_start = area.y + 1;
                    let content_height = area.height.saturating_sub(1);
                    let last_content_row = area.y + area.height - 1;

                    if row < content_y_start {
                        if let Some(inst) = app.terminal_manager.active_instance_mut() {
                            let current = inst.screen().scrollback();
                            inst.screen_mut().set_scrollback(current + 1);
                        }
                        let vt_col = col.saturating_sub(area.x);
                        if let Some(inst) = app.terminal_manager.active_instance() {
                            app.terminal_selection.extend(0, vt_col, inst.screen());
                        }
                    } else if row > last_content_row {
                        if let Some(inst) = app.terminal_manager.active_instance_mut() {
                            let current = inst.screen().scrollback();
                            inst.screen_mut().set_scrollback(current.saturating_sub(1));
                        }
                        let vt_col = col.saturating_sub(area.x);
                        if let Some(inst) = app.terminal_manager.active_instance() {
                            app.terminal_selection.extend(
                                content_height.saturating_sub(1),
                                vt_col,
                                inst.screen(),
                            );
                        }
                    } else {
                        let vt_row = row - content_y_start;
                        let vt_col = col.saturating_sub(area.x);
                        if let Some(inst) = app.terminal_manager.active_instance() {
                            app.terminal_selection.extend(vt_row, vt_col, inst.screen());
                        }
                    }
                }
                return;
            }
            if app.mouse_dragging {
                let area = app.layout.editor_area;
                if let Some(buf) = app.buffers.get_mut(app.active_buffer)
                    && buf.cursor.anchor.is_none()
                {
                    buf.cursor.anchor = Some((buf.cursor.line, buf.cursor.col));
                }
                if row < area.y {
                    // Dragging above editor: scroll up and move cursor to top visible line.
                    if let Some(buf) = app.buffers.get_mut(app.active_buffer) {
                        buf.scroll.top_line = buf.scroll.top_line.saturating_sub(1);
                        let new_line = buf.scroll.top_line;
                        buf.cursor.line = new_line;
                        let line_len = buf.line_len(new_line);
                        buf.cursor.col = buf.cursor.col.min(line_len);
                    }
                } else if row >= area.y + area.height {
                    // Dragging below editor: scroll down and move cursor to bottom visible line.
                    if let Some(buf) = app.buffers.get_mut(app.active_buffer) {
                        let total = buf.line_count();
                        let viewport = area.height as usize;
                        let max_scroll = total.saturating_sub(viewport);
                        if buf.scroll.top_line < max_scroll {
                            buf.scroll.top_line += 1;
                        }
                        let new_line = (buf.scroll.top_line + viewport)
                            .min(total)
                            .saturating_sub(1);
                        buf.cursor.line = new_line;
                        let line_len = buf.line_len(new_line);
                        buf.cursor.col = buf.cursor.col.min(line_len);
                    }
                } else if area.contains((col, row).into()) {
                    app.set_cursor_from_mouse(col, row);
                }
            }
        }
        MouseEventKind::Up(MouseButton::Left) => {
            if app.terminal_selection.dragging {
                let text = if let Some(inst) = app.terminal_manager.active_instance_mut() {
                    app.terminal_selection.extract_text(inst.screen_mut())
                } else {
                    None
                };
                if let Some(text) = text {
                    app.set_clipboard(&text);
                }
                app.terminal_selection.dragging = false;
            }
            if app.preview_selection.as_ref().is_some_and(|s| s.dragging) {
                end_preview_press(app);
            }
            super::swarm_run::end_drag(app);
            if app.chat_state.input_dragging {
                if let Some(text) = app.chat_state.text_input.selected_text().map(str::to_owned)
                    && !text.is_empty()
                {
                    app.set_clipboard(&text);
                }
                app.chat_state.end_input_mouse_selection();
            }
            if app.chat_state.chat_dragging {
                // Released without selecting anything: a click, which
                // follows the link it landed on (a drag still selects), or
                // else opens / closes the long tool-call marker it landed on.
                let click = (!app.chat_state.has_text_selection())
                    .then_some(app.chat_state.text_sel_anchor)
                    .flatten();
                let href = click
                    .and_then(|(line, ch)| app.chat_state.link_at_text_pos(line, ch))
                    .map(str::to_owned);
                if let Some(text) = app.chat_state.selected_chat_text() {
                    app.set_clipboard(&text);
                }
                app.chat_state.chat_dragging = false;
                if let Some(href) = href {
                    follow_chat_link(app, &href);
                } else if let Some((line, _)) = click {
                    app.chat_state.toggle_marker_at(line);
                }
            }
            // Drag-release keeps the selection. Clipboard writes are Ctrl+C
            // and Ctrl+X; copying here made Delete/Backspace of a selected
            // block replace the clipboard.
            app.mouse_dragging = false;
            app.scrollbar_dragging = None;
        }
        // Windows no longer requests any-motion tracking (`?1003h`), so this
        // arrives only on Unix — there the reports decode to `Event::Mouse`
        // instead of leaking into the key stream as keystrokes. On Windows the
        // hint is re-derived from `app.last_mouse` (recorded above for every
        // event kind) by `scroll_preview_lines`; only motion-following is lost.
        MouseEventKind::Moved => {
            update_preview_hover(app, col, row);
            update_chat_hover(app, col, row);
        }
        _ => {}
    }
}

/// Track the chat transcript link under the pointer for the hover paint.
fn update_chat_hover(app: &mut App, col: u16, row: u16) {
    let href = if side_panel_chat_scroll_at(app, col, row) {
        app.chat_state.link_at(col, row).map(str::to_owned)
    } else {
        None
    };
    if app.chat_state.hovered_href != href {
        app.chat_state.hovered_href = href;
        app.needs_immediate_render = true;
    }
}

/// Scroll the agent-chat output by `delta` rendered lines (negative = up).
fn scroll_chat_output(app: &mut App, delta: i32) {
    if delta == 0 {
        return;
    }
    // The rows move under the pointer; the next motion finds the link again.
    app.chat_state.hovered_href = None;
    if delta < 0 {
        app.chat_state.scroll_offset = app
            .chat_state
            .scroll_offset
            .saturating_sub((-delta) as usize);
    } else {
        app.chat_state.scroll_offset = app.chat_state.scroll_offset.saturating_add(delta as usize);
    }
    if app.chat_state.active_conv_busy() {
        app.chat_state.user_scrolled_during_stream = true;
    }
}

fn side_panel_chat_scroll_at(app: &App, col: u16, row: u16) -> bool {
    app.panel_visible.side_panel
        && matches!(app.side_panel, SidePanelMode::AgentChat)
        && app
            .layout
            .side_panel_area
            .is_some_and(|area| area.contains((col, row).into()))
}

/// Where a mouse-wheel event should act.
#[derive(Debug, PartialEq)]
enum WheelTarget {
    /// Left panel (file tree / search / review list / changes list).
    FileTree,
    /// Editor group: source buffer, diff states, markdown preview.
    Editor,
    /// Side panel (chat / dashboard / git / memory).
    SidePanel,
    /// Embedded terminal scrollback.
    Terminal,
    /// Route by pointer position (only when the focused panel is hidden).
    Hover,
}

/// Prefer scrolling the overflowing prompt unless the pointer is on the transcript.
///
/// Chat has no separate input vs output focus — `Focus::SidePanel` covers both.
/// Focus-first wheel delivery still reports the physical pointer, which usually
/// rests on the editor while composing, so requiring an input-rect hit would
/// never scroll the prompt.
fn chat_wheel_prefers_input(over_conv: bool, input_overflows: bool, streaming: bool) -> bool {
    input_overflows && !streaming && !over_conv
}

/// Wheel events follow *focus*: the focused panel takes the wheel regardless
/// of pointer position. Focus changes are keyboard-driven (Alt+1..4, or mux
/// pane chords that never move the mouse) while the captured pointer
/// typically rests over the editor — hover routing then scrolls a panel the
/// user isn't looking at (W1: side panel + terminal, reported on Windows
/// under psmux; later reproduced with the file tree focused, so routing is
/// now focus-first for every panel). Hover remains only as the fallback when
/// the focused panel is hidden (stale focus after a panel toggle). While a
/// panel is fullscreen it is the only thing on screen, so the wheel pins to
/// it even if focus drifted (Alt+1..4 don't clear fullscreen).
fn wheel_target(focus: Focus, visible: &PanelVisibility, fullscreen: Option<Focus>) -> WheelTarget {
    if let Some(fs) = fullscreen {
        return match fs {
            Focus::FileTree => WheelTarget::FileTree,
            Focus::Editor => WheelTarget::Editor,
            Focus::SidePanel => WheelTarget::SidePanel,
            Focus::Terminal => WheelTarget::Terminal,
        };
    }
    match focus {
        Focus::FileTree if visible.file_tree => WheelTarget::FileTree,
        Focus::Editor if visible.editor => WheelTarget::Editor,
        Focus::SidePanel if visible.side_panel => WheelTarget::SidePanel,
        Focus::Terminal if visible.terminal => WheelTarget::Terminal,
        _ => WheelTarget::Hover,
    }
}

/// One wheel step on the left panel, respecting the active mode's list.
fn scroll_left_panel(app: &mut App, up: bool) {
    let delta = theme::MOUSE_SCROLL_DELTA;
    match app.left_panel {
        LeftPanelMode::FileTree => {
            if up {
                app.file_tree.scroll_up(delta);
            } else {
                app.file_tree.scroll_down(delta);
            }
        }
        LeftPanelMode::Search => {
            if up {
                app.search_panel.scroll.scroll_up(delta);
            } else {
                let count = app.search_panel.results.len();
                app.search_panel.scroll.scroll_down(delta, count);
            }
        }
        LeftPanelMode::Review => {
            if let Some(ref mut br) = app.batch_review {
                if up {
                    br.scroll_offset = br.scroll_offset.saturating_sub(delta);
                } else {
                    let max = br.proposals.len().saturating_sub(1);
                    br.scroll_offset = (br.scroll_offset + delta).min(max);
                }
            }
        }
        LeftPanelMode::Changes => {
            if let Some(ref mut cs) = app.changes_state {
                if up {
                    cs.scroll_offset = cs.scroll_offset.saturating_sub(delta);
                } else {
                    let max = cs.entries.len().saturating_sub(1);
                    cs.scroll_offset = (cs.scroll_offset + delta).min(max);
                }
            }
        }
        LeftPanelMode::TurnReview => {
            let view = &mut app.turn_review_view;
            if up {
                view.scroll_offset = view.scroll_offset.saturating_sub(delta);
            } else {
                let files = app
                    .pending_turn_reviews
                    .get(view.active)
                    .map(|r| r.set.files.len())
                    .unwrap_or(0);
                view.scroll_offset = (view.scroll_offset + delta).min(files.saturating_sub(1));
            }
        }
    }
}

/// One wheel step on whatever the editor pane currently shows: batch-review
/// diff, Changes diff, single-proposal diff, or the source buffer. A lingering
/// `changes_state` outside Changes mode never swallows the wheel — the buffer
/// scrolls (the old ScrollUp arm got this wrong and went dead instead).
fn scroll_editor_content(app: &mut App, up: bool) {
    let delta = theme::MOUSE_SCROLL_DELTA;
    if let Some(ref mut br) = app.batch_review {
        br.diff_scroll = if up {
            br.diff_scroll.saturating_sub(delta)
        } else {
            br.diff_scroll + delta
        };
    } else if app.left_panel == LeftPanelMode::Changes {
        if let Some(ref mut cs) = app.changes_state {
            cs.diff_scroll = if up {
                cs.diff_scroll.saturating_sub(delta)
            } else {
                cs.diff_scroll + delta
            };
        }
    } else if let Some(ref mut review) = app.diff_review {
        review.scroll_top = if up {
            review.scroll_top.saturating_sub(delta)
        } else {
            review.scroll_top + delta
        };
    } else if let Some(buf) = app.buffers.get_mut(app.active_buffer) {
        if up {
            buf.scroll.top_line = buf.scroll.top_line.saturating_sub(delta);
        } else {
            let (_, content_w) = editor_viewport(buf.line_count(), app.layout.editor_area);
            let max = buf.scroll_line_count(content_w).saturating_sub(1);
            buf.scroll.top_line = (buf.scroll.top_line + delta).min(max);
        }
    }
}

/// One wheel step on the focused editor group.
///
/// Preview-only mode has no source pane, so the wheel drives the preview. In
/// split view it drives the *source* wherever the pointer sits, and the
/// preview follows it (`render::sync_preview_to_editor`). Sub-routing by
/// pointer is deliberately gone: focus here is keyboard-driven and the
/// reported pointer is routinely stale, so whichever half the mouse happened
/// to rest over captured every wheel event and the other half could not be
/// scrolled at all.
fn scroll_editor_group(app: &mut App, up: bool) {
    if app.layout.preview_area.is_some() && app.layout.editor_area.is_empty() {
        let delta = theme::MOUSE_SCROLL_DELTA as i32;
        scroll_preview_lines(app, if up { -delta } else { delta });
        return;
    }
    scroll_editor_content(app, up);
}

/// One wheel step (3 lines) on the side panel. The HISTORY panel scrolls its
/// focused section; every other side mode scrolls the chat transcript.
fn scroll_side_panel(app: &mut App, up: bool, col: u16, row: u16) {
    match app.side_panel {
        SidePanelMode::SwarmDashboard => super::swarm_run::scroll_wheel(app, up, col, row),
        SidePanelMode::Queue => super::queue_run::scroll_wheel(app, up),
        SidePanelMode::HistoryPanel => {
            let delta = theme::MOUSE_SCROLL_DELTA as isize;
            app.history_panel
                .scroll_section(if up { -delta } else { delta });
        }
        SidePanelMode::CodeGraph => {
            // Must not fall through to the chat arm: this panel has its own
            // scroll state and no chat transcript.
            let delta = theme::MOUSE_SCROLL_DELTA;
            if up {
                app.code_graph_panel.scroll.scroll_up(delta);
            } else {
                app.code_graph_panel
                    .scroll
                    .scroll_down(delta, app.code_graph_panel.lines.len());
            }
        }
        SidePanelMode::AgentChat if app.chat_state.autocomplete.is_open() => {
            // An open completion list takes the wheel, like Up/Down.
            let step = theme::MOUSE_SCROLL_DELTA as isize;
            app.chat_state
                .autocomplete
                .move_selection(if up { -step } else { step });
        }
        _ => {
            // Wheel while chat is focused: prefer the overflowing prompt unless
            // the pointer is explicitly over the transcript. Focus-first routing
            // leaves the mouse parked on the editor while typing, so a strict
            // input-rect hit-test would always miss and scroll the output instead.
            let over_conv = app
                .chat_state
                .conv_area_cache
                .is_some_and(|area| area.contains((col, row).into()));
            let panel_w = app.layout.side_panel_area.map(|a| a.width).unwrap_or(40);
            if chat_wheel_prefers_input(
                over_conv,
                app.chat_state.input_overflows_viewport(panel_w),
                app.chat_state.active_conv_busy(),
            ) {
                let delta = theme::MOUSE_SCROLL_DELTA as i32;
                let moved = app
                    .chat_state
                    .scroll_input_by_visual_lines(if up { -delta } else { delta }, panel_w);
                if moved {
                    return;
                }
            }
            app.chat_state.scroll_offset = if up {
                app.chat_state
                    .scroll_offset
                    .saturating_sub(theme::MOUSE_SCROLL_DELTA)
            } else {
                app.chat_state
                    .scroll_offset
                    .saturating_add(theme::MOUSE_SCROLL_DELTA)
            };
            if app.chat_state.active_conv_busy() {
                app.chat_state.user_scrolled_during_stream = true;
            }
        }
    }
}

/// One wheel step (3 lines) of embedded-terminal scrollback.
fn scroll_terminal_scrollback(app: &mut App, up: bool) {
    if let Some(inst) = app.terminal_manager.active_instance_mut() {
        let current = inst.screen().scrollback();
        let next = if up {
            current + 3
        } else {
            current.saturating_sub(3)
        };
        inst.screen_mut().set_scrollback(next);
    }
}

/// Mouse handling while a review is pending. Review interactions (hunk
/// gutter, batch file list, diff scroll) plus read-only agent-chat browsing
/// (wheel scroll, scrollbar drag, text selection). Everything else stays
/// locked until the user finishes the review. Wheel routing here stays
/// pointer-based: review is modal and focus is locked to the review surfaces,
/// so the focus-first rule of `wheel_target` does not apply.
fn handle_mouse_review(app: &mut App, mouse: crossterm::event::MouseEvent) {
    let col = mouse.column;
    let row = mouse.row;

    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            // Scrollbar on the right edge of the diff pane: start a drag and
            // jump to the clicked row. The track sits below the 1-row header
            // for batch review; the single-proposal overlay has no header.
            let editor = app.layout.editor_area;
            if editor.width > 0 && editor.height > 0 && col == editor.x + editor.width - 1 {
                let header_offset = if app.batch_review.is_some() { 1 } else { 0 };
                if row >= editor.y + header_offset && row < editor.bottom() {
                    app.scrollbar_dragging = Some(ScrollbarTarget::ReviewDiff);
                    app.scroll_panel_to_row(ScrollbarTarget::ReviewDiff, row);
                    return;
                }
            }

            if let Some(ref mut review) = app.diff_review {
                if app.layout.editor_area.contains((col, row).into())
                    && col < app.layout.editor_area.x + DIFF_GUTTER_WIDTH
                {
                    let relative_row = (row - app.layout.editor_area.y) as usize;
                    if let Some(hunk_idx) = diff_overlay::hunk_at_row(review, relative_row) {
                        let current = review
                            .proposal
                            .structural_hunks
                            .get(hunk_idx)
                            .map(|h| h.status.clone());
                        match current {
                            Some(gaviero_core::types::HunkStatus::Accepted) => {
                                review.reject_hunk(hunk_idx);
                            }
                            _ => {
                                review.accept_hunk(hunk_idx);
                            }
                        }
                    }
                }
                return;
            }

            if let Some(hdr) = app.layout.side_header_area
                && hdr.contains((col, row).into())
            {
                app.focus = Focus::SidePanel;
                return;
            }

            if let Some(area) = app.layout.side_panel_area
                && area.contains((col, row).into())
                && matches!(app.side_panel, SidePanelMode::AgentChat)
            {
                app.focus = Focus::SidePanel;
                let scrollbar_x = area.x + area.width.saturating_sub(1);
                if col == scrollbar_x {
                    app.scrollbar_dragging = Some(ScrollbarTarget::Chat);
                    app.scroll_panel_to_row(ScrollbarTarget::Chat, row);
                    return;
                }
                if let Some(text) = app.chat_state.copy_button_at(col, row).map(str::to_owned) {
                    copy_chat_code_block(app, &text);
                    return;
                }
                if let Some((line, ci)) = app.chat_state.screen_to_text_pos(col, row) {
                    app.chat_state.start_text_selection(line, ci);
                } else {
                    app.chat_state.clear_text_selection();
                }
                return;
            }

            if let (Some(area), Some(ref mut br)) =
                (app.layout.file_tree_area, app.batch_review.as_mut())
                && app.left_panel == LeftPanelMode::Review
                && area.contains((col, row).into())
            {
                let relative_row = row.saturating_sub(area.y) as usize;
                let idx = br.scroll_offset + relative_row;
                if idx < br.proposals.len() {
                    br.selected_index = idx;
                    br.diff_scroll = 0;
                }
            }
        }
        MouseEventKind::ScrollUp => {
            if let Some(ref mut br) = app.batch_review {
                if app.layout.editor_area.contains((col, row).into()) {
                    br.diff_scroll = br.diff_scroll.saturating_sub(theme::MOUSE_SCROLL_DELTA);
                } else if let Some(area) = app.layout.file_tree_area
                    && area.contains((col, row).into())
                {
                    br.scroll_offset = br.scroll_offset.saturating_sub(theme::MOUSE_SCROLL_DELTA);
                }
            } else if let Some(ref mut review) = app.diff_review
                && app.layout.editor_area.contains((col, row).into())
            {
                review.scroll_top = review.scroll_top.saturating_sub(theme::MOUSE_SCROLL_DELTA);
            }
            if side_panel_chat_scroll_at(app, col, row) {
                scroll_chat_output(app, -(theme::MOUSE_SCROLL_DELTA as i32));
            }
        }
        MouseEventKind::ScrollDown => {
            if let Some(ref mut br) = app.batch_review {
                if app.layout.editor_area.contains((col, row).into()) {
                    br.diff_scroll += theme::MOUSE_SCROLL_DELTA;
                } else if let Some(area) = app.layout.file_tree_area
                    && area.contains((col, row).into())
                {
                    let max = br.proposals.len().saturating_sub(1);
                    br.scroll_offset = (br.scroll_offset + theme::MOUSE_SCROLL_DELTA).min(max);
                }
            } else if let Some(ref mut review) = app.diff_review
                && app.layout.editor_area.contains((col, row).into())
            {
                review.scroll_top += theme::MOUSE_SCROLL_DELTA;
            }
            if side_panel_chat_scroll_at(app, col, row) {
                scroll_chat_output(app, theme::MOUSE_SCROLL_DELTA as i32);
            }
        }
        MouseEventKind::Drag(MouseButton::Left) => match app.scrollbar_dragging {
            Some(ScrollbarTarget::ReviewDiff) => {
                app.scroll_panel_to_row(ScrollbarTarget::ReviewDiff, row);
            }
            Some(ScrollbarTarget::Chat) => {
                app.scroll_panel_to_row(ScrollbarTarget::Chat, row);
            }
            _ => {}
        },
        MouseEventKind::Up(MouseButton::Left) => {
            app.scrollbar_dragging = None;
        }
        _ => {}
    }
}

pub(super) fn scroll_panel_to_row(app: &mut App, target: ScrollbarTarget, row: u16) {
    match target {
        ScrollbarTarget::Editor => {
            let area = app.layout.editor_area;
            let Some(buf) = app.buffers.get_mut(app.active_buffer) else {
                return;
            };
            let track_height = area.height as usize;
            if track_height == 0 {
                return;
            }
            let (_, content_w) = editor_viewport(buf.line_count(), area);
            let total = buf.scroll_line_count(content_w);
            if total <= track_height {
                return;
            }
            let max_scroll = total.saturating_sub(track_height);
            let row_in_track = row.saturating_sub(area.y) as usize;
            let fraction = row_in_track as f64 / track_height.saturating_sub(1).max(1) as f64;
            buf.scroll.top_line = (fraction * max_scroll as f64)
                .round()
                .min(max_scroll as f64) as usize;
        }
        ScrollbarTarget::MarkdownPreview => {
            let Some(area) = app.layout.preview_area else {
                return;
            };
            let track_height = area.height as usize;
            if track_height == 0 {
                return;
            }
            let total = app.preview_line_count;
            if total <= app.preview_viewport_lines {
                return;
            }
            let max_scroll = total.saturating_sub(app.preview_viewport_lines);
            let row_in_track = row
                .saturating_sub(area.y)
                .min(area.height.saturating_sub(1)) as usize;
            let fraction = row_in_track as f64 / track_height.saturating_sub(1).max(1) as f64;
            app.set_preview_scroll(
                (fraction * max_scroll as f64)
                    .round()
                    .min(max_scroll as f64) as usize,
            );
        }
        ScrollbarTarget::Chat => {
            let Some(area) = app.chat_state.conv_area_cache else {
                return;
            };
            let track_height = area.height as usize;
            let total = app.chat_state.rendered_lines_cache.len();
            if track_height == 0 || total <= track_height {
                return;
            }
            let max_scroll = total - track_height;
            let row_in_track = row
                .saturating_sub(area.y)
                .min(area.height.saturating_sub(1)) as usize;
            let fraction = row_in_track as f64 / track_height.saturating_sub(1).max(1) as f64;
            app.chat_state.scroll_offset = (fraction * max_scroll as f64)
                .round()
                .min(max_scroll as f64) as usize;
        }
        ScrollbarTarget::CodeGraph => {
            let Some(area) = app.layout.side_panel_area else {
                return;
            };
            let body = crate::panels::code_graph_panel::CodeGraphPanel::geometry(area).body;
            let track_height = body.height as usize;
            if track_height == 0 {
                return;
            }
            let panel = &mut app.code_graph_panel;
            let max_scroll = panel.max_scroll(track_height);
            if max_scroll == 0 {
                return;
            }
            let row_in_track = row
                .saturating_sub(body.y)
                .min(body.height.saturating_sub(1)) as usize;
            let fraction = row_in_track as f64 / track_height.saturating_sub(1).max(1) as f64;
            panel.scroll.offset = (fraction * max_scroll as f64)
                .round()
                .min(max_scroll as f64) as usize;
        }
        ScrollbarTarget::Terminal => {
            let Some(area) = app.layout.terminal_area else {
                return;
            };
            // The track is the content rows, below the title / tab row.
            let track = area.height.saturating_sub(1);
            let row_in_track = row.saturating_sub(area.y + 1);
            if let Some(inst) = app.terminal_manager.active_instance_mut() {
                use crate::panels::terminal::{history_rows, scrollback_at_track_row};
                let screen = inst.screen_mut();
                let history = history_rows(screen);
                screen.set_scrollback(scrollback_at_track_row(row_in_track, track, history));
            }
        }
        ScrollbarTarget::LeftPanel => {
            let Some(area) = app.layout.file_tree_area else {
                return;
            };
            let track_height = area.height as usize;
            if track_height == 0 {
                return;
            }
            match app.left_panel {
                LeftPanelMode::FileTree => {
                    let total = app.file_tree.entries.len();
                    if total <= track_height {
                        return;
                    }
                    let max_scroll = total.saturating_sub(track_height);
                    let row_in_track = row.saturating_sub(area.y) as usize;
                    let fraction =
                        row_in_track as f64 / track_height.saturating_sub(1).max(1) as f64;
                    app.file_tree.scroll.offset = (fraction * max_scroll as f64)
                        .round()
                        .min(max_scroll as f64)
                        as usize;
                }
                LeftPanelMode::Search => {
                    let total = app.search_panel.results.len();
                    let viewport = track_height
                        .saturating_sub(crate::panels::search::SearchPanelState::HEADER_ROWS);
                    if total <= viewport {
                        return;
                    }
                    let max_scroll = total.saturating_sub(viewport);
                    let row_in_track = row.saturating_sub(area.y) as usize;
                    let fraction =
                        row_in_track as f64 / track_height.saturating_sub(1).max(1) as f64;
                    app.search_panel.scroll.offset = (fraction * max_scroll as f64)
                        .round()
                        .min(max_scroll as f64)
                        as usize;
                }
                LeftPanelMode::Review => {
                    if let Some(ref mut br) = app.batch_review {
                        let total = br.proposals.len();
                        if total <= track_height {
                            return;
                        }
                        let max_scroll = total.saturating_sub(track_height);
                        let row_in_track = row.saturating_sub(area.y) as usize;
                        let fraction =
                            row_in_track as f64 / track_height.saturating_sub(1).max(1) as f64;
                        br.scroll_offset = (fraction * max_scroll as f64)
                            .round()
                            .min(max_scroll as f64)
                            as usize;
                    }
                }
                LeftPanelMode::TurnReview => {}
                LeftPanelMode::Changes => {
                    if let Some(ref mut cs) = app.changes_state {
                        let total = cs.entries.len();
                        if total <= track_height {
                            return;
                        }
                        let max_scroll = total.saturating_sub(track_height);
                        let row_in_track = row.saturating_sub(area.y) as usize;
                        let fraction =
                            row_in_track as f64 / track_height.saturating_sub(1).max(1) as f64;
                        cs.scroll_offset = (fraction * max_scroll as f64)
                            .round()
                            .min(max_scroll as f64)
                            as usize;
                    }
                }
            }
        }
        ScrollbarTarget::ReviewDiff => {
            let area = app.layout.editor_area;
            if area.height == 0 {
                return;
            }
            if let Some(ref mut br) = app.batch_review {
                // Diff content starts one row below the file-path header, so the
                // track is `area.height - 1` rows tall.
                let track_height = area.height.saturating_sub(1) as usize;
                let total = br.cached_diff.len();
                if track_height == 0 || total <= track_height {
                    return;
                }
                let max_scroll = total - track_height;
                let row_in_track = row
                    .saturating_sub(area.y + 1)
                    .min(area.height.saturating_sub(2)) as usize;
                let fraction = row_in_track as f64 / track_height.saturating_sub(1).max(1) as f64;
                br.diff_scroll = (fraction * max_scroll as f64)
                    .round()
                    .min(max_scroll as f64) as usize;
            } else if let Some(ref mut review) = app.diff_review {
                // The single-proposal overlay fills the whole pane (no header).
                let track_height = area.height as usize;
                let total = review.diff_lines().len();
                if total <= track_height {
                    return;
                }
                let max_scroll = total - track_height;
                let row_in_track = row
                    .saturating_sub(area.y)
                    .min(area.height.saturating_sub(1)) as usize;
                let fraction = row_in_track as f64 / track_height.saturating_sub(1).max(1) as f64;
                review.scroll_top = (fraction * max_scroll as f64)
                    .round()
                    .min(max_scroll as f64) as usize;
            }
        }
    }
}

pub(super) fn set_cursor_from_mouse(app: &mut App, col: u16, row: u16) {
    let Some(buf) = app.buffers.get_mut(app.active_buffer) else {
        return;
    };
    let area = app.layout.editor_area;
    let gutter_w = gutter_width(buf.line_count());
    if col >= area.x + gutter_w {
        let (_, content_w) = editor_viewport(buf.line_count(), area);
        let visual_col = (col - area.x - gutter_w) as usize + buf.scroll.left_col;
        let click_row = (row - area.y) as usize + buf.scroll.top_line;
        if buf.word_wrap && content_w > 0 {
            let layout = buf.wrap_layout(content_w);
            if let Some(seg) = layout.segment_at(click_row) {
                // Click column is relative to the row's left edge, which is also
                // where a wrapped row restarts its tab stops.
                let char_col = buf.segment_visual_to_char_col(
                    seg,
                    visual_col,
                    layout.is_last_of_line(click_row),
                );
                buf.cursor.line = seg.logical_line;
                buf.cursor.col = char_col.min(buf.line_len(seg.logical_line));
            }
        } else {
            // Rows and file lines only coincide while nothing is folded.
            let hidden = buf.hidden_lines();
            let max_row = (buf.line_count() - hidden.total()).saturating_sub(1);
            buf.cursor.line = hidden.line_at_row(click_row.min(max_row));
            let char_col = buf.visual_to_char_col(buf.cursor.line, visual_col);
            let line_len = buf.line_len(buf.cursor.line);
            buf.cursor.col = char_col.min(line_len);
        }
        // The click is the new horizontal intent, even when it lands on the cell
        // the cursor already occupied.
        buf.reset_goal_col();
    }
}

/// Logical line drawn on screen row `row` of the editor area.
fn editor_line_at_screen_row(app: &App, row: u16) -> Option<usize> {
    let area = app.layout.editor_area;
    let buf = app.buffers.get(app.active_buffer)?;
    if row < area.y || row >= area.bottom() {
        return None;
    }
    let visual_row = (row - area.y) as usize + buf.scroll.top_line;
    let (_, content_w) = editor_viewport(buf.line_count(), area);

    if buf.word_wrap && content_w > 0 {
        let layout = buf.wrap_layout(content_w);
        let seg = layout.segment_at(visual_row)?;
        // Only the first row of a wrapped line carries a number and an arrow.
        if seg.start_col != 0 {
            return None;
        }
        return Some(seg.logical_line);
    }

    let hidden = buf.hidden_lines();
    if visual_row >= buf.line_count() - hidden.total() {
        return None;
    }
    Some(hidden.line_at_row(visual_row))
}

/// Collapse or expand the block whose arrow sits on screen row `row`.
/// Returns `false` when that row has no arrow, so the caller can fall through
/// to ordinary cursor placement.
fn toggle_fold_at_screen_row(app: &mut App, row: u16) -> bool {
    let Some(line) = editor_line_at_screen_row(app, row) else {
        return false;
    };
    let Some(buf) = app.buffers.get_mut(app.active_buffer) else {
        return false;
    };
    if buf.fold_marker(line) == crate::editor::fold::FoldMarker::None {
        return false;
    }
    let toggled = buf.toggle_fold(line).is_some();
    if toggled {
        // Deliberately not `ensure_editor_cursor_visible`: clicking an arrow
        // far from the cursor must not scroll the view to the cursor.
        clamp_editor_scroll(app);
    }
    toggled
}

/// Pull the editor's scroll offset back inside the rows that still exist.
fn clamp_editor_scroll(app: &mut App) {
    let area = app.layout.editor_area;
    if let Some(buf) = app.buffers.get_mut(app.active_buffer) {
        let (vp_h, vp_w) = editor_viewport(buf.line_count(), area);
        buf.clamp_scroll_top(vp_h, vp_w);
    }
}

/// Fold or unfold the innermost block around the cursor (F10).
pub(super) fn toggle_fold_at_cursor(app: &mut App) {
    let Some(buf) = app.buffers.get_mut(app.active_buffer) else {
        return;
    };
    let line = buf.cursor.line;
    let message = match buf.toggle_fold(line) {
        Some(header) => format!("Fold toggled at line {}", header + 1),
        None => "No foldable block here".to_string(),
    };
    app.status_message = Some((message, std::time::Instant::now()));
    app.ensure_editor_cursor_visible();
}

/// Collapse every block, or expand all of them when something is collapsed
/// already (Shift+F10).
pub(super) fn toggle_all_folds(app: &mut App) {
    let Some(buf) = app.buffers.get_mut(app.active_buffer) else {
        return;
    };
    let collapse = !buf.has_collapsed_folds();
    let count = buf.set_all_folds(collapse);
    let message = if collapse {
        format!("Collapsed {count} block(s)")
    } else {
        format!("Expanded {count} block(s)")
    };
    app.status_message = Some((message, std::time::Instant::now()));
    app.ensure_editor_cursor_visible();
}

/// How long to ignore a follow-up text paste after one just landed.
///
/// On Windows, Ctrl+V can produce both an `Action::Paste` (arboard) and one or
/// more terminal `Event::Paste` chunks (bracketed-paste / key-burst). Without
/// a short debounce the second delivery double-inserts (or, historically,
/// prepended and reversed the buffer when `paste_text` reset the cursor).
pub(super) const TEXT_PASTE_DEBOUNCE_MS: u64 = 400;

/// After a Windows text paste, ignore InsertChar/Enter/Tab for this long so
/// ConPTY key-burst stragglers (often a lone `\` below the Paste coalescer's
/// `RAW_PASTE_MIN_CHARS` bar) cannot append at the cursor.
pub(super) const WINDOWS_PASTE_SETTLE_MS: u64 = 300;

pub(super) fn note_text_paste(app: &mut App) {
    let now = std::time::Instant::now();
    app.last_text_paste = Some(now);
    if cfg!(windows) {
        app.windows_paste_settle_until =
            Some(now + std::time::Duration::from_millis(WINDOWS_PASTE_SETTLE_MS));
    }
}

pub(super) fn should_skip_duplicate_text_paste(app: &App) -> bool {
    app.last_text_paste
        .is_some_and(|at| at.elapsed() < std::time::Duration::from_millis(TEXT_PASTE_DEBOUNCE_MS))
}

/// Whether a Windows text paste landed less than `WINDOWS_PASTE_SETTLE_MS`
/// ago: text keys arriving now are almost certainly ConPTY paste residue,
/// and `key_route::route_key` drops them.
pub(super) fn paste_settling(app: &App) -> bool {
    cfg!(windows)
        && app
            .windows_paste_settle_until
            .is_some_and(|until| std::time::Instant::now() < until)
}

/// Whether a Windows `Event::Paste` payload may be replaced by the system
/// clipboard.
///
/// Only when the clipboard *corroborates* it: an empty payload (the terminal
/// signalled a paste it could not represent as text — Windows Terminal does
/// this for image clipboards) or a payload the clipboard starts with (the
/// leading chunk of a gesture the coalescer split; later chunks are dropped by
/// [`should_skip_duplicate_text_paste`]).
///
/// Under psmux+ConPTY, AltGr-`~` used to abort the coalescer so the payload
/// is often exactly the clipboard prefix ending at `topology: ` — preferring
/// the OS clipboard recovers the full paste.
///
/// Substituting the clipboard unconditionally made every reconstructed paste a
/// clipboard dump — including ones the coalescer built out of ordinary typing,
/// which is how stale clipboard text appeared mid-line, and including pastes
/// that never came from the clipboard at all (drag-and-drop paths).
fn prefer_clipboard_paste(payload: &str, clipboard: &str) -> bool {
    if clipboard.is_empty() {
        return false;
    }
    if payload.is_empty() {
        return true;
    }
    // Enter reaches the coalescer as `\n`; clipboards carry CRLF.
    let normalize = |s: &str| s.replace("\r\n", "\n").replace('\r', "\n");
    normalize(clipboard).starts_with(&normalize(payload))
}

pub(super) fn handle_paste(app: &mut App, text: &str) {
    if app.has_active_review() {
        return;
    }

    // Windows: ConPTY never surfaces a native crossterm Paste — the coalescer
    // rebuilds one from `ESC[200~…ESC[201~` / raw key bursts, and a mid-burst
    // timeout can split a single gesture into multiple Event::Paste values
    // whose payloads are incomplete. When the system clipboard corroborates
    // the payload, prefer that one clean copy over the reconstructed stream.
    let paste_body = if cfg!(windows) {
        let clip = get_clipboard(app);
        if prefer_clipboard_paste(text, &clip) {
            clip
        } else {
            text.to_string()
        }
    } else {
        text.to_string()
    };

    match app.focus {
        Focus::Editor => {
            if paste_body.is_empty() {
                return;
            }
            if should_skip_duplicate_text_paste(app) {
                return;
            }
            let area = app.layout.editor_area;
            if let Some(buf) = app.buffers.get_mut(app.active_buffer) {
                buf.paste_text(&paste_body);
                let (vp_h, vp_w) = editor_viewport(buf.line_count(), area);
                buf.ensure_cursor_visible(vp_h, vp_w);
            }
            note_text_paste(app);
        }
        Focus::SidePanel => {
            // Many terminals intercept Ctrl+V / Ctrl+Shift+V themselves and
            // forward an empty bracketed-paste payload when the clipboard
            // holds an image (no text representation). Prefer attaching the
            // image in that case so the paste still works.
            //
            // On Windows this requires `platform::set_bracketed_paste` to
            // advertise `?2004h` and `event::read_crossterm_batch` to turn
            // the Esc-keyed `ESC[200~ESC[201~` burst into `Event::Paste("")`
            // — crossterm itself never emits Paste on the console backend.
            if paste_body.is_empty() && super::side_panel::try_attach_clipboard_image(app) {
                return;
            }
            if paste_body.is_empty() {
                return;
            }
            if should_skip_duplicate_text_paste(app) {
                return;
            }
            if app.side_panel == SidePanelMode::SwarmDashboard {
                super::swarm_run::handle_paste(app, &paste_body);
            } else if app.side_panel == SidePanelMode::Queue {
                super::queue_run::handle_paste(app, &paste_body);
            } else if app.chat_state.ask_typing_insert_str(&paste_body) {
                // Pasted into the answer being typed for an agent question.
            } else {
                app.chat_state.insert_str(&paste_body);
                // The pasted text may carry an `@` token and the start of its
                // path — a burst of fast typing on Windows arrives here too.
                // Completing from that text is the whole point of the popup:
                // fill the list for it instead of showing the one that was
                // open before (usually the unfiltered first page). A
                // conversation title has nothing to reference.
                if !app.chat_state.renaming {
                    app.refresh_chat_autocomplete();
                }
            }
            note_text_paste(app);
        }
        // Files copied in the OS file manager, or dropped on the terminal
        // window (which pastes their paths): copy into the selected folder.
        Focus::FileTree if super::file_paste::explorer_focused(app) => {
            if should_skip_duplicate_text_paste(app) {
                return;
            }
            super::file_paste::start_paste(app, Some(&paste_body));
            // Windows: arms the settle window so ConPTY's leftover keys
            // cannot answer the copy question.
            note_text_paste(app);
        }
        _ => {}
    }
}

pub(super) fn search_selected_in_workspace(app: &mut App) {
    let query = if let Some(buf) = app.buffers.get_mut(app.active_buffer) {
        let selected = buf.selected_text();
        if selected.is_empty() {
            buf.select_word_at_cursor()
        } else {
            selected
        }
    } else {
        String::new()
    };

    let content_mode = app.search_panel.mode == crate::panels::search::SearchMode::Content;
    if content_mode
        && !app.search_panel.results.is_empty()
        && (query.trim().is_empty() || query.trim() == app.search_panel.query)
    {
        app.goto_next_search_result();
        return;
    }

    if query.trim().is_empty() {
        return;
    }

    app.search_panel.mode = crate::panels::search::SearchMode::Content;
    app.search_panel.input.clear();
    app.search_panel.input.insert_str(&query);
    app.search_panel.editing = false;

    let roots = app.workspace.roots();
    let excludes: Vec<String> = app.file_tree.exclude_patterns.clone();
    app.search_panel.search(&query, &roots, &excludes);

    app.left_panel = LeftPanelMode::Search;
    if !app.panel_visible.file_tree {
        app.panel_visible.file_tree = true;
    }

    let count = app.search_panel.results.len();
    if count > 0 {
        app.goto_next_search_result();
    }
    app.status_message = Some((
        format!("Found {} results for '{}'", count, query),
        std::time::Instant::now(),
    ));
}

pub(super) fn goto_next_search_result(app: &mut App) {
    if app.search_panel.results.is_empty() {
        return;
    }

    let count = app.search_panel.results.len();
    app.search_panel.scroll.selected = (app.search_panel.scroll.selected + 1) % count;
    app.search_panel.scroll.ensure_visible();

    let result = app.search_panel.results[app.search_panel.scroll.selected].clone();

    if result.abs_path.exists() {
        app.open_file(&result.abs_path);
        app.focus = Focus::Editor;
        if let Some(buf) = app.buffers.get_mut(app.active_buffer) {
            let target = result.line_number.saturating_sub(1);
            let max = buf.line_count().saturating_sub(1);
            buf.cursor.line = target.min(max);
            buf.cursor.col = 0;
            buf.cursor.anchor = None;
            buf.scroll.top_line = target.saturating_sub(10);
            if result.line_number > 0 {
                buf.set_search_highlight(Some(app.search_panel.query.clone()));
            }
        }
    }

    let idx = app.search_panel.scroll.selected + 1;
    let total = app.search_panel.results.len();
    let location = if result.line_number == 0 {
        result.path.display().to_string()
    } else {
        format!("{}:{}", result.path.display(), result.line_number)
    };
    app.status_message = Some((
        format!("Result {}/{}: {}", idx, total, location),
        std::time::Instant::now(),
    ));
}

/// React to a single path changing on disk.
///
/// Every writer that is not holding a write gate lands here: the in-process API
/// providers (which *also* report their whole turn's file set through
/// `Event::ToolAgentEditsPending`), Claude/Codex/Cursor, `dsh:`, `git`, and any
/// other editor. The reaction is deliberately identical for all of them and is
/// defined in [`super::agent_writes`] — an open, clean buffer is reloaded so the
/// editor converges on disk, and an open buffer with unsaved edits is left
/// alone and reported on the status line. Nothing here writes to disk.
pub(super) fn handle_file_changed(app: &mut App, path: &Path) {
    app.pictures.forget(path);
    reread_pdfs(app, |open| Buffer::paths_refer_to_same_file(open, path));
    super::agent_writes::reconcile_agent_writes(
        app,
        std::iter::once(path),
        super::agent_writes::WriteOrigin::Unattributed,
    );
}

/// Open a read-only diff view of `path` as a regular editor tab. The buffer
/// holds the unified diff (each line tagged context/added/removed) and is
/// rendered with green/red row tints; syntax highlighting is preserved. If
/// a diff-view tab for the same path is already open, it is reused (and
/// recomputed against the latest contents). A separate writable buffer for
/// the same path can coexist as another tab.
pub(super) fn open_diff_view(app: &mut App, path: &Path, original: String, current: String) {
    show_diff_tab(app, path, Buffer::open_diff_view(path, original, current));
}

fn show_diff_tab(app: &mut App, path: &Path, opened: anyhow::Result<Buffer>) {
    // An existing diff-view tab for the same path is rebuilt in place rather
    // than reused as it stands: one path can be diffed against several pairs of
    // revisions (another git ref, another history turn), and a tab left holding
    // the first pair would show the wrong diff for every later request.
    let existing = app
        .buffers
        .iter()
        .position(|b| b.diff_view.is_some() && b.path.as_deref() == Some(path));

    match opened {
        Ok(mut buf) => {
            configure_diff_buffer(app, &mut buf);
            match existing {
                Some(i) => {
                    // Same file, new revision: keep where the reader was, so
                    // flipping through one file's turns does not jump the view.
                    buf.scroll = app.buffers[i].scroll.clone();
                    buf.cursor = app.buffers[i].cursor.clone();
                    app.buffers[i] = buf;
                    app.active_buffer = i;
                }
                None => {
                    app.buffers.push(buf);
                    app.active_buffer = app.buffers.len() - 1;
                }
            }
        }
        Err(e) => {
            tracing::error!("Failed to open diff view for {}: {}", path.display(), e);
        }
    }
}

/// Apply the workspace-derived settings a diff-view tab takes from the
/// workspace rather than from the file, and cache its language's highlight
/// config. Shared by the insert and the in-place-rebuild paths.
fn configure_diff_buffer(app: &mut App, buf: &mut Buffer) {
    use gaviero_core::workspace::settings;

    let lang = buf.lang_name.as_deref();
    let tab_size = if let Some(lang) = lang {
        app.workspace
            .resolve_language_setting(settings::TAB_SIZE, lang, None)
    } else {
        app.workspace.resolve_setting(settings::TAB_SIZE, None)
    };
    buf.tab_width = tab_size.as_u64().unwrap_or(4) as u8;
    let word_wrap = app.workspace.resolve_setting(settings::WORD_WRAP, None);
    buf.word_wrap = word_wrap.as_bool().unwrap_or(false);

    if let (Some(lang_name), Some(language)) = (&buf.lang_name, &buf.language)
        && !app.highlight_configs.contains_key(lang_name)
        && let Ok(config) = load_highlight_config(language.clone(), lang_name)
    {
        app.highlight_configs.insert(lang_name.clone(), config);
    }
}

/// Why a recorded change can have no text to diff, in one line.
pub(super) const NO_TEXT: &str = "binary, over 8 MiB, or reclaimed (the turn store keeps the last 5 \
                                  reviewed turns) — nothing left to diff";

/// Open one file captured by a turn in the shared read-only diff tab.
///
/// The turn review and the history panel both start from a
/// [`gaviero_core::turn_capture::FileChange`] — one from the live pending
/// review, one rebuilt from a history record — and both want the same viewer.
/// Reading the two sides back out of the turn store is the only work either
/// caller adds, so it lives here instead of in both of them, and both go
/// through [`gaviero_core::turn_capture::file_texts`], so "binary", "over the
/// blob cap" and "reclaimed" mean one thing everywhere.
///
/// The workspace's copy of the file is never substituted for a side the store
/// has lost: content that is gone is reported, not approximated from what is
/// on disk now.
///
/// In a file that others changed during the turn, too, each changed line says
/// who changed it.
pub(super) fn open_change_diff(
    app: &mut App,
    change: &gaviero_core::turn_capture::FileChange,
) -> Result<(), &'static str> {
    if let Some(rows) = gaviero_core::turn_capture::labelled_rows(&app.turn_capture, change) {
        show_diff_tab(app, &change.path, Buffer::open_labelled_diff(&change.path, rows, false));
    } else {
        let Some((before, after)) =
            gaviero_core::turn_capture::file_texts(&app.turn_capture, change)
        else {
            return Err(NO_TEXT);
        };
        open_diff_view(app, &change.path, before, after);
    }
    app.focus = Focus::Editor;
    Ok(())
}

/// The active tab is a diff that says who changed each line.
pub(super) fn active_labelled_diff(app: &App) -> bool {
    app.buffers
        .get(app.active_buffer)
        .and_then(|buf| buf.diff_view.as_ref())
        .is_some_and(|dv| dv.labelled.is_some())
}

/// `m` in a labelled diff: only this agent's changes, or everybody's again.
/// What the user is reading stays at the top.
fn switch_own_only(app: &mut App) {
    let top = visible_top_source_line(app);
    let Some(buf) = app.buffers.get_mut(app.active_buffer) else {
        return;
    };
    let labelled = buf.diff_view.as_ref().and_then(|dv| dv.labelled.as_ref());
    let top = top.zip(labelled).map(|(line, labelled)| labelled.line_when_switched(line));
    let Some(own_only) = buf.switch_own_only() else {
        return;
    };
    match (top, buf.preview_mode) {
        (Some(line), MarkdownPreviewMode::PreviewOnly) => buf.preview_top_request = Some(line),
        (Some(line), _) => buf.request_top_line(line, false),
        (None, _) => {}
    }
    app.preview_synced_top = None;
    let msg = if own_only {
        "only this agent's changes · m: all changes"
    } else {
        "all changes · m: only this agent's changes"
    };
    app.status_message = Some((msg.to_string(), std::time::Instant::now()));
}

/// Alt+P: move the active markdown buffer to the next preview layout, keeping
/// the file line the user is reading at the top of the pane that shows it next.
///
/// Every layout changes pane widths, so wrapped rows move: the line is only
/// recorded here, and the next render resolves it against the new geometry.
/// Off → split anchors the source pane (the preview follows it); split →
/// preview-only anchors the preview; preview-only → off anchors the source and
/// moves a cursor left off screen into view, so the next keystroke does not
/// jump back to wherever it was before the preview.
pub(super) fn cycle_preview_mode(app: &mut App) {
    let line = visible_top_source_line(app);
    let next = app.preview_mode().cycle();
    app.set_preview_mode(next);
    app.set_preview_scroll(0);
    // Force a re-sync: the editor top may be unchanged, and the preview must
    // not stay pinned at 0 behind a scrolled source.
    app.preview_synced_top = None;
    if !next.is_active() {
        clear_preview_link_hover(app);
    }
    let (Some(line), Some(buf)) = (line, app.buffers.get_mut(app.active_buffer)) else {
        return;
    };
    match next {
        MarkdownPreviewMode::Split => buf.request_top_line(line, false),
        MarkdownPreviewMode::PreviewOnly => buf.preview_top_request = Some(line),
        MarkdownPreviewMode::Off => buf.request_top_line(line, true),
    }
}

/// File line at the top of what the active buffer shows now: the rendered
/// preview when one is on screen (its scroll can differ from the source's),
/// else the source pane. `None` before anything was drawn.
fn visible_top_source_line(app: &App) -> Option<usize> {
    let buf = app.buffers.get(app.active_buffer)?;
    if let Some(preview) = app.layout.preview_area
        && buf.preview_mode.is_active()
    {
        let inner = super::render::markdown_preview_inner(preview, buf.preview_mode);
        let layout = super::render::buffer_preview(
            buf,
            &buf.preview_folds,
            super::render::preview_content_width(inner),
            app.theme.default_style(),
            &app.pictures,
        );
        return Some(super::render::source_line_at_preview_row(
            &layout.source_map,
            buf.preview_scroll,
        ));
    }
    if app.layout.editor_area.is_empty() {
        return None;
    }
    super::render::editor_top_source_line(buf, app.layout.editor_area)
}

/// Re-point the preview's *derived* state at the buffer that just became
/// active.
///
/// The mode and scroll offset travel with the buffer, so a tab switch neither
/// reads nor writes them — the incoming buffer keeps whatever layout it was
/// last left in. Only the render-scoped state (sync anchor, link hit-boxes)
/// belongs to the outgoing buffer and has to go; the next preview render
/// rebuilds it.
pub(super) fn sync_preview_mode_for_active_buffer(app: &mut App) {
    if !current_buffer_has_preview(app) && app.preview_mode() != MarkdownPreviewMode::Off {
        // A buffer that stopped being markdown (rename, language change) must
        // not keep a preview layout no renderer will honour.
        app.set_preview_mode(MarkdownPreviewMode::Off);
        app.set_preview_scroll(0);
    }
    app.preview_synced_top = None;
    app.preview_selection = None;
    clear_preview_link_hover(app);
}

pub(super) fn open_file(app: &mut App, path: &Path) {
    try_open_file(app, path);
}

/// Open `path` in a tab (or switch to the tab already showing it). Returns
/// false when the editor cannot open it — not UTF-8 text, or unreadable —
/// after logging why and putting it on the status bar.
pub(super) fn try_open_file(app: &mut App, path: &Path) -> bool {
    let path = Buffer::resolve_editor_path(path);
    for (i, buf) in app.buffers.iter().enumerate() {
        if buf
            .path
            .as_deref()
            .is_some_and(|existing| Buffer::paths_refer_to_same_file(existing, &path))
        {
            app.active_buffer = i;
            sync_preview_mode_for_active_buffer(app);
            return true;
        }
    }

    if let Some(document) = document_kind(app, &path) {
        if matches!(document, crate::editor::buffer::Document::Pdf { .. }) {
            app.pictures.want_pdf(&path);
        }
        app.buffers.push(Buffer::open_document(&path, document));
        app.active_buffer = app.buffers.len() - 1;
        sync_preview_mode_for_active_buffer(app);
        return true;
    }

    match Buffer::open(&path) {
        Ok(mut buf) => {
            use gaviero_core::workspace::settings;
            let lang = buf.lang_name.as_deref();
            let tab_size = if let Some(lang) = lang {
                app.workspace
                    .resolve_language_setting(settings::TAB_SIZE, lang, None)
            } else {
                app.workspace.resolve_setting(settings::TAB_SIZE, None)
            };
            let insert_spaces = if let Some(lang) = lang {
                app.workspace
                    .resolve_language_setting(settings::INSERT_SPACES, lang, None)
            } else {
                app.workspace.resolve_setting(settings::INSERT_SPACES, None)
            };
            let tw = tab_size.as_u64().unwrap_or(4) as u8;
            buf.tab_width = tw;
            buf.indent_unit = if insert_spaces.as_bool().unwrap_or(true) {
                " ".repeat(tw as usize)
            } else {
                "\t".to_string()
            };
            let word_wrap = app.workspace.resolve_setting(settings::WORD_WRAP, None);
            buf.word_wrap = word_wrap.as_bool().unwrap_or(false);

            if let (Some(lang_name), Some(language)) = (&buf.lang_name, &buf.language) {
                if !app.highlight_configs.contains_key(lang_name) {
                    match load_highlight_config(language.clone(), lang_name) {
                        Ok(config) => {
                            tracing::info!("Loaded highlight config for {}", lang_name);
                            app.highlight_configs.insert(lang_name.clone(), config);
                        }
                        Err(e) => {
                            tracing::warn!("Failed to load highlights for {}: {}", lang_name, e);
                        }
                    }
                }
                buf.indent_query = app.indent_query_cache.get_or_load(lang_name, language);
            }
            let git_unmerged = super::side_panel::git_repo_for_path(&app.git_repos, &path)
                .and_then(|(entry, rel)| entry.repo.is_path_unmerged(&rel).ok())
                .unwrap_or(false);
            buf.refresh_conflict_metadata(git_unmerged);

            app.buffers.push(buf);
            app.active_buffer = app.buffers.len() - 1;
            super::settings_overlay::tag_buffer(app, app.active_buffer);
            sync_preview_mode_for_active_buffer(app);
            true
        }
        Err(e) => {
            tracing::error!("Failed to open file {}: {:#}", path.display(), e);
            app.status_message = Some((
                format!("Cannot open {} as text", display_name(&path)),
                std::time::Instant::now(),
            ));
            false
        }
    }
}

/// How `path` opens when it is shown as pictures, `None` when it opens as
/// text: pictures are off, or it is no such file.
fn document_kind(app: &App, path: &Path) -> Option<crate::editor::buffer::Document> {
    use crate::editor::buffer::Document;
    use crate::pictures::{image_file, pdf};
    let kind = if image_file::is_image(path) {
        Document::Image
    } else if pdf::is_pdf(path) {
        Document::Pdf { pages: None }
    } else {
        return None;
    };
    (app.pictures.on() && path.is_file()).then_some(kind)
}

/// The pages of the PDF at `path` have been read. An error does not replace
/// pages already there: LaTeX may be half-way through writing the file.
pub(super) fn take_pdf_pages(app: &mut App, path: &Path, read: Result<Vec<(f32, f32)>, String>) {
    use crate::editor::buffer::Document;
    app.pictures.pdf_read(path);
    for buf in app.buffers.iter_mut().filter(|b| b.path.as_deref() == Some(path)) {
        if let Some(Document::Pdf { pages }) = &mut buf.document
            && (read.is_ok() || !matches!(pages, Some(Ok(_))))
        {
            *pages = Some(read.clone());
        }
    }
}

/// Read the pages of the PDF tabs again whose path `changed` picks.
pub(super) fn reread_pdfs(app: &App, changed: impl Fn(&Path) -> bool) {
    use crate::editor::buffer::Document;
    for buf in &app.buffers {
        if let (Some(Document::Pdf { .. }), Some(path)) = (&buf.document, &buf.path)
            && changed(path)
        {
            app.pictures.want_pdf(path);
        }
    }
}

fn display_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Two clicks on the same explorer entry within this window are a double-click.
const DOUBLE_CLICK_WINDOW: std::time::Duration = std::time::Duration::from_millis(400);

/// A left click on an explorer file. A double-click on a file the editor
/// cannot open shows it selected in the OS file manager, where the user can
/// open it with an external app.
fn click_tree_file(app: &mut App, path: std::path::PathBuf) {
    let now = std::time::Instant::now();
    let is_double_click = app
        .last_tree_click
        .as_ref()
        .is_some_and(|(p, t)| *p == path && now.duration_since(*t) < DOUBLE_CLICK_WINDOW);
    app.last_tree_click = if is_double_click {
        None
    } else {
        Some((path.clone(), now))
    };

    if try_open_file(app, &path) {
        return;
    }
    let name = display_name(&path);
    let msg = if !is_double_click {
        format!("Cannot open {name} as text — double-click to show it in the file manager")
    } else {
        match crate::platform::reveal_in_file_manager(&path) {
            Ok(()) => format!("Showing {name} in the file manager"),
            Err(e) => {
                tracing::warn!("reveal {} in file manager failed: {e}", path.display());
                format!("Could not open the file manager: {e}")
            }
        }
    };
    app.status_message = Some((msg, now));
}

pub(super) fn cycle_tab(app: &mut App, delta: i32) {
    if app.buffers.is_empty() {
        return;
    }
    let len = app.buffers.len() as i32;
    app.active_buffer = ((app.active_buffer as i32 + delta).rem_euclid(len)) as usize;
    sync_preview_mode_for_active_buffer(app);
}

pub(super) fn close_tab(app: &mut App) {
    if app.buffers.is_empty() {
        return;
    }
    app.buffers.remove(app.active_buffer);
    if app.active_buffer >= app.buffers.len() && !app.buffers.is_empty() {
        app.active_buffer = app.buffers.len() - 1;
    }
    // `preview_synced_top` holds a buffer index that now points at a different
    // (or no) buffer.
    sync_preview_mode_for_active_buffer(app);
}

pub(super) fn spawn_active_terminal(app: &mut App) {
    if app.terminal_manager.is_empty() {
        let root = app
            .workspace
            .roots()
            .first()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        app.terminal_manager.create_tab_lazy(&root);
    }
    let rows = app
        .layout
        .terminal_area
        .map(|a| a.height.saturating_sub(2))
        .unwrap_or(24)
        .max(2);
    // Less the history scrollbar's column, as `render_terminal` sizes it.
    let cols = app
        .layout
        .terminal_area
        .map(|a| a.width.saturating_sub(crate::panels::terminal::SCROLLBAR_COLS))
        .unwrap_or(80)
        .max(10);
    app.terminal_manager.handle_resize(rows, cols);
    if let Err(e) = app.terminal_manager.ensure_active_spawned() {
        app.status_message = Some((format!("Terminal: {}", e), std::time::Instant::now()));
    }
}

pub(super) fn save_current_buffer(app: &mut App) {
    let saved = app
        .buffers
        .get(app.active_buffer)
        .and_then(|b| b.path.clone());
    if let Some(path) = &saved {
        super::turn_review::host_write_begins(app, path);
    }
    let mut syntax_warning = None;
    if let Some(buf) = app.buffers.get_mut(app.active_buffer) {
        if let Err(e) = buf.save() {
            tracing::error!("Save failed: {}", e);
            app.status_message = Some((format!("Save failed: {e}"), std::time::Instant::now()));
            return;
        }
        buf.refresh_conflict_metadata(buf.git_unmerged);

        // The save already succeeded, so the popup is a warning, not a gate:
        // the user's content is on disk and these are the grammar's complaints
        // about it. `syntax_errors` returns `None` for languages without a
        // grammar (Markdown, unknown files), which is why this does not fire
        // for every file.
        if let Some(path) = buf.path.clone() {
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
            if !ext.is_empty() {
                let content = buf.text.to_string();
                if let Some(errors) = gaviero_core::tree_sitter::syntax_errors(&content, ext)
                    && !errors.is_empty()
                {
                    syntax_warning = Some(SyntaxErrorDialog { path, errors });
                }
            }
        }
    }
    if let Some(dialog) = syntax_warning {
        app.syntax_error_dialog = Some(dialog);
    }
    if let Some(path) = saved {
        super::turn_review::note_host_write(app, &path);
        super::settings_overlay::after_save(app, &path);
        stage_file_if_conflict_resolved(app, &path);
        app.status_message = Some((
            format!("Saved {}", path.display()),
            std::time::Instant::now(),
        ));
    }
    app.refresh_git_changes();
}

fn stage_file_if_conflict_resolved(app: &mut App, path: &std::path::Path) {
    let Some((entry, rel)) = super::side_panel::git_repo_for_path(&app.git_repos, path) else {
        return;
    };
    let rel = rel.as_str();
    let repo = &entry.repo;
    let Ok(true) = repo.is_path_unmerged(rel) else {
        return;
    };
    let Ok(content) = std::fs::read_to_string(path) else {
        return;
    };
    if gaviero_core::git_conflict::file_has_conflict_markers(&content) {
        return;
    }
    if repo.stage_file(rel).is_ok() {
        app.status_message = Some((
            format!("Staged resolved {} — run git commit to finish merge", rel),
            std::time::Instant::now(),
        ));
        if let Some(buf) = app.buffers.get_mut(app.active_buffer) {
            buf.git_unmerged = false;
        }
    }
}

/// What Alt+P previews for the active buffer, `None` when it has no preview.
pub(super) fn current_preview_format(app: &App) -> Option<crate::editor::markdown::PreviewFormat> {
    app.buffers.get(app.active_buffer)?.preview_format()
}

/// Whether the active buffer has an Alt+P preview (markdown or LaTeX), or is
/// a document tab, which is nothing but a preview.
pub(super) fn current_buffer_has_preview(app: &App) -> bool {
    current_preview_format(app).is_some()
}

/// Open the active document tab's file in the program the desktop has for it.
fn open_document_elsewhere(app: &mut App) {
    let Some(path) = app.buffers.get(app.active_buffer).and_then(|buf| buf.path.clone()) else {
        return;
    };
    let message = match crate::platform::open_document(&path) {
        Ok(()) => format!("Opened {}", display_name(&path)),
        Err(e) => format!("Failed to open {}: {e}", display_name(&path)),
    };
    app.status_message = Some((message, std::time::Instant::now()));
}

/// What the active tab shows as pictures, if it is a document tab.
pub(super) fn active_document(app: &App) -> Option<&crate::editor::buffer::Document> {
    app.buffers.get(app.active_buffer)?.document.as_ref()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_preview_match_steps_and_wraps() {
        use crate::panels::chat_markdown::PreviewMatch;
        let m = |line, start| PreviewMatch { line, start, end: start + 1 };
        let matches = [m(2, 0), m(2, 5), m(10, 3), m(40, 0)];
        let pick = |cur, top, step| pick_preview_match(&matches, cur, top, step);

        // A fresh query starts at the first match on or below the view's top.
        assert_eq!(pick(None, 5, PreviewFindStep::Refresh), Some((10, 3)));
        assert_eq!(pick(None, 50, PreviewFindStep::Refresh), Some((2, 0)));
        // A longer query stays on the current match while it still matches.
        assert_eq!(pick(Some((2, 5)), 0, PreviewFindStep::Refresh), Some((2, 5)));
        assert_eq!(pick(Some((2, 6)), 0, PreviewFindStep::Refresh), Some((10, 3)));
        // Next / previous step within a line too, and wrap at the ends.
        assert_eq!(pick(Some((2, 0)), 0, PreviewFindStep::Next), Some((2, 5)));
        assert_eq!(pick(Some((40, 0)), 0, PreviewFindStep::Next), Some((2, 0)));
        assert_eq!(pick(Some((2, 5)), 0, PreviewFindStep::Prev), Some((2, 0)));
        assert_eq!(pick(Some((2, 0)), 0, PreviewFindStep::Prev), Some((40, 0)));
        assert_eq!(pick(None, 20, PreviewFindStep::Prev), Some((10, 3)));
        assert_eq!(pick_preview_match(&[], None, 0, PreviewFindStep::Next), None);
    }

    fn all_visible() -> PanelVisibility {
        PanelVisibility {
            file_tree: true,
            editor: true,
            side_panel: true,
            terminal: true,
        }
    }

    /// An `App` over a throwaway workspace. Mirrors `app::session`'s helper.
    fn agent_edit_app(dir: &std::path::Path) -> App {
        std::fs::create_dir_all(dir.join(".gaviero")).unwrap();
        std::fs::write(dir.join(".gaviero/settings.json"), "{}").unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        App::new(Workspace::single_folder(dir.to_path_buf()), tx)
    }

    /// `App::new` reads session state from the OS data dir, keyed by a hash of
    /// the workspace path, so the directory has to go or the run litters it.
    fn cleanup_session(dir: &std::path::Path) {
        if let Some(state_dir) = session_state::state_dir_for(dir) {
            let _ = std::fs::remove_dir_all(state_dir);
        }
    }

    /// Drive the reconciliation the controller runs when a turn reports its
    /// writes. `AgentTurn` is what makes the post-open grace window inapplicable.
    fn agent_wrote(app: &mut App, paths: &[&Path]) {
        super::super::agent_writes::reconcile_agent_writes(
            app,
            paths.iter().copied(),
            super::super::agent_writes::WriteOrigin::AgentTurn { source: "agent" },
        );
    }

    fn status_text(app: &App) -> String {
        app.status_message
            .as_ref()
            .map(|(m, _)| m.clone())
            .unwrap_or_default()
    }

    /// A preview link `../../docs/x.tex#L4` opens the file relative to the
    /// markdown buffer with the cursor on line 4 (0-based 3), also when the
    /// file is already open in a tab; a range opens at its start.
    #[test]
    fn preview_link_with_line_fragment_opens_at_that_line() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = agent_edit_app(dir.path());
        let notes = dir.path().join("notes/sub/a.md");
        std::fs::create_dir_all(notes.parent().unwrap()).unwrap();
        std::fs::write(&notes, "[x:4](../../docs/x.tex#L4)\n").unwrap();
        let tex = dir.path().join("docs/x.tex");
        std::fs::create_dir_all(tex.parent().unwrap()).unwrap();
        std::fs::write(&tex, "one\ntwo\nthree\nfour\nfive\nsix\n").unwrap();

        let open_notes = |app: &mut App| {
            app.open_file(&notes);
            let path = app.buffers[app.active_buffer].path.clone();
            assert!(path.is_some_and(|p| p.ends_with("notes/sub/a.md")));
        };
        let cursor_in_tex = |app: &App| {
            let buf = &app.buffers[app.active_buffer];
            assert!(
                buf.path.as_deref().is_some_and(|p| p.ends_with("docs/x.tex")),
                "{:?}",
                buf.path
            );
            buf.cursor.line
        };

        // The preview resolves against the open file's folder.
        let base = notes.parent();
        open_notes(&mut app);
        follow_local_link(&mut app, Path::new("../../docs/x.tex"), Some("L4"), base);
        assert_eq!(cursor_in_tex(&app), 3);

        open_notes(&mut app);
        follow_local_link(&mut app, Path::new("../../docs/x.tex"), Some("L2-L5"), base);
        assert_eq!(cursor_in_tex(&app), 1);

        cleanup_session(dir.path());
    }

    /// A first click on a file the editor cannot read as text opens no tab and
    /// says how to reach it; the click is remembered for the double-click.
    /// (The second click is not driven here: it would launch the real file
    /// manager.)
    #[test]
    fn explorer_click_on_a_binary_file_hints_at_the_file_manager() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = agent_edit_app(dir.path());
        let png = dir.path().join("logo.png");
        std::fs::write(&png, [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0xff]).unwrap();
        let text = dir.path().join("notes.txt");
        std::fs::write(&text, "hello").unwrap();
        let tabs = app.buffers.len();

        click_tree_file(&mut app, png.clone());
        assert_eq!(app.buffers.len(), tabs, "a binary file must not open a tab");
        assert!(status_text(&app).contains("double-click"), "{}", status_text(&app));
        assert_eq!(app.last_tree_click.as_ref().map(|(p, _)| p), Some(&png));

        click_tree_file(&mut app, text.clone());
        assert_eq!(app.buffers.len(), tabs + 1, "a text file opens on one click");
        assert_eq!(app.last_tree_click.as_ref().map(|(p, _)| p), Some(&text));
        cleanup_session(dir.path());
    }

    #[test]
    fn wheel_on_chat_moves_an_open_completion_list() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = agent_edit_app(dir.path());
        app.side_panel = SidePanelMode::AgentChat;
        app.chat_state.autocomplete.open(
            crate::widgets::prompt_input::AutocompleteMode::FileRef,
            0,
            "",
        );
        app.chat_state.autocomplete.matches = (0..20).map(|i| format!("f{i}")).collect();
        app.chat_state.scroll_offset = 10;

        scroll_side_panel(&mut app, false, 0, 0);
        assert_eq!(app.chat_state.autocomplete.selected, theme::MOUSE_SCROLL_DELTA);
        scroll_side_panel(&mut app, true, 0, 0);
        assert_eq!(app.chat_state.autocomplete.selected, 0);
        assert_eq!(app.chat_state.scroll_offset, 10, "the transcript stays put");

        app.chat_state.autocomplete.reset();
        scroll_side_panel(&mut app, true, 0, 0);
        assert_eq!(app.chat_state.scroll_offset, 10 - theme::MOUSE_SCROLL_DELTA);

        cleanup_session(dir.path());
    }

    #[test]
    fn agent_write_to_a_closed_file_does_not_steal_the_editor() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("closed.txt");
        std::fs::write(&target, "new\n").unwrap();

        let mut app = agent_edit_app(dir.path());
        app.focus = Focus::SidePanel;

        agent_wrote(&mut app, &[&target]);

        assert!(
            app.diff_review.is_none(),
            "a file the user never opened must not take over the editor"
        );
        assert_eq!(
            app.focus,
            Focus::SidePanel,
            "focus must not be yanked to the editor"
        );
        assert!(
            status_text(&app).contains("none open"),
            "the write is still reported, just not as a pop-up: {}",
            status_text(&app)
        );

        cleanup_session(dir.path());
    }

    #[test]
    fn agent_write_to_an_open_clean_buffer_is_applied_without_review() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("open.txt");
        std::fs::write(&target, "old\n").unwrap();

        let mut app = agent_edit_app(dir.path());
        open_file(&mut app, &target);
        assert_eq!(app.buffers.len(), 1);

        // The agent's write lands on disk, then the turn completes.
        std::fs::write(&target, "new\n").unwrap();
        agent_wrote(&mut app, &[&target]);

        assert!(
            app.diff_review.is_none(),
            "an agent write is applied, never offered as a review"
        );
        assert_eq!(
            app.buffers[0].text.to_string(),
            "new\n",
            "an open, clean buffer converges on the agent's content"
        );
        assert!(!app.buffers[0].modified, "the synced buffer is not dirty");

        cleanup_session(dir.path());
    }

    /// Any change to a file open in a clean buffer reloads it at once — also
    /// right after the buffer was opened, and also when the file was replaced
    /// (an atomic save's rename, a delete + create) rather than written in place.
    #[test]
    fn a_clean_buffer_follows_every_change_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("open.txt");
        std::fs::write(&target, "old\n").unwrap();

        let mut app = agent_edit_app(dir.path());
        open_file(&mut app, &target);

        std::fs::write(&target, "new\n").unwrap();
        handle_file_changed(&mut app, &target);
        assert_eq!(app.buffers[0].text.to_string(), "new\n", "written in place");

        let tmp = dir.path().join("open.txt.tmp");
        std::fs::write(&tmp, "newer\n").unwrap();
        std::fs::rename(&tmp, &target).unwrap();
        super::super::controller::handle_event(
            &mut app,
            crate::event::Event::FileTreeChanged(vec![tmp, target.clone()]),
        );
        assert_eq!(app.buffers[0].text.to_string(), "newer\n", "replaced");
        assert!(!app.buffers[0].modified);
        assert!(app.disk_conflict.is_none());

        cleanup_session(dir.path());
    }

    /// A buffer holding unsaved edits to `rel`, whose file then changes on
    /// disk to "disk\n" and is reported by the watcher.
    fn edited_then_changed_on_disk(app: &mut App, dir: &Path, rel: &str) -> std::path::PathBuf {
        let target = dir.join(rel);
        std::fs::write(&target, "base\n").unwrap();
        open_file(app, &target);
        let idx = app.active_buffer;
        app.buffers[idx].text = ropey::Rope::from_str("mine\n");
        app.buffers[idx].modified = true;
        std::fs::write(&target, "disk\n").unwrap();
        handle_file_changed(app, &target);
        target
    }

    /// Let the DISK CONFLICT dialog take keys, as if [`SETTLE`] had passed.
    fn settle_conflict(app: &mut App) {
        let dialog = app.disk_conflict.as_mut().expect("the dialog is open");
        if let Some(past) = std::time::Instant::now()
            .checked_sub(super::super::agent_writes::SETTLE * 2)
        {
            dialog.opened_at = past;
        }
    }

    fn key(app: &mut App, c: char) {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mods = if c.is_ascii_uppercase() {
            KeyModifiers::SHIFT
        } else {
            KeyModifiers::NONE
        };
        super::super::controller::handle_event(
            app,
            crate::event::Event::Key(KeyEvent::new(KeyCode::Char(c), mods)),
        );
    }

    fn buffer_of<'a>(app: &'a App, path: &Path) -> &'a Buffer {
        app.buffers
            .iter()
            .find(|b| b.path.as_deref() == Some(Buffer::resolve_editor_path(path).as_path()))
            .expect("open")
    }

    /// The question appears unasked, often mid-typing: until it settles no key
    /// answers it — and none reaches the buffer either.
    #[test]
    fn the_disk_conflict_dialog_ignores_keys_until_it_settles() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = agent_edit_app(dir.path());
        app.focus = Focus::Editor;
        let target = edited_then_changed_on_disk(&mut app, dir.path(), "a.txt");
        assert!(app.disk_conflict.is_some(), "unsaved edits: the user is asked");
        let screen = render_app(&mut app);
        let text: String = (0..screen.area.height)
            .map(|y| {
                (0..screen.area.width)
                    .map(|x| screen[(x, y)].symbol().to_string())
                    .collect::<String>()
                    + "\n"
            })
            .collect();
        assert!(text.contains("Changed on disk: a.txt"), "{text}");
        assert!(text.contains("[d] Load the disk version"), "{text}");
        assert!(text.contains("[k / Esc] Keep your edits"), "{text}");

        key(&mut app, 'd');
        assert!(app.disk_conflict.is_some(), "too early to answer");
        assert_eq!(buffer_of(&app, &target).text.to_string(), "mine\n", "nor typed");

        settle_conflict(&mut app);
        key(&mut app, 'x');
        assert!(app.disk_conflict.is_some(), "only the dialog's keys answer it");
        key(&mut app, 'd');
        assert!(app.disk_conflict.is_none());
        let buf = buffer_of(&app, &target);
        assert_eq!(buf.text.to_string(), "disk\n", "the disk version is loaded");
        assert!(!buf.modified);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "disk\n");

        cleanup_session(dir.path());
    }

    /// Keeping the edits is asked once per disk version: the same bytes again
    /// ask nothing, a newer change asks again. Nothing is written.
    #[test]
    fn kept_edits_are_asked_about_again_only_for_a_newer_change() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = agent_edit_app(dir.path());
        let target = edited_then_changed_on_disk(&mut app, dir.path(), "a.txt");

        settle_conflict(&mut app);
        key(&mut app, 'k');
        assert!(app.disk_conflict.is_none());
        let buf = buffer_of(&app, &target);
        assert_eq!(buf.text.to_string(), "mine\n");
        assert!(buf.modified, "the edits are still unsaved");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "disk\n");

        handle_file_changed(&mut app, &target);
        assert!(app.disk_conflict.is_none(), "the same disk version asks nothing");

        std::fs::write(&target, "disk again\n").unwrap();
        handle_file_changed(&mut app, &target);
        assert!(app.disk_conflict.is_some(), "a newer change asks again");

        cleanup_session(dir.path());
    }

    /// Esc keeps the edits, `D` / `K` answer every file waiting, and a file
    /// whose disk goes back to the buffer's base drops out of the queue.
    #[test]
    fn the_disk_conflict_queue_answers_one_or_all() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = agent_edit_app(dir.path());
        let a = edited_then_changed_on_disk(&mut app, dir.path(), "a.txt");
        let b = edited_then_changed_on_disk(&mut app, dir.path(), "b.txt");
        let c = edited_then_changed_on_disk(&mut app, dir.path(), "c.txt");
        let d = edited_then_changed_on_disk(&mut app, dir.path(), "d.txt");
        assert_eq!(app.disk_conflict.as_ref().unwrap().paths.len(), 4);

        // b goes back to what its edits are based on: nothing left to ask.
        std::fs::write(&b, "base\n").unwrap();
        handle_file_changed(&mut app, &b);
        assert_eq!(app.disk_conflict.as_ref().unwrap().paths.len(), 3);

        settle_conflict(&mut app);
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        super::super::controller::handle_event(
            &mut app,
            crate::event::Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        );
        assert_eq!(buffer_of(&app, &a).text.to_string(), "mine\n", "Esc keeps");
        assert_eq!(app.disk_conflict.as_ref().unwrap().paths.len(), 2);

        // The next file is a new question: it settles again.
        key(&mut app, 'D');
        assert_eq!(app.disk_conflict.as_ref().unwrap().paths.len(), 2);
        settle_conflict(&mut app);
        key(&mut app, 'D');
        assert!(app.disk_conflict.is_none());
        assert_eq!(buffer_of(&app, &c).text.to_string(), "disk\n");
        assert_eq!(buffer_of(&app, &d).text.to_string(), "disk\n");
        assert_eq!(buffer_of(&app, &b).text.to_string(), "mine\n");

        cleanup_session(dir.path());
    }

    #[test]
    fn agent_write_to_a_modified_buffer_keeps_the_users_edits() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("dirty.txt");
        std::fs::write(&target, "old\n").unwrap();

        let mut app = agent_edit_app(dir.path());
        open_file(&mut app, &target);
        app.buffers[0].text = ropey::Rope::from_str("mine\n");
        app.buffers[0].modified = true;

        std::fs::write(&target, "new\n").unwrap();
        agent_wrote(&mut app, &[&target]);

        assert!(
            app.diff_review.is_none(),
            "reloading would discard unsaved edits, so no review is offered"
        );
        assert_eq!(
            app.buffers[0].text.to_string(),
            "mine\n",
            "unsaved edits survive an agent write"
        );
        assert!(
            app.disk_conflict.is_some(),
            "the user is asked which version the buffer keeps"
        );

        cleanup_session(dir.path());
    }

    #[test]
    fn agent_reconciliation_never_writes_to_disk() {
        // A turn is all-or-nothing in core (it reverts every edit itself when
        // the turn fails), so the UI must never partially undo one. This is the
        // invariant that replaced the old per-file revert.
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("dirty.txt");
        std::fs::write(&target, "old\n").unwrap();

        let mut app = agent_edit_app(dir.path());
        open_file(&mut app, &target);
        app.buffers[0].text = ropey::Rope::from_str("mine\n");
        app.buffers[0].modified = true;

        std::fs::write(&target, "agent\n").unwrap();
        agent_wrote(&mut app, &[&target]);

        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "agent\n",
            "the agent's write must survive reconciliation untouched"
        );

        cleanup_session(dir.path());
    }

    #[test]
    fn an_agent_turn_syncs_every_file_it_touched() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        std::fs::write(&a, "a0\n").unwrap();
        std::fs::write(&b, "b0\n").unwrap();

        let mut app = agent_edit_app(dir.path());
        open_file(&mut app, &a);
        open_file(&mut app, &b);

        std::fs::write(&a, "a1\n").unwrap();
        std::fs::write(&b, "b1\n").unwrap();
        agent_wrote(&mut app, &[&a, &b]);

        assert_eq!(app.buffers[0].text.to_string(), "a1\n");
        assert_eq!(app.buffers[1].text.to_string(), "b1\n");
        assert!(
            app.diff_review.is_none(),
            "the turn's set is applied as a whole"
        );

        cleanup_session(dir.path());
    }

    #[test]
    fn pasted_text_after_an_at_sign_completes_from_that_text() {
        // A bracketed paste (and a burst of fast typing on Windows, which the
        // coalescer turns into one) must seed the `@` popup with the text it
        // carries — not leave the list the lone `@` had already opened.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "").unwrap();
        std::fs::write(dir.path().join("README.md"), "").unwrap();
        let mut app = agent_edit_app(dir.path());
        app.focus = Focus::SidePanel;

        app.handle_paste("look at @");
        assert_eq!(app.chat_state.autocomplete.query, "");
        let unfiltered = app.chat_state.autocomplete.matches.clone();
        assert!(
            unfiltered.len() >= 2,
            "a lone @ lists the workspace from the top: {unfiltered:?}"
        );

        // Two pastes in the same tick: the split-chunk duplicate guard is not
        // what this test is about.
        app.last_text_paste = None;
        app.handle_paste("src/m");
        assert_eq!(app.chat_state.autocomplete.query, "src/m");
        assert_eq!(
            app.chat_state.autocomplete.matches,
            ["src/main.rs"],
            "the text after @ filters the list"
        );
        assert!(app.chat_state.autocomplete.is_open());

        cleanup_session(dir.path());
    }

    #[test]
    fn clipboard_never_replaces_an_uncorroborated_paste_payload() {
        // The reconstructed payload is the head of the clipboard: one gesture,
        // possibly split into chunks — use the clean copy.
        assert!(prefer_clipboard_paste(
            "cargo te",
            "cargo test -p gaviero-tui"
        ));
        assert!(prefer_clipboard_paste("a\nb", "a\r\nb\r\n"));
        // Empty payload: terminal signalled a paste it could not represent.
        assert!(prefer_clipboard_paste("", "clipboard text"));
        // Classic Windows split: coalescer stopped before `~600`.
        assert!(prefer_clipboard_paste(
            "  topology: ",
            "  topology: ~600 tok (ceiling 600)\n  outline: ~1200 tok"
        ));

        // Typing the coalescer mistook for a paste must never expand into the
        // clipboard, and neither must a paste that did not come from it
        // (drag-and-drop path, "paste as plain text" rewrites).
        assert!(!prefer_clipboard_paste("ab", "some unrelated clipboard"));
        assert!(!prefer_clipboard_paste("C:\\dropped\\file.rs", "unrelated"));
        assert!(!prefer_clipboard_paste("anything", ""));
    }

    #[test]
    fn clipboard_looks_tilde_truncated_detects_topology_cutoff() {
        let full = "  topology: ~600 tok (ceiling 600)\n  outline: ~1200 tok";
        assert!(clipboard_looks_tilde_truncated("  topology: ", full));
        assert!(clipboard_looks_tilde_truncated("path=", "path=~/foo"));
        assert!(!clipboard_looks_tilde_truncated(full, full));
        assert!(!clipboard_looks_tilde_truncated("  topology: ~600", full));
        assert!(!clipboard_looks_tilde_truncated("other", full));
        assert!(!clipboard_looks_tilde_truncated("", full));
    }

    #[test]
    fn wheel_follows_focus_for_every_visible_panel() {
        let v = all_visible();
        assert_eq!(
            wheel_target(Focus::FileTree, &v, None),
            WheelTarget::FileTree
        );
        assert_eq!(wheel_target(Focus::Editor, &v, None), WheelTarget::Editor);
        assert_eq!(
            wheel_target(Focus::SidePanel, &v, None),
            WheelTarget::SidePanel
        );
        assert_eq!(
            wheel_target(Focus::Terminal, &v, None),
            WheelTarget::Terminal
        );
    }

    #[test]
    fn chat_wheel_prefers_overflowing_prompt_unless_pointer_on_transcript() {
        // Pointer parked on the editor (common while typing): scroll the prompt.
        assert!(chat_wheel_prefers_input(false, true, false));
        // Pointer explicitly on the conversation: scroll the transcript.
        assert!(!chat_wheel_prefers_input(true, true, false));
        // Prompt fits / streaming: never steal the wheel from the transcript.
        assert!(!chat_wheel_prefers_input(false, false, false));
        assert!(!chat_wheel_prefers_input(false, true, true));
    }

    #[test]
    fn wheel_ignores_focus_on_hidden_panels() {
        // Focus can be stale after a panel toggle; a hidden panel must not
        // swallow the wheel — fall back to hover routing.
        let hidden_tree = PanelVisibility {
            file_tree: false,
            ..all_visible()
        };
        assert_eq!(
            wheel_target(Focus::FileTree, &hidden_tree, None),
            WheelTarget::Hover
        );
        let hidden_editor = PanelVisibility {
            editor: false,
            ..all_visible()
        };
        assert_eq!(
            wheel_target(Focus::Editor, &hidden_editor, None),
            WheelTarget::Hover
        );
        let hidden_side = PanelVisibility {
            side_panel: false,
            ..all_visible()
        };
        assert_eq!(
            wheel_target(Focus::SidePanel, &hidden_side, None),
            WheelTarget::Hover
        );
        let hidden_term = PanelVisibility {
            terminal: false,
            ..all_visible()
        };
        assert_eq!(
            wheel_target(Focus::Terminal, &hidden_term, None),
            WheelTarget::Hover
        );
    }

    // ── Agent chat links ─────────────────────────────────────────

    /// A workspace with a 30-line `src/lib.rs`, the chat shown, and `reply`
    /// as the agent's answer.
    fn chat_link_app(dir: &std::path::Path, reply: &str) -> App {
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let body: String = (1..=30).map(|n| format!("line {n}\n")).collect();
        std::fs::write(dir.join("src/lib.rs"), body).unwrap();
        let mut app = agent_edit_app(dir);
        app.clipboard = None;
        app.panel_visible.side_panel = true;
        app.side_panel = SidePanelMode::AgentChat;
        let conv_id = app.chat_state.active_conversation_id().to_string();
        app.chat_state.add_user_message("where is it?");
        app.chat_state.finalize_message_to(&conv_id, "assistant", reply);
        app
    }

    /// Screen cell of the first `needle` inside the chat transcript.
    fn chat_cell_of(app: &App, screen: &ratatui::buffer::Buffer, needle: &str) -> (u16, u16) {
        let area = app.chat_state.conv_area_cache.expect("chat on screen");
        for y in area.y..area.bottom() {
            let row: String = (area.x..area.right()).map(|x| screen[(x, y)].symbol()).collect();
            if let Some(byte) = row.find(needle) {
                return (area.x + row[..byte].chars().count() as u16, y);
            }
        }
        panic!("{needle:?} not in the chat transcript");
    }

    fn active_path(app: &App) -> Option<std::path::PathBuf> {
        app.buffers.get(app.active_buffer).and_then(|b| b.path.clone())
    }

    #[test]
    fn chat_link_click_opens_the_file_at_the_line() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = chat_link_app(dir.path(), "The bug is in `src/lib.rs:12`, see there.");
        let screen = render_app(&mut app);
        let (x, y) = chat_cell_of(&app, &screen, "src/lib.rs:12");

        handle_mouse(&mut app, left(MouseEventKind::Moved, x + 3, y));
        assert_eq!(app.chat_state.hovered_href.as_deref(), Some("src/lib.rs#L12"));
        let screen = render_app(&mut app);
        assert_eq!(screen[(x, y)].bg, theme::ACCENT, "hovered link is highlighted");

        handle_mouse(&mut app, left(MouseEventKind::Down(MouseButton::Left), x + 3, y));
        handle_mouse(&mut app, left(MouseEventKind::Up(MouseButton::Left), x + 3, y));

        let opened = active_path(&app).expect("a file is open");
        assert!(
            crate::editor::buffer::Buffer::paths_refer_to_same_file(
                &opened,
                &dir.path().join("src/lib.rs")
            ),
            "{opened:?}"
        );
        let buf = &app.buffers[app.active_buffer];
        assert_eq!(buf.cursor.line, 11, "line 12, 1-based");
        assert_eq!(app.focus, Focus::Editor);
        cleanup_session(dir.path());
    }

    #[test]
    fn chat_link_drag_selects_instead_of_opening() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = chat_link_app(dir.path(), "The bug is in `src/lib.rs:12`, see there.");
        let screen = render_app(&mut app);
        let (x, y) = chat_cell_of(&app, &screen, "src/lib.rs:12");
        let before = active_path(&app);

        handle_mouse(&mut app, left(MouseEventKind::Down(MouseButton::Left), x, y));
        handle_mouse(&mut app, left(MouseEventKind::Drag(MouseButton::Left), x + 10, y));
        handle_mouse(&mut app, left(MouseEventKind::Up(MouseButton::Left), x + 10, y));

        assert_eq!(active_path(&app), before, "a drag never follows the link");
        assert_eq!(app.internal_clipboard, "src/lib.rs");
        cleanup_session(dir.path());
    }

    #[test]
    fn chat_link_to_a_missing_file_only_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = chat_link_app(dir.path(), "Create src/gone.rs:3 next.");
        let screen = render_app(&mut app);
        let (x, y) = chat_cell_of(&app, &screen, "src/gone.rs");
        let before = active_path(&app);

        handle_mouse(&mut app, left(MouseEventKind::Down(MouseButton::Left), x, y));
        handle_mouse(&mut app, left(MouseEventKind::Up(MouseButton::Left), x, y));

        assert_eq!(active_path(&app), before);
        assert!(
            status_text(&app).starts_with("Link target not found"),
            "{}",
            status_text(&app)
        );
        cleanup_session(dir.path());
    }

    #[test]
    fn terminal_scrollbar_click_and_drag_move_the_history() {
        use crate::panels::terminal::history_rows;
        let dir = tempfile::tempdir().unwrap();
        let mut app = agent_edit_app(dir.path());
        let id = app.terminal_manager.create_tab_lazy(dir.path());
        app.panel_visible.terminal = true;
        // No shell: the test writes the screen itself.
        app.terminal_manager.active_instance_mut().unwrap().spawned = true;
        render_app(&mut app);
        let area = app.layout.terminal_area.expect("the terminal is shown");
        let history = {
            let inst = app.terminal_manager.active_instance_mut().unwrap();
            for i in 0..100 {
                inst.process_output(format!("line {i}\r\n").as_bytes());
            }
            history_rows(inst.screen_mut())
        };
        let screen = render_app(&mut app);
        let (rows, cols) = app.terminal_manager.active_instance().unwrap().screen().size();
        // A title row, then the screen, one column narrower than the pane:
        // the last column is the scrollbar's.
        assert_eq!((rows, cols), (area.height - 1, area.width - 1));
        assert_eq!(history, 101 - rows as usize, "100 lines and the prompt line");
        let bar_x = area.right() - 1;
        let bar: String = (area.y + 1..area.bottom()).map(|y| screen[(bar_x, y)].symbol()).collect();
        assert!(bar.ends_with('█') && bar.starts_with('│'), "live screen: thumb at the bottom, {bar:?}");
        let scrollback = |app: &App| app.terminal_manager.active_instance().unwrap().screen().scrollback();

        // The top of the track: the oldest history, and no text selection.
        handle_mouse(&mut app, left(MouseEventKind::Down(MouseButton::Left), bar_x, area.y + 1));
        assert_eq!(scrollback(&app), history);
        assert!(!app.terminal_selection.dragging);
        assert_eq!(app.focus, Focus::Terminal);

        // Dragging follows the pointer: the bottom row is the live screen,
        // above the track (over the title row) the top again.
        handle_mouse(&mut app, left(MouseEventKind::Drag(MouseButton::Left), bar_x, area.bottom() - 1));
        assert_eq!(scrollback(&app), 0);
        handle_mouse(&mut app, left(MouseEventKind::Drag(MouseButton::Left), bar_x, area.y + 5));
        let mid = scrollback(&app);
        assert!(mid > 0 && mid < history, "{mid} of {history}");
        handle_mouse(&mut app, left(MouseEventKind::Drag(MouseButton::Left), bar_x, area.y));
        assert_eq!(scrollback(&app), history);
        handle_mouse(&mut app, left(MouseEventKind::Up(MouseButton::Left), bar_x, area.y));
        assert!(app.scrollbar_dragging.is_none());

        // Left of the bar a press still selects text.
        handle_mouse(&mut app, left(MouseEventKind::Down(MouseButton::Left), bar_x - 1, area.y + 2));
        assert!(app.scrollbar_dragging.is_none());
        assert!(app.terminal_selection.dragging);
        assert_eq!(scrollback(&app), history, "a text click leaves the view alone");

        app.terminal_manager.close_tab(id);
        cleanup_session(dir.path());
    }

    /// Click the first `needle` in the chat transcript.
    fn click_in_chat(app: &mut App, needle: &str) {
        let screen = render_app(app);
        let (x, y) = chat_cell_of(app, &screen, needle);
        handle_mouse(app, left(MouseEventKind::Down(MouseButton::Left), x, y));
        handle_mouse(app, left(MouseEventKind::Up(MouseButton::Left), x, y));
    }

    /// [`chat_link_app`] whose workspace also holds `files`.
    fn chat_link_app_with(dir: &std::path::Path, files: &[&str], reply: &str) -> App {
        for rel in files {
            let path = dir.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "one\ntwo\nthree\nfour\n").unwrap();
        }
        chat_link_app(dir, reply)
    }

    fn opened(app: &App, dir: &std::path::Path, rel: &str) -> bool {
        active_path(app).is_some_and(|path| {
            crate::editor::buffer::Buffer::paths_refer_to_same_file(&path, &dir.join(rel))
        })
    }

    #[test]
    fn chat_link_finds_a_bare_name_and_a_partial_path() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = chat_link_app_with(
            dir.path(),
            &["crates/a/src/only.rs", "crates/a/src/mod.rs", "crates/b/src/mod.rs"],
            "Look at `only.rs:3` and at `b/src/mod.rs`.",
        );

        click_in_chat(&mut app, "only.rs");
        assert!(opened(&app, dir.path(), "crates/a/src/only.rs"), "{:?}", active_path(&app));
        assert_eq!(app.buffers[app.active_buffer].cursor.line, 2);
        assert_eq!(app.focus, Focus::Editor);

        click_in_chat(&mut app, "b/src/mod.rs");
        assert!(opened(&app, dir.path(), "crates/b/src/mod.rs"), "{:?}", active_path(&app));
        assert!(app.location_picker.is_none());
        cleanup_session(dir.path());
    }

    /// A path that exists as written is taken at its word, whatever else
    /// ends the same way.
    #[test]
    fn chat_link_with_an_existing_path_never_asks() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = chat_link_app_with(dir.path(), &["crates/a/src/lib.rs"], "In `src/lib.rs`.");
        click_in_chat(&mut app, "src/lib.rs");
        assert!(opened(&app, dir.path(), "src/lib.rs"), "{:?}", active_path(&app));
        assert!(app.location_picker.is_none());
        cleanup_session(dir.path());
    }

    /// The rows of the open location picker.
    fn picker_labels(app: &App) -> Vec<&str> {
        let picker = app.location_picker.as_ref().expect("a list to pick from");
        picker.items.iter().map(|item| item.label.as_str()).collect()
    }

    #[test]
    fn chat_link_to_a_shared_name_lists_every_file() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let dir = tempfile::tempdir().unwrap();
        let mut app = chat_link_app_with(
            dir.path(),
            &[
                "crates/a/src/mod.rs",
                "crates/b/src/mod.rs",
                "crates/c/src/mod.rs",
                "crates/b/src/x_mod.rs",
            ],
            "Done, see `mod.rs:2`.\n[Read crates/b/src/mod.rs]\n[Read crates/a/src/x_mod.rs]",
        );
        let before = active_path(&app);

        click_in_chat(&mut app, "mod.rs:2");
        assert_eq!(active_path(&app), before, "nothing opens before the choice");
        assert_eq!(
            picker_labels(&app),
            ["crates/b/src/mod.rs", "crates/a/src/mod.rs", "crates/c/src/mod.rs"],
            "the file the conversation names comes first"
        );

        for code in [KeyCode::Down, KeyCode::Down, KeyCode::Enter] {
            app.handle_event(crate::event::Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
        }
        assert!(opened(&app, dir.path(), "crates/c/src/mod.rs"), "{:?}", active_path(&app));
        assert_eq!(app.buffers[app.active_buffer].cursor.line, 1);
        assert_eq!(app.focus, Focus::Editor);
        cleanup_session(dir.path());
    }

    /// The agent wrote the path from a folder of its own: what is left of it
    /// after that folder finds the file.
    #[test]
    fn chat_link_from_another_folder_opens_the_closest_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = chat_link_app_with(
            dir.path(),
            &["crates/a/src/only.rs", "crates/a/src/mod.rs", "crates/b/src/mod.rs"],
            "See work/src/only.rs:3, ../work/b/src/mod.rs and /repo/src/mod.rs.",
        );

        click_in_chat(&mut app, "work/src/only.rs");
        assert!(opened(&app, dir.path(), "crates/a/src/only.rs"), "{:?}", active_path(&app));
        assert_eq!(app.buffers[app.active_buffer].cursor.line, 2);
        assert_eq!(status_text(&app), "No work/src/only.rs: opened crates/a/src/only.rs");

        // `b/src/mod.rs` fits better than `src/mod.rs`.
        click_in_chat(&mut app, "../work/b/src/mod.rs");
        assert!(opened(&app, dir.path(), "crates/b/src/mod.rs"), "{:?}", active_path(&app));

        click_in_chat(&mut app, "/repo/src/mod.rs");
        assert_eq!(picker_labels(&app), ["crates/a/src/mod.rs", "crates/b/src/mod.rs"]);
        let title = &app.location_picker.as_ref().unwrap().title;
        assert_eq!(title, "NO /repo/src/mod.rs — CLOSEST FILES");
        cleanup_session(dir.path());
    }

    /// What FIND does not list — hidden and gitignored folders — is still
    /// found, but never mixed with what it does list.
    #[test]
    fn chat_link_finds_files_in_hidden_and_ignored_folders() {
        let dir = tempfile::tempdir().unwrap();
        git2::Repository::init(dir.path()).unwrap();
        std::fs::write(dir.path().join(".gitignore"), "/out/\n").unwrap();
        let mut app = chat_link_app_with(
            dir.path(),
            &[
                ".notes/plans/a.md",
                "out/run/log.txt",
                "docs/both.md",
                "out/docs/both.md",
                "out/other/both.md",
            ],
            "Wrote plans/a.md, run/log.txt, other/both.md and docs/both.md; also both.md.",
        );

        click_in_chat(&mut app, "plans/a.md");
        assert!(opened(&app, dir.path(), ".notes/plans/a.md"), "{:?}", active_path(&app));
        click_in_chat(&mut app, "run/log.txt");
        assert!(opened(&app, dir.path(), "out/run/log.txt"), "{:?}", active_path(&app));
        click_in_chat(&mut app, "other/both.md");
        assert!(opened(&app, dir.path(), "out/other/both.md"), "{:?}", active_path(&app));
        click_in_chat(&mut app, "docs/both.md");
        assert!(opened(&app, dir.path(), "docs/both.md"), "{:?}", active_path(&app));
        click_in_chat(&mut app, "both.md.");
        assert!(app.location_picker.is_none(), "only one is listed");
        cleanup_session(dir.path());
    }

    /// The workspace is one folder of a repository, and the conversation was
    /// given one elsewhere.
    #[test]
    fn chat_link_finds_files_outside_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("repo/ws");
        git2::Repository::init(dir.path().join("repo")).unwrap();
        for file in ["repo/sibling/in_repo.rs", "added/deep/in_added.rs"] {
            let path = dir.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "one\n").unwrap();
        }
        let mut app = chat_link_app(&ws, "In sibling/in_repo.rs and in_added.rs.");
        let idx = app.chat_state.active_conv;
        app.chat_state.conversations[idx].session_read_folders.push(dir.path().join("added"));

        click_in_chat(&mut app, "sibling/in_repo.rs");
        assert!(opened(&app, dir.path(), "repo/sibling/in_repo.rs"), "{:?}", active_path(&app));
        click_in_chat(&mut app, "in_added.rs");
        assert!(opened(&app, dir.path(), "added/deep/in_added.rs"), "{:?}", active_path(&app));
        cleanup_session(&ws);
    }

    #[test]
    fn chat_link_with_the_line_in_a_markdown_link_opens_at_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = chat_link_app(dir.path(), "See [the bug](src/lib.rs:12) there.");
        click_in_chat(&mut app, "the bug");
        assert!(opened(&app, dir.path(), "src/lib.rs"), "{:?}", active_path(&app));
        assert_eq!(app.buffers[app.active_buffer].cursor.line, 11);
        cleanup_session(dir.path());
    }

    /// A bare `README.md` is the full name of the one at the top, so it opens
    /// that one — unless the conversation also names another.
    #[test]
    fn chat_link_to_a_name_at_the_top_asks_only_when_another_is_named() {
        let files = ["README.md", "crates/a/README.md", "crates/b/README.md"];
        let dir = tempfile::tempdir().unwrap();
        let mut app = chat_link_app_with(dir.path(), &files, "I changed README.md.");
        click_in_chat(&mut app, "README.md");
        assert!(opened(&app, dir.path(), "README.md"), "{:?}", active_path(&app));
        assert!(app.location_picker.is_none());
        cleanup_session(dir.path());

        let dir = tempfile::tempdir().unwrap();
        let mut app = chat_link_app_with(
            dir.path(),
            &files,
            "I changed README.md.\n[Edit crates/a/README.md]",
        );
        click_in_chat(&mut app, "README.md");
        assert_eq!(app.location_picker.as_ref().map(|p| p.items.len()), Some(3));
        cleanup_session(dir.path());
    }

    // ── Markdown preview text selection ──────────────────────────

    fn left(kind: MouseEventKind, column: u16, row: u16) -> crossterm::event::MouseEvent {
        crossterm::event::MouseEvent {
            kind,
            column,
            row,
            modifiers: crossterm::event::KeyModifiers::NONE,
        }
    }

    fn render_app(app: &mut App) -> ratatui::buffer::Buffer {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 40)).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        terminal.backend().buffer().clone()
    }

    /// Screen cell of the first `needle` inside the preview pane.
    fn preview_cell_of(app: &App, screen: &ratatui::buffer::Buffer, needle: &str) -> (u16, u16) {
        let area = app.layout.preview_area.expect("preview on screen");
        for y in area.y..area.bottom() {
            let row: Vec<&str> = (area.x..area.right()).map(|x| screen[(x, y)].symbol()).collect();
            let joined: String = row.concat();
            if let Some(byte) = joined.find(needle) {
                // Every cell before the match holds one single-width char.
                let x = joined[..byte].chars().count() as u16;
                return (area.x + x, y);
            }
        }
        panic!("{needle:?} not in the preview");
    }

    #[test]
    fn preview_drag_selects_rendered_text_and_copies_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        std::fs::write(&path, "# Title\n\nSome **alpha beta** gamma\n\n## Part\n\nbody\n").unwrap();
        let mut app = agent_edit_app(dir.path());
        app.clipboard = None;
        open_file(&mut app, &path);
        app.focus = Focus::Editor;
        app.set_preview_mode(MarkdownPreviewMode::PreviewOnly);
        let screen = render_app(&mut app);
        let (x, y) = preview_cell_of(&app, &screen, "alpha");

        handle_mouse(&mut app, left(MouseEventKind::Down(MouseButton::Left), x, y));
        handle_mouse(&mut app, left(MouseEventKind::Drag(MouseButton::Left), x + 10, y));
        assert_eq!(preview_selected_text(&app).as_deref(), Some("alpha beta"));
        handle_mouse(&mut app, left(MouseEventKind::Up(MouseButton::Left), x + 10, y));

        assert_eq!(app.internal_clipboard, "alpha beta", "release copies the selection");
        assert!(status_text(&app).starts_with("Copied 10 chars"), "{}", status_text(&app));
        let sel = app.preview_selection.as_ref().expect("the selection stays on screen");
        assert!(!sel.dragging);

        let screen = render_app(&mut app);
        assert_eq!(screen[(x, y)].bg, theme::SELECTION_BG);
        assert_eq!(screen[(x + 9, y)].bg, theme::SELECTION_BG);
        assert_ne!(screen[(x + 10, y)].bg, theme::SELECTION_BG);

        // Ctrl+C copies the preview selection again, not the hidden source.
        app.internal_clipboard.clear();
        handle_editor_action(&mut app, Action::Copy);
        assert_eq!(app.internal_clipboard, "alpha beta");

        // Any other editor key drops it.
        handle_editor_action(&mut app, Action::Escape);
        assert!(app.preview_selection.is_none());
        cleanup_session(dir.path());
    }

    #[test]
    fn preview_drag_below_the_pane_scrolls_and_extends() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("long.md");
        let body: String = (0..80).map(|i| format!("line {i}\n\n")).collect();
        std::fs::write(&path, body).unwrap();
        let mut app = agent_edit_app(dir.path());
        app.clipboard = None;
        open_file(&mut app, &path);
        app.focus = Focus::Editor;
        app.set_preview_mode(MarkdownPreviewMode::PreviewOnly);
        let screen = render_app(&mut app);
        let (x, y) = preview_cell_of(&app, &screen, "line 0");
        let below = app.layout.preview_area.unwrap().bottom();

        handle_mouse(&mut app, left(MouseEventKind::Down(MouseButton::Left), x, y));
        handle_mouse(&mut app, left(MouseEventKind::Drag(MouseButton::Left), x, below));
        handle_mouse(&mut app, left(MouseEventKind::Drag(MouseButton::Left), x, below));

        assert_eq!(app.preview_scroll(), 2, "one line per drag event");
        let (_, end) = app.preview_selection.as_ref().unwrap().range();
        assert_eq!(end.0, app.preview_scroll() + app.preview_viewport_lines - 1);
        cleanup_session(dir.path());
    }

    #[test]
    fn preview_click_without_drag_still_folds_a_heading() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        std::fs::write(&path, "# Title\n\nintro\n\n## Part\n\nbody\n").unwrap();
        let mut app = agent_edit_app(dir.path());
        app.clipboard = None;
        open_file(&mut app, &path);
        app.focus = Focus::Editor;
        app.set_preview_mode(MarkdownPreviewMode::PreviewOnly);
        let screen = render_app(&mut app);
        let (x, y) = preview_cell_of(&app, &screen, "Part");

        handle_mouse(&mut app, left(MouseEventKind::Down(MouseButton::Left), x, y));
        assert!(app.buffers[0].preview_folds.is_empty(), "the press alone does nothing yet");
        handle_mouse(&mut app, left(MouseEventKind::Up(MouseButton::Left), x, y));

        assert_eq!(app.buffers[0].preview_folds.len(), 1, "release on the same cell folds");
        assert!(app.preview_selection.is_none());
        assert!(app.internal_clipboard.is_empty(), "a click copies nothing");
        cleanup_session(dir.path());
    }

    /// Draw the app and click the first `needle` in the preview.
    fn click_preview(app: &mut App, needle: &str) {
        let screen = render_app(app);
        let (x, y) = preview_cell_of(app, &screen, needle);
        handle_mouse(app, left(MouseEventKind::Down(MouseButton::Left), x, y));
        handle_mouse(app, left(MouseEventKind::Up(MouseButton::Left), x, y));
        render_app(app);
    }

    fn press_link_back(app: &mut App) {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        app.handle_event(Event::Key(KeyEvent::new(KeyCode::Char('-'), KeyModifiers::ALT)));
        render_app(app);
    }

    fn active_name(app: &App) -> String {
        display_name(app.buffers[app.active_buffer].path.as_deref().unwrap())
    }

    /// An app with `a.md` open in `mode`: `first`, then 100 paragraphs, each
    /// followed by an empty line, with `link` after "para 50".
    fn link_back_app(dir: &Path, mode: MarkdownPreviewMode, first: &str, link: &str) -> App {
        let paras = |from: usize, to: usize| -> String {
            (from..to).map(|i| format!("para {i}\n\n")).collect()
        };
        let text = format!("{first}{}{link}\n\n{}", paras(0, 51), paras(51, 100));
        std::fs::write(dir.join("a.md"), text).unwrap();
        let mut app = agent_edit_app(dir);
        app.clipboard = None;
        open_file(&mut app, &dir.join("a.md"));
        app.focus = Focus::Editor;
        app.set_preview_mode(mode);
        render_app(&mut app);
        app
    }

    #[test]
    fn link_back_returns_through_each_followed_link() {
        let dir = tempfile::tempdir().unwrap();
        let mut app =
            link_back_app(dir.path(), MarkdownPreviewMode::PreviewOnly, "", "[to b](b.md)");
        std::fs::write(dir.path().join("b.md"), "intro\n\n[to c](c.rs#L3)\n").unwrap();
        std::fs::write(dir.path().join("c.rs"), "// 1\n// 2\n// 3\n// 4\n").unwrap();
        scroll_preview_lines(&mut app, 90);
        render_app(&mut app);
        assert_eq!(preview_top_text(&app), "para 45");

        click_preview(&mut app, "to b");
        assert_eq!(active_name(&app), "b.md");
        app.set_preview_mode(MarkdownPreviewMode::PreviewOnly);
        click_preview(&mut app, "to c");
        assert_eq!((active_name(&app).as_str(), app.buffers[2].cursor.line), ("c.rs", 2));

        press_link_back(&mut app);
        assert_eq!(active_name(&app), "b.md");
        assert_eq!(app.preview_mode(), MarkdownPreviewMode::PreviewOnly);

        // From another panel too, and whatever the tab was scrolled to since.
        app.buffers[0].preview_scroll = 3;
        app.focus = Focus::FileTree;
        press_link_back(&mut app);
        assert_eq!(active_name(&app), "a.md");
        assert_eq!(preview_top_text(&app), "para 45");
        assert_eq!(app.focus, Focus::Editor);

        press_link_back(&mut app);
        assert_eq!(active_name(&app), "a.md");
        assert_eq!(preview_top_text(&app), "para 45");
        assert!(status_text(&app).starts_with("No followed link"), "{}", status_text(&app));
        cleanup_session(dir.path());
    }

    #[test]
    fn link_back_undoes_a_jump_into_a_collapsed_section() {
        let dir = tempfile::tempdir().unwrap();
        let first = "# Folded\n\n## Inner\n\nhidden\n\n# Open\n\n";
        let mode = MarkdownPreviewMode::PreviewOnly;
        let mut app = link_back_app(dir.path(), mode, first, "[to inner](#inner)");
        click_preview(&mut app, "Folded");
        let folds = app.buffers[0].preview_folds.clone();
        assert_eq!(folds.len(), 1);
        scroll_preview_lines(&mut app, 90);
        render_app(&mut app);
        let before = preview_top_text(&app);
        assert!(before.starts_with("para "), "{before}");

        click_preview(&mut app, "to inner");
        assert!(preview_top_text(&app).contains("Inner"), "{}", preview_top_text(&app));
        assert!(app.buffers[0].preview_folds.is_empty());

        press_link_back(&mut app);
        assert_eq!(preview_top_text(&app), before);
        assert_eq!(app.buffers[0].preview_folds, folds);
        cleanup_session(dir.path());
    }

    /// In split view the preview can be scrolled away from the source.
    #[test]
    fn link_back_keeps_a_split_preview_where_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = link_back_app(dir.path(), MarkdownPreviewMode::Split, "", "[to b](b.md)");
        std::fs::write(dir.path().join("b.md"), "intro\n").unwrap();
        app.buffers[0].scroll.top_line = 20;
        render_app(&mut app);
        assert_eq!(preview_top_text(&app), "para 10");
        app.set_preview_scroll(90);
        render_app(&mut app);
        assert_eq!(preview_top_text(&app), "para 45");

        click_preview(&mut app, "to b");
        assert_eq!(active_name(&app), "b.md");
        press_link_back(&mut app);
        assert_eq!(active_name(&app), "a.md");
        assert_eq!(preview_top_text(&app), "para 45");
        assert_eq!(editor_top_line(&app), 20);
        cleanup_session(dir.path());
    }

    /// The tab was closed, or its text got shorter than where the link was.
    #[test]
    fn link_back_opens_a_closed_tab_and_bounds_a_shorter_one() {
        for mode in [MarkdownPreviewMode::PreviewOnly, MarkdownPreviewMode::Split] {
            let dir = tempfile::tempdir().unwrap();
            let mut app = link_back_app(dir.path(), mode, "", "[to b](b.md)");
            std::fs::write(dir.path().join("b.md"), "intro\n").unwrap();
            app.buffers[0].scroll.top_line = 90;
            app.buffers[0].cursor.line = 95;
            app.buffers[0].cursor.col = 4;
            app.set_preview_scroll(90);
            render_app(&mut app);

            click_preview(&mut app, "to b");
            app.active_buffer = 0;
            close_tab(&mut app);
            assert_eq!(app.buffers.len(), 1);
            press_link_back(&mut app);
            assert_eq!((active_name(&app).as_str(), app.buffers.len()), ("a.md", 2), "{mode:?}");
            assert_eq!(app.preview_mode(), mode);
            assert_eq!(preview_top_text(&app), "para 45", "{mode:?}");
            let cursor = &app.buffers[app.active_buffer].cursor;
            assert_eq!((cursor.line, cursor.col), (95, 0), "line 95 is empty");

            click_preview(&mut app, "to b");
            let a = app.buffers.iter().position(|b| b.path.as_deref().unwrap().ends_with("a.md"));
            app.buffers[a.unwrap()].text = ropey::Rope::from_str("short\n");
            press_link_back(&mut app);
            assert_eq!(active_name(&app), "a.md");
            assert_eq!(preview_top_text(&app), "short", "{mode:?}");
            let buf = &app.buffers[app.active_buffer];
            assert!(buf.cursor.line < buf.line_count());
            cleanup_session(dir.path());
        }
    }

    #[test]
    fn link_back_ignores_a_link_that_led_nowhere() {
        let dir = tempfile::tempdir().unwrap();
        let first = "[gone](gone.md) and [self](a.md)\n\n";
        let mut app = link_back_app(dir.path(), MarkdownPreviewMode::Split, first, "");
        click_preview(&mut app, "gone");
        assert!(status_text(&app).contains("not found"), "{}", status_text(&app));
        click_preview(&mut app, "self");
        assert!(app.link_trail.is_empty(), "{:?}", app.link_trail);
        cleanup_session(dir.path());
    }

    /// File line drawn at the top of the source pane on the last render.
    fn editor_top_line(app: &App) -> usize {
        super::super::render::editor_top_source_line(
            &app.buffers[app.active_buffer],
            app.layout.editor_area,
        )
        .expect("source pane on screen")
    }

    /// Text of the first preview line on screen.
    fn preview_top_text(app: &App) -> String {
        app.preview_lines[app.preview_scroll()].text()
    }

    fn toggle_preview(app: &mut App) {
        super::super::controller::handle_action(app, Action::TogglePreview);
        render_app(app);
    }

    /// Rows (relative to `area`) of its scrollbar column holding a diff mark.
    fn diff_marks(screen: &ratatui::buffer::Buffer, area: Rect) -> Vec<u16> {
        let x = area.right() - 1;
        (area.y..area.bottom())
            .filter(|&y| screen[(x, y)].fg == crate::widgets::scrollbar::DIFF_MARKER_FG)
            .map(|y| y - area.y)
            .collect()
    }

    /// Diff marks present, and all in the bottom quarter of `area`.
    fn assert_marks_at_bottom(screen: &ratatui::buffer::Buffer, area: Rect, what: &str) {
        let marks = diff_marks(screen, area);
        assert!(!marks.is_empty(), "{what}: no diff mark on the scrollbar");
        let floor = area.height * 3 / 4;
        assert!(marks.iter().all(|&r| r >= floor), "{what}: marks {marks:?} above row {floor}");
    }

    #[test]
    fn diff_marks_follow_word_wrap_and_every_preview_layout() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        let long = "word ".repeat(30);
        let original: String = (0..40).map(|i| format!("para {i} {long}\n")).collect();
        let current = format!("{original}the only change\n");
        std::fs::write(&path, &current).unwrap();
        let mut app = agent_edit_app(dir.path());
        open_diff_view(&mut app, &path, original, current);
        app.focus = Focus::Editor;
        app.buffers[app.active_buffer].word_wrap = false;
        let preview_bar = |app: &App| {
            let area = app.layout.preview_area.expect("preview on screen");
            super::super::render::markdown_preview_inner(area, app.preview_mode())
        };

        let screen = render_app(&mut app);
        assert_marks_at_bottom(&screen, app.layout.editor_area, "source, no wrap");

        // Alt+Z: wrapped rows must not drag the mark up the bar.
        super::super::controller::handle_action(&mut app, Action::ToggleWordWrap);
        assert!(app.buffers[app.active_buffer].word_wrap);
        let screen = render_app(&mut app);
        assert_marks_at_bottom(&screen, app.layout.editor_area, "source, wrapped");

        // Alt+P: split — both panes carry the marks.
        toggle_preview(&mut app);
        assert_eq!(app.preview_mode(), MarkdownPreviewMode::Split);
        let screen = render_app(&mut app);
        assert_marks_at_bottom(&screen, app.layout.editor_area, "split source");
        assert_marks_at_bottom(&screen, preview_bar(&app), "split preview");

        // Alt+P: preview only — the marks stay on the preview's bar.
        toggle_preview(&mut app);
        assert_eq!(app.preview_mode(), MarkdownPreviewMode::PreviewOnly);
        let screen = render_app(&mut app);
        assert_marks_at_bottom(&screen, preview_bar(&app), "preview only");

        // Alt+P: back to the source.
        toggle_preview(&mut app);
        assert_eq!(app.preview_mode(), MarkdownPreviewMode::Off);
        let screen = render_app(&mut app);
        assert_marks_at_bottom(&screen, app.layout.editor_area, "source again");
        cleanup_session(dir.path());
    }

    /// Diffs of a file that several agents changed.
    mod labelled_diff {
        use gaviero_core::turn_capture::authors::{Author, Row, RowChange};

        use super::*;
        use crate::editor::view::{
            DIFF_ADD_BG, DIFF_OTHER_ADD_BG, DIFF_OTHER_ADD_GUTTER_FG, DIFF_OTHER_REM_BG,
            DIFF_REM_BG,
        };

        const OTHER: &str = "chat 'opus-2'";

        /// `+`/`-` this agent's, `>`/`<` added / removed by the other one.
        fn rows(lines: &[&str]) -> Vec<Row> {
            let row = |line: &&str| {
                let other = || Some(Author::Other(OTHER.into()));
                let (change, author) = match &line[..1] {
                    "+" => (RowChange::Added, Some(Author::Own)),
                    "-" => (RowChange::Removed, Some(Author::Own)),
                    ">" => (RowChange::Added, other()),
                    "<" => (RowChange::Removed, other()),
                    _ => (RowChange::Context, None),
                };
                Row { change, text: line[1..].into(), author }
            };
            lines.iter().map(row).collect()
        }

        const CHANGES: [&str; 7] =
            [" keep", "-mine old", "+mine new", "<theirs old", ">theirs new", " tail", " end"];

        fn show(app: &mut App, name: &str, lines: &[&str]) {
            let path = app.workspace.roots()[0].join(name);
            show_diff_tab(app, &path, Buffer::open_labelled_diff(&path, rows(lines), false));
            app.focus = Focus::Editor;
        }

        fn press_m(app: &mut App) {
            super::super::super::controller::handle_action(app, Action::InsertChar('m'));
        }

        /// The editor's lines as drawn, without the scrollbar.
        fn drawn(app: &mut App) -> Vec<String> {
            let screen = render_app(app);
            let area = app.layout.editor_area;
            let line = |y| {
                let cells = (area.x..area.right() - 1).map(|x| screen[(x, y)].symbol());
                cells.collect::<String>().trim_end().to_string()
            };
            (area.y..area.bottom()).map(line).filter(|l| !l.is_empty()).collect()
        }

        #[test]
        fn a_labelled_diff_names_each_changed_line() {
            let dir = tempfile::tempdir().unwrap();
            let mut app = agent_edit_app(dir.path());
            show(&mut app, "a.txt", &CHANGES);
            let lines = drawn(&mut app);
            println!("{}", lines.join("\n"));
            assert_eq!(
                lines[..7],
                [
                    "  1 keep",
                    "  2-mine old  ← this agent",
                    "  3+mine new  ← this agent",
                    "  4-theirs old  ← chat 'opus-2'",
                    "  5+theirs new  ← chat 'opus-2'",
                    "  6 tail",
                    "  7 end",
                ]
            );
            cleanup_session(dir.path());
        }

        #[test]
        fn m_shows_only_this_agents_changes_and_back() {
            let dir = tempfile::tempdir().unwrap();
            let mut app = agent_edit_app(dir.path());
            show(&mut app, "a.txt", &CHANGES);
            let all = drawn(&mut app);
            app.buffers[app.active_buffer].cursor.line = 4;
            press_m(&mut app);
            assert_eq!(status_text(&app), "only this agent's changes · m: all changes");
            assert_eq!(
                drawn(&mut app)[..6],
                ["  1 keep", "  2-mine old", "  3+mine new", "  4 theirs new", "  5 tail", "  6 end"]
            );
            let buf = &app.buffers[app.active_buffer];
            assert_eq!(buf.cursor.line, 3, "on the same text");
            assert!(buf.read_only && buf.diff_view.is_some());
            press_m(&mut app);
            assert_eq!(status_text(&app), "all changes · m: only this agent's changes");
            assert_eq!(drawn(&mut app), all);
            assert_eq!(app.buffers[app.active_buffer].cursor.line, 4);

            // What was at the top stays there, in a file longer than the pane.
            let mut long = vec!["<gone"; 50];
            long.extend(vec![" line"; 100]);
            long.push("+here");
            long.extend(vec![" line"; 100]);
            show(&mut app, "long.txt", &long);
            app.buffers[app.active_buffer].scroll.top_line = 150;
            assert!(drawn(&mut app)[0].contains("+here"));
            for _ in 0..2 {
                press_m(&mut app);
                assert!(drawn(&mut app)[0].contains("+here"));
            }
            cleanup_session(dir.path());
        }

        #[test]
        fn other_agents_lines_have_their_own_colour() {
            let dir = tempfile::tempdir().unwrap();
            let mut app = agent_edit_app(dir.path());
            // Blank lines between them, or the preview makes one paragraph.
            let spaced: Vec<&str> = CHANGES.iter().flat_map(|&line| [line, " "]).collect();
            show(&mut app, "a.md", &spaced);
            let colours = [
                ("mine old", DIFF_REM_BG),
                ("mine new", DIFF_ADD_BG),
                ("theirs old", DIFF_OTHER_REM_BG),
                ("theirs new", DIFF_OTHER_ADD_BG),
            ];

            let screen = render_app(&mut app);
            let area = app.layout.editor_area;
            for (text, bg) in colours {
                let y = 2 * CHANGES.iter().position(|line| &line[1..] == text).unwrap() as u16;
                let row: String = (area.x..area.right())
                    .map(|x| screen[(x, area.y + y)].symbol())
                    .collect();
                let x = area.x + row[..row.find(text).unwrap()].chars().count() as u16;
                assert_eq!(screen[(x, area.y + y)].bg, bg, "{text}");
            }
            let sign = (area.y..area.bottom())
                .flat_map(|y| (area.x..area.right()).map(move |x| (x, y)))
                .filter(|&at| screen[at].symbol() == "+")
                .map(|at| screen[at].fg)
                .nth(1);
            assert_eq!(sign, Some(DIFF_OTHER_ADD_GUTTER_FG));

            app.set_preview_mode(MarkdownPreviewMode::PreviewOnly);
            let screen = render_app(&mut app);
            for (text, bg) in colours {
                let at = preview_cell_of(&app, &screen, text);
                assert_eq!(screen[at].bg, bg, "{text} in the preview");
            }
            press_m(&mut app);
            let screen = render_app(&mut app);
            let theirs = screen[preview_cell_of(&app, &screen, "theirs new")].bg;
            assert!(!colours.iter().any(|(_, bg)| *bg == theirs), "{theirs:?}");
            cleanup_session(dir.path());
        }

        #[test]
        fn m_does_nothing_in_a_plain_diff() {
            let dir = tempfile::tempdir().unwrap();
            let mut app = agent_edit_app(dir.path());
            let path = dir.path().join("a.txt");
            open_diff_view(&mut app, &path, "old\n".into(), "new\n".into());
            app.focus = Focus::Editor;
            let before = drawn(&mut app);
            press_m(&mut app);
            assert_eq!(drawn(&mut app), before);
            assert_eq!(status_text(&app), "");

            // And in a file it is a letter.
            std::fs::write(&path, "").unwrap();
            app.buffers.clear();
            open_file(&mut app, &path);
            press_m(&mut app);
            assert_eq!(app.buffers[app.active_buffer].text.to_string(), "m");
            cleanup_session(dir.path());
        }
    }

    #[test]
    fn preview_shows_diff_rows_like_the_source_pane() {
        use crate::editor::view::{DIFF_ADD_BG, DIFF_REM_BG};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        let table = |b: &str| format!("| k | v |\n|---|---|\n| a | 1 |\n| b | {b} |\n| c | 3 |\n");
        let original = format!("# Notes\n\nkeep this line\nold wording here\n\n{}\ntail\n", table("2"));
        let current = format!("# Notes\n\nkeep this line\nnew wording here\n\n{}\ntail\n", table("22"));
        std::fs::write(&path, &current).unwrap();
        let mut app = agent_edit_app(dir.path());
        open_diff_view(&mut app, &path, original, current);
        app.focus = Focus::Editor;
        app.set_preview_mode(MarkdownPreviewMode::PreviewOnly);
        let screen = render_app(&mut app);
        let inner = super::super::render::markdown_preview_inner(
            app.layout.preview_area.expect("preview on screen"),
            MarkdownPreviewMode::PreviewOnly,
        );
        // (needle, background of its first cell, sign in the padding column)
        let expect = [
            ("old wording", Some(DIFF_REM_BG), "-"),
            ("new wording", Some(DIFF_ADD_BG), "+"),
            ("keep this line", None, " "),
            ("b │ 2 ", Some(DIFF_REM_BG), "-"),
            ("b │ 22", Some(DIFF_ADD_BG), "+"),
            ("│ a │ 1", None, " "),
            ("│ c │ 3", None, " "),
        ];
        for (needle, bg, sign) in expect {
            let (x, y) = preview_cell_of(&app, &screen, needle);
            match bg {
                Some(bg) => assert_eq!(screen[(x, y)].bg, bg, "{needle:?}"),
                None => assert!(
                    ![DIFF_ADD_BG, DIFF_REM_BG].contains(&screen[(x, y)].bg),
                    "{needle:?} is tinted"
                ),
            }
            assert_eq!(screen[(inner.x, y)].symbol(), sign, "{needle:?}");
        }
        cleanup_session(dir.path());
    }

    #[test]
    fn alt_p_keeps_the_reading_position_in_every_layout() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("long.md");
        let body: String = (0..300).map(|i| format!("para {i}\n\n")).collect();
        std::fs::write(&path, body).unwrap();
        let mut app = agent_edit_app(dir.path());
        open_file(&mut app, &path);
        app.focus = Focus::Editor;
        // Reading "para 50" (line 100); the cursor stays at the top of the file.
        app.buffers[0].scroll.top_line = 100;
        render_app(&mut app);
        assert_eq!(editor_top_line(&app), 100);

        // Off → split: the source keeps its top line and the preview follows.
        toggle_preview(&mut app);
        assert_eq!(app.preview_mode(), MarkdownPreviewMode::Split);
        assert_eq!(editor_top_line(&app), 100);
        assert_eq!(preview_top_text(&app), "para 50");

        // Split → preview-only: still on the same paragraph, not at the top.
        toggle_preview(&mut app);
        assert_eq!(app.preview_mode(), MarkdownPreviewMode::PreviewOnly);
        assert_eq!(preview_top_text(&app), "para 50");

        // Read on in the preview, then back to the source: it opens where the
        // preview was, and the cursor comes along so the next key stays here.
        scroll_preview_lines(&mut app, 40);
        render_app(&mut app);
        assert_eq!(preview_top_text(&app), "para 70");
        toggle_preview(&mut app);
        assert_eq!(app.preview_mode(), MarkdownPreviewMode::Off);
        assert_eq!(editor_top_line(&app), 140);
        let buf = &app.buffers[0];
        let (vp_h, _) = editor_viewport(buf.line_count(), app.layout.editor_area);
        assert!(
            (140..140 + vp_h).contains(&buf.cursor.line),
            "cursor on line {} is off screen",
            buf.cursor.line
        );
        cleanup_session(dir.path());
    }

    /// Text of every preview line on the last render.
    fn preview_texts(app: &App) -> Vec<String> {
        app.preview_lines.iter().map(|l| l.text()).collect()
    }

    /// A paper: preamble, title, two sections, 120 paragraphs between them.
    fn write_paper(dir: &Path) -> (std::path::PathBuf, String) {
        let path = dir.join("paper.tex");
        let paras: String = (0..120).map(|i| format!("para {i}\n\n")).collect();
        let src = format!(
            "\\documentclass{{article}}\n\\usepackage{{amsmath}}\n\\title{{Paper}}\n\
             \\begin{{document}}\n\\maketitle\n\\section{{Introduction}}\\label{{sec:intro}}\n\
             Inline $\\alpha + \\beta \\leq \\gamma$ as in Section~\\ref{{sec:two}}.\n\n\
             {paras}\\section{{Second}}\\label{{sec:two}}\ntail\n\\end{{document}}\n"
        );
        std::fs::write(&path, &src).unwrap();
        (path, src)
    }

    #[test]
    fn alt_p_previews_a_latex_file_and_keeps_the_reading_position() {
        let dir = tempfile::tempdir().unwrap();
        let (path, src) = write_paper(dir.path());
        let line_of = |needle: &str| src.lines().position(|l| l == needle).unwrap();
        let mut app = agent_edit_app(dir.path());
        open_file(&mut app, &path);
        app.focus = Focus::Editor;
        app.buffers[0].scroll.top_line = line_of("para 50");
        render_app(&mut app);

        // Off → split: rendered LaTeX, following the source's top line.
        toggle_preview(&mut app);
        assert_eq!(app.preview_mode(), MarkdownPreviewMode::Split);
        assert!(status_text(&app).starts_with("LaTeX preview"), "{}", status_text(&app));
        assert_eq!(preview_top_text(&app), "para 50");
        let texts = preview_texts(&app);
        for shown in ["Paper", "1 Introduction", "Inline α + β ≤ γ as in Section 2.", "2 Second"] {
            assert!(texts.iter().any(|t| t.contains(shown)), "{shown:?} not in {texts:?}");
        }
        assert!(!texts.iter().any(|t| t.contains("documentclass") || t.contains("\\")), "{texts:?}");

        // Split → preview only → back: the same paragraph throughout.
        toggle_preview(&mut app);
        assert_eq!(app.preview_mode(), MarkdownPreviewMode::PreviewOnly);
        assert_eq!(preview_top_text(&app), "para 50");
        scroll_preview_lines(&mut app, 40);
        render_app(&mut app);
        assert_eq!(preview_top_text(&app), "para 70");
        toggle_preview(&mut app);
        assert_eq!(app.preview_mode(), MarkdownPreviewMode::Off);
        assert_eq!(editor_top_line(&app), line_of("para 70"));
        cleanup_session(dir.path());
    }

    #[test]
    fn latex_preview_folds_at_section_headings() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = write_paper(dir.path());
        let mut app = agent_edit_app(dir.path());
        app.clipboard = None;
        open_file(&mut app, &path);
        app.focus = Focus::Editor;
        app.set_preview_mode(MarkdownPreviewMode::PreviewOnly);
        let screen = render_app(&mut app);
        let (x, y) = preview_cell_of(&app, &screen, "1 Introduction");

        handle_mouse(&mut app, left(MouseEventKind::Down(MouseButton::Left), x, y));
        handle_mouse(&mut app, left(MouseEventKind::Up(MouseButton::Left), x, y));
        assert_eq!(app.buffers[0].preview_folds.len(), 1);
        render_app(&mut app);
        let texts = preview_texts(&app);
        assert!(!texts.iter().any(|t| t == "para 0"), "folded section still shows its body");
        assert!(texts.iter().any(|t| t.contains("2 Second")), "{texts:?}");
        cleanup_session(dir.path());
    }

    #[test]
    fn only_tex_files_get_the_latex_preview() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("macros.sty");
        std::fs::write(&path, "\\newcommand{\\R}{\\mathbb{R}}\n").unwrap();
        let mut app = agent_edit_app(dir.path());
        open_file(&mut app, &path);
        app.focus = Focus::Editor;
        toggle_preview(&mut app);
        assert_eq!(app.preview_mode(), MarkdownPreviewMode::Off);
        assert!(status_text(&app).contains(".tex"), "{}", status_text(&app));
        cleanup_session(dir.path());
    }

    #[test]
    fn latex_diff_tab_preview_tints_the_changed_line() {
        use crate::editor::view::{DIFF_ADD_BG, DIFF_REM_BG};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("paper.tex");
        // Preamble and comment lines show nothing: the tint must still land
        // on the rows the changed lines became.
        let doc = |w: &str| {
            format!(
                "\\documentclass{{article}}\n\\usepackage{{amsmath}}\n\\begin{{document}}\n\\section{{Notes}}\n\
                 % a comment\nkeep this line\n{w} wording here\n\\begin{{itemize}}\n\\item tail\n\\end{{itemize}}\n\\end{{document}}\n"
            )
        };
        let (original, current) = (doc("old"), doc("new"));
        std::fs::write(&path, &current).unwrap();
        let mut app = agent_edit_app(dir.path());
        open_diff_view(&mut app, &path, original, current);
        app.focus = Focus::Editor;
        app.set_preview_mode(MarkdownPreviewMode::PreviewOnly);
        let screen = render_app(&mut app);
        let bg = |needle: &str| {
            let (x, y) = preview_cell_of(&app, &screen, needle);
            screen[(x, y)].bg
        };
        assert_eq!(bg("old wording"), DIFF_REM_BG);
        assert_eq!(bg("new wording"), DIFF_ADD_BG);
        assert!(![DIFF_ADD_BG, DIFF_REM_BG].contains(&bg("keep this line")));
        assert!(![DIFF_ADD_BG, DIFF_REM_BG].contains(&bg("tail")));
        cleanup_session(dir.path());
    }

    #[test]
    fn alt_p_keeps_the_top_line_of_a_wrapped_source() {
        // Halving the width doubles each line's rows, so keeping the old *row*
        // offset would land the split view far earlier in the file.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wrapped.md");
        let body: String = (0..120)
            .map(|i| format!("line {i} {}\n", "word ".repeat(30)))
            .collect();
        std::fs::write(&path, body).unwrap();
        let mut app = agent_edit_app(dir.path());
        open_file(&mut app, &path);
        app.focus = Focus::Editor;
        app.buffers[0].word_wrap = true;
        render_app(&mut app);
        let (_, width) = editor_viewport(app.buffers[0].line_count(), app.layout.editor_area);
        app.buffers[0].scroll.top_line = app.buffers[0].wrap_layout(width).cursor_segment(60, 0);
        render_app(&mut app);
        assert_eq!(editor_top_line(&app), 60);

        toggle_preview(&mut app);
        assert_eq!(editor_top_line(&app), 60);
        assert!(preview_top_text(&app).starts_with("line 60 "), "{}", preview_top_text(&app));

        toggle_preview(&mut app);
        assert!(preview_top_text(&app).starts_with("line 60 "), "{}", preview_top_text(&app));

        toggle_preview(&mut app);
        assert_eq!(editor_top_line(&app), 60);
        cleanup_session(dir.path());
    }

    #[test]
    fn deleting_a_selection_does_not_copy_it() {
        // Scratch workspace under target/. App::new only needs a real folder.
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!("tui-sel-del-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut app = agent_edit_app(&dir);
        // Drop the OS clipboard so this test cannot clobber it.
        app.clipboard = None;
        app.internal_clipboard = "keep-me".to_string();
        app.focus = Focus::Editor;

        let mut buf = Buffer::empty();
        buf.insert_text("hello world\n");
        buf.cursor.anchor = Some((0, 0));
        buf.cursor.line = 0;
        buf.cursor.col = 5;
        app.buffers.push(buf);
        app.active_buffer = 0;
        app.mouse_dragging = true;

        handle_mouse(
            &mut app,
            crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left),
                column: 1,
                row: 1,
                modifiers: crossterm::event::KeyModifiers::empty(),
            },
        );

        assert!(!app.mouse_dragging);
        assert_eq!(app.buffers[0].selected_text(), "hello");
        assert_eq!(app.internal_clipboard, "keep-me");

        handle_editor_action(&mut app, Action::Delete);
        assert_eq!(app.buffers[0].text.to_string(), " world\n");
        assert!(app.buffers[0].cursor.anchor.is_none());
        assert_eq!(app.internal_clipboard, "keep-me");

        cleanup_session(&dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wheel_pins_to_fullscreen_panel_even_when_focus_drifted() {
        // Alt+1..4 change focus without clearing fullscreen; only the
        // fullscreen panel is on screen, so the wheel must act on it.
        let v = all_visible();
        assert_eq!(
            wheel_target(Focus::FileTree, &v, Some(Focus::Editor)),
            WheelTarget::Editor
        );
        assert_eq!(
            wheel_target(Focus::Editor, &v, Some(Focus::Terminal)),
            WheelTarget::Terminal
        );
        assert_eq!(
            wheel_target(Focus::SidePanel, &v, Some(Focus::FileTree)),
            WheelTarget::FileTree
        );
    }

    // ── Ctrl+click go-to-definition ──────────────────────────────

    /// `src/a.rs` calls `helper` defined in `src/b.rs`; the editor is 120
    /// columns wide with the default gutter.
    fn ctrl_click_fixture(dir: &std::path::Path) -> App {
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "pub fn caller() { helper(); }\n").unwrap();
        std::fs::write(dir.join("src/b.rs"), "pub fn helper() {}\n").unwrap();
        gaviero_core::repo_map::graph_builder::build_graph(dir, &[]).unwrap();

        let mut app = agent_edit_app(dir);
        app.layout.editor_area = ratatui::layout::Rect::new(0, 0, 120, 40);
        crate::app::editing::open_file(&mut app, &dir.join("src/a.rs"));
        app.focus = Focus::Editor;
        app
    }

    fn callee_screen_pos(app: &App, line: usize, char_col: usize) -> (u16, u16) {
        let area = app.layout.editor_area;
        let gutter = crate::editor::view::gutter_width(app.buffers[app.active_buffer].line_count());
        (area.x + gutter + char_col as u16, area.y + line as u16)
    }

    #[test]
    fn nav_ctrl_click_opens_target() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = ctrl_click_fixture(dir.path());
        let (column, row) = callee_screen_pos(&app, 0, 18);

        app.handle_event(Event::Mouse(crossterm::event::MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: crossterm::event::KeyModifiers::CONTROL,
        }));

        let path = app.buffers[app.active_buffer]
            .path
            .as_ref()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        assert!(path.ends_with("/src/b.rs"), "opened {path}");
        cleanup_session(dir.path());
    }

    #[test]
    fn nav_plain_click_only_moves_the_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = ctrl_click_fixture(dir.path());
        let (column, row) = callee_screen_pos(&app, 0, 18);
        let opened = app.buffers.len();

        app.handle_event(Event::Mouse(crossterm::event::MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: crossterm::event::KeyModifiers::NONE,
        }));

        assert_eq!(app.buffers.len(), opened, "a plain click must not navigate");
        assert_eq!(app.buffers[app.active_buffer].cursor.col, 18);
        cleanup_session(dir.path());
    }

    // ── Save-time syntax warning ─────────────────────────────────

    /// Save the active buffer with `content` after opening `name` and return
    /// the resulting dialog (if any). The buffer text — not the on-disk file —
    /// is what the check parses, exactly as in the real save path.
    fn save_with_content(app: &mut App, content: &str) -> Option<SyntaxErrorDialog> {
        app.buffers[app.active_buffer].text = ropey::Rope::from_str(content);
        app.buffers[app.active_buffer].modified = true;
        app.syntax_error_dialog = None;
        save_current_buffer(app);
        app.syntax_error_dialog.take()
    }

    /// A review of a turn that changed the same file tells the user's save and
    /// the agent's lines apart with it.
    #[test]
    fn saving_a_buffer_keeps_the_old_content() {
        use gaviero_core::write_claims::{Before, ClaimJournal, WriterKind};
        use gaviero_core::write_trace::TraceLine;

        let dir = tempfile::tempdir().unwrap();
        let claims = tempfile::tempdir().unwrap();
        let target = dir.path().join("note.md");
        std::fs::write(&target, "old\n").unwrap();
        let mut app = agent_edit_app(dir.path());
        let journal = ClaimJournal::at(claims.path().join("claims"));
        let roots = vec![dir.path().to_path_buf()];
        let editor = journal.register("editor", WriterKind::Host, "editor", roots).unwrap();
        app.turn_capture.set_host_writer(editor);
        open_file(&mut app, &target);

        save_with_content(&mut app, "new\n");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new\n");
        let snapshot = journal.snapshot(0);
        let writer = &snapshot.writers[0];
        let [TraceLine::Touch { before: Before::Hash(hash), stored: true, .. }] =
            writer.trace.as_slice()
        else {
            panic!("one noted write: {:?}", writer.trace);
        };
        assert_eq!(
            std::fs::read_to_string(writer.objects_dir.join(hash)).unwrap(),
            "old\n"
        );
        cleanup_session(dir.path());
    }

    /// Type `input` into the file tree's dialog and confirm it.
    fn confirm_in_tree(app: &mut App, kind: TreeDialogKind, dir: &Path, original: Option<&Path>, input: &str) {
        let mut dialog = TreeDialog::new(kind, dir.to_path_buf());
        dialog.original_path = original.map(Path::to_path_buf);
        dialog.input = input.to_string();
        app.tree_dialog = Some(dialog);
        app.confirm_tree_dialog();
    }

    #[test]
    fn the_file_tree_never_takes_a_name_that_exists() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("sub")).unwrap();
        for (rel, text) in [("a.txt", "a\n"), ("b.txt", "b\n"), ("sub/a.txt", "sub a\n")] {
            std::fs::write(root.join(rel), text).unwrap();
        }
        let mut app = agent_edit_app(root);
        let a = root.join("a.txt");
        let unchanged = |app: &App, what: &str| {
            for (rel, text) in [("a.txt", "a\n"), ("b.txt", "b\n"), ("sub/a.txt", "sub a\n")] {
                assert_eq!(std::fs::read_to_string(root.join(rel)).unwrap(), text, "{what}");
            }
            assert!(status_text(app).contains("exists already"), "{what}: {}", status_text(app));
        };

        confirm_in_tree(&mut app, TreeDialogKind::NewFile, root, None, "a.txt");
        unchanged(&app, "new file");
        assert!(app.buffers.iter().all(|b| b.path.as_deref() != Some(&a)));
        app.status_message = None;
        confirm_in_tree(&mut app, TreeDialogKind::NewFolder, root, None, "sub");
        unchanged(&app, "new folder");
        app.status_message = None;
        confirm_in_tree(&mut app, TreeDialogKind::Rename, root, Some(&a), "b.txt");
        unchanged(&app, "rename");
        app.status_message = None;
        app.execute_move(a.clone(), root.join("sub"));
        unchanged(&app, "move");
        app.status_message = None;
        app.execute_bulk_move(&[a.clone(), root.join("b.txt")], &root.join("sub"));
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "a\n");
        assert_eq!(std::fs::read_to_string(root.join("sub/a.txt")).unwrap(), "sub a\n");
        assert_eq!(std::fs::read_to_string(root.join("sub/b.txt")).unwrap(), "b\n");
        assert_eq!(
            status_text(&app),
            "Moved 1 item(s) → sub, 1 left: the name exists there already"
        );
        cleanup_session(root);
    }

    /// The reviews of running turns learn what the user does in the file tree.
    #[test]
    fn what_the_file_tree_changes_is_noted() {
        use gaviero_core::write_claims::{Before, ClaimJournal, WriterKind};
        use gaviero_core::write_trace::TraceLine;

        let dir = tempfile::tempdir().unwrap();
        let claims = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir(root.join("sub")).unwrap();
        std::fs::write(root.join("old.txt"), "old\n").unwrap();
        let mut app = agent_edit_app(&root);
        let journal = ClaimJournal::at(claims.path().join("claims"));
        let editor =
            journal.register("editor", WriterKind::Host, "editor", vec![root.clone()]).unwrap();
        app.turn_capture.set_host_writer(editor);

        confirm_in_tree(&mut app, TreeDialogKind::NewFile, &root, None, "deep/new.txt");
        assert!(root.join("deep/new.txt").is_file(), "{}", status_text(&app));
        let old = root.join("old.txt");
        confirm_in_tree(&mut app, TreeDialogKind::Rename, &root, Some(&old), "name.txt");
        app.execute_move(root.join("name.txt"), root.join("sub"));
        app.execute_bulk_move(&[root.join("sub/name.txt")], &root);
        let name = root.join("name.txt");
        assert_eq!(std::fs::read_to_string(&name).unwrap(), "old\n");
        confirm_in_tree(&mut app, TreeDialogKind::Delete, &root, Some(&name), "");
        app.execute_bulk_delete(&[root.join("deep")]);
        assert!(!name.exists() && !root.join("deep").exists());

        let snapshot = journal.snapshot(0);
        let rel = |key: &str| Path::new(key).strip_prefix(&root).unwrap().display().to_string();
        let noted: Vec<(String, Option<String>, bool)> = snapshot.writers[0]
            .trace
            .iter()
            .filter_map(|line| match line {
                TraceLine::Touch { key, before, from, .. } => {
                    Some((rel(key), from.as_deref().map(rel), *before == Before::Absent))
                }
                _ => None,
            })
            .collect();
        let line = |rel: &str, from: Option<&str>, absent| (rel.to_string(), from.map(String::from), absent);
        assert_eq!(
            noted,
            [
                line("deep/new.txt", None, true),
                line("old.txt", None, false),
                line("name.txt", Some("old.txt"), true),
                line("name.txt", None, false),
                line("sub/name.txt", Some("name.txt"), true),
                line("sub/name.txt", None, false),
                line("name.txt", Some("sub/name.txt"), true),
                line("name.txt", None, false),
                line("deep/new.txt", None, false),
            ]
        );
        cleanup_session(&root);
    }

    #[test]
    fn saving_a_broken_rust_file_pops_the_syntax_dialog() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("broken.rs");
        std::fs::write(&target, "fn main() {}\n").unwrap();
        let mut app = agent_edit_app(dir.path());
        open_file(&mut app, &target);

        let dialog = save_with_content(&mut app, "fn main() {\n    let x = 1;\n")
            .expect("an unclosed fn must open the syntax dialog");

        assert_eq!(
            dialog.path.file_name().and_then(|n| n.to_str()),
            Some("broken.rs")
        );
        assert!(!dialog.errors.is_empty());
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "fn main() {\n    let x = 1;\n",
            "the save still lands on disk; the popup is a warning"
        );
        cleanup_session(dir.path());
    }

    #[test]
    fn saving_a_clean_rust_file_does_not_pop_the_dialog() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("good.rs");
        std::fs::write(&target, "fn main() {}\n").unwrap();
        let mut app = agent_edit_app(dir.path());
        open_file(&mut app, &target);

        assert!(
            save_with_content(&mut app, "fn main() {\n    println!(\"hi\");\n}\n").is_none(),
            "valid Rust must not warn"
        );
        cleanup_session(dir.path());
    }

    #[test]
    fn saving_a_file_without_a_grammar_does_not_pop_the_dialog() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("notes.txt");
        std::fs::write(&target, "hello\n").unwrap();
        let mut app = agent_edit_app(dir.path());
        open_file(&mut app, &target);

        assert!(
            save_with_content(&mut app, "{ this is not any known language").is_none(),
            "gaviero cannot decide syntax for an unknown extension"
        );
        cleanup_session(dir.path());
    }

    #[test]
    fn syntax_dialog_is_dismissed_by_any_key() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("broken.rs");
        std::fs::write(&target, "fn main() {}\n").unwrap();
        let mut app = agent_edit_app(dir.path());
        open_file(&mut app, &target);
        let dialog = save_with_content(&mut app, "fn main( {\n").expect("dialog opened");
        app.syntax_error_dialog = Some(dialog);

        app.handle_event(Event::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Esc,
            crossterm::event::KeyModifiers::NONE,
        )));

        assert!(app.syntax_error_dialog.is_none());
        cleanup_session(dir.path());
    }
}
