//! ACP client (`dsh:`) against the in-tree `fake-acp-agent` binary.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use gaviero_core::acp::session::AgentOptions;
use gaviero_core::agent_session::agent_client_protocol::AcpClientSession;
use gaviero_core::agent_session::registry::SessionConstruction;
use gaviero_core::agent_session::{AgentSession, Turn};
use gaviero_core::context_planner::ledger::Role;
use gaviero_core::context_planner::types::ModelSpec;
use gaviero_core::context_planner::{
    PlannerMetadata, ReplayPayload, RuntimeConfig, build_provider_profile,
};
use gaviero_core::observer::{AcpObserver, PermissionDecision, WriteGateObserver};
use gaviero_core::swarm::backend::{
    BackendConfig, CompletionRequest, StopReason, UnifiedStreamEvent, WriteGateHandle,
    create_backend,
};
use gaviero_core::types::{FileScope, WriteProposal};
use gaviero_core::write_gate::{WriteGatePipeline, WriteMode};
use tempfile::TempDir;
use tokio::sync::Mutex as TokioMutex;
use tokio_util::sync::CancellationToken;

struct NoopAcp;
impl AcpObserver for NoopAcp {
    fn on_stream_chunk(&self, _text: &str) {}
    fn on_tool_call_started(&self, _tool_name: &str) {}
    fn on_streaming_status(&self, _status: &str) {}
    fn on_message_complete(&self, _role: &str, _content: &str) {}
    fn on_proposal_deferred(&self, _path: &Path, _old: Option<&str>, _new: &str) {}
}

struct RecWrite {
    paths: Arc<Mutex<Vec<PathBuf>>>,
}
impl WriteGateObserver for RecWrite {
    fn on_proposal_created(&self, proposal: &WriteProposal) {
        self.paths.lock().unwrap().push(proposal.file_path.clone());
    }
    fn on_proposal_updated(&self, _proposal_id: u64) {}
    fn on_proposal_finalized(&self, path: &str) {
        self.paths.lock().unwrap().push(PathBuf::from(path));
    }
}

struct DenyAcp;
impl AcpObserver for DenyAcp {
    fn on_stream_chunk(&self, _text: &str) {}
    fn on_tool_call_started(&self, _tool_name: &str) {}
    fn on_streaming_status(&self, _status: &str) {}
    fn on_message_complete(&self, _role: &str, _content: &str) {}
    fn on_proposal_deferred(&self, _path: &Path, _old: Option<&str>, _new: &str) {}
    fn on_permission_request(
        &self,
        _tool_name: &str,
        _description: &str,
        _input: &serde_json::Value,
        respond: tokio::sync::oneshot::Sender<PermissionDecision>,
    ) {
        let _ = respond.send(PermissionDecision::deny());
    }
}

struct RecStatus {
    status: Arc<Mutex<Vec<String>>>,
}
impl AcpObserver for RecStatus {
    fn on_stream_chunk(&self, _text: &str) {}
    fn on_tool_call_started(&self, _tool_name: &str) {}
    fn on_streaming_status(&self, status: &str) {
        self.status.lock().unwrap().push(status.to_string());
    }
    fn on_message_complete(&self, _role: &str, _content: &str) {}
    fn on_proposal_deferred(&self, _path: &Path, _old: Option<&str>, _new: &str) {}
}

fn fake_bin() -> String {
    option_env!("CARGO_BIN_EXE_fake_acp_agent")
        .map(str::to_string)
        .or_else(|| std::env::var("CARGO_BIN_EXE_fake_acp_agent").ok())
        .unwrap_or_else(|| {
            let mut p = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
            p.pop();
            p.pop();
            p.push("target");
            p.push("debug");
            if cfg!(windows) {
                p.push("fake_acp_agent.exe");
            } else {
                p.push("fake_acp_agent");
            }
            p.to_string_lossy().into_owned()
        })
}

fn workspace() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname=\"t\"\nversion=\"0.0.0\"\n",
    )
    .unwrap();
    let _ = git2::Repository::init(dir.path());
    dir
}

fn construction(
    root: &Path,
    observer: Box<dyn AcpObserver>,
    write_obs: Box<dyn WriteGateObserver>,
    auto_approve: bool,
) -> SessionConstruction {
    construction_with_gate(
        root,
        observer,
        Arc::new(TokioMutex::new(WriteGatePipeline::new(
            WriteMode::AutoAccept,
            write_obs,
        ))),
        auto_approve,
    )
}

/// Same as [`construction`] but with the caller's own gate, so a test can pick
/// the `WriteMode` and inspect what the gate accumulated.
fn construction_with_gate(
    root: &Path,
    observer: Box<dyn AcpObserver>,
    write_gate: Arc<TokioMutex<WriteGatePipeline>>,
    auto_approve: bool,
) -> SessionConstruction {
    let spec = ModelSpec::parse("dsh:deepseek-v4-flash");
    let profile = build_provider_profile(&spec, &RuntimeConfig::default());
    #[allow(deprecated)]
    SessionConstruction {
        write_gate,
        observer,
        model: "dsh:deepseek-v4-flash".into(),
        ollama_base_url: None,
        workspace_root: root.to_path_buf(),
        additional_roots: vec![],
        agent_id: "dsh".into(),
        conv_id: None,
        options: AgentOptions {
            auto_approve,
            effort: "high".into(),
            ..AgentOptions::default()
        },
        profile,
        cancel_token: CancellationToken::new(),
        mcp_server: None,
    }
}

/// Commit the whole workspace, so HEAD exists and a clean path's turn-start
/// content is recoverable from the index.
fn commit_all(dir: &Path) {
    let repo = git2::Repository::open(dir).unwrap();
    let mut index = repo.index().unwrap();
    index
        .add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None)
        .unwrap();
    index.write().unwrap();
    let tree_id = index.write_tree().unwrap();
    let tree = repo.find_tree(tree_id).unwrap();
    let sig = git2::Signature::now("Test", "test@test.com").unwrap();
    repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
        .unwrap();
}

fn deferred_gate() -> Arc<TokioMutex<WriteGatePipeline>> {
    Arc::new(TokioMutex::new(WriteGatePipeline::new(
        WriteMode::Deferred,
        Box::new(RecWrite {
            paths: Arc::new(Mutex::new(Vec::new())),
        }),
    )))
}

fn extra(scenario: &str) -> Vec<(String, String)> {
    vec![
        ("dsh_command".into(), fake_bin()),
        ("dsh_args".into(), scenario.into()),
    ]
}

