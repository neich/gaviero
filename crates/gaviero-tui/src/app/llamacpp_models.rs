//! The models of the user's llama.cpp server in the `/model` list, the one it
//! runs now first.
//!
//! Only the server knows them, and it can run another one at any time. It is
//! asked while the user types the provider's name, never before: asking starts
//! a server that is started on demand, which loads its model. The answer comes
//! back as [`Event::LlamacppModels`]; until then the list has the built-in
//! `llamacpp:default`.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use super::App;
use crate::event::Event;

/// What came of asking the server.
#[derive(Debug, PartialEq)]
pub enum LlamacppModels {
    /// It takes its time, so it is probably loading its model; another event
    /// follows.
    Waiting,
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

/// A server that is running answers well within this time.
const PROMPT_ANSWER: Duration = Duration::from_secs(1);

/// Ask the server for its models when `query`, the text after `/model `, can
/// only mean it: from `ll` on, and with every further letter of its name.
/// Letters of a model's name ask only a server that was never asked.
pub(super) fn ask_when_named(app: &mut App, query: &str) {
    let query = query.trim().to_ascii_lowercase();
    let naming = query.len() >= 2 && PROVIDER.starts_with(&query);
    let due = match app.llamacpp_lookup {
        Lookup::NotAsked => naming || query.starts_with(PROVIDER),
        Lookup::Answered => naming,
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
        let models = gaviero_core::agent_session::tool_agent::discover_llamacpp_models(&root);
        tokio::pin!(models);
        let models = tokio::select! {
            models = &mut models => models,
            _ = tokio::time::sleep(PROMPT_ANSWER) => {
                let _ = tx.send(Event::LlamacppModels(LlamacppModels::Waiting));
                models.await
            }
        };
        let answer = match models {
            Ok(specs) => LlamacppModels::Listed(specs),
            Err(e) => LlamacppModels::Failed(format!("{e:#}")),
        };
        let _ = tx.send(Event::LlamacppModels(answer));
    });
}

