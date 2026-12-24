//! The prompt queue — QUEUE side panel (`Alt+u`) input, and the dispatcher
//! that runs the queue's items one after another.
//!
//! One queue per project (`gaviero_core::prompt_queue`, saved in
//! `<root>/.gaviero/queue.json` on every change). Items run in the chat tab
//! the queue owns (titled [`QUEUE_TAB_TITLE`], opened when it is missing),
//! through the same dispatch as a typed prompt (`dispatch_prompt_with`), so
//! every model, context, skill and policy rule applies unchanged. Each turn is
//! its item's *block*: HISTORY tags it with the item id, and turn capture keeps
//! its contents while the item is listed.
//!
//! Rules (decided with the user, 2026-12-21):
//! - **Never overlapping.** [`pump`] runs after every event and starts the
//!   next waiting item only when the queue is running, none of its items is,
//!   and the window is idle: no chat turn, background agent, permission
//!   question, SWARM run, batch review or trust dialog anywhere.
//! - **Deferred reviews.** A block's TURN REVIEW does not hold the queue back;
//!   it waits in the left panel. Rejects wait until no queue item runs, and
//!   within one conversation go newest first (`turn_review::reject_blocked`).
//! - **`/reset` items** reset the queue tab's agent session instead of
//!   prompting it.
//! - **Pause on trouble.** A cancelled or failed turn, a refused dispatch or a
//!   turn whose changes could not be captured pauses the queue; the rest of
//!   the items wait. Permission questions do not: the turn waits for the user.
//! - **Restart-safe.** The file is read back paused; an item that was running
//!   is marked failed. A queue with work counts as an agent running, so no
//!   automatic restart happens in the middle of it.

use super::*;
use super::completion::CompletionSource;

use gaviero_core::prompt_queue::ItemState;

use crate::panels::queue_panel::{QueueFocus, QueuePanelState, QueueView};
use crate::widgets::prompt_input::{self, AutocompleteMode};

/// Title of the chat tab the queue opens for its items.
pub(crate) const QUEUE_TAB_TITLE: &str = "QUEUE";

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// ── State ────────────────────────────────────────────────────────────

/// The project's queue as `App::new` finds it: `root`'s file, paused.
pub(super) fn load(root: Option<&std::path::Path>) -> QueuePanelState {
    let mut state = QueuePanelState::disabled();
    let Some(root) = root else {
        return state;
    };
    state.root = Some(root.to_path_buf());
    match gaviero_core::prompt_queue::PromptQueue::load(root) {
        Ok(queue) => {
            if queue.waiting_count() > 0 {
                state.set_notice("Paused since the last session — s starts it", false);
            }
            state.queue = queue;
        }
        Err(e) => {
            tracing::warn!("prompt queue: {e:#}");
            state.load_error = Some(format!("{e:#}"));
        }
    }
    state
}

/// Write the queue file; a failure is shown in the panel.
fn save(app: &mut App) {
    let panel = &mut app.queue_panel;
    if !panel.usable() {
        return;
    }
    let Some(root) = panel.root.clone() else {
        return;
    };
    if let Err(e) = panel.queue.save(&root) {
        tracing::warn!("prompt queue: saving failed: {e:#}");
        panel.set_notice(format!("Could not save the queue: {e:#}"), true);
    }
}

/// The item whose block is turn `turn_id`, by its list number (`#3`).
pub(super) fn block_position(app: &App, turn_id: &str) -> Option<usize> {
    let item = app.queue_panel.queue.item_for_turn(turn_id)?;
    app.queue_panel.queue.position(&item.id)
}

/// Turn `turn_id` is a queue block.
pub(super) fn is_queue_turn(app: &App, turn_id: &str) -> bool {
    app.queue_panel.queue.item_for_turn(turn_id).is_some()
}

/// A queue item's turn is running.
pub(super) fn item_running(app: &App) -> bool {
    app.queue_panel.queue.running_item().is_some()
}

/// The queue still has work: an item running, or the queue running with
/// items waiting. Counts as an agent running (restart, session host badge,
/// close guard).
pub(super) fn has_work(app: &App) -> bool {
    let q = &app.queue_panel.queue;
    q.running_item().is_some() || (q.running && q.waiting_count() > 0 && app.queue_panel.usable())
}

/// What the panel shows besides the queue (render path: reads only).
pub(super) fn view(app: &App) -> QueueView {
    QueueView {
        reviews_open: app
            .pending_turn_reviews
            .iter()
            .map(|r| r.set.turn_id.clone())
            .collect(),
    }
}

// ── Dispatcher ───────────────────────────────────────────────────────

/// Something in the window is working or waiting for the user, so a queue
/// item must not start now.
pub(super) fn window_busy(app: &App) -> bool {
    !app.acp_tasks.is_empty()
        || app.chat_state.conversations.iter().any(|c| {
            c.is_streaming || c.has_running_background_agents() || c.pending_permission.is_some()
        })
        || app.swarm_dashboard.running
        || app.batch_review.is_some()
        || app.codex_trust_dialog.is_some()
        // The check after a turn decides whether the queue goes on, and the
        // next item would change the files under it.
        || super::turn_check::any_running(app)
}

