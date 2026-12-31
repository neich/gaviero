//! Live probe of the `llamacpp:` chat path against a running llama.cpp
//! `llama-server`: `registry::create_session` → `ToolAgentSession` → the
//! server's OpenAI-compatible endpoint, with real tool calls. The last test
//! takes the swarm path (`DeepseekBackend::llamacpp`).
//!
//! `#[ignore]`: it needs a server with a tool-calling model (`--jinja`). The
//! unit tests pin the request shape against recorded llama-server SSE; this
//! confirms a real multi-round turn — reasoning, `Read`, `Edit`, tool results
//! replayed with `reasoning_content` — edits the file. An `ollama:` session
//! would fail here: llama-server answers Ollama's `/api/chat` with 404.
//!
//! ```text
//! # server on http://127.0.0.1:8080/v1, else LLAMACPP_PROBE_URL=http://host:port/v1;
//! # model id from LLAMACPP_PROBE_MODEL (default qwen4-35b-a3b)
//! # the web search needs a SearXNG server: SEARXNG_PROBE_URL=http://host:port
//! cargo test -p gaviero-core --test llamacpp_live -- --ignored --nocapture
//! ```

use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex};

use futures::StreamExt;
use tokio::sync::Mutex;

use gaviero_core::acp::session::{AgentOptions, TranscriptOptions};
use gaviero_core::agent_session::Turn;
use gaviero_core::agent_session::registry::{SessionConstruction, create_session};
use gaviero_core::context_planner::{
    ContinuityMode, ModelSpec, PlannerMetadata, ReplayPayload, Role, RuntimeConfig,
    build_provider_profile,
};
use gaviero_core::observer::{AcpObserver, ToolCallOutcome, ToolOutputOutcome};
use gaviero_core::swarm::backend::executor::complete_to_text;
use gaviero_core::swarm::backend::{BackendConfig, CompletionRequest, create_backend};
use gaviero_core::write_gate::{WriteGatePipeline, WriteMode};

#[derive(Default)]
struct Recorder {
    chunks: StdMutex<String>,
    tools: StdMutex<Vec<String>>,
    /// Name, error flag and text of every tool result.
    results: StdMutex<Vec<(String, bool, String)>>,
    /// The final message of the turn.
    answer: StdMutex<String>,
    /// Tokens before and after each time the conversation was shortened.
    compacted: StdMutex<Vec<(u64, u64)>>,
}

struct SharedRecorder(Arc<Recorder>);

impl AcpObserver for SharedRecorder {
    fn on_stream_chunk(&self, text: &str) {
        self.0.chunks.lock().unwrap().push_str(text);
    }
    fn on_tool_call_started(&self, tool_name: &str) {
        self.0.tools.lock().unwrap().push(tool_name.to_string());
    }
    fn on_tool_call_completed(&self, outcome: &ToolCallOutcome<'_>) {
        if let Some(ToolOutputOutcome::Full { content, is_error }) = &outcome.output {
            let result = (outcome.name.to_string(), *is_error, content.to_string());
            self.0.results.lock().unwrap().push(result);
        }
    }
    fn on_streaming_status(&self, _status: &str) {}
    fn on_message_complete(&self, _role: &str, content: &str) {
        *self.0.answer.lock().unwrap() = content.to_string();
    }
    fn on_proposal_deferred(&self, _path: &Path, _old: Option<&str>, _new: &str) {}
    fn on_context_compacted(&self, _trigger: &str, pre: Option<u64>, post: Option<u64>) {
        self.0.compacted.lock().unwrap().push((pre.unwrap(), post.unwrap()));
    }
}

struct NoopWriteGateObserver;
impl gaviero_core::observer::WriteGateObserver for NoopWriteGateObserver {
    fn on_proposal_created(&self, _proposal: &gaviero_core::types::WriteProposal) {}
    fn on_proposal_updated(&self, _proposal_id: u64) {}
    fn on_proposal_finalized(&self, _path: &str) {}
}

