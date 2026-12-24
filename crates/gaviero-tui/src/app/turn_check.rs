//! The check after a chat turn (`turnReview.checkCommand`, core
//! [`turn_check`](gaviero_core::turn_check)): started when a finished turn's
//! review opens, shown in that review, waited for by the prompt queue.
//!
//! What runs is what the setting said when the turn **started**: the dispatch
//! reads it ([`for_turn`]) and `Event::TurnReviewPending` carries it here, so
//! a turn cannot change the command that checks it. The result is stored in
//! the pending review and saved with it.
//!
//! Nothing here sends anything to an agent. `f` in the review puts a failure
//! into the chat box ([`put_failure_in_chat`]); the user sends it.

use std::collections::HashMap;

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use tokio_util::sync::CancellationToken;

use gaviero_core::turn_capture::{PendingReview, TurnOutcome};
use gaviero_core::turn_check::{CheckResult, CheckSpec, run_check};

use super::*;

/// Lines of a failed check's output shown in the review; `f` takes them all.
const SHOWN_OUTPUT_LINES: usize = 8;

/// A check that has not ended.
pub(crate) struct RunningCheck {
    conv_id: Option<String>,
    command: String,
    cancel: CancellationToken,
}

/// The running checks, by turn id.
pub(crate) type RunningChecks = HashMap<String, RunningCheck>;

pub(super) fn any_running(app: &App) -> bool {
    !app.turn_checks.is_empty()
}

// ── Starting and ending ──────────────────────────────────────────────

/// The check a turn that starts now gets, or `None`. `Err` is why one that is
/// set will not run.
pub(super) fn for_turn(app: &App) -> Result<Option<CheckSpec>, String> {
    let roots = app.workspace.roots();
    let Some(root) = roots.first() else {
        return Ok(None);
    };
    let Some(spec) = CheckSpec::from_settings(&app.workspace, root) else {
        return Ok(None);
    };
    // The command runs with the user's rights. When an agent changed the
    // settings, the user decides on that change first.
    let undecided = app.pending_turn_reviews.iter().any(|r| {
        r.set.files.iter().any(|c| {
            c.rel.ends_with(".gaviero/settings.json") && !r.decisions.contains_key(&c.key())
        })
    });
    if undecided {
        return Err(format!(
            "The check after this turn will not run (`{}`): a turn changed \
             .gaviero/settings.json, and you have not accepted or rejected that change yet.",
            spec.command
        ));
    }
    Ok(Some(spec))
}

/// The check to run once a turn ended with `outcome`: a turn that was stopped
/// or failed is not finished work.
pub(super) fn after(outcome: TurnOutcome, spec: Option<CheckSpec>) -> Option<CheckSpec> {
    spec.filter(|_| outcome == TurnOutcome::Completed)
}

/// Run `spec` for the turn whose review just opened.
pub(super) fn start(app: &mut App, turn_id: String, conv_id: Option<String>, spec: CheckSpec) {
    let cancel = CancellationToken::new();
    let running = RunningCheck {
        conv_id,
        command: spec.command.clone(),
        cancel: cancel.clone(),
    };
    app.turn_checks.insert(turn_id.clone(), running);
    let tx = app.event_tx.clone();
    tokio::spawn(async move {
        if let Some(result) = run_check(&spec, &cancel).await {
            let _ = tx.send(Event::TurnCheckFinished { turn_id, result });
        }
    });
}

/// A check ended: keep its result with the review, say it in the
/// conversation, and let the queue go on or pause.
pub(super) fn on_finished(app: &mut App, turn_id: &str, mut result: CheckResult) {
    // Not listed: stopped after its result was already on its way.
    let Some(run) = app.turn_checks.remove(turn_id) else {
        return;
    };
    result.output = crate::editor::normalize_paste_newlines(
        &crate::widgets::render_utils::strip_ansi(&result.output),
    );
    let review = app
        .pending_turn_reviews
        .iter_mut()
        .find(|r| r.set.turn_id == turn_id);
    let in_review = review.is_some();
    if let Some(review) = review {
        review.check = Some(result.clone());
        app.turn_capture.save_pending_later(review.clone());
    }

    let mut line = headline(&result);
    if !result.passed {
        if in_review {
            line.push_str(". In the TURN REVIEW, f puts the output into the chat box.");
        } else {
            // The review was finished first: this is where the output shows.
            line.push_str(&format!("\n{}", fenced(&result.output)));
        }
    }
    if let Some(idx) = run.conv_id.as_deref().and_then(|c| app.chat_state.find_conv_idx(c)) {
        app.chat_state.add_system_message_at(idx, &line);
    }
    app.status_message = Some((headline(&result), std::time::Instant::now()));
    let problem = (!result.passed).then(|| format!("the check failed ({})", result.status));
    super::queue_run::on_check_ended(app, turn_id, problem.as_deref());
}