/// The queue's chat tab, opened (without switching to it) when missing.
fn queue_conv_idx(app: &mut App) -> usize {
    if let Some(id) = app.queue_panel.queue.conv_id.clone()
        && let Some(idx) = app.chat_state.find_conv_idx(&id)
    {
        return idx;
    }
    let conv = crate::panels::agent_chat::Conversation::new(
        gaviero_core::session_state::new_conversation_id(),
        QUEUE_TAB_TITLE.to_string(),
    );
    app.queue_panel.queue.conv_id = Some(conv.id.clone());
    app.chat_state.conversations.push(conv);
    app.remote.bump_global();
    app.remote.snapshot_dirty = true;
    app.chat_state.conversations.len() - 1
}

/// After every event: start the next waiting item when the queue runs and
/// the window is idle. `/reset` items apply at once and the next item
/// follows in the same call.
pub(super) fn pump(app: &mut App) {
    loop {
        let panel = &app.queue_panel;
        if app.editor_only
            || !panel.usable()
            || !panel.queue.running
            || panel.queue.running_item().is_some()
        {
            return;
        }
        let Some(next) = panel.queue.next_waiting().cloned() else {
            return;
        };
        if window_busy(app) {
            return;
        }
        let pos = app.queue_panel.queue.position(&next.id).unwrap_or(0);
        let idx = queue_conv_idx(app);
        let conv_id = app.chat_state.conversations[idx].id.clone();

        if next.is_reset() {
            // Resetting the active tab clears the chat's input box; the
            // user's draft there is not the queue's to throw away.
            let draft = app.chat_state.text_input.clone();
            app.chat_state.reset_conversation_at(idx);
            app.chat_state.text_input = draft;
            app.chat_state
                .add_system_message_at(idx, &format!("Queue item #{pos}: /reset"));
            let now = now_ms();
            app.queue_panel.queue.start_item(&next.id, None, now);
            app.queue_panel
                .queue
                .finish_item(&next.id, ItemState::Done, None, now);
            save(app);
            continue;
        }

        let dispatched = super::side_panel::dispatch_prompt_with(
            app,
            &conv_id,
            next.text.clone(),
            Vec::new(),
            false,
            Some(next.id.clone()),
        );
        match dispatched {
            Ok(turn_id) => {
                // Before the turn can end and its review be archived: the
                // block's contents must outlive the last-5 retention.
                if let Err(e) = app.turn_capture.pin_turn(&turn_id) {
                    tracing::warn!("prompt queue: pinning {turn_id} failed: {e:#}");
                }
                app.queue_panel
                    .queue
                    .start_item(&next.id, Some(turn_id), now_ms());
                app.queue_panel
                    .set_notice(format!("Running #{pos} in the {QUEUE_TAB_TITLE} tab"), false);
            }
            Err(why) => {
                app.queue_panel.queue.start_item(&next.id, None, now_ms());
                app.queue_panel.queue.finish_item(
                    &next.id,
                    ItemState::Failed,
                    Some(why.clone()),
                    now_ms(),
                );
                app.queue_panel.queue.running = false;
                app.queue_panel
                    .set_notice(format!("Queue paused: #{pos} could not start — {why}"), true);
            }
        }
        save(app);
        return;
    }
}

/// A chat turn ended (`Event::AgentTurnFinished`). When it was the running
/// queue item's, record how it ended and pause the queue unless it ended
/// normally.
pub(super) fn on_turn_finished(
    app: &mut App,
    turn_id: &str,
    cancelled: bool,
    error: Option<&str>,
    capture_failed: bool,
) {
    let Some(item) = app
        .queue_panel
        .queue
        .running_item()
        .filter(|i| i.turn_id.as_deref() == Some(turn_id))
        .cloned()
    else {
        return;
    };
    let pos = app.queue_panel.queue.position(&item.id).unwrap_or(0);
    let (state, note, pause) = if cancelled {
        (ItemState::Cancelled, Some("stopped by the user".to_string()), true)
    } else if let Some(e) = error {
        (ItemState::Failed, Some(e.to_string()), true)
    } else if capture_failed {
        (
            ItemState::Done,
            Some("changes not captured — on disk without a review".to_string()),
            true,
        )
    } else {
        (ItemState::Done, None, false)
    };
    let why = note.clone();
    app.queue_panel
        .queue
        .finish_item(&item.id, state, note, now_ms());
    if pause && app.queue_panel.queue.running {
        app.queue_panel.queue.running = false;
        let why = why.unwrap_or_default();
        app.queue_panel
            .set_notice(format!("Queue paused after #{pos}: {why}"), true);
    } else if !pause && !check_failed(app, turn_id) {
        let left = app.queue_panel.queue.waiting_count();
        let check = if app.turn_checks.contains_key(turn_id) {
            " · its check is running"
        } else {
            ""
        };
        app.queue_panel
            .set_notice(format!("#{pos} done{check} · {left} waiting"), false);
    }
    save(app);
}

/// A quick check can fail before its turn's end arrives here; the notice that
/// says so stays.
fn check_failed(app: &App, turn_id: &str) -> bool {
    app.pending_turn_reviews
        .iter()
        .any(|r| r.set.turn_id == turn_id && super::turn_check::failed(r).is_some())
}

