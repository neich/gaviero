//! Closing an agent chat tab (Ctrl+W in the chat).
//!
//! It always asks first (`Modal::CloseChat`): a closed conversation does not
//! come back, and Ctrl+W also closes editor and terminal tabs, so one press
//! with the focus in the wrong panel must not cost a chat.

use super::*;

/// Longest conversation title the question shows.
const TITLE_CHARS: usize = 40;

/// Ctrl+W in the chat: ask about the active conversation.
pub(super) fn request(app: &mut App) {
    let Some(id) = app
        .chat_state
        .conversations
        .get(app.chat_state.active_conv)
        .map(|c| c.id.clone())
    else {
        return;
    };
    if !refuse_for_review(app, &id) {
        app.close_chat_confirm = Some(id);
    }
}

/// `y` closes the conversation the question named, anything else keeps it.
pub(super) fn handle_key(app: &mut App, key: &crossterm::event::KeyEvent) {
    use crossterm::event::KeyCode;
    let Some(id) = app.close_chat_confirm.take() else {
        return;
    };
    // A turn can end, with changes to review, while the question is open.
    if matches!(key.code, KeyCode::Char('y') | KeyCode::Char('Y')) && !refuse_for_review(app, &id) {
        close(app, &id);
    }
}

/// A pending turn review belongs to its conversation: closing the tab would
/// orphan it (still pending, nothing to unblock). Shows the review instead.
fn refuse_for_review(app: &mut App, conv_id: &str) -> bool {
    if !super::turn_review::conv_has_pending_review(app, conv_id) {
        return false;
    }
    super::turn_review::open_for_conv(app, Some(conv_id));
    app.status_message = Some((
        "Finalize this conversation's turn review before closing it".to_string(),
        std::time::Instant::now(),
    ));
    true
}

fn close(app: &mut App, conv_id: &str) {
    // By id, not "the active one": the phone or the session host can switch
    // tabs while the question is open.
    let Some(idx) = app.chat_state.find_conv_idx(conv_id) else {
        return;
    };
    let session = super::auto_consolidate::on_close_request(app, conv_id);
    super::chat_memory::consolidate_conversation(app, conv_id, session);
    app.chat_state.close_conversation_at(idx);
    if let Err(e) =
        gaviero_core::session_state::delete_transcript(&app.workspace_key(), conv_id)
    {
        tracing::warn!("cannot remove the tool calls saved for a closed chat: {e:#}");
    }
}