pub(super) fn on_answer(app: &mut App, answer: LlamacppModels) {
    let (specs, note) = match answer {
        LlamacppModels::Waiting => {
            let note = "llama.cpp: waiting for the server to say which model it runs...";
            // What it ran before may not be what it is loading now.
            (Vec::new(), Some(note.to_string()))
        }
        LlamacppModels::Listed(specs) => {
            app.llamacpp_lookup = Lookup::Answered;
            (specs, None)
        }
        LlamacppModels::Failed(why) => {
            app.llamacpp_lookup = Lookup::Answered;
            // Who types `llama…` may mean a model of another provider.
            let text = app.chat_state.text_input.text.to_ascii_lowercase();
            let meant = text.strip_prefix("/model ").is_some_and(|spec| spec.starts_with(PROVIDER));
            let note =
                format!("llama.cpp: no model list: {why} (setting providers.llamacpp.baseUrl)");
            (Vec::new(), meant.then_some(note))
        }
    };
    app.chat_state.set_llamacpp_models(specs);
    if let Some(note) = note {
        app.status_message = Some((note, Instant::now()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keymap::Action;
    use std::io::{BufRead, Write};
    use std::sync::{Arc, Mutex};
    use tokio::sync::mpsc::UnboundedReceiver;

    /// What a server answers: how long it takes, and the model it runs.
    type Running = Arc<Mutex<(Duration, &'static str)>>;

    /// A server with one model. Returns its base URL and what it runs.
    fn server(model: &'static str) -> (String, Running) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let running: Running = Arc::new(Mutex::new((Duration::ZERO, model)));
        let now = running.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut lines = std::io::BufReader::new(stream.try_clone().unwrap()).lines();
                let request = lines.next().unwrap().unwrap();
                assert!(request.starts_with("GET /v1/models "), "{request}");
                while lines.next().is_some_and(|line| !line.unwrap().is_empty()) {}
                let (delay, model) = *now.lock().unwrap();
                std::thread::sleep(delay);
                let body = format!("{{\"data\":[{{\"id\":\"{model}\"}}]}}");
                let length = body.len();
                let head = "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length:";
                write!(stream, "{head} {length}\r\n\r\n{body}").unwrap();
            }
        });
        (url, running)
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
        // On a busy machine any answer can take its time.
        while next_event(app, rx).await {}
    }

    /// Handles the next event about the server; true: it is still waited for.
    async fn next_event(app: &mut App, rx: &mut UnboundedReceiver<Event>) -> bool {
        let answer = async {
            loop {
                let event = rx.recv().await.unwrap();
                let waiting = match &event {
                    Event::LlamacppModels(answer) => Some(*answer == LlamacppModels::Waiting),
                    _ => None,
                };
                app.handle_event(event);
                if let Some(waiting) = waiting {
                    return waiting;
                }
            }
        };
        let limit = Duration::from_secs(30);
        tokio::time::timeout(limit, answer).await.expect("no answer for 30 s")
    }

    fn matches(app: &App) -> &[String] {
        &app.chat_state.autocomplete.matches
    }

    /// The model the server runs is on top once the name can only mean this
    /// provider, and one Enter picks it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_running_model_is_the_first_choice() {
        let (url, running) = server("qwen");
        let (mut app, mut rx, _dir) = app(&url);
        type_text(&mut app, "/model l");
        assert!(app.llamacpp_lookup == Lookup::NotAsked, "`local:` starts like this too");
        type_text(&mut app, "la");
        assert_eq!(matches(&app), ["llamacpp:"], "until the server has answered");
        next_answer(&mut app, &mut rx).await;
        assert_eq!(matches(&app), ["llamacpp:qwen", "llamacpp:"]);
        app.handle_chat_action(Action::Enter);
        assert_eq!(app.chat_state.text_input.text, "/model llamacpp:qwen");
        assert!(!app.chat_state.autocomplete.is_open());
        app.handle_chat_action(Action::Enter);
        assert_eq!(app.chat_state.effective_model(), "llamacpp:qwen");

        // Restarted with another model.
        running.lock().unwrap().1 = "muse";
        type_text(&mut app, "/model ll");
        next_answer(&mut app, &mut rx).await;
        assert_eq!(matches(&app), ["llamacpp:muse", "llamacpp:"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn picking_the_provider_goes_on_to_its_models() {
        let (url, _running) = server("qwen");
        let (mut app, mut rx, _dir) = app(&url);
        type_text(&mut app, "/model ll");
        app.handle_chat_action(Action::Enter);
        assert_eq!(app.chat_state.text_input.text, "/model llamacpp:");
        assert_eq!(matches(&app), ["llamacpp:default"], "until the server has answered");
        next_answer(&mut app, &mut rx).await;
        assert_eq!(matches(&app), ["llamacpp:qwen"]);
        type_text(&mut app, "q");
        assert_eq!(matches(&app), ["llamacpp:qwen"]);
        assert!(app.llamacpp_lookup == Lookup::Answered, "a model's name asks nobody");
    }

    /// While a server that was asleep starts, what it ran before is not
    /// offered: it may be loading another model.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_server_that_starts_is_waited_for() {
        let (url, running) = server("qwen");
        let (mut app, mut rx, _dir) = app(&url);
        type_text(&mut app, "/model llamacpp:");
        next_answer(&mut app, &mut rx).await;
        *running.lock().unwrap() = (PROMPT_ANSWER * 2, "muse");
        app.handle_chat_action(Action::Backspace);
        assert_eq!(matches(&app), ["llamacpp:qwen", "llamacpp:"]);
        assert!(next_event(&mut app, &mut rx).await);
        assert_eq!(matches(&app), ["llamacpp:"]);
        let (note, _) = app.status_message.clone().unwrap();
        assert!(note.contains("waiting for the server"), "{note}");
        next_answer(&mut app, &mut rx).await;
        assert_eq!(matches(&app), ["llamacpp:muse", "llamacpp:"]);
    }

    /// Only who names the provider is told that its server is not there.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_server_that_is_not_there_is_named() {
        let (mut app, mut rx, _dir) = app("http://127.0.0.1:9/v1");
        type_text(&mut app, "/model ll");
        next_answer(&mut app, &mut rx).await;
        assert!(app.status_message.is_none(), "{:?}", app.status_message);
        app.chat_state.text_input.text.clear();
        app.chat_state.text_input.cursor = 0;
        app.chat_state.insert_str("/model llamacpp:");
        app.refresh_chat_autocomplete();
        next_answer(&mut app, &mut rx).await;
        assert_eq!(matches(&app), ["llamacpp:default"]);
        let (note, _) = app.status_message.clone().unwrap();
        assert!(note.contains("http://127.0.0.1:9/v1/models cannot be reached"), "{note}");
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