fn base_url() -> String {
    std::env::var("LLAMACPP_PROBE_URL").unwrap_or_else(|_| "http://127.0.0.1:8080/v1".to_string())
}

fn spec() -> String {
    let model =
        std::env::var("LLAMACPP_PROBE_MODEL").unwrap_or_else(|_| "qwen4-35b-a3b".to_string());
    format!("llamacpp:{model}")
}

/// A workspace whose settings point `llamacpp:` at the server, through the
/// settings cascade as a user would configure it.
fn workspace() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".gaviero")).unwrap();
    std::fs::write(
        dir.path().join(".gaviero/settings.json"),
        serde_json::json!({ "providers": { "llamacpp": { "baseUrl": base_url() } } }).to_string(),
    )
    .unwrap();
    dir
}

fn session(
    root: &Path,
    spec: &str,
    recorder: Arc<Recorder>,
) -> Box<dyn gaviero_core::agent_session::AgentSession> {
    session_with(root, spec, recorder, AgentOptions::default())
}

fn session_with(
    root: &Path,
    spec: &str,
    recorder: Arc<Recorder>,
    options: AgentOptions,
) -> Box<dyn gaviero_core::agent_session::AgentSession> {
    let profile = build_provider_profile(&ModelSpec::parse(spec), &RuntimeConfig::default());
    assert_eq!(profile.provider, "llamacpp");
    create_session(SessionConstruction {
        write_gate: Arc::new(Mutex::new(WriteGatePipeline::new(
            WriteMode::AutoAccept,
            Box::new(NoopWriteGateObserver),
        ))),
        observer: Box::new(SharedRecorder(recorder)),
        model: spec.to_string(),
        ollama_base_url: None,
        workspace_root: root.to_path_buf(),
        additional_roots: vec![],
        agent_id: "llamacpp-live".to_string(),
        conv_id: None,
        options,
        profile,
        cancel_token: tokio_util::sync::CancellationToken::new(),
        mcp_server: None,
    })
}

fn turn(message: &str, effort: &str) -> Turn {
    Turn {
        user_message: message.to_string(),
        memory_selections: vec![],
        graph_selections: vec![],
        file_refs: vec![],
        skill_selections: vec![],
        replay_history: None,
        effort: Some(effort.to_string()),
        auto_approve: true,
        metadata: PlannerMetadata::default(),
    }
}

/// `medium` is an HTTP 400 from the Qwen4 template. After the session's
/// `/props` probe it is moved onto a level the server accepts, so the turn
/// succeeds, and `effort_support` offers exactly the server's levels.
#[tokio::test]
#[ignore = "needs a running llama-server (see module doc)"]
async fn effort_levels_come_from_the_server() {
    let props: serde_json::Value = reqwest::get(format!(
        "{}/props",
        base_url().trim_end_matches('/').trim_end_matches("/v1")
    ))
    .await
    .expect("GET /props")
    .json()
    .await
    .expect("/props is JSON (is the server still loading?)");
    let server_levels: Vec<String> = props["chat_template_caps"]["reasoning_effort_levels"]
        .as_array()
        .expect("server lists its effort levels")
        .iter()
        .map(|l| l.as_str().unwrap().to_string())
        .collect();

    let dir = workspace();
    let spec = spec();
    let recorder = Arc::new(Recorder::default());
    let mut session = session(dir.path(), &spec, recorder.clone());
    let result = session
        .send_turn(turn("Reply with exactly one word: ok", "medium"))
        .await;
    let chunks = recorder.chunks.lock().unwrap().clone();
    eprintln!("--- stream ---\n{chunks}");
    let mut stream = result.unwrap_or_else(|e| panic!("turn at medium failed: {e:#}\n{chunks}"));
    while stream.next().await.is_some() {}

    assert_eq!(
        gaviero_core::swarm::backend::effort::effort_support(&spec),
        gaviero_core::swarm::backend::effort::EffortSupport::Levels(server_levels)
    );
}

