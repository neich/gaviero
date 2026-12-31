use super::*;
use super::completion::CompletionSource;

use std::path::PathBuf;

#[cfg(test)]
use crate::widgets::path_listing::display_dir_prefix;
use crate::widgets::path_listing::{ends_with_separator, is_filesystem_query, list_filesystem_entries};
pub(super) use crate::widgets::path_listing::expand_tilde;

use crate::panels::code_graph_panel::{
    EdgeRow, GraphDoc, LinkStyle, MAX_EDGE_ROWS, MAX_SYMBOL_ROWS, RefRow, SymbolRow,
};

/// Build a unique display label per root. Starts from `display_name()`; if two
/// or more roots share that label, disambiguates by appending the parent dir
/// name, then by appending the absolute path. Empty label only if the root
/// has no usable name at all (single-folder fallback case).
pub(crate) fn unique_root_labels(roots: &[(String, std::path::PathBuf)]) -> Vec<String> {
    let mut labels: Vec<String> = roots.iter().map(|(n, _)| n.clone()).collect();
    loop {
        let mut counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
        for l in &labels {
            *counts.entry(l.as_str()).or_insert(0) += 1;
        }
        let dupes: std::collections::HashSet<String> = counts
            .iter()
            .filter(|(_, c)| **c > 1)
            .map(|(l, _)| l.to_string())
            .collect();
        if dupes.is_empty() {
            break;
        }
        let mut changed = false;
        for (i, label) in labels.iter_mut().enumerate() {
            if !dupes.contains(label.as_str()) {
                continue;
            }
            let path = &roots[i].1;
            let parent = path
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str());
            if let Some(p) = parent.filter(|p| !p.is_empty()) {
                *label = format!("{}/{}", p, label);
                changed = true;
            } else {
                *label = path.to_string_lossy().to_string();
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    labels
}

fn chat_panel_content_width(app: &App) -> u16 {
    app.layout.side_panel_area.map(|a| a.width).unwrap_or(40)
}

/// Up in chat: move within wrapped/multiline input, else message history, else scroll output.
pub(super) fn handle_chat_cursor_up(app: &mut App) {
    if app.chat_state.active_conv_busy() {
        app.chat_state.scroll_chat_up();
        app.chat_state.user_scrolled_during_stream = true;
        return;
    }

    let panel_w = chat_panel_content_width(app);
    if app.chat_state.cursor_up_in_input(panel_w) {
        return;
    }

    // Starting to browse replaces the prompt, so it is only allowed from an
    // empty prompt (or while already browsing). With a draft in the box, Up on
    // the top visual row scrolls the conversation instead of discarding it.
    if !app.chat_state.can_browse_history() {
        app.chat_state.scroll_chat_up();
        return;
    }

    let before = app.chat_state.history_index;
    app.chat_state.history_up();
    if before.is_none() && app.chat_state.history_index.is_none() {
        app.chat_state.scroll_chat_up();
    }
}

/// Down in chat: move within wrapped/multiline input, else message history, else scroll output.
pub(super) fn handle_chat_cursor_down(app: &mut App) {
    if app.chat_state.active_conv_busy() {
        app.chat_state.scroll_chat_down();
        app.chat_state.user_scrolled_during_stream = true;
        return;
    }

    let panel_w = chat_panel_content_width(app);
    if app.chat_state.cursor_down_in_input(panel_w) {
        return;
    }

    if app.chat_state.history_index.is_some() {
        app.chat_state.history_down();
    } else {
        app.chat_state.scroll_chat_down();
    }
}

/// Bulk soft-delete `/forget*` variants. `/forget-history` is dispatched by an
/// earlier arm, so it is excluded here.
fn is_bulk_forget_command(t: &str) -> bool {
    t.starts_with("/forget-scope")
        || t.starts_with("/forget-type")
        || t.starts_with("/forget-source")
        || (t.starts_with("/forget") && !t.starts_with("/forget-history"))
}

fn is_mcp_command(t: &str) -> bool {
    t == "/mcp" || t.starts_with("/mcp ")
}

/// `/settings` or `/settings <layer>` — not a longer command name.
fn is_settings_command(t: &str) -> bool {
    t == "/settings" || t.starts_with("/settings ")
}

/// Enter on an agent question: stop typing an answer, then send the answers
/// when every question has one, else move to the next question without one.
fn submit_or_next_question(app: &mut App) {
    app.chat_state.ask_stop_typing();
    if app.chat_state.active_ask_is_answered() {
        crate::app::remote::desktop_answer_active_permission(app, true);
    } else {
        app.chat_state.ask_focus_next_unanswered();
        app.status_message = Some((
            "Pick an option or type your own answer for each question, then Enter".into(),
            std::time::Instant::now(),
        ));
    }
}

pub(super) fn handle_chat_action(app: &mut App, action: Action) {
    // Only clear the output text selection on non-selection keypresses.
    // SelectUp/SelectDown extend it; Copy reads it.
    let is_selection_action = matches!(
        action,
        Action::SelectUp
            | Action::SelectDown
            | Action::SelectLeft
            | Action::SelectRight
            | Action::SelectWordLeft
            | Action::SelectWordRight
            | Action::Copy
    );
    let had_output_selection = app.chat_state.has_text_selection();
    if !is_selection_action {
        app.chat_state.clear_text_selection();
    }

    if app.chat_state.renaming {
        match action {
            Action::Enter => app.chat_state.confirm_rename(),
            Action::Quit | Action::Escape => app.chat_state.cancel_rename(),
            Action::InsertChar(ch) => app.chat_state.insert_char(ch),
            Action::Backspace => app.chat_state.backspace(),
            Action::Delete => app.chat_state.text_input.delete(),
            Action::CursorLeft => app.chat_state.text_input.move_left(),
            Action::CursorRight => app.chat_state.text_input.move_right(),
            Action::Home => app.chat_state.text_input.move_home(),
            Action::End => app.chat_state.text_input.move_end(),
            _ => {}
        }
        return;
    }

    if app.chat_state.active_conv_pending_permission() {
        // The request text is word-wrapped; PgUp/PgDn reach what the overlay
        // could not grow enough to show. Same keys in both modes.
        if matches!(action, Action::PageUp | Action::PageDown) {
            let width = chat_panel_content_width(app).saturating_sub(2) as usize;
            let delta = if action == Action::PageUp { -3 } else { 3 };
            app.chat_state.scroll_pending_permission(delta, width);
            return;
        }

        let is_ask = app
            .chat_state
            .active_conversation()
            .pending_permission
            .as_ref()
            .map(|p| p.is_ask_user_question())
            .unwrap_or(false);
        if is_ask && app.chat_state.ask_is_typing() {
            // The user's own answer has the keyboard: every character is
            // text, digits and `n` included.
            match action {
                Action::Enter => submit_or_next_question(app),
                Action::Escape => app.chat_state.ask_stop_typing(),
                Action::CursorDown | Action::Tab => app.chat_state.ask_next_question(),
                Action::CursorUp => app.chat_state.ask_prev_question(),
                Action::Quit => {
                    crate::app::remote::desktop_answer_active_permission(app, false);
                }
                other => {
                    if let Some(input) = app.chat_state.ask_typing_input() {
                        match other {
                            Action::InsertChar(c) => input.insert_char(c),
                            Action::Backspace => input.backspace(),
                            Action::Delete => input.delete(),
                            Action::DeleteWordBack => input.delete_word_back(),
                            Action::CursorLeft => input.move_left(),
                            Action::CursorRight => input.move_right(),
                            Action::Home => input.move_home(),
                            Action::End => input.move_end(),
                            _ => {}
                        }
                    }
                }
            }
        } else if is_ask {
            match action {
                Action::InsertChar(c) if c.is_ascii_digit() => {
                    let digit = c.to_digit(10).unwrap_or(0) as u8;
                    app.chat_state.ask_toggle_option(digit);
                }
                Action::CursorDown | Action::Tab => {
                    app.chat_state.ask_next_question();
                }
                Action::CursorUp => {
                    app.chat_state.ask_prev_question();
                }
                Action::Enter => submit_or_next_question(app),
                Action::InsertChar('n') | Action::InsertChar('N') | Action::Quit => {
                    crate::app::remote::desktop_answer_active_permission(app, false);
                }
                _ => {}
            }
        } else {
            match action {
                Action::InsertChar('y') | Action::InsertChar('Y') => {
                    crate::app::remote::desktop_answer_active_permission(app, true);
                }
                // `a`: allow this tool for the rest of the conversation;
                // `A`: every tool of its MCP server. No-op when the overlay
                // doesn't offer it (shell / generic prompts).
                Action::InsertChar(c @ ('a' | 'A')) => {
                    if let Some(rule) = app.chat_state.grant_active_permission_for_session(c == 'A')
                    {
                        crate::app::remote::desktop_answer_active_permission(app, true);
                        app.status_message = Some((
                            format!("Allowed for this session: {rule} (/permissions to review)"),
                            std::time::Instant::now(),
                        ));
                    }
                }
                // `p`: allow this and every later request until the next
                // prompt is sent — shell commands included.
                Action::InsertChar('p') | Action::InsertChar('P') => {
                    if app.chat_state.grant_active_permission_for_turn_all() {
                        crate::app::remote::desktop_answer_active_permission(app, true);
                        app.status_message = Some((
                            "All permissions allowed until the next prompt \
                             (/permissions clear revokes)"
                                .into(),
                            std::time::Instant::now(),
                        ));
                    }
                }
                Action::InsertChar('n') | Action::InsertChar('N') | Action::Quit => {
                    crate::app::remote::desktop_answer_active_permission(app, false);
                }
                _ => {}
            }
        }
        return;
    }

    if app.chat_state.browse_mode {
        match action {
            Action::CursorUp => app.chat_state.browse_up(),
            Action::CursorDown => app.chat_state.browse_down(),
            // Open / close the message's long tool-call markers.
            Action::CursorRight | Action::CursorLeft => {
                let open = action == Action::CursorRight;
                let msg = app.chat_state.browsed_msg;
                let n = app.chat_state.set_markers_open(msg, open);
                let note = match (n, open) {
                    (0, _) => "No long tool call to open or close in this message".to_string(),
                    (n, true) => format!("Opened {n} long tool call{}", if n == 1 { "" } else { "s" }),
                    (n, false) => format!("Closed {n} long tool call{}", if n == 1 { "" } else { "s" }),
                };
                app.status_message = Some((note, std::time::Instant::now()));
            }
            // Mark the exchange under the cursor to carry over on /handoff.
            Action::InsertChar(' ') => {
                let idx = app.chat_state.active_conv;
                let msg = app.chat_state.browsed_msg;
                if let Some(kept) = app.chat_state.conversations[idx].toggle_keep_exchange(msg) {
                    let note = if kept {
                        "Exchange kept — /handoff carries it here, /handoff to <tab|new> elsewhere"
                    } else {
                        "Exchange no longer kept"
                    };
                    app.status_message = Some((note.to_string(), std::time::Instant::now()));
                }
            }
            Action::Copy => {
                if let Some(text) = app.chat_state.browsed_message_content() {
                    app.set_clipboard(&text);
                }
                app.chat_state.exit_browse_mode();
            }
            Action::Quit | Action::Escape | Action::Enter => {
                app.chat_state.exit_browse_mode();
            }
            _ => {
                app.chat_state.exit_browse_mode();
                app.handle_chat_action(action);
                return;
            }
        }
        return;
    }

    let ac_active =
        app.chat_state.autocomplete.active && !app.chat_state.autocomplete.matches.is_empty();

    match action {
        Action::Rename => {
            app.chat_state.start_rename();
        }
        Action::Tab | Action::Enter if ac_active => {
            app.chat_state.accept_autocomplete();
            app.chat_state.reopen_for_models();
            app.refresh_chat_autocomplete();
        }
        Action::CursorUp if ac_active => {
            app.chat_state.autocomplete_up();
        }
        Action::CursorDown if ac_active => {
            app.chat_state.autocomplete_down();
        }
        Action::PageUp if ac_active => {
            let page = crate::widgets::prompt_input::POPUP_ROWS as isize;
            app.chat_state.autocomplete.move_selection(-page);
        }
        Action::PageDown if ac_active => {
            let page = crate::widgets::prompt_input::POPUP_ROWS as isize;
            app.chat_state.autocomplete.move_selection(page);
        }
        Action::Quit | Action::Escape if ac_active => {
            app.chat_state.autocomplete.reset();
        }
        Action::Enter => {
            if !app.chat_state.text_input.text.is_empty() && !app.chat_state.active_conv_busy() {
                if app.batch_review.is_some() {
                    app.status_message = Some((
                        "Exit review first (f: apply, Esc: discard)".to_string(),
                        std::time::Instant::now(),
                    ));
                    return;
                }

                app.chat_state.scroll_pinned_to_bottom = true;

                if app
                    .chat_state
                    .text_input
                    .text
                    .trim()
                    .starts_with("/remember")
                {
                    app.handle_remember_command();
                } else if app.chat_state.text_input.text.split_whitespace().next()
                    == Some("/add-dir")
                {
                    // First-token match: `/add-dirx` stays an unknown command.
                    app.handle_add_dir_command();
                } else if app.chat_state.text_input.text.split_whitespace().next()
                    == Some("/remove-dir")
                {
                    app.handle_remove_dir_command();
                } else if app.chat_state.text_input.text.trim().starts_with("/attach") {
                    app.handle_attach_command();
                } else if app.chat_state.text_input.text.trim().starts_with("/detach") {
                    app.handle_detach_command();
                } else if app
                    .chat_state
                    .text_input
                    .text
                    .trim()
                    .starts_with("/reembed")
                {
                    app.handle_reembed_command();
                } else if app
                    .chat_state
                    .text_input
                    .text
                    .trim()
                    .starts_with("/consolidate-session")
                {
                    app.handle_consolidate_session_command();
                } else if app
                    .chat_state
                    .text_input
                    .text
                    .trim()
                    .starts_with("/consolidate")
                {
                    app.handle_consolidate_command();
                } else if app.chat_state.text_input.text.trim().starts_with("/sleep") {
                    app.handle_sleep_command();
                } else if app
                    .chat_state
                    .text_input
                    .text
                    .trim()
                    .starts_with("/restore")
                {
                    app.handle_restore_command();
                } else if app
                    .chat_state
                    .text_input
                    .text
                    .trim()
                    .starts_with("/forget-history")
                {
                    app.handle_forget_history_command();
                } else if is_bulk_forget_command(app.chat_state.text_input.text.trim()) {
                    app.handle_forget_command();
                } else if app.chat_state.text_input.text.trim().starts_with("/skills") {
                    handle_skills_command(app);
                } else if is_settings_command(app.chat_state.text_input.text.trim()) {
                    let line = app.chat_state.text_input.text.trim().to_string();
                    app.chat_state.text_input.text.clear();
                    app.chat_state.text_input.cursor = 0;
                    super::settings_overlay::handle_settings_command(app, &line);
                } else if app.chat_state.text_input.text.trim().starts_with("/remote") {
                    let line = app.chat_state.text_input.text.trim().to_string();
                    app.chat_state.add_user_message(&line);
                    app.chat_state.text_input.text.clear();
                    app.chat_state.text_input.cursor = 0;
                    crate::app::remote_setup::handle_remote_command(app, &line);
                } else if is_mcp_command(app.chat_state.text_input.text.trim()) {
                    let line = app.chat_state.text_input.text.trim().to_string();
                    super::commands::handle_mcp_command(app, &line);
                } else if !app.chat_state.process_slash_command() {
                    app.send_chat_message();
                }
            }
        }
        Action::AltEnter => {
            app.chat_state.insert_char('\n');
        }
        Action::ToggleAutoApprove => {
            app.chat_state.toggle_auto_approve();
            let state = if app.chat_state.effective_auto_approve() {
                "ON"
            } else {
                "OFF"
            };
            app.status_message = Some((
                format!("Auto-approve: {} (next message only)", state),
                std::time::Instant::now(),
            ));
        }
        Action::InsertChar(ch) => {
            if !app.chat_state.active_conv_busy() {
                app.chat_state.insert_char(ch);
                app.refresh_chat_autocomplete();
            }
        }
        Action::Backspace => {
            app.chat_state.backspace();
            app.refresh_chat_autocomplete();
        }
        Action::Delete => {
            app.chat_state.delete();
            app.refresh_chat_autocomplete();
        }
        Action::Undo => {
            app.chat_state.undo();
            app.refresh_chat_autocomplete();
        }
        Action::Redo => {
            app.chat_state.redo();
            app.refresh_chat_autocomplete();
        }
        Action::SelectAll => app.chat_state.text_input.select_all(),
        Action::DeleteWordBack => {
            app.chat_state.delete_word_back();
            app.refresh_chat_autocomplete();
        }
        Action::CursorLeft => app.chat_state.text_input.move_left(),
        Action::CursorRight => app.chat_state.text_input.move_right(),
        Action::WordLeft => app.chat_state.text_input.move_word_left(),
        Action::WordRight => app.chat_state.text_input.move_word_right(),
        Action::SelectLeft => app.chat_state.text_input.select_left(),
        Action::SelectRight => app.chat_state.text_input.select_right(),
        Action::SelectWordLeft => app.chat_state.text_input.select_word_left(),
        Action::SelectWordRight => app.chat_state.text_input.select_word_right(),
        Action::Home => app.chat_state.text_input.move_home(),
        Action::End => app.chat_state.text_input.move_end(),
        Action::CursorUp => handle_chat_cursor_up(app),
        Action::CursorDown => handle_chat_cursor_down(app),
        Action::PageUp => {
            let panel_w = chat_panel_content_width(app);
            if !app.chat_state.active_conv_busy()
                && app.chat_state.input_overflows_viewport(panel_w)
                && app.chat_state.scroll_input_by_visual_lines(-10, panel_w)
            {
                // Prompt taller than the input box — page within it first.
            } else {
                app.chat_state.scroll_offset = app.chat_state.scroll_offset.saturating_sub(20);
                if app.chat_state.active_conv_busy() {
                    app.chat_state.user_scrolled_during_stream = true;
                }
            }
        }
        Action::PageDown => {
            let panel_w = chat_panel_content_width(app);
            if !app.chat_state.active_conv_busy()
                && app.chat_state.input_overflows_viewport(panel_w)
                && app.chat_state.scroll_input_by_visual_lines(10, panel_w)
            {
                // Prompt taller than the input box — page within it first.
            } else {
                app.chat_state.scroll_offset = app.chat_state.scroll_offset.saturating_add(20);
                if app.chat_state.active_conv_busy() {
                    app.chat_state.user_scrolled_during_stream = true;
                }
            }
        }
        Action::Quit => {
            if !app.chat_state.text_input.text.is_empty() {
                app.chat_state.text_input.clear();
                app.chat_state.autocomplete.reset();
            } else {
                app.focus = Focus::Editor;
            }
        }
        Action::Paste => {
            if !app.chat_state.active_conv_busy() {
                app.clear_windows_ctrl_v_pending();
                app.chat_paste_from_clipboard();
            }
        }
        Action::Copy => {
            if app.chat_state.active_conv_busy() {
                app.cancel_agent();
            } else if had_output_selection {
                // Copy the mouse/keyboard-selected text from the chat output
                if let Some(text) = app.chat_state.selected_chat_text() {
                    app.set_clipboard(&text);
                }
                app.chat_state.clear_text_selection();
            } else if app.chat_state.text_input.has_selection() {
                // Copy selected text from the input widget
                if let Some(text) = app
                    .chat_state
                    .text_input
                    .selected_text()
                    .map(|t| t.to_string())
                {
                    app.set_clipboard(&text);
                }
                app.chat_state.text_input.sel_anchor = None;
            } else {
                app.chat_state.enter_browse_mode();
            }
        }
        Action::SelectUp => {
            if !app.chat_state.active_conv_busy() {
                let panel_w = chat_panel_content_width(app);
                if !app.chat_state.select_up_in_input(panel_w) {
                    app.chat_state.select_up_in_output();
                }
            }
        }
        Action::SelectDown if !app.chat_state.active_conv_busy() => {
            let panel_w = chat_panel_content_width(app);
            if !app.chat_state.select_down_in_input(panel_w) {
                app.chat_state.select_down_in_output();
            }
        }
        _ => {}
    }
}

pub(super) fn handle_git_panel_action(app: &mut App, action: Action) {
    use crate::panels::git_panel::GitRegion;

    if app.git_panel.branch_picker_open {
        match action {
            Action::CursorUp | Action::InsertChar('k') => app.git_panel.branch_picker_up(),
            Action::CursorDown | Action::InsertChar('j') => app.git_panel.branch_picker_down(),
            Action::Enter => {
                if let Some(name) = app.git_panel.selected_branch_name()
                    && let Some(entry) = app.git_repos.get(app.git_panel.active_repo)
                {
                    let switched = app
                        .turn_capture
                        .host_change(|about_to_change| entry.repo.checkout(&name, about_to_change));
                    if let Err(e) = switched {
                        app.git_panel.error_message = Some(format!("{}", e));
                    }
                    app.git_panel.refresh(&entry.repo);
                }
                app.git_panel.close_branch_picker();
            }
            Action::Quit | Action::Escape => app.git_panel.close_branch_picker(),
            Action::Backspace => app.git_panel.branch_picker_backspace(),
            Action::InsertChar(ch) => app.git_panel.branch_picker_insert(ch),
            _ => {}
        }
        return;
    }

    // An error describes the last action; the next one replaces it. (With
    // no repository the message explains the empty panel: it stays.)
    if !app.git_panel.sections.is_empty() {
        app.git_panel.error_message = None;
    }
    match action {
        Action::CursorUp | Action::InsertChar('k') => app.git_panel.move_up(),
        Action::CursorDown | Action::InsertChar('j') => app.git_panel.move_down(),
        Action::Tab => app.git_panel.cycle_region(),
        Action::InsertChar('s') if app.git_panel.region != GitRegion::CommitInput => {
            if let Some(path) = app.git_panel.selected_path().map(|s| s.to_string())
                && let Some(entry) = app.git_repos.get(app.git_panel.active_repo)
            {
                if let Err(e) = entry.repo.stage_file(&path) {
                    app.git_panel.error_message = Some(format!("{}", e));
                }
                app.git_panel.refresh(&entry.repo);
            }
        }
        Action::InsertChar('u') if app.git_panel.region != GitRegion::CommitInput => {
            if let Some(path) = app.git_panel.selected_path().map(|s| s.to_string())
                && let Some(entry) = app.git_repos.get(app.git_panel.active_repo)
            {
                if let Err(e) = entry.repo.unstage_file(&path) {
                    app.git_panel.error_message = Some(format!("{}", e));
                }
                app.git_panel.refresh(&entry.repo);
            }
        }
        Action::InsertChar('d') if app.git_panel.region != GitRegion::CommitInput => {
            if let Some(path) = app.git_panel.selected_path().map(|s| s.to_string())
                && let Some(entry) = app.git_repos.get(app.git_panel.active_repo)
            {
                let discarded = app.turn_capture.host_change(|about_to_change| {
                    entry.repo.discard_changes(&path, about_to_change)
                });
                if let Err(e) = discarded {
                    app.git_panel.error_message = Some(format!("{}", e));
                }
                app.git_panel.refresh(&entry.repo);
                app.refresh_file_tree();
            }
        }
        Action::InsertChar('c') if app.git_panel.region != GitRegion::CommitInput => {
            if !app.git_panel.commit_input.is_empty() {
                if let Some(entry) = app.git_repos.get(app.git_panel.active_repo) {
                    match entry.repo.commit(&app.git_panel.commit_input.text) {
                        Ok(_) => {
                            app.git_panel.commit_input.clear();
                            app.git_panel.refresh(&entry.repo);
                            app.refresh_file_tree();
                        }
                        Err(e) => {
                            app.git_panel.error_message = Some(format!("{}", e));
                        }
                    }
                }
            } else {
                app.git_panel.region = GitRegion::CommitInput;
            }
        }
        Action::InsertChar('a') if app.git_panel.region != GitRegion::CommitInput => {
            if !app.git_panel.commit_input.is_empty()
                && let Some(entry) = app.git_repos.get(app.git_panel.active_repo)
            {
                match entry.repo.amend(&app.git_panel.commit_input.text) {
                    Ok(_) => {
                        app.git_panel.commit_input.clear();
                        app.git_panel.refresh(&entry.repo);
                    }
                    Err(e) => {
                        app.git_panel.error_message = Some(format!("{}", e));
                    }
                }
            }
        }
        Action::InsertChar(ch) if app.git_panel.region == GitRegion::CommitInput => {
            app.git_panel.commit_input.insert_char(ch);
        }
        Action::Backspace if app.git_panel.region == GitRegion::CommitInput => {
            app.git_panel.commit_input.backspace();
        }
        Action::CursorLeft if app.git_panel.region == GitRegion::CommitInput => {
            app.git_panel.commit_input.move_left();
        }
        Action::CursorRight if app.git_panel.region == GitRegion::CommitInput => {
            app.git_panel.commit_input.move_right();
        }
        Action::WordLeft if app.git_panel.region == GitRegion::CommitInput => {
            app.git_panel.commit_input.move_word_left();
        }
        Action::WordRight if app.git_panel.region == GitRegion::CommitInput => {
            app.git_panel.commit_input.move_word_right();
        }
        Action::SelectLeft if app.git_panel.region == GitRegion::CommitInput => {
            app.git_panel.commit_input.select_left();
        }
        Action::SelectRight if app.git_panel.region == GitRegion::CommitInput => {
            app.git_panel.commit_input.select_right();
        }
        Action::SelectWordLeft if app.git_panel.region == GitRegion::CommitInput => {
            app.git_panel.commit_input.select_word_left();
        }
        Action::SelectWordRight if app.git_panel.region == GitRegion::CommitInput => {
            app.git_panel.commit_input.select_word_right();
        }
        Action::Enter if app.git_panel.region == GitRegion::CommitInput => {
            if !app.git_panel.commit_input.is_empty()
                && let Some(entry) = app.git_repos.get(app.git_panel.active_repo)
            {
                match entry.repo.commit(&app.git_panel.commit_input.text) {
                    Ok(_) => {
                        app.git_panel.commit_input.clear();
                        app.git_panel.refresh(&entry.repo);
                        app.refresh_file_tree();
                    }
                    Err(e) => {
                        app.git_panel.error_message = Some(format!("{}", e));
                    }
                }
            }
        }
        Action::Enter => {
            open_selected_git_file(app);
        }
        Action::InsertChar('b') if app.git_panel.region != GitRegion::CommitInput => {
            app.git_panel.toggle_branch_picker();
        }
        // Esc closes the branch picker only: the rest clears a typed commit
        // message, which a stray Esc must not lose.
        Action::Escape if app.git_panel.branch_picker_open => app.git_panel.close_branch_picker(),
        Action::Quit => {
            if app.git_panel.branch_picker_open {
                app.git_panel.close_branch_picker();
            } else if app.git_panel.region == GitRegion::CommitInput
                && !app.git_panel.commit_input.is_empty()
            {
                app.git_panel.commit_input.clear();
            } else {
                app.focus = Focus::Editor;
            }
        }
        _ => {}
    }
}

pub(super) fn git_head_content(app: &App, rel_path: &str) -> Option<String> {
    let entry = app.git_repos.get(app.git_panel.active_repo)?;
    entry.repo.head_file_content(rel_path).ok()
}

fn canonical_or_self(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The git repositories the GIT panel offers, in folder order: for each
/// workspace folder, the repo containing it, then each repo cloned directly
/// inside it (`gaviero_core::git::discover_folder_repos`). A plain folder
/// holding several clones therefore gets one tab per clone without being
/// opened as a workspace. A repo reached from two folders is listed once.
///
/// Tab names: the folder's name for the repo containing the folder, the
/// clone's folder-relative path otherwise — prefixed with the folder name
/// when the workspace has more than one folder.
pub(super) fn scan_git_repos(workspace: &Workspace) -> Vec<GitRepoEntry> {
    let multi = workspace.folders().len() > 1;
    let mut out: Vec<GitRepoEntry> = Vec::new();
    for folder in workspace.folders() {
        let excludes = Excludes::new(&parse_exclude_patterns(workspace, Some(&folder.path)));
        let skip = |name: &str| {
            crate::event::ALWAYS_SKIP_COMPONENTS.contains(&name)
                || excludes.matches(name)
        };
        let folder_canon = canonical_or_self(&folder.path);
        for repo in gaviero_core::git::discover_folder_repos(&folder.path, skip) {
            let Some(workdir) = repo.workdir().map(canonical_or_self) else {
                continue;
            };
            if out.iter().any(|e| e.workdir == workdir) {
                continue;
            }
            let name = match workdir.strip_prefix(&folder_canon) {
                Ok(rel) if !rel.as_os_str().is_empty() => {
                    let rel = rel.to_string_lossy().replace('\\', "/");
                    if multi {
                        format!("{}/{}", folder.display_name(), rel)
                    } else {
                        rel
                    }
                }
                // The folder itself, or a repo enclosing it.
                _ => folder.display_name().to_string(),
            };
            out.push(GitRepoEntry {
                name,
                workdir,
                repo,
            });
        }
    }
    out
}

/// The repository owning `path` (the deepest working directory containing
/// it) and the `/`-separated path relative to that working directory — the
/// form libgit2 expects. `None` when no listed repo contains `path`.
pub(super) fn git_repo_for_path<'a>(
    repos: &'a [GitRepoEntry],
    path: &Path,
) -> Option<(&'a GitRepoEntry, String)> {
    let canon = std::fs::canonicalize(path).ok().or_else(|| {
        // Deleted file: canonicalize the parent and re-attach the name.
        let parent = std::fs::canonicalize(path.parent()?).ok()?;
        Some(parent.join(path.file_name()?))
    })?;
    repos
        .iter()
        .filter(|e| canon.starts_with(&e.workdir))
        .max_by_key(|e| e.workdir.components().count())
        .and_then(|e| {
            let rel = canon.strip_prefix(&e.workdir).ok()?;
            Some((e, rel.to_string_lossy().replace('\\', "/")))
        })
}

/// Re-run repo discovery (a clone added or removed since startup) and keep
/// the selection on the same repository when it still exists.
pub(super) fn rescan_git_repos(app: &mut App) {
    let active = app
        .git_repos
        .get(app.git_panel.active_repo)
        .map(|e| e.workdir.clone());
    app.git_repos = scan_git_repos(&app.workspace);
    if let Some(active) = active
        && let Some(idx) = app.git_repos.iter().position(|e| e.workdir == active)
    {
        app.git_panel.retarget_repo(idx);
    }
}

/// Reload every repository's block of the GIT panel.
pub(super) fn refresh_git_panel(app: &mut App) {
    let names: Vec<String> = app.git_repos.iter().map(|e| e.name.clone()).collect();
    app.git_panel.set_repos(names);
    if app.git_repos.is_empty() {
        app.git_panel.show_no_repository();
        return;
    }
    for (idx, entry) in app.git_repos.iter().enumerate() {
        app.git_panel.refresh_repo(idx, &entry.repo);
    }
}

/// Refresh the GIT panel when it comes into view (side panel toggled on,
/// header arrow, `Alt+g`) and again when focus moves into it (a click or a
/// focus key). Git commands run in a terminal don't notify the panel, so
/// these edges are where it catches up. A no-op while nothing changes.
/// Returns whether it refreshed.
pub(super) fn sync_git_panel_entry(app: &mut App) -> bool {
    let shown = app.panel_visible.side_panel && app.side_panel == SidePanelMode::GitPanel;
    let entered = shown && app.focus == Focus::SidePanel;
    let refresh = (shown && !app.git_panel_shown) || (entered && !app.git_panel_entered);
    if refresh {
        rescan_git_repos(app);
        refresh_git_panel(app);
    }
    app.git_panel_shown = shown;
    app.git_panel_entered = entered;
    refresh
}

/// Open a read-only diff-view tab for the file currently selected in the git
/// panel. If the file is unchanged vs HEAD, opens the file as a normal
/// editable buffer instead. Used by both the Enter key and mouse clicks.
pub(super) fn open_selected_git_file(app: &mut App) {
    let Some(rel_path) = app.git_panel.selected_path().map(|s| s.to_string()) else {
        return;
    };
    let Some(root) = app
        .git_repos
        .get(app.git_panel.active_repo)
        .and_then(|e| e.repo.workdir().map(|p| p.to_path_buf()))
    else {
        return;
    };
    let abs_path = root.join(&rel_path);
    if !abs_path.exists() {
        return;
    }
    let original = app.git_head_content(&rel_path).unwrap_or_default();
    let current = std::fs::read_to_string(&abs_path).unwrap_or_default();
    if original != current {
        crate::app::editing::open_diff_view(app, &abs_path, original, current);
    } else {
        app.open_file(&abs_path);
    }
    app.focus = Focus::Editor;
}

/// A4: handle a TUI action while the memory panel is focused.
///
/// Keybindings (plan §A4):
/// * `Tab` cycles section focus.
/// * `i` / `Esc` enter / leave inspect overlay (Injected Now).
/// * `h` / `Esc` enter / leave history overlay.
/// * `d`/`p`/`s`/`e` → delete / pin / scope-change / edit on Recently
///   Written (edit-text UX is kept minimal here: pop an inline text
///   input via `insert_char` in a follow-up change).
/// * `y`/`n` confirm / reject a pending delete.
/// * `/` activates search; printable chars type into the query; `Esc`
///   clears search.
pub(super) fn handle_memory_panel_action(app: &mut App, action: Action) {
    use crate::panels::memory_panel::{
        PanelEditTarget, PanelPromptMode, PanelSection, ScopeChoice,
    };
    use gaviero_core::memory::writer::PanelEditOp;

    // Inline `e` / `s` prompts hijack input until Enter / Esc.
    if !matches!(app.memory_panel.prompt_mode, PanelPromptMode::None) {
        match action {
            Action::Quit | Action::Escape => {
                app.memory_panel.prompt_mode = PanelPromptMode::None;
            }
            Action::Enter => {
                commit_panel_prompt(app);
            }
            Action::InsertChar(ch) => match &mut app.memory_panel.prompt_mode {
                PanelPromptMode::EditText { buffer, .. } => buffer.push(ch),
                PanelPromptMode::SetScope { .. } => {}
                PanelPromptMode::None => {}
            },
            Action::Backspace => {
                if let PanelPromptMode::EditText { buffer, .. } = &mut app.memory_panel.prompt_mode
                {
                    buffer.pop();
                }
            }
            Action::CursorLeft => {
                if let PanelPromptMode::SetScope { selected, .. } =
                    &mut app.memory_panel.prompt_mode
                {
                    *selected = selected.prev();
                }
            }
            Action::CursorRight => {
                if let PanelPromptMode::SetScope { selected, .. } =
                    &mut app.memory_panel.prompt_mode
                {
                    *selected = selected.next();
                }
            }
            _ => {}
        }
        return;
    }

    // Inspect / history overlays consume Esc / arrow keys.
    if app.memory_panel.inspecting {
        if matches!(action, Action::Quit | Action::Escape) {
            app.memory_panel.inspecting = false
        }
        return;
    }
    if app.memory_panel.history_mode {
        match action {
            Action::Quit | Action::Escape => app.memory_panel.history_mode = false,
            Action::CursorUp => {
                app.memory_panel.history_cursor = app.memory_panel.history_cursor.saturating_sub(1);
            }
            Action::CursorDown => {
                let max = app.memory_panel.history_rows.len().saturating_sub(1);
                app.memory_panel.history_cursor = (app.memory_panel.history_cursor + 1).min(max);
            }
            Action::Enter => {
                // Load the selected historical manifest as the
                // "current" one so the main view reflects that turn.
                if let Some(row) = app
                    .memory_panel
                    .history_rows
                    .get(app.memory_panel.history_cursor)
                    .cloned()
                {
                    app.memory_panel.current_manifest = Some(row);
                    app.memory_panel.manifest_selected_items.clear();
                    app.memory_panel.history_mode = false;
                    refresh_manifest_selected_items(app);
                }
            }
            _ => {}
        }
        return;
    }

    // Pending delete confirmation short-circuits.
    if let Some(target) = app.memory_panel.confirm_delete.clone() {
        match action {
            Action::InsertChar('y') | Action::InsertChar('Y') => {
                app.memory_panel.confirm_delete = None;
                if let Some(writer) = app.memory_writer.as_ref().cloned() {
                    tokio::spawn(async move {
                        let _ = writer.enqueue(gaviero_core::memory::WriterMessage::PanelEdit {
                            op: PanelEditOp::Delete {
                                memory_id: target.memory_id,
                            },
                            scope_level: target.scope_level,
                            repo_id: target.repo_id,
                            ack: None,
                        });
                    });
                }
            }
            Action::InsertChar('n') | Action::InsertChar('N') | Action::Quit | Action::Escape => {
                app.memory_panel.confirm_delete = None;
            }
            _ => {}
        }
        return;
    }

    // Live-search typing intercepts printable chars.
    if app.memory_panel.search_active {
        match action {
            Action::InsertChar(ch) => {
                app.memory_panel.search_query.push(ch);
                schedule_memory_panel_search(app);
            }
            Action::Backspace => {
                app.memory_panel.search_query.pop();
                schedule_memory_panel_search(app);
            }
            Action::Quit | Action::Escape => {
                app.memory_panel.search_active = false;
                app.memory_panel.search_query.clear();
                app.memory_panel.search_results.clear();
            }
            Action::CursorDown => {
                let max = app.memory_panel.search_results.len().saturating_sub(1);
                app.memory_panel.search_cursor = (app.memory_panel.search_cursor + 1).min(max);
            }
            Action::CursorUp => {
                app.memory_panel.search_cursor = app.memory_panel.search_cursor.saturating_sub(1);
            }
            _ => {}
        }
        return;
    }

    // C1.5: destructive keys (`d` delete, `e` edit text, `p` pin, `s`
    // change scope) are vetoed when the History tab is active. The
    // writer task (C1.2) and the SQL trigger (C1.3) are the load-
    // bearing defenses; this guard is UX polish — surface "history is
    // read-only" before the user spends a confirm-keystroke.
    if app.memory_panel.history_tab_active() {
        let blocked = matches!(
            action,
            Action::InsertChar('d')
                | Action::InsertChar('e')
                | Action::InsertChar('p')
                | Action::InsertChar('s')
        );
        if blocked {
            app.memory_panel.last_error = Some((
                "history is read-only — use /forget-history to redact".to_string(),
                std::time::Instant::now(),
            ));
            return;
        }
    }

    // C2.6: Deletions tab is read-only too — d/e/p/s would target
    // already-deleted rows. Block with a hint.
    if app.memory_panel.viewing_deletions {
        let blocked = matches!(
            action,
            Action::InsertChar('d')
                | Action::InsertChar('e')
                | Action::InsertChar('p')
                | Action::InsertChar('s')
        );
        if blocked {
            app.memory_panel.last_error = Some((
                "deletions tab is read-only — use `u` to restore".to_string(),
                std::time::Instant::now(),
            ));
            return;
        }
    }

    match action {
        Action::Tab => app.memory_panel.focus_next(),
        Action::CycleTabForward => {
            let to_deletions = app.memory_panel.cycle_kind_tab(true);
            if to_deletions {
                refresh_deletions_rows(app);
            } else {
                refresh_recent_rows_for_kind(app);
            }
        }
        Action::CycleTabBack => {
            let to_deletions = app.memory_panel.cycle_kind_tab(false);
            if to_deletions {
                refresh_deletions_rows(app);
            } else {
                refresh_recent_rows_for_kind(app);
            }
        }
        Action::CursorDown => cursor_down_in_focus(app),
        Action::CursorUp => cursor_up_in_focus(app),
        // C1.5: kind-tab switching. Refresh of `recent_rows` is
        // triggered by the next observer event; for an immediate
        // refresh users can press `r` (existing reload) or wait for
        // the standard 100ms refresh debounce.
        Action::InsertChar('1') => {
            let left = app.memory_panel.leave_deletions_tab();
            if app
                .memory_panel
                .set_active_kind(gaviero_core::memory::MemoryKind::Record)
                || left
            {
                refresh_recent_rows_for_kind(app);
            }
        }
        Action::InsertChar('2') => {
            let left = app.memory_panel.leave_deletions_tab();
            if app
                .memory_panel
                .set_active_kind(gaviero_core::memory::MemoryKind::History)
                || left
            {
                refresh_recent_rows_for_kind(app);
            }
        }
        Action::InsertChar('3') => {
            let left = app.memory_panel.leave_deletions_tab();
            if app
                .memory_panel
                .set_active_kind(gaviero_core::memory::MemoryKind::Summary)
                || left
            {
                refresh_recent_rows_for_kind(app);
            }
        }
        // C2.6: Deletions tab. Loads the audit log and routes `u`
        // through WriterMessage::Restore. Redactions remain visible
        // but `u` is a no-op for them (with a hint).
        Action::InsertChar('4') => {
            if app.memory_panel.enter_deletions_tab() {
                refresh_deletions_rows(app);
            }
        }
        Action::InsertChar('u')
            if app.memory_panel.viewing_deletions
                && app.memory_panel.focused == PanelSection::RecentlyWritten =>
        {
            let Some(row) = app.memory_panel.deletion_under_cursor().cloned() else {
                return;
            };
            if !row.restorable {
                app.memory_panel.last_error = Some((
                    "redactions are permanent — `u` cannot restore user_redaction rows".to_string(),
                    std::time::Instant::now(),
                ));
                return;
            }
            let Some(writer) = app.memory_writer.clone() else {
                return;
            };
            let tx = app.event_tx.clone();
            tokio::spawn(async move {
                let aid = format!("{}/{}", row.store.label(), row.id);
                let body = match writer.restore_deletion(row.store.clone(), row.id).await {
                    Ok(outcome) => match outcome {
                        gaviero_core::memory::RestoreOutcome::Inserted {
                            new_memory_id, ..
                        } => format!("✓ restored audit {aid} as memory {new_memory_id}"),
                        gaviero_core::memory::RestoreOutcome::Deduplicated {
                            surviving_memory_id,
                            ..
                        } => format!(
                            "✓ audit {aid} merged into existing memory {surviving_memory_id}"
                        ),
                        gaviero_core::memory::RestoreOutcome::AlreadyCovered { .. } => {
                            format!("✓ audit {aid} covered at a broader scope")
                        }
                        gaviero_core::memory::RestoreOutcome::Refused { reason, .. } => {
                            format!("✗ restore refused: {reason}")
                        }
                    },
                    Err(e) => format!("restore failed: {e}"),
                };
                let _ = tx.send(Event::MessageComplete {
                    conv_id: String::new(),
                    role: "system".to_string(),
                    content: body,
                });
            });
        }
        Action::InsertChar('i') if app.memory_panel.focused == PanelSection::InjectedNow => {
            app.memory_panel.load_inspect_pool();
            app.memory_panel.inspecting = true;
        }
        Action::InsertChar('h') if app.memory_panel.focused == PanelSection::InjectedNow => {
            load_memory_panel_history(app);
            app.memory_panel.history_mode = true;
        }
        Action::InsertChar('d') if app.memory_panel.focused == PanelSection::RecentlyWritten => {
            if let Some(row) = app
                .memory_panel
                .recent_rows
                .get(app.memory_panel.recent_cursor)
            {
                app.memory_panel.confirm_delete = Some(PanelEditTarget::from_row(row));
            }
        }
        Action::InsertChar('p') if app.memory_panel.focused == PanelSection::RecentlyWritten => {
            if let (Some(row), Some(writer)) = (
                app.memory_panel
                    .recent_rows
                    .get(app.memory_panel.recent_cursor)
                    .cloned(),
                app.memory_writer.clone(),
            ) {
                let target = PanelEditTarget::from_row(&row);
                tokio::spawn(async move {
                    let _ = writer.enqueue(gaviero_core::memory::WriterMessage::PanelEdit {
                        op: PanelEditOp::Pin {
                            memory_id: target.memory_id,
                            trust_score: 1.0,
                        },
                        scope_level: target.scope_level,
                        repo_id: target.repo_id,
                        ack: None,
                    });
                });
            }
        }
        Action::InsertChar('e') if app.memory_panel.focused == PanelSection::RecentlyWritten => {
            if let Some(row) = app
                .memory_panel
                .recent_rows
                .get(app.memory_panel.recent_cursor)
                .cloned()
            {
                app.memory_panel.prompt_mode = PanelPromptMode::EditText {
                    target: PanelEditTarget::from_row(&row),
                    buffer: row.text,
                };
            }
        }
        Action::InsertChar('s') if app.memory_panel.focused == PanelSection::RecentlyWritten => {
            if let Some(row) = app
                .memory_panel
                .recent_rows
                .get(app.memory_panel.recent_cursor)
                .cloned()
            {
                let current = match row.scope_level {
                    0 => ScopeChoice::Global,
                    1 => ScopeChoice::Workspace,
                    2 => ScopeChoice::Repo,
                    3 => ScopeChoice::Module,
                    _ => ScopeChoice::Run,
                };
                app.memory_panel.prompt_mode = PanelPromptMode::SetScope {
                    target: PanelEditTarget::from_row(&row),
                    selected: current,
                };
            }
        }
        Action::InsertChar('/') => {
            app.memory_panel.focused = PanelSection::Search;
            app.memory_panel.search_active = true;
            app.memory_panel.search_query.clear();
            app.memory_panel.search_results.clear();
        }
        _ => {}
    }
}

/// Commit the current `PanelPromptMode` — fires the appropriate
/// `PanelEditOp` through the writer and clears the mode. Invoked on
/// `Enter` from the inline prompt.
fn commit_panel_prompt(app: &mut App) {
    use crate::panels::memory_panel::{PanelPromptMode, ScopeChoice};
    use gaviero_core::memory::writer::PanelEditOp;
    use gaviero_core::memory::{WriteScope, repo_id_for_folder};

    let mode = std::mem::replace(&mut app.memory_panel.prompt_mode, PanelPromptMode::None);
    let writer = match app.memory_writer.clone() {
        Some(w) => w,
        None => return,
    };

    match mode {
        PanelPromptMode::EditText { target, buffer } => {
            let trimmed = buffer.trim().to_string();
            if trimmed.is_empty() {
                return;
            }
            tokio::spawn(async move {
                let _ = writer.enqueue(gaviero_core::memory::WriterMessage::PanelEdit {
                    op: PanelEditOp::UpdateText {
                        memory_id: target.memory_id,
                        new_text: trimmed,
                    },
                    scope_level: target.scope_level,
                    repo_id: target.repo_id,
                    ack: None,
                });
            });
        }
        PanelPromptMode::SetScope { target, selected } => {
            let workspace_root = match app.workspace.roots().first().cloned() {
                Some(r) => r,
                None => return,
            };
            let active_path = app
                .buffers
                .get(app.active_buffer)
                .and_then(|b| b.path.as_deref());
            let focused_folder = active_path.and_then(|path| app.workspace.folder_for_path(path));
            let repo_id = repo_id_for_folder(focused_folder.unwrap_or(workspace_root));
            let new_scope = match selected {
                ScopeChoice::Global => WriteScope::Global,
                ScopeChoice::Workspace => WriteScope::Workspace,
                ScopeChoice::Repo => WriteScope::Repo { repo_id },
                ScopeChoice::Module => {
                    let module_path = active_path
                        .and_then(|path| {
                            focused_folder.and_then(|folder| {
                                gaviero_core::memory::module_path_for_file(folder, path)
                            })
                        })
                        .unwrap_or_default();
                    if module_path.is_empty() {
                        WriteScope::Repo { repo_id }
                    } else {
                        WriteScope::Module {
                            repo_id,
                            module_path,
                        }
                    }
                }
                ScopeChoice::Run => {
                    let run_id = app.chat_state.active_conversation_id().to_string();
                    WriteScope::Run { repo_id, run_id }
                }
            };
            tokio::spawn(async move {
                let _ = writer.enqueue(gaviero_core::memory::WriterMessage::PanelEdit {
                    op: PanelEditOp::SetScope {
                        memory_id: target.memory_id,
                        new_scope,
                    },
                    // The row's *current* scope decides which DB owns it;
                    // `new_scope` is where the op moves it to.
                    scope_level: target.scope_level,
                    repo_id: target.repo_id,
                    ack: None,
                });
            });
        }
        PanelPromptMode::None => {}
    }
}

fn cursor_down_in_focus(app: &mut App) {
    use crate::panels::memory_panel::PanelSection;
    match app.memory_panel.focused {
        PanelSection::InjectedNow => {
            let max = app
                .memory_panel
                .manifest_selected_items
                .len()
                .saturating_sub(1);
            app.memory_panel.injected_cursor = (app.memory_panel.injected_cursor + 1).min(max);
        }
        PanelSection::RecentlyWritten => {
            if app.memory_panel.viewing_deletions {
                let max = app.memory_panel.deletions_rows.len().saturating_sub(1);
                app.memory_panel.deletions_cursor =
                    (app.memory_panel.deletions_cursor + 1).min(max);
            } else {
                let max = app.memory_panel.recent_rows.len().saturating_sub(1);
                app.memory_panel.recent_cursor = (app.memory_panel.recent_cursor + 1).min(max);
            }
        }
        _ => {}
    }
}

fn cursor_up_in_focus(app: &mut App) {
    use crate::panels::memory_panel::PanelSection;
    match app.memory_panel.focused {
        PanelSection::InjectedNow => {
            app.memory_panel.injected_cursor = app.memory_panel.injected_cursor.saturating_sub(1);
        }
        PanelSection::RecentlyWritten => {
            if app.memory_panel.viewing_deletions {
                app.memory_panel.deletions_cursor =
                    app.memory_panel.deletions_cursor.saturating_sub(1);
            } else {
                app.memory_panel.recent_cursor = app.memory_panel.recent_cursor.saturating_sub(1);
            }
        }
        _ => {}
    }
}

/// Bootstrap fill the memory panel from `memory.db` when it first
/// opens (or after a TUI restart). Fires three async queries — recent
/// writes, scope summary, and the most recent manifest — and streams
/// results back via existing Event::Memory* variants.
pub(super) fn refresh_memory_panel(app: &mut App) {
    let Some(mem) = app.memory.clone() else {
        return;
    };
    let tx = app.event_tx.clone();
    tokio::spawn(async move {
        // Most recent manifest (across all sessions).
        if let Ok(rows) = mem.workspace().recent_manifests(1).await
            && let Some(row) = rows.into_iter().next()
        {
            let _ = tx.send(crate::event::Event::MemoryManifestPersisted {
                turn_id: row.turn_id,
            });
        }
        // Recently-written seed — piggy-back through MemoryWriteCommitted
        // so the controller runs the same refresh path.
        let _ = tx.send(crate::event::Event::MemoryWriteCommitted);
    });
}

/// Re-read `.gaviero/history/turns.ndjson` off the event loop and deliver it
/// as `Event::HistoryLoaded`. Read-only: the panel never writes.
pub(super) fn refresh_history_panel(app: &mut App) {
    app.history_panel.active_conv = Some(app.chat_state.active_conversation_id().to_string());
    if app.history_panel.loading {
        // A read is in flight and may predate the latest write; read again
        // when it lands.
        app.history_panel.reload_pending = true;
        return;
    }
    app.history_panel.loading = true;
    let path = app.history.path().to_path_buf();
    let tx = app.event_tx.clone();
    tokio::task::spawn_blocking(move || {
        let load = crate::panels::history_panel::load_history(&path);
        let _ = tx.send(Event::HistoryLoaded(Box::new(load)));
    });
}

/// Keys for the HISTORY panel. `Esc` arrives separately (the keymap has no
/// action for it) through [`handle_history_panel_escape`].
pub(super) fn handle_history_panel_action(app: &mut App, action: Action) {
    use crate::panels::history_panel::HistorySection;

    let panel = &mut app.history_panel;
    if panel.filter_editing {
        match action {
            Action::InsertChar(ch) => {
                panel.filter.push(ch);
                panel.selected = 0;
            }
            Action::Backspace => {
                panel.filter.pop();
                panel.selected = 0;
            }
            Action::Enter => panel.filter_editing = false,
            _ => {}
        }
        return;
    }

    // FILES has its own cursor: `j`/`k` walk the file list, `Enter` opens the
    // whole file with its hunks, and `[`/`]` still change turn. Keys it does not
    // claim fall through to the mapping below.
    if panel.section == HistorySection::Files && handle_history_files_action(app, &action) {
        return;
    }
    let panel = &mut app.history_panel;

    match action {
        Action::CursorUp | Action::InsertChar('k') => panel.select_prev(),
        Action::CursorDown | Action::InsertChar('j') => panel.select_next(),
        Action::Home => {
            panel.selected = 0;
            panel.section_scroll = 0;
        }
        Action::End => {
            panel.selected = panel.visible().len().saturating_sub(1);
            panel.section_scroll = 0;
        }
        Action::PageUp | Action::InsertChar('K') => panel.scroll_section(-10),
        Action::PageDown | Action::InsertChar('J') => panel.scroll_section(10),
        Action::Tab | Action::CycleTabForward => panel.set_section(panel.section.next()),
        Action::CycleTabBack => panel.set_section(panel.section.prev()),
        Action::InsertChar(c @ '1'..='7') => {
            if let Some(section) = HistorySection::from_digit(c) {
                panel.set_section(section);
            }
        }
        Action::Enter => {
            if panel.selected_turn().is_some() {
                panel.expanded = !panel.expanded;
                panel.section_scroll = 0;
            }
        }
        Action::InsertChar('/') => panel.filter_editing = true,
        Action::InsertChar('a') => {
            panel.active_conv = Some(app.chat_state.active_conversation_id().to_string());
            app.history_panel.toggle_scope();
        }
        Action::InsertChar('r') => refresh_history_panel(app),
        Action::InsertChar('u') if panel.section == HistorySection::Files => {
            let Some(turn_id) = panel.selected_turn().and_then(|t| t.turn_id.clone()) else {
                return;
            };
            let msg = super::turn_review::undo_reviewed_turn(app, &turn_id);
            app.status_message = Some((msg, std::time::Instant::now()));
        }
        Action::InsertChar('c') => {
            let Some(ndjson) = panel.focused_records_ndjson() else {
                app.status_message = Some((
                    "History: nothing to copy in this section".to_string(),
                    std::time::Instant::now(),
                ));
                return;
            };
            let lines = ndjson.lines().count();
            let label = panel.section.label();
            let where_to = match app.set_clipboard(&ndjson) {
                ClipboardResult::System => "clipboard",
                _ => "internal clipboard",
            };
            app.status_message = Some((
                format!("History: copied {lines} {label} record(s) to the {where_to}"),
                std::time::Instant::now(),
            ));
        }
        Action::InsertChar('y') => {
            // `y` is the human-readable counterpart to `c`'s NDJSON: on PROMPT /
            // RESPONSE it is that text verbatim, so it can be re-sent or pasted
            // elsewhere. Everything about the section is read off `panel` before
            // the clipboard is touched, because `set_clipboard` needs all of `app`.
            let text = panel.focused_text();
            let label = panel.section.label();
            let truncated = panel.focused_text_is_truncated();
            let Some(text) = text else {
                app.status_message = Some((
                    "History: nothing to copy in this section".to_string(),
                    std::time::Instant::now(),
                ));
                return;
            };
            let lines = text.lines().count();
            let where_to = match app.set_clipboard(&text) {
                ClipboardResult::System => "clipboard",
                _ => "internal clipboard",
            };
            app.status_message = Some((
                format!(
                    "History: copied {lines} {label} line(s) to the {where_to}{}",
                    if truncated {
                        format!(" (stored {} is truncated)", label.to_lowercase())
                    } else {
                        String::new()
                    }
                ),
                std::time::Instant::now(),
            ));
        }
        _ => {}
    }
}

/// `Esc` in the HISTORY panel: close the expanded view, stop editing the
/// filter, or clear it. Returns whether the key was consumed.
pub(super) fn handle_history_panel_escape(app: &mut App) -> bool {
    app.history_panel.escape()
}

/// The keys the HISTORY panel's FILES section claims: the file cursor, `Enter`
/// to open the selected file's diff, and `[`/`]` for the turn. Returns whether
/// the action was consumed, so every key it does not claim still reaches the
/// section-agnostic mapping in [`handle_history_panel_action`].
///
/// Scrolling and closing the diff itself belong to the editor, which owns the
/// tab `Enter` opened (see [`super::turn_review::open_history_file_diff`]).
fn handle_history_files_action(app: &mut App, action: &Action) -> bool {
    use crate::panels::history_panel::FILE_PAGE;

    if app.history_panel.selected_turn().is_none() {
        return false;
    }
    match action {
        Action::Enter => super::turn_review::open_history_file_diff(app),
        Action::CursorDown | Action::InsertChar('j') => app.history_panel.select_file_next(),
        Action::CursorUp | Action::InsertChar('k') => app.history_panel.select_file_prev(),
        Action::PageDown | Action::InsertChar('J') => app.history_panel.select_file_by(FILE_PAGE),
        Action::PageUp | Action::InsertChar('K') => app.history_panel.select_file_by(-FILE_PAGE),
        Action::Home => app.history_panel.select_file_to(false),
        Action::End => app.history_panel.select_file_to(true),
        // The turn list is reachable without leaving the FILES section.
        Action::InsertChar('[') => app.history_panel.select_prev(),
        Action::InsertChar(']') => app.history_panel.select_next(),
        _ => return false,
    }
    true
}

/// Fire a debounced live-search against `MemoryStore::search_scoped`.
fn schedule_memory_panel_search(app: &mut App) {
    use crate::panels::memory_panel::SEARCH_DEBOUNCE;
    let now = std::time::Instant::now();
    if let Some(prev) = app.memory_panel.search_last_run
        && now.duration_since(prev) < SEARCH_DEBOUNCE
    {
        // Too soon — let the timer-driven re-invocation catch up.
        // The actual run happens below anyway; keeping a simple
        // eager path since typing cadence for humans is typically
        // < 1 event per 150ms.
    }
    app.memory_panel.search_last_run = Some(now);

    let Some(mem) = app.memory.clone() else {
        return;
    };
    let query = app.memory_panel.search_query.clone();
    if query.trim().is_empty() {
        app.memory_panel.search_results.clear();
        return;
    }
    let workspace_root = app
        .workspace
        .roots()
        .first()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let retrieval_cfg = app
        .workspace
        .resolve_retrieval_config(Some(&workspace_root));
    let rerank_cfg = app.workspace.resolve_rerank_config(Some(&workspace_root));
    let reranker = app.memory_reranker.clone();
    let tx = app.event_tx.clone();
    tokio::spawn(async move {
        // Memory panel search has no active-file context →
        // folder = None. Registry walks workspace + global only.
        let scope =
            gaviero_core::memory::MemoryScope::from_context(&workspace_root, None, None, None);
        let reranker_ref: Option<&dyn gaviero_core::memory::Reranker> = reranker.as_deref();
        let out = gaviero_core::memory::retrieve_ranked(
            &mem,
            &scope,
            &query,
            5,
            &retrieval_cfg,
            reranker_ref,
            Some(&rerank_cfg),
        )
        .await;
        if let Ok(out) = out {
            let rows: Vec<crate::panels::memory_panel::MemoryRow> = out
                .items
                .iter()
                .map(crate::panels::memory_panel::MemoryRow::from_scored)
                .collect();
            let _ = tx.send(crate::event::Event::MemorySearchResults { rows });
        }
    });
}

/// C1.5: trigger a fresh `recent_memories_by_kind` query when the
/// user switches kind tabs. Side-effecting: spawns a tokio task that
/// queries and posts a `MemorySearchResults` event back to the main
/// loop. The standard observer-driven refresh (in `controller.rs`)
/// also picks up the new active_kind on the next memory-write event;
/// this helper just makes the tab switch feel instant.
fn refresh_recent_rows_for_kind(app: &mut App) {
    let Some(mem) = app.memory.clone() else {
        return;
    };
    let active_kind = app.memory_panel.active_kind;
    let tx = app.event_tx.clone();
    tokio::spawn(async move {
        if let Ok(rows) = mem
            .workspace()
            .recent_memories_by_kind(active_kind, 24, 50)
            .await
        {
            let panel_rows: Vec<crate::panels::memory_panel::MemoryRow> = rows
                .iter()
                .map(crate::panels::memory_panel::MemoryRow::from_scored)
                .collect();
            let _ = tx.send(crate::event::Event::MemorySearchResults { rows: panel_rows });
        }
    });
}

/// C2.6: load the most recent N audit rows into the Deletions tab.
/// Spawned as a tokio task so the TUI stays responsive; the result
/// arrives via `Event::MemoryDeletionsLoaded`.
fn refresh_deletions_rows(app: &mut App) {
    let Some(mem) = app.memory.clone() else {
        return;
    };
    let tx = app.event_tx.clone();
    tokio::spawn(async move {
        if let Ok(rows) = mem.recent_deletions_all(50).await {
            let panel_rows: Vec<crate::panels::memory_panel::DeletionRow> = rows
                .into_iter()
                .map(|(store, d)| {
                    let restorable = d.is_restorable();
                    crate::panels::memory_panel::DeletionRow {
                        store,
                        id: d.id,
                        memory_id: d.memory_id,
                        memory_kind: d.memory_kind,
                        memory_source: d.memory_source,
                        deleted_at: d.deleted_at,
                        deleted_by: d.deleted_by,
                        reason: d.reason,
                        restorable,
                    }
                })
                .collect();
            let _ = tx.send(crate::event::Event::MemoryDeletionsLoaded { rows: panel_rows });
        }
    });
}

/// Load the last 30 manifests (any session) for the history overlay.
fn load_memory_panel_history(app: &mut App) {
    let Some(mem) = app.memory.clone() else {
        return;
    };
    let tx = app.event_tx.clone();
    tokio::spawn(async move {
        if let Ok(rows) = mem.workspace().recent_manifests(30).await {
            let _ = tx.send(crate::event::Event::MemoryHistoryRows { rows });
        }
    });
}

/// Re-query the selected memory items of the current manifest — called
/// after a `MemoryManifestPersisted` event or when the user opens a
/// historical manifest from the history overlay.
pub(super) fn refresh_manifest_selected_items(app: &mut App) {
    let Some(manifest) = app.memory_panel.current_manifest.clone() else {
        return;
    };
    let Some(mem) = app.memory.clone() else {
        return;
    };
    let tx = app.event_tx.clone();
    tokio::spawn(async move {
        // Parse `selected_ids` out of the payload.
        let ids: Vec<i64> = serde_json::from_str::<serde_json::Value>(&manifest.payload)
            .ok()
            .and_then(|v| {
                v.get("selected_ids")
                    .and_then(|a| a.as_array())
                    .map(|arr| arr.iter().filter_map(|x| x.as_i64()).collect())
            })
            .unwrap_or_default();

        // Resolve each id via a lightweight lookup. No search needed —
        // load via `recent_memories` and filter. This is coarser than
        // ideal but sidesteps adding a bulk-get-by-id API for MVP.
        if ids.is_empty() {
            let _ = tx.send(crate::event::Event::MemorySelectedItems { rows: Vec::new() });
            return;
        }
        let pool = mem
            .workspace()
            .recent_memories(24 * 7, 500)
            .await
            .unwrap_or_default();
        let rows: Vec<crate::panels::memory_panel::MemoryRow> = pool
            .iter()
            .filter(|m| ids.contains(&m.id))
            .map(crate::panels::memory_panel::MemoryRow::from_scored)
            .collect();
        let _ = tx.send(crate::event::Event::MemorySelectedItems { rows });
    });
}

pub(super) fn handle_skills_command(app: &mut App) {
    let input = app.chat_state.text_input.text.trim().to_string();
    app.chat_state.add_user_message(&input);

    let rest = input.strip_prefix("/skills").unwrap_or("").trim();
    if let Some(query) = rest.strip_prefix("search") {
        let q = query.trim();
        if q.is_empty() {
            app.chat_state
                .add_system_message("Usage: /skills search <query>");
        } else if let Some(memory) = app.memory.as_ref() {
            let catalog = app.skill_catalog.clone();
            let embedder = std::sync::Arc::clone(memory.embedder());
            let reranker = app.memory_reranker.clone();
            let tx = app.event_tx.clone();
            let q_owned = q.to_string();
            tokio::spawn(async move {
                use gaviero_core::memory::reranker::NullReranker;
                let hits = if let Some(ref r) = reranker {
                    catalog.search(&q_owned, &embedder, r.as_ref()).await
                } else {
                    catalog.search(&q_owned, &embedder, &NullReranker).await
                };
                let body = if hits.is_empty() {
                    format!("No skills matched \"{q_owned}\".")
                } else {
                    hits.iter()
                        .map(|s| format!("- {} — {}", s.name, s.description))
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                let _ = tx.send(crate::event::Event::MessageComplete {
                    conv_id: String::new(),
                    role: "system".to_string(),
                    content: body,
                });
            });
            app.chat_state.add_system_message("Searching skills…");
        } else {
            app.chat_state.add_system_message(
                "Semantic skill search requires memory (embedder) to be ready.",
            );
        }
    } else {
        // Loaded skills, every folder scanned, and what failed to load.
        let body = app.skill_catalog.report();
        app.chat_state.add_system_message(&body);
    }

    app.chat_state.text_input.text.clear();
    app.chat_state.text_input.cursor = 0;
}

/// Repo whose skills rank first in `$` completion: the folder holding the
/// active buffer. Shared by the desktop popup and remote completions.
pub(crate) fn skill_completion_repo_id(app: &App) -> Option<String> {
    app.buffers
        .get(app.active_buffer)
        .and_then(|b| b.path.as_deref())
        .and_then(|p| app.workspace.folder_for_path(p))
        .map(gaviero_core::memory::scope::hash_path)
}

pub(super) fn refresh_chat_autocomplete(app: &mut App) {
    if !app.chat_state.autocomplete.active {
        return;
    }

    if app.chat_state.autocomplete.mode == crate::panels::agent_chat::AutocompleteMode::SkillRef {
        let active_repo_id = skill_completion_repo_id(app);
        app.chat_state
            .update_skill_autocomplete_matches(&app.skill_catalog, active_repo_id.as_deref());
        return;
    }

    if app.chat_state.autocomplete.mode == crate::panels::agent_chat::AutocompleteMode::ModelSpec {
        let discovered = app.chat_state.model_options().to_vec();
        app.chat_state
            .update_model_autocomplete_matches(&discovered);
        let query = app.chat_state.autocomplete.query.clone();
        super::llamacpp_models::ask_when_named(app, &query);
        return;
    }

    if app.chat_state.autocomplete.mode == crate::panels::agent_chat::AutocompleteMode::Effort {
        app.chat_state.update_effort_autocomplete_matches();
        return;
    }

    if app.chat_state.autocomplete.mode == crate::panels::agent_chat::AutocompleteMode::DetachName {
        app.chat_state.update_detach_autocomplete_matches();
        return;
    }

    // `/attach` mode supports absolute and `~/`-rooted filesystem listings
    // so the user can attach screenshots / tempfiles outside the workspace
    // without typing the full path. Plain (relative) partials fall through
    // to the shared workspace-file path used by `@`.
    if app.chat_state.autocomplete.mode == crate::panels::agent_chat::AutocompleteMode::AttachPath {
        let query = app.chat_state.autocomplete.query.clone();
        let trimmed = query.trim_start();
        if is_filesystem_query(trimmed) {
            app.chat_state.autocomplete.matches = list_filesystem_matches(trimmed);
            app.chat_state.autocomplete.clamp_selection();
            return;
        }
    }

    // `/add-dir` names a folder, usually outside the workspace.
    if app.chat_state.autocomplete.mode == crate::panels::agent_chat::AutocompleteMode::DirPath {
        let query = app.chat_state.autocomplete.query.clone();
        app.chat_state.autocomplete.matches = folder_arg_matches(app, &query);
        app.chat_state.autocomplete.clamp_selection();
        return;
    }

    let grants = app
        .chat_state
        .conversations
        .get(app.chat_state.active_conv)
        .map(|conv| conv.session_read_folders.clone())
        .unwrap_or_default();
    let query = app.chat_state.autocomplete.query.clone();
    completion::ensure_list(app, CompletionSource::Files { grants }, &query);
    app.chat_state
        .update_autocomplete_matches(app.completion_list.paths());
}

/// `@` completions: every workspace file, then the files of the folders in
/// `grants` (`/add-dir`). Walks the disk: go through `completion::ensure_list`.
pub(super) fn completion_files(app: &App, grants: &[std::path::PathBuf]) -> Vec<String> {
    let mut files = workspace_completion_files(app);
    if !grants.is_empty() {
        let roots = grant_named_roots(&completion_named_roots(&app.workspace), grants);
        let excludes = parse_exclude_patterns(&app.workspace, None);
        files.extend(grant_completion_files(&roots, &excludes));
    }
    files
}

/// [`grant_named_roots`] for one conversation's `/add-dir` grants.
fn chat_grant_roots(app: &App, conv_idx: usize) -> Vec<(String, std::path::PathBuf)> {
    match app.chat_state.conversations.get(conv_idx) {
        Some(conv) if !conv.session_read_folders.is_empty() => grant_named_roots(
            &completion_named_roots(&app.workspace),
            &conv.session_read_folders,
        ),
        _ => Vec::new(),
    }
}

/// `/add-dir` grants as `(label, folder)` for `@` completion and `@path`
/// resolution. The label is always shown, even in a single-folder workspace,
/// and its first component never equals a workspace root label, a top-level
/// entry of a workspace root, or another grant's, so a grant path can never
/// resolve into the workspace or the reverse. It grows by one ancestor until
/// it is free; the full path is the last resort.
pub(crate) fn grant_named_roots(
    workspace_roots: &[(String, std::path::PathBuf)],
    grants: &[std::path::PathBuf],
) -> Vec<(String, std::path::PathBuf)> {
    let first_lower = |label: &str| {
        label
            .split('/')
            .next()
            .filter(|s| !s.is_empty())
            .map(str::to_lowercase)
    };
    let mut taken: std::collections::HashSet<String> = unique_root_labels(workspace_roots)
        .iter()
        .filter_map(|l| first_lower(l))
        .collect();
    let mut out = Vec::new();
    for grant in grants {
        if !grant.is_dir() {
            continue;
        }
        // Folder name first, then its ancestors.
        let names: Vec<String> = grant
            .components()
            .rev()
            .filter_map(|c| match c {
                std::path::Component::Normal(n) => n.to_str().map(str::to_string),
                _ => None,
            })
            .collect();
        let mut label = None;
        for depth in 1..=names.len() {
            let first = &names[depth - 1];
            let lower = first.to_lowercase();
            if taken.contains(&lower)
                || workspace_roots.iter().any(|(_, root)| root.join(first).exists())
            {
                continue;
            }
            taken.insert(lower);
            let parts: Vec<&str> = names[..depth].iter().rev().map(String::as_str).collect();
            label = Some(parts.join("/"));
            break;
        }
        let label = label.unwrap_or_else(|| grant.to_string_lossy().replace('\\', "/"));
        out.push((label, grant.clone()));
    }
    out
}

/// Files under the granted folders, each as `<label>/<path>`. Capped at
/// 5 000 paths split across grants: a grant may be a large folder.
fn grant_completion_files(
    grant_roots: &[(String, std::path::PathBuf)],
    excludes: &[String],
) -> Vec<String> {
    const GRANT_LIMIT: usize = 5_000;
    let per_grant = GRANT_LIMIT / grant_roots.len().max(1);
    grant_roots
        .iter()
        .flat_map(|(label, root)| {
            list_workspace_files(root, per_grant, excludes)
                .into_iter()
                .map(move |f| format!("{label}/{f}"))
        })
        .collect()
}

/// A `<label>/<path>` completion from [`grant_completion_files`] back to the
/// file it names.
fn resolve_grant_path(
    rel_path: &str,
    grant_roots: &[(String, std::path::PathBuf)],
) -> Option<std::path::PathBuf> {
    grant_roots.iter().find_map(|(label, root)| {
        let tail = rel_path.strip_prefix(label.as_str())?.strip_prefix('/')?;
        let abs_path = root.join(tail);
        abs_path.is_file().then_some(abs_path)
    })
}

/// Roots `@` completion and `@path` resolution share with the explorer:
/// workspace-level config dirs (`.gaviero`, `.claude` beside the workspace
/// file) first, then member folders. Single-folder mode has no config dirs.
pub(crate) fn completion_named_roots(
    workspace: &gaviero_core::workspace::Workspace,
) -> Vec<(String, std::path::PathBuf)> {
    let mut roots: Vec<(String, std::path::PathBuf)> = workspace
        .config_roots()
        .into_iter()
        .map(|path| {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();
            (name, path)
        })
        .collect();
    let folders = workspace.folders();
    if folders.is_empty() && roots.is_empty() {
        roots.push((String::new(), std::path::PathBuf::from(".")));
    } else {
        roots.extend(
            folders
                .iter()
                .map(|f| (f.display_name().to_string(), f.path.clone())),
        );
    }
    roots
}

/// Absolute path for an `@` reference. A label prefix
/// (`.gaviero/settings.json`) is tried before a bare join, so the workspace
/// config dir wins over a member folder that also contains `.gaviero/`.
fn resolve_at_path(
    rel_path: &str,
    named_roots: &[(String, std::path::PathBuf)],
) -> Option<std::path::PathBuf> {
    resolve_named_path(rel_path, named_roots, std::path::Path::is_file)
}

/// A completion's display path back to a real path `exists` accepts. In a
/// multi-folder workspace the path may start with a folder label.
pub(super) fn resolve_named_path(
    rel_path: &str,
    named_roots: &[(String, std::path::PathBuf)],
    exists: fn(&std::path::Path) -> bool,
) -> Option<std::path::PathBuf> {
    let multi_root = named_roots.len() > 1;
    let labels = unique_root_labels(named_roots);
    if multi_root {
        let mut idxs: Vec<usize> = (0..labels.len()).collect();
        idxs.sort_by_key(|&i| std::cmp::Reverse(labels[i].len()));
        for i in idxs {
            let label = &labels[i];
            if label.is_empty() {
                continue;
            }
            if let Some(tail) = rel_path
                .strip_prefix(label.as_str())
                .and_then(|t| if t.is_empty() { Some(t) } else { t.strip_prefix('/') })
            {
                let abs_path = named_roots[i].1.join(tail);
                if exists(&abs_path) {
                    return Some(abs_path);
                }
            }
        }
    }
    for (_, root) in named_roots {
        let abs_path = root.join(rel_path);
        if exists(&abs_path) {
            return Some(abs_path);
        }
    }
    None
}

/// Why an `@` reference or attachment must not be sent to the agent, if it
/// must not. The policy comes from the `.gaviero/settings.json` of the
/// member folder holding the file (the longest matching root; workspace
/// config dirs such as `.gaviero` are skipped since they carry no settings
/// of their own), else from `fallback_root`.
fn protected_ref_refusal(
    abs_path: &std::path::Path,
    named_roots: &[(String, std::path::PathBuf)],
    fallback_root: &std::path::Path,
) -> Option<String> {
    let root = named_roots
        .iter()
        .map(|(_, root)| root.as_path())
        .filter(|root| {
            !root
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case(".gaviero") || n.eq_ignore_ascii_case(".claude"))
        })
        .filter(|root| abs_path.starts_with(root))
        .max_by_key(|root| root.components().count())
        .unwrap_or(fallback_root);
    gaviero_core::scope_enforcer::SensitivePolicy::resolve(root).read_refusal(abs_path, root)
}

/// Every workspace file `@` completion offers, in the form
/// [`dispatch_prompt_core`] resolves: root-relative, prefixed with the
/// folder label in multi-root workspaces. Honors `files.exclude`; capped
/// at 10 000 paths split across roots. Includes the workspace-level
/// `.gaviero` directory the explorer shows beside the member folders.
fn workspace_completion_files(app: &App) -> Vec<String> {
    completion_display_paths(&completion_named_roots(&app.workspace), |root| {
        parse_exclude_patterns(&app.workspace, Some(root))
    })
}

fn completion_display_paths(
    roots: &[(String, std::path::PathBuf)],
    excludes_for: impl Fn(&std::path::Path) -> Vec<String>,
) -> Vec<String> {
    completion_display_entries(roots, excludes_for, false)
}

fn completion_display_entries(
    roots: &[(String, std::path::PathBuf)],
    excludes_for: impl Fn(&std::path::Path) -> Vec<String>,
    want_dirs: bool,
) -> Vec<String> {
    let multi_root = roots.len() > 1;
    let labels = unique_root_labels(roots);

    const TOTAL_LIMIT: usize = 10_000;
    let per_root = TOTAL_LIMIT / roots.len().max(1);
    let mut seen = std::collections::HashSet::new();
    let mut files: Vec<String> = Vec::new();
    for ((_, root), label) in roots.iter().zip(labels.iter()) {
        let excludes = excludes_for(root);
        // The walk lists a folder's own entries before going deeper, so a
        // workspace `.gaviero` config root's `settings.json` is never cut.
        let listed = if want_dirs {
            list_workspace_dirs(root, per_root, &excludes)
        } else {
            list_workspace_files(root, per_root, &excludes)
        };
        for f in listed {
            let display = if multi_root && !label.is_empty() {
                format!("{}/{}", label, f)
            } else {
                f
            };
            if seen.insert(display.clone()) {
                files.push(display);
            }
        }
    }
    files
}

/// Completions for a field holding one path: the same sources as `/attach`,
/// with every match kept because the popup scrolls.
pub(super) fn path_completion_matches(app: &mut App, query: &str) -> Vec<String> {
    let trimmed = query.trim_start();
    if is_filesystem_query(trimmed) {
        return list_filesystem_entries(trimmed, None, usize::MAX);
    }
    completion::ensure_list(app, CompletionSource::WORKSPACE_FILES, query);
    crate::panels::agent_chat::match_file_paths(app.completion_list.paths(), query, usize::MAX)
}

/// Every workspace folder, listed like [`workspace_completion_files`].
pub(super) fn workspace_completion_dirs(app: &App) -> Vec<String> {
    completion_display_entries(
        &completion_named_roots(&app.workspace),
        |root| parse_exclude_patterns(&app.workspace, Some(root)),
        true,
    )
}

/// [`path_completion_matches`] for a field holding a folder.
pub(super) fn dir_completion_matches(app: &mut App, query: &str) -> Vec<String> {
    let trimmed = query.trim_start();
    if is_filesystem_query(trimmed) {
        let mut dirs = list_filesystem_entries(trimmed, None, usize::MAX);
        dirs.retain(|m| ends_with_separator(m));
        return dirs;
    }
    completion::ensure_list(app, CompletionSource::Dirs, query);
    crate::panels::agent_chat::match_file_paths(app.completion_list.paths(), query, usize::MAX)
}

/// `/add-dir` completions: folders only. An absolute or `~` query lists the
/// filesystem; anything else lists under the first workspace root, the base
/// `/add-dir` resolves a relative path against.
pub(super) fn folder_arg_matches(app: &App, query: &str) -> Vec<String> {
    let trimmed = query.trim_start();
    let base = (!is_filesystem_query(trimmed)).then(|| {
        app.workspace
            .roots()
            .first()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| std::path::PathBuf::from("."))
    });
    let mut dirs = list_filesystem_entries(trimmed, base.as_deref(), usize::MAX);
    dirs.retain(|m| ends_with_separator(m));
    dirs
}

/// Every directory entry matching the user's typed prefix.
///
/// The query is split into a parent directory (everything up to and
/// including the last `/` or `\`) and a filename prefix; entries in the
/// parent whose names start with the prefix are returned as the typed parent
/// plus the name, with a trailing separator for subdirectories. `~` is
/// expanded against `$HOME`.
fn list_filesystem_matches(query: &str) -> Vec<String> {
    list_filesystem_entries(query, None, usize::MAX)
}

pub(super) fn send_chat_message(app: &mut App) {
    // Codex needs MCP trust consent before its first turn when context7 or
    // `mcp.extraServers` are configured — without it a codex chat turn would
    // dispatch *silently* without them (they are gated on `codexTrust ==
    // granted`; gaviero's own server is not). When the active model is codex
    // and trust is still "unknown", open the consent dialog instead. The typed prompt stays in the input buffer (the dialog
    // captures all keys), and `handle_codex_trust_key` re-synthesizes the
    // codex config and replays this send on grant.
    if app.chat_state.effective_model().starts_with("codex:")
        && super::commands::should_prompt_codex_trust(app)
    {
        app.codex_trust_dialog = Some(super::state::CodexTrustDialog {
            pending: super::state::PendingAfterTrust::ChatSend,
        });
        return;
    }
    let conv_id = app.chat_state.active_conversation_id().to_string();
    // Mandatory turn review: the previous turn's file changes must be kept or
    // reverted first. The typed prompt stays in the input box.
    if super::turn_review::conv_has_pending_review(app, &conv_id) {
        super::turn_review::open_for_conv(app, Some(&conv_id));
        app.status_message = Some((
            "Review the previous turn's file changes first (a / r per file, A / R for all)"
                .to_string(),
            std::time::Instant::now(),
        ));
        return;
    }
    let prompt = app.chat_state.take_input();
    // Desktop-only inputs: draft attachments and the Alt+Y one-shot. The
    // remote path never consumes these (Plan A §2.4).
    let attachments = app.chat_state.take_attachments();
    let one_shot_auto = app.chat_state.auto_approve_next;
    app.chat_state.auto_approve_next = false;
    let _ = dispatch_prompt_core(app, &conv_id, prompt, attachments, one_shot_auto);
}

/// Parameterized prompt-dispatch core (Plan A §2.2 / §2.4): the single
/// implementation behind desktop Enter and remote `send_prompt`. Applies
/// the same model, effort, context, memory, Write Gate, and scope policies
/// either way, and consumes the SAME one-shot conversation flags
/// (`lite_next`, `workspace_wide_next`, no-inject) the desktop consumes.
/// Returns the accepted `turn_id`.
pub(crate) fn dispatch_prompt_core(
    app: &mut App,
    conv_id: &str,
    prompt: String,
    attachments: Vec<crate::panels::agent_chat::Attachment>,
    one_shot_auto_approve: bool,
) -> Result<String, String> {
    dispatch_prompt_with(app, conv_id, prompt, attachments, one_shot_auto_approve, None)
}

/// [`dispatch_prompt_core`], optionally for a prompt-queue item
/// (`queue_item`, `app/queue_run.rs`): that turn is tagged with the item id
/// in HISTORY, and the conversation's pending turn reviews do not hold it
/// back — the user chose to review queue blocks later, while the queue goes
/// on. Every other policy is the same as for a typed prompt.
pub(crate) fn dispatch_prompt_with(
    app: &mut App,
    conv_id: &str,
    prompt: String,
    attachments: Vec<crate::panels::agent_chat::Attachment>,
    one_shot_auto_approve: bool,
    queue_item: Option<String>,
) -> Result<String, String> {
    let Some(conv_idx) = app.chat_state.find_conv_idx(conv_id) else {
        return Err("unknown conversation".to_string());
    };
    let conv_id = conv_id.to_string();
    if app.chat_state.conversations[conv_idx].is_streaming
        || app.chat_state.conversations[conv_idx].has_running_background_agents()
    {
        return Err("conversation is already streaming".to_string());
    }
    if queue_item.is_none() && super::turn_review::conv_has_pending_review(app, &conv_id) {
        return Err("the previous turn's file changes are awaiting review".to_string());
    }
    // Remote dispatch cannot grant codex MCP trust — that consent dialog is
    // desktop-only. The desktop wrapper intercepts before reaching here.
    if app
        .chat_state
        .effective_model_at(conv_idx)
        .starts_with("codex:")
        && super::commands::should_prompt_codex_trust(app)
    {
        return Err("Codex requires a one-time trust consent on the desktop first".to_string());
    }
    super::turn_check::cancel_for_conv(app, &conv_id);
    let root = app
        .workspace
        .roots()
        .first()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    // Prefer the active buffer's workspace folder as the planner / memory
    // scope root: if the user is editing `frontend/Cargo.toml`, scope graph
    // and memory queries to the `frontend` folder rather than the whole
    // workspace. Falls back to `None` when there's no buffer or the buffer
    // is outside every workspace folder; downstream code then uses `root`
    // (memory through `chat_memory::memory_scope_folder`).
    // The CLI cwd (`SessionConstruction.workspace_root`) is *not* affected —
    // the agent still runs from the primary `root` and reaches siblings via
    // `--add-dir`, so cross-folder reads/edits still work.
    let active_buffer_path = app
        .buffers
        .get(app.active_buffer)
        .and_then(|b| b.path.clone());
    // `/workspace` arms a one-shot opt-out: when set, ignore the focused
    // buffer's folder and let the planner fall back to the workspace
    // primary scope for this turn. Self-clears on dispatch.
    let workspace_wide = {
        let conv = &mut app.chat_state.conversations[conv_idx];
        let armed = conv.workspace_wide_next;
        conv.workspace_wide_next = false;
        armed
    };
    // One-shot bootstrap overrides consumed on dispatch.
    let (lite_turn, no_inject_turn, inject_arms_next, context_mode_override) = {
        let conv = &mut app.chat_state.conversations[conv_idx];
        let lite = conv.lite_next;
        let no_inject = conv.no_inject_next;
        let inject_arms = conv.inject_arms_next;
        let mode_override = conv.context_mode_override;
        conv.lite_next = false;
        conv.no_inject_next = false;
        conv.inject_arms_next = gaviero_core::context_planner::BootstrapArms::none();
        (lite, no_inject, inject_arms, mode_override)
    };
    let focused_folder: Option<std::path::PathBuf> = if workspace_wide {
        None
    } else {
        active_buffer_path
            .as_deref()
            .and_then(|p| app.workspace.folder_for_path(p))
            .map(|p| p.to_path_buf())
    };
    let turn_id = format!(
        "{}-{}",
        conv_id,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    );
    // Module context is meaningful only inside a focused workspace folder.
    // In particular, `/workspace` clears `focused_folder`, so a workspace-wide
    // turn cannot accidentally inherit the active buffer's module.
    let pending_module_path = focused_folder.as_deref().and_then(|folder| {
        active_buffer_path
            .as_deref()
            .and_then(|path| gaviero_core::memory::module_path_for_file(folder, path))
    });

    app.chat_state.add_user_message_at(conv_idx, &prompt);
    if let Some(message) = app.chat_state.conversations[conv_idx].messages.last_mut() {
        message.turn_id = Some(turn_id.clone());
    }
    // Remote projection: the prompt itself is a message the mirror must see.
    // The observer-driven `MessageComplete` path only covers the agent's
    // reply (and projects `messages.last()`, which by then is the assistant),
    // so a desktop-typed prompt used to reach the phone only through a later
    // full snapshot — the phone showed the reply streaming with no prompt
    // above it. Both desktop Enter and remote `send_prompt` funnel through
    // this function, so one push here covers both.
    if let Some(message) = app.chat_state.conversations[conv_idx]
        .messages
        .last()
        .map(crate::app::projection::message_dto)
    {
        app.remote.push_frame(
            gaviero_remote::envelope::ServerFrame::MessageComplete(
                gaviero_remote::envelope::MessageComplete {
                    conv_id: conv_id.clone(),
                    message,
                },
            ),
        );
        app.remote.bump_global();
    }
    // Crash durability: conversations only reach disk on a clean quit
    // (`main.rs` calls `save_session` once, after the event loop breaks), so
    // a panic or a killed terminal would otherwise lose every prompt typed
    // since the last clean exit. Journal it here — before the agent is
    // spawned — so the prompt survives even a crash mid-turn. Both the
    // desktop Enter path and the remote `send_prompt` reducer funnel through
    // this function, so both are covered. Best-effort: a journal failure must
    // never block the user's turn.
    {
        let key = app.workspace_key();
        let conv = &app.chat_state.conversations[conv_idx];
        if let Err(e) =
            gaviero_core::session_journal::append_prompt(&key, &conv.id, &conv.title, &prompt)
        {
            tracing::warn!("prompt journal append failed: {e:#}");
        }
    }
    {
        let conv = &mut app.chat_state.conversations[conv_idx];
        conv.pending_turn_id = Some(turn_id.clone());
        // "Allow this MCP server for the rest of the prompt" and "allow all
        // for this prompt" end here.
        conv.turn_allowed_tools.clear();
        conv.turn_allow_all = false;
        conv.pending_module_path = pending_module_path.clone();
        conv.pending_focused_folder = focused_folder.clone();
        conv.is_streaming = true;
        conv.streaming_status = "Connecting...".to_string();
        conv.streaming_started_at = Some(std::time::Instant::now());
        conv.bump_revision();
    }

    let tx = app.event_tx.clone();
    let wg = app.write_gate.clone();

    let named_roots = completion_named_roots(&app.workspace);
    let active_repo_id = focused_folder
        .as_ref()
        .map(|p| gaviero_core::memory::scope::hash_path(p));
    let (task_text, mut resolved_skills_buf, skill_warnings) =
        crate::panels::agent_chat::parse_skill_invocations(
            &prompt,
            &app.skill_catalog,
            active_repo_id.as_deref(),
        );
    for w in skill_warnings {
        app.chat_state
            .add_system_message(&format!("Skill warning ({}): {}", w.name, w.message));
    }
    let refs = crate::panels::agent_chat::parse_file_references(&task_text);
    // Protected files never reach the prompt: `.gaviero/settings.json` is the
    // only way to exempt one, so the refusal is final for this turn.
    let fallback_root: std::path::PathBuf = focused_folder
        .clone()
        .or_else(|| app.workspace.folders().first().map(|f| f.path.clone()))
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    // `/add-dir` folders: their files are named by absolute path in the
    // prompt, since the agent works in the workspace, and are checked against
    // the workspace policy (`fallback_root`), never the grant's own settings.
    let grant_roots = chat_grant_roots(app, conv_idx);
    let mut file_refs: Vec<(String, String)> = Vec::new();
    for rel_path in &refs {
        let (abs_path, label) = match resolve_at_path(rel_path, &named_roots) {
            Some(abs_path) => (abs_path, rel_path.clone()),
            None => match resolve_grant_path(rel_path, &grant_roots) {
                Some(abs_path) => {
                    let label = abs_path.to_string_lossy().replace('\\', "/");
                    (abs_path, label)
                }
                None => continue,
            },
        };
        if let Some(reason) = protected_ref_refusal(&abs_path, &named_roots, &fallback_root) {
            app.chat_state
                .add_system_message(&format!("Not sent to the agent: {reason}"));
            continue;
        }
        if let Ok(content) = std::fs::read_to_string(&abs_path) {
            file_refs.push((label, content));
        }
    }

    let mut cli_file_attachments: Vec<std::path::PathBuf> = Vec::new();
    for attach in &attachments {
        if let Some(reason) = protected_ref_refusal(&attach.path, &named_roots, &fallback_root) {
            app.chat_state
                .add_system_message(&format!("Not sent to the agent: {reason}"));
            continue;
        }
        match attach.kind {
            crate::panels::agent_chat::AttachmentKind::Text => {
                if let Ok(content) = std::fs::read_to_string(&attach.path) {
                    file_refs.push((attach.display_name.clone(), content));
                }
            }
            crate::panels::agent_chat::AttachmentKind::Image => {
                cli_file_attachments.push(attach.path.clone());
            }
        }
    }

    // Path rules only add skills behind the ones the prompt called.
    let called_skills = resolved_skills_buf.len();
    {
        let mut candidate_paths: Vec<String> = Vec::new();
        if let (Some(folder), Some(buf)) = (focused_folder.as_ref(), active_buffer_path.as_ref())
            && let Ok(rel) = buf.strip_prefix(folder)
        {
            candidate_paths.push(rel.to_string_lossy().replace('\\', "/"));
        }
        for (path, _) in &file_refs {
            candidate_paths.push(path.replace('\\', "/"));
        }
        resolved_skills_buf = gaviero_core::skills::union_path_lazy_skills(
            &app.skill_catalog,
            &candidate_paths,
            resolved_skills_buf,
        );
    }

    // Claude session reuse: on the first turn of a conversation,
    // `resume_session_id` is None and we send bootstrap context (graph +
    // memory + prior history). Claude replies with a `SystemInit` event
    // carrying a fresh session id, which the controller stores on the
    // `Conversation`. On every subsequent turn we pass that id back via
    // `--resume` and send only the new user message — Claude retains
    // history server-side, eliminating per-turn tempfile bloat.
    let model = app.chat_state.effective_model_at(conv_idx).to_string();

    // M1: lazy-init the per-conversation SessionLedger now that we know the
    // model (needed by the ProviderProfile factory). The ledger is the
    // canonical first-turn check (V9 §11 M1: "Ledger replaces ad-hoc
    // is_first_turn logic"). Today's `claude_session_id.is_none()` and
    // `ledger.is_first_turn()` are equivalent — the M4 invalidation logic
    // makes them diverge meaningfully when persisted state goes stale.
    let runtime = gaviero_core::context_planner::RuntimeConfig {
        ollama_base_url: Some(app.chat_state.agent_settings.ollama_base_url.clone()),
    };
    let provider_profile = gaviero_core::context_planner::build_provider_profile(
        &gaviero_core::context_planner::ModelSpec::parse(&model),
        &runtime,
    );

    // In workspace mode (multi-folder), every sibling folder is forwarded to
    // the agent CLI as a `--add-dir`. The primary cwd is `root`; siblings are
    // every other folder. Empty in single-folder mode.
    let additional_roots: Vec<std::path::PathBuf> = {
        let folders = app.workspace.folders();
        if folders.len() <= 1 {
            Vec::new()
        } else {
            folders
                .iter()
                .map(|f| f.path.clone())
                .filter(|p| p != &root)
                .collect()
        }
    };

    // History: this is the only place that holds the verbatim prompt before
    // the agent is spawned. Every later capture point for this turn runs
    // inside the turn's own task, in order — the provider's usage lands
    // before the task ends the turn — so no end deferral is needed.
    app.history.begin_turn(
        &conv_id,
        &turn_id,
        gaviero_core::history::TurnStart {
            provider: provider_profile.provider.clone(),
            model: model.clone(),
            conv_title: Some(app.chat_state.conversations[conv_idx].title.clone()),
            workspace_root: root.to_string_lossy().replace('\\', "/"),
            prompt: prompt.clone(),
            prompt_bytes: 0,
            prompt_truncated: false,
            input_tokens_est: None,
            estimator: None,
            after_reset: app.chat_state.conversations[conv_idx].take_reset_mark(),
            model_resolved: Some(gaviero_core::harness::resolve_model_spec(&model)),
            harness: Some(gaviero_core::harness::HarnessStamp::collect(
                crate::BUILD,
                &root,
                &additional_roots,
            )),
            queue_item,
            skills: skills_used(&resolved_skills_buf, called_skills),
        },
        false,
    );
    let history = app.history.clone();

    // Phase 6 (decision 1): a provider whose enforcement is structurally
    // absent is *declared* absent, not silently unenforced. Disclose it once
    // per conversation, in the transcript, so the user knows this agent's tool
    // policy is not gaviero's to enforce. Idempotence is by content — the
    // notice is a persisted `System` message, so a conversation restored from
    // disk does not re-announce it on every turn.
    if let Some(notice) = provider_profile
        .tool_enforcement
        .ui_disclosure(&provider_profile.provider)
    {
        let announced = app.chat_state.conversations[conv_idx]
            .messages
            .iter()
            .any(|m| m.role == crate::panels::agent_chat::ChatRole::System && m.content == notice);
        if !announced {
            app.chat_state.add_system_message_at(conv_idx, &notice);
        }
    }

    {
        let conv = &mut app.chat_state.conversations[conv_idx];
        let current_fp =
            gaviero_core::context_planner::PlannerFingerprint::from_profile(&provider_profile);
        // Step 1: rehydrate or lazy-init the ledger.
        if conv.session_ledger.is_none() {
            // M4: if this is the first send after restore from disk,
            // rehydrate the ledger from persisted state. Otherwise start a
            // fresh ledger seeded from the current profile.
            let ledger = match conv.pending_persisted_ledger.take() {
                Some(persisted) => gaviero_core::context_planner::SessionLedger::from_persisted(
                    persisted,
                    &provider_profile,
                ),
                None => gaviero_core::context_planner::SessionLedger::new(
                    &provider_profile,
                    current_fp.clone(),
                ),
            };
            conv.session_ledger = Some(ledger);
        }
        // Step 2: run the fingerprint check on EVERY send, not only on
        // lazy-init. The model can change mid-conversation via `/model`,
        // which must invalidate the handle so haiku doesn't silently
        // resume a session Claude opened under sonnet. V9 §11 M4
        // acceptance: "Model change invalidates stored handle".
        if let Some(ref mut ledger) = conv.session_ledger
            && ledger.invalidate_if_fingerprint_changed(&current_fp)
        {
            // Also drop the legacy `claude_session_id` mirror so the
            // next turn passes no `--resume` flag.
            conv.claude_session_id = None;
        }
    }
    // Read the (possibly invalidated) legacy handle AFTER the lazy-init
    // block above — `invalidate_if_fingerprint_changed` may have cleared
    // it when the model changed since save. Reading earlier would leak
    // the stale id into `AgentOptions::resume_session_id` and Claude
    // would silently accept the old session, defeating the invalidation.
    //
    // Cursor stores its resume id exclusively on the typed ledger handle
    // (`ContinuityHandle::CursorThreadId`) — no legacy mirror — so
    // branch on the resolved provider here.
    let resume_session_id = match provider_profile.provider.as_str() {
        "cursor" => app.chat_state.conversations[conv_idx]
            .session_ledger
            .as_ref()
            .and_then(|l| l.continuity_handle.as_ref())
            .and_then(|h| match h {
                gaviero_core::context_planner::ContinuityHandle::CursorThreadId(id) => {
                    Some(id.clone())
                }
                _ => None,
            }),
        // agy, like Cursor, keeps its resume id only on the typed ledger
        // handle; the ACP session passes it to `session/resume`.
        "agy" => app.chat_state.conversations[conv_idx]
            .session_ledger
            .as_ref()
            .and_then(|l| l.continuity_handle.as_ref())
            .and_then(|h| match h {
                gaviero_core::context_planner::ContinuityHandle::AcpSessionId(id) => {
                    Some(id.clone())
                }
                _ => None,
            }),
        _ => app.chat_state.conversations[conv_idx]
            .claude_session_id
            .clone(),
    };
    let is_first_turn = app.chat_state.conversations[conv_idx]
        .session_ledger
        .as_ref()
        .map(|l| l.is_first_turn())
        .unwrap_or(true);

    // `/handoff`: the kept exchanges ride along exactly when the transcript
    // would be re-inlined — the first turn of a native session (Claude,
    // Cursor keep it from then on), every turn of a replayed one (codex,
    // dsh, deepseek, ollama rebuild context each turn). After the user's
    // prompt, which stays first. Not on a slash command: Claude runs one
    // only when it is the whole message.
    let task_text = crate::panels::agent_chat::with_carried_context(
        task_text,
        app.chat_state.conversations[conv_idx]
            .carried_context
            .as_deref(),
        is_first_turn,
    );

    // Conversation history is only inlined on the first turn AND when the
    // conversation's `transcript_inline_mode` allows it. On resumed turns
    // Claude already has the history and re-sending wastes tokens + risks
    // Claude's Read-tool size limits on the prompt tempfile. After
    // /reset (Suppress) the user explicitly asked to start fresh, so the
    // visible transcript stays in the panel but does not re-enter the prompt.
    let inline_mode = app.chat_state.conversations[conv_idx].transcript_inline_mode;
    let inline_transcript = match inline_mode {
        crate::panels::agent_chat::TranscriptInlineMode::Auto => is_first_turn,
        crate::panels::agent_chat::TranscriptInlineMode::Suppress => false,
        crate::panels::agent_chat::TranscriptInlineMode::Force => true,
    };
    let context: Vec<(String, String)> = if inline_transcript {
        app.chat_state
            .context_messages_at(conv_idx)
            .into_iter()
            .rev()
            .skip(1)
            .rev()
            .map(|(r, c)| (r.to_string(), c.to_string()))
            .collect()
    } else {
        Vec::new()
    };

    // The last gate: a saved conversation or a settings default can still
    // pair an effort with a model that lacks it.
    let effort = gaviero_core::swarm::backend::effort::fit_effort(
        app.chat_state.effective_model_at(conv_idx),
        app.chat_state.effective_effort_at(conv_idx),
    )
    .to_string();
    let max_tokens = app.chat_state.agent_settings.max_tokens;
    // Per-conversation persistent flag OR the desktop's consumed one-shot.
    let auto_approve = app.chat_state.conversations[conv_idx].auto_approve || one_shot_auto_approve;

    let (agent_available_tools, agent_approved_tools) =
        app.workspace.resolve_agent_tools(Some(&root));
    // The in-process loop's twin of the enforcement disclosure above: tools
    // named in `agent.availableTools` (or extra MCP servers) it cannot serve
    // are declared once per conversation, not silently skipped. Idempotent by
    // content, like the notice above.
    if let Some(notice) = gaviero_core::agent_session::tool_agent::tool_agent_disclosure(
        &agent_available_tools,
        &provider_profile,
        &app.workspace,
        Some(&root),
    ) {
        let announced = app.chat_state.conversations[conv_idx]
            .messages
            .iter()
            .any(|m| m.role == crate::panels::agent_chat::ChatRole::System && m.content == notice);
        if !announced {
            app.chat_state.add_system_message_at(conv_idx, &notice);
        }
    }
    // `/add-dir` grants the provider cannot enforce: say so once per
    // conversation, same idempotent-by-content rule as above.
    if !app.chat_state.conversations[conv_idx]
        .session_read_folders
        .is_empty()
        && let Some(notice) = crate::panels::agent_chat::add_dir_unsupported_notice(
            app.chat_state.effective_model_at(conv_idx),
        )
    {
        let announced = app.chat_state.conversations[conv_idx]
            .messages
            .iter()
            .any(|m| m.role == crate::panels::agent_chat::ChatRole::System && m.content == notice);
        if !announced {
            app.chat_state.add_system_message_at(conv_idx, notice);
        }
    }
    // Shell policy from the same cascade, handed to the session so the
    // in-process tool-agent and the Codex command gate never re-read the
    // settings file themselves.
    let tool_policy = Some(
        gaviero_core::agent_session::tool_agent::policy::ToolPolicy::from_workspace(
            &app.workspace,
            Some(&root),
        ),
    );

    // M6: `resume_session_id` deprecated; ClaudeSession reads it from
    // `ContinuityHandle` instead. This construction site feeds
    // `LegacyAgentSession` (Ollama/Codex) and `ClaudeSession` both;
    // `ClaudeSession::new` reads the field to initialize its handle.
    // Allow stays until M10 removes the field.
    #[allow(deprecated)]
    let options = gaviero_core::acp::session::AgentOptions {
        effort,
        max_tokens,
        auto_approve,
        available_tools: Some(agent_available_tools),
        approved_tools: Some(agent_approved_tools),
        tool_policy,
        exposed_tools: Some(gaviero_core::mcp::resolve_exposed_tools(
            &app.workspace,
            Some(&root),
        )),
        resume_session_id,
        // `/add-dir` grants: read-only folders for this conversation.
        session_read_folders: app.chat_state.conversations[conv_idx]
            .session_read_folders
            .clone(),
        transcript: transcript_options(app, conv_idx, &turn_id, &provider_profile.provider)
            .map(Box::new),
        ..gaviero_core::acp::session::AgentOptions::default()
    };

    let memory = app.memory.clone();
    let memory_writer = app.memory_writer.clone();
    // B2: clone the reranker handle + cfg so the spawned future can
    // pass them to `retrieve_for_chat_with_reranker` without holding
    // an `&App` reference across `.await`.
    let memory_reranker = app.memory_reranker.clone();
    let memory_rerank_cfg = app.memory_rerank_cfg.clone();
    let chat_injection_config = app.workspace.resolve_chat_injection_config(Some(&root));
    let retrieval_cfg = app.workspace.resolve_retrieval_config(Some(&root));
    let manifests_enabled = app
        .workspace
        .resolve_setting(
            gaviero_core::workspace::settings::MEMORY_MANIFESTS_ENABLED,
            Some(&root),
        )
        .as_bool()
        .unwrap_or(true);
    let capture_candidate_pool = app
        .workspace
        .resolve_setting(
            gaviero_core::workspace::settings::MEMORY_MANIFESTS_CAPTURE_POOL,
            Some(&root),
        )
        .as_bool()
        .unwrap_or(true);
    // B2: pull embedder + reranker names so the manifest reflects what
    // produced the candidate pool. Stale only when the user changes
    // settings mid-session — the manifest still records the *old* name
    // for that turn, which is correct.
    let embedder_name = app
        .memory
        .as_ref()
        .map(|m| m.embedder().name().to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let reranker_name = if app
        .workspace
        .resolve_setting(
            gaviero_core::workspace::settings::MEMORY_RERANKER_ENABLED,
            Some(&root),
        )
        .as_bool()
        .unwrap_or(false)
    {
        Some(
            app.workspace
                .resolve_setting(
                    gaviero_core::workspace::settings::MEMORY_RERANKER_MODEL,
                    Some(&root),
                )
                .as_str()
                .unwrap_or("none")
                .to_string(),
        )
    } else {
        None
    };
    let read_ns = app.chat_state.agent_settings.read_namespaces.clone();
    let ollama_base_url = app.chat_state.agent_settings.ollama_base_url.clone();
    let graph_budget_tokens = app.chat_state.agent_settings.graph_budget_tokens;
    let anchor_budget_tokens = app.chat_state.agent_settings.anchor_budget_tokens;
    let bootstrap_tier_override = app
        .chat_state
        .agent_settings
        .bootstrap_tier_override
        .clone();
    let graph_services = app.graph_services.clone();
    // Planner scope root: focused folder (active buffer's folder) takes
    // precedence over the workspace-wide graph root, so first-turn graph
    // and memory blocks narrow to the folder the user is actually editing.
    // Both fall back to the primary `root` for single-folder workspaces.
    // When `/workspace` was armed, `focused_folder` is forced to None
    // above so the planner falls back to the workspace primary, AND
    // every other folder is forwarded as a planner extra so memory +
    // graph context spans the whole workspace.
    let graph_root = focused_folder.clone().unwrap_or_else(|| {
        app.graph_workspace_root
            .clone()
            .unwrap_or_else(|| root.clone())
    });
    let graph_excludes = parse_exclude_patterns(&app.workspace, Some(&graph_root));
    // Owned storage for the planner's `extra_folder_paths` / `extra_repo_maps`
    // slices. Only populated when `/workspace` armed the next turn AND the
    // workspace is multi-folder. Each entry is a folder path different from
    // `graph_root` (the planner's primary). The repo maps are built lazily
    // inside the spawn task because building blocks; the path list is
    // captured eagerly so the task knows which folders to fetch.
    let extra_workspace_folders: Vec<std::path::PathBuf> = if workspace_wide {
        app.workspace
            .folders()
            .iter()
            .map(|f| f.path.clone())
            .filter(|p| p != &graph_root)
            .collect()
    } else {
        Vec::new()
    };
    let extra_workspace_excludes: Vec<Vec<String>> = extra_workspace_folders
        .iter()
        .map(|p| parse_exclude_patterns(&app.workspace, Some(p)))
        .collect();

    // Seed paths for graph ranking: explicit @file refs + active buffer (if any), made relative to workspace root.
    let mut graph_seeds: Vec<String> = refs.clone();
    if let Some(buf) = app.buffers.get(app.active_buffer)
        && let Some(p) = buf.path.as_deref()
        && let Ok(rel) = p.strip_prefix(&graph_root)
    {
        graph_seeds.push(rel.to_string_lossy().to_string());
    }
    graph_seeds.sort();
    graph_seeds.dedup();

    // Snapshot the ledger for the spawn task. The planner only reads it in
    // M2 (no mutation), so a clone is safe. The canonical ledger lives on
    // the Conversation and is updated by the SystemInit event handler in
    // the controller — same lifecycle as `claude_session_id`.
    let ledger_snapshot = app.chat_state.conversations[conv_idx]
        .session_ledger
        .clone()
        .expect("session_ledger initialized above");
    let provider_profile_clone = provider_profile.clone();
    // PUSH→PULL Phase 4: an explicit `agent.bootstrapTier` setting overrides the
    // capability-derived tier (e.g. force a known-good local tool-caller onto
    // the thin-anchor path). Empty → derived tier.
    let resolved_tier = gaviero_core::context_planner::resolve_bootstrap_tier(
        &provider_profile_clone,
        Some(bootstrap_tier_override.as_str()),
    );

    // Turn capture covers every folder the agent can write to: the primary
    // root plus the `--add-dir` siblings, each pruned by its `files.exclude`.
    // Gitignored files are left out except the `turnReview.includeIgnored`
    // folders.
    let turn_capture = app.turn_capture.clone();
    let capture_scope = {
        let mut roots = vec![root.clone()];
        roots.extend(additional_roots.iter().cloned());
        let mut excludes: Vec<String> = Vec::new();
        let mut include_ignored: Vec<String> = Vec::new();
        for r in &roots {
            for p in parse_exclude_patterns(&app.workspace, Some(r)) {
                if !excludes.contains(&p) {
                    excludes.push(p);
                }
            }
            for f in parse_include_ignored_folders(&app.workspace, Some(r)) {
                if !include_ignored.contains(&f) {
                    include_ignored.push(f);
                }
            }
        }
        gaviero_core::turn_capture::CaptureScope {
            roots,
            excludes,
            include_ignored,
        }
    };

    let conv_id_clone = conv_id.clone();
    let conv_id_outer = conv_id.clone();
    let turn_id_clone = turn_id.clone();
    // Per-turn cancellation token. The host (`cancel_agent`) fires this on
    // Ctrl+C; the session observes it and runs revert/cleanup before
    // returning. Cloned into the spawned task and into `SessionConstruction`.
    let cancel_token = tokio_util::sync::CancellationToken::new();
    let task_cancel = cancel_token.clone();
    let session_cancel = cancel_token.clone();
    let topology_config = app.workspace.resolve_topology_config(Some(&graph_root));
    let topology_cache = app.topology_cache.clone();
    let planner_task_text = task_text.clone();
    let planner_resolved_skills = resolved_skills_buf.clone();
    let bootstrap_mode =
        context_mode_override.unwrap_or(app.chat_state.agent_settings.bootstrap_mode);
    let bootstrap_one_shot = if lite_turn {
        Some(gaviero_core::context_planner::BootstrapOneShot::Lite)
    } else if no_inject_turn {
        Some(gaviero_core::context_planner::BootstrapOneShot::NoInject)
    } else {
        None
    };
    let bootstrap_arms = gaviero_core::context_planner::resolve_chat_bootstrap_arms(
        bootstrap_mode,
        is_first_turn,
        bootstrap_one_shot,
        inject_arms_next,
    );
    let bootstrap_outline = bootstrap_arms.outline;
    let bootstrap_memory = bootstrap_arms.memory;
    let bootstrap_impact = bootstrap_arms.impact;
    let bootstrap_topology = bootstrap_arms.topology && topology_config.enabled;
    // The live in-process MCP server, when `Event::MemoryReady` has spawned one
    // successfully. Captured before the task because `app` is not moved into
    // it. In-process API providers (`deepseek:`, `ollama:`) run gaviero's own
    // agent loop, so this handle is their only route to the retrieval tools;
    // when it is `None` the session simply advertises no pull stanza.
    let mcp_tool_server = app.mcp_tool_server.clone();
    // Write claims: the turn registers its own writer, publishes what its
    // tools write, and (unless `turnReview.attribution` is off) leaves out of
    // its review what another writer provably wrote.
    let claims_journal = app.claims_journal.clone();
    let conv_title = app.chat_state.conversations[conv_idx].title.clone();
    let attribution_on = app
        .workspace
        .resolve_setting(
            gaviero_core::workspace::settings::TURN_REVIEW_ATTRIBUTION,
            Some(&root),
        )
        .as_bool()
        .unwrap_or(true);
    let trace_writes = app.workspace.trace_writes(Some(&root));
    let hook_files = {
        use gaviero_core::swarm::backend::shared::{is_agy_model, is_cursor_model};
        (is_cursor_model(&model), is_agy_model(&model))
    };
    // The command to run on this turn's result, as it is set now.
    let check = super::turn_check::for_turn(app).unwrap_or_else(|why| {
        app.chat_state.add_system_message_at(conv_idx, &why);
        None
    });
    // The project's card dir (beside a workspace file, else the first
    // folder): its pinned follow-ups go into the turn with the memory arm.
    let follow_ups_dir = app.workspace.gaviero_dir().parent().map(|p| p.to_path_buf());
    let task = tokio::spawn(async move {
        {
            let mut gate = wg.lock().await;
            tracing::info!(
                "Registering conv {} as Deferred (default mode stays {:?})",
                conv_id_clone,
                gate.mode()
            );
            gate.set_conv_mode(conv_id_clone.clone(), WriteMode::Deferred);
        }

        // M2: Chat hands the planner the raw memory + repo_map references
        // and lets it own bootstrap policy. The TUI no longer decides what
        // to inject — it only acquires the resources and pre-computes
        // impact text (which lives in a `!Send` GraphStore, so it must be
        // built inside spawn_blocking; M3 wires `graph_store` into the
        // planner directly and removes this carrier).
        //
        // Follow-up turns: the planner's `is_first_turn()` check returns
        // false (the controller's SystemInit handler bumps `turn_count`
        // after Claude acknowledges turn 1), so memory + graph selections
        // come back empty and `render_chat_selections` emits just the
        // user message (V9 §11 M2 acceptance: "turn 2+ transmits only
        // new user message").
        //
        let repo_map_fut = async {
            if bootstrap_outline {
                crate::app::session::repo_map_for(&graph_services, &graph_root).await
            } else {
                None
            }
        };
        let topology_fut = async {
            if bootstrap_topology {
                crate::app::session::get_or_build_topology_cached(
                    topology_cache.clone(),
                    graph_root.clone(),
                    graph_excludes.clone(),
                    topology_config.clone(),
                )
                .await
            } else {
                None
            }
        };
        let (repo_map_arc, primary_topology) = tokio::join!(repo_map_fut, topology_fut);

        // Workspace-wide extras: each sibling folder's live repo map. Only
        // on first turn (planner skips bootstrap context on follow-ups) AND
        // when `/workspace` was armed (otherwise the list is empty).
        let extra_repo_map_arcs: Vec<std::sync::Arc<gaviero_core::repo_map::RepoMap>> =
            if bootstrap_outline && !extra_workspace_folders.is_empty() {
                let mut out = Vec::with_capacity(extra_workspace_folders.len());
                for folder in extra_workspace_folders.iter() {
                    if let Some(rm) = crate::app::session::repo_map_for(&graph_services, folder).await
                    {
                        out.push(rm);
                    }
                }
                out
            } else {
                Vec::new()
            };

        let mut extra_topology_owned: Vec<(String, String)> = Vec::new();
        if bootstrap_topology && !extra_workspace_folders.is_empty() {
            for (i, folder) in extra_workspace_folders.iter().enumerate() {
                let label = folder
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("folder")
                    .to_string();
                if let Some(body) = crate::app::session::get_or_build_topology_cached(
                    topology_cache.clone(),
                    folder.clone(),
                    extra_workspace_excludes.get(i).cloned().unwrap_or_default(),
                    topology_config.clone(),
                )
                .await
                {
                    extra_topology_owned.push((label, body));
                }
            }
        }
        let extra_topology_refs: Vec<(&str, &str)> = extra_topology_owned
            .iter()
            .map(|(label, body)| (label.as_str(), body.as_str()))
            .collect();

        // PUSH→PULL Phase 2: pick the impact render by provider tier.
        //   - no impact arm            → nothing
        //   - explicit /inject impact|all → full ranked push (any tier)
        //   - strong, tool-capable     → thin count summary (pull via blast_radius)
        //   - small-local              → full push (kept until proven non-inferior)
        // An empty change buffer yields no seeds, so both paths return None.
        let impact_service = graph_services.for_root(&graph_root).cloned();
        let impact_text = match impact_service {
            _ if !bootstrap_impact => None,
            None => None,
            Some(service)
                if bootstrap_arms.explicit
                    || resolved_tier != gaviero_core::context_planner::BootstrapTier::Strong =>
            {
                crate::app::session::compute_impact_text(service, graph_seeds.clone()).await
            }
            Some(service) => {
                crate::app::session::compute_impact_summary(service, graph_seeds.clone()).await
            }
        };

        let seed_paths_buf: Vec<std::path::PathBuf> = if bootstrap_outline || bootstrap_impact {
            graph_seeds.iter().map(std::path::PathBuf::from).collect()
        } else {
            Vec::new()
        };
        let read_ns_for_planner: &[String] = if bootstrap_outline || bootstrap_memory {
            &read_ns
        } else {
            &[]
        };
        // PUSH→PULL Phase 1: pick the outline budget by provider tier.
        //   - no outline arm           → 0 (nothing injected)
        //   - explicit /inject all|outline → full push (any tier)
        //   - strong, tool-capable     → thin anchor (pull bodies via MCP tools)
        //   - small-local              → full push (kept until proven non-inferior)
        let budget_for_planner: usize = if !bootstrap_outline {
            0
        } else if bootstrap_arms.explicit {
            graph_budget_tokens
        } else if resolved_tier == gaviero_core::context_planner::BootstrapTier::Strong {
            anchor_budget_tokens
        } else {
            graph_budget_tokens
        };

        let mut local_ledger = ledger_snapshot;
        // Borrow slices for the planner. Owned storage above lives for
        // the duration of the spawned task so these references are safe.
        let extra_folder_path_refs: Vec<&std::path::Path> = extra_workspace_folders
            .iter()
            .map(|p| p.as_path())
            .collect();
        let extra_repo_map_refs: Vec<&gaviero_core::repo_map::RepoMap> =
            extra_repo_map_arcs.iter().map(|a| a.as_ref()).collect();
        let planner_input = gaviero_core::context_planner::PlannerInput {
            user_message: &planner_task_text,
            explicit_refs: &[],
            seed_paths: &seed_paths_buf,
            provider_profile: &provider_profile_clone,
            read_namespaces: read_ns_for_planner,
            graph_budget_tokens: budget_for_planner,
            memory_query_override: None,
            memory_limit: 5,
            file_ref_blobs: &[],
            pre_fetched_impact_text: impact_text.as_deref(),
            pre_fetched_graph_context: None,
            pre_fetched_memory_context: if bootstrap_memory && chat_injection_config.enabled {
                // Chat injection owns turn-1 memory. An empty Some short-circuits
                // ContextPlanner::collect_memory so render_memory_block does not
                // concatenate planner retrieve + <project_memory>. Swarm keeps a
                // real pre-fetched bundle string.
                Some("")
            } else {
                None
            },
            extra_folder_paths: &extra_folder_path_refs,
            extra_repo_maps: &extra_repo_map_refs,
            topology_config: topology_config.clone(),
            pre_fetched_topology: primary_topology.as_deref(),
            extra_topology_blocks: &extra_topology_refs,
            resolved_skills: &planner_resolved_skills,
            bootstrap_arms,
        };

        let selections = {
            let mut planner = gaviero_core::context_planner::ContextPlanner {
                memory: memory.as_ref(),
                repo_map: repo_map_arc.as_deref(),
                ledger: &mut local_ledger,
                workspace_root: &graph_root,
            };
            match tokio::time::timeout(
                std::time::Duration::from_secs(5),
                planner.plan(&planner_input),
            )
            .await
            {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => {
                    tracing::error!("planner error: {}", e);
                    gaviero_core::context_planner::PlannerSelections::default()
                }
                Err(_) => {
                    tracing::warn!(
                        "Planner timed out after 5s, proceeding without bootstrap context"
                    );
                    gaviero_core::context_planner::PlannerSelections::default()
                }
            }
        };

        // Tier S / S1 + S4: chat memory auto-injection and manifest
        // persistence. Both are owned by `context_planner::chat_memory`
        // so CLI / headless callers reach the same path. The TUI
        // contributes only TUI-specific bits: emitting the
        // `ChatMemoryInjected` event for the panel and supplying
        // workspace-resolved configs.
        let (chat_injection, memory_tok) =
            if let Some(mem) = memory.as_ref().filter(|_| bootstrap_memory) {
                let reranker_ref: Option<&dyn gaviero_core::memory::Reranker> =
                    memory_reranker.as_deref();
                let outcome = gaviero_core::context_planner::perform_injection_with_module(
                    gaviero_core::context_planner::ChatMemoryRequest {
                        stores: mem,
                        writer: memory_writer.as_ref(),
                        workspace_root: &root,
                        // Same folder the post-turn writer uses (controller),
                        // so a turn with no tab inside a folder still reads
                        // the primary folder's repo memories.
                        folder_root: Some(super::chat_memory::memory_scope_folder(
                            focused_folder.as_deref(),
                            &root,
                        )),
                        user_prompt: &prompt,
                        turn_id: &turn_id_clone,
                        session_id: &conv_id_clone,
                        injection_config: &chat_injection_config,
                        retrieval_config: &retrieval_cfg,
                        reranker: reranker_ref,
                        rerank_config: memory_rerank_cfg.as_ref(),
                        manifests_enabled,
                        capture_candidate_pool,
                        embedder_name: &embedder_name,
                        reranker_name: reranker_name.as_deref(),
                    },
                    pending_module_path.as_deref(),
                )
                .await;
                let _ = tx.send(Event::ChatMemoryInjected {
                    conv_id: conv_id_clone.clone(),
                    items_injected: outcome.summary.items_injected,
                    pool_size: outcome.summary.pool_size,
                    tokens_used: outcome.summary.tokens_used,
                    token_budget: outcome.summary.token_budget,
                    // With chat injection off, the planner retrieved memory
                    // itself; either failure is reported the same way.
                    error: outcome
                        .error
                        .clone()
                        .or_else(|| selections.metadata.memory_error.clone()),
                });
                // The memory call and its response: the rendered block that goes
                // into the prompt, plus the manifest the writer task persists.
                history.push(
                    &turn_id_clone,
                    gaviero_core::history::HistoryKind::MemoryInjection(
                        gaviero_core::history::memory_injection_record(
                            outcome.summary.items_injected,
                            outcome.summary.pool_size,
                            outcome.summary.tokens_used,
                            outcome.summary.token_budget,
                            outcome
                                .injection
                                .as_ref()
                                .map(|inj| inj.block.clone())
                                .filter(|block| !block.is_empty()),
                            outcome.manifest_payload,
                        ),
                    ),
                );
                (outcome.injection, outcome.summary.tokens_used)
            } else {
                (None, 0)
            };

        // V9 §11 M5: lift `PlannerSelections` into a transport `Turn` and
        // dispatch through `AgentSession`. The registry hands back a
        // `LegacyAgentSession` shim today; M6 swaps Claude's entry for a
        // real `ClaudeSession` without touching this call site.
        //
        // File refs flow through `Turn::file_refs` as structured
        // `FileAttachment`s: (path, Some(content)) for @file text refs,
        // (path, None) for image attachments Claude routes via `--file`.
        // The shim splits them back into the legacy tuple shape.
        let mut turn_file_refs: Vec<gaviero_core::context_planner::FileAttachment> = Vec::new();
        for (path, content) in &file_refs {
            turn_file_refs.push(gaviero_core::context_planner::FileAttachment {
                path: std::path::PathBuf::from(path),
                content: Some(content.clone()),
            });
        }
        for p in &cli_file_attachments {
            turn_file_refs.push(gaviero_core::context_planner::FileAttachment {
                path: p.clone(),
                content: None,
            });
        }
        // Wrap existing chat history (`context`) into the planner's
        // ReplayPayload shape. The shim lifts it back for legacy backends.
        let replay_history = if !context.is_empty() {
            Some(gaviero_core::context_planner::ReplayPayload {
                entries: context
                    .iter()
                    .map(|(r, c)| {
                        let role = match r.as_str() {
                            "assistant" => gaviero_core::context_planner::Role::Assistant,
                            "system" => gaviero_core::context_planner::Role::System,
                            _ => gaviero_core::context_planner::Role::User,
                        };
                        (role, c.clone())
                    })
                    .collect(),
            })
        } else {
            None
        };
        // Fill `file_refs` / `replay_history` the planner left empty
        // (chat does its own @file parsing and history slicing). Preserves
        // M3 byte-identity through the shim.
        let mut selections = selections;
        selections.file_refs = turn_file_refs;
        selections.replay_history = replay_history;

        // S1: splice the chat-turn memory block as a pre-rendered
        // MemorySelection. Provider-agnostic; lives in core so CLI
        // callers do the same thing.
        gaviero_core::context_planner::splice_into_selections(chat_injection, &mut selections);
        // Pinned follow-ups ride the memory arm (so `/lite` drops them) but
        // need no memory store.
        let follow_ups_tok = match follow_ups_dir.as_deref().filter(|_| bootstrap_memory) {
            Some(dir) => gaviero_core::context_planner::splice_follow_ups(dir, &mut selections),
            None => 0,
        };

        let file_ref_tok: usize = selections
            .file_refs
            .iter()
            .filter_map(|f| f.content.as_ref())
            .map(|c| c.len().div_ceil(4))
            .sum();
        let bootstrap_measured = if bootstrap_arms.any_layer() {
            selections
                .metadata
                .graph_token_estimate
                .saturating_add(memory_tok)
                .saturating_add(follow_ups_tok)
                .saturating_add(file_ref_tok)
        } else {
            0
        };
        let _ = tx.send(crate::event::Event::TurnBootstrapMeasured {
            conv_id: conv_id_clone.clone(),
            tokens: bootstrap_measured,
            arms: bootstrap_arms,
        });
        if bootstrap_arms.any_layer() {
            history.note_bootstrap_tokens(&turn_id_clone, bootstrap_measured);
        }

        let transport_ctx = gaviero_core::agent_session::TransportContext {
            user_message: task_text.clone(),
            effort: if options.effort.is_empty() || options.effort == "off" {
                None
            } else {
                Some(options.effort.clone())
            },
            auto_approve: options.auto_approve,
        };
        let turn = gaviero_core::agent_session::build_turn(selections, transport_ctx);

        // Turn capture: snapshot the tree right before the agent starts, so
        // every change it makes — edit tools, Bash, formatters — is reviewed
        // after the turn. If the baseline cannot be taken, fall back to the
        // providers' own Write Gate path (Deferred) rather than run unreviewed.
        let capture_handle = {
            let tc = turn_capture.clone();
            let scope = capture_scope.clone();
            let tid = turn_id_clone.clone();
            let cid = conv_id_clone.clone();
            let begin = move || {
                // Before the snapshot, so that they are no change of the turn.
                super::turn_review::write_hook_files(&tc, &scope.roots, hook_files);
                tc.begin(&tid, Some(&cid), scope)
            };
            match tokio::task::spawn_blocking(begin).await {
                Ok(Ok(handle)) => Some(handle),
                Ok(Err(e)) => {
                    tracing::warn!("turn capture unavailable, using the Write Gate: {e:#}");
                    None
                }
                Err(e) => {
                    tracing::warn!("turn capture task failed, using the Write Gate: {e}");
                    None
                }
            }
        };
        let (capture_handle, turn_claims) = match (capture_handle, &claims_journal) {
            (Some(handle), Some(j)) => {
                let (j, roots) = (j.clone(), capture_scope.roots.clone());
                let id = format!("chat-{}-{}", std::process::id(), turn_id_clone);
                let label = format!("chat '{conv_title}'");
                let conv = conv_id_clone.clone();
                // It clears out what old writers left, and works out the key of
                // every file.
                let registered = tokio::task::spawn_blocking(move || {
                    let kind = gaviero_core::write_claims::WriterKind::ChatTurn;
                    let writer = match j.register_for(&id, kind, &label, roots, Some(&conv)) {
                        Ok(writer) => writer,
                        Err(e) => {
                            tracing::warn!("write claims unavailable: {e:#}");
                            return (handle, None);
                        }
                    };
                    let (roots, entries) = handle.claim_baseline();
                    writer.set_baseline(roots, entries);
                    let handle = match attribution_on {
                        true => handle.attribute(j, writer.clone()),
                        false => handle,
                    };
                    (handle, Some(writer))
                });
                match registered.await {
                    Ok((handle, writer)) => (Some(handle), writer),
                    Err(e) => {
                        tracing::warn!("turn capture task failed, using the Write Gate: {e}");
                        (None, None)
                    }
                }
            }
            (handle, _) => (handle, None),
        };
        // From here on the kernel tells which files the agent's processes
        // write. When that cannot start, the agent runs without it.
        let mut traced = false;
        if trace_writes && let Some(w) = turn_claims.clone() {
            let scope = capture_scope.clone();
            let started = tokio::task::spawn_blocking(move || w.start_tracing(&scope)).await;
            traced = started.unwrap_or(false);
        }
        let watched = turn_claims.clone().filter(|_| traced);
        let shared = match (&watched, &claims_journal) {
            (Some(w), Some(j)) if attribution_on => Some(
                gaviero_core::write_claims::SharedWriteWatch::new(j.clone(), w.clone()),
            ),
            _ => None,
        };
        let mut options = options;
        options.host_capture = capture_handle.is_some();
        // The session traces what it starts. The turn review looks after the
        // files of others (`attribute` above), so there is nothing to consume.
        options.claims = turn_claims.clone().map(|writer| {
            gaviero_core::write_claims::ClaimHandle {
                writer,
                consume: false,
            }
        });
        if options.host_capture {
            // Gate-routed writes (Ollama file blocks, ACP fs) land immediately
            // and are reviewed with the rest of the turn.
            wg.lock()
                .await
                .set_conv_mode(conv_id_clone.clone(), WriteMode::AutoAccept);
        }
        let between_turns = capture_handle
            .as_ref()
            .map(|h| h.between_turns.clone())
            .unwrap_or_default();

        let observer = TuiAcpObserver {
            tx: tx.clone(),
            conv_id: conv_id_clone.clone(),
            turn_id: turn_id_clone.clone(),
            history: history.clone(),
            claims: turn_claims.clone(),
        };
        let mut session = gaviero_core::agent_session::registry::create_session(
            gaviero_core::agent_session::registry::SessionConstruction {
                write_gate: wg.clone(),
                observer: Box::new(observer),
                model,
                ollama_base_url: Some(ollama_base_url),
                workspace_root: root,
                additional_roots,
                agent_id: "claude-chat".to_string(),
                conv_id: Some(conv_id_clone.clone()),
                options,
                profile: provider_profile_clone,
                cancel_token: session_cancel,
                // The live in-process MCP server, when one is up. `deepseek:`
                // and `ollama:` reach memory_search / blast_radius / node_doc
                // through this; subprocess providers ignore it.
                mcp_server: mcp_tool_server,
            },
        );
        // Cancel drops the in-flight `send_turn` future (the select is
        // `biased` and shares the session's token, so this arm wins for every
        // provider); dropping the session kills its child (`kill_on_drop`).
        // No provider-side cleanup runs on that path — which is why the turn's
        // changes are captured below, by the host, whichever arm finished.
        let mut cancelled = false;
        let mut send_error: Option<String> = None;
        let send_result = tokio::select! {
            biased;
            _ = task_cancel.cancelled() => {
                tracing::info!("Chat turn cancelled by user — dropping session");
                cancelled = true;
                drop(session);
                let _ = tx.send(Event::MessageComplete {
                    conv_id: conv_id.clone(),
                    role: "system".to_string(),
                    content: "Cancelled by user.".to_string(),
                });
                None
            }
            r = session.send_turn(turn) => Some((session, r)),
            // Ends with this `select!`, however the turn ends.
            never = watch_writes(tx.clone(), conv_id.clone(), watched, shared) => match never {},
        };
        if let Some((session, result)) = send_result {
            if let Err(e) = result {
                tracing::error!("send_turn error: {}", e);
                send_error = Some(e.to_string());
                let _ = tx.send(Event::MessageComplete {
                    conv_id: conv_id.clone(),
                    role: "system".to_string(),
                    content: format!("Error: {}", e),
                });
            }
            session.close().await;
        }

        // The session is closed or dropped (its child is gone), so the tree
        // holds everything this turn wrote. Diff it against the baseline.
        let mut capture_failed = false;
        if let Some(handle) = capture_handle {
            let outcome = if cancelled {
                gaviero_core::turn_capture::TurnOutcome::Cancelled
            } else if send_error.is_some() {
                gaviero_core::turn_capture::TurnOutcome::Failed
            } else {
                gaviero_core::turn_capture::TurnOutcome::Completed
            };
            let tc = turn_capture.clone();
            let ended = tokio::task::spawn_blocking(move || {
                let mut end = tc.end(handle, outcome)?;
                tc.auto_revert_sensitive(&mut end.set);
                if !end.set.is_empty() {
                    tc.save_pending(&gaviero_core::turn_capture::PendingReview::new(
                        end.set.clone(),
                    ))?;
                }
                anyhow::Ok(end)
            })
            .await;
            match ended {
                Ok(Ok(end)) => {
                    // A clean turn that changed nothing gets its review
                    // label here: no TURN REVIEW will ever finish for it.
                    // (A set emptied by sensitive auto-revert counts too.)
                    if end.set.is_empty()
                        && !cancelled
                        && send_error.is_none()
                        && let Some(writer) = memory_writer.as_ref()
                    {
                        use gaviero_core::memory::{OutcomeLabel, OutcomeOrigin, OutcomeReview};
                        let _ = writer.outcome_label(OutcomeLabel::review(
                            OutcomeOrigin::Chat,
                            &conv_id,
                            &turn_id_clone,
                            OutcomeReview::NoChanges,
                            Some(0),
                            Some(0),
                        ));
                    }
                    history.push(
                        &turn_id_clone,
                        gaviero_core::history::HistoryKind::FilesChanged(files_changed_record(
                            &end.set,
                            between_turns,
                        )),
                    );
                    let warnings = end.set.warnings.iter().map(|w| format!("⚠ {w}"));
                    for message in left_out_notice(&end.set.left_out).into_iter().chain(warnings) {
                        let _ = tx.send(Event::ConversationNote {
                            conv_id: conv_id.clone(),
                            message,
                        });
                    }
                    if !end.set.is_empty() {
                        let _ = tx.send(Event::TurnReviewPending {
                            review: gaviero_core::turn_capture::PendingReview::new(end.set),
                            overlapped: end.overlapped_reviews,
                            check: super::turn_check::after(outcome, check),
                        });
                    }
                }
                Ok(Err(e)) => {
                    tracing::error!("turn capture end failed: {e:#}");
                    capture_failed = true;
                    let _ = tx.send(Event::MessageComplete {
                        conv_id: conv_id.clone(),
                        role: "system".to_string(),
                        content: format!(
                            "⚠ Could not compute this turn's file changes ({e:#}); \
                             edits stay on disk unreviewed."
                        ),
                    });
                }
                Err(e) => {
                    tracing::error!("turn capture end task failed: {e}");
                    capture_failed = true;
                }
            }
        }
        // The session is gone: the turn's writer finishes here even when the
        // turn was not attributed (the observer's copy went with the session).
        drop(turn_claims);

        let proposals = {
            let mut gate = wg.lock().await;
            let proposals = gate.take_pending_proposals_for_conv(Some(&conv_id_clone));
            tracing::info!(
                "Draining deferred proposals for conv {}: count={}",
                conv_id_clone,
                proposals.len()
            );
            // Conversation done — clear its per-conv override so any late
            // straggler proposals fall back to the gate's default mode.
            gate.clear_conv_mode(&conv_id_clone);
            proposals
        };
        let proposal_count = proposals.len();
        if !proposals.is_empty() {
            tracing::info!("Sending AcpTaskCompleted with {} proposals", proposal_count);
            let _ = tx.send(Event::AcpTaskCompleted {
                conv_id: conv_id_clone.clone(),
                proposals,
            });
        } else {
            tracing::info!("No deferred proposals — skipping AcpTaskCompleted");
        }

        // How the turn ended, for the memory outcome labels. Write-Gate
        // fallback turns (no capture) get only this status label.
        if let Some(writer) = memory_writer.as_ref() {
            use gaviero_core::memory::{OutcomeLabel, OutcomeOrigin, OutcomeStatus};
            let status = if cancelled {
                OutcomeStatus::Cancelled
            } else if send_error.is_some() {
                OutcomeStatus::Error
            } else {
                OutcomeStatus::Completed
            };
            let _ = writer.outcome_label(OutcomeLabel::status(
                OutcomeOrigin::Chat,
                &conv_id_clone,
                &turn_id_clone,
                status,
                send_error.clone(),
            ));
        }

        // Ends *this* turn by id: the conversation may already have started
        // its next turn (`is_streaming` clears on the final message, before
        // this point).
        history.end_turn(
            &turn_id_clone,
            gaviero_core::history::TurnEnd::new(cancelled, send_error.clone(), proposal_count),
        );
        let _ = tx.send(Event::AgentTurnFinished {
            conv_id: conv_id_clone,
            turn_id: turn_id_clone,
            cancelled,
            error: send_error,
            proposal_count,
            capture_failed,
        });
    });
    app.acp_tasks.insert(
        conv_id_outer,
        crate::app::AcpTaskHandle {
            join: task,
            cancel: cancel_token,
        },
    );
    Ok(turn_id)
}

/// Where the turn that is starting saves its tool calls, and which earlier
/// ones it continues. Only gaviero's own loop needs this: the other providers
/// keep the conversation themselves.
fn transcript_options(
    app: &App,
    conv_idx: usize,
    turn_id: &str,
    provider: &str,
) -> Option<gaviero_core::acp::session::TranscriptOptions> {
    gaviero_core::agent_session::tool_agent::config::ApiDialect::from_provider(provider)?;
    let conv_id = &app.chat_state.conversations[conv_idx].id;
    let path = gaviero_core::session_state::transcript_path(&app.workspace_key(), conv_id)?;
    let mut replayed = app.chat_state.context_turn_ids_at(conv_idx);
    replayed.retain(|(_, id)| id != turn_id);
    Some(gaviero_core::acp::session::TranscriptOptions {
        path,
        turn_id: turn_id.to_string(),
        replayed,
    })
}

/// The skills in a turn's prompt for its history record: the first `called`
/// were named by the user, the rest attached by their path rule.
fn skills_used(
    resolved: &[gaviero_core::skills::ResolvedSkill],
    called: usize,
) -> Vec<gaviero_core::history::SkillUse> {
    resolved
        .iter()
        .enumerate()
        .map(|(i, skill)| gaviero_core::history::SkillUse {
            name: skill.name.clone(),
            by_path: i >= called,
        })
        .collect()
}

/// Look once a second, while the turn of `writer` runs, whether another agent
/// changes the same files (`shared`) and whether the tracer still works, and
/// say so in the conversation. Does not end by itself.
async fn watch_writes(
    tx: mpsc::UnboundedSender<Event>,
    conv_id: String,
    writer: Option<std::sync::Arc<gaviero_core::write_claims::ClaimWriter>>,
    mut shared: Option<gaviero_core::write_claims::SharedWriteWatch>,
) -> std::convert::Infallible {
    let Some(writer) = writer else {
        match std::future::pending::<std::convert::Infallible>().await {}
    };
    let note = |message: String| {
        let conv_id = conv_id.clone();
        let _ = tx.send(Event::ConversationNote { conv_id, message });
    };
    let mut told_dead = false;
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let (watch, w) = (shared.take(), writer.clone());
        let look = move || {
            let mut watch = watch;
            let found = watch.as_mut().map(|watch| watch.poll()).unwrap_or_default();
            (watch, found, w.tracer_died())
        };
        let Ok((watch, found, dead)) = tokio::task::spawn_blocking(look).await else {
            tracing::warn!("looking for files that two agents change failed");
            continue;
        };
        shared = watch;
        shared_write_notes(&found).into_iter().for_each(&note);
        if dead && !told_dead {
            told_dead = true;
            note(TRACER_DIED.to_string());
        }
    }
}

const TRACER_DIED: &str = "⚠ The write tracer stopped, so this agent can no longer write files. \
                           Stop the turn and send the prompt again.";

/// One line per agent that changes the same files as this conversation's.
fn shared_write_notes(found: &[gaviero_core::write_claims::SharedWrite]) -> Vec<String> {
    found
        .chunk_by(|a, b| a.with == b.with)
        .map(|files| {
            let names: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
            format!(
                "⚠ {} is changing the same files as this agent: {}. \
                 The review will show who changed which line.",
                files[0].with,
                some_names(&names)
            )
        })
        .collect()
}

/// The conversation's system line for the changes left out of a turn's
/// review because another writer provably made them.
fn left_out_notice(left_out: &[gaviero_core::turn_capture::LeftOut]) -> Option<String> {
    if left_out.is_empty() {
        return None;
    }
    let mut by_writer: std::collections::BTreeMap<_, Vec<&str>> = Default::default();
    for l in left_out {
        // Agents first, what nobody can be asked about last.
        let outside = l.writer == gaviero_core::turn_capture::OUTSIDE;
        by_writer.entry((outside, l.writer.as_str())).or_default().push(&l.rel);
    }
    let parts: Vec<String> = by_writer
        .into_iter()
        .map(|((_, writer), files)| format!("{} ({writer})", some_names(&files)))
        .collect();
    let n = left_out.len();
    let s = if n == 1 { "" } else { "s" };
    Some(format!("{n} file{s} left out of this review: {}", parts.join("; ")))
}

/// The first five of `names`, and how many more there are.
fn some_names(names: &[&str]) -> String {
    const SHOWN: usize = 5;
    let shown = names[..names.len().min(SHOWN)].join(", ");
    match names.len().saturating_sub(SHOWN) {
        0 => shown,
        more => format!("{shown} and {more} more"),
    }
}

/// History form of a turn's change set (`files_changed` record).
fn files_changed_record(
    set: &gaviero_core::turn_capture::TurnChangeSet,
    between_turns: Vec<String>,
) -> gaviero_core::history::FilesChanged {
    use gaviero_core::turn_capture::{ChangeKind, TurnOutcome};
    gaviero_core::history::FilesChanged {
        outcome: match set.outcome {
            TurnOutcome::Completed => "completed",
            TurnOutcome::Cancelled => "cancelled",
            TurnOutcome::Failed => "failed",
        }
        .to_string(),
        files: set
            .files
            .iter()
            .map(|c| gaviero_core::history::ChangedFile {
                path: c.rel.clone(),
                change: match c.kind {
                    ChangeKind::Added => "added",
                    ChangeKind::Modified => "modified",
                    ChangeKind::Deleted => "deleted",
                }
                .to_string(),
                before_sha256: c.before_hash().map(str::to_string),
                after_sha256: c.after_hash().map(str::to_string),
                revertible: c.revertible,
                overlap_with: c.overlap_with.clone(),
                maybe_from: c.maybe_from.clone(),
            })
            .collect(),
        auto_reverted: set.auto_reverted.clone(),
        between_turns,
        warnings: set.warnings.clone(),
        left_out: set
            .left_out
            .iter()
            .map(|l| gaviero_core::history::LeftOutFile {
                path: l.rel.clone(),
                writer: l.writer.clone(),
            })
            .collect(),
    }
}

pub(super) fn chat_paste_from_clipboard(app: &mut App) {
    if try_attach_clipboard_image(app) {
        return;
    }

    let text = app.get_clipboard();
    if text.is_empty() {
        return;
    }
    if super::editing::should_skip_duplicate_text_paste(app) {
        return;
    }
    app.chat_state.insert_str(&text);
    super::editing::note_text_paste(app);
    app.refresh_chat_autocomplete();
}

/// Try to read an image from the system clipboard and attach it as an
/// `Image` attachment. Returns true on success. Failures are logged at
/// `debug!` (expected when the clipboard holds text), with `warn!` for the
/// PNG-save error path so the user can find it in `~/.cache/gaviero/log`.
pub(super) fn try_attach_clipboard_image(app: &mut App) -> bool {
    // One gesture can hit both empty bracketed-paste and the Windows Ctrl+V
    // fallback; ignore a second attach within the debounce window.
    if let Some(at) = app.last_clipboard_image_attach
        && at.elapsed() < std::time::Duration::from_millis(300)
    {
        return true;
    }
    let cb = match app.clipboard.as_mut() {
        Some(cb) => cb,
        None => return false,
    };
    let img = match cb.get_image() {
        Ok(img) => img,
        Err(e) => {
            tracing::debug!("Clipboard image fetch failed: {}", e);
            return false;
        }
    };
    if img.width == 0 || img.height == 0 {
        return false;
    }
    match save_clipboard_image_as_png(&img) {
        Ok(path) => {
            let display_name = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "clipboard.png".to_string());
            app.chat_state
                .add_attachment(path, crate::panels::agent_chat::AttachmentKind::Image);
            app.chat_state.add_system_message(&format!(
                "Pasted clipboard image: {} ({}x{})",
                display_name, img.width, img.height
            ));
            app.last_clipboard_image_attach = Some(std::time::Instant::now());
            true
        }
        Err(e) => {
            tracing::warn!("Failed to save clipboard image: {}", e);
            app.chat_state
                .add_system_message(&format!("Could not save pasted image: {}", e));
            false
        }
    }
}