#[tokio::test]
async fn consecutive_turns_reuse_child_and_forward_session_configuration() {
    let dir = workspace();
    let paths = Arc::new(Mutex::new(Vec::new()));
    let mut args = construction(
        dir.path(),
        Box::new(NoopAcp),
        Box::new(RecWrite { paths }),
        true,
    );
    args.additional_roots = vec![dir.path().join("additional")];
    let mut session = AcpClientSession::new_with_scope(args, FileScope::default())
        .with_extra(extra("inspect"))
        .with_system_prompt(Some("Return exactly the requested JSON.".into()));
    for expected in [1, 2] {
        let events = drain(&mut session, true).await;
        let report = events
            .iter()
            .find_map(|event| match event {
                UnifiedStreamEvent::TextDelta(text) => {
                    serde_json::from_str::<serde_json::Value>(text).ok()
                }
                _ => None,
            })
            .expect("fake inspection report");
        assert_eq!(report["turn"], expected);
        assert_eq!(report["model"]["modelId"], "deepseek-v4-flash");
        assert_eq!(
            report["new"]["additionalDirectories"][0],
            dir.path().join("additional").to_string_lossy().as_ref()
        );
        assert_eq!(
            report["prompt"][0]["text"],
            "Return exactly the requested JSON."
        );
    }
    Box::new(session).close().await;
}

#[tokio::test]
async fn session_new_retries_when_additional_directories_unsupported() {
    let dir = workspace();
    let paths = Arc::new(Mutex::new(Vec::new()));
    let status = Arc::new(Mutex::new(Vec::new()));
    let mut args = construction(
        dir.path(),
        Box::new(RecStatus {
            status: status.clone(),
        }),
        Box::new(RecWrite { paths }),
        true,
    );
    args.additional_roots = vec![dir.path().join("additional")];
    let mut session = AcpClientSession::new_with_scope(args, FileScope::default())
        .with_extra(extra("reject_extra_dirs"));
    let events = drain(&mut session, true).await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, UnifiedStreamEvent::TextDelta(_))),
        "{events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, UnifiedStreamEvent::Done(StopReason::EndTurn))),
        "{events:?}"
    );
    let status = status.lock().unwrap().clone();
    assert!(
        status
            .iter()
            .all(|s| !s.contains("sibling folders are not mounted")),
        "nested extra dir is already inside cwd, so it is mounted: {status:?}"
    );
    Box::new(session).close().await;
}

/// Live dsh fails `session/new` outright when one `mcpServers` entry cannot be
/// reached (`-32603`, cause in `error.data.details`). gaviero drops just that
/// server, keeps the others, and says which one it dropped.
#[tokio::test]
async fn session_new_drops_an_unreachable_mcp_server_and_keeps_the_rest() {
    let dir = workspace();
    let gav = dir.path().join(".gaviero");
    std::fs::create_dir_all(&gav).unwrap();
    std::fs::write(
        gav.join("settings.json"),
        r#"{"mcp":{"extraServers":[
            {"name":"broken-placeholder","url":"https://YOUR-MCP-ENDPOINT"},
            {"name":"reachable","url":"http://127.0.0.1:9/mcp"}
        ]}}"#,
    )
    .unwrap();
    let status = Arc::new(Mutex::new(Vec::new()));
    let args = construction(
        dir.path(),
        Box::new(RecStatus {
            status: status.clone(),
        }),
        Box::new(RecWrite {
            paths: Arc::new(Mutex::new(Vec::new())),
        }),
        true,
    );
    let mut session = AcpClientSession::new_with_scope(args, FileScope::default())
        .with_extra(extra("mcp_client_failure"));
    let events = drain(&mut session, true).await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, UnifiedStreamEvent::Done(StopReason::EndTurn))),
        "{events:?}"
    );
    let report = inspect_prompt(&events);
    let names: Vec<&str> = report["new"]["mcpServers"]
        .as_array()
        .expect("mcpServers array")
        .iter()
        .filter_map(|s| s["name"].as_str())
        .collect();
    assert!(names.contains(&"reachable"), "{report}");
    assert!(!names.contains(&"broken-placeholder"), "{report}");
    let status = status.lock().unwrap().clone();
    assert!(
        status
            .iter()
            .any(|s| s.contains("could not connect MCP server(s) broken-placeholder")),
        "{status:?}"
    );
    Box::new(session).close().await;
}

fn sibling_workspace() -> (TempDir, PathBuf, PathBuf) {
    let parent = tempfile::tempdir().unwrap();
    let primary = parent.path().join("gaviero");
    let sibling = parent.path().join("gaviero-flutter");
    std::fs::create_dir_all(primary.join("src")).unwrap();
    std::fs::write(
        primary.join("Cargo.toml"),
        "[package]\nname=\"t\"\nversion=\"0.0.0\"\n",
    )
    .unwrap();
    let _ = git2::Repository::init(&primary);
    std::fs::create_dir_all(&sibling).unwrap();
    std::fs::write(sibling.join("pubspec.yaml"), "name: flutter\n").unwrap();
    (parent, primary, sibling)
}

fn path_key(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_ascii_lowercase()
}

#[tokio::test]
async fn session_new_uses_enclosing_cwd_for_sibling_folders() {
    let (parent, primary, sibling) = sibling_workspace();
    let paths = Arc::new(Mutex::new(Vec::new()));
    let status = Arc::new(Mutex::new(Vec::new()));
    let mut args = construction(
        &primary,
        Box::new(RecStatus {
            status: status.clone(),
        }),
        Box::new(RecWrite { paths }),
        true,
    );
    args.additional_roots = vec![sibling.clone()];
    let mut session =
        AcpClientSession::new_with_scope(args, FileScope::default()).with_extra(extra("inspect"));
    let report = inspect_prompt(&drain(&mut session, true).await);
    let cwd = PathBuf::from(report["new"]["cwd"].as_str().expect("cwd"));
    assert_eq!(
        path_key(&cwd),
        path_key(parent.path()),
        "session/new cwd should be the enclosing parent, got {cwd:?}"
    );
    let extra_dirs = report["new"]["additionalDirectories"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        extra_dirs.is_empty(),
        "lifted cwd must not send additionalDirectories: {extra_dirs:?}"
    );
    let texts: Vec<&str> = report["prompt"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["text"].as_str())
        .collect();
    assert!(
        texts.iter().any(|t| t.contains("<workspace_folders>")
            && t.contains("gaviero-flutter")
            && t.contains("relative to session_root")),
        "{texts:?}"
    );
    let status = status.lock().unwrap().clone();
    assert!(
        status
            .iter()
            .any(|s| s.contains("enclosing cwd") && s.contains("additionalDirectories")),
        "{status:?}"
    );
    Box::new(session).close().await;
}

