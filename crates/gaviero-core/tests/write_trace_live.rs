//! Live checks of write tracing with the installed agent CLIs: two Claude
//! turns that work in one folder at the same time must be told apart, and a
//! traced CLI must start like an untraced one. Re-run after every Claude Code
//! upgrade: a traced CLI gets no `io_uring` and must do without it.
//!
//! `cargo build -p gaviero-cli && cargo test -p gaviero-core --test write_trace_live -- --ignored --nocapture`
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gaviero_core::acp::session::AgentOptions;
use gaviero_core::agent_session::Turn;
use gaviero_core::agent_session::registry::{SessionConstruction, create_session};
use gaviero_core::context_planner::types::ModelSpec;
use gaviero_core::context_planner::{PlannerMetadata, RuntimeConfig, build_provider_profile};
use gaviero_core::observer::{AcpObserver, PermissionDecision, WriteGateObserver};
use gaviero_core::turn_capture::{
    CaptureScope, RevertOutcome, TurnCapture, TurnChangeSet, TurnHandle, TurnOutcome, revert_file,
};
use gaviero_core::types::WriteProposal;
use gaviero_core::write_claims::{
    ClaimHandle, ClaimJournal, ClaimWriter, FileWrite, TraceState, WriterKind,
};
use gaviero_core::write_gate::{WriteGatePipeline, WriteMode};
use gaviero_core::write_trace::TraceLine;
use tokio::sync::Mutex as TokioMutex;
use tokio_util::sync::CancellationToken;

/// The `gaviero-cli` of the same build.
fn helper() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    exe.ancestors()
        .map(|dir| dir.join("gaviero-cli"))
        .find(|path| path.is_file())
        .expect("no gaviero-cli in the target folder: run `cargo build -p gaviero-cli` first")
}

struct Rec {
    messages: Arc<Mutex<Vec<String>>>,
    writer: Arc<ClaimWriter>,
}

impl AcpObserver for Rec {
    fn on_stream_chunk(&self, _: &str) {}
    fn on_tool_call_started(&self, name: &str) {
        self.messages.lock().unwrap().push(format!("tool {name}"));
    }
    fn on_streaming_status(&self, _: &str) {}
    fn on_message_complete(&self, role: &str, content: &str) {
        self.messages.lock().unwrap().push(format!("{role}: {content}"));
    }
    fn on_proposal_deferred(&self, _: &Path, _: Option<&str>, _: &str) {}
    fn on_files_written(&self, writes: &[FileWrite]) {
        self.writer.record_all(writes);
    }
    fn on_permission_request(
        &self,
        _: &str,
        _: &str,
        _: &serde_json::Value,
        respond: tokio::sync::oneshot::Sender<PermissionDecision>,
    ) {
        self.messages.lock().unwrap().push("a permission request reached the user".into());
        let _ = respond.send(PermissionDecision::allow());
    }
}

struct NoWrites;
impl WriteGateObserver for NoWrites {
    fn on_proposal_created(&self, _: &WriteProposal) {}
    fn on_proposal_updated(&self, _: u64) {}
    fn on_proposal_finalized(&self, _: &str) {}
}

fn scope(ws: &Path) -> CaptureScope {
    CaptureScope {
        roots: vec![ws.to_path_buf()],
        ..CaptureScope::default()
    }
}