#[tokio::test]
#[ignore = "needs a running llama-server (see module doc)"]
async fn chat_turn_reads_and_edits_a_file_through_llama_server() {
    let dir = workspace();
    let root = dir.path();
    std::fs::write(root.join("calc.py"), "def add(a, b):\n    return a - b\n").unwrap();

    let spec = spec();
    let recorder = Arc::new(Recorder::default());
    let mut session = session(root, &spec, recorder.clone());
    assert_eq!(session.continuity_mode(), ContinuityMode::StatelessReplay);

    // `xhigh` is Qwen4's strongest level; an older template's list moves it
    // down to the nearest level it takes, so the field is always accepted.
    let turn = turn(
        "calc.py has a bug: add() should return the sum. Read the file, fix it \
         with an edit tool, then reply in one sentence.",
        "xhigh",
    );
    let result = session.send_turn(turn).await;
    let chunks = recorder.chunks.lock().unwrap().clone();
    let tools = recorder.tools.lock().unwrap().clone();
    eprintln!("tools: {tools:?}\n--- stream ---\n{chunks}");
    let mut stream = result.unwrap_or_else(|e| panic!("turn failed: {e:#}\n{chunks}"));
    while stream.next().await.is_some() {}

    let after = std::fs::read_to_string(root.join("calc.py")).unwrap();
    assert!(after.contains("a + b"), "calc.py not fixed:\n{after}");
    assert!(!tools.is_empty(), "the model called no tool");
}

/// Run a turn to its end and return what it recorded.
async fn run(root: &Path, options: AgentOptions, turn: Turn) -> Arc<Recorder> {
    let recorder = Arc::new(Recorder::default());
    let mut session = session_with(root, &spec(), recorder.clone(), options);
    let result = session.send_turn(turn).await;
    let chunks = recorder.chunks.lock().unwrap().clone();
    eprintln!("--- stream ---\n{chunks}");
    let mut stream = result.unwrap_or_else(|e| panic!("turn failed: {e:#}\n{chunks}"));
    while stream.next().await.is_some() {}
    recorder
}

fn replay(entries: Vec<(Role, String)>) -> Option<ReplayPayload> {
    Some(ReplayPayload { entries })
}

/// What a tool returned is there in the next turn, although the chat's own
/// messages never held it and the file is gone.
#[tokio::test]
#[ignore = "needs a running llama-server (see module doc)"]
async fn the_next_turn_knows_what_a_tool_returned() {
    let dir = workspace();
    let note = dir.path().join("note.txt");
    std::fs::write(&note, "The code word is brimtavel.\n").unwrap();
    let options = |turn_id: &str, replayed: &[(usize, &str)]| AgentOptions {
        transcript: Some(Box::new(TranscriptOptions {
            path: dir.path().join("saved/chat.transcript.jsonl"),
            turn_id: turn_id.to_string(),
            replayed: replayed.iter().map(|(i, id)| (*i, id.to_string())).collect(),
        })),
        ..AgentOptions::default()
    };

    let prompt = "Read note.txt with the Read tool. Do not tell me what it says: \
                  answer with the single word done.";
    let first = run(dir.path(), options("t1", &[]), turn(prompt, "low")).await;
    assert_eq!(first.tools.lock().unwrap().len(), 1, "it read the note");
    std::fs::remove_file(&note).unwrap();

    let question = "What is the code word in the note you read before? Use no tool, \
                    answer with the word only.";
    let mut second_turn = turn(question, "low");
    second_turn.replay_history = replay(vec![
        (Role::User, prompt.to_string()),
        (Role::Assistant, "done".to_string()),
    ]);
    let second = run(dir.path(), options("t2", &[(0, "t1")]), second_turn).await;
    let answer = second.answer.lock().unwrap().clone();
    eprintln!("--- answer ---\n{answer}");
    assert!(answer.to_lowercase().contains("brimtavel"), "{answer}");
    assert!(second.tools.lock().unwrap().is_empty(), "without a tool");
}