#[tokio::test]
async fn session_set_config_option_uses_advertised_opaque_model_value() {
    let dir = workspace();
    let paths = Arc::new(Mutex::new(Vec::new()));
    let mut args = construction(
        dir.path(),
        Box::new(NoopAcp),
        Box::new(RecWrite { paths }),
        true,
    );
    args.model = "dsh:deepseek-flash".into();
    let mut session = AcpClientSession::new_with_scope(args, FileScope::default())
        .with_extra(extra("model_catalog"));
    let events = drain(&mut session, true).await;
    let report = events
        .iter()
        .find_map(|event| match event {
            UnifiedStreamEvent::TextDelta(text) => {
                serde_json::from_str::<serde_json::Value>(text).ok()
            }
            _ => None,
        })
        .expect("fake catalog report");
    assert_eq!(report["model"]["configId"], "model");
    assert_eq!(
        report["model"]["value"],
        r#"["deepseek-official","deepseek-v4-flash"]"#
    );
    assert!(report["model"].get("modelId").is_none());
    Box::new(session).close().await;
}

/// dsh starts an ACP session on the retired `deepseek-v4-flash`, which it
/// treats as text-only. Asking for `deepseek-flash` must leave that alias.
#[tokio::test]
async fn flash_leaves_the_retired_alias_dsh_starts_on() {
    let dir = workspace();
    let paths = Arc::new(Mutex::new(Vec::new()));
    let mut args = construction(
        dir.path(),
        Box::new(NoopAcp),
        Box::new(RecWrite { paths }),
        true,
    );
    args.model = "dsh:deepseek-flash".into();
    let mut session = AcpClientSession::new_with_scope(args, FileScope::default())
        .with_extra(extra("model_catalog_alias"));
    let events = drain(&mut session, true).await;
    let report = events
        .iter()
        .find_map(|event| match event {
            UnifiedStreamEvent::TextDelta(text) => {
                serde_json::from_str::<serde_json::Value>(text).ok()
            }
            _ => None,
        })
        .expect("fake catalog report");
    assert_eq!(
        report["model"]["value"],
        r#"["deepseek-official","deepseek-flash"]"#,
        "{report}"
    );
    Box::new(session).close().await;
}

async fn drain_turn(session: &mut AcpClientSession, turn: Turn) -> Vec<UnifiedStreamEvent> {
    let mut stream = session.send_turn(turn).await.expect("send_turn");
    let mut out = Vec::new();
    loop {
        match tokio::time::timeout(Duration::from_secs(15), stream.next()).await {
            Ok(Some(Ok(ev))) => {
                let done = matches!(ev, UnifiedStreamEvent::Done(_));
                out.push(ev);
                if done {
                    break;
                }
            }
            Ok(Some(Err(e))) => panic!("stream error: {e:#}"),
            Ok(None) => break,
            Err(_) => panic!("ACP fake-agent turn timed out; got {out:?}"),
        }
    }
    out
}

fn inspect_prompt(events: &[UnifiedStreamEvent]) -> serde_json::Value {
    events
        .iter()
        .find_map(|event| match event {
            UnifiedStreamEvent::TextDelta(text) => serde_json::from_str(text).ok(),
            _ => None,
        })
        .expect("fake inspection report")
}

#[tokio::test]
async fn fresh_session_prompt_carries_host_replay_reused_session_does_not() {
    let dir = workspace();
    let paths = Arc::new(Mutex::new(Vec::new()));
    let args = construction(
        dir.path(),
        Box::new(NoopAcp),
        Box::new(RecWrite { paths }),
        true,
    );
    let mut session =
        AcpClientSession::new_with_scope(args, FileScope::default()).with_extra(extra("inspect"));
    let mut first = turn("new question", true);
    first.replay_history = Some(ReplayPayload {
        entries: vec![
            (Role::User, "old q".into()),
            (Role::Assistant, "old a".into()),
        ],
    });
    let report = inspect_prompt(&drain_turn(&mut session, first).await);
    let texts: Vec<&str> = report["prompt"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["text"].as_str())
        .collect();
    assert!(
        texts.iter().any(|t| t.contains("old q")),
        "fresh session/new must restuff host replay: {texts:?}"
    );
    assert!(
        texts.iter().any(|t| t.contains("new question")),
        "{texts:?}"
    );

    let mut second = turn("follow up", true);
    second.replay_history = Some(ReplayPayload {
        entries: vec![
            (Role::User, "old q".into()),
            (Role::Assistant, "old a".into()),
        ],
    });
    let report = inspect_prompt(&drain_turn(&mut session, second).await);
    let texts: Vec<&str> = report["prompt"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["text"].as_str())
        .collect();
    assert!(
        texts.iter().all(|t| !t.contains("old q")),
        "reused ACP session must not restuff host replay: {texts:?}"
    );
    assert!(texts.iter().any(|t| t.contains("follow up")), "{texts:?}");
    Box::new(session).close().await;
}

fn turn(msg: &str, auto_approve: bool) -> Turn {
    Turn {
        user_message: msg.into(),
        memory_selections: vec![],
        graph_selections: vec![],
        file_refs: vec![],
        skill_selections: vec![],
        replay_history: None,
        effort: Some("high".into()),
        auto_approve,
        metadata: PlannerMetadata::default(),
    }
}

/// The same turn but with an explicit effort, so tests can drive `apply_effort`.
fn turn_with_effort(msg: &str, effort: &str) -> Turn {
    Turn {
        effort: Some(effort.into()),
        ..turn(msg, true)
    }
}

/// gaviero's effort vocabulary maps onto the values `dsh` actually advertises
/// (`off | low | high | max`) rather than being sent verbatim: live dsh rejects
/// an unadvertised select value with `unknown reasoning effort`, which is how
/// `medium`/`xhigh`/`ultra` used to be dropped silently.
#[tokio::test]
async fn effort_maps_onto_the_advertised_reasoning_select() {
    let dir = workspace();
    let mut args = construction(
        dir.path(),
        Box::new(NoopAcp),
        Box::new(RecWrite {
            paths: Arc::new(Mutex::new(Vec::new())),
        }),
        true,
    );
    args.options.effort = "off".into();
    let mut session =
        AcpClientSession::new_with_scope(args, FileScope::default()).with_extra(extra("inspect"));

    for (requested, expected) in [
        ("minimal", "low"),
        ("low", "low"),
        ("medium", "high"),
        ("high", "high"),
        ("xhigh", "high"),
        ("max", "max"),
        ("ultra", "max"),
    ] {
        let report =
            inspect_prompt(&drain_turn(&mut session, turn_with_effort("hi", requested)).await);
        assert_eq!(
            report["reasoning"]["configId"], "reasoning_effort",
            "requested {requested}: {report}"
        );
        assert_eq!(
            report["reasoning"]["value"], expected,
            "requested {requested}: {report}"
        );
    }
    Box::new(session).close().await;
}