pub(super) fn cancel_agent(app: &mut App) {
    let conv_id = app.chat_state.active_conversation_id().to_string();
    cancel_agent_conv(app, &conv_id);
}

/// Parameterized cancel core (Plan A §2.2): `interrupt { conv_id }` can
/// target a background conversation. Fires the per-turn
/// `CancellationToken`; deliberately does NOT call `JoinHandle::abort()`
/// on first cancel — the revert path must run.
pub(crate) fn cancel_agent_conv(app: &mut App, conv_id: &str) {
    // Transactional cancel: signal the streaming task via its CancellationToken
    // and let it shut down cleanly — the Claude session observes the token
    // mid-stream, kills the subprocess, and runs the snapshot revert path so
    // no half-applied tool edits remain on disk. The "Cancelled by user."
    // chat message is emitted by the task once revert completes (or by the
    // outer select! arm for non-Claude transports), so we don't finalize it
    // here. We do NOT call `JoinHandle::abort()` — that would race the
    // revert path. The handle stays in `acp_tasks` until the task completes
    // (the spawn site removes it via the message-complete event flow on
    // shutdown; for now it lingers, which is harmless).
    if let Some(handle) = app.acp_tasks.get(conv_id) {
        if !handle.cancel.is_cancelled() {
            handle.cancel.cancel();
            if let Some(idx) = app.chat_state.find_conv_idx(conv_id) {
                let conv = &mut app.chat_state.conversations[idx];
                conv.is_streaming = false;
                conv.streaming_started_at = None;
                // Kept, not cleared: the turn's final message lists them
                // with how each one ended.
                conv.stop_background_agents("cancelled", "cancelled by user");
                conv.bump_revision();
            }
        } else {
            // Second Ctrl+C: escalate to abort as escape hatch when graceful
            // cancel hangs (e.g. revert blocked on disk I/O). `kill_on_drop`
            // on the subprocess Command still runs.
            tracing::warn!("cancel_agent: token already fired — escalating to abort");
            if let Some(handle) = app.acp_tasks.remove(conv_id) {
                handle.join.abort();
                app.chat_state.finalize_message_to(
                    conv_id,
                    "system",
                    "Cancelled by user (forced).",
                );
                // No `AgentTurnFinished` will come for an aborted task.
                super::queue_run::on_turn_aborted(app, conv_id);
            }
        }
    }
}