/// The question's text; `None` when it is not open.
pub(super) fn dialog_lines(app: &App) -> Option<Vec<String>> {
    let id = app.close_chat_confirm.as_deref()?;
    let conv = &app.chat_state.conversations[app.chat_state.find_conv_idx(id)?];
    let mut title: String = conv.title.chars().take(TITLE_CHARS).collect();
    if conv.title.chars().count() > TITLE_CHARS {
        title.push('…');
    }
    let mut lines = vec![String::new(), format!("  Close chat \"{title}\"?"), String::new()];
    if conv.is_streaming || conv.has_running_background_agents() {
        lines.push("  Its agent is still working; closing does not stop it.".to_string());
        lines.push(String::new());
    }
    lines.push("  [y] Close   [n / Esc] Cancel".to_string());
    lines.push(String::new());
    Some(lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    /// Two chats, the second active and focused.
    fn app_with_two_chats(root: &std::path::Path) -> App {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(Workspace::single_folder(root.to_path_buf()), tx);
        while app.chat_state.conversations.len() < 2 {
            app.chat_state.new_conversation();
        }
        app.chat_state.active_conv = 1;
        app.focus = Focus::SidePanel;
        app.side_panel = SidePanelMode::AgentChat;
        app
    }

    fn press(app: &mut App, code: KeyCode, mods: KeyModifiers) {
        app.handle_event(Event::Key(KeyEvent::new(code, mods)));
    }

    fn ctrl_w(app: &mut App) {
        press(app, KeyCode::Char('w'), KeyModifiers::CONTROL);
    }

    fn ids(app: &App) -> Vec<String> {
        app.chat_state.conversations.iter().map(|c| c.id.clone()).collect()
    }

    #[test]
    fn only_y_closes_the_chat() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with_two_chats(dir.path());
        let before = ids(&app);

        for cancel in [KeyCode::Char('n'), KeyCode::Esc, KeyCode::Enter, KeyCode::Char('x')] {
            ctrl_w(&mut app);
            assert_eq!(app.close_chat_confirm.as_ref(), Some(&before[1]), "Ctrl+W only asks");
            press(&mut app, cancel, KeyModifiers::NONE);
            assert!(app.close_chat_confirm.is_none());
            assert_eq!(ids(&app), before, "{cancel:?} keeps the chat");
            assert_eq!(app.chat_state.take_input(), "", "{cancel:?} is not typed");
        }
        // A second Ctrl+W is not a yes.
        ctrl_w(&mut app);
        ctrl_w(&mut app);
        assert_eq!(ids(&app), before);

        ctrl_w(&mut app);
        press(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
        assert_eq!(ids(&app), before[..1]);
        assert!(app.close_chat_confirm.is_none());
    }

    #[test]
    fn closing_a_chat_removes_the_tool_calls_saved_for_it() {
        use gaviero_core::session_state::{state_dir_for, transcript_path};
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with_two_chats(dir.path());
        let files: Vec<_> = ids(&app)
            .iter()
            .map(|id| transcript_path(&app.workspace_key(), id).unwrap())
            .collect();
        for file in &files {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "{}\n").unwrap();
        }

        ctrl_w(&mut app);
        press(&mut app, KeyCode::Char('n'), KeyModifiers::NONE);
        assert!(files[1].exists(), "the chat is still open");
        ctrl_w(&mut app);
        press(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);

        let left: Vec<bool> = files.iter().map(|f| f.exists()).collect();
        let _ = std::fs::remove_dir_all(state_dir_for(dir.path()).unwrap());
        assert_eq!(left, [true, false]);
    }

    #[test]
    fn the_last_chat_asks_too() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with_two_chats(dir.path());
        app.chat_state.close_conversation();
        let only = ids(&app);

        ctrl_w(&mut app);
        assert_eq!(ids(&app), only);
        press(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
        assert_eq!(app.chat_state.conversations.len(), 1, "replaced by a fresh chat");
        assert_ne!(ids(&app), only);
    }

    #[test]
    fn y_closes_the_chat_it_asked_about_after_a_remote_switch() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with_two_chats(dir.path());
        app.chat_state.new_conversation();
        let before = ids(&app);
        app.chat_state.switch_conversation(0);

        ctrl_w(&mut app);
        app.chat_state.switch_conversation(2);
        app.chat_state.insert_str("draft");
        press(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);

        assert_eq!(ids(&app), before[1..]);
        assert_eq!(app.chat_state.active_conversation_id(), before[2], "still on the same chat");
        assert_eq!(app.chat_state.take_input(), "draft", "its prompt is kept");
    }

    #[test]
    fn the_question_names_the_chat_and_a_working_agent() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with_two_chats(dir.path());
        assert!(dialog_lines(&app).is_none());
        app.chat_state.conversations[1].title = "Fix the parser".into();

        ctrl_w(&mut app);
        let idle = dialog_lines(&app).unwrap().join("\n");
        assert!(idle.contains("Close chat \"Fix the parser\"?"), "{idle}");
        assert!(!idle.contains("still working"), "{idle}");

        app.chat_state.conversations[1].is_streaming = true;
        let busy = dialog_lines(&app).unwrap().join("\n");
        assert!(busy.contains("still working"), "{busy}");

        let mut term =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 40)).unwrap();
        term.draw(|frame| app.render(frame)).unwrap();
        let screen: String =
            term.backend().buffer().content().iter().map(|c| c.symbol()).collect();
        assert!(screen.contains("Close chat \"Fix the parser\"?"));
        assert!(screen.contains("[y] Close"));
    }
}