/// Thinking mode is always on *and* the level is always set explicitly:
/// `off`/`auto` must never select DeepSeek's `off` reasoning value (which
/// disables the chain of thought), and must not leave the level to an implicit
/// provider default either — `set_config_option` is issued on every session.
#[tokio::test]
async fn off_effort_is_set_explicitly_and_never_disables_thinking() {
    let dir = workspace();
    let args = construction(
        dir.path(),
        Box::new(NoopAcp),
        Box::new(RecWrite {
            paths: Arc::new(Mutex::new(Vec::new())),
        }),
        true,
    );
    let mut session =
        AcpClientSession::new_with_scope(args, FileScope::default()).with_extra(extra("inspect"));

    for requested in ["off", "auto", ""] {
        let report =
            inspect_prompt(&drain_turn(&mut session, turn_with_effort("hi", requested)).await);
        assert_eq!(
            report["reasoning"]["configId"], "reasoning_effort",
            "{requested:?} must be set on the session, not left implicit: {report}"
        );
        let value = report["reasoning"]["value"]
            .as_str()
            .unwrap_or_else(|| panic!("{requested:?} must send a string level: {report}"));
        assert!(
            !value.is_empty() && !value.eq_ignore_ascii_case("off"),
            "{requested:?} must keep thinking on, got {value:?}: {report}"
        );
    }
    Box::new(session).close().await;
}

/// Agents that only expose the legacy boolean `thinking` option still get
/// thinking *enabled*, even when gaviero's effort is `off`.
#[tokio::test]
async fn legacy_thinking_option_is_always_enabled() {
    let dir = workspace();
    let args = construction(
        dir.path(),
        Box::new(NoopAcp),
        Box::new(RecWrite {
            paths: Arc::new(Mutex::new(Vec::new())),
        }),
        true,
    );
    let mut session = AcpClientSession::new_with_scope(args, FileScope::default())
        .with_extra(extra("thinking_only"));
    let report = inspect_prompt(&drain_turn(&mut session, turn_with_effort("hi", "off")).await);
    assert_eq!(report["reasoning"]["configId"], "thinking", "{report}");
    assert_eq!(report["reasoning"]["value"], true, "{report}");
    Box::new(session).close().await;
}

/// A dsh profile that defaults `reasoningEffort` to DeepSeek's `off` must not
/// hand gaviero a non-thinking session: gaviero's unset (`off`/`auto`) effort
/// selects a thinking level instead of inheriting the non-thinking default.
#[tokio::test]
async fn off_effort_does_not_inherit_a_non_thinking_default() {
    let dir = workspace();
    let args = construction(
        dir.path(),
        Box::new(NoopAcp),
        Box::new(RecWrite {
            paths: Arc::new(Mutex::new(Vec::new())),
        }),
        true,
    );
    let mut session = AcpClientSession::new_with_scope(args, FileScope::default())
        .with_extra(extra("reasoning_default_off"));

    for requested in ["off", "auto"] {
        let report =
            inspect_prompt(&drain_turn(&mut session, turn_with_effort("hi", requested)).await);
        assert_eq!(
            report["reasoning"]["configId"], "reasoning_effort",
            "{requested}: {report}"
        );
        assert_eq!(
            report["reasoning"]["value"], "high",
            "{requested} must pick a thinking level, not inherit `off`: {report}"
        );
    }

    // An explicit gaviero level still wins over the fallback.
    let report = inspect_prompt(&drain_turn(&mut session, turn_with_effort("hi", "max")).await);
    assert_eq!(report["reasoning"]["value"], "max", "{report}");
    Box::new(session).close().await;
}

/// `thinking: disabled` in the dsh deployment is not overridable over ACP: the
/// adapter advertises only `off` and rejects anything else. gaviero must send
/// nothing rather than a value live dsh would reject.
#[tokio::test]
async fn disabled_thinking_deployment_is_not_overridden() {
    let dir = workspace();
    let args = construction(
        dir.path(),
        Box::new(NoopAcp),
        Box::new(RecWrite {
            paths: Arc::new(Mutex::new(Vec::new())),
        }),
        true,
    );
    let mut session = AcpClientSession::new_with_scope(args, FileScope::default())
        .with_extra(extra("thinking_disabled"));

    for requested in ["off", "medium", "max"] {
        let report =
            inspect_prompt(&drain_turn(&mut session, turn_with_effort("hi", requested)).await);
        assert!(
            report["reasoning"].is_null(),
            "{requested} must not send an unadvertised effort: {report}"
        );
    }
    Box::new(session).close().await;
}

async fn drain(session: &mut AcpClientSession, auto_approve: bool) -> Vec<UnifiedStreamEvent> {
    let mut stream = session
        .send_turn(turn("hello", auto_approve))
        .await
        .expect("send_turn");
    let mut out = Vec::new();
    loop {
        match tokio::time::timeout(Duration::from_secs(15), stream.next()).await {
            Ok(Some(Ok(ev))) => {
                let done = matches!(ev, UnifiedStreamEvent::Done(_));
                out.push(ev);
                if done {
                    break;
                }
            }
            Ok(Some(Err(e))) => panic!("stream error: {e:#}"),
            Ok(None) => break,
            Err(_) => panic!("ACP fake-agent turn timed out; got {out:?}"),
        }
    }
    out
}

#[tokio::test]
async fn happy_turn_maps_chunks_tools_and_usage() {
    let dir = workspace();
    let rec = Arc::new(Mutex::new(Vec::new()));
    let args = construction(
        dir.path(),
        Box::new(NoopAcp),
        Box::new(RecWrite { paths: rec.clone() }),
        true,
    );
    let mut session = AcpClientSession::new_with_scope(
        args,
        FileScope {
            owned_paths: vec!["src/".into()],
            ..FileScope::default()
        },
    )
    .with_extra(extra("happy"));
    let events = drain(&mut session, true).await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, UnifiedStreamEvent::ThinkingDelta(t) if t.contains("thinking"))),
        "{events:?}"
    );
    assert!(
        events.iter().any(
            |e| matches!(e, UnifiedStreamEvent::TextDelta(t) if t.contains("hello from fake acp"))
        ),
        "{events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, UnifiedStreamEvent::ToolCallStart { .. })),
        "{events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, UnifiedStreamEvent::Usage(u) if u.input_tokens == 11)),
        "{events:?}"
    );
    assert!(
        matches!(
            events.last(),
            Some(UnifiedStreamEvent::Done(StopReason::EndTurn))
        ),
        "{events:?}"
    );
}