/// The check after turn `turn_id` is over. `problem` says why it did not
/// pass; for a queue item the queue then pauses, so nothing is built on
/// broken work.
pub(super) fn on_check_ended(app: &mut App, turn_id: &str, problem: Option<&str>) {
    let Some(pos) = block_position(app, turn_id) else {
        return;
    };
    let left = app.queue_panel.queue.waiting_count();
    match problem {
        Some(why) if app.queue_panel.queue.running => {
            app.queue_panel.queue.running = false;
            app.queue_panel
                .set_notice(format!("Queue paused after #{pos}: {why}"), true);
        }
        Some(why) => app.queue_panel.set_notice(format!("#{pos}: {why}"), true),
        None => app
            .queue_panel
            .set_notice(format!("#{pos} done, check passed · {left} waiting"), false),
    }
    save(app);
}

/// A second Ctrl+C aborted conversation `conv_id`'s task: no turn end will
/// come, so a queue item running there is over now.
pub(super) fn on_turn_aborted(app: &mut App, conv_id: &str) {
    if app.queue_panel.queue.conv_id.as_deref() != Some(conv_id) {
        return;
    }
    let Some(item) = app.queue_panel.queue.running_item().cloned() else {
        return;
    };
    let pos = app.queue_panel.queue.position(&item.id).unwrap_or(0);
    app.queue_panel.queue.finish_item(
        &item.id,
        ItemState::Cancelled,
        Some("stopped by the user (forced)".to_string()),
        now_ms(),
    );
    app.queue_panel.queue.running = false;
    app.queue_panel
        .set_notice(format!("Queue paused after #{pos}: stopped by the user"), true);
    save(app);
}

// ── Panel ────────────────────────────────────────────────────────────

pub(super) fn open_panel(app: &mut App) {
    app.panel_visible.side_panel = true;
    app.side_panel = SidePanelMode::Queue;
    app.focus = Focus::SidePanel;
}

pub(super) fn handle_action(app: &mut App, action: Action) {
    if app.queue_panel.focus == QueueFocus::Input {
        handle_input(app, action);
    } else {
        handle_list(app, action);
    }
}

/// `Esc` steps back one level. Returns whether it did anything.
pub(super) fn handle_escape(app: &mut App) -> bool {
    let panel = &mut app.queue_panel;
    if panel.prompt.autocomplete.is_open() {
        panel.prompt.autocomplete.reset();
        return true;
    }
    if panel.confirm_delete.take().is_some() {
        return true;
    }
    if panel.editing.take().is_some() {
        panel.prompt.input.clear();
        panel.focus = QueueFocus::List;
        panel.set_notice("Edit cancelled", false);
        return true;
    }
    if panel.focus == QueueFocus::Input {
        panel.focus = QueueFocus::List;
        return true;
    }
    false
}

/// Text pasted while the panel has the keyboard goes into the box.
pub(super) fn handle_paste(app: &mut App, text: &str) {
    app.queue_panel.focus = QueueFocus::Input;
    app.queue_panel.prompt.insert_str(text);
    refresh_autocomplete(app);
}

/// `Alt+Up/Down`: size the prompt box.
pub(super) fn resize_prompt(app: &mut App, resize: fn(u16) -> u16) {
    app.queue_panel.prompt_rows = resize(app.queue_panel.prompt_rows);
}

/// One wheel step over the panel moves the list selection.
pub(super) fn scroll_wheel(app: &mut App, up: bool) {
    move_selection(app, if up { -1 } else { 1 });
}

/// A click selects a list row, or puts the caret in the box.
pub(super) fn click(app: &mut App, col: u16, row: u16) {
    let panel = &mut app.queue_panel;
    if let Some(index) = panel.item_at(col, row) {
        panel.selected = index;
        panel.focus = QueueFocus::List;
        return;
    }
    if panel.prompt.area.is_some_and(|a| a.contains((col, row).into())) {
        panel.focus = QueueFocus::Input;
        panel.prompt.start_drag(col, row);
        panel.prompt.end_drag();
    }
}

fn move_selection(app: &mut App, delta: isize) {
    let panel = &mut app.queue_panel;
    let n = panel.queue.items.len();
    if n == 0 {
        return;
    }
    let next = (panel.selected as isize + delta).clamp(0, n as isize - 1);
    panel.selected = next as usize;
}

fn handle_list(app: &mut App, action: Action) {
    if action != Action::InsertChar('d') {
        app.queue_panel.confirm_delete = None;
    }
    match action {
        Action::CursorUp | Action::InsertChar('k') => move_selection(app, -1),
        Action::CursorDown | Action::InsertChar('j') => move_selection(app, 1),
        Action::PageUp => move_selection(app, -10),
        Action::PageDown => move_selection(app, 10),
        Action::Home => app.queue_panel.selected = 0,
        Action::End => {
            app.queue_panel.selected = app.queue_panel.queue.items.len().saturating_sub(1);
        }
        Action::Tab | Action::InsertChar('i') | Action::InsertChar('a') => {
            app.queue_panel.focus = QueueFocus::Input;
        }
        Action::Enter | Action::InsertChar('e') => edit_selected(app),
        Action::InsertChar('d') | Action::Delete => delete_selected(app),
        Action::InsertChar('s') | Action::InsertChar(' ') => toggle_running(app),
        Action::InsertChar('v') => open_reviews(app),
        Action::Paste => {
            let text = app.get_clipboard();
            if !text.is_empty() {
                handle_paste(app, &text);
            }
        }
        _ => {}
    }
}