// ── CODE GRAPH panel ─────────────────────────────────────────────

/// `qualified_name` after the last `::`: `app.rs::open_file` → `open_file`.
fn short_name(qn: &str) -> &str {
    qn.rsplit("::").next().unwrap_or(qn)
}

fn graph_ref_row(row: gaviero_core::repo_map::store::SymbolRefRow) -> RefRow {
    RefRow {
        kind: row.kind.as_str().to_string(),
        file_path: row.file_path,
        line: row.line.map(|line| line.max(0) as usize),
        name: short_name(&row.qualified_name).to_string(),
    }
}

fn graph_symbol_row(symbol: &gaviero_core::repo_map::Symbol) -> SymbolRow {
    SymbolRow {
        line: symbol.line,
        kind: symbol.kind.clone(),
        name: symbol.name.clone(),
        owner: symbol.owner.clone(),
        test: symbol.test,
    }
}

/// Point the panel at `(root, rel)` with no rows and no rendered document.
/// Recording the file is what stops `maybe_refresh_code_graph_panel` from
/// retrying it on every event.
fn reset_code_graph_rows(app: &mut App, root: PathBuf, rel: String, depth: usize) {
    let panel = &mut app.code_graph_panel;
    panel.graph_ready = false;
    panel.source_file = rel;
    panel.root = root;
    panel.depth = depth;
    panel.status.clear();
    panel.symbols.clear();
    panel.total_symbols = 0;
    panel.dependencies.clear();
    panel.total_dependencies = 0;
    panel.dependents.clear();
    panel.total_dependents = 0;
    panel.referenced_by.clear();
    panel.references.clear();
    panel.symbol_name = None;
    panel.rendered_width = 0;
    panel.lines.clear();
    panel.links.clear();
    panel.selected_link = None;
}