/// One traced chat turn of `claude:haiku`, as the TUI runs it. Its capture is
/// still open: [`end`] closes it.
async fn turn(
    cap: &TurnCapture,
    journal: &ClaimJournal,
    ws: &Path,
    id: &str,
    prompt: &str,
) -> (TurnHandle, Arc<ClaimWriter>) {
    let handle = cap.begin(id, Some(id), scope(ws)).unwrap();
    let label = format!("chat '{id}'");
    let writer = journal
        .register_for(id, WriterKind::ChatTurn, &label, vec![ws.to_path_buf()], Some(id))
        .unwrap();
    let (roots, entries) = handle.claim_baseline();
    writer.set_baseline(roots, entries);
    assert!(writer.start_tracing_from(&helper(), &scope(ws)));
    let messages = Arc::new(Mutex::new(Vec::new()));
    let model = "claude:haiku";
    let tools = Some(["Bash", "Write", "Edit", "Read"].map(str::to_string).to_vec());
    let mut session = create_session(SessionConstruction {
        write_gate: Arc::new(TokioMutex::new(WriteGatePipeline::new(
            WriteMode::AutoAccept,
            Box::new(NoWrites),
        ))),
        observer: Box::new(Rec {
            messages: messages.clone(),
            writer: writer.clone(),
        }),
        model: model.into(),
        ollama_base_url: None,
        workspace_root: ws.to_path_buf(),
        additional_roots: vec![],
        agent_id: id.into(),
        conv_id: None,
        options: AgentOptions {
            // As in a chat: with auto-approve nobody can answer Claude's
            // outside-read check, which stops `sed -i` even inside the
            // workspace. Here gaviero answers it.
            auto_approve: false,
            available_tools: tools.clone(),
            approved_tools: tools,
            suppress_hooks: true,
            host_capture: true,
            claims: Some(ClaimHandle {
                writer: writer.clone(),
                consume: false,
            }),
            ..AgentOptions::default()
        },
        profile: build_provider_profile(&ModelSpec::parse(model), &RuntimeConfig::default()),
        cancel_token: CancellationToken::new(),
        mcp_server: None,
    });
    let turn = Turn {
        user_message: prompt.into(),
        memory_selections: vec![],
        graph_selections: vec![],
        file_refs: vec![],
        skill_selections: vec![],
        replay_history: None,
        effort: None,
        auto_approve: false,
        metadata: PlannerMetadata::default(),
    };
    let _ = tokio::time::timeout(Duration::from_secs(240), session.send_turn(turn))
        .await
        .expect("the turn finished")
        .expect("send_turn");
    session.close().await;
    println!("{id}: {:#?}", messages.lock().unwrap());
    (handle.attribute(journal.clone(), writer.clone()), writer)
}

/// What the turn's review would show.
fn end(cap: &TurnCapture, turn: (TurnHandle, Arc<ClaimWriter>)) -> TurnChangeSet {
    let (handle, writer) = turn;
    assert_eq!(writer.trace_state(), TraceState::Complete, "{}", writer.id());
    let set = cap.end(handle, TurnOutcome::Completed).unwrap().set;
    println!("{}: {set:#?}", writer.id());
    set
}