/// A new prompt starts in `conv_id`: the check of the turn before it would
/// test files the agent is changing, so it is stopped.
pub(super) fn cancel_for_conv(app: &mut App, conv_id: &str) {
    let turns: Vec<String> = app
        .turn_checks
        .iter()
        .filter(|(_, run)| run.conv_id.as_deref() == Some(conv_id))
        .map(|(turn_id, _)| turn_id.clone())
        .collect();
    for turn_id in turns {
        let Some(run) = app.turn_checks.remove(&turn_id) else {
            continue;
        };
        run.cancel.cancel();
        if let Some(idx) = app.chat_state.find_conv_idx(conv_id) {
            app.chat_state.add_system_message_at(
                idx,
                &format!("Check stopped: a new prompt was sent (`{}`)", run.command),
            );
        }
        // Not known to pass, so the queue does not go on as if it had.
        super::queue_run::on_check_ended(app, &turn_id, Some("its check was stopped"));
    }
}

// ── The result in the review ─────────────────────────────────────────

/// `Check failed (exit status: 101): cargo test (12 s)`.
fn headline(check: &CheckResult) -> String {
    let took = format!("{:.1} s", check.duration_ms as f64 / 1000.0);
    match check.passed {
        true => format!("Check passed: {} ({took})", check.command),
        false => format!("Check failed ({}): {} ({took})", check.status, check.command),
    }
}

pub(super) fn failed(review: &PendingReview) -> Option<&CheckResult> {
    review.check.as_ref().filter(|c| !c.passed)
}

/// The check's lines in the review's header; none when the turn has no check.
/// `max_output` limits how much of a failure's output is shown.
pub(super) fn header_lines(
    app: &App,
    review: &PendingReview,
    max_output: usize,
) -> Vec<Line<'static>> {
    let styled = |text: String, color| Line::from(Span::styled(text, Style::default().fg(color)));
    if let Some(run) = app.turn_checks.get(&review.set.turn_id) {
        return vec![styled(
            format!(" … Check running: {}", run.command),
            theme::TEXT_DIM,
        )];
    }
    let Some(check) = &review.check else {
        return Vec::new();
    };
    if check.passed {
        return vec![styled(format!(" ✓ {}", headline(check)), theme::SUCCESS)];
    }
    let mut lines = vec![styled(format!(" ✗ {}", headline(check)), theme::ERROR)];
    let output: Vec<&str> = check
        .output
        .lines()
        .filter(|l| !l.trim().is_empty())
        .collect();
    let shown = max_output.min(SHOWN_OUTPUT_LINES);
    for line in &output[output.len().saturating_sub(shown)..] {
        lines.push(styled(format!("   {}", line.replace('\t', "    ")), theme::TEXT_DIM));
    }
    lines
}

/// The review on screen has a check, running or ended. `f` is a key only then.
pub(super) fn in_active_review(app: &App) -> bool {
    app.pending_turn_reviews
        .get(app.turn_review_view.active)
        .is_some_and(|r| r.check.is_some() || app.turn_checks.contains_key(&r.set.turn_id))
}

/// `f`: append the failure to the chat box of the turn's conversation and
/// focus it. It is only typed: nothing is sent.
pub(super) fn put_failure_in_chat(app: &mut App) -> Result<(), String> {
    let review = app
        .pending_turn_reviews
        .get(app.turn_review_view.active)
        .ok_or("No turn review is open")?;
    let check = failed(review).ok_or("This turn has no failed check")?;
    let text = failure_text(check);
    let conv_id = review.set.conv_id.clone().unwrap_or_default();
    if app.chat_state.find_conv_idx(&conv_id).is_none() {
        return Err("This turn's conversation is closed".into());
    }
    if app.chat_state.renaming {
        // The box holds the new title.
        return Err("Finish renaming the conversation first".into());
    }
    app.focus_conversation(&conv_id);
    let input = &mut app.chat_state.text_input;
    input.clear_selection();
    input.cursor = input.char_count();
    let gap = if input.text.trim().is_empty() { "" } else { "\n\n" };
    app.chat_state.insert_str(&format!("{gap}{text}"));
    Ok(())
}