/// Replace the document with the query error. The previous file's document
/// must not stay on screen under the new file's name, and the failed file is
/// recorded so the per-event hook does not re-run the failing query; `r`
/// retries explicitly.
fn show_code_graph_error(
    app: &mut App,
    root: PathBuf,
    rel: String,
    depth: usize,
    error: &anyhow::Error,
) {
    let markdown = format!("# {rel}\n\nGraph query failed: {error}\n\nPress r to retry.\n");
    reset_code_graph_rows(app, root, rel, depth);
    let panel = &mut app.code_graph_panel;
    panel.markdown = markdown;
    panel.status = "graph query failed".to_string();
}

fn graph_edge_via(witness: &gaviero_core::repo_map::store::FileEdgeWitness) -> String {
    format!(
        "{}:{} → {}",
        witness.source_file,
        witness.line.max(0) + 1,
        witness.target_file
    )
}

/// Rebuild the CODE GRAPH document. Errors are returned so the caller can show
/// them; the panel must not render a half-built document.
pub(super) fn refresh_code_graph_panel(app: &mut App) -> anyhow::Result<()> {
    use gaviero_core::repo_map::store::{BlastRadiusMode, WalkDirection};
    use gaviero_core::repo_map::walk_files;

    let Some(abs) = app.buffers.get(app.active_buffer).and_then(|b| b.path.clone()) else {
        let panel = &mut app.code_graph_panel;
        panel.markdown = "# (no file)\n\nThis buffer has no file path.".to_string();
        panel.rendered_width = 0;
        panel.lines.clear();
        panel.links.clear();
        panel.source_file = String::new();
        panel.symbol_name = None;
        panel.graph_ready = false;
        panel.status.clear();
        return Ok(());
    };
    let Some((_, service)) = app.graph_services.containing(&abs) else {
        return Err(anyhow::anyhow!("file is outside the workspace folders"));
    };
    let service = service.clone();
    let root = service.root().to_path_buf();
    let Some((_, rel)) = super::nav::rel_for(app, &abs) else {
        return Err(anyhow::anyhow!("file is outside its workspace folder"));
    };

    let depth = app.code_graph_panel.depth.max(1);
    let started = std::time::Instant::now();

    // The graph was never built for this folder: say so and stop. Setting
    // `source_file` matters, or `maybe_refresh` retries on every event.
    if !service.db_path().is_file() {
        reset_code_graph_rows(app, root, rel.clone(), depth);
        let markdown = {
            let doc = GraphDoc {
                rel: &rel,
                symbol_name: None,
                symbols: &[],
                total_symbols: 0,
                dependencies: &[],
                total_dependencies: 0,
                dependents: &[],
                total_dependents: 0,
                referenced_by: &[],
                references: &[],
                depth,
                graph_ready: false,
            };
            crate::panels::code_graph_panel::markdown_doc(&doc, LinkStyle::Repo)
        };
        app.code_graph_panel.markdown = markdown;
        return Ok(());
    }

    let (cursor_line, ident) = app
        .buffers
        .get(app.active_buffer)
        .map(|b| (b.cursor.line, b.identifier_at_cursor()))
        .unwrap_or((0, None));

    // Symbols: the in-memory snapshot when the writer has published one,
    // otherwise the query-only store.
    let snapshot = service.current();
    let mut symbols: Vec<SymbolRow> = Vec::new();
    let mut total_symbols = 0usize;
    if let Some(map) = &snapshot {
        let mut rows: Vec<SymbolRow> = map.file_symbols(&rel).iter().map(graph_symbol_row).collect();
        rows.sort_by_key(|row| row.line);
        total_symbols = rows.len();
        rows.truncate(MAX_SYMBOL_ROWS);
        symbols = rows;
    }

    // Witness cache: reload only when the writer published a batch or a full
    // scan, or when the panel moved to another folder's graph.
    let stats = service.stats();
    let generation = (stats.batches_applied, stats.full_scans);
    let cold = app.code_graph_panel.witnesses_generation != generation
        || app.code_graph_panel.witnesses_root != root;

    struct QueryOut {
        symbols: Vec<SymbolRow>,
        total_symbols: usize,
        referenced_by: Vec<RefRow>,
        references: Vec<RefRow>,
        symbol_name: Option<String>,
        witnesses: Option<Vec<gaviero_core::repo_map::store::FileEdgeWitness>>,
    }

    let queried = service.with_query_reader(|store| {
        let mut out = QueryOut {
            symbols: Vec::new(),
            total_symbols: 0,
            referenced_by: Vec::new(),
            references: Vec::new(),
            symbol_name: None,
            witnesses: None,
        };
        if snapshot.is_none() {
            let mut rows: Vec<SymbolRow> = store
                .nodes_for_file(&rel)?
                .into_iter()
                .filter(|node| node.kind != "File")
                .filter_map(|node| {
                    let line = node.line_start?;
                    Some(SymbolRow {
                        line: line.max(0) as usize,
                        kind: node.kind,
                        name: node.name,
                        owner: None,
                        test: false,
                    })
                })
                .collect();
            rows.sort_by_key(|row| row.line);
            out.total_symbols = rows.len();
            rows.truncate(MAX_SYMBOL_ROWS);
            out.symbols = rows;
        }
        if let Some(ident) = ident.as_deref() {
            let mut qn = store
                .definitions_at_line(&rel, cursor_line as i64)?
                .into_iter()
                .find(|hit| hit.name == ident)
                .map(|hit| hit.qualified_name);
            if qn.is_none() {
                // A definition line has no reference edge; the name lookup
                // ranks the same file first, so the symbol under the cursor
                // wins over same-named symbols elsewhere.
                qn = store
                    .definitions_by_name(ident, &rel)?
                    .into_iter()
                    .next()
                    .map(|hit| hit.qualified_name);
            }
            if let Some(qn) = qn {
                out.referenced_by = store
                    .symbol_callers(&qn)?
                    .into_iter()
                    .map(graph_ref_row)
                    .collect();
                out.references = store
                    .symbol_callees(&qn)?
                    .into_iter()
                    .map(graph_ref_row)
                    .collect();
                out.symbol_name = Some(ident.to_string());
            }
        }
        if cold {
            out.witnesses = Some(store.file_edge_witnesses()?);
        }
        Ok(out)
    });
    let out = match queried {
        Ok(out) => out,
        Err(e) => {
            show_code_graph_error(app, root, rel, depth, &e);
            return Err(e);
        }
    };

    if snapshot.is_none() {
        symbols = out.symbols;
        total_symbols = out.total_symbols;
    }
    if let Some(witnesses) = out.witnesses {
        app.code_graph_panel.witnesses = witnesses;
        app.code_graph_panel.witnesses_generation = generation;
        app.code_graph_panel.witnesses_root = root.clone();
    }

    // `walk_files` is the only file traversal: one call per direction over the
    // cached witnesses.
    let (dependencies, total_dependencies, dependents, total_dependents) = {
        let witnesses = &app.code_graph_panel.witnesses;
        let dep_steps = walk_files(
            witnesses,
            &[rel.as_str()],
            depth,
            BlastRadiusMode::All,
            WalkDirection::Dependencies,
        );
        let use_steps = walk_files(
            witnesses,
            &[rel.as_str()],
            depth,
            BlastRadiusMode::All,
            WalkDirection::Dependents,
        );
        let mut deps: Vec<EdgeRow> = dep_steps
            .iter()
            .map(|step| EdgeRow {
                file_path: step.file.clone(),
                // The witness line belongs to the seed/intermediate file, not
                // the reached one, so the reached file gets no fragment.
                line: None,
                kind: step.via.kind.as_str().to_string(),
                via: graph_edge_via(&step.via),
            })
            .collect();
        let total_deps = deps.len();
        deps.truncate(MAX_EDGE_ROWS);
        let mut used: Vec<EdgeRow> = use_steps
            .iter()
            .map(|step| EdgeRow {
                file_path: step.file.clone(),
                // For dependents the witness line is in the reached file.
                line: Some(step.via.line.max(0) as usize),
                kind: step.via.kind.as_str().to_string(),
                via: graph_edge_via(&step.via),
            })
            .collect();
        let total_used = used.len();
        used.truncate(MAX_EDGE_ROWS);
        (deps, total_deps, used, total_used)
    };

    let symbol_name = out.symbol_name;
    let referenced_by = out.referenced_by;
    let references = out.references;
    let source_changed = app.code_graph_panel.source_file != rel;

    {
        let panel = &mut app.code_graph_panel;
        panel.symbols = symbols;
        panel.total_symbols = total_symbols;
        panel.dependencies = dependencies;
        panel.total_dependencies = total_dependencies;
        panel.dependents = dependents;
        panel.total_dependents = total_dependents;
        panel.referenced_by = referenced_by;
        panel.references = references;
        panel.symbol_name = symbol_name;
        panel.graph_ready = true;
        panel.root = root;
        panel.source_file = rel.clone();
        panel.depth = depth;
        panel.rendered_width = 0;
        panel.lines.clear();
        panel.links.clear();
        panel.selected_link = None;
        if source_changed {
            panel.scroll.reset();
        }
    }

    let markdown = {
        let panel = &app.code_graph_panel;
        let doc = GraphDoc {
            rel: &rel,
            symbol_name: panel.symbol_name.as_deref(),
            symbols: &panel.symbols,
            total_symbols: panel.total_symbols,
            dependencies: &panel.dependencies,
            total_dependencies: panel.total_dependencies,
            dependents: &panel.dependents,
            total_dependents: panel.total_dependents,
            referenced_by: &panel.referenced_by,
            references: &panel.references,
            depth,
            graph_ready: true,
        };
        crate::panels::code_graph_panel::markdown_doc(&doc, LinkStyle::Repo)
    };
    let elapsed_ms = started.elapsed().as_millis();
    // Before the writer publishes its first snapshot the rows come from the
    // query-only store. The footer says so (the document itself stays
    // status-free so it exports cleanly).
    let from_store = snapshot.is_none();
    let timing = if elapsed_ms >= 50 {
        format!("refreshed in {elapsed_ms} ms")
    } else {
        String::new()
    };
    let panel = &mut app.code_graph_panel;
    panel.markdown = markdown;
    panel.status = match (from_store, timing.is_empty()) {
        (true, true) => "store view".to_string(),
        (true, false) => format!("store view · {timing}"),
        (false, _) => timing,
    };
    Ok(())
}

