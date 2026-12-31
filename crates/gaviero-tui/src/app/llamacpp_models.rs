//! The models of the user's llama.cpp server in the `/model` list.
//!
//! Only the server knows them. It is asked once the user names `llamacpp:`,
//! never before: asking starts a server that is started on demand, which loads
//! its model. The answer comes back as [`Event::LlamacppModels`]; until then
//! the list has the built-in `llamacpp:default`.

use std::path::PathBuf;
use std::time::Instant;

use super::App;
use crate::event::Event;

/// What came of asking the server.
#[derive(Debug, PartialEq)]
pub enum LlamacppModels {
    /// It is still loading its model; another event follows.
    Loading,
    /// The `llamacpp:<id>` specs it offers.
    Listed(Vec<String>),
    /// Why there is no list.
    Failed(String),
}

#[derive(Default, PartialEq)]
pub(super) enum Lookup {
    #[default]
    NotAsked,
    Asking,
    Answered,
}

const PROVIDER: &str = "llamacpp:";

/// Ask the server for its models when `query`, the text after `/model `, names
/// it. It is asked again whenever the bare provider is typed or picked anew,
/// since the user can start it with another model at any time.
pub(super) fn ask_when_named(app: &mut App, query: &str) {
    let query = query.trim().to_ascii_lowercase();
    let due = match app.llamacpp_lookup {
        Lookup::NotAsked => query.starts_with(PROVIDER),
        Lookup::Answered => query == PROVIDER,
        Lookup::Asking => false,
    };
    if !due {
        return;
    }
    app.llamacpp_lookup = Lookup::Asking;
    // The folder whose settings a chat turn uses.
    let root = app.workspace.roots().first().map(|p| p.to_path_buf());
    let root = root.unwrap_or_else(|| PathBuf::from("."));
    let tx = app.event_tx.clone();
    tokio::spawn(async move {
        let loading = tx.clone();
        let models = gaviero_core::agent_session::tool_agent::discover_llamacpp_models(
            &root,
            move || drop(loading.send(Event::LlamacppModels(LlamacppModels::Loading))),
        );
        let answer = match models.await {
            Ok(specs) => LlamacppModels::Listed(specs),
            Err(e) => LlamacppModels::Failed(format!("{e:#}")),
        };
        let _ = tx.send(Event::LlamacppModels(answer));
    });
}