/// A chat that fills 85 % of the server's window (by gaviero's estimate of
/// 0.29 tokens per character) is shortened before the request, and answered.
#[tokio::test]
#[ignore = "needs a running llama-server (see module doc)"]
async fn a_conversation_that_fills_the_window_is_shortened() {
    let root = base_url().trim_end_matches('/').trim_end_matches("/v1").to_string();
    let props = reqwest::get(format!("{root}/props")).await.expect("GET /props");
    let props: serde_json::Value = props.json().await.expect("/props is JSON");
    let window = props["default_generation_settings"]["n_ctx"].as_u64().unwrap();

    let chars = (window as f64 * 0.85 / 0.29) as usize;
    let mut entries = vec![(
        Role::User,
        "I am planning a garden. The plan is called Heronwood.".to_string(),
    )];
    let mut length = 0;
    for n in 1.. {
        // Plain sentences: about 0.23 tokens per character, below the estimate.
        let answer = format!(
            "Bed number {n}: loosen the soil with a fork, take out the weeds and the stones, \
             and work in two buckets of compost. Set the seedlings in the evening, water them \
             well, and cover the ground between them with straw, so that it stays moist. "
        )
        .repeat(20);
        length += answer.len();
        entries.push((Role::Assistant, answer));
        if length > chars {
            break;
        }
        entries.push((Role::User, format!("And the next bed, number {}?", n + 1)));
    }
    let dir = workspace();
    let mut question = turn("What is my garden plan called? Answer with the name only.", "low");
    question.replay_history = replay(entries);
    let started = std::time::Instant::now();
    let recorder = run(dir.path(), AgentOptions::default(), question).await;
    let compacted = recorder.compacted.lock().unwrap().clone();
    let answer = recorder.answer.lock().unwrap().clone();
    eprintln!("window {window}, shortened {compacted:?} in {:?}", started.elapsed());
    eprintln!("--- answer ---\n{answer}");
    let [(before, after)] = compacted.as_slice() else {
        panic!("shortened once, not {compacted:?}");
    };
    assert!(*before > window * 80 / 100, "{before} of {window}");
    assert!(*after < window * 30 / 100, "summed up, not just cut: {after} of {window}");
    assert!(answer.contains("Heronwood"), "the summary keeps what was agreed: {answer}");
}

/// What the `/model` list shows for `llamacpp:`.
#[tokio::test]
#[ignore = "needs a running llama-server (see module doc)"]
async fn the_server_names_its_models() {
    let dir = workspace();
    let models = gaviero_core::agent_session::tool_agent::discover_llamacpp_models(
        dir.path(),
        || eprintln!("the server is loading its model"),
    );
    let models = models.await.unwrap();
    eprintln!("models: {models:?}");
    assert!(models.contains(&spec()), "{models:?}");
}

fn only_these_tools(names: &[&str]) -> AgentOptions {
    AgentOptions {
        available_tools: Some(names.iter().map(|name| name.to_string()).collect()),
        ..AgentOptions::default()
    }
}

/// The model finds something it cannot know through the user's search server.
#[tokio::test]
#[ignore = "needs a running llama-server and a SearXNG server (see module doc)"]
async fn the_model_searches_the_web() {
    let searxng = std::env::var("SEARXNG_PROBE_URL").expect("set SEARXNG_PROBE_URL");
    let dir = workspace();
    let settings = serde_json::json!({
        "providers": { "llamacpp": { "baseUrl": base_url() } },
        "agent": { "toolAgent": { "searxngUrl": searxng } },
    });
    std::fs::write(dir.path().join(".gaviero/settings.json"), settings.to_string()).unwrap();

    let prompt = "Which is the newest stable release of the Rust compiler? Search the web, \
                  then answer in one sentence and give the address of your source.";
    let recorder =
        run(dir.path(), only_these_tools(&["WebSearch", "WebFetch"]), turn(prompt, "low")).await;

    let tools = recorder.tools.lock().unwrap().clone();
    let results = recorder.results.lock().unwrap().clone();
    let answer = recorder.answer.lock().unwrap().clone();
    eprintln!("tools: {tools:?}\n--- answer ---\n{answer}");
    let searches: Vec<_> = results.iter().filter(|(name, ..)| name == "WebSearch").collect();
    assert!(!searches.is_empty(), "the model did not search: {results:?}");
    assert!(searches.iter().all(|(_, is_error, _)| !is_error), "{searches:?}");
    assert!(answer.contains("https://"), "the answer names its source: {answer}");
}