/// Show the CODE GRAPH document for the symbol under the editor cursor.
///
/// `open` shows the panel when it is hidden or in another mode (`Alt+S`);
/// otherwise only an already-visible CODE GRAPH panel follows (after
/// go-to-definition). Focus never moves, so the editor keeps the keyboard;
/// the scroll returns to the top, where the symbol's references are.
pub(super) fn show_symbol_graph(app: &mut App, open: bool) {
    let visible = app.panel_visible.side_panel && app.side_panel == SidePanelMode::CodeGraph;
    if !visible && !open {
        return;
    }
    app.panel_visible.side_panel = true;
    app.side_panel = SidePanelMode::CodeGraph;
    let ident = app
        .buffers
        .get(app.active_buffer)
        .and_then(|b| b.identifier_at_cursor());
    if !refresh_with_status(app) {
        return;
    }
    let panel = &mut app.code_graph_panel;
    panel.scroll.reset();
    panel.selected_link = None;
    if !panel.graph_ready {
        return;
    }
    match (ident, panel.symbol_name.is_some()) {
        (None, _) => panel.status = "No identifier under the cursor".to_string(),
        (Some(ident), false) => panel.status = format!("No graph symbol for '{ident}'"),
        (Some(_), true) => {}
    }
}

/// Cheap per-event check: refresh only when the visible panel's source file
/// no longer matches the active buffer.
pub(super) fn maybe_refresh_code_graph_panel(app: &mut App) {
    if !app.panel_visible.side_panel || app.side_panel != SidePanelMode::CodeGraph {
        return;
    }
    let Some(abs) = app.buffers.get(app.active_buffer).and_then(|b| b.path.clone()) else {
        return;
    };
    let Some((_, rel)) = super::nav::rel_for(app, &abs) else {
        return;
    };
    // Compare the folder too: two workspace folders can both hold
    // `src/lib.rs`, and the panel's links resolve against its `root`.
    let same_root = app
        .graph_services
        .containing(&abs)
        .is_some_and(|(_, service)| service.root() == app.code_graph_panel.root.as_path());
    if same_root && rel == app.code_graph_panel.source_file {
        return;
    }
    if let Err(e) = refresh_code_graph_panel(app) {
        app.status_message = Some((format!("Graph panel: {e}"), std::time::Instant::now()));
    }
}