fn failure_text(check: &CheckResult) -> String {
    format!(
        "The check after your last turn failed.\nCommand: {}\nResult: {}\nOutput:\n{}",
        check.command,
        check.status,
        fenced(&check.output)
    )
}

/// `text` as a code block whose fence no line of it can close.
fn fenced(text: &str) -> String {
    let longest = text
        .split(|c| c != '`')
        .map(str::len)
        .max()
        .unwrap_or(0);
    let fence = "`".repeat(longest.max(2) + 1);
    format!("{fence}\n{}\n{fence}", text.trim_end())
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::{BufRead as _, BufReader, Read as _, Write as _};
    use std::time::Duration;

    use gaviero_core::prompt_queue::ItemState;
    use gaviero_core::turn_capture::CaptureScope;

    use super::super::queue_run;
    use super::super::turn_review::{click_row, handle_turn_review_action, render_turn_review_list};
    use super::*;

    struct Fixture {
        dir: tempfile::TempDir,
        app: App,
        rx: mpsc::UnboundedReceiver<Event>,
    }

    impl Fixture {
        fn new(settings: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join(".gaviero")).unwrap();
            std::fs::write(dir.path().join(".gaviero/settings.json"), settings).unwrap();
            let (tx, rx) = mpsc::unbounded_channel();
            let app = App::new(Workspace::single_folder(dir.path().to_path_buf()), tx);
            Self { dir, app, rx }
        }

        fn spec(&self, command: &str) -> CheckSpec {
            CheckSpec {
                command: command.into(),
                root: self.dir.path().to_path_buf(),
                timeout: Duration::from_secs(30),
            }
        }

        fn conv(&self) -> String {
            self.app.chat_state.active_conversation_id().to_string()
        }

        /// Turn `id` of the active conversation writes `files` and ends well;
        /// its review reaches the app as from the dispatch task.
        fn turn(&mut self, id: &str, files: &[&str], command: Option<&str>) {
            let scope = CaptureScope {
                roots: vec![self.dir.path().to_path_buf()],
                ..CaptureScope::default()
            };
            let conv = self.conv();
            let handle = self.app.turn_capture.begin(id, Some(&conv), scope).unwrap();
            for file in files {
                std::fs::write(self.dir.path().join(file), format!("{id}\n")).unwrap();
            }
            let end = self.app.turn_capture.end(handle, TurnOutcome::Completed).unwrap();
            let check = command.map(|c| self.spec(c));
            self.app.handle_event(Event::TurnReviewPending {
                review: PendingReview::new(end.set),
                overlapped: end.overlapped_reviews,
                check,
            });
        }

        fn turn_finished(&mut self, turn_id: &str) {
            self.app.handle_event(Event::AgentTurnFinished {
                conv_id: self.conv(),
                turn_id: turn_id.into(),
                cancelled: false,
                error: None,
                proposal_count: 0,
                capture_failed: false,
            });
        }

        /// Handle events as the main loop does until `done`.
        async fn until(&mut self, done: impl Fn(&App) -> bool) {
            while !done(&self.app) {
                let event = tokio::time::timeout(Duration::from_secs(30), self.rx.recv())
                    .await
                    .expect("no event for 30 s")
                    .expect("the channel is open");
                self.app.handle_event(event);
            }
        }

        async fn until_checked(&mut self) {
            self.until(|app| !any_running(app)).await;
        }

        fn result(&self) -> &CheckResult {
            self.app.pending_turn_reviews[0].check.as_ref().expect("a check result")
        }

        /// The review panel as drawn on 60 × 24 cells, one string per row.
        fn drawn(&mut self) -> Vec<String> {
            use ratatui::Terminal;
            use ratatui::backend::TestBackend;
            let mut terminal = Terminal::new(TestBackend::new(60, 24)).unwrap();
            terminal
                .draw(|frame| render_turn_review_list(&mut self.app, frame, frame.area(), true))
                .unwrap();
            let buffer = terminal.backend().buffer();
            (0..24)
                .map(|y| (0..60).map(|x| buffer[(x, y)].symbol()).collect())
                .collect()
        }

        fn last_message(&self) -> &str {
            let conv = &self.app.chat_state.conversations[self.app.chat_state.active_conv];
            &conv.messages.last().unwrap().content
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            if let Some(state) = session_state::state_dir_for(self.dir.path()) {
                let _ = std::fs::remove_dir_all(state);
            }
        }
    }

    const QUEUE_NOTICE: fn(&App) -> String = |app| app.queue_panel.notice.clone().unwrap().0;

    /// An Ollama that answers every request with some text, after writing
    /// `file` as an agent's tool would.
    fn fake_ollama(file: std::path::PathBuf) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut length = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        length = value.trim().parse().unwrap_or(0);
                    }
                }
                let _ = reader.read_exact(&mut vec![0u8; length]);
                let _ = std::fs::write(&file, "from the agent\n");
                let body = concat!(
                    r#"{"model":"m","message":{"role":"assistant","content":"done"},"done":false}"#,
                    "\n",
                    r#"{"model":"m","done":true,"eval_count":1,"prompt_eval_count":1}"#,
                    "\n"
                );
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        url
    }

    /// A whole turn through the dispatch: the command is the one set when it
    /// started, whatever the settings say when it ends.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_setting_of_the_turn_start_is_used() {
        let mut f = Fixture::new(r#"{"turnReview":{"checkCommand":"echo at the start"}}"#);
        let conv = f.conv();
        f.app.chat_state.agent_settings.model = "ollama:m".into();
        f.app.chat_state.agent_settings.ollama_base_url =
            fake_ollama(f.dir.path().join("made.txt"));
        let sent = side_panel::dispatch_prompt_core(&mut f.app, &conv, "go".into(), vec![], false);
        sent.unwrap();

        let later = r#"{"turnReview":{"checkCommand":"echo changed later"}}"#;
        std::fs::write(f.dir.path().join(".gaviero/settings.json"), later).unwrap();
        f.app.workspace.reload_settings_cache();
        let now = CheckSpec::from_settings(&f.app.workspace, f.dir.path()).unwrap();
        assert_eq!(now.command, "echo changed later");

        f.until(|app| app.pending_turn_reviews.iter().any(|r| r.check.is_some())).await;
        assert_eq!(f.result().command, "echo at the start");
        assert_eq!(f.result().output, "at the start\n");
        assert!(f.result().passed);
        let saved = f.result().clone();
        f.app.turn_capture.flush();
        assert_eq!(f.app.turn_capture.load_pending()[0].check, Some(saved), "kept on disk");
    }

    #[tokio::test]
    async fn no_check_runs_without_the_setting() {
        let mut f = Fixture::new("{}");
        assert_eq!(for_turn(&f.app), Ok(None));
        f.turn("t1", &["a.txt"], None);
        assert!(!any_running(&f.app));
        f.app.queue_panel.queue.running = true;
        let item = f.app.queue_panel.queue.add("/reset", 1).unwrap();
        f.turn_finished("t1");
        let state = f.app.queue_panel.queue.get(&item).unwrap().state;
        assert_eq!(state, ItemState::Done, "nothing to wait for");
        assert!(f.app.pending_turn_reviews[0].check.is_none());
        assert!(!f.drawn().concat().contains("Check"));

        // A turn that was stopped or failed gets no check either.
        let spec = f.spec("true");
        assert_eq!(after(TurnOutcome::Completed, Some(spec.clone())), Some(spec.clone()));
        assert_eq!(after(TurnOutcome::Cancelled, Some(spec.clone())), None);
        assert_eq!(after(TurnOutcome::Failed, Some(spec)), None);
    }

    #[tokio::test]
    async fn the_queue_waits_for_the_check_and_pauses_when_it_fails() {
        for (command, passes) in [("sleep 0.3; exit 3", false), ("sleep 0.3", true)] {
            let mut f = Fixture::new("{}");
            let queue = &mut f.app.queue_panel.queue;
            let first = queue.add("first", 1).unwrap();
            let next = queue.add("/reset", 1).unwrap();
            queue.running = true;
            queue.start_item(&first, Some("t1".into()), 2);
            f.turn("t1", &["a.txt"], Some(command));
            f.turn_finished("t1");
            f.app.handle_event(Event::Tick);
            assert!(queue_run::window_busy(&f.app));
            assert!(restart::work_in_progress(&f.app).contains(&"agent"));
            let state = |app: &App| app.queue_panel.queue.get(&next).unwrap().state;
            assert_eq!(state(&f.app), ItemState::Waiting, "held by the check");
            assert!(QUEUE_NOTICE(&f.app).contains("its check is running"));

            f.until_checked().await;
            assert_eq!(f.app.queue_panel.queue.running, passes);
            if passes {
                assert_eq!(state(&f.app), ItemState::Done, "the next item followed");
            } else {
                assert_eq!(state(&f.app), ItemState::Waiting);
                assert_eq!(
                    QUEUE_NOTICE(&f.app),
                    "Queue paused after #1: the check failed (exit status: 3)"
                );
            }
        }
    }

    /// The check may be over before the event that ends the turn.
    #[tokio::test]
    async fn a_check_that_fails_at_once_pauses_the_queue_too() {
        let mut f = Fixture::new("{}");
        let queue = &mut f.app.queue_panel.queue;
        let first = queue.add("first", 1).unwrap();
        let next = queue.add("/reset", 1).unwrap();
        queue.running = true;
        queue.start_item(&first, Some("t1".into()), 2);
        f.turn("t1", &["a.txt"], Some("exit 1"));
        f.until_checked().await;
        f.turn_finished("t1");
        let queue = &f.app.queue_panel.queue;
        assert!(!queue.running);
        assert_eq!(queue.get(&first).unwrap().state, ItemState::Done);
        assert_eq!(queue.get(&next).unwrap().state, ItemState::Waiting);
        assert!(QUEUE_NOTICE(&f.app).contains("the check failed"), "the reason stays on screen");
    }

    #[tokio::test]
    async fn a_new_prompt_stops_the_check() {
        let mut f = Fixture::new("{}");
        f.turn("t1", &["a.txt"], Some("sleep 60"));
        let conv = f.conv();
        cancel_for_conv(&mut f.app, "another conversation");
        assert!(any_running(&f.app));
        cancel_for_conv(&mut f.app, &conv);
        assert!(!any_running(&f.app));
        assert!(f.last_message().starts_with("Check stopped"), "{}", f.last_message());
        // A result that was already on its way is dropped.
        let late = CheckResult {
            command: "sleep 60".into(),
            passed: true,
            status: "exit status: 0".into(),
            output: String::new(),
            duration_ms: 1,
        };
        f.app.handle_event(Event::TurnCheckFinished { turn_id: "t1".into(), result: late });
        assert!(f.app.pending_turn_reviews[0].check.is_none());
    }

    #[tokio::test]
    async fn a_command_an_agent_wrote_waits_for_the_review() {
        let mut f = Fixture::new(r#"{"turnReview":{"checkCommand":"true"}}"#);
        assert!(matches!(for_turn(&f.app), Ok(Some(_))));
        f.turn("t1", &[".gaviero/settings.json", "a.txt"], None);
        let why = for_turn(&f.app).unwrap_err();
        assert!(why.contains(".gaviero/settings.json"), "{why}");
        // Rejecting puts the user's own file back; the review stays open.
        let review = &f.app.pending_turn_reviews[0];
        let of = |rel: &str| review.set.files.iter().position(|c| c.rel == rel).unwrap();
        f.app.turn_review_view.selected = of(".gaviero/settings.json");
        handle_turn_review_action(&mut f.app, &Action::InsertChar('r'));
        assert_eq!(f.app.pending_turn_reviews.len(), 1, "a.txt is undecided");
        assert!(matches!(for_turn(&f.app), Ok(Some(_))), "rejected");
    }

    #[tokio::test]
    async fn the_review_shows_the_result() {
        let mut f = Fixture::new("{}");
        let hint = |f: &Fixture| super::super::turn_review::status_hint(&f.app);
        f.turn("t1", &["a.txt"], Some("sleep 0.2; echo fine"));
        assert!(f.drawn()[2].starts_with(" … Check running: sleep 0.2; echo fine"));
        assert!(!hint(&f).contains("f: "));
        f.until_checked().await;
        let drawn = f.drawn();
        assert!(drawn[2].starts_with(" ✓ Check passed: sleep 0.2; echo fine ("), "{drawn:#?}");
        assert!(!drawn.concat().contains("   fine"), "output only of a failure");
        assert!(!hint(&f).contains("f: "));
        assert!(f.last_message().starts_with("Check passed: "));

        let mut f = Fixture::new("{}");
        f.turn("t1", &["a.txt"], Some("seq 1 40; printf '\\033[31mred\\033[0m\\n'; exit 3"));
        f.until_checked().await;
        let drawn = f.drawn();
        assert!(drawn[2].starts_with(" ✗ Check failed (exit status: 3): seq 1 40"), "{drawn:#?}");
        let output: Vec<&str> = drawn[3..11].iter().map(|l| l.trim_matches([' ', '│'])).collect();
        assert_eq!(output, ["34", "35", "36", "37", "38", "39", "40", "red"]);
        assert!(drawn[12].contains("a.txt"), "the list follows: {drawn:#?}");
        assert!(hint(&f).contains("f: failed check into the chat box"));
        assert!(f.last_message().contains("Check failed (exit status: 3)"));
    }

    #[tokio::test]
    async fn a_click_selects_the_right_row_with_a_check_shown() {
        let mut f = Fixture::new("{}");
        f.turn("t1", &["a.txt", "b.txt"], Some("sleep 0.2; seq 1 20; exit 1"));
        for _ in 0..2 {
            for (index, name) in ["a.txt", "b.txt"].into_iter().enumerate() {
                let row = f.drawn().iter().position(|l| l.contains(name)).unwrap();
                let clicked = click_row(&mut f.app, row).map(|(i, _)| i);
                assert_eq!(clicked, Some(index), "{name}");
            }
            // The rows above the list select nothing.
            assert_eq!(click_row(&mut f.app, 2), None);
            f.until_checked().await;
        }
    }

    #[tokio::test]
    async fn f_puts_the_failure_in_the_chat_box_and_sends_nothing() {
        let mut f = Fixture::new("{}");
        let conv = f.conv();
        f.turn("t1", &["a.txt"], Some("echo 'a ``` fence'; exit 3"));
        let f_key = |app: &mut App| handle_turn_review_action(app, &Action::InsertChar('f'));
        assert!(f_key(&mut f.app));
        assert!(f.app.chat_state.text_input.text.is_empty(), "still running");
        f.until_checked().await;

        // Another conversation is on screen and something is typed.
        f.app.chat_state.new_conversation();
        assert_ne!(f.conv(), conv);
        f.app.chat_state.text_input.text = "please fix:".into();
        f.app.chat_state.text_input.cursor = 0;
        let messages = |app: &App| {
            app.chat_state.conversations.iter().map(|c| c.messages.len()).sum::<usize>()
        };
        let before = messages(&f.app);
        assert!(f_key(&mut f.app));

        assert_eq!(
            f.app.chat_state.text_input.text,
            "please fix:\n\nThe check after your last turn failed.\n\
             Command: echo 'a ``` fence'; exit 3\nResult: exit status: 3\nOutput:\n\
             ````\na ``` fence\n````"
        );
        assert_eq!(f.app.chat_state.text_input.cursor, f.app.chat_state.text_input.char_count());
        assert_eq!(f.conv(), conv, "the turn's own conversation");
        assert_eq!((f.app.focus, f.app.side_panel), (Focus::SidePanel, SidePanelMode::AgentChat));
        // Nothing was sent.
        assert_eq!(messages(&f.app), before);
        assert!(f.app.acp_tasks.is_empty());
        assert!(f.app.chat_state.conversations.iter().all(|c| !c.is_streaming));
        assert_eq!(f.app.pending_turn_reviews.len(), 1, "the review is still open");
    }

    /// With the review already finished, the conversation is the only place
    /// left for the output.
    #[tokio::test]
    async fn a_failure_after_the_review_is_told_in_the_conversation() {
        let mut f = Fixture::new("{}");
        f.turn("t1", &["a.txt"], Some("sleep 0.2; echo broken; exit 1"));
        handle_turn_review_action(&mut f.app, &Action::InsertChar('A'));
        assert!(f.app.pending_turn_reviews.is_empty());
        f.until_checked().await;
        assert!(f.last_message().contains("```\nbroken\n```"), "{}", f.last_message());
    }
}