/// A sub-agent looks through the files and the chat's model gets its answer.
#[tokio::test]
#[ignore = "needs a running llama-server (see module doc)"]
async fn a_sub_agent_finds_a_word() {
    let dir = workspace();
    for (name, text) in [
        ("harbour.md", "The harbour opens at six.\n"),
        ("orchard.md", "The gate's password is quellimort.\n"),
        ("station.md", "Trains leave every hour.\n"),
    ] {
        std::fs::write(dir.path().join(name), text).unwrap();
    }

    let prompt = "One of the .md files in this folder holds a password. Call the Agent tool with \
                  subagent_type Explore to find it; do not read the files yourself. Then answer \
                  with the password only.";
    let recorder = run(
        dir.path(),
        only_these_tools(&["Read", "Grep", "Glob", "Agent"]),
        turn(prompt, "low"),
    )
    .await;

    let tools = recorder.tools.lock().unwrap().clone();
    let answer = recorder.answer.lock().unwrap().clone();
    eprintln!("tools: {tools:?}\n--- answer ---\n{answer}");
    assert!(tools.iter().any(|tool| tool.starts_with("Task: ")), "{tools:?}");
    assert!(answer.contains("quellimort"), "{answer}");
}

/// The swarm path: a command's result reaches the model, the reasoning stays
/// out of the answer, and a dropped stream makes the server stop generating.
#[tokio::test]
#[ignore = "needs a running llama-server (see module doc)"]
async fn a_swarm_agent_runs_a_command_and_lets_go_of_the_server() {
    let dir = workspace();
    std::fs::write(dir.path().join("word.txt"), "cormorant\n").unwrap();
    let model = spec().split_once(':').unwrap().1.to_string();
    let backend = create_backend(&BackendConfig::LlamaCpp { model }).unwrap();
    let request = |prompt: &str, tools: &[&str]| CompletionRequest {
        prompt: prompt.to_string(),
        workspace_root: dir.path().to_path_buf(),
        allowed_tools: tools.iter().map(|t| t.to_string()).collect(),
        auto_approve: true,
        effort: Some("low".to_string()),
        ..Default::default()
    };

    let recorder = Arc::new(Recorder::default());
    let answer = complete_to_text(
        backend.as_ref(),
        request("Run `cat word.txt` with Bash. Then answer with that word only.", &["Bash"]),
        Some(&SharedRecorder(recorder.clone())),
    )
    .await
    .unwrap();
    eprintln!("--- stream ---\n{}", recorder.chunks.lock().unwrap());
    eprintln!("--- answer ---\n{}", answer.text);
    assert!(answer.text.contains("cormorant"));
    assert!(!answer.text.contains("<think>"));
    assert!(recorder.tools.lock().unwrap().iter().any(|t| t.starts_with("Bash")));

    let busy = async || {
        let url = format!("{}/slots", base_url().trim_end_matches('/').trim_end_matches("/v1"));
        let slots: serde_json::Value = reqwest::get(url).await.unwrap().json().await.unwrap();
        slots.as_array().unwrap().iter().any(|s| s["is_processing"] == true)
    };
    let mut stream = backend
        .stream_completion(request("Count from 1 to 5000, one number per line.", &[]))
        .await
        .unwrap();
    stream.next().await.unwrap().unwrap();
    assert!(busy().await, "the server generates");
    drop(stream);
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    assert!(!busy().await, "the server still generates for a dropped stream");
}