#[tokio::test]
async fn write_goes_through_write_gate() {
    let dir = workspace();
    let rec = Arc::new(Mutex::new(Vec::new()));
    let args = construction(
        dir.path(),
        Box::new(NoopAcp),
        Box::new(RecWrite { paths: rec.clone() }),
        true,
    );
    let mut session = AcpClientSession::new_with_scope(
        args,
        FileScope {
            owned_paths: vec!["src/".into()],
            ..FileScope::default()
        },
    )
    .with_extra(extra("write"));
    let _ = drain(&mut session, true).await;
    let paths = rec.lock().unwrap().clone();
    assert!(
        paths.iter().any(|p| p.ends_with("from_acp.rs")),
        "expected WriteProposal, got {paths:?}"
    );
    assert!(dir.path().join("src").join("from_acp.rs").is_file());
}

#[tokio::test]
async fn write_outside_scope_is_refused() {
    let dir = workspace();
    let rec = Arc::new(Mutex::new(Vec::new()));
    let args = construction(
        dir.path(),
        Box::new(NoopAcp),
        Box::new(RecWrite { paths: rec.clone() }),
        true,
    );
    let mut session = AcpClientSession::new_with_scope(
        args,
        FileScope {
            owned_paths: vec!["src/".into()],
            ..FileScope::default()
        },
    )
    .with_extra(extra("write_outside"));
    let _ = drain(&mut session, true).await;
    let paths = rec.lock().unwrap().clone();
    assert!(
        paths.is_empty(),
        "out-of-scope write must not become a proposal: {paths:?}"
    );
    assert!(!dir.path().join("secret").join("out.rs").exists());
}

#[tokio::test]
async fn permission_deny_still_completes_the_turn() {
    let dir = workspace();
    let args = construction(
        dir.path(),
        Box::new(DenyAcp),
        Box::new(RecWrite {
            paths: Arc::new(Mutex::new(Vec::new())),
        }),
        false,
    );
    let mut session = AcpClientSession::new_with_scope(args, FileScope::default())
        .with_extra(extra("permission"));
    let events = drain(&mut session, false).await;
    assert!(
        matches!(events.last(), Some(UnifiedStreamEvent::Done(_))),
        "{events:?}"
    );
}

#[tokio::test]
async fn die_mid_turn_emits_error_and_done() {
    let dir = workspace();
    let args = construction(
        dir.path(),
        Box::new(NoopAcp),
        Box::new(RecWrite {
            paths: Arc::new(Mutex::new(Vec::new())),
        }),
        true,
    );
    let mut session =
        AcpClientSession::new_with_scope(args, FileScope::default()).with_extra(extra("die_mid"));
    let events = drain(&mut session, true).await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, UnifiedStreamEvent::Error(_))),
        "{events:?}"
    );
    assert!(
        matches!(
            events.last(),
            Some(UnifiedStreamEvent::Done(StopReason::Error))
        ),
        "{events:?}"
    );
}

#[tokio::test]
async fn cancel_token_ends_the_turn() {
    let dir = workspace();
    let args = construction(
        dir.path(),
        Box::new(NoopAcp),
        Box::new(RecWrite {
            paths: Arc::new(Mutex::new(Vec::new())),
        }),
        true,
    );
    args.cancel_token.cancel();
    let mut session =
        AcpClientSession::new_with_scope(args, FileScope::default()).with_extra(extra("happy"));
    let events = drain(&mut session, true).await;
    assert!(
        matches!(
            events.last(),
            Some(UnifiedStreamEvent::Done(StopReason::Timeout))
        ),
        "{events:?}"
    );
}

#[tokio::test]
async fn direct_write_outside_fs_channel_emits_paths_modified() {
    let dir = workspace();
    let rec = Arc::new(Mutex::new(Vec::new()));
    let args = construction(
        dir.path(),
        Box::new(NoopAcp),
        Box::new(RecWrite { paths: rec.clone() }),
        true,
    );
    let mut session = AcpClientSession::new_with_scope(args, FileScope::default())
        .with_extra(extra("direct_write"));
    let events = drain(&mut session, true).await;
    // AutoAccept: the file stays as the agent left it, and the turn names it.
    // There is no proposal, as there is nothing to decide.
    let modified: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            UnifiedStreamEvent::PathsModified(p) => Some(p),
            _ => None,
        })
        .flatten()
        .collect();
    assert!(modified.iter().any(|p| p.ends_with("leaked.txt")), "{events:?}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("leaked.txt")).unwrap(),
        "bypassed fs channel\n"
    );
    assert!(rec.lock().unwrap().is_empty(), "{:?}", rec.lock().unwrap());
}

/// The complaint this pass exists for: `dsh` edits land on disk with nothing to
/// review. With a Deferred gate (what the TUI chat sets per conversation) each
/// direct write must come back as a proposal carrying a real diff, and the tree
/// must be left at its turn-start state until a human accepts.
#[tokio::test]
async fn direct_writes_become_deferred_proposals() {
    let dir = workspace();
    std::fs::write(dir.path().join("src").join("obsolete.rs"), "fn gone() {}\n").unwrap();
    commit_all(dir.path());
    let committed = std::fs::read_to_string(dir.path().join("Cargo.toml")).unwrap();

    let gate = deferred_gate();
    let args = construction_with_gate(dir.path(), Box::new(NoopAcp), gate.clone(), true);
    let mut session = AcpClientSession::new_with_scope(args, FileScope::default())
        .with_extra(extra("direct_write_multi"));
    let events = drain(&mut session, true).await;

    // The agent's bytes are off the tree: Deferred means "hold for review".
    assert_eq!(
        std::fs::read_to_string(dir.path().join("Cargo.toml")).unwrap(),
        committed
    );
    assert!(!dir.path().join("new_file.rs").exists());
    assert!(dir.path().join("src").join("obsolete.rs").is_file());

    let pending = gate.lock().await.pending_proposals().to_vec();
    let mut names: Vec<String> = pending
        .iter()
        .map(|p| {
            p.file_path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    assert_eq!(names, vec!["Cargo.toml", "new_file.rs", "obsolete.rs"]);

    let cargo = pending
        .iter()
        .find(|p| p.file_path.ends_with("Cargo.toml"))
        .expect("proposal for the modified file");
    assert_eq!(cargo.original_content, committed);
    assert!(cargo.proposed_content.contains("9.9.9"), "{cargo:?}");
    assert!(!cargo.structural_hunks.is_empty());

    let fresh = pending
        .iter()
        .find(|p| p.file_path.ends_with("new_file.rs"))
        .expect("proposal for the created file");
    assert_eq!(fresh.original_content, "");
    assert_eq!(fresh.proposed_content, "fn fresh() {}\n");

    let gone = pending
        .iter()
        .find(|p| p.file_path.ends_with("obsolete.rs"))
        .expect("proposal for the deleted file");
    assert!(gone.is_deletion);
    assert_eq!(gone.original_content, "fn gone() {}\n");

    // Nothing is reported as modified: the gate holds every path.
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, UnifiedStreamEvent::PathsModified(p) if !p.is_empty())),
        "{events:?}"
    );
}