/// Follow a document link. The markdown classifier is the only parser.
pub(super) fn follow_graph_link(app: &mut App, href: &str) -> bool {
    use crate::editor::markdown::{
        MarkdownLinkTarget, classify_markdown_link, line_fragment, resolve_local_markdown_path,
    };

    match classify_markdown_link(href) {
        Some(MarkdownLinkTarget::Local { path, fragment }) => {
            let root = app.code_graph_panel.root.clone();
            let abs = resolve_local_markdown_path(&path, Some(root.as_path()), &[root.as_path()]);
            let line = match fragment.as_deref() {
                None => 0,
                Some(fragment) => match line_fragment(fragment) {
                    Some(line) => line,
                    None => {
                        app.status_message = Some((
                            format!("Unsupported link #{fragment}"),
                            std::time::Instant::now(),
                        ));
                        return false;
                    }
                },
            };
            super::nav::open_file_at(app, &abs, line, 0, None)
        }
        Some(MarkdownLinkTarget::External(url)) => {
            match crate::platform::open_external(&url) {
                Ok(()) => true,
                Err(e) => {
                    app.status_message = Some((
                        format!("Failed to open {url}: {e}"),
                        std::time::Instant::now(),
                    ));
                    true
                }
            }
        }
        Some(MarkdownLinkTarget::Fragment(_)) | None => {
            app.status_message = Some((format!("Cannot follow {href}"), std::time::Instant::now()));
            false
        }
    }
}

/// Hit-test a click in the panel against the rendered links.
pub(super) fn click_code_graph(app: &mut App, area: Rect, col: u16, row: u16) -> bool {
    let geo = crate::panels::code_graph_panel::CodeGraphPanel::geometry(area);
    // `to_owned` ends the borrow of `lines` before `follow_graph_link` needs
    // `&mut App`.
    let href = crate::panels::chat_markdown::preview_link_at(
        &app.code_graph_panel.lines,
        app.code_graph_panel.scroll.offset,
        geo.text.x + 1,
        geo.text,
        col,
        row,
    )
    .map(str::to_owned);
    match href {
        Some(href) => {
            follow_graph_link(app, &href);
            true
        }
        None => false,
    }
}

fn graph_status(app: &mut App, text: impl Into<String>) {
    app.status_message = Some((text.into(), std::time::Instant::now()));
}

fn refresh_with_status(app: &mut App) -> bool {
    match refresh_code_graph_panel(app) {
        Ok(()) => true,
        Err(e) => {
            graph_status(app, format!("Graph panel: {e}"));
            false
        }
    }
}

fn select_graph_link(app: &mut App, delta: isize) {
    let panel = &mut app.code_graph_panel;
    let count = panel.links.len();
    if count == 0 {
        panel.status = "No links in this document".to_string();
        return;
    }
    let next = match panel.selected_link {
        Some(index) => (index as isize + delta).rem_euclid(count as isize) as usize,
        None if delta >= 0 => 0,
        None => count - 1,
    };
    panel.selected_link = Some(next);
    let line = panel.links[next].line;
    // `select` flags the next render to scroll the link into view.
    panel.scroll.select(line, panel.lines.len());
    panel.status = format!("link {}/{}: {}", next + 1, count, panel.links[next].href);
}

fn follow_selected_graph_link(app: &mut App) {
    let href = {
        let panel = &app.code_graph_panel;
        match panel.selected_link.and_then(|index| panel.links.get(index)) {
            Some(link) => link.href.clone(),
            None => panel
                .links
                .first()
                .map(|link| link.href.clone())
                .unwrap_or_default(),
        }
    };
    if href.is_empty() {
        app.code_graph_panel.status = "No links in this document".to_string();
        return;
    }
    follow_graph_link(app, &href);
}

/// Keys scoped to the CODE GRAPH panel.
pub(super) fn handle_code_graph_action(app: &mut App, action: Action) {
    let line_count = app.code_graph_panel.lines.len();
    match action {
        Action::CursorUp | Action::InsertChar('k') => app.code_graph_panel.scroll.scroll_up(1),
        Action::CursorDown | Action::InsertChar('j') => {
            app.code_graph_panel.scroll.scroll_down(1, line_count);
        }
        Action::PageUp => app.code_graph_panel.scroll.scroll_up(10),
        Action::PageDown => app.code_graph_panel.scroll.scroll_down(10, line_count),
        Action::InsertChar('n') => select_graph_link(app, 1),
        Action::InsertChar('p') => select_graph_link(app, -1),
        Action::Enter => follow_selected_graph_link(app),
        Action::InsertChar('r') => {
            refresh_with_status(app);
        }
        Action::InsertChar('1') | Action::InsertChar('2') => {
            app.code_graph_panel.depth = if matches!(action, Action::InsertChar('2')) {
                2
            } else {
                1
            };
            app.code_graph_panel.scroll.reset();
            refresh_with_status(app);
        }
        Action::InsertChar('x') => match export_code_graph_document(app) {
            Ok(path) => graph_status(app, format!("Wrote {}", path.display())),
            Err(e) => graph_status(app, format!("Export failed: {e}")),
        },
        _ => {}
    }
}

