//! The paths offered by `@` completion and by path fields (chat, QUEUE, SWARM,
//! phone). Listing them walks the workspace on disk, on the event loop, so one
//! list serves a popup for as long as it is typed into: never walk per key.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use super::{App, side_panel};

/// How long a list may be reused: longer than typing a path takes, short
/// enough that a file created meanwhile is offered when the user comes back
/// to a half-typed `@name`.
const MAX_AGE: Duration = Duration::from_secs(10);

/// What a list is made from. A list is only reused for the same source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CompletionSource {
    /// Every workspace file, then the files under these `/add-dir` folders,
    /// which belong to one conversation.
    Files { grants: Vec<PathBuf> },
    /// Every workspace folder.
    Dirs,
}

impl CompletionSource {
    pub(crate) const WORKSPACE_FILES: Self = Self::Files { grants: Vec::new() };
}

/// The last list made, for the next key.
#[derive(Debug, Default)]
pub(crate) struct CompletionList {
    made: Option<(CompletionSource, Instant)>,
    paths: Vec<String>,
}

impl CompletionList {
    pub(crate) fn paths(&self) -> &[String] {
        &self.paths
    }

    fn serves(&self, source: &CompletionSource) -> bool {
        self.made
            .as_ref()
            .is_some_and(|(made_from, at)| made_from == source && at.elapsed() < MAX_AGE)
    }
}

/// Have `app.completion_list` hold the paths of `source` for completing
/// `query`. An empty query (a bare `@`, an empty field) is a popup opening and
/// always lists again; the text typed after it only filters.
pub(crate) fn ensure_list(app: &mut App, source: CompletionSource, query: &str) {
    if !query.is_empty() && app.completion_list.serves(&source) {
        return;
    }
    let paths = match &source {
        CompletionSource::Files { grants } => side_panel::completion_files(app, grants),
        CompletionSource::Dirs => side_panel::workspace_completion_dirs(app),
    };
    app.completion_list = CompletionList {
        made: Some((source, Instant::now())),
        paths,
    };
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use gaviero_core::workspace::Workspace;

    use super::*;
    use crate::keymap::Action;

    fn app_in(dir: &Path) -> App {
        std::fs::create_dir_all(dir.join(".gaviero")).unwrap();
        std::fs::write(dir.join(".gaviero/settings.json"), "{}").unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        App::new(Workspace::single_folder(dir.to_path_buf()), tx)
    }

    fn cleanup_session(dir: &Path) {
        if let Some(state_dir) = gaviero_core::session_state::state_dir_for(dir) {
            let _ = std::fs::remove_dir_all(state_dir);
        }
    }

    fn type_text(app: &mut App, text: &str) {
        for ch in text.chars() {
            side_panel::handle_chat_action(app, Action::InsertChar(ch));
        }
    }

    fn offered(app: &App) -> &[String] {
        &app.chat_state.autocomplete.matches
    }

    fn touch(path: PathBuf) {
        std::fs::write(path, "x").unwrap();
    }

    /// A file that appears after the `@` is the witness: only a new walk of
    /// the disk can offer it.
    #[test]
    fn typing_a_name_walks_the_workspace_once() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path().join("note1.md"));
        let mut app = app_in(dir.path());

        type_text(&mut app, "@");
        touch(dir.path().join("note2.md"));
        type_text(&mut app, "note");
        assert_eq!(offered(&app), ["note1.md"], "a key walked the disk");
        side_panel::handle_chat_action(&mut app, Action::Backspace);
        assert_eq!(offered(&app), ["note1.md"], "a deleted character walked the disk");

        // Back to a bare `@`, or a new one: listed again.
        for _ in 0..3 {
            side_panel::handle_chat_action(&mut app, Action::Backspace);
        }
        assert_eq!(app.chat_state.text_input.text, "@");
        assert_eq!(offered(&app), ["note1.md", "note2.md", ".gaviero/settings.json"]);

        touch(dir.path().join("note3.md"));
        type_text(&mut app, "x @note");
        assert_eq!(offered(&app), ["note1.md", "note2.md", "note3.md"]);

        cleanup_session(dir.path());
    }

    #[test]
    fn a_half_typed_name_offers_a_file_created_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path().join("other.md"));
        let mut app = app_in(dir.path());
        type_text(&mut app, "@pla");
        assert!(offered(&app).is_empty());

        touch(dir.path().join("plan.md"));
        let (_, at) = app.completion_list.made.as_mut().unwrap();
        *at -= MAX_AGE;
        type_text(&mut app, "n");
        assert_eq!(offered(&app), ["plan.md"]);

        cleanup_session(dir.path());
    }

    /// The popup stays open across a tab switch, and `/add-dir` folders belong
    /// to one conversation.
    #[test]
    fn a_list_never_serves_another_conversations_folders() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let grant = outside.path().join("extra");
        std::fs::create_dir_all(&grant).unwrap();
        touch(grant.join("notes.md"));
        touch(dir.path().join("notes_here.md"));
        let mut app = app_in(dir.path());
        let first = app.chat_state.active_conv;
        app.chat_state.conversations[first]
            .session_read_folders
            .push(grant);
        app.chat_state.new_conversation();
        let second = app.chat_state.active_conv;
        assert_ne!(first, second);

        app.chat_state.switch_conversation(first);
        type_text(&mut app, "@note");
        assert_eq!(offered(&app), ["notes_here.md", "extra/notes.md"]);
        app.chat_state.switch_conversation(second);
        type_text(&mut app, "s");
        assert_eq!(offered(&app), ["notes_here.md"]);
        app.chat_state.switch_conversation(first);
        type_text(&mut app, ".");
        assert_eq!(offered(&app), ["extra/notes.md"]);

        cleanup_session(dir.path());
    }

    #[test]
    fn folders_and_files_are_separate_lists() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        touch(dir.path().join("src/src_file.rs"));
        let mut app = app_in(dir.path());

        ensure_list(&mut app, CompletionSource::Dirs, "src");
        assert_eq!(app.completion_list.paths(), [".gaviero", "src"]);
        ensure_list(&mut app, CompletionSource::WORKSPACE_FILES, "src");
        assert_eq!(
            app.completion_list.paths(),
            [".gaviero/settings.json", "src/src_file.rs"]
        );

        cleanup_session(dir.path());
    }
}