fn edit_selected(app: &mut App) {
    let Some(item) = app.queue_panel.selected_item().cloned() else {
        return;
    };
    let pos = app.queue_panel.selected + 1;
    if item.state != ItemState::Waiting {
        app.queue_panel
            .set_notice(format!("#{pos} has already run — only waiting items can be edited"), true);
        return;
    }
    let panel = &mut app.queue_panel;
    panel.editing = Some(item.id);
    panel.prompt.input = crate::widgets::text_input::TextInput::with_text(item.text);
    panel.prompt.autocomplete.reset();
    panel.focus = QueueFocus::Input;
}

fn delete_selected(app: &mut App) {
    let Some(item) = app.queue_panel.selected_item().cloned() else {
        return;
    };
    let pos = app.queue_panel.selected + 1;
    if item.state == ItemState::Running {
        app.queue_panel.set_notice(
            format!("#{pos} is running — stop its turn first (Ctrl+C in the {QUEUE_TAB_TITLE} tab)"),
            true,
        );
        return;
    }
    if app.queue_panel.confirm_delete.as_deref() != Some(item.id.as_str()) {
        app.queue_panel.confirm_delete = Some(item.id);
        return;
    }
    app.queue_panel.confirm_delete = None;
    match app.queue_panel.queue.remove(&item.id) {
        Ok(removed) => {
            // Its block is no longer listed: normal retention applies again.
            if let Some(turn_id) = removed.turn_id.as_deref() {
                app.turn_capture.unpin_turn(turn_id);
            }
            let panel = &mut app.queue_panel;
            if panel.editing.as_deref() == Some(item.id.as_str()) {
                panel.editing = None;
                panel.prompt.input.clear();
            }
            panel.clamp_selection();
            panel.set_notice(format!("Deleted #{pos}"), false);
            save(app);
        }
        Err(e) => app.queue_panel.set_notice(e.to_string(), true),
    }
}

fn toggle_running(app: &mut App) {
    if !app.queue_panel.usable() {
        app.queue_panel.set_notice("The queue is not available", true);
        return;
    }
    let q = &mut app.queue_panel.queue;
    q.running = !q.running;
    let notice = match (q.running, q.running_item().is_some(), q.waiting_count()) {
        (true, _, 0) => "Queue running — new items start as you add them".to_string(),
        (true, _, n) => format!("Queue running · {n} waiting"),
        (false, true, _) => "Queue paused — the running item finishes first".to_string(),
        (false, false, _) => "Queue paused".to_string(),
    };
    app.queue_panel.set_notice(notice, false);
    save(app);
}

/// `v`: the TURN REVIEW of the queue's newest open block. Rejects go newest
/// first, so that is where deciding starts; `Tab` there reaches the others.
fn open_reviews(app: &mut App) {
    // Same order as the newest-first reject rule: end time, then list index.
    let newest = app
        .pending_turn_reviews
        .iter()
        .enumerate()
        .filter(|(_, r)| is_queue_turn(app, &r.set.turn_id))
        .max_by_key(|(i, r)| (r.set.ended_at_ms, *i))
        .map(|(i, _)| i);
    match newest {
        Some(index) => super::turn_review::open_at(app, index),
        None => app.queue_panel.set_notice("No queue review is open", false),
    }
}

/// Add the box's text as a new item, or save the item being edited.
fn submit(app: &mut App) {
    if !app.queue_panel.usable() {
        app.queue_panel.set_notice("The queue is not available", true);
        return;
    }
    let text = app.queue_panel.prompt.input.text.clone();
    if text.trim().is_empty() {
        return;
    }
    match app.queue_panel.editing.clone() {
        Some(id) => {
            let pos = app.queue_panel.queue.position(&id).unwrap_or(0);
            match app.queue_panel.queue.edit(&id, &text) {
                Ok(()) => {
                    let panel = &mut app.queue_panel;
                    panel.editing = None;
                    panel.prompt.input.clear();
                    panel.focus = QueueFocus::List;
                    panel.set_notice(format!("Saved #{pos}"), false);
                }
                Err(e) => {
                    // It started (or went) while being edited: keep the text,
                    // and let Enter add it as a new item instead.
                    app.queue_panel.editing = None;
                    app.queue_panel
                        .set_notice(format!("{e} — Enter adds the text as a new item"), true);
                    return;
                }
            }
        }
        None => match app.queue_panel.queue.add(&text, now_ms()) {
            Ok(id) => {
                let panel = &mut app.queue_panel;
                let pos = panel.queue.position(&id).unwrap_or(0);
                panel.prompt.input.clear();
                panel.prompt.autocomplete.reset();
                panel.selected = pos.saturating_sub(1);
                let tail = if panel.queue.running {
                    ""
                } else {
                    " · s (in the list) starts the queue"
                };
                panel.set_notice(format!("Added #{pos}{tail}"), false);
            }
            Err(e) => {
                app.queue_panel.set_notice(e.to_string(), true);
                return;
            }
        },
    }
    save(app);
}