/// Re-render the panel's owned rows with `file:///` links and write them under
/// `<root>/.gaviero/exports/`. Never re-queries the graph.
pub(super) fn export_code_graph_document(app: &mut App) -> anyhow::Result<PathBuf> {
    use std::time::{SystemTime, UNIX_EPOCH};

    // No rows to export: the graph is not built, or the last query failed.
    if !app.code_graph_panel.graph_ready {
        anyhow::bail!("no graph document to export");
    }
    let root = app.code_graph_panel.root.clone();
    let source_file = app.code_graph_panel.source_file.clone();
    let sanitized: String = source_file
        .chars()
        .map(|ch| match ch {
            '/' | '\\' | ':' => '_',
            other => other,
        })
        .take(120)
        .collect();

    let markdown = {
        let panel = &app.code_graph_panel;
        let doc = GraphDoc {
            rel: &panel.source_file,
            symbol_name: panel.symbol_name.as_deref(),
            symbols: &panel.symbols,
            total_symbols: panel.total_symbols,
            dependencies: &panel.dependencies,
            total_dependencies: panel.total_dependencies,
            dependents: &panel.dependents,
            total_dependents: panel.total_dependents,
            referenced_by: &panel.referenced_by,
            references: &panel.references,
            depth: panel.depth,
            graph_ready: panel.graph_ready,
        };
        crate::panels::code_graph_panel::markdown_doc(&doc, LinkStyle::Absolute(root.clone()))
    };

    let dir = root.join(".gaviero").join("exports");
    std::fs::create_dir_all(&dir)?;
    let millis = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
    let path = dir.join(format!("graph-{sanitized}-{millis}.md"));
    if !path.starts_with(&dir) {
        anyhow::bail!("refusing to write outside {}", dir.display());
    }
    std::fs::write(&path, markdown)?;
    app.code_graph_panel.status = format!("Wrote {}", path.display());
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::{display_dir_prefix, expand_tilde, list_filesystem_matches};

    /// An `App` over a throwaway workspace. Mirrors `app::editing`'s helper.
    fn chat_app(dir: &std::path::Path) -> crate::app::App {
        std::fs::create_dir_all(dir.join(".gaviero")).unwrap();
        std::fs::write(dir.join(".gaviero/settings.json"), "{}").unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        crate::app::App::new(
            gaviero_core::workspace::Workspace::single_folder(dir.to_path_buf()),
            tx,
        )
    }

    #[test]
    fn skills_used_tells_called_from_attached() {
        let skill = |name: &str| gaviero_core::skills::ResolvedSkill {
            name: name.into(),
            scope_level: 0,
            rendered_body: String::new(),
            folder: None,
        };
        let used = super::skills_used(&[skill("gated-batch"), skill("lint")], 1);
        assert_eq!(
            gaviero_core::history::SkillUse::list(&used),
            "gated-batch, lint (by path)"
        );
        assert!(super::skills_used(&[], 0).is_empty());
    }

    /// A llama-server that asks for `note.txt` in its first answer and says
    /// "done" from then on. Returns its base URL and the chat requests it got.
    fn fake_llama_server() -> (String, std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>) {
        use std::io::{BufRead, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = requests.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut head = Vec::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    head.push(line.to_ascii_lowercase());
                }
                let length = head.iter().find_map(|l| l.strip_prefix("content-length:"));
                let mut body = vec![0u8; length.map_or(0, |l| l.trim().parse().unwrap())];
                reader.read_exact(&mut body).unwrap();
                let (status, answer) = if head[0].contains("/chat/completions") {
                    let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    let has_result = request["messages"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|m| m["role"] == "tool");
                    seen.lock().unwrap().push(request);
                    let delta = if has_result {
                        serde_json::json!({ "content": "done" })
                    } else {
                        serde_json::json!({ "tool_calls": [{
                            "index": 0, "id": "call", "type": "function",
                            "function": { "name": "Read", "arguments": "{\"file_path\":\"note.txt\"}" }
                        }] })
                    };
                    let chunk = serde_json::json!({
                        "choices": [{ "index": 0, "delta": delta, "finish_reason": "stop" }]
                    });
                    ("200 OK", format!("data: {chunk}\n\ndata: [DONE]\n\n"))
                } else {
                    ("404 Not Found", String::new())
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: text/event-stream\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                    answer.len()
                );
            }
        });
        (url, requests)
    }

    /// Two turns through the dispatch: the second one sends what the first
    /// one read, in the place where it was read.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_next_prompt_sends_the_tool_results_of_the_last_one() {
        let (url, requests) = fake_llama_server();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".gaviero")).unwrap();
        let settings = serde_json::json!({ "providers": { "llamacpp": { "baseUrl": url } } });
        std::fs::write(dir.path().join(".gaviero/settings.json"), settings.to_string()).unwrap();
        std::fs::write(dir.path().join("note.txt"), "the word is quartz\n").unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let workspace = gaviero_core::workspace::Workspace::single_folder(dir.path().to_path_buf());
        let mut app = crate::app::App::new(workspace, tx);
        app.chat_state.agent_settings.model = "llamacpp:dispatch-test".into();
        let conv = app.chat_state.conversations[0].id.clone();
        // It was there before the turns were kept.
        app.chat_state.add_user_message_at(0, "an old question");

        let mut turns = Vec::new();
        for prompt in ["read the note", "what is the word?"] {
            let turn = super::dispatch_prompt_core(&mut app, &conv, prompt.into(), vec![], false);
            turns.push(turn.unwrap());
            while !app.acp_tasks.is_empty() {
                let event = tokio::time::timeout(std::time::Duration::from_secs(30), rx.recv());
                app.handle_event(event.await.expect("no event for 30 s").unwrap());
            }
            app.chat_state.add_system_message_at(0, "a note between the turns");
        }

        let requests = requests.lock().unwrap().clone();
        let [_, _, second_turn] = requests.as_slice() else {
            panic!("a call, its answer and one more answer: {requests:#?}");
        };
        let messages = second_turn["messages"].as_array().unwrap();
        let roles: Vec<&str> = messages.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(
            roles,
            ["system", "user", "user", "assistant", "tool", "assistant", "user"],
            "{messages:#?}"
        );
        assert_eq!(messages[1]["content"], "an old question");
        assert!(messages[4]["content"].as_str().unwrap().contains("quartz"));
        let ids = app.chat_state.context_turn_ids_at(0);
        assert_eq!(ids, [(1, turns[0].clone()), (3, turns[1].clone())]);
        cleanup_session(dir.path());
    }

    #[test]
    fn only_gavieros_own_loop_saves_a_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let app = chat_app(dir.path());
        for provider in ["claude", "codex", "cursor", "ollama", "dsh", "agy"] {
            assert!(super::transcript_options(&app, 0, "t", provider).is_none(), "{provider}");
        }
        for provider in ["llamacpp", "deepseek"] {
            let options = super::transcript_options(&app, 0, "t", provider).unwrap();
            assert!(!options.path.starts_with(dir.path()), "never in the workspace");
        }
    }

    #[test]
    fn left_out_files_are_named_per_writer() {
        let left_out = |files: &[(&str, &str)]| -> Vec<gaviero_core::turn_capture::LeftOut> {
            let of = |(rel, writer): &(&str, &str)| gaviero_core::turn_capture::LeftOut {
                rel: rel.to_string(),
                root: "/ws".into(),
                writer: writer.to_string(),
            };
            files.iter().map(of).collect()
        };
        assert_eq!(super::left_out_notice(&[]), None);
        assert_eq!(
            super::left_out_notice(&left_out(&[
                ("Cargo.lock", gaviero_core::turn_capture::OUTSIDE),
                ("src/b.rs", "chat 'opus-2'"),
                ("src/c.rs", "chat 'opus-2'"),
            ]))
            .unwrap(),
            "3 files left out of this review: src/b.rs, src/c.rs (chat 'opus-2'); \
             Cargo.lock (a program outside gaviero)"
        );
        let many = ["1", "2", "3", "4", "5", "6", "7"].map(|n| (n, "SWARM 'x'"));
        assert_eq!(
            super::left_out_notice(&left_out(&many)).unwrap(),
            "7 files left out of this review: 1, 2, 3, 4, 5 and 2 more (SWARM 'x')"
        );
        assert_eq!(
            super::left_out_notice(&left_out(&many[..1])).unwrap(),
            "1 file left out of this review: 1 (SWARM 'x')"
        );
    }

    #[test]
    fn a_shared_file_warning_names_the_agent_and_five_files() {
        let shared = |with: &str, path: &str| gaviero_core::write_claims::SharedWrite {
            with: with.into(),
            path: path.into(),
        };
        assert!(super::shared_write_notes(&[]).is_empty());
        let mut found = vec![shared("chat 'opus-2'", "src/a.rs"), shared("chat 'opus-2'", "src/b.rs")];
        found.extend((1..=7).map(|n| shared("gaviero-cli 'fix' · u1", &n.to_string())));
        assert_eq!(
            super::shared_write_notes(&found),
            [
                "⚠ chat 'opus-2' is changing the same files as this agent: src/a.rs, src/b.rs. \
                 The review will show who changed which line.",
                "⚠ gaviero-cli 'fix' · u1 is changing the same files as this agent: \
                 1, 2, 3, 4, 5 and 2 more. The review will show who changed which line.",
            ]
        );
    }

    #[tokio::test]
    async fn a_running_turn_is_told_that_another_agent_changes_its_file() {
        use gaviero_core::write_claims::{ClaimJournal, SharedWriteWatch, WriterKind};
        let dir = tempfile::tempdir().unwrap();
        let ws = std::fs::canonicalize(dir.path()).unwrap().join("ws");
        std::fs::create_dir(&ws).unwrap();
        let journal = ClaimJournal::at(dir.path().join("claims"));
        let turn = |id: &str| {
            let label = format!("chat '{id}'");
            journal.register(id, WriterKind::ChatTurn, &label, vec![ws.clone()]).unwrap()
        };
        let (own, other) = (turn("own"), turn("opus-2"));
        for w in [&own, &other] {
            w.record_before(&ws.join("a.txt"));
            std::fs::write(ws.join("a.txt"), w.id()).unwrap();
        }
        let watch = SharedWriteWatch::new(journal.clone(), own.clone());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let watching = super::watch_writes(tx, "conv".into(), Some(own), Some(watch));
        // Two rounds, and it is told once.
        let ended = tokio::time::timeout(std::time::Duration::from_millis(2600), watching).await;
        assert!(ended.is_err());
        match rx.try_recv().unwrap() {
            crate::event::Event::ConversationNote { conv_id, message } => {
                assert_eq!(conv_id, "conv");
                assert!(message.contains("chat 'opus-2'") && message.contains("a.txt"), "{message}");
            }
            _ => panic!("another event"),
        }
        assert!(rx.try_recv().is_err());
    }

    /// The warning comes while the reply is written: it must not end it, split
    /// it or get lost when the turn is over.
    #[test]
    fn a_note_leaves_the_running_reply_alone() {
        use crate::event::Event;
        use crate::panels::agent_chat::ChatRole;
        use gaviero_remote::envelope::ServerFrame;
        let dir = tempfile::tempdir().unwrap();
        let mut app = chat_app(dir.path());
        let conv_id = app.chat_state.conversations[0].id.clone();
        let done = |role: &str, content: &str| Event::MessageComplete {
            conv_id: conv_id.clone(),
            role: role.into(),
            content: content.into(),
        };
        let note = |message: &str| Event::ConversationNote {
            conv_id: conv_id.clone(),
            message: message.into(),
        };
        // What the phone got since the last call.
        let on_phone = |app: &mut crate::app::App| -> Vec<String> {
            let frames = std::mem::take(&mut app.remote.pending_frames);
            let text = |f: &ServerFrame| match f {
                ServerFrame::MessageComplete(m) => Some(m.message.content.clone()),
                _ => None,
            };
            frames.iter().filter_map(text).collect()
        };
        app.chat_state.add_user_message_at(0, "prompt");
        app.chat_state.conversations[0].is_streaming = true;
        app.chat_state.append_stream_chunk_to(&conv_id, "One. ");
        let handle = crate::app::controller::handle_event;
        handle(&mut app, note("⚠ first"));
        assert!(app.chat_state.conversations[0].is_streaming);
        assert_eq!(on_phone(&mut app), ["⚠ first"]);
        app.chat_state.append_stream_chunk_to(&conv_id, "Two.");
        app.chat_state.add_tool_call_to(&conv_id, "Edit");
        app.chat_state.background_task_started_to(&conv_id, "task_1", "search");
        app.remote.pending_frames.clear();
        handle(&mut app, done("assistant", "One. Two."));
        // The line below the reply is there already; the last one is new.
        let tasks = app.chat_state.conversations[0].messages.last().unwrap().content.clone();
        assert!(tasks.contains("Background task this turn"), "{tasks}");
        assert_eq!(on_phone(&mut app), ["One. Two.", &tasks]);
        handle(&mut app, done("system", "Error: x"));
        assert_eq!(on_phone(&mut app), ["Error: x"]);
        handle(&mut app, note("⚠ second"));
        handle(&mut app, note("⚠ third"));
        assert_eq!(on_phone(&mut app), ["⚠ second", "⚠ third"]);
        handle(&mut app, done("system", "Error: y"));

        let messages = &app.chat_state.conversations[0].messages;
        let got: Vec<_> = messages.iter().map(|m| (m.role.clone(), m.content.as_str())).collect();
        assert_eq!(
            got,
            [
                (ChatRole::User, "prompt"),
                (ChatRole::Assistant, "One. Two."),
                (ChatRole::System, "⚠ first"),
                (ChatRole::System, tasks.as_str()),
                (ChatRole::System, "Error: x"),
                (ChatRole::System, "⚠ second"),
                (ChatRole::System, "⚠ third"),
                (ChatRole::System, "Error: y"),
            ]
        );
        cleanup_session(&app.workspace_key());
    }

    /// The chat and the phone say that the model is thinking, never what.
    #[test]
    fn reasoning_shows_as_a_status_and_never_as_text() {
        use gaviero_core::observer::{AcpObserver as _, ReasoningPart};
        use gaviero_remote::envelope::ServerFrame;
        let dir = tempfile::tempdir().unwrap();
        let mut app = chat_app(dir.path());
        let conv_id = app.chat_state.conversations[0].id.clone();
        app.chat_state.add_user_message_at(0, "prompt");
        app.chat_state.conversations[0].is_streaming = true;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let observer = crate::app::observers::TuiAcpObserver {
            tx,
            conv_id,
            turn_id: "t1".into(),
            history: gaviero_core::history::HistoryRecorder::with_path_and_cap(
                dir.path().join("turns.ndjson"),
                1 << 20,
            ),
            claims: None,
        };
        // The status and the reply after what came since the last call.
        let mut state = |app: &mut crate::app::App| {
            while let Ok(event) = rx.try_recv() {
                let frame = crate::app::projection::project_hot_event(app, &event);
                if let Some(ServerFrame::StreamChunk(chunk)) = frame {
                    assert!(!chunk.text.contains("secret"), "{}", chunk.text);
                }
                crate::app::controller::handle_event(app, event);
            }
            let conv = &app.chat_state.conversations[0];
            let reply = conv.messages.last().unwrap().content.clone();
            (conv.streaming_status.clone(), reply)
        };
        let think = || {
            observer.on_reasoning(ReasoningPart::Start);
            observer.on_reasoning(ReasoningPart::Text("a secret plan"));
        };
        let seen = |status: &str, reply: &str| (status.to_string(), reply.to_string());

        think();
        assert_eq!(state(&mut app), seen("Thinking...", "prompt"));
        observer.on_reasoning(ReasoningPart::End);
        observer.on_tool_call_started("Bash: ls");
        observer.on_streaming_status("Using Bash...");
        assert_eq!(state(&mut app), seen("Using Bash...", "\n[Bash: ls]"));
        think();
        assert_eq!(state(&mut app), seen("Thinking...", "\n[Bash: ls]"));
        observer.on_reasoning(ReasoningPart::End);
        observer.on_stream_chunk("One file.");
        assert_eq!(state(&mut app), seen("Writing...", "\n[Bash: ls]\n\nOne file."));
        cleanup_session(&app.workspace_key());
    }

    /// A command sent while a reply is written stands below it, and the reply
    /// is not there twice.
    #[test]
    fn a_command_sent_meanwhile_leaves_the_running_reply_alone() {
        use crate::event::Event;
        use crate::panels::agent_chat::ChatRole;
        let dir = tempfile::tempdir().unwrap();
        for more in [None, Some("ond")] {
            let mut app = chat_app(dir.path());
            let conv_id = app.chat_state.conversations[0].id.clone();
            app.chat_state.add_user_message_at(0, "prompt");
            app.chat_state.conversations[0].is_streaming = true;
            app.chat_state.append_stream_chunk_to(&conv_id, "Sec");
            let sent = crate::app::remote::apply_remote_slash(&mut app, &conv_id, "/skills", true);
            assert!(sent.is_ok());
            if let Some(text) = more {
                app.chat_state.append_stream_chunk_to(&conv_id, text);
            }
            let done = Event::MessageComplete {
                conv_id,
                role: "assistant".into(),
                content: "Second.".into(),
            };
            crate::app::controller::handle_event(&mut app, done);
            let messages = &app.chat_state.conversations[0].messages;
            let got: Vec<_> = messages.iter().map(|m| (m.role.clone(), m.content.as_str())).collect();
            assert_eq!(got.len(), 4, "{more:?}: {got:?}");
            assert_eq!(
                got[..3],
                [
                    (ChatRole::User, "prompt"),
                    (ChatRole::Assistant, "Second."),
                    (ChatRole::User, "/skills"),
                ]
            );
            assert_eq!(got[3].0, ChatRole::System);
            cleanup_session(&app.workspace_key());
        }
    }

    /// The reply of the turn before is not this turn's: it stays as it is, and
    /// the phone does not get it again.
    #[test]
    fn a_turn_without_a_reply_leaves_the_earlier_one_alone() {
        use crate::event::Event;
        use crate::panels::agent_chat::ChatRole;
        use gaviero_remote::envelope::ServerFrame;
        let dir = tempfile::tempdir().unwrap();
        let mut app = chat_app(dir.path());
        let conv_id = app.chat_state.conversations[0].id.clone();
        // Finish a turn, and see what the phone gets.
        let finish = |app: &mut crate::app::App, role: &str, content: &str| -> Vec<String> {
            app.remote.pending_frames.clear();
            let done = Event::MessageComplete {
                conv_id: conv_id.clone(),
                role: role.into(),
                content: content.into(),
            };
            crate::app::controller::handle_event(app, done);
            let frames = std::mem::take(&mut app.remote.pending_frames);
            let text = |f: &ServerFrame| match f {
                ServerFrame::MessageComplete(m) => Some(m.message.content.clone()),
                _ => None,
            };
            frames.iter().filter_map(text).collect()
        };
        app.chat_state.add_user_message_at(0, "one");
        app.chat_state.append_stream_chunk_to(&conv_id, "First");
        assert_eq!(finish(&mut app, "assistant", "First."), ["First."]);
        app.chat_state.add_user_message_at(0, "two");
        assert_eq!(finish(&mut app, "assistant", ""), [""; 0]);
        // Nothing of this one was streamed.
        app.chat_state.add_user_message_at(0, "three");
        assert_eq!(finish(&mut app, "assistant", "Third."), ["Third."]);
        assert_eq!(finish(&mut app, "system", "Error: x"), ["Error: x"]);
        assert_eq!(finish(&mut app, "system", ""), [""; 0]);

        let messages = &app.chat_state.conversations[0].messages;
        let got: Vec<_> = messages.iter().map(|m| (m.role.clone(), m.content.as_str())).collect();
        assert_eq!(
            got,
            [
                (ChatRole::User, "one"),
                (ChatRole::Assistant, "First."),
                (ChatRole::User, "two"),
                (ChatRole::User, "three"),
                (ChatRole::Assistant, "Third."),
                (ChatRole::System, "Error: x"),
            ]
        );
        cleanup_session(&app.workspace_key());
    }

    #[test]
    fn protected_ref_refusal_blocks_env_but_not_readme() {
        let dir = tempfile::tempdir().unwrap();
        let roots = vec![("w".to_string(), dir.path().to_path_buf())];
        let env = dir.path().join(".env");
        let readme = dir.path().join("README.md");
        assert!(super::protected_ref_refusal(&env, &roots, dir.path()).is_some());
        assert!(super::protected_ref_refusal(&readme, &roots, dir.path()).is_none());
    }

    #[test]
    fn protected_ref_refusal_honours_settings_exemption() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".gaviero")).unwrap();
        std::fs::write(
            dir.path().join(".gaviero/settings.json"),
            r#"{"agent":{"permissions":{"sensitivePaths":{"allow":[".env"]}}}}"#,
        )
        .unwrap();
        let roots = vec![
            (".gaviero".to_string(), dir.path().join(".gaviero")),
            ("w".to_string(), dir.path().to_path_buf()),
        ];
        let env = dir.path().join(".env");
        assert!(super::protected_ref_refusal(&env, &roots, dir.path()).is_none());
        // The floor is never exempted.
        let token = dir.path().join(".gaviero/mcp-http-token");
        assert!(super::protected_ref_refusal(&token, &roots, dir.path()).is_some());
    }

    /// `App::new` reads session state from the OS data dir, keyed by a hash of
    /// the workspace path, so the directory has to go or the run litters it.
    fn cleanup_session(dir: &std::path::Path) {
        if let Some(state_dir) = gaviero_core::session_state::state_dir_for(dir) {
            let _ = std::fs::remove_dir_all(state_dir);
        }
    }

    #[test]
    fn up_on_the_first_prompt_row_does_not_replace_a_non_empty_draft() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = chat_app(dir.path());
        app.layout.side_panel_area = Some(ratatui::layout::Rect {
            x: 0,
            y: 0,
            width: 40,
            height: 20,
        });
        app.chat_state.add_user_message("previous prompt");

        // The caret sits on the prompt's only visual row, so Up has nowhere to
        // go inside the input — but it must not swap the draft for an old prompt.
        app.chat_state.text_input.text = "draft".to_string();
        app.chat_state.text_input.cursor = 0;
        super::handle_chat_cursor_up(&mut app);
        assert_eq!(app.chat_state.text_input.text, "draft");
        assert!(app.chat_state.history_index.is_none());

        // An empty prompt still browses history the shell way.
        app.chat_state.text_input.clear();
        super::handle_chat_cursor_up(&mut app);
        assert_eq!(app.chat_state.text_input.text, "previous prompt");
        assert_eq!(app.chat_state.history_index, Some(0));

        cleanup_session(dir.path());
    }

    fn type_into_chat(app: &mut crate::app::App, text: &str) {
        for ch in text.chars() {
            super::handle_chat_action(app, crate::keymap::Action::InsertChar(ch));
        }
    }

    #[test]
    fn chat_at_completion_offers_every_file_and_pages_through_them() {
        use crate::keymap::Action;
        let dir = tempfile::tempdir().unwrap();
        for i in 0..30 {
            std::fs::write(dir.path().join(format!("note{i:02}.md")), "x").unwrap();
        }
        let mut app = chat_app(dir.path());
        type_into_chat(&mut app, "@note");
        assert_eq!(app.chat_state.autocomplete.matches.len(), 30);

        let before = app.chat_state.scroll_offset;
        super::handle_chat_action(&mut app, Action::PageDown);
        assert_eq!(app.chat_state.autocomplete.selected, 8);
        assert_eq!(app.chat_state.scroll_offset, before, "the transcript stays put");
        for _ in 0..5 {
            super::handle_chat_action(&mut app, Action::PageDown);
        }
        assert_eq!(app.chat_state.autocomplete.selected, 29);
        super::handle_chat_action(&mut app, Action::PageUp);
        assert_eq!(app.chat_state.autocomplete.selected, 21);

        // Typing again starts the list over.
        type_into_chat(&mut app, "2");
        assert_eq!(app.chat_state.autocomplete.selected, 0);
        assert_eq!(app.chat_state.autocomplete.matches.len(), 10);

        // With the popup closed, PageUp scrolls the transcript again.
        super::handle_chat_action(&mut app, Action::Quit);
        assert!(!app.chat_state.autocomplete.is_open());
        app.chat_state.scroll_offset = 40;
        super::handle_chat_action(&mut app, Action::PageUp);
        assert_eq!(app.chat_state.scroll_offset, 20);

        cleanup_session(dir.path());
    }

    /// Park a two-question `AskUserQuestion` on the active conversation.
    fn park_question(
        app: &mut crate::app::App,
    ) -> tokio::sync::oneshot::Receiver<gaviero_core::observer::PermissionDecision> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let perm = crate::panels::agent_chat::PendingPermission::new(
            "AskUserQuestion".to_string(),
            "ask".to_string(),
            serde_json::json!({
                "questions": [
                    {
                        "question": "Which cache?",
                        "header": "Cache",
                        "multiSelect": false,
                        "options": [
                            { "label": "Redis", "description": "" },
                            { "label": "None", "description": "" }
                        ]
                    },
                    {
                        "question": "Which suites?",
                        "header": "Tests",
                        "multiSelect": true,
                        "options": [
                            { "label": "unit", "description": "" },
                            { "label": "fuzz", "description": "" }
                        ]
                    }
                ]
            }),
            tx,
        );
        let conv_id = app.chat_state.active_conversation_id().to_string();
        app.chat_state.set_pending_permission(&conv_id, perm);
        rx
    }

    fn sent_answers(
        rx: &mut tokio::sync::oneshot::Receiver<gaviero_core::observer::PermissionDecision>,
    ) -> serde_json::Value {
        match rx.try_recv().expect("the question was answered") {
            gaviero_core::observer::PermissionDecision::Allow {
                updated_input: Some(input),
            } => input["answers"].clone(),
            other => panic!("expected an allow with answers, got {other:?}"),
        }
    }

    #[test]
    fn an_agent_question_takes_a_typed_answer_from_the_keyboard() {
        use crate::keymap::Action;
        let dir = tempfile::tempdir().unwrap();
        let mut app = chat_app(dir.path());
        let mut rx = park_question(&mut app);

        // `3` is the row after the two options: the user's own answer.
        type_into_chat(&mut app, "3");
        assert!(app.chat_state.ask_is_typing());
        // Digits and `n` are text now, not option keys or deny.
        type_into_chat(&mut app, "Memcached, n=2x");
        super::handle_chat_action(&mut app, Action::Backspace);
        super::handle_chat_action(&mut app, Action::Backspace);
        type_into_chat(&mut app, "4");
        assert!(rx.try_recv().is_err(), "nothing sent while typing");

        // Enter keeps the answer and moves to the unanswered question.
        super::handle_chat_action(&mut app, Action::Enter);
        assert!(!app.chat_state.ask_is_typing());
        let ask = app.chat_state.active_conversation().pending_permission.as_ref().unwrap();
        assert_eq!(ask.ask.as_ref().unwrap().focus_q, 1);

        // A pick plus a typed answer on the multi-select question, then
        // Enter sends both questions' answers.
        type_into_chat(&mut app, "1");
        type_into_chat(&mut app, "3");
        type_into_chat(&mut app, "property tests");
        super::handle_chat_action(&mut app, Action::Enter);

        let answers = sent_answers(&mut rx);
        assert_eq!(answers["Which cache?"], "Memcached, n=4");
        assert_eq!(answers["Which suites?"], "unit, property tests");
        assert!(app.chat_state.active_conversation().pending_permission.is_none());

        cleanup_session(dir.path());
    }

    #[test]
    fn esc_stops_typing_and_a_blank_typed_answer_is_no_answer() {
        use crate::keymap::Action;
        let dir = tempfile::tempdir().unwrap();
        let mut app = chat_app(dir.path());
        let mut rx = park_question(&mut app);

        type_into_chat(&mut app, "3");
        super::handle_chat_action(&mut app, Action::Escape);
        assert!(!app.chat_state.ask_is_typing());
        // Back on the option keys: `1` picks Redis for the first question.
        type_into_chat(&mut app, "1");
        super::handle_chat_action(&mut app, Action::Tab);
        type_into_chat(&mut app, "3");
        super::handle_chat_action(&mut app, Action::Enter);
        // The blank typed answer did not answer the second question.
        assert!(rx.try_recv().is_err(), "sent with an unanswered question");
        assert!(app.chat_state.active_conversation().pending_permission.is_some());

        // A paste lands in the answer being typed, on one line.
        type_into_chat(&mut app, "3");
        assert!(app.chat_state.ask_typing_insert_str("e2e\nonly"));
        super::handle_chat_action(&mut app, Action::Enter);
        let answers = sent_answers(&mut rx);
        assert_eq!(answers["Which cache?"], "Redis");
        assert_eq!(answers["Which suites?"], "e2e only");
        assert!(app.chat_state.text_input.text.is_empty(), "the prompt box got nothing");

        cleanup_session(dir.path());
    }

    #[test]
    fn add_dir_completes_folders_only_and_accepts_into_the_argument() {
        use crate::keymap::Action;
        let ws = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        for i in 0..12 {
            std::fs::create_dir(outside.path().join(format!("proj{i:02}"))).unwrap();
        }
        std::fs::write(outside.path().join("proj_file.txt"), "x").unwrap();
        let mut app = chat_app(ws.path());

        let base = format!("{}/", outside.path().display());
        type_into_chat(&mut app, &format!("/add-dir {base}pr"));
        let ac = &app.chat_state.autocomplete;
        assert_eq!(ac.mode, crate::panels::agent_chat::AutocompleteMode::DirPath);
        assert_eq!(ac.matches.len(), 12, "{:?}", ac.matches);
        assert!(ac.matches.iter().all(|m| m.ends_with('/')), "{:?}", ac.matches);
        assert_eq!(ac.matches[11], format!("{base}proj11/"));

        super::handle_chat_action(&mut app, Action::PageDown);
        super::handle_chat_action(&mut app, Action::PageDown);
        super::handle_chat_action(&mut app, Action::Enter);
        assert_eq!(
            app.chat_state.text_input.text,
            format!("/add-dir {base}proj11/")
        );

        // A first token that only starts with `/add-dir` completes nothing.
        app.chat_state.text_input.clear();
        type_into_chat(&mut app, "/add-dirx ");
        assert!(!app.chat_state.autocomplete.is_open());

        cleanup_session(ws.path());
    }

    #[test]
    fn at_completion_includes_add_dir_grants_of_the_active_conversation() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join("local.md"), "x").unwrap();
        let outside = tempfile::tempdir().unwrap();
        let grant = outside.path().join("extra");
        std::fs::create_dir_all(grant.join("sub")).unwrap();
        std::fs::write(grant.join("sub/notes.md"), "granted").unwrap();
        let mut app = chat_app(ws.path());

        type_into_chat(&mut app, "@notes");
        assert!(app.chat_state.autocomplete.matches.is_empty());

        app.chat_state.text_input.clear();
        let idx = app.chat_state.active_conv;
        app.chat_state.conversations[idx]
            .session_read_folders
            .push(grant.clone());
        type_into_chat(&mut app, "@notes");
        assert_eq!(
            app.chat_state.autocomplete.matches,
            vec!["extra/sub/notes.md".to_string()]
        );
        // Workspace files keep their bare form in a single-folder workspace.
        app.chat_state.text_input.clear();
        type_into_chat(&mut app, "@local");
        assert_eq!(app.chat_state.autocomplete.matches, vec!["local.md".to_string()]);

        let grants = super::chat_grant_roots(&app, idx);
        let resolved = super::resolve_grant_path("extra/sub/notes.md", &grants).unwrap();
        assert_eq!(std::fs::read_to_string(resolved).unwrap(), "granted");
        assert!(super::resolve_grant_path("sub/notes.md", &grants).is_none());

        cleanup_session(ws.path());
    }

    #[test]
    fn grant_labels_never_shadow_workspace_entries() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::create_dir(ws.path().join("docs")).unwrap();
        let outside = tempfile::tempdir().unwrap();
        let first = outside.path().join("a").join("docs");
        let second = outside.path().join("b").join("docs");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        let roots = vec![(String::new(), ws.path().to_path_buf())];
        let labels: Vec<String> = super::grant_named_roots(&roots, &[first, second])
            .into_iter()
            .map(|(label, _)| label)
            .collect();
        assert_eq!(labels, vec!["a/docs".to_string(), "b/docs".to_string()]);
    }

    #[test]
    fn add_dir_lists_relative_folders_under_the_workspace_root() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::create_dir(ws.path().join("docs")).unwrap();
        std::fs::write(ws.path().join("docs.md"), "x").unwrap();
        let app = chat_app(ws.path());
        assert_eq!(super::folder_arg_matches(&app, "do"), vec!["docs/".to_string()]);
        cleanup_session(ws.path());
    }

    #[test]
    fn filesystem_queries_include_windows_paths() {
        for q in ["/", "/tmp", "\\\\server", "~", "~/x", "~\\x", "C:\\", "c:/Users"] {
            assert!(super::is_filesystem_query(q), "{q}");
        }
        for q in ["", "src", "C:", "./x", "../x", "@foo"] {
            assert!(!super::is_filesystem_query(q), "{q}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_backslash_query_lists_with_backslashes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(tmp.path().join("subdir")).unwrap();
        std::fs::write(tmp.path().join("subfile.txt"), "x").unwrap();
        let query = format!("{}\\sub", tmp.path().display().to_string().replace('/', "\\"));
        let matches = list_filesystem_matches(&query);
        let prefix = &query[..query.len() - "sub".len()];
        assert!(matches.contains(&format!("{prefix}subdir\\")), "{matches:?}");
        assert!(matches.contains(&format!("{prefix}subfile.txt")), "{matches:?}");
    }

    #[test]
    fn list_filesystem_matches_lists_entries_in_directory() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(tmp.path().join("alpha.txt"), b"x").unwrap();
        std::fs::write(tmp.path().join("alphabet.png"), b"x").unwrap();
        std::fs::write(tmp.path().join("beta.txt"), b"x").unwrap();

        let query = format!("{}/al", tmp.path().display());
        let matches = list_filesystem_matches(&query);

        assert!(matches.iter().any(|m| m.ends_with("/alpha.txt")));
        assert!(matches.iter().any(|m| m.ends_with("/alphabet.png")));
        assert!(!matches.iter().any(|m| m.ends_with("/beta.txt")));
    }

    #[test]
    fn list_filesystem_matches_appends_slash_to_directories() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(tmp.path().join("subdir")).unwrap();

        let query = format!("{}/sub", tmp.path().display());
        let matches = list_filesystem_matches(&query);

        assert!(matches.iter().any(|m| m.ends_with("/subdir/")));
    }

    #[test]
    fn list_filesystem_matches_empty_when_query_has_no_slash() {
        // Without a `/` we can't pick a parent directory — caller is expected
        // to gate this path with the `starts_with("/") || starts_with("~/")`
        // check, but we still bail safely if invoked directly.
        assert!(list_filesystem_matches("just-a-name").is_empty());
    }

    #[test]
    fn expand_tilde_expands_home_prefixed_queries() {
        let Some(home) = dirs::home_dir() else {
            return;
        };
        let expected = format!("{}/Downloads", home.display());
        assert_eq!(expand_tilde("~/Downloads"), expected);
        assert_eq!(expand_tilde("~"), home.display().to_string());
        assert_eq!(expand_tilde("/etc/hosts"), "/etc/hosts");
    }

    #[test]
    fn display_dir_prefix_keeps_path_through_last_slash() {
        assert_eq!(display_dir_prefix("/tmp/sc"), "/tmp/");
        assert_eq!(display_dir_prefix("~/Downloads/scre"), "~/Downloads/");
        assert_eq!(display_dir_prefix("noslash"), "");
    }

    /// A project whose first folder on disk holds more files than the cap
    /// lost the files after it, the top-level `CLAUDE.md` included.
    #[test]
    fn a_large_folder_never_hides_the_files_beside_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        std::fs::create_dir_all(root.join("_archive/old")).unwrap();
        for i in 0..20 {
            std::fs::write(root.join(format!("_archive/old/run{i:02}.txt")), "x").unwrap();
        }
        std::fs::create_dir_all(root.join("pipeline")).unwrap();
        std::fs::write(root.join("pipeline/CLAUDE.md"), "x").unwrap();
        std::fs::write(root.join("CLAUDE.md"), "x").unwrap();

        let files = crate::app::list_workspace_files(root, 6, &[]);
        assert_eq!(files.len(), 6, "{files:?}");
        assert_eq!(
            crate::panels::agent_chat::match_file_paths(&files, "claude.md", usize::MAX),
            ["CLAUDE.md", "pipeline/CLAUDE.md"]
        );
        assert_eq!(files, crate::app::list_workspace_files(root, 6, &[]));
    }

    /// gaviero's own state is never offered: no `@` reference may read it.
    #[test]
    fn at_completion_leaves_out_gaviero_state() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        for path in [
            ".gaviero/settings.json",
            ".gaviero/skills/plan/SKILL.md",
            ".gaviero/turns/blobs/ab/cdef",
            ".gaviero/history/turns.ndjson",
            ".gaviero/memory.db",
            ".gaviero/worktrees/agent-1/src/lib.rs",
            "worktrees/guide.md",
            "notes.md",
        ] {
            let full = root.join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, "x").unwrap();
        }
        let mut files = crate::app::list_workspace_files(root, 100, &[]);
        files.sort();
        assert_eq!(
            files,
            [
                ".gaviero/settings.json",
                ".gaviero/skills/plan/SKILL.md",
                "notes.md",
                "worktrees/guide.md"
            ]
        );
    }

    #[test]
    fn at_completion_offers_workspace_settings_ahead_of_member_copies() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let member = tmp.path().join("gaviero");
        std::fs::create_dir_all(member.join(".gaviero")).unwrap();
        std::fs::write(member.join(".gaviero/settings.json"), "member").unwrap();
        std::fs::create_dir_all(tmp.path().join(".gaviero")).unwrap();
        std::fs::write(tmp.path().join(".gaviero/settings.json"), "workspace").unwrap();
        let ws_path = tmp.path().join("demo.gaviero-workspace");
        std::fs::write(
            &ws_path,
            serde_json::to_string(&serde_json::json!({
                "folders": [{ "path": member, "name": "gaviero" }]
            }))
            .unwrap(),
        )
        .unwrap();
        let ws = gaviero_core::workspace::Workspace::load(&ws_path).unwrap();
        let roots = super::completion_named_roots(&ws);
        let files = super::completion_display_paths(&roots, |_| Vec::new());
        assert!(
            files.iter().any(|f| f == ".gaviero/settings.json"),
            "{files:?}"
        );
        assert!(files.iter().any(|f| f == "gaviero/.gaviero/settings.json"));
        let resolved = super::resolve_at_path(".gaviero/settings.json", &roots).unwrap();
        assert_eq!(std::fs::read_to_string(resolved).unwrap(), "workspace");
        let member_copy = super::resolve_at_path("gaviero/.gaviero/settings.json", &roots).unwrap();
        assert_eq!(std::fs::read_to_string(member_copy).unwrap(), "member");
    }

    // ── GIT panel ───────────────────────────────────────────────

    #[test]
    fn git_panel_reloads_on_each_entry_only() {
        use crate::app::state::{Focus, SidePanelMode};
        let dir = tempfile::tempdir().unwrap();
        git2::Repository::init(dir.path()).unwrap();
        let mut app = chat_app(dir.path());
        app.panel_visible.side_panel = false;
        app.side_panel = SidePanelMode::GitPanel;
        app.focus = Focus::Editor;
        let unstaged = |app: &crate::app::App| -> Vec<String> {
            app.git_panel
                .sections
                .iter()
                .flat_map(|s| s.unstaged.iter().map(|e| e.path.clone()))
                .collect()
        };

        assert!(!super::sync_git_panel_entry(&mut app), "hidden");

        // Stand-ins for files a shell git workflow leaves behind.
        std::fs::write(dir.path().join("shown.txt"), "s").unwrap();
        app.panel_visible.side_panel = true;
        assert!(super::sync_git_panel_entry(&mut app), "shown without focus");
        assert!(unstaged(&app).contains(&"shown.txt".to_string()), "{:?}", unstaged(&app));
        assert!(!super::sync_git_panel_entry(&mut app), "still shown");

        std::fs::write(dir.path().join("a.txt"), "a").unwrap();
        app.focus = Focus::SidePanel;
        assert!(super::sync_git_panel_entry(&mut app));
        assert!(unstaged(&app).contains(&"a.txt".to_string()), "{:?}", unstaged(&app));

        std::fs::write(dir.path().join("b.txt"), "b").unwrap();
        assert!(!super::sync_git_panel_entry(&mut app), "staying in the panel");
        assert!(!unstaged(&app).contains(&"b.txt".to_string()));

        app.focus = Focus::Terminal;
        assert!(!super::sync_git_panel_entry(&mut app));
        app.focus = Focus::SidePanel;
        assert!(super::sync_git_panel_entry(&mut app));
        assert!(unstaged(&app).contains(&"b.txt".to_string()), "{:?}", unstaged(&app));
        cleanup_session(dir.path());
    }

    #[test]
    fn plain_folder_of_clones_lists_every_clone_in_the_git_panel() {
        use crate::app::state::{Focus, SidePanelMode};
        let dir = tempfile::tempdir().unwrap();
        for name in ["app", "lib"] {
            git2::Repository::init(dir.path().join(name)).unwrap();
        }
        std::fs::create_dir_all(dir.path().join("docs")).unwrap();
        std::fs::write(dir.path().join("lib/new.rs"), "fn x() {}").unwrap();
        let mut app = chat_app(dir.path());
        // TMP may sit inside a checkout; keep only the repos under `dir`.
        let dir_canon = std::fs::canonicalize(dir.path()).unwrap();
        app.git_repos.retain(|e| e.workdir.starts_with(&dir_canon));
        let names: Vec<&str> = app.git_repos.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["app", "lib"]);

        // Files route to the clone that owns them, with a workdir-relative path.
        let (entry, rel) =
            super::git_repo_for_path(&app.git_repos, &dir.path().join("lib/new.rs")).unwrap();
        assert_eq!((entry.name.as_str(), rel.as_str()), ("lib", "new.rs"));
        assert!(super::git_repo_for_path(&app.git_repos, &dir.path().join("docs/x.md")).is_none());

        // The panel lists both clones at once, each under its own title, and
        // selecting the clone's file makes that clone the one acted on.
        app.panel_visible.side_panel = true;
        app.side_panel = SidePanelMode::GitPanel;
        app.focus = Focus::Editor;
        super::refresh_git_panel(&mut app);
        let titles: Vec<&str> = app.git_panel.sections.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(titles, ["app", "lib"]);
        assert!(app.git_panel.sections[0].unstaged.is_empty());
        let unstaged: Vec<&str> =
            app.git_panel.sections[1].unstaged.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(unstaged, ["new.rs"]);
        app.git_panel.move_down(); // app's title → lib's title
        app.git_panel.move_down(); // → lib/new.rs
        assert_eq!(app.git_panel.selected_path(), Some("new.rs"));
        assert_eq!(app.git_repos[app.git_panel.active_repo].name, "lib");

        // CHANGES spans every clone and labels entries with the repo name.
        app.refresh_git_changes();
        let labels: Vec<String> = app
            .changes_state
            .as_ref()
            .unwrap()
            .entries
            .iter()
            .map(|e| e.label.clone())
            .collect();
        assert_eq!(labels, ["lib/new.rs"]);

        // `s` stages the selected file in its own clone.
        app.handle_git_panel_action(crate::keymap::Action::InsertChar('s'));
        assert_eq!(app.git_panel.sections[1].staged.len(), 1, "staged in lib");
        assert_eq!(app.git_panel.selected_path(), Some("new.rs"), "now in Staged");
        cleanup_session(dir.path());
    }

    #[test]
    fn folder_without_any_repo_says_so_in_the_git_panel() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = chat_app(dir.path());
        app.git_repos.clear(); // TMP may sit inside a checkout
        super::refresh_git_panel(&mut app);
        assert!(app.git_panel.sections.is_empty());
        assert!(app.git_panel.error_message.is_some());
        app.handle_git_panel_action(crate::keymap::Action::CursorDown);
        assert!(app.git_panel.error_message.is_some(), "the explanation stays");
        cleanup_session(dir.path());
    }

    // ── CODE GRAPH panel ────────────────────────────────────────

    fn write_graph_file(dir: &std::path::Path, rel: &str, body: &str) {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    fn graph_app(dir: &std::path::Path) -> crate::app::App {
        use crate::app::state::{Focus, SidePanelMode};
        let mut app = chat_app(dir);
        app.panel_visible.side_panel = true;
        app.side_panel = SidePanelMode::CodeGraph;
        app.focus = Focus::SidePanel;
        app
    }

    fn section<'a>(markdown: &'a str, start: &str, end: &str) -> &'a str {
        let start = markdown
            .find(start)
            .unwrap_or_else(|| panic!("missing {start}: {markdown}"));
        let end = markdown
            .find(end)
            .unwrap_or_else(|| panic!("missing {end}: {markdown}"));
        &markdown[start..end]
    }

    #[test]
    fn code_graph_refresh_lists_symbols() {
        let dir = tempfile::tempdir().unwrap();
        write_graph_file(
            dir.path(),
            "src/lib.rs",
            "pub fn helper() {}\npub fn caller() { helper(); }\n",
        );
        gaviero_core::repo_map::graph_builder::build_graph(dir.path(), &[]).unwrap();

        let mut app = graph_app(dir.path());
        crate::app::editing::open_file(&mut app, &dir.path().join("src/lib.rs"));
        super::refresh_code_graph_panel(&mut app).unwrap();

        let markdown = &app.code_graph_panel.markdown;
        assert!(markdown.contains("## Symbols"), "{markdown}");
        assert!(markdown.contains("helper"), "{markdown}");
        assert!(markdown.contains("caller"), "{markdown}");
        assert!(app.code_graph_panel.graph_ready);
        cleanup_session(dir.path());
    }

    #[test]
    fn code_graph_refresh_lists_dependencies_and_dependents() {
        let dir = tempfile::tempdir().unwrap();
        write_graph_file(dir.path(), "src/a.rs", "pub fn a_fn() { b_fn(); }\n");
        write_graph_file(dir.path(), "src/b.rs", "pub fn b_fn() {}\n");
        gaviero_core::repo_map::graph_builder::build_graph(dir.path(), &[]).unwrap();

        let mut app = graph_app(dir.path());
        crate::app::editing::open_file(&mut app, &dir.path().join("src/a.rs"));
        super::refresh_code_graph_panel(&mut app).unwrap();
        let markdown = app.code_graph_panel.markdown.clone();
        assert!(
            section(&markdown, "## Depends on", "## Used by").contains("src/b.rs"),
            "{markdown}"
        );

        crate::app::editing::open_file(&mut app, &dir.path().join("src/b.rs"));
        super::refresh_code_graph_panel(&mut app).unwrap();
        let markdown = app.code_graph_panel.markdown.clone();
        let used_by = &markdown[markdown.find("## Used by").unwrap()..];
        assert!(used_by.contains("src/a.rs"), "{markdown}");
        cleanup_session(dir.path());
    }

    #[test]
    fn code_graph_refresh_lists_symbol_references() {
        let dir = tempfile::tempdir().unwrap();
        write_graph_file(
            dir.path(),
            "src/lib.rs",
            "pub fn helper() {}\npub fn caller() { helper(); }\n",
        );
        gaviero_core::repo_map::graph_builder::build_graph(dir.path(), &[]).unwrap();

        let mut app = graph_app(dir.path());
        crate::app::editing::open_file(&mut app, &dir.path().join("src/lib.rs"));
        {
            let buf = &mut app.buffers[app.active_buffer];
            buf.cursor.line = 1;
            buf.cursor.col = 22;
        }
        super::refresh_code_graph_panel(&mut app).unwrap();

        let markdown = &app.code_graph_panel.markdown;
        assert!(markdown.contains("## References for `helper`"), "{markdown}");
        let referenced_by = &markdown[markdown.find("### Referenced by").unwrap()..];
        assert!(referenced_by.contains("caller"), "{markdown}");
        cleanup_session(dir.path());
    }

    #[test]
    fn code_graph_refresh_without_snapshot_falls_back_to_store() {
        let dir = tempfile::tempdir().unwrap();
        write_graph_file(dir.path(), "src/lib.rs", "pub fn helper() {}\n");
        gaviero_core::repo_map::graph_builder::build_graph(dir.path(), &[]).unwrap();

        let mut app = graph_app(dir.path());
        assert!(
            app.graph_services.primary().unwrap().current().is_none(),
            "no writer thread: the store fallback must answer"
        );
        crate::app::editing::open_file(&mut app, &dir.path().join("src/lib.rs"));
        super::refresh_code_graph_panel(&mut app).unwrap();
        assert!(app.code_graph_panel.markdown.contains("helper"));
        assert!(
            app.code_graph_panel.status.contains("store view"),
            "the footer must say the rows are a store view: {:?}",
            app.code_graph_panel.status
        );
        cleanup_session(dir.path());
    }

    #[test]
    fn code_graph_missing_graph_reports_not_built() {
        let dir = tempfile::tempdir().unwrap();
        write_graph_file(dir.path(), "src/lib.rs", "pub fn helper() {}\n");

        let mut app = graph_app(dir.path());
        crate::app::editing::open_file(&mut app, &dir.path().join("src/lib.rs"));
        super::refresh_code_graph_panel(&mut app).unwrap();

        assert!(app.code_graph_panel.markdown.contains("not built yet"));
        assert!(!app.code_graph_panel.graph_ready);
        assert_eq!(app.code_graph_panel.source_file, "src/lib.rs");
        cleanup_session(dir.path());
    }

    #[test]
    fn code_graph_maybe_refresh_tracks_the_active_buffer() {
        let dir = tempfile::tempdir().unwrap();
        write_graph_file(dir.path(), "src/a.rs", "pub fn a_fn() {}\n");
        write_graph_file(dir.path(), "src/b.rs", "pub fn b_fn() {}\n");
        gaviero_core::repo_map::graph_builder::build_graph(dir.path(), &[]).unwrap();

        let mut app = graph_app(dir.path());
        crate::app::editing::open_file(&mut app, &dir.path().join("src/a.rs"));
        super::refresh_code_graph_panel(&mut app).unwrap();
        assert_eq!(app.code_graph_panel.source_file, "src/a.rs");

        crate::app::editing::open_file(&mut app, &dir.path().join("src/b.rs"));
        super::maybe_refresh_code_graph_panel(&mut app);
        assert_eq!(app.code_graph_panel.source_file, "src/b.rs");
        cleanup_session(dir.path());
    }

    #[test]
    fn code_graph_maybe_refresh_is_a_noop_when_hidden() {
        let dir = tempfile::tempdir().unwrap();
        write_graph_file(dir.path(), "src/a.rs", "pub fn a_fn() {}\n");
        write_graph_file(dir.path(), "src/b.rs", "pub fn b_fn() {}\n");
        gaviero_core::repo_map::graph_builder::build_graph(dir.path(), &[]).unwrap();

        let mut app = graph_app(dir.path());
        crate::app::editing::open_file(&mut app, &dir.path().join("src/a.rs"));
        super::refresh_code_graph_panel(&mut app).unwrap();
        app.panel_visible.side_panel = false;
        let before = app.code_graph_panel.source_file.clone();

        crate::app::editing::open_file(&mut app, &dir.path().join("src/b.rs"));
        super::maybe_refresh_code_graph_panel(&mut app);
        assert_eq!(app.code_graph_panel.source_file, before);
        cleanup_session(dir.path());
    }

    // ── Links, keys, export ─────────────────────────────────────

    fn link_fixture(
        dir: &std::path::Path,
        markdown: &str,
    ) -> (crate::app::App, ratatui::layout::Rect) {
        write_graph_file(dir, "src/b.rs", "one\ntwo\n");
        let mut app = graph_app(dir);
        let area = ratatui::layout::Rect::new(0, 0, 60, 12);
        app.layout.side_panel_area = Some(area);
        app.code_graph_panel.root = dir.to_path_buf();
        app.code_graph_panel.markdown = markdown.to_string();
        app.code_graph_panel.rendered_width = 0;
        let mut buf = ratatui::buffer::Buffer::empty(area);
        app.code_graph_panel
            .render(area, &mut buf, ratatui::style::Style::default());
        (app, area)
    }

    fn click(app: &mut crate::app::App, column: u16, row: u16) {
        app.handle_event(crate::event::Event::Mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column,
            row,
            modifiers: crossterm::event::KeyModifiers::NONE,
        }));
    }

    fn active_path(app: &crate::app::App) -> String {
        app.buffers[app.active_buffer]
            .path
            .as_ref()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default()
    }

    #[test]
    fn code_graph_link_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _area) = link_fixture(dir.path(), "[src/b.rs:2](src/b.rs#L2)\n");
        assert!(super::follow_graph_link(&mut app, "src/b.rs#L2"));
        assert!(active_path(&app).ends_with("/src/b.rs"), "{}", active_path(&app));
        assert_eq!(app.buffers[app.active_buffer].cursor.line, 1);
        cleanup_session(dir.path());
    }

    #[test]
    fn code_graph_click_opens_the_link() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, area) = link_fixture(dir.path(), "[src/b.rs:2](src/b.rs#L2)\n");
        let opened = app.buffers.len();

        click(&mut app, area.x + 1, area.y);

        assert!(app.buffers.len() > opened, "a link click must open the file");
        assert_eq!(app.focus, crate::app::state::Focus::Editor);
        cleanup_session(dir.path());
    }

    #[test]
    fn code_graph_click_on_plain_text_does_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, area) = link_fixture(dir.path(), "plain\n");
        let opened = app.buffers.len();

        click(&mut app, area.x + 1, area.y);

        assert_eq!(app.buffers.len(), opened);
        cleanup_session(dir.path());
    }

    #[test]
    fn code_graph_enter_follows_the_selected_link() {
        use crate::keymap::Action;
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _area) = link_fixture(dir.path(), "[src/b.rs:2](src/b.rs#L2)\n");
        super::handle_code_graph_action(&mut app, Action::InsertChar('n'));
        assert_eq!(app.code_graph_panel.selected_link, Some(0));
        super::handle_code_graph_action(&mut app, Action::Enter);
        assert!(active_path(&app).ends_with("/src/b.rs"), "{}", active_path(&app));
        cleanup_session(dir.path());
    }

    #[test]
    fn code_graph_wheel_scrolls_the_panel() {
        let dir = tempfile::tempdir().unwrap();
        let mut markdown = String::new();
        for i in 0..60 {
            markdown.push_str(&format!("line {i}\n\n"));
        }
        let (mut app, area) = link_fixture(dir.path(), &markdown);
        let chat_before = app.chat_state.scroll_offset;

        app.handle_event(crate::event::Event::Mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::ScrollDown,
            column: area.x + 1,
            row: area.y + 2,
            modifiers: crossterm::event::KeyModifiers::NONE,
        }));

        assert!(app.code_graph_panel.scroll.offset > 0);
        assert_eq!(app.chat_state.scroll_offset, chat_before);

        // The next frame must keep the wheel position, not snap back to the
        // (unchanged) selection at line 0.
        let scrolled = app.code_graph_panel.scroll.offset;
        let mut buf = ratatui::buffer::Buffer::empty(area);
        app.code_graph_panel
            .render(area, &mut buf, ratatui::style::Style::default());
        assert_eq!(app.code_graph_panel.scroll.offset, scrolled);
        cleanup_session(dir.path());
    }

    fn drag(app: &mut crate::app::App, column: u16, row: u16) {
        app.handle_event(crate::event::Event::Mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Drag(crossterm::event::MouseButton::Left),
            column,
            row,
            modifiers: crossterm::event::KeyModifiers::NONE,
        }));
    }

    #[test]
    fn code_graph_scrollbar_click_and_drag_scroll_the_panel() {
        let dir = tempfile::tempdir().unwrap();
        let mut markdown = String::new();
        for i in 0..60 {
            markdown.push_str(&format!("line {i}\n"));
        }
        let markdown = markdown.replace('\n', "\n\n");
        let (mut app, area) = link_fixture(dir.path(), &markdown);
        let body = crate::panels::code_graph_panel::CodeGraphPanel::geometry(area).body;
        let bar_x = body.right() - 1;
        let max = app.code_graph_panel.max_scroll(body.height as usize);
        assert!(max > 0);

        // Bottom of the track: last page, last line on the bottom row.
        click(&mut app, bar_x, body.bottom() - 1);
        assert_eq!(app.code_graph_panel.scroll.offset, max);
        assert_eq!(app.focus, crate::app::state::Focus::SidePanel);

        // Dragging back to the top follows the pointer.
        drag(&mut app, bar_x, body.y);
        assert_eq!(app.code_graph_panel.scroll.offset, 0);

        // The position survives a render.
        drag(&mut app, bar_x, body.y + body.height / 2);
        let mid = app.code_graph_panel.scroll.offset;
        assert!(mid > 0 && mid < max, "{mid} of {max}");
        let mut buf = ratatui::buffer::Buffer::empty(area);
        app.code_graph_panel
            .render(area, &mut buf, ratatui::style::Style::default());
        assert_eq!(app.code_graph_panel.scroll.offset, mid);
        let bar: Vec<&str> = (body.y..body.bottom())
            .map(|y| buf[(bar_x, y)].symbol())
            .collect();
        assert!(bar.contains(&"█") && bar.contains(&"│"), "{bar:?}");
        cleanup_session(dir.path());
    }

    #[test]
    fn code_graph_next_link_scrolls_it_into_view() {
        use crate::keymap::Action;
        let dir = tempfile::tempdir().unwrap();
        let mut markdown = String::new();
        for i in 0..40 {
            markdown.push_str(&format!("line {i}\n\n"));
        }
        markdown.push_str("[src/b.rs:2](src/b.rs#L2)\n");
        let (mut app, area) = link_fixture(dir.path(), &markdown);
        assert_eq!(app.code_graph_panel.scroll.offset, 0);

        super::handle_code_graph_action(&mut app, Action::InsertChar('n'));
        let mut buf = ratatui::buffer::Buffer::empty(area);
        app.code_graph_panel
            .render(area, &mut buf, ratatui::style::Style::default());

        let line = app.code_graph_panel.links[0].line;
        let body = crate::panels::code_graph_panel::CodeGraphPanel::geometry(area).body;
        let offset = app.code_graph_panel.scroll.offset;
        assert!(
            (offset..offset + body.height as usize).contains(&line),
            "link line {line} not visible from offset {offset}"
        );
        cleanup_session(dir.path());
    }

    #[test]
    fn code_graph_export_writes_markdown() {
        let dir = tempfile::tempdir().unwrap();
        write_graph_file(
            dir.path(),
            "src/lib.rs",
            "pub fn helper() {}\npub fn caller() { helper(); }\n",
        );
        gaviero_core::repo_map::graph_builder::build_graph(dir.path(), &[]).unwrap();
        let mut app = graph_app(dir.path());
        crate::app::editing::open_file(&mut app, &dir.path().join("src/lib.rs"));
        super::refresh_code_graph_panel(&mut app).unwrap();

        let path = super::export_code_graph_document(&mut app).unwrap();
        assert!(path.starts_with(dir.path().join(".gaviero").join("exports")));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# "), "{text}");
        assert!(text.contains("## Symbols"), "{text}");
        assert!(text.contains("file://"), "{text}");
        assert!(text.contains("#L"), "{text}");
        assert!(app.code_graph_panel.status.contains("Wrote"));
        cleanup_session(dir.path());
    }

    /// Two folders that both hold `src/lib.rs`: switching between them must
    /// refresh, or the panel shows (and links into) the other folder.
    #[test]
    fn code_graph_maybe_refresh_tracks_the_folder_not_just_the_path() {
        use crate::app::state::{Focus, SidePanelMode};
        let tmp = tempfile::tempdir().unwrap();
        let one = tmp.path().join("one");
        let two = tmp.path().join("two");
        write_graph_file(&one, "src/lib.rs", "pub fn one_fn() {}\n");
        write_graph_file(&two, "src/lib.rs", "pub fn two_fn() {}\n");
        gaviero_core::repo_map::graph_builder::build_graph(&one, &[]).unwrap();
        gaviero_core::repo_map::graph_builder::build_graph(&two, &[]).unwrap();
        let ws_path = tmp.path().join("demo.gaviero-workspace");
        std::fs::write(
            &ws_path,
            serde_json::to_string(&serde_json::json!({
                "folders": [{ "path": one, "name": "one" }, { "path": two, "name": "two" }]
            }))
            .unwrap(),
        )
        .unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = crate::app::App::new(
            gaviero_core::workspace::Workspace::load(&ws_path).unwrap(),
            tx,
        );
        app.panel_visible.side_panel = true;
        app.side_panel = SidePanelMode::CodeGraph;
        app.focus = Focus::SidePanel;

        crate::app::editing::open_file(&mut app, &one.join("src/lib.rs"));
        super::refresh_code_graph_panel(&mut app).unwrap();
        assert!(app.code_graph_panel.markdown.contains("one_fn"));

        crate::app::editing::open_file(&mut app, &two.join("src/lib.rs"));
        super::maybe_refresh_code_graph_panel(&mut app);
        assert_eq!(app.code_graph_panel.source_file, "src/lib.rs");
        assert!(app.code_graph_panel.root.ends_with("two"), "{:?}", app.code_graph_panel.root);
        let markdown = &app.code_graph_panel.markdown;
        assert!(markdown.contains("two_fn") && !markdown.contains("one_fn"), "{markdown}");
        cleanup_session(&app.workspace_key());
    }

    /// A failing query replaces the document and records the file, so the
    /// per-event hook does not re-run it on every key, tick, or mouse move.
    #[test]
    fn code_graph_query_error_is_shown_once_not_retried_per_event() {
        let dir = tempfile::tempdir().unwrap();
        write_graph_file(dir.path(), "src/lib.rs", "pub fn helper() {}\n");
        let mut app = graph_app(dir.path());
        // Present (so the panel tries to read it) but not a database.
        std::fs::write(
            gaviero_core::repo_map::graph_builder::graph_db_path(dir.path()),
            "this is not a sqlite database, just text that is long enough to have a header",
        )
        .unwrap();
        crate::app::editing::open_file(&mut app, &dir.path().join("src/lib.rs"));

        assert!(super::refresh_code_graph_panel(&mut app).is_err());
        assert_eq!(app.code_graph_panel.source_file, "src/lib.rs");
        assert!(
            app.code_graph_panel.markdown.contains("Graph query failed"),
            "{}",
            app.code_graph_panel.markdown
        );
        assert!(!app.code_graph_panel.graph_ready);
        assert!(super::export_code_graph_document(&mut app).is_err());

        app.status_message = None;
        super::maybe_refresh_code_graph_panel(&mut app);
        assert!(app.status_message.is_none(), "the hook must not retry the failing query");
        cleanup_session(dir.path());
    }

    fn helper_caller_app(dir: &std::path::Path) -> crate::app::App {
        write_graph_file(
            dir,
            "src/lib.rs",
            "pub fn helper() {}\npub fn caller() { helper(); }\n",
        );
        gaviero_core::repo_map::graph_builder::build_graph(dir, &[]).unwrap();
        let mut app = graph_app(dir);
        crate::app::editing::open_file(&mut app, &dir.join("src/lib.rs"));
        app.focus = crate::app::state::Focus::Editor;
        app
    }

    #[test]
    fn code_graph_alt_s_shows_the_symbol_and_keeps_editor_focus() {
        use crate::app::state::{Focus, SidePanelMode};
        let dir = tempfile::tempdir().unwrap();
        let mut app = helper_caller_app(dir.path());
        app.panel_visible.side_panel = false;
        app.side_panel = SidePanelMode::AgentChat;
        {
            let buf = &mut app.buffers[app.active_buffer];
            buf.cursor.line = 1;
            buf.cursor.col = 22; // inside the `helper` call
        }

        app.handle_event(crate::event::Event::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('s'),
            crossterm::event::KeyModifiers::ALT,
        )));

        assert!(app.panel_visible.side_panel);
        assert_eq!(app.side_panel, SidePanelMode::CodeGraph);
        assert_eq!(app.focus, Focus::Editor, "Alt+S must not steal the keyboard");
        let markdown = &app.code_graph_panel.markdown;
        let refs = markdown.find("## References for `helper`").expect(markdown);
        let symbols = markdown.find("## Symbols").expect(markdown);
        assert!(refs < symbols, "references come first: {markdown}");
        assert!(section(markdown, "### Referenced by", "### References\n").contains("caller"));
        cleanup_session(dir.path());
    }

    /// A same-file jump does not change the active file, so only the explicit
    /// follow can update the panel.
    #[test]
    fn code_graph_follows_go_to_definition_in_the_same_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = helper_caller_app(dir.path());
        super::refresh_code_graph_panel(&mut app).unwrap();
        assert!(!app.code_graph_panel.markdown.contains("References for `helper`"));
        {
            let buf = &mut app.buffers[app.active_buffer];
            buf.cursor.line = 1;
            buf.cursor.col = 22;
        }

        crate::app::nav::goto_definition(&mut app);

        assert_eq!(app.buffers[app.active_buffer].cursor.line, 0);
        assert!(
            app.code_graph_panel.markdown.contains("## References for `helper`"),
            "{}",
            app.code_graph_panel.markdown
        );
        cleanup_session(dir.path());
    }

    #[test]
    fn code_graph_go_to_definition_leaves_a_hidden_panel_hidden() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = helper_caller_app(dir.path());
        app.panel_visible.side_panel = false;
        {
            let buf = &mut app.buffers[app.active_buffer];
            buf.cursor.line = 1;
            buf.cursor.col = 22;
        }

        crate::app::nav::goto_definition(&mut app);

        assert_eq!(app.buffers[app.active_buffer].cursor.line, 0);
        assert!(!app.panel_visible.side_panel);
        assert!(app.code_graph_panel.markdown.is_empty());
        cleanup_session(dir.path());
    }

    #[test]
    fn code_graph_depth_key_changes_the_document() {
        use crate::keymap::Action;
        let dir = tempfile::tempdir().unwrap();
        write_graph_file(dir.path(), "src/a.rs", "pub fn a_fn() { b_fn(); }\n");
        write_graph_file(dir.path(), "src/b.rs", "pub fn b_fn() { c_fn(); }\n");
        write_graph_file(dir.path(), "src/c.rs", "pub fn c_fn() {}\n");
        gaviero_core::repo_map::graph_builder::build_graph(dir.path(), &[]).unwrap();

        let mut app = graph_app(dir.path());
        crate::app::editing::open_file(&mut app, &dir.path().join("src/a.rs"));
        super::refresh_code_graph_panel(&mut app).unwrap();
        assert!(!app.code_graph_panel.markdown.contains("src/c.rs"));

        super::handle_code_graph_action(&mut app, Action::InsertChar('2'));
        assert_eq!(app.code_graph_panel.depth, 2);
        assert!(app.code_graph_panel.markdown.contains("src/c.rs"));
        cleanup_session(dir.path());
    }

    /// Cold vs warm refresh on a synthetic 60-file graph. The fixture is built
    /// from real source files through `graph_builder`, not by opening the store
    /// by hand: the panel code must never name the write-capable opener.
    #[test]
    fn code_graph_refresh_budget() {
        let dir = tempfile::tempdir().unwrap();
        let mut workspace_files: Vec<(String, String)> = Vec::new();
        for file_index in 0..60usize {
            let file = format!("src/f{file_index:03}.rs");
            let mut body = String::new();
            for symbol_index in 0..10usize {
                body.push_str(&format!(
                    "pub fn f{file_index:03}_s{symbol_index}() {{}}\n"
                ));
            }
            let callee = (file_index + 7) % 60;
            body.push_str(&format!("pub fn f{file_index:03}_call() {{\n"));
            for symbol_index in 0..10usize {
                body.push_str(&format!("    f{callee:03}_s{symbol_index}();\n"));
            }
            body.push_str("}\n");
            workspace_files.push((file, body));
        }
        for (file, body) in &workspace_files {
            write_graph_file(dir.path(), file, body);
        }
        gaviero_core::repo_map::graph_builder::build_graph(dir.path(), &[]).unwrap();

        let mut app = graph_app(dir.path());
        crate::app::editing::open_file(&mut app, &dir.path().join("src/f000.rs"));

        let cold_start = std::time::Instant::now();
        super::refresh_code_graph_panel(&mut app).unwrap();
        let cold_ms = cold_start.elapsed().as_millis();
        assert!(
            app.code_graph_panel.dependencies.len() == 1,
            "the ten calls all reach one file, got {}",
            app.code_graph_panel.dependencies.len()
        );
        assert!(app.code_graph_panel.total_dependencies == 1);

        let warm_start = std::time::Instant::now();
        for _ in 0..10 {
            super::refresh_code_graph_panel(&mut app).unwrap();
        }
        let warm_total = warm_start.elapsed().as_millis();
        let warm_avg = warm_total as f64 / 10.0;

        println!("cold_ms={cold_ms} warm_avg_ms={warm_avg:.2}");
        assert!(cold_ms < 1_000, "cold refresh took {cold_ms}ms");
        assert!(warm_total < 500, "10 warm refreshes took {warm_total}ms");
        cleanup_session(dir.path());
    }
}