/// A path that was already dirty at turn start has no reconstructible baseline
/// in git — the pre-turn capture is the only record of those bytes, and it must
/// be what the reviewer sees as the "before" side of the diff.
#[tokio::test]
async fn direct_write_is_restored_to_its_turn_start_dirty_content() {
    let dir = workspace();
    commit_all(dir.path());
    let dirty = "[package]\nname=\"t\"\nversion=\"0.0.0\"\n# uncommitted user line\n";
    std::fs::write(dir.path().join("Cargo.toml"), dirty).unwrap();

    let gate = deferred_gate();
    let args = construction_with_gate(dir.path(), Box::new(NoopAcp), gate.clone(), true);
    let mut session = AcpClientSession::new_with_scope(args, FileScope::default())
        .with_extra(extra("direct_write_multi"));
    let _ = drain(&mut session, true).await;

    // Restored to the uncommitted turn-start content, not to HEAD.
    assert_eq!(
        std::fs::read_to_string(dir.path().join("Cargo.toml")).unwrap(),
        dirty
    );
    let pending = gate.lock().await.pending_proposals().to_vec();
    let cargo = pending
        .iter()
        .find(|p| p.file_path.ends_with("Cargo.toml"))
        .expect("proposal for the already-dirty file");
    assert_eq!(cargo.original_content, dirty);
    assert!(cargo.proposed_content.contains("9.9.9"), "{cargo:?}");
}

/// What was changed before the turn is named only when the agent changed it
/// again, and gaviero's own state never is.
#[tokio::test]
async fn a_file_changed_before_the_turn_counts_only_when_the_agent_changed_it() {
    let dir = workspace();
    let write = |rel: &str, bytes: &[u8]| {
        std::fs::create_dir_all(dir.path().join(rel).parent().unwrap()).unwrap();
        std::fs::write(dir.path().join(rel), bytes).unwrap();
    };
    commit_all(dir.path());
    write("Cargo.toml", b"# the user's\n");
    write("other.txt", b"the user's\n");
    write("picture.png", b"\xff\xfe\0");
    write(".gaviero/history/turns.ndjson", b"{}\n");
    let args = construction(
        dir.path(),
        Box::new(NoopAcp),
        Box::new(RecWrite { paths: Arc::new(Mutex::new(Vec::new())) }),
        true,
    );
    let mut session = AcpClientSession::new_with_scope(args, FileScope::default())
        .with_extra(extra("direct_write_multi"));
    let _ = drain(&mut session, true).await;
    // The second turn finds every file of the first one changed already.
    write("Cargo.toml", b"# the user's again\n");
    write(".gaviero/history/turns.ndjson", b"{}\n{}\n");
    let events = drain(&mut session, true).await;
    let mut names: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            UnifiedStreamEvent::PathsModified(p) => Some(p),
            _ => None,
        })
        .flatten()
        .map(|p| p.file_name().unwrap().to_str().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["Cargo.toml"]);
}

#[tokio::test]
async fn dsh_backend_happy_turn_with_fake_agent() {
    let dir = workspace();
    let backend = create_backend(&BackendConfig::Dsh {
        model: "deepseek-v4-flash".into(),
    })
    .unwrap();
    let req = CompletionRequest {
        prompt: "hi".into(),
        system_prompt: None,
        workspace_root: dir.path().to_path_buf(),
        additional_roots: vec![],
        allowed_tools: vec![],
        file_attachments: vec![],
        conversation_history: vec![],
        file_refs: vec![],
        effort: Some("high".into()),
        extra: extra("happy"),
        max_tokens: None,
        auto_approve: true,
        suppress_hooks: true,
        file_scope: FileScope::default(),
        tool_policy: None,
        exposed_tools: None,
        write_gate: Some(WriteGateHandle(Arc::new(TokioMutex::new(
            WriteGatePipeline::new(
                WriteMode::AutoAccept,
                Box::new(RecWrite {
                    paths: Arc::new(Mutex::new(Vec::new())),
                }),
            ),
        )))),
        claims: None,
        mcp: None,
    };
    let mut stream = backend.stream_completion(req).await.unwrap();
    let mut events = Vec::new();
    loop {
        match tokio::time::timeout(Duration::from_secs(15), stream.next()).await {
            Ok(Some(Ok(ev))) => {
                let done = matches!(ev, UnifiedStreamEvent::Done(_));
                events.push(ev);
                if done {
                    break;
                }
            }
            Ok(Some(Err(e))) => panic!("{e:#}"),
            Ok(None) => break,
            Err(_) => panic!("backend fake turn timed out: {events:?}"),
        }
    }
    assert!(
        events.iter().any(
            |e| matches!(e, UnifiedStreamEvent::TextDelta(t) if t.contains("hello from fake acp"))
        ),
        "{events:?}"
    );
}

/// `$skill` invocations must reach a `dsh:` turn the same way they reach
/// Claude: the rendered `SKILL.md` body rides the ACP prompt as a
/// `<skill name="…">` block.
#[tokio::test]
async fn skill_selection_is_rendered_into_the_acp_prompt() {
    let dir = workspace();
    let args = construction(
        dir.path(),
        Box::new(NoopAcp),
        Box::new(RecWrite {
            paths: Arc::new(Mutex::new(Vec::new())),
        }),
        true,
    );
    let mut session =
        AcpClientSession::new_with_scope(args, FileScope::default()).with_extra(extra("inspect"));
    let mut t = turn("please migrate", true);
    t.skill_selections
        .push(gaviero_core::context_planner::SkillSelection {
            name: "migrate-component".into(),
            scope_level: 0,
            rendered_body: "SKILL-BODY-SENTINEL".into(),
            folder: None,
        });
    let events = drain_turn(&mut session, t).await;
    let report = inspect_prompt(&events);
    let prompt = report["prompt"].to_string();
    assert!(prompt.contains("SKILL-BODY-SENTINEL"), "{prompt}");
    Box::new(session).close().await;
}