/// Fill the box's open popup (`@file` / `$skill`), skills ranked for the
/// queue's project.
fn refresh_autocomplete(app: &mut App) {
    let prompt = &app.queue_panel.prompt;
    if !prompt.autocomplete.active {
        return;
    }
    let wants_files = prompt.autocomplete.mode == AutocompleteMode::FileRef;
    if wants_files {
        let query = prompt.autocomplete.query.clone();
        completion::ensure_list(app, CompletionSource::WORKSPACE_FILES, &query);
    }
    let catalog = Arc::clone(&app.skill_catalog);
    let repo = app
        .queue_panel
        .root
        .as_deref()
        .map(gaviero_core::memory::scope::hash_path);
    let prompt = &mut app.queue_panel.prompt;
    if wants_files {
        prompt_input::set_file_matches(&mut prompt.autocomplete, app.completion_list.paths());
    } else {
        prompt_input::set_skill_matches(&mut prompt.autocomplete, &catalog, repo.as_deref());
    }
}

/// Keys while the box has the keyboard, matching the chat's box.
fn handle_input(app: &mut App, action: Action) {
    match action {
        Action::Paste => {
            app.clear_windows_ctrl_v_pending();
            let text = app.get_clipboard();
            if !text.is_empty() && !super::editing::should_skip_duplicate_text_paste(app) {
                app.queue_panel.prompt.insert_str(&text);
                super::editing::note_text_paste(app);
                refresh_autocomplete(app);
            }
            return;
        }
        Action::Copy => {
            let prompt = &mut app.queue_panel.prompt;
            let selected = prompt.input.selected_text().map(str::to_owned);
            prompt.input.sel_anchor = None;
            if let Some(text) = selected {
                app.set_clipboard(&text);
            }
            return;
        }
        _ => {}
    }
    let popup_open = app.queue_panel.prompt.autocomplete.is_open();
    let prompt = &mut app.queue_panel.prompt;
    let mut refresh = false;
    match action {
        Action::Tab | Action::Enter if popup_open => prompt.accept_autocomplete(),
        Action::CursorUp if popup_open => prompt.autocomplete.select_previous(),
        Action::CursorDown if popup_open => prompt.autocomplete.select_next(),
        Action::PageUp if popup_open => prompt
            .autocomplete
            .move_selection(-(prompt_input::POPUP_ROWS as isize)),
        Action::PageDown if popup_open => prompt
            .autocomplete
            .move_selection(prompt_input::POPUP_ROWS as isize),
        Action::Enter => {
            submit(app);
            return;
        }
        Action::Tab => {
            app.queue_panel.focus = QueueFocus::List;
            return;
        }
        Action::CursorUp => {
            // Up from the top row moves to the list, as in the chat.
            if !prompt.cursor_up() {
                app.queue_panel.focus = QueueFocus::List;
            }
            return;
        }
        Action::CursorDown => {
            prompt.cursor_down();
            return;
        }
        Action::AltEnter => prompt.insert_char('\n'),
        Action::InsertChar(ch) => {
            prompt.insert_char(ch);
            refresh = true;
        }
        Action::Backspace => {
            prompt.backspace();
            refresh = true;
        }
        Action::DeleteWordBack => {
            prompt.delete_word_back();
            refresh = true;
        }
        Action::Delete => prompt.input.delete(),
        Action::Undo => prompt.input.undo(),
        Action::Redo => prompt.input.redo(),
        Action::SelectAll => prompt.input.select_all(),
        Action::CursorLeft => prompt.input.move_left(),
        Action::CursorRight => prompt.input.move_right(),
        Action::WordLeft => prompt.input.move_word_left(),
        Action::WordRight => prompt.input.move_word_right(),
        Action::SelectLeft => prompt.input.select_left(),
        Action::SelectRight => prompt.input.select_right(),
        Action::SelectWordLeft => prompt.input.select_word_left(),
        Action::SelectWordRight => prompt.input.select_word_right(),
        Action::SelectUp => prompt.select_up(),
        Action::SelectDown => prompt.select_down(),
        Action::Home => prompt.input.move_home(),
        Action::End => prompt.input.move_end(),
        Action::PageUp => prompt.scroll_by(-10),
        Action::PageDown => prompt.scroll_by(10),
        _ => return,
    }
    if refresh {
        refresh_autocomplete(app);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gaviero_core::prompt_queue::PromptQueue;

    struct Fixture {
        dir: tempfile::TempDir,
        app: App,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join(".gaviero")).unwrap();
            std::fs::write(dir.path().join(".gaviero/settings.json"), "{}").unwrap();
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let app = App::new(Workspace::single_folder(dir.path().to_path_buf()), tx);
            Self { dir, app }
        }

        fn add(&mut self, text: &str) -> String {
            self.app.queue_panel.queue.add(text, 1).unwrap()
        }

        fn tick(&mut self) {
            self.app.handle_event(Event::Tick);
        }

        fn state(&self, id: &str) -> ItemState {
            self.app.queue_panel.queue.get(id).unwrap().state
        }

        fn saved(&self) -> PromptQueue {
            PromptQueue::load(self.dir.path()).unwrap()
        }

        /// `id` running as turn `turn_id`, as if dispatched.
        fn running(&mut self, id: &str, turn_id: &str) {
            self.app.queue_panel.queue.running = true;
            self.app
                .queue_panel
                .queue
                .start_item(id, Some(turn_id.to_string()), 2);
        }

        fn finished(&mut self, turn_id: &str, cancelled: bool, error: Option<&str>, capture_failed: bool) {
            self.app.handle_event(Event::AgentTurnFinished {
                conv_id: "elsewhere".into(),
                turn_id: turn_id.into(),
                cancelled,
                error: error.map(str::to_string),
                proposal_count: 0,
                capture_failed,
            });
        }

        fn key(&mut self, action: Action) {
            handle_action(&mut self.app, action);
        }

        fn type_text(&mut self, text: &str) {
            for ch in text.chars() {
                self.key(Action::InsertChar(ch));
            }
        }
    }

    #[test]
    fn reset_items_apply_at_once_in_a_queue_tab_that_opens_in_the_background() {
        let mut f = Fixture::new();
        let active_before = f.app.chat_state.active_conversation_id().to_string();
        f.app.chat_state.text_input.text = "my draft".into();
        let a = f.add("/reset");
        let b = f.add(" /reset ");
        f.app.queue_panel.queue.running = true;
        f.tick();

        assert_eq!((f.state(&a), f.state(&b)), (ItemState::Done, ItemState::Done));
        let conv_id = f.app.queue_panel.queue.conv_id.clone().expect("a queue tab");
        let idx = f.app.chat_state.find_conv_idx(&conv_id).unwrap();
        assert_eq!(f.app.chat_state.conversations[idx].title, QUEUE_TAB_TITLE);
        assert_eq!(f.app.chat_state.active_conversation_id(), active_before, "no tab switch");
        assert_eq!(f.app.chat_state.text_input.text, "my draft", "the draft is kept");
        assert!(f.app.queue_panel.queue.running, "an empty running queue stays running");
        let saved = f.saved();
        assert_eq!(saved.conv_id.as_deref(), Some(conv_id.as_str()));
        assert_eq!(saved.get(&a).unwrap().state, ItemState::Done);
        assert!(!saved.running, "read back paused");
    }

    #[test]
    fn nothing_starts_while_paused_or_while_the_window_is_busy() {
        let mut f = Fixture::new();
        let a = f.add("/reset");
        f.tick();
        assert_eq!(f.state(&a), ItemState::Waiting, "paused");

        f.app.queue_panel.queue.running = true;
        f.app.chat_state.conversations[0].is_streaming = true;
        f.tick();
        assert_eq!(f.state(&a), ItemState::Waiting, "another chat is working");

        f.app.chat_state.conversations[0].is_streaming = false;
        f.app.swarm_dashboard.running = true;
        f.tick();
        assert_eq!(f.state(&a), ItemState::Waiting, "a SWARM run is working");

        f.app.swarm_dashboard.running = false;
        f.tick();
        assert_eq!(f.state(&a), ItemState::Done);
    }

    #[test]
    fn a_running_queue_item_blocks_the_next_one() {
        let mut f = Fixture::new();
        let a = f.add("first");
        let b = f.add("/reset");
        f.running(&a, "t-a");
        f.tick();
        assert_eq!(f.state(&b), ItemState::Waiting);
        assert!(has_work(&f.app));
        assert!(super::super::restart::running_task(&f.app).is_some(), "counts as an agent");
    }

    #[test]
    fn a_normal_end_finishes_the_item_and_the_next_one_follows() {
        let mut f = Fixture::new();
        let a = f.add("first");
        let b = f.add("/reset");
        f.running(&a, "t-a");
        f.finished("t-a", false, None, false);
        assert_eq!(f.state(&a), ItemState::Done);
        assert_eq!(f.state(&b), ItemState::Done, "the pump ran the next item");
        assert!(f.app.queue_panel.queue.running);
        assert_eq!(
            f.saved().get(&a).unwrap().turn_id.as_deref(),
            Some("t-a"),
            "the block keeps its turn id"
        );
        assert!(!has_work(&f.app), "nothing left");
    }

    #[test]
    fn cancelled_failed_or_uncaptured_turns_pause_the_queue() {
        for (cancelled, error, capture_failed, state) in [
            (true, None, false, ItemState::Cancelled),
            (false, Some("boom"), false, ItemState::Failed),
            (false, None, true, ItemState::Done),
        ] {
            let mut f = Fixture::new();
            let a = f.add("first");
            let b = f.add("/reset");
            f.running(&a, "t-a");
            f.finished("t-a", cancelled, error, capture_failed);
            assert_eq!(f.state(&a), state);
            assert!(!f.app.queue_panel.queue.running, "paused");
            assert_eq!(f.state(&b), ItemState::Waiting, "the rest waits");
            let (notice, problem) = f.app.queue_panel.notice.clone().unwrap();
            assert!(problem && notice.contains("Queue paused after #1"), "{notice}");
            if let Some(e) = error {
                assert_eq!(f.app.queue_panel.queue.get(&a).unwrap().note.as_deref(), Some(e));
            }
        }
    }

    #[test]
    fn other_turns_ending_leave_the_queue_alone() {
        let mut f = Fixture::new();
        let a = f.add("first");
        f.running(&a, "t-a");
        f.finished("t-other", true, None, false);
        assert_eq!(f.state(&a), ItemState::Running);
        assert!(f.app.queue_panel.queue.running);
    }

    #[test]
    fn a_forced_abort_of_the_queue_tab_cancels_its_item() {
        let mut f = Fixture::new();
        let a = f.add("first");
        f.app.queue_panel.queue.conv_id = Some("cq".into());
        f.running(&a, "t-a");
        on_turn_aborted(&mut f.app, "someone-else");
        assert_eq!(f.state(&a), ItemState::Running);
        on_turn_aborted(&mut f.app, "cq");
        assert_eq!(f.state(&a), ItemState::Cancelled);
        assert!(!f.app.queue_panel.queue.running);
    }

    #[test]
    fn the_panel_adds_edits_and_deletes_items() {
        let mut f = Fixture::new();
        open_panel(&mut f.app);
        assert_eq!(f.app.side_panel, SidePanelMode::Queue);
        f.type_text("fix the bug");
        f.key(Action::Enter);
        f.type_text("write tests");
        f.key(Action::Enter);
        let texts: Vec<&str> = f.app.queue_panel.queue.items.iter().map(|i| i.text.as_str()).collect();
        assert_eq!(texts, ["fix the bug", "write tests"]);
        assert_eq!(f.saved().items.len(), 2, "saved on every change");
        assert!(f.app.queue_panel.prompt.input.text.is_empty());

        // Edit #1 from the list.
        f.key(Action::Tab);
        assert_eq!(f.app.queue_panel.focus, QueueFocus::List);
        f.key(Action::Home);
        f.key(Action::InsertChar('e'));
        assert_eq!(f.app.queue_panel.prompt.input.text, "fix the bug");
        f.key(Action::End);
        f.type_text(" now");
        f.key(Action::Enter);
        assert_eq!(f.app.queue_panel.queue.items[0].text, "fix the bug now");

        // Esc drops an edit without saving it.
        f.key(Action::InsertChar('e'));
        f.type_text("!!");
        assert!(handle_escape(&mut f.app));
        assert_eq!(f.app.queue_panel.queue.items[0].text, "fix the bug now");
        assert!(f.app.queue_panel.editing.is_none());

        // Deleting takes two presses; another key in between disarms it.
        f.key(Action::InsertChar('d'));
        f.key(Action::InsertChar('j'));
        f.key(Action::InsertChar('d'));
        assert_eq!(f.app.queue_panel.queue.items.len(), 2);
        f.key(Action::InsertChar('d'));
        assert_eq!(f.app.queue_panel.queue.items.len(), 1);
        assert_eq!(f.saved().items.len(), 1);
    }

    #[test]
    fn started_items_cannot_be_edited_and_a_running_one_not_deleted() {
        let mut f = Fixture::new();
        let a = f.add("first");
        f.running(&a, "t-a");
        f.app.queue_panel.focus = QueueFocus::List;
        f.key(Action::InsertChar('e'));
        assert!(f.app.queue_panel.editing.is_none());
        f.key(Action::InsertChar('d'));
        f.key(Action::InsertChar('d'));
        assert_eq!(f.app.queue_panel.queue.items.len(), 1);
        assert!(f.app.queue_panel.notice.as_ref().unwrap().0.contains("is running"));
    }

    #[test]
    fn deleting_a_finished_item_unpins_its_block() {
        let mut f = Fixture::new();
        let a = f.add("first");
        f.running(&a, "t-a");
        f.app.turn_capture.pin_turn("t-a").unwrap();
        f.finished("t-a", false, None, false);
        let marker = f.dir.path().join(".gaviero/turns/pinned/t-a");
        assert!(marker.exists());
        f.app.queue_panel.focus = QueueFocus::List;
        f.key(Action::InsertChar('d'));
        f.key(Action::InsertChar('d'));
        assert!(f.app.queue_panel.queue.items.is_empty());
        assert!(!marker.exists());
    }

    #[test]
    fn s_starts_and_pauses_and_the_choice_is_saved() {
        let mut f = Fixture::new();
        f.add("/reset");
        f.add("/reset");
        f.app.queue_panel.focus = QueueFocus::List;
        f.app.queue_panel.queue.conv_id = None;
        // Paused right after loading, so `s` runs it; the pump then drains it.
        handle_action(&mut f.app, Action::InsertChar('s'));
        assert!(f.app.queue_panel.queue.running);
        f.tick();
        assert_eq!(f.app.queue_panel.queue.waiting_count(), 0);
        handle_action(&mut f.app, Action::InsertChar('s'));
        assert!(!f.app.queue_panel.queue.running);
    }

    #[test]
    fn an_unreadable_queue_file_is_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = PromptQueue::path(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ broken").unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(Workspace::single_folder(dir.path().to_path_buf()), tx);
        assert!(app.queue_panel.load_error.is_some());
        app.queue_panel.prompt.input.text = "x".into();
        submit(&mut app);
        assert!(app.queue_panel.queue.items.is_empty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ broken");
    }

    /// An Ollama that answers every chat with `reply` and reports each
    /// request body.
    fn fake_ollama(reply: &'static str) -> (String, std::sync::mpsc::Receiver<String>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (seen_tx, seen_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut content_length = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let line = line.trim_end();
                    if line.is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        content_length = value.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; content_length];
                let _ = reader.read_exact(&mut body);
                let _ = seen_tx.send(String::from_utf8_lossy(&body).to_string());
                let chunk = serde_json::json!({
                    "model": "qwen",
                    "message": {"role": "assistant", "content": reply},
                    "done": false
                });
                let done = serde_json::json!({"model": "qwen", "done": true});
                let body = format!("{chunk}\n{done}\n");
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (format!("http://{addr}"), seen_rx)
    }

    /// The whole path: real dispatch, real turn tasks, real turn ends.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn items_run_one_after_another_as_tagged_turns_of_the_queue_tab() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".gaviero")).unwrap();
        std::fs::write(dir.path().join(".gaviero/settings.json"), "{}").unwrap();
        let (url, seen) = fake_ollama("ok, done");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(Workspace::single_folder(dir.path().to_path_buf()), tx);
        app.chat_state.agent_settings.model = "ollama:qwen".into();
        app.chat_state.agent_settings.ollama_base_url = url;
        let a = app.queue_panel.queue.add("first queued prompt", 1).unwrap();
        let r = app.queue_panel.queue.add("/reset", 1).unwrap();
        let b = app.queue_panel.queue.add("second queued prompt", 1).unwrap();
        app.queue_panel.queue.running = true;
        app.handle_event(Event::Tick);
        assert_eq!(app.queue_panel.queue.get(&a).unwrap().state, ItemState::Running);
        assert_eq!(app.queue_panel.queue.get(&b).unwrap().state, ItemState::Waiting);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let mut overlapped = false;
        while app.queue_panel.queue.items.iter().any(|i| !i.state.is_finished()) {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            match tokio::time::timeout(left, rx.recv()).await {
                Ok(Some(event)) => app.handle_event(event),
                _ => panic!("queue did not finish: {:?}", app.queue_panel.queue.items),
            }
            let running = app
                .queue_panel
                .queue
                .items
                .iter()
                .filter(|i| i.state == ItemState::Running)
                .count();
            overlapped |= running > 1;
        }
        assert!(!overlapped, "never two items at once");
        let q = &app.queue_panel.queue;
        for id in [&a, &r, &b] {
            assert_eq!(q.get(id).unwrap().state, ItemState::Done, "{:?}", q.get(id));
        }
        let (ta, tb) = (
            q.get(&a).unwrap().turn_id.clone().unwrap(),
            q.get(&b).unwrap().turn_id.clone().unwrap(),
        );
        assert_ne!(ta, tb);
        assert!(q.get(&r).unwrap().turn_id.is_none(), "a /reset is not a turn");

        // One request per prompt, in order.
        let first = seen.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        let second = seen.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        assert!(first.contains("first queued prompt"), "{first}");
        assert!(second.contains("second queued prompt"), "{second}");
        assert!(!second.contains("first queued prompt"), "the /reset dropped the earlier turn");
        assert!(seen.try_recv().is_err());

        // Both ran in the queue tab, which is not the active one.
        let conv_id = q.conv_id.clone().unwrap();
        assert_ne!(app.chat_state.active_conversation_id(), conv_id);
        let idx = app.chat_state.find_conv_idx(&conv_id).unwrap();
        let users: Vec<&str> = app.chat_state.conversations[idx]
            .messages
            .iter()
            .filter(|m| m.role == crate::panels::agent_chat::ChatRole::User)
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(users, ["first queued prompt", "second queued prompt"]);

        // HISTORY tags each block with its item.
        let history =
            std::fs::read_to_string(dir.path().join(".gaviero/history/turns.ndjson")).unwrap();
        for (turn, item) in [(&ta, &a), (&tb, &b)] {
            assert!(
                history.lines().any(|l| l.contains(turn.as_str())
                    && l.contains("turn_start")
                    && l.contains(&format!("\"queue_item\":\"{item}\""))),
                "{turn} tagged {item}:\n{history}"
            );
        }
        // And turn capture keeps their contents while they are listed.
        for turn in [&ta, &tb] {
            assert!(dir.path().join(".gaviero/turns/pinned").join(turn).exists());
        }
        let saved = PromptQueue::load(dir.path()).unwrap();
        assert_eq!(saved.get(&b).unwrap().turn_id.as_deref(), Some(tb.as_str()));
    }

    #[test]
    fn editor_only_sessions_have_no_queue() {
        let mut f = Fixture::new();
        f.add("/reset");
        f.app.queue_panel.queue.running = true;
        f.app.enter_editor_only();
        assert!(!f.app.queue_panel.usable());
        assert!(f.app.queue_panel.queue.items.is_empty());
    }
}