/// The workspace files a writer's trace names.
fn touched(journal: &ClaimJournal, ws: &Path, id: &str) -> BTreeSet<String> {
    let root = format!("{}/", ws.display());
    let snapshot = journal.snapshot(0);
    let writer = snapshot.writers.iter().find(|w| w.info.id == id).unwrap();
    println!("{id} wrote: {:#?}", writer.trace);
    writer
        .trace
        .iter()
        .filter_map(|line| match line {
            TraceLine::Touch { key, .. } => Some(key.strip_prefix(&root).unwrap().to_string()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
#[ignore = "spawns the claude CLI and calls the API"]
async fn two_claude_turns_are_told_apart() {
    let tmp = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let top = std::fs::canonicalize(tmp.path()).unwrap();
    let (ws, journal) = (top.join("ws"), ClaimJournal::at(top.join("claims")));
    std::fs::create_dir_all(&ws).unwrap();
    let lines: String = (1..=10).map(|i| format!("line {i}\n")).collect();
    std::fs::write(ws.join("shared.txt"), lines).unwrap();
    let cap = TurnCapture::for_workspace(&ws);

    let (turn_a, turn_b) = tokio::join!(
        turn(
            &cap,
            &journal,
            &ws,
            "a",
            "Do exactly these two steps, nothing else. 1. Create the file a.txt with the text \
             `from a`, using the Write tool. 2. Run this shell command with the Bash tool: \
             sleep 3; sed -i 's/line 2/line 2 by A/' shared.txt",
        ),
        turn(
            &cap,
            &journal,
            &ws,
            "b",
            "Do exactly these two steps, nothing else. 1. Run this shell command with the Bash \
             tool: echo 'from b' > b.txt  2. Read shared.txt with the Read tool, then change \
             `line 9` to `line 9 by B` in it with the Edit tool. If the Edit tool reports that \
             the file was modified meanwhile, read it again and retry.",
        ),
    );
    let shared = || std::fs::read_to_string(ws.join("shared.txt")).unwrap();
    println!("shared.txt:\n{}", shared());
    assert!(shared().contains("line 2 by A") && shared().contains("line 9 by B"));

    let (a, b) = (touched(&journal, &ws, "a"), touched(&journal, &ws, "b"));
    assert!(a.contains("a.txt") && a.contains("shared.txt") && !a.contains("b.txt"), "{a:?}");
    assert!(b.contains("b.txt") && b.contains("shared.txt") && !b.contains("a.txt"), "{b:?}");

    // What each review shows.
    let (a, b) = (end(&cap, turn_a), end(&cap, turn_b));
    let file = |set: &TurnChangeSet, rel: &str| set.files.iter().find(|c| c.rel == rel).cloned();
    for (set, own, others, with) in
        [(&a, "a.txt", "b.txt", "chat 'b'"), (&b, "b.txt", "a.txt", "chat 'a'")]
    {
        assert!(file(set, own).is_some() && file(set, others).is_none());
        let left_out = set.left_out.iter().find(|l| l.rel == others).expect(others);
        assert_eq!(left_out.writer, with);
        let shared = file(set, "shared.txt").expect("shared.txt");
        assert_eq!(shared.shared_with, [with]);
        assert!(!shared.steps.is_empty());
    }

    // A reject in A's review leaves B's line alone.
    let change = file(&a, "shared.txt").unwrap();
    assert_eq!(revert_file(&cap, &change, false).unwrap(), RevertOutcome::Reverted);
    println!("shared.txt after the reject in A's review:\n{}", shared());
    assert!(shared().contains("line 2\n") && !shared().contains(" by A"));
    assert!(shared().contains("line 9 by B\n"));
}

/// No model is called.
#[tokio::test]
#[ignore = "spawns the installed agent CLIs"]
async fn installed_agents_start_under_the_tracer() {
    let tmp = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let top = std::fs::canonicalize(tmp.path()).unwrap();
    let (ws, journal) = (top.join("ws"), ClaimJournal::at(top.join("claims")));
    std::fs::create_dir_all(&ws).unwrap();
    let mut checked = 0;
    for cli in ["claude", "codex", "agent", "dsh", "agy"] {
        let version = || {
            let mut cmd = gaviero_core::util::spawn::agent_command(cli);
            cmd.arg("--version").current_dir(&ws).stdin(std::process::Stdio::null());
            cmd
        };
        let Ok(plain) = version().output().await else {
            println!("{cli}: not installed");
            continue;
        };
        let writer = journal
            .register(cli, WriterKind::ChatTurn, cli, vec![ws.clone()])
            .unwrap();
        assert!(writer.start_tracing_from(&helper(), &scope(&ws)));
        let mut cmd = version();
        writer.trace_command(&mut cmd);
        let traced = cmd.output().await.unwrap();
        println!(
            "{cli}: {} {:?}, {:?}",
            traced.status,
            String::from_utf8_lossy(&traced.stdout).trim(),
            writer.trace_state()
        );
        assert_eq!(traced.status, plain.status, "{cli}");
        assert_eq!(traced.stdout, plain.stdout, "{cli}");
        assert_eq!(writer.trace_state(), TraceState::Complete, "{cli}");
        checked += 1;
    }
    assert!(checked > 0, "no agent CLI is installed");
}