#[tokio::test]
async fn missing_api_key_surfaces_on_first_turn() {
    if std::env::var_os("DEEPSEEK_API_KEY").is_some()
        || std::env::var_os("GAVIERO_DSH_COMMAND").is_some()
    {
        return;
    }
    let dir = workspace();
    let args = construction(
        dir.path(),
        Box::new(NoopAcp),
        Box::new(RecWrite {
            paths: Arc::new(Mutex::new(Vec::new())),
        }),
        true,
    );
    let mut session = AcpClientSession::new_with_scope(args, FileScope::default());
    match session.send_turn(turn("hi", true)).await {
        Ok(_) => panic!("expected missing DeepSeek API key to fail the first turn"),
        Err(e) => {
            let msg = format!("{e:#}");
            assert!(
                msg.contains("DEEPSEEK_API_KEY") || msg.contains("secrets.toml"),
                "{msg}"
            );
        }
    }
}

// ── agy: (Antigravity CLI over ACP) against the fake agent's agy scenarios ──

struct AgyObserver {
    started: Arc<Mutex<Vec<String>>>,
    asked: Arc<Mutex<Vec<String>>>,
}

impl AcpObserver for AgyObserver {
    fn on_stream_chunk(&self, _text: &str) {}
    fn on_tool_call_started(&self, _tool_name: &str) {}
    fn on_streaming_status(&self, _status: &str) {}
    fn on_message_complete(&self, _role: &str, _content: &str) {}
    fn on_proposal_deferred(&self, _path: &Path, _old: Option<&str>, _new: &str) {}
    fn on_acp_session_started(&self, session_id: &str) {
        self.started.lock().unwrap().push(session_id.to_string());
    }
    fn on_permission_request(
        &self,
        tool_name: &str,
        _description: &str,
        _input: &serde_json::Value,
        respond: tokio::sync::oneshot::Sender<PermissionDecision>,
    ) {
        self.asked.lock().unwrap().push(tool_name.to_string());
        let _ = respond.send(PermissionDecision::deny());
    }
}

fn agy_observer() -> (Arc<AgyObserver>, Arc<Mutex<Vec<String>>>, Arc<Mutex<Vec<String>>>) {
    let started = Arc::new(Mutex::new(Vec::new()));
    let asked = Arc::new(Mutex::new(Vec::new()));
    (
        Arc::new(AgyObserver {
            started: started.clone(),
            asked: asked.clone(),
        }),
        started,
        asked,
    )
}

/// `SessionConstruction` for an `agy:` model, mirroring
/// [`construction_with_gate`].
fn agy_construction(
    root: &Path,
    model: &str,
    write_gate: Arc<TokioMutex<WriteGatePipeline>>,
    options: AgentOptions,
) -> SessionConstruction {
    let profile = build_provider_profile(&ModelSpec::parse(model), &RuntimeConfig::default());
    SessionConstruction {
        write_gate,
        observer: Box::new(NoopAcp),
        model: model.into(),
        ollama_base_url: None,
        workspace_root: root.to_path_buf(),
        additional_roots: vec![],
        agent_id: "agy".into(),
        conv_id: None,
        options,
        profile,
        cancel_token: CancellationToken::new(),
        mcp_server: None,
    }
}

fn agy_session(
    root: &Path,
    model: &str,
    scenario: &str,
    options: AgentOptions,
    observer: Arc<dyn AcpObserver>,
) -> AcpClientSession {
    let gate = Arc::new(TokioMutex::new(WriteGatePipeline::new(
        WriteMode::AutoAccept,
        Box::new(RecWrite {
            paths: Arc::new(Mutex::new(Vec::new())),
        }),
    )));
    AcpClientSession::from_parts(
        agy_construction(root, model, gate, options),
        observer,
        FileScope::default(),
    )
    .with_extra(vec![
        ("agy_command".into(), fake_bin()),
        ("agy_args".into(), scenario.into()),
    ])
}

fn option_echo(events: &[UnifiedStreamEvent]) -> Option<String> {
    events.iter().find_map(|e| match e {
        UnifiedStreamEvent::TextDelta(t) => t.strip_prefix("OPTION:").map(str::to_string),
        _ => None,
    })
}

#[tokio::test]
async fn agy_new_session_sends_system_prompt_in_meta_and_sets_model_and_mode() {
    let dir = workspace();
    let (obs, _, _) = agy_observer();
    let mut session = agy_session(
        dir.path(),
        "agy:fake-low",
        "agy_inspect",
        AgentOptions::default(),
        obs,
    );
    let report = inspect_prompt(&drain(&mut session, true).await);
    let append = report["new"]["_meta"]["antigravity"]["systemPrompt"]["append"]
        .as_str()
        .expect("system prompt in _meta");
    assert!(!append.trim().is_empty(), "{report}");
    assert!(report["resume"].is_null(), "{report}");
    assert_eq!(report["model"]["modelId"], "fake-low", "{report}");
    assert_eq!(report["mode"]["modeId"], "accept-edits", "{report}");
    let blocks = report["prompt"].as_array().expect("prompt blocks");
    assert!(
        blocks.iter().all(|b| b["text"].as_str() != Some(append)),
        "the system prompt must not also ride the prompt: {report}"
    );
    assert_eq!(
        blocks.last().and_then(|b| b["text"].as_str()),
        Some("hello"),
        "{report}"
    );
}

/// `FilesWritten` paths in `events`, flattened.
fn files_written(events: &[UnifiedStreamEvent]) -> Vec<std::path::PathBuf> {
    events
        .iter()
        .filter_map(|e| match e {
            UnifiedStreamEvent::FilesWritten(w) => Some(w.iter().map(|f| f.path.clone())),
            _ => None,
        })
        .flatten()
        .collect()
}

#[tokio::test]
async fn agy_completed_edit_emits_files_written() {
    let dir = workspace();
    let (obs, _, _) = agy_observer();
    let mut session = agy_session(
        dir.path(),
        "agy:fake-low",
        "agy_inspect",
        AgentOptions::default(),
        obs,
    );
    let events = drain(&mut session, true).await;
    let written = files_written(&events);
    assert_eq!(written.len(), 1, "{events:?}");
    assert!(written[0].ends_with("hello.txt"), "{written:?}");
    assert!(written[0].is_absolute(), "{written:?}");
}

#[tokio::test]
async fn dsh_completed_write_emits_files_written() {
    let dir = workspace();
    let args = construction(
        dir.path(),
        Box::new(NoopAcp),
        Box::new(RecWrite {
            paths: Arc::new(Mutex::new(Vec::new())),
        }),
        true,
    );
    let mut session =
        AcpClientSession::new_with_scope(args, FileScope::default()).with_extra(extra("dsh_write"));
    let events = drain(&mut session, true).await;
    let written = files_written(&events);
    assert_eq!(written.len(), 1, "{events:?}");
    assert!(written[0].ends_with("note.txt"), "{written:?}");
    assert!(written[0].is_absolute(), "{written:?}");
}