pub(super) fn on_answer(app: &mut App, answer: LlamacppModels) {
    let note = match answer {
        LlamacppModels::Loading => {
            "llama.cpp: waiting for the server to load its model...".to_string()
        }
        LlamacppModels::Listed(specs) => {
            app.llamacpp_lookup = Lookup::Answered;
            app.chat_state.set_llamacpp_models(specs);
            return;
        }
        LlamacppModels::Failed(why) => {
            app.llamacpp_lookup = Lookup::Answered;
            format!("llama.cpp: no model list: {why} (setting providers.llamacpp.baseUrl)")
        }
    };
    app.status_message = Some((note, Instant::now()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keymap::Action;
    use std::io::{BufRead, Write};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::mpsc::UnboundedReceiver;

    /// A server that offers one model, another one for each time it is asked:
    /// `model-1`, `model-2`, ... Returns its base URL and how often it was asked.
    fn server() -> (String, Arc<AtomicUsize>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let asked = Arc::new(AtomicUsize::new(0));
        let count = asked.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut lines = std::io::BufReader::new(stream.try_clone().unwrap()).lines();
                let request = lines.next().unwrap().unwrap();
                assert!(request.starts_with("GET /v1/models "), "{request}");
                while lines.next().is_some_and(|line| !line.unwrap().is_empty()) {}
                let n = count.fetch_add(1, Ordering::SeqCst) + 1;
                let body = format!("{{\"data\":[{{\"id\":\"model-{n}\"}}]}}");
                let length = body.len();
                let head = "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length:";
                write!(stream, "{head} {length}\r\n\r\n{body}").unwrap();
            }
        });
        (url, asked)
    }

    /// The lookups of the other providers start their programs; the list they
    /// would give is put in place instead.
    fn app(base_url: &str) -> (App, UnboundedReceiver<Event>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".gaviero")).unwrap();
        let settings = serde_json::json!({ "providers": { "llamacpp": { "baseUrl": base_url } } });
        std::fs::write(dir.path().join(".gaviero/settings.json"), settings.to_string()).unwrap();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let workspace = gaviero_core::workspace::Workspace::single_folder(dir.path().to_path_buf());
        let mut app = App::new(workspace, tx);
        let known = ["claude:opus", "claude:sonnet", "llamacpp:default"];
        app.chat_state.preset_model_options(&known);
        (app, rx, dir)
    }

    fn type_text(app: &mut App, text: &str) {
        for ch in text.chars() {
            app.handle_chat_action(Action::InsertChar(ch));
        }
    }

    async fn next_answer(app: &mut App, rx: &mut UnboundedReceiver<Event>) {
        let answer = async {
            loop {
                let event = rx.recv().await.unwrap();
                let found = matches!(event, Event::LlamacppModels(_));
                app.handle_event(event);
                if found {
                    return;
                }
            }
        };
        let limit = std::time::Duration::from_secs(30);
        tokio::time::timeout(limit, answer).await.expect("no answer for 30 s");
    }

    fn matches(app: &App) -> &[String] {
        &app.chat_state.autocomplete.matches
    }

    /// Picking the provider goes on to the models that its server has.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn picking_llamacpp_lists_the_models_of_the_server() {
        let (url, asked) = server();
        let (mut app, mut rx, _dir) = app(&url);
        type_text(&mut app, "/model llama");
        assert_eq!(matches(&app), ["llamacpp:"]);
        assert_eq!(asked.load(Ordering::SeqCst), 0, "typing towards it starts no server");

        app.handle_chat_action(Action::Enter);
        assert_eq!(app.chat_state.text_input.text, "/model llamacpp:");
        assert_eq!(matches(&app), ["llamacpp:default"], "until the server has answered");
        next_answer(&mut app, &mut rx).await;
        assert_eq!(matches(&app), ["llamacpp:model-1"]);

        app.handle_chat_action(Action::Enter);
        assert_eq!(app.chat_state.text_input.text, "/model llamacpp:model-1");
        assert!(!app.chat_state.autocomplete.is_open());
        app.handle_chat_action(Action::Enter);
        assert_eq!(app.chat_state.effective_model(), "llamacpp:model-1");

        // The rest of a name asks nobody; the provider typed anew asks again.
        type_text(&mut app, "/model llamacpp:");
        next_answer(&mut app, &mut rx).await;
        type_text(&mut app, "mod");
        assert_eq!(matches(&app), ["llamacpp:model-2"]);
        assert_eq!(asked.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_server_that_is_not_there_is_named() {
        let (mut app, mut rx, _dir) = app("http://127.0.0.1:9/v1");
        type_text(&mut app, "/model llamacpp:");
        next_answer(&mut app, &mut rx).await;
        assert_eq!(matches(&app), ["llamacpp:default"]);
        let (note, _) = app.status_message.clone().unwrap();
        assert!(note.contains("http://127.0.0.1:9/v1/models cannot be reached"), "{note}");
    }

    /// A server without a list leaves what was there; a wait is told.
    #[test]
    fn an_empty_list_changes_nothing() {
        let (mut app, _rx, _dir) = app("http://127.0.0.1:9/v1");
        on_answer(&mut app, LlamacppModels::Loading);
        assert!(app.status_message.as_ref().unwrap().0.contains("to load its model"));
        on_answer(&mut app, LlamacppModels::Listed(Vec::new()));
        assert!(app.chat_state.model_options().contains(&"llamacpp:default".to_string()));
    }

    /// The same for every other provider, and without a question to anyone.
    #[test]
    fn picking_any_provider_goes_on_to_its_models() {
        let (mut app, _rx, _dir) = app("http://127.0.0.1:9/v1");
        type_text(&mut app, "/model clau");
        assert_eq!(matches(&app)[0], "claude:");
        app.handle_chat_action(Action::Tab);
        assert_eq!(app.chat_state.text_input.text, "/model claude:");
        assert!(matches(&app).contains(&"claude:opus".to_string()));
        app.handle_chat_action(Action::Tab);
        assert!(!app.chat_state.autocomplete.is_open(), "a whole spec ends the choice");
    }
}