#[tokio::test]
async fn agy_resume_uses_session_resume_and_skips_replay() {
    let dir = workspace();
    let (obs, _, _) = agy_observer();
    #[allow(deprecated)]
    let options = AgentOptions {
        resume_session_id: Some("sess_agy".into()),
        ..AgentOptions::default()
    };
    let mut session = agy_session(dir.path(), "agy:fake-low", "agy_inspect", options, obs);
    let mut t = turn("follow-up", true);
    t.replay_history = Some(ReplayPayload {
        entries: vec![
            (Role::User, "old q".into()),
            (Role::Assistant, "old a".into()),
        ],
    });
    let report = inspect_prompt(&drain_turn(&mut session, t).await);
    assert_eq!(report["resume"]["sessionId"], "sess_agy", "{report}");
    assert!(report["new"].is_null(), "resume must not open a new session: {report}");
    // Resumed sessions come back on agy's default model and mode.
    assert_eq!(report["model"]["modelId"], "fake-low", "{report}");
    assert_eq!(report["mode"]["modeId"], "accept-edits", "{report}");
    let texts: Vec<&str> = report["prompt"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["text"].as_str())
        .collect();
    assert!(
        !texts.iter().any(|t| t.contains("old q")),
        "agy keeps its own history; replay must be skipped: {texts:?}"
    );
    assert_eq!(
        session.continuity_handle(),
        Some(&gaviero_core::context_planner::ContinuityHandle::AcpSessionId(
            "sess_agy".into()
        ))
    );
}

#[tokio::test]
async fn agy_unknown_resume_falls_back_to_new_session() {
    let dir = workspace();
    let (obs, started, _) = agy_observer();
    #[allow(deprecated)]
    let options = AgentOptions {
        resume_session_id: Some("gone".into()),
        ..AgentOptions::default()
    };
    let mut session = agy_session(dir.path(), "agy:fake-low", "agy_inspect", options, obs);
    let report = inspect_prompt(&drain(&mut session, true).await);
    assert_eq!(report["resume"]["sessionId"], "gone", "{report}");
    assert!(report["new"].is_object(), "fallback must open a new session: {report}");
    // The new id is reported, so the TUI's resume-failure path can reset.
    assert_eq!(started.lock().unwrap().as_slice(), ["sess_agy"]);
}

#[tokio::test]
async fn agy_rejected_model_fails_the_turn() {
    let dir = workspace();
    let (obs, _, _) = agy_observer();
    let mut session = agy_session(
        dir.path(),
        "agy:not-offered",
        "agy_inspect",
        AgentOptions::default(),
        obs,
    );
    let err = match session.send_turn(turn("hi", true)).await {
        Ok(_) => panic!("a model agy does not offer must fail the turn"),
        Err(e) => format!("{e:#}"),
    };
    assert!(err.contains("not offered"), "{err}");
    assert!(err.contains("not-offered"), "{err}");
}

#[tokio::test]
async fn agy_prompt_usage_and_pending_tool_mapping() {
    let dir = workspace();
    let (obs, _, _) = agy_observer();
    let mut session = agy_session(
        dir.path(),
        "agy:fake-low",
        "agy_inspect",
        AgentOptions::default(),
        obs,
    );
    let events = drain(&mut session, true).await;
    assert!(
        events.iter().any(|e| matches!(
            e,
            UnifiedStreamEvent::Usage(u) if u.input_tokens == 11 && u.output_tokens == 7
        )),
        "{events:?}"
    );
    let ends = events
        .iter()
        .filter(|e| matches!(e, UnifiedStreamEvent::ToolCallEnd { id } if id == "t1"))
        .count();
    assert_eq!(ends, 1, "`pending` must not end the tool: {events:?}");
    assert!(
        matches!(events.last(), Some(UnifiedStreamEvent::Done(StopReason::EndTurn))),
        "{events:?}"
    );
}

#[tokio::test]
async fn agy_session_started_is_observed() {
    let dir = workspace();
    let (obs, started, _) = agy_observer();
    let mut session = agy_session(
        dir.path(),
        "agy:fake-high",
        "agy_inspect",
        AgentOptions::default(),
        obs,
    );
    let _ = drain(&mut session, true).await;
    assert_eq!(started.lock().unwrap().as_slice(), ["sess_agy"]);
    assert_eq!(
        session.continuity_mode(),
        gaviero_core::context_planner::ContinuityMode::NativeResume
    );
}

#[tokio::test]
async fn agy_run_command_follows_bash_policy() {
    let dir = workspace();
    let (obs, _, asked) = agy_observer();
    let approved = AgentOptions {
        available_tools: Some(vec!["Read".into(), "Bash".into()]),
        approved_tools: Some(vec!["Bash".into()]),
        ..AgentOptions::default()
    };
    let mut session = agy_session(dir.path(), "agy:fake-low", "agy_permission", approved, obs);
    let events = drain(&mut session, false).await;
    assert_eq!(option_echo(&events).as_deref(), Some("allow"), "{events:?}");
    assert!(asked.lock().unwrap().is_empty(), "approved Bash must not prompt");

    let dir = workspace();
    let (obs, _, asked) = agy_observer();
    let no_bash = AgentOptions {
        available_tools: Some(vec!["Read".into()]),
        approved_tools: Some(vec!["Bash".into()]),
        ..AgentOptions::default()
    };
    let mut session = agy_session(dir.path(), "agy:fake-low", "agy_permission", no_bash, obs);
    let events = drain(&mut session, false).await;
    assert_eq!(option_echo(&events).as_deref(), Some("deny"), "{events:?}");
    assert!(asked.lock().unwrap().is_empty(), "no Bash is a hard deny, not a prompt");
}

#[tokio::test]
async fn agy_gaviero_mcp_tool_is_auto_allowed() {
    let dir = workspace();
    let (obs, _, asked) = agy_observer();
    let mut session = agy_session(
        dir.path(),
        "agy:fake-low",
        "agy_mcp_permission",
        AgentOptions::default(),
        obs,
    );
    let events = drain(&mut session, false).await;
    assert_eq!(option_echo(&events).as_deref(), Some("allow"), "{events:?}");
    assert!(asked.lock().unwrap().is_empty(), "gaviero's own tools never prompt");
}

#[tokio::test]
async fn dsh_still_process_bound() {
    let dir = workspace();
    let args = construction(
        dir.path(),
        Box::new(NoopAcp),
        Box::new(RecWrite {
            paths: Arc::new(Mutex::new(Vec::new())),
        }),
        true,
    );
    let session = AcpClientSession::new_with_scope(args, FileScope::default());
    assert_eq!(
        session.continuity_mode(),
        gaviero_core::context_planner::ContinuityMode::ProcessBound
    );
}
