//! Codex `app-server` session.
//!
//! [`CodexAppServerSession`] keeps a `codex app-server --listen stdio://`
//! subprocess alive for the lifetime of the session and translates its JSON-RPC
//! event stream into [`UnifiedStreamEvent`] values.
//!
//! File edits use Codex's native `fileChange` protocol. Gaviero runs the thread
//! in a read-only sandbox with `approvalPolicy=on-request`, snapshots every
//! proposed path when `item/started` arrives, then accepts the corresponding
//! `item/fileChange/requestApproval`. At turn completion it captures Codex's
//! final contents, restores the pre-turn state, and inserts ordinary Write Gate
//! proposals. This gives Codex the same review semantics as Claude without
//! forcing whole files through assistant text.
//!
//! Approvals are drift-checked against the last content Gaviero observed on
//! disk, not against the turn-start snapshot: Codex patches the same file
//! several times per turn, so its own approved writes must not be mistaken for
//! a concurrent foreign write. The snapshot original stays pinned as the base
//! every Write Gate proposal diffs against.
//!
//! Direct, workspace-scoped `cargo fmt` and `cargo test` commands are approved
//! through Codex's command-execution approval protocol. Before approving
//! `cargo fmt`, Gaviero snapshots every Rust source under the configured roots,
//! so formatter changes are included in the same transactional review.
//!
//! Standard `codex:` chat sessions remain `StatelessReplay`: the TUI creates a
//! fresh session per turn and the planner supplies replay history. The explicit
//! `codex-app-server:` profile remains `ProcessBound`.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use anyhow::{Context, Result};
use base64::Engine as _;
use futures::Stream;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, BufWriter, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::{Mutex, mpsc};
use tokio_stream::wrappers::ReceiverStream;

use crate::acp::client::{propose_delete, propose_write};
use crate::agent_guard::write_rail::{self, WriteRail};
use crate::context_planner::{ContinuityHandle, ContinuityMode};
use crate::observer::AcpObserver;
use crate::swarm::backend::shared::{
    build_enriched_prompt, default_editor_system_prompt, render_graph_block, render_memory_block,
    render_skill_block,
};
use crate::swarm::backend::{
    Capabilities, RetrievalToolset, StopReason, TokenUsage, UnifiedStreamEvent,
};
use crate::write_gate::WriteGatePipeline;

use super::background::{PendingBg, finish_all_pending, finish_pending_bg, register_pending_bg};
use super::registry::SessionConstruction;
use super::replay_compaction::compact_turn_replay;
use super::tool_surface::{AgentToolSurface, CommandDecision};
use super::{AgentSession, Turn};
use crate::context_planner::compaction::CompactionPolicy;

static NEXT_RPC_ID: AtomicU64 = AtomicU64::new(1);

fn next_id() -> u64 {
    NEXT_RPC_ID.fetch_add(1, Ordering::Relaxed)
}

fn codex_native_edit_capabilities() -> Capabilities {
    Capabilities {
        tool_use: true,
        streaming: true,
        vision: false,
        extended_thinking: false,
        max_context_tokens: 200_000,
        supports_system_prompt: true,
        supports_file_blocks: false,
        retrieval: RetrievalToolset {
            graph_and_memory: true,
            symbols: false,
            exposed: vec![],
        },
    }
}

fn codex_native_edit_developer_instructions(
    cwd: &Path,
    additional_roots: &[PathBuf],
    session_read_folders: &[PathBuf],
) -> String {
    codex_instructions_with_tools(cwd, additional_roots, session_read_folders, None)
}

fn codex_instructions_with_tools(
    cwd: &Path,
    additional_roots: &[PathBuf],
    session_read_folders: &[PathBuf],
    exposed: Option<&[String]>,
) -> String {
    let mut instructions =
        default_editor_system_prompt(&codex_native_edit_capabilities().with_exposed_tools(exposed));
    instructions.push_str(
        "\n\nFor Codex, `apply_patch` is the native file-edit tool. Use it for all \
         source-file additions, updates, moves, and deletions. Do not write files \
         through shell redirection or helper scripts. Gaviero snapshots each native \
         file change, restores the original after the turn, and sends the intended \
         result to its review queue. Do not print complete files in assistant text.\n\n\
         Shell command permissions are controlled by Gaviero's resolved settings. \
         In workspace mode, the authoritative configuration is `.gaviero/settings.json` \
         beside the `.gaviero-workspace` file, not a member folder's settings or \
         provider-specific permission files. Its command policy takes precedence \
         over generic Gaviero command guidance and earlier command-policy text. \
         Commands allowed by that policy, including non-Cargo tools, may be run. \
         Submit commands through the command tool; Gaviero evaluates the resolved \
         allowlist, denylist, and tool availability and requests approval when needed. \
         A read-only sandbox does not itself mean that command approval is unavailable. \
         Prefer the narrowest verification scope that validates the change.\n",
    );

    if !additional_roots.is_empty() {
        push_workspace_folders(&mut instructions, cwd, additional_roots);
    }
    // GAVIERO.md replaces AGENTS.md (switched off in `codex_app_server_args`).
    crate::instructions::append_to_system_prompt_with_grants(
        instructions,
        cwd,
        additional_roots,
        session_read_folders,
    )
}

fn push_workspace_folders(instructions: &mut String, cwd: &Path, additional_roots: &[PathBuf]) {
    instructions.push_str("\nWorkspace folders (workspace-mode):\n");
    instructions.push_str(&format!("  primary: {}\n", cwd.to_string_lossy()));
    for root in additional_roots {
        if root.as_os_str().is_empty() || root == cwd {
            continue;
        }
        instructions.push_str(&format!("  sibling: {}\n", root.to_string_lossy()));
    }
    instructions.push_str(
        "Read from any folder above. Native edits inside those folders are captured \
         transactionally and routed through the same review queue.\n",
    );
}

fn thread_start_params(
    model: &str,
    cwd: &Path,
    additional_roots: &[PathBuf],
    session_read_folders: &[PathBuf],
    allow_network: bool,
) -> serde_json::Value {
    serde_json::json!({
        "model": model,
        "cwd": cwd.to_string_lossy(),
        "approvalPolicy": "on-request",
        // The read-only sandbox, network and the deny-read profile from
        // `.gaviero/settings.json` all come from this config: Codex rejects
        // a `default_permissions` profile combined with `sandbox` modes.
        "config": crate::agent_guard::codex::codex_thread_config(
            cwd,
            additional_roots,
            session_read_folders,
            allow_network,
        ),
        "developerInstructions": codex_native_edit_developer_instructions(
            cwd,
            additional_roots,
            session_read_folders,
        ),
    })
}

fn thread_resume_params(
    thread_id: &str,
    cwd: &Path,
    additional_roots: &[PathBuf],
    session_read_folders: &[PathBuf],
    allow_network: bool,
) -> serde_json::Value {
    serde_json::json!({
        "threadId": thread_id,
        "cwd": cwd.to_string_lossy(),
        "approvalPolicy": "on-request",
        "config": crate::agent_guard::codex::codex_thread_config(
            cwd,
            additional_roots,
            session_read_folders,
            allow_network,
        ),
        "developerInstructions": codex_native_edit_developer_instructions(
            cwd,
            additional_roots,
            session_read_folders,
        ),
    })
}

/// No `sandboxPolicy`: a turn-level policy could override the thread's
/// deny-read profile, and network access is carried by that profile.
fn turn_start_params(thread_id: &str, user_message: &str) -> serde_json::Value {
    serde_json::json!({
        "threadId": thread_id,
        "input": [{ "type": "text", "text": user_message }],
        "approvalPolicy": "on-request",
    })
}

/// `initialize` params. Codex's `ClientInfo` requires both `name` and
/// `version`; omitting `version` fails the request with
/// `-32600 Invalid request: missing field \`version\``.
fn client_info_params() -> serde_json::Value {
    serde_json::json!({
        "clientInfo": {
            "name": "gaviero",
            "title": "Gaviero",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "capabilities": {
            "experimentalApi": true,
        },
    })
}

fn rpc_request(method: &str, id: u64, params: serde_json::Value) -> String {
    format!(
        "{}\n",
        serde_json::json!({"method": method, "id": id, "params": params})
    )
}

fn rpc_notification(method: &str, params: serde_json::Value) -> String {
    format!(
        "{}\n",
        serde_json::json!({"method": method, "params": params})
    )
}

fn rpc_response(id: &serde_json::Value, result: serde_json::Value) -> String {
    format!("{}\n", serde_json::json!({"id": id, "result": result}))
}

type EventSender = mpsc::Sender<Result<UnifiedStreamEvent>>;
type SharedStdin = Arc<Mutex<BufWriter<ChildStdin>>>;
type WeakStdin = Weak<Mutex<BufWriter<ChildStdin>>>;
type SharedActiveTurn = Arc<Mutex<Option<ActiveTurn>>>;

#[derive(Default)]
struct TurnSnapshot {
    originals: HashMap<PathBuf, Option<String>>,
}

impl TurnSnapshot {
    async fn capture_before_write(&mut self, path: &Path) -> Result<()> {
        if self.originals.contains_key(path) {
            return Ok(());
        }
        let content = read_optional_text(path)
            .await
            .with_context(|| format!("snapshot read of {}", path.display()))?;
        self.originals.insert(path.to_path_buf(), content);
        Ok(())
    }

    fn original(&self, path: &Path) -> Option<&Option<String>> {
        self.originals.get(path)
    }

    fn edits(&self) -> Vec<(PathBuf, Option<String>)> {
        self.originals
            .iter()
            .map(|(path, content)| (path.clone(), content.clone()))
            .collect()
    }

    async fn revert_path(&self, path: &Path) -> Result<()> {
        let Some(original) = self.originals.get(path) else {
            return Ok(());
        };
        match original {
            Some(content) => {
                if let Some(parent) = path.parent() {
                    tokio::fs::create_dir_all(parent)
                        .await
                        .with_context(|| format!("creating {}", parent.display()))?;
                }
                tokio::fs::write(path, content)
                    .await
                    .with_context(|| format!("restoring {}", path.display()))?;
            }
            None => match tokio::fs::remove_file(path).await {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(e).with_context(|| format!("removing {}", path.display()));
                }
            },
        }
        Ok(())
    }
}

struct ActiveTurn {
    tx: EventSender,
    snapshot: TurnSnapshot,
    seen_file_items: HashSet<String>,
    declined_file_items: HashSet<String>,
    item_paths: HashMap<String, Vec<PathBuf>>,
    /// Content Gaviero last observed on disk per path, used as the drift
    /// baseline when approving a file change. `snapshot.original` stays pinned
    /// to the turn-start content because that is the base every Write Gate
    /// proposal diffs against; Codex edits the same file several times per
    /// turn, so its own approved writes must not read as foreign drift.
    expected_on_disk: HashMap<PathBuf, Option<String>>,
    /// Paths with at least one approved file change this turn.
    approved_paths: HashSet<PathBuf>,
    pending_bg: Vec<PendingBg>,
}

impl ActiveTurn {
    fn new(tx: EventSender) -> Self {
        Self {
            tx,
            snapshot: TurnSnapshot::default(),
            seen_file_items: HashSet::new(),
            declined_file_items: HashSet::new(),
            item_paths: HashMap::new(),
            expected_on_disk: HashMap::new(),
            approved_paths: HashSet::new(),
            pending_bg: Vec::new(),
        }
    }
}

#[derive(Clone)]
struct ReviewContext {
    write_gate: Arc<Mutex<WriteGatePipeline>>,
    observer: Arc<dyn AcpObserver>,
    primary_root: PathBuf,
    allowed_roots: Vec<PathBuf>,
    agent_id: String,
    conv_id: Option<String>,
    tool_surface: AgentToolSurface,
    /// Where a command the sandbox is lifted for may write; `None` without a
    /// scratch folder.
    writes: Option<WriteRail>,
    /// `AgentOptions::host_capture`: approved edits stay on disk and the host
    /// reviews the turn's changes; the snapshot only serves the approval
    /// drift check, never a revert → re-propose.
    host_capture: bool,
}

impl ReviewContext {
    fn root_for_path(&self, path: &Path) -> Option<&PathBuf> {
        self.allowed_roots
            .iter()
            .filter(|root| path.starts_with(root))
            .max_by_key(|root| root.components().count())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CargoVerificationKind {
    Build,
    Check,
    Format,
    Test,
}

#[derive(Debug, Eq, PartialEq)]
struct CargoVerificationRequest {
    kind: CargoVerificationKind,
    cwd: PathBuf,
}

struct AppServerInner {
    child: Child,
    stdin: SharedStdin,
    thread_id: String,
    active_turn: SharedActiveTurn,
    reader_task: tokio::task::JoinHandle<()>,
}

pub struct CodexAppServerSession {
    model: String,
    exposed_tools: Option<Vec<String>>,
    workspace_root: PathBuf,
    additional_roots: Vec<PathBuf>,
    /// `AgentOptions::session_read_folders`: the conversation's `/add-dir`
    /// grants, sent as `"read"` entries in the thread config.
    session_read_folders: Vec<PathBuf>,
    continuity_mode: ContinuityMode,
    /// `ProviderProfile::max_context_tokens`, for the replay bound.
    max_context_tokens: Option<usize>,
    inner: Option<AppServerInner>,
    handle: Option<ContinuityHandle>,
    review: ReviewContext,
    /// `AgentOptions::claims`: the turn's writer, which traces the process.
    claims: Option<crate::write_claims::ClaimHandle>,
}

fn codex_app_server_args(workspace_root: &Path, additional_roots: &[PathBuf]) -> Vec<String> {
    let mut args = Vec::new();
    let codex_config = workspace_root.join(".codex/config.toml");
    for pair in crate::mcp::codex_mcp_overrides_from_config_file(&codex_config) {
        args.push("--config".to_string());
        args.push(pair);
    }
    // Only settings.json servers: user-level servers and ChatGPT apps stay off.
    for pair in crate::mcp::codex_unmanaged_mcp_overrides(&codex_config) {
        args.push("--config".to_string());
        args.push(pair);
    }
    // GAVIERO.md in scope: no AGENTS.md discovery; `developerInstructions`
    // carries GAVIERO.md instead.
    if crate::instructions::is_active(workspace_root, additional_roots) {
        args.push("--config".to_string());
        args.push(crate::instructions::CODEX_DISABLE_PROJECT_DOCS.to_string());
    }
    crate::mcp::push_codex_multi_agent_override(
        &mut args,
        &crate::mcp::ReachPolicy::for_workspace(workspace_root),
    );
    args.push("app-server".to_string());
    args.push("--listen".to_string());
    args.push("stdio://".to_string());
    args
}

impl CodexAppServerSession {
    pub(super) fn new(args: SessionConstruction, observer: Arc<dyn AcpObserver>) -> Self {
        let model = args
            .model
            .strip_prefix("codex-app-server:")
            .or_else(|| args.model.strip_prefix("codex:"))
            .unwrap_or(&args.model)
            .to_string();
        let continuity_mode = args.profile.continuity_mode;
        let max_context_tokens = args.profile.max_context_tokens;

        #[allow(deprecated)]
        let handle = if continuity_mode == ContinuityMode::ProcessBound {
            args.options
                .resume_session_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .map(|id| ContinuityHandle::CodexThreadId(id.to_string()))
        } else {
            None
        };

        let primary_root = normalize_lexically(&args.workspace_root)
            .unwrap_or_else(|| args.workspace_root.clone());
        let mut allowed_roots = vec![primary_root.clone()];
        // Workspace siblings plus `agent.permissions.scratchFolders`: file
        // changes are accepted in both.
        let writes = WriteRail::resolve(
            &args.workspace_root,
            &args.additional_roots,
            !args.options.auto_approve,
        );
        let scratch = writes.as_ref().map(WriteRail::scratch).unwrap_or_default();
        for root in args.additional_roots.iter().chain(scratch) {
            let Some(root) = normalize_lexically(root) else {
                continue;
            };
            if !allowed_roots.contains(&root) {
                allowed_roots.push(root);
            }
        }

        let tool_surface =
            AgentToolSurface::from_agent_options(&args.options, &args.workspace_root);

        let review = ReviewContext {
            write_gate: args.write_gate,
            observer,
            primary_root,
            allowed_roots,
            agent_id: args.agent_id,
            conv_id: args.conv_id,
            tool_surface,
            writes,
            host_capture: args.options.host_capture,
        };

        Self {
            model,
            exposed_tools: args.options.exposed_tools,
            workspace_root: args.workspace_root,
            additional_roots: args.additional_roots,
            session_read_folders: args.options.session_read_folders,
            continuity_mode,
            max_context_tokens,
            inner: None,
            handle,
            review,
            claims: args.options.claims,
        }
    }

    async fn ensure_running(&mut self) -> Result<()> {
        if self.inner.is_some() {
            return Ok(());
        }

        let mut cmd = crate::util::spawn::agent_command("codex");
        for arg in codex_app_server_args(&self.workspace_root, &self.additional_roots) {
            cmd.arg(arg);
        }
        cmd.current_dir(&self.workspace_root).env("NO_COLOR", "1");
        cmd.envs(self.review.writes.iter().flat_map(WriteRail::temp_env));
        crate::mcp::apply_codex_http_token(&mut cmd, &self.workspace_root);
        cmd.stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);

        if let Some(c) = &self.claims {
            c.writer.trace_command(&mut cmd);
        }
        let mut child = cmd.spawn().map_err(|e| {
            anyhow::anyhow!(
                "spawning codex app-server: {e}\n\
                 Ensure a current `codex` CLI is installed and authenticated."
            )
        })?;

        let stdout = child
            .stdout
            .take()
            .context("codex app-server stdout unavailable")?;
        let stdin = child
            .stdin
            .take()
            .context("codex app-server stdin unavailable")?;
        let mut stdin = BufWriter::new(stdin);
        let mut lines = BufReader::new(stdout).lines();

        let allow_network = crate::mcp::codex_synth_has_remote_mcp(&self.workspace_root);
        let thread_id = tokio::time::timeout(
            HANDSHAKE_TIMEOUT,
            handshake(
                &mut stdin,
                &mut lines,
                &self.model,
                &self.workspace_root,
                &self.additional_roots,
                &self.session_read_folders,
                &self.handle,
                allow_network,
                self.exposed_tools.as_deref(),
            ),
        )
        .await
        .context("codex app-server: handshake timed out")??;

        tracing::debug!(thread_id, "codex app-server: ready");
        if self.continuity_mode == ContinuityMode::ProcessBound {
            self.handle = Some(ContinuityHandle::CodexThreadId(thread_id.clone()));
        }

        let stdin = Arc::new(Mutex::new(stdin));
        let stdin_bg = Arc::downgrade(&stdin);
        let active_turn: SharedActiveTurn = Arc::new(Mutex::new(None));
        let active_turn_bg = active_turn.clone();
        let review = self.review.clone();
        let parent_thread = thread_id.clone();

        let reader_task = tokio::spawn(async move {
            let mut terminal_error: Option<String> = None;
            while let Ok(Some(line)) = lines.next_line().await {
                if line.trim().is_empty() {
                    continue;
                }
                if let Err(e) = route_app_server_line(
                    &line,
                    &parent_thread,
                    &stdin_bg,
                    &active_turn_bg,
                    &review,
                )
                .await
                {
                    terminal_error = Some(format!("{e:#}"));
                    break;
                }
            }

            if let Some(active) = active_turn_bg.lock().await.take() {
                let mut message = terminal_error
                    .unwrap_or_else(|| "codex app-server stdout closed unexpectedly".to_string());
                if let Err(e) = finalize_native_edits(&review, active.snapshot).await {
                    message.push_str(&format!("\ncleanup failed: {e:#}"));
                }
                let _ = active.tx.send(Ok(UnifiedStreamEvent::Error(message))).await;
                let _ = active
                    .tx
                    .send(Ok(UnifiedStreamEvent::Done(StopReason::Error)))
                    .await;
            }

            tracing::debug!("codex app-server: stdout closed");
        });

        self.inner = Some(AppServerInner {
            child,
            stdin,
            thread_id,
            active_turn,
            reader_task,
        });
        Ok(())
    }

    async fn tear_down(&mut self) {
        if let Some(mut inner) = self.inner.take() {
            drop(inner.stdin);
            let _ = inner.child.wait().await;
            let _ = inner.reader_task.await;
            tracing::debug!("codex app-server: subprocess reaped");
        }
    }
}

#[async_trait::async_trait]
impl AgentSession for CodexAppServerSession {
    async fn send_turn(
        &mut self,
        turn: Turn,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<UnifiedStreamEvent>> + Send>>> {
        if let Err(e) = self.ensure_running().await {
            let msg = format!("codex app-server: spawn failed: {e:#}");
            tracing::warn!("{msg}");
            return Ok(error_then_done(msg));
        }

        // Chat replays the transcript into every Codex turn; bound it like
        // the other replaying sessions.
        let mut turn = turn;
        compact_turn_replay(
            &mut turn,
            &CompactionPolicy::default(),
            self.max_context_tokens,
            "codex",
        );
        let rendered_message = render_turn_prompt(turn);
        let inner = self.inner.as_mut().expect("ensure_running set inner");
        let thread_id = inner.thread_id.clone();

        let (tx, rx) = mpsc::channel::<Result<UnifiedStreamEvent>>(64);
        {
            let mut active = inner.active_turn.lock().await;
            if active.is_some() {
                return Ok(error_then_done(
                    "codex app-server already has an active turn".to_string(),
                ));
            }
            *active = Some(ActiveTurn::new(tx));
        }

        let request = rpc_request(
            "turn/start",
            next_id(),
            turn_start_params(&thread_id, &rendered_message),
        );

        let write_result = {
            let mut stdin = inner.stdin.lock().await;
            write_msg(&mut stdin, &request).await
        };
        if let Err(e) = write_result {
            tracing::warn!("codex app-server: stdin write failed: {e}");
            inner.active_turn.lock().await.take();
            self.tear_down().await;
            return Ok(error_then_done(format!("codex app-server crashed: {e:#}")));
        }

        Ok(Box::pin(ReceiverStream::new(rx)))
    }

    fn continuity_mode(&self) -> ContinuityMode {
        self.continuity_mode
    }

    fn continuity_handle(&self) -> Option<&ContinuityHandle> {
        if self.continuity_mode == ContinuityMode::ProcessBound {
            self.handle.as_ref()
        } else {
            None
        }
    }

    async fn close(mut self: Box<Self>) {
        self.tear_down().await;
    }
}

fn render_turn_prompt(turn: Turn) -> String {
    let Turn {
        user_message,
        memory_selections,
        graph_selections,
        file_refs,
        skill_selections,
        replay_history,
        ..
    } = turn;

    let mut prompt_parts = vec![user_message];
    if let Some(block) = render_graph_block(&graph_selections) {
        prompt_parts.push(block);
    }
    if let Some(block) = render_memory_block(&memory_selections) {
        prompt_parts.push(block);
    }
    if let Some(block) = render_skill_block(&skill_selections) {
        prompt_parts.push(block);
    }

    let history = replay_history
        .map(|payload| {
            payload
                .entries
                .into_iter()
                .map(|(role, content)| {
                    let role = match role {
                        crate::context_planner::ledger::Role::User => "user",
                        crate::context_planner::ledger::Role::Assistant => "assistant",
                        crate::context_planner::ledger::Role::System => "system",
                    };
                    (role.to_string(), content)
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let text_refs = file_refs
        .into_iter()
        .filter_map(|attachment| {
            attachment
                .content
                .map(|content| (attachment.path.to_string_lossy().into_owned(), content))
        })
        .collect::<Vec<_>>();

    build_enriched_prompt(&prompt_parts.join("\n\n"), &history, &text_refs)
}

#[allow(clippy::too_many_arguments)]
async fn handshake(
    stdin: &mut BufWriter<ChildStdin>,
    lines: &mut Lines<BufReader<ChildStdout>>,
    model: &str,
    cwd: &Path,
    additional_roots: &[PathBuf],
    session_read_folders: &[PathBuf],
    existing_handle: &Option<ContinuityHandle>,
    allow_network: bool,
    exposed_tools: Option<&[String]>,
) -> Result<String> {
    let init_id = next_id();
    write_msg(
        stdin,
        &rpc_request("initialize", init_id, client_info_params()),
    )
    .await?;
    read_until_response(lines, init_id).await?;

    write_msg(
        stdin,
        &rpc_notification("initialized", serde_json::json!({})),
    )
    .await?;

    let (method, mut params) = match existing_handle {
        Some(ContinuityHandle::CodexThreadId(id)) => (
            "thread/resume",
            thread_resume_params(
                id,
                cwd,
                additional_roots,
                session_read_folders,
                allow_network,
            ),
        ),
        _ => (
            "thread/start",
            thread_start_params(
                model,
                cwd,
                additional_roots,
                session_read_folders,
                allow_network,
            ),
        ),
    };

    params["developerInstructions"] = serde_json::json!(codex_instructions_with_tools(
        cwd,
        additional_roots,
        session_read_folders,
        exposed_tools
    ));
    let request_id = next_id();
    write_msg(stdin, &rpc_request(method, request_id, params)).await?;
    read_thread_id(lines, request_id)
        .await
        .with_context(|| format!("codex app-server: {method} failed"))
}

/// Handshake deadline. Codex holds `thread/start` until every
/// `required = true` MCP server is ready, up to its `startup_timeout_sec`
/// (60 s in the synthesized config), so the deadline must outlast that or a
/// slow-but-healthy server reads as a hung app-server.
const HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(75);

/// Message of a JSON-RPC error object, falling back to the raw object.
fn rpc_error_message(error: &serde_json::Value) -> String {
    error
        .get("message")
        .and_then(|message| message.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| error.to_string())
}

async fn read_until_response<R: tokio::io::AsyncBufRead + Unpin>(
    lines: &mut Lines<R>,
    expected_id: u64,
) -> Result<()> {
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if value.get("id").and_then(|id| id.as_u64()) == Some(expected_id) {
            if let Some(error) = value.get("error") {
                anyhow::bail!("codex app-server RPC error: {}", rpc_error_message(error));
            }
            return Ok(());
        }
    }
    anyhow::bail!("codex app-server: stdout closed before receiving response id={expected_id}")
}

async fn read_thread_id<R: tokio::io::AsyncBufRead + Unpin>(
    lines: &mut Lines<R>,
    request_id: u64,
) -> Result<String> {
    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        // An error reply (e.g. a `required` MCP server failed to start) is
        // final: no `thread/started` follows it.
        if value.get("id").and_then(|id| id.as_u64()) == Some(request_id)
            && let Some(error) = value.get("error")
        {
            let message = rpc_error_message(error);
            // Fail closed, but say why: the deny-read profile needs a
            // sandbox that can enforce it (MXC on Windows).
            if message.contains("deny-read") || message.contains("mxc") || message.contains("MXC") {
                anyhow::bail!(
                    "{message}\n\ngaviero: Codex could not enforce the read protection from \
                     .gaviero/settings.json (needs the MXC sandbox on Windows). The session \
                     was not started."
                );
            }
            anyhow::bail!("{message}");
        }
        if value.get("method").and_then(|method| method.as_str()) == Some("thread/started") {
            return Ok(value
                .pointer("/params/thread/id")
                .and_then(|id| id.as_str())
                .unwrap_or("unknown")
                .to_string());
        }
        if let Some(thread_id) = value
            .pointer("/result/thread/id")
            .and_then(|id| id.as_str())
        {
            return Ok(thread_id.to_string());
        }
    }
    anyhow::bail!("codex app-server: stdout closed before thread/started")
}

/// True for a notification that belongs to another thread than the one this
/// session drives — a sub-agent's (Codex 0.153.4 runs each spawned agent on
/// its own thread over the same connection). Server requests (approvals)
/// carry an `id` and are never foreign: a sub-agent's approval still needs
/// an answer.
fn is_child_thread_notification(value: &serde_json::Value, parent_thread: &str) -> bool {
    if value.get("id").is_some() || parent_thread.is_empty() || parent_thread == "unknown" {
        return false;
    }
    value
        .pointer("/params/threadId")
        .and_then(|thread| thread.as_str())
        .is_some_and(|thread| thread != parent_thread)
}

async fn route_app_server_line(
    line: &str,
    parent_thread: &str,
    stdin: &WeakStdin,
    active_turn: &SharedActiveTurn,
    review: &ReviewContext,
) -> Result<()> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
        let (events, _) = parse_rpc_event(line);
        send_to_active(active_turn, events).await;
        return Ok(());
    };

    let method = value
        .get("method")
        .and_then(|method| method.as_str())
        .unwrap_or_default();

    // A sub-agent's own turn must neither end the parent's turn (its
    // `turn/completed`) nor stream into the parent's answer (its deltas,
    // token usage). Only the file-change bookkeeping its approvals rely on
    // runs; the parent hears about the agent through `subAgentActivity`.
    if is_child_thread_notification(&value, parent_thread) {
        match method {
            "item/started" if item_type(&value) == Some("fileChange") => {
                capture_file_change_start(&value, active_turn, review).await;
            }
            "item/completed" => refresh_file_change_baseline(&value, active_turn, review).await,
            _ => {}
        }
        return Ok(());
    }

    match method {
        "item/started"
            if value
                .pointer("/params/item/type")
                .and_then(|kind| kind.as_str())
                == Some("fileChange") =>
        {
            capture_file_change_start(&value, active_turn, review).await;
            let (events, _) = parse_rpc_event(line);
            send_to_active(active_turn, events).await;
        }
        "item/started" | "item/completed" if item_type(&value) == Some(CODEX_SUBAGENT_ACTIVITY) => {
            track_codex_subagent_activity(&value, active_turn, review).await;
        }
        "item/completed" => {
            refresh_file_change_baseline(&value, active_turn, review).await;
            let (events, _) = parse_rpc_event(line);
            send_to_active(active_turn, events).await;
        }
        "item/fileChange/requestApproval" => {
            let id = value
                .get("id")
                .context("file-change approval request missing id")?;
            let item_id = value
                .pointer("/params/itemId")
                .and_then(|item| item.as_str())
                .unwrap_or_default();
            let accept = file_change_is_safe_to_approve(item_id, active_turn, review).await;
            let decision = if accept { "accept" } else { "decline" };
            write_shared(
                stdin,
                &rpc_response(id, serde_json::json!({ "decision": decision })),
            )
            .await?;
        }
        "item/commandExecution/requestApproval" => {
            let id = value
                .get("id")
                .context("command approval request missing id")?;
            let accept = command_execution_is_safe_to_approve(&value, active_turn, review).await;
            let decision = if accept { "accept" } else { "decline" };
            write_shared(
                stdin,
                &rpc_response(id, serde_json::json!({ "decision": decision })),
            )
            .await?;
        }
        "turn/completed" => {
            let active = { active_turn.lock().await.take() };
            let (events, _) = parse_rpc_event(line);
            if let Some(mut active) = active {
                // Sub-agents live in the app-server, not in the turn: one the
                // turn did not wait for is left running, not killed.
                let _ = finish_all_pending(
                    &mut active.pending_bg,
                    "detached",
                    "Codex ended the turn before this sub-agent finished",
                    review.observer.as_ref(),
                );
                if let Err(e) = finalize_native_edits(review, active.snapshot).await {
                    let _ = active
                        .tx
                        .send(Ok(UnifiedStreamEvent::Error(format!("{e:#}"))))
                        .await;
                }
                send_events(&active.tx, events).await;
            } else if !events.is_empty() {
                tracing::warn!("codex app-server: turn completed without an active receiver");
            }
        }
        _ => {
            let (events, _) = parse_rpc_event(line);
            send_to_active(active_turn, events).await;
        }
    }

    Ok(())
}

/// One step of a sub-agent's life, reported on the parent thread
/// (`kind`: `started` / `interacted` / `interrupted` / `completed`, keyed by
/// `agentThreadId`). Verified against the codex 0.153.4 app-server schema
/// (`codex app-server generate-json-schema`) and a recorded spawn.
const CODEX_SUBAGENT_ACTIVITY: &str = "subAgentActivity";
/// The parent's own multi-agent tool calls (`spawnAgent`, `wait`,
/// `closeAgent`, …). Shown as tool calls; the agents themselves are tracked
/// from [`CODEX_SUBAGENT_ACTIVITY`].
const CODEX_COLLAB_TOOL_CALL: &str = "collabAgentToolCall";

fn item_type(value: &serde_json::Value) -> Option<&str> {
    value
        .pointer("/params/item/type")
        .and_then(|kind| kind.as_str())
}

/// `spawnAgent: reply with PONG.`, `wait`, … The prompt is given whole; the
/// tool-call summary puts it on one line.
fn codex_collab_label(item: &serde_json::Value) -> String {
    let tool = item.get("tool").and_then(|t| t.as_str()).unwrap_or("agent");
    match item
        .get("prompt")
        .and_then(|p| p.as_str())
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        Some(prompt) => format!("{tool}: {prompt}"),
        None => tool.to_string(),
    }
}

/// `/root/pong` → `pong`: the agent's name under the root agent.
fn codex_subagent_label(item: &serde_json::Value) -> String {
    let path = item
        .get("agentPath")
        .and_then(|p| p.as_str())
        .unwrap_or("")
        .trim_start_matches("/root/")
        .trim_matches('/');
    if path.is_empty() {
        "sub-agent".to_string()
    } else {
        format!("sub-agent {path}")
    }
}

/// Register or finish a sub-agent from its `subAgentActivity` item. Codex
/// sends each step as both `item/started` and `item/completed`, and the
/// `completed` step arrives as an `item/started` too, so the step is read
/// from `kind`, never from the notification method.
async fn track_codex_subagent_activity(
    value: &serde_json::Value,
    active_turn: &SharedActiveTurn,
    review: &ReviewContext,
) {
    let item = value
        .pointer("/params/item")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let agent = item
        .get("agentThreadId")
        .or_else(|| item.get("id"))
        .and_then(|id| id.as_str())
        .unwrap_or("")
        .to_string();
    if agent.is_empty() {
        return;
    }
    let kind = item.get("kind").and_then(|k| k.as_str()).unwrap_or("");
    let mut active = active_turn.lock().await;
    let Some(active) = active.as_mut() else {
        return;
    };
    let observer = review.observer.as_ref();
    match kind {
        "started" | "interacted" => register_pending_bg(
            &mut active.pending_bg,
            &agent,
            &agent,
            &codex_subagent_label(&item),
            observer,
        ),
        "completed" | "interrupted" => {
            finish_pending_bg(&mut active.pending_bg, &agent, &agent, kind, "", observer)
        }
        other => tracing::debug!(
            kind = other,
            "codex app-server: unknown subAgentActivity kind"
        ),
    }
}

fn approval_command_line(value: &serde_json::Value) -> Option<String> {
    let command = value.pointer("/params/command")?;
    match command {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Array(arr) => Some(
            arr.iter()
                .filter_map(|v| v.as_str())
                .collect::<Vec<_>>()
                .join(" "),
        ),
        _ => None,
    }
}

async fn command_execution_is_safe_to_approve(
    value: &serde_json::Value,
    active_turn: &SharedActiveTurn,
    review: &ReviewContext,
) -> bool {
    let Some(command) = approval_command_line(value) else {
        tracing::debug!("declining Codex command: missing command payload");
        return false;
    };
    let decision = review.tool_surface.decide_command(&command);
    if decision != CommandDecision::Deny
        && let Some(writes) = &review.writes
        && let Some(reason) = outside_write(value, &command, writes, review)
    {
        return writes.ask
            && is_ready_to_ask(value, &command, active_turn, review).await
            && write_rail::ask_user(
                review.observer.as_ref(),
                &reason,
                &command,
                &serde_json::json!({ "command": command }),
            )
            .await
            .is_ok();
    }
    match decision {
        CommandDecision::Deny => {
            tracing::debug!(command, "declining Codex command: tool surface or denylist");
            false
        }
        CommandDecision::Allow => {
            if parse_cargo_verification_request(value, review).is_ok() {
                return cargo_verification_is_safe_to_approve(value, active_turn, review).await;
            }
            if let Err(e) = validate_additional_permissions(value, review) {
                tracing::debug!(error = %e, command, "declining Codex command: extra permissions");
                return false;
            }
            if active_turn.lock().await.is_none() {
                return false;
            }
            true
        }
        CommandDecision::UnattendedFallback => {
            // Bash is on the surface but not auto-approved. Workspace-scoped
            // cargo verification keeps its prompt-free lane; anything else
            // asks the user through the same `on_permission_request` channel
            // Claude's control protocol and the in-process tool-agent use.
            if parse_cargo_verification_request(value, review).is_ok() {
                return cargo_verification_is_safe_to_approve(value, active_turn, review).await;
            }
            is_ready_to_ask(value, &command, active_turn, review).await
                && prompt_for_command(&command, review).await
        }
    }
}

/// Why `command` writes outside the workspace and the scratch folders, when
/// its text says so ([`WriteRail::command_refusal`]).
fn outside_write(
    value: &serde_json::Value,
    command: &str,
    writes: &WriteRail,
    review: &ReviewContext,
) -> Option<String> {
    let cwd = value.pointer("/params/cwd").and_then(|cwd| cwd.as_str());
    let cwd = review.primary_root.join(cwd.unwrap_or_default());
    writes.command_refusal(command, &cwd)
}

/// Whether the user may be asked about a command. Network escalations and
/// extra permissions are never prompted: the prompt shows only the command
/// line, so the user could not see what they grant.
async fn is_ready_to_ask(
    value: &serde_json::Value,
    command: &str,
    active_turn: &SharedActiveTurn,
    review: &ReviewContext,
) -> bool {
    if value
        .pointer("/params/networkApprovalContext")
        .is_some_and(|context| !context.is_null())
    {
        tracing::debug!(command, "declining Codex command: network escalation");
        return false;
    }
    if let Err(e) = validate_additional_permissions(value, review) {
        tracing::debug!(error = %e, command, "declining Codex command: extra permissions");
        return false;
    }
    active_turn.lock().await.is_some()
}

/// Ask the host to approve a command that is available but not
/// auto-approved. Mirrors `ToolPolicy::gate_bash`: the observer receives a
/// oneshot; anything but an explicit allow (including a dropped sender when
/// the turn is cancelled) is a deny. No lock is held across the await.
async fn prompt_for_command(command: &str, review: &ReviewContext) -> bool {
    let (tx, rx) = tokio::sync::oneshot::channel();
    review.observer.on_permission_request(
        "Bash",
        command,
        &serde_json::json!({ "command": command }),
        tx,
    );
    match rx.await {
        Ok(decision) if decision.is_allow() => true,
        _ => {
            tracing::debug!(command, "declining Codex command: not approved by user");
            false
        }
    }
}

async fn cargo_verification_is_safe_to_approve(
    value: &serde_json::Value,
    active_turn: &SharedActiveTurn,
    review: &ReviewContext,
) -> bool {
    let request = match parse_cargo_verification_request(value, review) {
        Ok(request) => request,
        Err(e) => {
            tracing::debug!(
                error = %e,
                params = %value.pointer("/params").unwrap_or(&serde_json::Value::Null),
                "declining Codex command outside the Cargo verification policy"
            );
            return false;
        }
    };

    if active_turn.lock().await.is_none() {
        tracing::warn!("declining Cargo verification outside an active Codex turn");
        return false;
    }

    if request.kind == CargoVerificationKind::Format
        && let Err(e) = capture_rust_sources_before_format(active_turn, review).await
    {
        tracing::warn!(
            error = %e,
            "declining cargo fmt because the source snapshot failed"
        );
        review.observer.on_message_complete(
            "system",
            &format!(
                "Declined `cargo fmt` because Gaviero could not snapshot all Rust sources: {e:#}"
            ),
        );
        return false;
    }

    tracing::debug!(
        kind = ?request.kind,
        cwd = %request.cwd.display(),
        "approving workspace-scoped Cargo verification"
    );
    true
}

fn parse_cargo_verification_request(
    value: &serde_json::Value,
    review: &ReviewContext,
) -> Result<CargoVerificationRequest> {
    if value
        .pointer("/params/networkApprovalContext")
        .is_some_and(|context| !context.is_null())
    {
        anyhow::bail!("network approval requests are not Cargo verification commands");
    }
    validate_additional_permissions(value, review)?;

    let command = value
        .pointer("/params/command")
        .context("command approval request missing command")?;
    let tokens = cargo_command_tokens(command)?;
    let tokens = unwrap_windows_shell_cargo_command(tokens)?;

    if tokens.is_empty() {
        anyhow::bail!("empty command");
    }
    if tokens.iter().any(|token| contains_shell_control(token)) {
        anyhow::bail!("shell composition is not allowed");
    }

    let executable = trim_matching_quotes(&tokens[0]);
    if executable != "cargo" && !executable.eq_ignore_ascii_case("cargo.exe") {
        anyhow::bail!("only direct Cargo commands are auto-approved");
    }

    let mut subcommand_index = 1;
    if tokens
        .get(subcommand_index)
        .map(|token| trim_matching_quotes(token))
        .is_some_and(|token| token.starts_with('+') && token.len() > 1)
    {
        subcommand_index += 1;
    }

    let subcommand = tokens
        .get(subcommand_index)
        .map(|token| trim_matching_quotes(token))
        .context("Cargo command missing subcommand")?;
    let kind = match subcommand {
        "build" => CargoVerificationKind::Build,
        "check" => CargoVerificationKind::Check,
        "fmt" => CargoVerificationKind::Format,
        "test" => CargoVerificationKind::Test,
        _ => anyhow::bail!("only cargo build, check, fmt, and test are auto-approved"),
    };

    let cwd = resolve_command_cwd(value, review)?;
    validate_cargo_scope_arguments(&tokens[subcommand_index + 1..], &cwd, review)?;

    Ok(CargoVerificationRequest { kind, cwd })
}

fn unwrap_windows_shell_cargo_command(tokens: Vec<String>) -> Result<Vec<String>> {
    let Some(executable) = tokens.first() else {
        return Ok(tokens);
    };
    // A Windows path, whatever system reads it.
    let executable = trim_matching_quotes(executable).rsplit(['/', '\\']).next().unwrap_or_default();
    if !matches!(
        executable.to_ascii_lowercase().as_str(),
        "pwsh" | "pwsh.exe" | "powershell" | "powershell.exe"
    ) {
        return Ok(tokens);
    }

    if tokens.len() != 3 || !trim_matching_quotes(&tokens[1]).eq_ignore_ascii_case("-Command") {
        anyhow::bail!("only the standard PowerShell Cargo transport wrapper is auto-approved");
    }

    let inner = trim_matching_quotes(&tokens[2]);
    if contains_shell_control(inner) {
        anyhow::bail!("shell composition is not allowed");
    }
    cargo_command_tokens(&serde_json::Value::String(inner.to_string()))
}

fn validate_additional_permissions(
    value: &serde_json::Value,
    review: &ReviewContext,
) -> Result<()> {
    let Some(permissions) = value.pointer("/params/additionalPermissions") else {
        return Ok(());
    };
    if permissions.is_null() {
        return Ok(());
    }

    let permissions = permissions
        .as_object()
        .context("additional permissions must be an object")?;
    if permissions
        .keys()
        .any(|key| key != "writableRoots" && key != "fileSystem" && key != "network")
    {
        anyhow::bail!("unsupported additional permission requested");
    }

    if let Some(network) = permissions.get("network") {
        let network = network
            .as_object()
            .context("additional network permission must be an object")?;
        if network.keys().any(|key| key != "enabled") {
            anyhow::bail!("unsupported additional network permission requested");
        }
        if network
            .get("enabled")
            .is_some_and(|enabled| enabled != false)
        {
            anyhow::bail!("network access is not allowed for Cargo verification");
        }
    }

    let mut writable_roots = Vec::new();
    if let Some(roots) = permissions.get("writableRoots") {
        writable_roots.extend(
            roots
                .as_array()
                .context("additional writable roots must be an array")?,
        );
    }
    if let Some(file_system) = permissions.get("fileSystem") {
        let file_system = file_system
            .as_object()
            .context("additional file-system permission must be an object")?;
        if file_system.keys().any(|key| key != "write") {
            anyhow::bail!("only additional file-system write access is supported");
        }
        if let Some(roots) = file_system.get("write") {
            writable_roots.extend(
                roots
                    .as_array()
                    .context("additional file-system write roots must be an array")?,
            );
        }
    }

    for root in writable_roots {
        let root = root
            .as_str()
            .context("additional writable root must be a path string")?;
        resolve_allowed_path(root, review).with_context(|| {
            format!("additional writable root {root:?} is outside the workspace")
        })?;
    }

    Ok(())
}

fn cargo_command_tokens(command: &serde_json::Value) -> Result<Vec<String>> {
    match command {
        serde_json::Value::String(command) => {
            if contains_shell_control(command) {
                anyhow::bail!("shell composition is not allowed");
            }
            split_quoted_command(command)
        }
        serde_json::Value::Array(command) => command
            .iter()
            .map(|token| {
                token
                    .as_str()
                    .map(ToString::to_string)
                    .context("command argv contained a non-string value")
            })
            .collect(),
        _ => anyhow::bail!("unsupported command representation"),
    }
}

fn split_quoted_command(command: &str) -> Result<Vec<String>> {
    let mut tokens = Vec::new();
    let mut token = String::new();
    let mut quote = None;

    for ch in command.chars() {
        match (quote, ch) {
            (Some(expected), current) if current == expected => quote = None,
            (Some(_), current) => token.push(current),
            (None, '\'' | '"') => quote = Some(ch),
            (None, current) if current.is_whitespace() => {
                if !token.is_empty() {
                    tokens.push(std::mem::take(&mut token));
                }
            }
            (None, current) => token.push(current),
        }
    }

    if quote.is_some() {
        anyhow::bail!("command contains an unmatched quote");
    }
    if !token.is_empty() {
        tokens.push(token);
    }
    Ok(tokens)
}

fn contains_shell_control(command: &str) -> bool {
    command.chars().any(|ch| {
        matches!(
            ch,
            '\0' | '\r' | '\n' | ';' | '&' | '|' | '<' | '>' | '`' | '$' | '^'
        )
    }) || command.contains("@(")
}

fn trim_matching_quotes(token: &str) -> &str {
    let token = token.trim();
    if token.len() >= 2 {
        let bytes = token.as_bytes();
        if (bytes[0] == b'"' && bytes[token.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[token.len() - 1] == b'\'')
        {
            return &token[1..token.len() - 1];
        }
    }
    token
}

fn resolve_command_cwd(value: &serde_json::Value, review: &ReviewContext) -> Result<PathBuf> {
    let candidate = match value.pointer("/params/cwd").and_then(|cwd| cwd.as_str()) {
        Some(raw_cwd) => {
            let raw_cwd = PathBuf::from(raw_cwd);
            if raw_cwd.is_absolute() {
                raw_cwd
            } else {
                review.primary_root.join(raw_cwd)
            }
        }
        None => review.primary_root.clone(),
    };

    let candidate_text = candidate.to_string_lossy();
    let cwd = resolve_allowed_path(&candidate_text, review)?;
    if !cwd.is_dir() {
        anyhow::bail!("command cwd {} is not a directory", cwd.display());
    }
    Ok(cwd)
}

fn validate_cargo_scope_arguments(
    arguments: &[String],
    cwd: &Path,
    review: &ReviewContext,
) -> Result<()> {
    let mut index = 0;
    while index < arguments.len() {
        let argument = trim_matching_quotes(&arguments[index]);
        if argument == "--" {
            break;
        }

        if argument == "--config"
            || argument.starts_with("--config=")
            || argument == "--target-dir"
            || argument.starts_with("--target-dir=")
            || argument == "-C"
            || argument.starts_with("-Z")
        {
            anyhow::bail!("Cargo execution-scope overrides are not auto-approved");
        }

        let manifest_path = if argument == "--manifest-path" {
            index += 1;
            Some(
                arguments
                    .get(index)
                    .map(|path| trim_matching_quotes(path))
                    .context("--manifest-path missing its value")?,
            )
        } else {
            argument.strip_prefix("--manifest-path=")
        };

        if let Some(manifest_path) = manifest_path {
            validate_manifest_path(manifest_path, cwd, review)?;
        }

        index += 1;
    }
    Ok(())
}

fn validate_manifest_path(raw_path: &str, cwd: &Path, review: &ReviewContext) -> Result<()> {
    let raw_path = PathBuf::from(raw_path);
    let candidate = if raw_path.is_absolute() {
        raw_path
    } else {
        cwd.join(raw_path)
    };
    let candidate_text = candidate.to_string_lossy();
    let manifest = resolve_allowed_path(&candidate_text, review)?;
    if !manifest.is_file() {
        anyhow::bail!("manifest {} does not exist", manifest.display());
    }
    Ok(())
}

async fn capture_rust_sources_before_format(
    active_turn: &SharedActiveTurn,
    review: &ReviewContext,
) -> Result<()> {
    let roots = review.allowed_roots.clone();
    let paths = tokio::task::spawn_blocking(move || collect_rust_sources(&roots))
        .await
        .context("joining Rust source scan")??;

    let mut active = active_turn.lock().await;
    let active = active
        .as_mut()
        .context("cargo fmt requested outside an active turn")?;
    for path in paths {
        active.snapshot.capture_before_write(&path).await?;
    }
    Ok(())
}

fn collect_rust_sources(roots: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();

    for root in roots {
        let entries = walkdir::WalkDir::new(root)
            .follow_links(false)
            .into_iter()
            .filter_entry(|entry| !ignored_verification_directory(entry));

        for entry in entries {
            let entry = entry.with_context(|| format!("walking {}", root.display()))?;
            let path = entry.path();

            if entry.file_type().is_symlink() {
                let points_to_directory = std::fs::metadata(path)
                    .map(|metadata| metadata.is_dir())
                    .unwrap_or(false);
                let could_affect_rustfmt = points_to_directory
                    || path.extension().and_then(|extension| extension.to_str()) == Some("rs")
                    || path.file_name().and_then(|name| name.to_str()) == Some("Cargo.toml");
                if could_affect_rustfmt {
                    anyhow::bail!(
                        "cannot safely snapshot formatter input through symlink {}",
                        path.display()
                    );
                }
                continue;
            }

            if entry.file_type().is_file()
                && path.extension().and_then(|extension| extension.to_str()) == Some("rs")
            {
                paths.push(path.to_path_buf());
            }
        }
    }

    paths.sort();
    paths.dedup();
    Ok(paths)
}

fn ignored_verification_directory(entry: &walkdir::DirEntry) -> bool {
    entry.depth() > 0
        && entry.file_type().is_dir()
        && matches!(
            entry.file_name().to_str(),
            Some(".git" | ".gaviero" | "target" | "node_modules")
        )
}

async fn capture_file_change_start(
    value: &serde_json::Value,
    active_turn: &SharedActiveTurn,
    review: &ReviewContext,
) {
    let item = value
        .pointer("/params/item")
        .unwrap_or(&serde_json::Value::Null);
    let item_id = item
        .get("id")
        .and_then(|id| id.as_str())
        .unwrap_or_default()
        .to_string();

    let paths = resolve_file_change_paths(item, review);
    let mut active = active_turn.lock().await;
    let Some(active) = active.as_mut() else {
        tracing::warn!("codex app-server: fileChange started outside an active turn");
        return;
    };

    active.seen_file_items.insert(item_id.clone());

    let paths = match paths {
        Ok(paths) => paths,
        Err(e) => {
            active.declined_file_items.insert(item_id.clone());
            review.observer.on_message_complete(
                "system",
                &format!("Declined unsafe Codex file change {item_id}: {e:#}"),
            );
            return;
        }
    };

    active.item_paths.insert(item_id.clone(), paths.clone());
    for path in paths {
        match active.snapshot.capture_before_write(&path).await {
            Ok(()) => {
                let original = active.snapshot.original(&path).cloned().unwrap_or(None);
                active.expected_on_disk.entry(path).or_insert(original);
            }
            Err(e) => {
                active.declined_file_items.insert(item_id.clone());
                review.observer.on_message_complete(
                    "system",
                    &format!(
                        "Declined Codex file change {item_id}: could not snapshot {}: {e:#}",
                        path.display()
                    ),
                );
            }
        }
    }
}

/// Codex applies an approved patch only after we answer its approval request,
/// so the resulting content first becomes observable when the item completes.
/// Record it as the drift baseline for later approvals touching the same paths,
/// and report the paths as written ([`AcpObserver::on_files_written`]).
async fn refresh_file_change_baseline(
    value: &serde_json::Value,
    active_turn: &SharedActiveTurn,
    review: &ReviewContext,
) {
    let item = value
        .pointer("/params/item")
        .unwrap_or(&serde_json::Value::Null);
    if item.get("type").and_then(|kind| kind.as_str()) != Some("fileChange") {
        return;
    }
    let Some(item_id) = item.get("id").and_then(|id| id.as_str()) else {
        return;
    };

    let paths = {
        let active = active_turn.lock().await;
        let Some(active) = active.as_ref() else {
            return;
        };
        if active.declined_file_items.contains(item_id) {
            return;
        }
        active.item_paths.get(item_id).cloned().unwrap_or_default()
    };

    if !paths.is_empty() {
        review.observer.on_files_written(
            &paths
                .iter()
                .cloned()
                .map(crate::write_claims::FileWrite::unknown)
                .collect::<Vec<_>>(),
        );
    }
    for path in paths {
        let Ok(current) = read_optional_text(&path).await else {
            continue;
        };
        let mut active = active_turn.lock().await;
        let Some(active) = active.as_mut() else {
            return;
        };
        active.expected_on_disk.insert(path, current);
    }
}

async fn file_change_is_safe_to_approve(
    item_id: &str,
    active_turn: &SharedActiveTurn,
    review: &ReviewContext,
) -> bool {
    if !review.tool_surface.write_available() {
        tracing::debug!("declining Codex file change: write tools not on the surface");
        return false;
    }
    let mut active = active_turn.lock().await;
    let Some(active) = active.as_mut() else {
        return false;
    };
    if !active.seen_file_items.contains(item_id) || active.declined_file_items.contains(item_id) {
        return false;
    }

    let Some(paths) = active.item_paths.get(item_id).cloned() else {
        return false;
    };
    for path in &paths {
        let Some(original) = active.snapshot.original(path).cloned() else {
            active.declined_file_items.insert(item_id.to_string());
            return false;
        };
        let current = match read_optional_text(path).await {
            Ok(current) => current,
            Err(e) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    "declining Codex file change: approval drift check failed"
                );
                active.declined_file_items.insert(item_id.to_string());
                return false;
            }
        };

        // Drift is measured against the last content Gaviero observed, not the
        // turn-start original: a second `apply_patch` on a file Codex already
        // edited this turn is expected to see the first patch on disk.
        let baseline = active
            .expected_on_disk
            .get(path)
            .cloned()
            .unwrap_or(original);
        if current.as_deref() == baseline.as_deref() {
            continue;
        }

        if !active.approved_paths.contains(path) {
            active.declined_file_items.insert(item_id.to_string());
            review.observer.on_message_complete(
                "system",
                &format!(
                    "Declined Codex file change for {} because the file changed before approval.",
                    path.display()
                ),
            );
            return false;
        }

        // A write we approved earlier this turn landed after the last
        // observation (no `item/completed` seen yet); adopt it as the baseline.
        active.expected_on_disk.insert(path.clone(), current);
    }

    for path in paths {
        active.approved_paths.insert(path);
    }

    true
}

fn resolve_file_change_paths(
    item: &serde_json::Value,
    review: &ReviewContext,
) -> Result<Vec<PathBuf>> {
    let changes = item
        .get("changes")
        .and_then(|changes| changes.as_array())
        .context("fileChange item missing changes")?;
    let mut paths = Vec::new();

    for change in changes {
        let raw_path = change
            .get("path")
            .and_then(|path| path.as_str())
            .context("fileChange entry missing path")?;
        paths.push(resolve_allowed_path(raw_path, review)?);

        if let Some(move_path) = change
            .pointer("/kind/move_path")
            .or_else(|| change.pointer("/kind/movePath"))
            .and_then(|path| path.as_str())
        {
            paths.push(resolve_allowed_path(move_path, review)?);
        }
    }

    paths.sort();
    paths.dedup();
    if paths.is_empty() {
        anyhow::bail!("fileChange item contained no paths");
    }
    Ok(paths)
}

fn resolve_allowed_path(raw_path: &str, review: &ReviewContext) -> Result<PathBuf> {
    let raw = PathBuf::from(raw_path);
    let candidate = if raw.is_absolute() {
        raw
    } else {
        review.primary_root.join(raw)
    };
    let normalized = normalize_lexically(&candidate)
        .with_context(|| format!("invalid path {}", candidate.display()))?;

    if review.root_for_path(&normalized).is_none() {
        anyhow::bail!(
            "path {} is outside the configured workspace roots",
            normalized.display()
        );
    }

    let existing_ancestor = nearest_existing_ancestor(&normalized)
        .with_context(|| format!("no existing ancestor for {}", normalized.display()))?;
    let canonical_ancestor = crate::util::fs::canonicalize_simplified(&existing_ancestor)
        .with_context(|| format!("canonicalizing {}", existing_ancestor.display()))?;

    let canonically_allowed = review.allowed_roots.iter().any(|root| {
        crate::util::fs::canonicalize_simplified(root)
            .map(|canonical_root| canonical_ancestor.starts_with(canonical_root))
            .unwrap_or(false)
    });
    if !canonically_allowed {
        anyhow::bail!(
            "path {} escapes the workspace through a symlink",
            normalized.display()
        );
    }

    Ok(normalized)
}

fn normalize_lexically(path: &Path) -> Option<PathBuf> {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::Normal(part) => normalized.push(part),
            Component::ParentDir => {
                if !normalized.pop() {
                    return None;
                }
            }
        }
    }
    Some(normalized)
}

fn nearest_existing_ancestor(path: &Path) -> Option<PathBuf> {
    let mut candidate = path.to_path_buf();
    loop {
        if candidate.exists() {
            return Some(candidate);
        }
        if !candidate.pop() {
            return None;
        }
    }
}

async fn finalize_native_edits(review: &ReviewContext, snapshot: TurnSnapshot) -> Result<()> {
    if review.host_capture {
        return Ok(());
    }
    let mut errors = Vec::new();
    let mut completed = Vec::new();

    for (path, original) in snapshot.edits() {
        match read_optional_text(&path).await {
            Ok(current) if current.as_deref() == original.as_deref() => {}
            Ok(current) => completed.push((path, original, current)),
            Err(e) => {
                errors.push(format!("reading changed file {}: {e:#}", path.display()));
                if let Err(revert_error) = snapshot.revert_path(&path).await {
                    errors.push(format!(
                        "restoring unreadable file {}: {revert_error:#}",
                        path.display()
                    ));
                }
            }
        }
    }

    if !completed.is_empty() {
        review.observer.on_streaming_status(&format!(
            "Processing {} Codex file change{}...",
            completed.len(),
            if completed.len() == 1 { "" } else { "s" }
        ));
    }

    for (path, original, current) in completed {
        let on_disk_now = match read_optional_text(&path).await {
            Ok(content) => content,
            Err(e) => {
                errors.push(format!("drift-checking {}: {e:#}", path.display()));
                continue;
            }
        };
        if on_disk_now.as_deref() != current.as_deref() {
            review.observer.on_message_complete(
                "system",
                &format!(
                    "Disk drifted on {} after Codex completed; leaving it untouched to avoid \
                     clobbering a concurrent write.",
                    path.display()
                ),
            );
            continue;
        }

        if let Err(e) = snapshot.revert_path(&path).await {
            errors.push(format!("restoring {}: {e:#}", path.display()));
            continue;
        }

        let Some(root) = review.root_for_path(&path) else {
            errors.push(format!("no proposal root for {}", path.display()));
            continue;
        };
        let rel_path = path.strip_prefix(root).unwrap_or(path.as_path());

        let proposal_result = match (current.as_deref(), original.as_deref()) {
            (Some(proposed), _) => {
                propose_write(
                    &review.write_gate,
                    review.observer.as_ref(),
                    root,
                    &review.agent_id,
                    review.conv_id.as_deref(),
                    rel_path,
                    proposed,
                )
                .await
            }
            (None, Some(original)) => {
                propose_delete(
                    &review.write_gate,
                    review.observer.as_ref(),
                    root,
                    &review.agent_id,
                    review.conv_id.as_deref(),
                    rel_path,
                    original,
                )
                .await
            }
            (None, None) => Ok(()),
        };

        if let Err(e) = proposal_result {
            errors.push(format!("creating proposal for {}: {e:#}", path.display()));
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        anyhow::bail!(errors.join("\n"))
    }
}

async fn read_optional_text(path: &Path) -> Result<Option<String>> {
    match tokio::fs::read_to_string(path).await {
        Ok(content) => Ok(Some(content)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

async fn write_shared(stdin: &WeakStdin, message: &str) -> Result<()> {
    let stdin = stdin
        .upgrade()
        .context("codex app-server stdin closed during approval")?;
    let mut stdin = stdin.lock().await;
    write_msg(&mut stdin, message)
        .await
        .context("responding to codex app-server approval")
}

async fn send_to_active(active_turn: &SharedActiveTurn, events: Vec<UnifiedStreamEvent>) {
    let tx = active_turn
        .lock()
        .await
        .as_ref()
        .map(|active| active.tx.clone());
    if let Some(tx) = tx {
        send_events(&tx, events).await;
    } else if !events.is_empty() {
        tracing::warn!("codex app-server: event outside active turn");
    }
}

async fn send_events(tx: &EventSender, events: Vec<UnifiedStreamEvent>) {
    for event in events {
        if tx.send(Ok(event)).await.is_err() {
            break;
        }
    }
}

fn parse_rpc_event(line: &str) -> (Vec<UnifiedStreamEvent>, bool) {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
        tracing::warn!("codex app-server: malformed JSON: {line}");
        return (vec![], false);
    };

    let Some(method) = value.get("method").and_then(|method| method.as_str()) else {
        return (vec![], false);
    };
    let params = value.get("params").unwrap_or(&serde_json::Value::Null);

    match method {
        "item/agentMessage/delta" => {
            let delta = params
                .get("delta")
                .and_then(|delta| delta.as_str())
                .unwrap_or("")
                .to_string();
            (vec![UnifiedStreamEvent::TextDelta(delta)], false)
        }
        "item/reasoningMessage/delta"
        | "item/reasoning/delta"
        | "item/reasoning/summaryTextDelta" => {
            let delta = params
                .get("delta")
                .and_then(|delta| delta.as_str())
                .unwrap_or("")
                .to_string();
            (vec![UnifiedStreamEvent::ThinkingDelta(delta)], false)
        }
        "item/started" => {
            let item = params.get("item").unwrap_or(&serde_json::Value::Null);
            let id = item
                .get("id")
                .and_then(|id| id.as_str())
                .unwrap_or("")
                .to_string();
            match item.get("type").and_then(|kind| kind.as_str()) {
                Some("commandExecution") => {
                    let args = match item.get("command") {
                        Some(command) => serde_json::json!({ "command": command }),
                        None => serde_json::Value::Null,
                    };
                    (
                        vec![UnifiedStreamEvent::ToolCallStart {
                            id,
                            name: "Bash".to_string(),
                            args,
                        }],
                        false,
                    )
                }
                Some("fileChange") => (
                    vec![UnifiedStreamEvent::ToolCallStart {
                        id,
                        name: "Edit".to_string(),
                        args: serde_json::json!({
                            "changes": item.get("changes").cloned().unwrap_or_default()
                        }),
                    }],
                    false,
                ),
                Some(CODEX_COLLAB_TOOL_CALL) => (
                    vec![UnifiedStreamEvent::ToolCallStart {
                        id,
                        name: "Task".to_string(),
                        args: serde_json::json!({ "description": codex_collab_label(item) }),
                    }],
                    false,
                ),
                _ => (vec![], false),
            }
        }
        "item/commandExecution/outputDelta" => {
            let id = params
                .get("itemId")
                .and_then(|id| id.as_str())
                .unwrap_or("")
                .to_string();
            let chunk = params
                .get("deltaBase64")
                .and_then(|delta| delta.as_str())
                .and_then(|encoded| {
                    base64::engine::general_purpose::STANDARD
                        .decode(encoded)
                        .ok()
                        .and_then(|bytes| String::from_utf8(bytes).ok())
                })
                .unwrap_or_default();
            (
                vec![UnifiedStreamEvent::ToolCallDelta {
                    id,
                    args_chunk: chunk,
                }],
                false,
            )
        }
        "item/completed" => {
            let item = params.get("item").unwrap_or(&serde_json::Value::Null);
            match item.get("type").and_then(|kind| kind.as_str()) {
                Some("commandExecution") | Some("fileChange") => {
                    let id = item
                        .get("id")
                        .and_then(|id| id.as_str())
                        .unwrap_or("")
                        .to_string();
                    (vec![UnifiedStreamEvent::ToolCallEnd { id }], false)
                }
                Some(CODEX_COLLAB_TOOL_CALL) => {
                    let id = item
                        .get("id")
                        .and_then(|id| id.as_str())
                        .unwrap_or("")
                        .to_string();
                    (vec![UnifiedStreamEvent::ToolCallEnd { id }], false)
                }
                _ => (vec![], false),
            }
        }
        "turn/completed" => {
            let turn = params.get("turn").unwrap_or(&serde_json::Value::Null);
            let status = turn
                .get("status")
                .and_then(|status| status.as_str())
                .unwrap_or("completed");
            if status == "completed" {
                let usage = turn.get("tokenUsage");
                let input_tokens = usage
                    .and_then(|usage| usage.get("inputTokens"))
                    .and_then(|tokens| tokens.as_u64())
                    .unwrap_or(0);
                let output_tokens = usage
                    .and_then(|usage| usage.get("outputTokens"))
                    .and_then(|tokens| tokens.as_u64())
                    .unwrap_or(0);
                (
                    vec![
                        UnifiedStreamEvent::Usage(TokenUsage {
                            input_tokens,
                            output_tokens,
                            ..Default::default()
                        }),
                        UnifiedStreamEvent::Done(StopReason::EndTurn),
                    ],
                    true,
                )
            } else {
                let message = turn
                    .pointer("/error/message")
                    .and_then(|message| message.as_str())
                    .unwrap_or("turn failed")
                    .to_string();
                (
                    vec![
                        UnifiedStreamEvent::Error(message),
                        UnifiedStreamEvent::Done(StopReason::Error),
                    ],
                    true,
                )
            }
        }
        "turn/started"
        | "turn/diff/updated"
        | "turn/plan/updated"
        | "thread/started"
        | "thread/status/changed"
        | "thread/closed"
        | "thread/archived"
        | "serverRequest/resolved"
        | "item/reasoning/summaryPartAdded" => (vec![], false),
        other => {
            tracing::warn!("codex app-server: unknown event '{other}': {line}");
            (vec![], false)
        }
    }
}

async fn write_msg(stdin: &mut BufWriter<ChildStdin>, message: &str) -> std::io::Result<()> {
    stdin.write_all(message.as_bytes()).await?;
    stdin.flush().await
}

fn error_then_done(
    message: String,
) -> Pin<Box<dyn Stream<Item = Result<UnifiedStreamEvent>> + Send>> {
    Box::pin(futures::stream::iter(vec![
        Ok(UnifiedStreamEvent::Error(message)),
        Ok(UnifiedStreamEvent::Done(StopReason::Error)),
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context_planner::types::PlannerMetadata;
    use crate::observer::WriteGateObserver;
    use crate::types::WriteProposal;
    use crate::write_gate::WriteMode;

    fn lines_of(text: &'static str) -> Lines<BufReader<&'static [u8]>> {
        BufReader::new(text.as_bytes()).lines()
    }

    #[tokio::test]
    async fn read_thread_id_surfaces_the_thread_start_error() {
        let mut lines = lines_of(concat!(
            "{\"method\":\"account/updated\",\"params\":{}}\n",
            "{\"id\":7,\"error\":{\"code\":-32603,\"message\":\"required MCP servers failed to initialize: arxiv\"}}\n",
            "{\"method\":\"thread/started\",\"params\":{\"thread\":{\"id\":\"late\"}}}\n",
        ));
        let err = read_thread_id(&mut lines, 7).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("required MCP servers failed to initialize: arxiv"),
            "got: {err:#}"
        );
    }

    #[tokio::test]
    async fn read_thread_id_explains_a_deny_read_failure() {
        let mut lines = lines_of(concat!(
            "{\"id\":7,\"error\":{\"code\":-32603,\"message\":\"error creating thread: windows unelevated restricted-token sandbox cannot enforce deny-read restrictions directly; refusing to run unsandboxed\"}}\n",
        ));
        let err = format!("{:#}", read_thread_id(&mut lines, 7).await.unwrap_err());
        assert!(err.contains("cannot enforce deny-read"), "got: {err}");
        assert!(err.contains("gaviero: Codex could not enforce the read protection"), "got: {err}");
    }

    #[tokio::test]
    async fn read_thread_id_ignores_errors_for_other_requests() {
        let mut lines = lines_of(concat!(
            "{\"id\":3,\"error\":{\"message\":\"unrelated\"}}\n",
            "{\"id\":7,\"result\":{\"thread\":{\"id\":\"t-1\"}}}\n",
        ));
        assert_eq!(read_thread_id(&mut lines, 7).await.unwrap(), "t-1");
    }

    struct NoopAcpObserver;

    impl AcpObserver for NoopAcpObserver {
        fn on_stream_chunk(&self, _text: &str) {}
        fn on_tool_call_started(&self, _tool_name: &str) {}
        fn on_streaming_status(&self, _status: &str) {}
        fn on_message_complete(&self, _role: &str, _content: &str) {}
        fn on_proposal_deferred(
            &self,
            _path: &Path,
            _old_content: Option<&str>,
            _new_content: &str,
        ) {
        }
    }

    struct NoopWriteGateObserver;

    impl WriteGateObserver for NoopWriteGateObserver {
        fn on_proposal_created(&self, _proposal: &WriteProposal) {}
        fn on_proposal_updated(&self, _proposal_id: u64) {}
        fn on_proposal_finalized(&self, _path: &str) {}
    }

    fn parse(line: &str) -> (Vec<UnifiedStreamEvent>, bool) {
        parse_rpc_event(line)
    }

    fn review_context(root: &Path, write_gate: Arc<Mutex<WriteGatePipeline>>) -> ReviewContext {
        ReviewContext {
            write_gate,
            observer: Arc::new(NoopAcpObserver),
            primary_root: root.to_path_buf(),
            allowed_roots: vec![root.to_path_buf()],
            agent_id: "codex-test".to_string(),
            conv_id: None,
            tool_surface: AgentToolSurface::unrestricted_unattended(),
            writes: None,
            host_capture: false,
        }
    }

    fn command_request(command: serde_json::Value, cwd: &Path) -> serde_json::Value {
        serde_json::json!({
            "method": "item/commandExecution/requestApproval",
            "id": 7,
            "params": {
                "itemId": "command-1",
                "threadId": "thread-1",
                "turnId": "turn-1",
                "command": command,
                "cwd": cwd.to_string_lossy(),
            }
        })
    }

    fn test_write_gate() -> Arc<Mutex<WriteGatePipeline>> {
        Arc::new(Mutex::new(WriteGatePipeline::new(
            WriteMode::Interactive,
            Box::new(NoopWriteGateObserver),
        )))
    }

    #[test]
    fn codex_app_server_args_place_config_overrides_before_subcommand() {
        let dir = tempfile::tempdir().unwrap();
        let codex_dir = dir.path().join(".codex");
        std::fs::create_dir_all(&codex_dir).unwrap();
        std::fs::write(
            codex_dir.join("config.toml"),
            r#"
[mcp_servers.gaviero]
command = "gaviero-mcp-shim"
args = ["--socket", "/tmp/mcp.sock"]

[mcp_servers.consensus]
url = "https://example/mcp/"
"#,
        )
        .unwrap();

        let args = codex_app_server_args(dir.path(), &[]);
        let app_server_index = args
            .iter()
            .position(|arg| arg == "app-server")
            .expect("app-server arg");
        let last_config_index = args
            .iter()
            .enumerate()
            .filter(|(_, arg)| arg.as_str() == "--config")
            .map(|(index, _)| index)
            .next_back()
            .expect("config override");

        assert!(last_config_index < app_server_index);
        assert!(args.windows(2).any(|pair| {
            pair[0] == "--config" && pair[1] == r#"mcp_servers.gaviero.command="gaviero-mcp-shim""#
        }));
        assert!(args.windows(2).any(|pair| {
            pair[0] == "--config"
                && pair[1] == r#"mcp_servers.consensus.url="https://example/mcp/""#
        }));
    }

    #[test]
    fn codex_app_server_args_emit_no_server_when_synth_file_missing() {
        let dir = tempfile::tempdir().unwrap();
        let args = codex_app_server_args(dir.path(), &[]);
        assert!(
            !args
                .iter()
                .any(|a| a.starts_with("mcp_servers.") && !a.ends_with(".enabled=false")),
            "no server is declared without a synth file: {args:?}"
        );
        assert!(args.windows(2).any(|pair| {
            pair[0] == "--config" && pair[1] == crate::mcp::config_synth::CODEX_DISABLE_APPS
        }));
        assert_eq!(
            args[args.len() - 3..],
            [
                "app-server".to_string(),
                "--listen".to_string(),
                "stdio://".to_string()
            ]
        );
    }

    #[test]
    fn codex_app_server_args_disable_agents_md_when_gaviero_md_present() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join("GAVIERO.md"), "rules").unwrap();
        let args = codex_app_server_args(dir.path(), &[]);
        assert!(args.windows(2).any(|pair| {
            pair[0] == "--config" && pair[1] == crate::instructions::CODEX_DISABLE_PROJECT_DOCS
        }));
        let instructions = codex_instructions_with_tools(dir.path(), &[], &[], None);
        assert!(instructions.contains("<project_instructions"));
        assert!(instructions.contains("rules"));
    }

    #[test]
    fn codex_app_server_args_disable_multi_agent_when_reach_blocked() {
        let mut args = vec![
            "--config".into(),
            r#"mcp_servers.gaviero.command="shim""#.into(),
        ];
        let policy = crate::mcp::ReachPolicy::from_parts(
            true,
            30,
            std::collections::BTreeMap::from([(
                "codex".into(),
                crate::mcp::NestingPolicy::Blocked("nested failed".into()),
            )]),
        );
        crate::mcp::push_codex_multi_agent_override(&mut args, &policy);
        args.push("app-server".into());
        let app = args.iter().position(|a| a == "app-server").unwrap();
        let pair = args
            .windows(2)
            .position(|w| {
                w[0] == "--config" && w[1] == crate::mcp::reach::CODEX_DISABLE_MULTI_AGENT
            })
            .unwrap();
        assert!(pair < app);
    }

    #[test]
    fn thread_policy_uses_native_edit_and_verification_approvals() {
        let params = thread_start_params("gpt-5.6-sol", Path::new("/tmp/work"), &[], &[], false);
        assert_eq!(params["approvalPolicy"], "on-request");
        // The sandbox comes from the deny-read profile in `config`.
        assert!(params.get("sandbox").is_none());
        assert!(params.get("sandboxPolicy").is_none());
        assert_eq!(params["config"]["default_permissions"], "gaviero");
        assert_eq!(params["config"]["permissions"]["gaviero"]["extends"], ":read-only");
        assert_eq!(params["config"]["permissions"]["gaviero"]["network"]["enabled"], false);
        assert_eq!(
            params["config"]["permissions"]["gaviero"]["filesystem"][":workspace_roots"]["**/.env"],
            "deny"
        );

        let instructions = params["developerInstructions"].as_str().unwrap();
        assert!(instructions.contains("apply_patch"));
        assert!(instructions.contains("snapshots each native file change"));
        assert!(instructions.contains("Do not print complete files"));
        assert!(instructions.contains("authoritative configuration is `.gaviero/settings.json`"));
        assert!(instructions.contains("including non-Cargo tools, may be run"));
        assert!(!instructions.contains("Other write-capable shell commands are declined"));
        assert!(!instructions.contains("All code edits must be proposed"));
    }

    #[test]
    fn thread_start_params_carry_session_read_folders() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let docs = dir.path().join("docs");
        std::fs::create_dir_all(ws.join(".gaviero")).unwrap();
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::write(ws.join(".gaviero/settings.json"), "{}").unwrap();
        let params = thread_start_params("m", &ws, &[], std::slice::from_ref(&docs), false);
        let key = docs.to_string_lossy().replace('\\', "/");
        assert_eq!(
            params["config"]["permissions"]["gaviero"]["filesystem"][key.as_str()],
            "read"
        );
        let instructions = params["developerInstructions"].as_str().unwrap();
        assert!(instructions.contains("<read_only_folders>"));
        assert!(instructions.contains(&docs.display().to_string()));
    }

    #[test]
    fn resume_and_turn_reassert_native_edit_policy() {
        let resume = thread_resume_params("thread-1", Path::new("/tmp/work"), &[], &[], true);
        assert_eq!(resume["threadId"], "thread-1");
        assert_eq!(resume["approvalPolicy"], "on-request");
        assert!(resume.get("sandboxPolicy").is_none());
        assert_eq!(resume["config"]["default_permissions"], "gaviero");
        assert_eq!(resume["config"]["permissions"]["gaviero"]["network"]["enabled"], true);
        assert_eq!(
            resume["developerInstructions"],
            thread_start_params("gpt-5.6-sol", Path::new("/tmp/work"), &[], &[], true)["developerInstructions"]
        );

        let turn = turn_start_params("thread-1", "hello");
        assert_eq!(turn["approvalPolicy"], "on-request");
        assert!(turn.get("sandboxPolicy").is_none());
    }

    #[test]
    fn thread_start_appends_sibling_folders() {
        let extras = vec![
            PathBuf::from("/tmp/sibling-a"),
            PathBuf::from("/tmp/sibling-b"),
        ];
        let params = thread_start_params("gpt-5.6-sol", Path::new("/tmp/work"), &extras, &[], false);
        let instructions = params["developerInstructions"].as_str().unwrap();
        assert!(instructions.contains("primary: /tmp/work"));
        assert!(instructions.contains("sibling: /tmp/sibling-a"));
        assert!(instructions.contains("sibling: /tmp/sibling-b"));
    }

    #[test]
    fn render_turn_prompt_preserves_stateless_replay_and_context() {
        use crate::context_planner::ledger::Role;
        use crate::context_planner::{GraphSelection, GraphSelectionKind, ReplayPayload};

        let turn = Turn {
            user_message: "current".to_string(),
            memory_selections: vec![],
            graph_selections: vec![GraphSelection {
                path: None,
                kind: GraphSelectionKind::OutlineOnly,
                token_estimate: 1,
                content: "graph-context".to_string(),
                rank_score: None,
                confidence: None,
                symbols: vec![],
                content_digest: None,
            }],
            file_refs: vec![],
            skill_selections: vec![],
            replay_history: Some(ReplayPayload {
                entries: vec![
                    (Role::System, "system guidance".to_string()),
                    (Role::User, "prior question".to_string()),
                    (Role::Assistant, "prior answer".to_string()),
                ],
            }),
            effort: None,
            auto_approve: false,
            metadata: PlannerMetadata::default(),
        };

        let rendered = render_turn_prompt(turn);
        assert!(rendered.contains("current"));
        assert!(rendered.contains("graph-context"));
        assert!(rendered.contains("S: system guidance"));
        assert!(rendered.contains("U: prior question"));
        assert!(rendered.contains("A: prior answer"));
    }

    #[test]
    fn direct_cargo_verification_commands_are_approved() {
        let dir = tempfile::tempdir().unwrap();
        let review = review_context(dir.path(), test_write_gate());

        let cases = [
            ("cargo build --release", CargoVerificationKind::Build),
            (
                "cargo check --workspace --all-targets",
                CargoVerificationKind::Check,
            ),
            (
                "cargo fmt -p gaviero-core --check",
                CargoVerificationKind::Format,
            ),
            (
                "cargo fmt --all -- --config newline_style=Unix",
                CargoVerificationKind::Format,
            ),
            (
                "cargo test -p gaviero-core native_edits -- --nocapture",
                CargoVerificationKind::Test,
            ),
            (
                "cargo +nightly test --workspace --no-run",
                CargoVerificationKind::Test,
            ),
        ];

        for (command, expected_kind) in cases {
            let request = command_request(serde_json::json!(command), dir.path());
            let parsed = parse_cargo_verification_request(&request, &review).unwrap();
            assert_eq!(parsed.kind, expected_kind, "{command}");
            assert_eq!(parsed.cwd, dir.path());
        }

        let argv_request = command_request(
            serde_json::json!(["cargo.exe", "test", "-p", "gaviero-core"]),
            dir.path(),
        );
        assert_eq!(
            parse_cargo_verification_request(&argv_request, &review)
                .unwrap()
                .kind,
            CargoVerificationKind::Test
        );
    }

    #[test]
    fn windows_powershell_cargo_transport_wrapper_is_approved() {
        let dir = tempfile::tempdir().unwrap();
        let review = review_context(dir.path(), test_write_gate());

        for executable in [
            "pwsh.exe",
            r#"C:\Program Files\PowerShell\7\pwsh.exe"#,
            "powershell.exe",
        ] {
            let request = command_request(
                serde_json::json!([executable, "-Command", "cargo build --release"]),
                dir.path(),
            );
            assert_eq!(
                parse_cargo_verification_request(&request, &review)
                    .unwrap()
                    .kind,
                CargoVerificationKind::Build
            );
        }

        let captured_request = command_request(
            serde_json::json!(
                r#""C:\Program Files\PowerShell\7\pwsh.exe" -Command 'cargo build --release'"#
            ),
            dir.path(),
        );
        assert_eq!(
            parse_cargo_verification_request(&captured_request, &review)
                .unwrap()
                .kind,
            CargoVerificationKind::Build
        );
    }

    #[test]
    fn unsafe_powershell_wrappers_are_declined() {
        let dir = tempfile::tempdir().unwrap();
        let review = review_context(dir.path(), test_write_gate());

        for command in [
            serde_json::json!(["pwsh.exe", "-Command", "cargo test; Remove-Item source.rs"]),
            serde_json::json!(["pwsh.exe", "-NoProfile", "-Command", "cargo test"]),
            serde_json::json!(["pwsh.exe", "-Command", "git status"]),
        ] {
            let request = command_request(command, dir.path());
            assert!(parse_cargo_verification_request(&request, &review).is_err());
        }
    }

    #[test]
    fn composed_or_unrelated_commands_are_declined() {
        let dir = tempfile::tempdir().unwrap();
        let review = review_context(dir.path(), test_write_gate());

        for command in [
            "cargo test; Remove-Item source.rs",
            "cargo test && git clean -fdx",
            "cargo fmt | Out-File result.txt",
            "cargo run",
            "rustfmt src/lib.rs",
            "pwsh -Command cargo test",
            "CARGO_TARGET_DIR=target cargo test",
            "cargo --config net.retry=1 test",
            "cargo test --target-dir C:\\outside",
        ] {
            let request = command_request(serde_json::json!(command), dir.path());
            assert!(
                parse_cargo_verification_request(&request, &review).is_err(),
                "{command}"
            );
        }
    }

    #[test]
    fn command_network_and_extra_permission_escalations_are_declined() {
        let dir = tempfile::tempdir().unwrap();
        let review = review_context(dir.path(), test_write_gate());

        let mut network = command_request(serde_json::json!("cargo test"), dir.path());
        network["params"]["networkApprovalContext"] =
            serde_json::json!({ "host": "example.com", "protocol": "https" });
        assert!(parse_cargo_verification_request(&network, &review).is_err());

        let outside = if cfg!(windows) { "C:\\outside" } else { "/outside" };
        let mut extra = command_request(serde_json::json!("cargo test"), dir.path());
        extra["params"]["additionalPermissions"] =
            serde_json::json!({ "writableRoots": [outside] });
        assert!(parse_cargo_verification_request(&extra, &review).is_err());
    }

    #[test]
    fn workspace_write_permissions_are_approved_in_current_and_legacy_shapes() {
        let dir = tempfile::tempdir().unwrap();
        let review = review_context(dir.path(), test_write_gate());
        let root = dir.path().to_string_lossy();

        for permissions in [
            serde_json::json!({ "fileSystem": { "write": [root.as_ref()] } }),
            serde_json::json!({ "writableRoots": [root.as_ref()] }),
        ] {
            let mut request =
                command_request(serde_json::json!("cargo build --release"), dir.path());
            request["params"]["additionalPermissions"] = permissions;
            assert!(parse_cargo_verification_request(&request, &review).is_ok());
        }
    }

    #[test]
    fn network_and_unknown_additional_permissions_are_declined() {
        let dir = tempfile::tempdir().unwrap();
        let review = review_context(dir.path(), test_write_gate());

        for permissions in [
            serde_json::json!({ "network": { "enabled": true } }),
            serde_json::json!({ "fileSystem": { "read": [dir.path()] } }),
            serde_json::json!({ "unknownCapability": true }),
        ] {
            let mut request = command_request(serde_json::json!("cargo test"), dir.path());
            request["params"]["additionalPermissions"] = permissions;
            assert!(parse_cargo_verification_request(&request, &review).is_err());
        }
    }

    #[test]
    fn cargo_manifest_must_stay_inside_workspace_roots() {
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let inside_manifest = workspace.path().join("Cargo.toml");
        let outside_manifest = outside.path().join("Cargo.toml");
        std::fs::write(
            &inside_manifest,
            "[package]\nname='inside'\nversion='0.1.0'\n",
        )
        .unwrap();
        std::fs::write(
            &outside_manifest,
            "[package]\nname='outside'\nversion='0.1.0'\n",
        )
        .unwrap();

        let review = review_context(workspace.path(), test_write_gate());
        let inside = command_request(
            serde_json::json!(format!(
                "cargo test --manifest-path={}",
                inside_manifest.display()
            )),
            workspace.path(),
        );
        assert!(parse_cargo_verification_request(&inside, &review).is_ok());

        let outside = command_request(
            serde_json::json!(format!(
                "cargo test --manifest-path={}",
                outside_manifest.display()
            )),
            workspace.path(),
        );
        assert!(parse_cargo_verification_request(&outside, &review).is_err());
    }

    #[test]
    fn formatter_snapshot_scan_excludes_build_and_internal_directories() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("src/lib.rs");
        let nested = dir.path().join("crates/example/src/main.rs");
        let target = dir.path().join("target/generated.rs");
        let git = dir.path().join(".git/internal.rs");
        let gaviero = dir.path().join(".gaviero/worktrees/other/src/lib.rs");
        let node_modules = dir.path().join("node_modules/package/index.rs");

        for path in [&source, &nested, &target, &git, &gaviero, &node_modules] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "fn main() {}\n").unwrap();
        }

        let sources = collect_rust_sources(&[dir.path().to_path_buf()]).unwrap();
        assert_eq!(sources, vec![nested, source]);
    }

    #[test]
    fn parse_agent_message_and_reasoning_deltas() {
        let (events, done) = parse(
            r#"{"method":"item/agentMessage/delta","params":{"itemId":"i1","delta":"hello"}}"#,
        );
        assert_eq!(events, vec![UnifiedStreamEvent::TextDelta("hello".into())]);
        assert!(!done);

        let (events, done) = parse(
            r#"{"method":"item/reasoningMessage/delta","params":{"itemId":"i2","delta":"thinking"}}"#,
        );
        assert_eq!(
            events,
            vec![UnifiedStreamEvent::ThinkingDelta("thinking".into())]
        );
        assert!(!done);
    }

    #[test]
    fn parse_command_and_file_change_lifecycles() {
        let (events, _) = parse(
            r#"{"method":"item/started","params":{"item":{"type":"commandExecution","id":"cmd1","command":"ls"}}}"#,
        );
        assert_eq!(
            events,
            vec![UnifiedStreamEvent::ToolCallStart {
                id: "cmd1".into(),
                name: "Bash".into(),
                args: serde_json::json!({ "command": "ls" }),
            }]
        );

        let file_line = r#"{"method":"item/started","params":{"item":{"type":"fileChange","id":"edit1","status":"inProgress","changes":[{"path":"src/lib.rs","kind":{"type":"update"},"diff":"@@ -1 +1 @@"}]}}}"#;
        let (events, _) = parse(file_line);
        assert!(matches!(
            &events[0],
            UnifiedStreamEvent::ToolCallStart { id, name, .. }
                if id == "edit1" && name == "Edit"
        ));

        let (events, _) = parse(
            r#"{"method":"item/completed","params":{"item":{"type":"fileChange","id":"edit1","status":"completed","changes":[]}}}"#,
        );
        assert_eq!(
            events,
            vec![UnifiedStreamEvent::ToolCallEnd { id: "edit1".into() }]
        );
    }

    /// Recorded from codex 0.153.4 (fields trimmed).
    #[test]
    fn parse_collab_tool_call_lifecycle() {
        let (events, _) = parse(
            r#"{"method":"item/started","params":{"threadId":"P","item":{"type":"collabAgentToolCall","id":"call_w","tool":"spawnAgent","status":"inProgress","senderThreadId":"P","receiverThreadIds":[],"prompt":"Reply with the word PONG.","agentsStates":{}}}}"#,
        );
        assert!(matches!(
            &events[0],
            UnifiedStreamEvent::ToolCallStart { id, name, args }
                if id == "call_w" && name == "Task"
                    && args["description"] == "spawnAgent: Reply with the word PONG."
        ));
        let (events, _) = parse(
            r#"{"method":"item/completed","params":{"threadId":"P","item":{"type":"collabAgentToolCall","id":"call_w","tool":"wait","status":"completed","senderThreadId":"P","receiverThreadIds":[],"agentsStates":{}}}}"#,
        );
        assert_eq!(
            events,
            vec![UnifiedStreamEvent::ToolCallEnd {
                id: "call_w".into()
            }]
        );
        // The agent itself is tracked as a background task, not a tool call.
        let (events, _) = parse(
            r#"{"method":"item/started","params":{"threadId":"P","item":{"type":"subAgentActivity","id":"call_s","kind":"started","agentThreadId":"C","agentPath":"/root/pong"}}}"#,
        );
        assert!(events.is_empty());
    }

    #[derive(Default)]
    struct BgLog {
        started: Vec<(String, String)>,
        finished: Vec<(String, String)>,
    }

    struct BgRecorder(std::sync::Mutex<BgLog>);

    impl AcpObserver for BgRecorder {
        fn on_stream_chunk(&self, _text: &str) {}
        fn on_tool_call_started(&self, _tool_name: &str) {}
        fn on_streaming_status(&self, _status: &str) {}
        fn on_message_complete(&self, _role: &str, _content: &str) {}
        fn on_proposal_deferred(&self, _: &Path, _: Option<&str>, _: &str) {}
        fn on_background_task_started(&self, task_id: &str, description: &str) {
            let mut log = self.0.lock().unwrap();
            log.started.push((task_id.into(), description.into()));
        }
        fn on_background_task_finished(&self, task_id: &str, status: &str, _summary: &str) {
            let mut log = self.0.lock().unwrap();
            log.finished.push((task_id.into(), status.into()));
        }
    }

    /// Recorded from codex 0.153.4 with `multi_agent` on (fields trimmed):
    /// the sub-agent runs on its own thread `C` over the same connection.
    /// Its `turn/completed` used to end the parent's turn and its deltas
    /// streamed into the parent's answer; the agent was never listed.
    #[tokio::test]
    async fn a_sub_agent_thread_neither_ends_nor_streams_into_the_parent_turn() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Arc::new(BgRecorder(std::sync::Mutex::new(BgLog::default())));
        let mut review = review_context(dir.path(), test_write_gate());
        review.observer = recorder.clone();
        let (tx, mut rx) = mpsc::channel(64);
        let active_turn: SharedActiveTurn = Arc::new(Mutex::new(Some(ActiveTurn::new(tx))));
        let stdin: WeakStdin = Weak::new();

        let lines = [
            r#"{"method":"item/started","params":{"threadId":"P","turnId":"tp","item":{"type":"subAgentActivity","id":"call_s","kind":"started","agentThreadId":"C","agentPath":"/root/pong"}}}"#,
            r#"{"method":"item/completed","params":{"threadId":"P","turnId":"tp","item":{"type":"subAgentActivity","id":"call_s","kind":"started","agentThreadId":"C","agentPath":"/root/pong"}}}"#,
            r#"{"method":"turn/started","params":{"threadId":"C","turn":{"id":"tc","items":[],"status":"inProgress"}}}"#,
            r#"{"method":"item/started","params":{"threadId":"P","turnId":"tp","item":{"type":"collabAgentToolCall","id":"call_w","tool":"wait","status":"inProgress","senderThreadId":"P","receiverThreadIds":[],"agentsStates":{}}}}"#,
            r#"{"method":"item/agentMessage/delta","params":{"threadId":"C","turnId":"tc","itemId":"m1","delta":"PONG"}}"#,
            r#"{"method":"thread/tokenUsage/updated","params":{"threadId":"C","turnId":"tc","tokenUsage":{"total":{"totalTokens":14607}}}}"#,
            r#"{"method":"item/started","params":{"threadId":"P","turnId":"tp","item":{"type":"subAgentActivity","id":"subagent-completed-tc","kind":"completed","agentThreadId":"C","agentPath":"/root/pong"}}}"#,
            r#"{"method":"turn/completed","params":{"threadId":"C","turn":{"id":"tc","items":[],"status":"completed"}}}"#,
        ];
        for line in lines {
            route_app_server_line(line, "P", &stdin, &active_turn, &review)
                .await
                .unwrap();
        }
        assert!(
            active_turn.lock().await.is_some(),
            "the sub-agent's turn/completed must not end the parent's turn"
        );
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event.unwrap());
        }
        assert_eq!(
            events,
            vec![UnifiedStreamEvent::ToolCallStart {
                id: "call_w".into(),
                name: "Task".into(),
                args: serde_json::json!({ "description": "wait" }),
            }],
            "no sub-agent text or Done may reach the parent stream"
        );
        {
            let log = recorder.0.lock().unwrap();
            assert_eq!(log.started, vec![("C".into(), "sub-agent pong".into())]);
            assert_eq!(log.finished, vec![("C".into(), "completed".into())]);
        }

        let parent_done = r#"{"method":"turn/completed","params":{"threadId":"P","turn":{"id":"tp","items":[],"status":"completed"}}}"#;
        route_app_server_line(parent_done, "P", &stdin, &active_turn, &review)
            .await
            .unwrap();
        assert!(active_turn.lock().await.is_none());
        let mut tail = Vec::new();
        while let Ok(event) = rx.try_recv() {
            tail.push(event.unwrap());
        }
        assert_eq!(
            tail.last(),
            Some(&UnifiedStreamEvent::Done(StopReason::EndTurn))
        );
    }

    /// A sub-agent still running when the parent's turn ends lives on in
    /// the app-server: it is reported as detached, not killed.
    #[tokio::test]
    async fn an_unawaited_sub_agent_is_reported_detached() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Arc::new(BgRecorder(std::sync::Mutex::new(BgLog::default())));
        let mut review = review_context(dir.path(), test_write_gate());
        review.observer = recorder.clone();
        let (tx, _rx) = mpsc::channel(64);
        let active_turn: SharedActiveTurn = Arc::new(Mutex::new(Some(ActiveTurn::new(tx))));
        let stdin: WeakStdin = Weak::new();
        for line in [
            r#"{"method":"item/started","params":{"threadId":"P","item":{"type":"subAgentActivity","id":"call_s","kind":"started","agentThreadId":"C","agentPath":"/root/scan"}}}"#,
            r#"{"method":"turn/completed","params":{"threadId":"P","turn":{"id":"tp","items":[],"status":"completed"}}}"#,
        ] {
            route_app_server_line(line, "P", &stdin, &active_turn, &review)
                .await
                .unwrap();
        }
        let log = recorder.0.lock().unwrap();
        assert_eq!(log.finished, vec![("C".into(), "detached".into())]);
    }

    #[test]
    fn approvals_from_a_sub_agent_thread_are_not_foreign() {
        let request = serde_json::json!({
            "method": "item/commandExecution/requestApproval",
            "id": 9,
            "params": { "threadId": "C", "itemId": "x" }
        });
        assert!(!is_child_thread_notification(&request, "P"));
        let note = serde_json::json!({ "method": "turn/completed", "params": { "threadId": "C" } });
        assert!(is_child_thread_notification(&note, "P"));
        assert!(!is_child_thread_notification(&note, "C"));
        assert!(!is_child_thread_notification(&note, "unknown"));
    }

    #[test]
    fn parse_command_output_delta_decodes_base64() {
        let encoded = base64::engine::general_purpose::STANDARD.encode("ls\n");
        let line = format!(
            r#"{{"method":"item/commandExecution/outputDelta","params":{{"itemId":"cmd1","deltaBase64":"{encoded}"}}}}"#
        );
        let (events, done) = parse(&line);
        assert!(!done);
        assert_eq!(
            events,
            vec![UnifiedStreamEvent::ToolCallDelta {
                id: "cmd1".into(),
                args_chunk: "ls\n".into(),
            }]
        );
    }

    #[test]
    fn parse_turn_completion() {
        let (events, done) = parse(
            r#"{"method":"turn/completed","params":{"turn":{"id":"t1","status":"completed","tokenUsage":{"inputTokens":10,"outputTokens":5}}}}"#,
        );
        assert!(done);
        assert!(matches!(
            &events[0],
            UnifiedStreamEvent::Usage(usage)
                if usage.input_tokens == 10 && usage.output_tokens == 5
        ));
        assert_eq!(events[1], UnifiedStreamEvent::Done(StopReason::EndTurn));

        let (events, done) = parse(
            r#"{"method":"turn/completed","params":{"turn":{"status":"failed","error":{"message":"context exceeded"}}}}"#,
        );
        assert!(done);
        assert_eq!(
            events,
            vec![
                UnifiedStreamEvent::Error("context exceeded".into()),
                UnifiedStreamEvent::Done(StopReason::Error),
            ]
        );
    }

    #[test]
    fn rpc_serializers_match_protocol() {
        let request = rpc_request("initialize", 1, client_info_params());
        let request: serde_json::Value = serde_json::from_str(request.trim()).unwrap();
        assert_eq!(request["method"], "initialize");
        assert_eq!(request["id"], 1);

        let response = rpc_response(
            &serde_json::json!(7),
            serde_json::json!({"decision":"accept"}),
        );
        let response: serde_json::Value = serde_json::from_str(response.trim()).unwrap();
        assert_eq!(response["id"], 7);
        assert_eq!(response["result"]["decision"], "accept");
        assert!(response.get("method").is_none());
    }

    /// Codex's `ClientInfo` schema marks `name` and `version` as required;
    /// dropping either makes `initialize` fail with `-32600 Invalid request`.
    #[test]
    fn initialize_params_carry_required_client_info() {
        let params = client_info_params();
        assert_eq!(params["clientInfo"]["name"], "gaviero");
        assert_eq!(params["clientInfo"]["version"], env!("CARGO_PKG_VERSION"));
        assert!(
            params["clientInfo"]["version"]
                .as_str()
                .is_some_and(|v| !v.is_empty())
        );
    }

    #[test]
    fn path_resolution_rejects_workspace_escape() {
        let dir = tempfile::tempdir().unwrap();
        let review = review_context(dir.path(), test_write_gate());
        assert!(resolve_allowed_path("../outside.txt", &review).is_err());
    }

    #[tokio::test]
    async fn host_capture_leaves_native_edits_on_disk_without_proposals() {
        let dir = tempfile::tempdir().unwrap();
        let changed = dir.path().join("changed.txt");
        tokio::fs::write(&changed, "before\n").await.unwrap();
        let gate = test_write_gate();
        let mut review = review_context(dir.path(), gate.clone());
        review.host_capture = true;

        let mut snapshot = TurnSnapshot::default();
        snapshot.capture_before_write(&changed).await.unwrap();
        tokio::fs::write(&changed, "after\n").await.unwrap();
        finalize_native_edits(&review, snapshot).await.unwrap();

        assert_eq!(
            tokio::fs::read_to_string(&changed).await.unwrap(),
            "after\n"
        );
        assert!(gate.lock().await.pending_proposals().is_empty());
        assert!(gate.lock().await.active_proposal_ids().is_empty());
    }

    #[tokio::test]
    async fn native_edits_are_reverted_and_become_review_proposals() {
        let dir = tempfile::tempdir().unwrap();
        let changed = dir.path().join("changed.txt");
        let created = dir.path().join("created.txt");
        let deleted = dir.path().join("deleted.txt");
        tokio::fs::write(&changed, "before\n").await.unwrap();
        tokio::fs::write(&deleted, "remove me\n").await.unwrap();

        let gate = test_write_gate();
        let review = review_context(dir.path(), gate.clone());

        let mut snapshot = TurnSnapshot::default();
        snapshot.capture_before_write(&changed).await.unwrap();
        snapshot.capture_before_write(&created).await.unwrap();
        snapshot.capture_before_write(&deleted).await.unwrap();

        tokio::fs::write(&changed, "after\n").await.unwrap();
        tokio::fs::write(&created, "new\n").await.unwrap();
        tokio::fs::remove_file(&deleted).await.unwrap();

        finalize_native_edits(&review, snapshot).await.unwrap();

        assert_eq!(
            tokio::fs::read_to_string(&changed).await.unwrap(),
            "before\n"
        );
        assert!(!created.exists());
        assert_eq!(
            tokio::fs::read_to_string(&deleted).await.unwrap(),
            "remove me\n"
        );

        // Interactive is the mode the TUI runs the gate in, so proposals land
        // in the active map. `pending_proposals()` reads the deferred queue and
        // is empty here by construction.
        let gate = gate.lock().await;
        assert_eq!(gate.active_proposal_ids().len(), 3);

        let changed_proposal = gate.proposal_for_path(&changed).unwrap();
        assert_eq!(changed_proposal.proposed_content, "after\n");
        assert!(!changed_proposal.is_deletion);

        let created_proposal = gate.proposal_for_path(&created).unwrap();
        assert_eq!(created_proposal.proposed_content, "new\n");
        assert!(!created_proposal.is_deletion);

        let deleted_proposal = gate.proposal_for_path(&deleted).unwrap();
        assert!(deleted_proposal.is_deletion);
        assert_eq!(deleted_proposal.original_content, "remove me\n");
    }

    #[tokio::test]
    async fn formatter_changes_join_the_transactional_review() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("src/lib.rs");
        tokio::fs::create_dir_all(source.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&source, "fn before() {}\n").await.unwrap();

        let gate = test_write_gate();
        let review = review_context(dir.path(), gate.clone());
        let (tx, _rx) = mpsc::channel(1);
        let active_turn = Arc::new(Mutex::new(Some(ActiveTurn::new(tx))));

        capture_rust_sources_before_format(&active_turn, &review)
            .await
            .unwrap();
        tokio::fs::write(&source, "fn after() {}\n").await.unwrap();

        let active = active_turn.lock().await.take().unwrap();
        finalize_native_edits(&review, active.snapshot)
            .await
            .unwrap();

        assert_eq!(
            tokio::fs::read_to_string(&source).await.unwrap(),
            "fn before() {}\n"
        );
        let gate = gate.lock().await;
        assert_eq!(gate.active_proposal_ids().len(), 1);
        let proposal = gate.proposal_for_path(&source).unwrap();
        assert_eq!(proposal.proposed_content, "fn after() {}\n");
    }

    #[tokio::test]
    async fn restricted_tool_surface_declines_all_commands() {
        let dir = tempfile::tempdir().unwrap();
        let mut review = review_context(dir.path(), test_write_gate());
        review.tool_surface = AgentToolSurface::restricted_no_bash();
        let (tx, _rx) = mpsc::channel(1);
        let active_turn = Arc::new(Mutex::new(Some(ActiveTurn::new(tx))));
        let request = command_request(serde_json::json!("cargo test"), dir.path());
        assert!(
            !command_execution_is_safe_to_approve(&request, &active_turn, &review).await,
            "Bash off the surface must decline even cargo verification"
        );
    }

    #[tokio::test]
    async fn workspace_flutter_allowlist_controls_command_approval() {
        use crate::acp::session::AgentOptions;
        use crate::agent_session::tool_agent::policy::ToolPolicy;
        use crate::workspace::Workspace;

        let dir = tempfile::tempdir().unwrap();
        let member = dir.path().join("member");
        std::fs::create_dir_all(member.join(".gaviero")).unwrap();
        std::fs::create_dir_all(dir.path().join(".gaviero")).unwrap();
        std::fs::write(
            member.join(".gaviero/settings.json"),
            r#"{"agent.permissions.bash.denylist":["flutter"]}"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join(".gaviero/settings.json"),
            r#"{"agent.permissions.bash.allowlist":["flutter"],"agent.permissions.bash.denylist":[],"agent.approvedTools":[]}"#,
        )
        .unwrap();
        let workspace_path = dir.path().join("test.gaviero-workspace");
        std::fs::write(
            &workspace_path,
            r#"{"folders":[{"path":"member"}],"settings":{"agent.permissions.bash.denylist":["flutter"]}}"#,
        )
        .unwrap();
        let workspace = Workspace::load(&workspace_path).unwrap();
        let options = AgentOptions {
            available_tools: Some(vec!["Bash".into()]),
            tool_policy: Some(ToolPolicy::from_workspace(&workspace, Some(&member))),
            ..AgentOptions::default()
        };
        let mut review = review_context(&member, test_write_gate());
        review.tool_surface = AgentToolSurface::from_agent_options(&options, &member);
        let (tx, _rx) = mpsc::channel(1);
        let active_turn = Arc::new(Mutex::new(Some(ActiveTurn::new(tx))));
        for command in [
            "flutter pub get",
            "flutter analyze",
            "flutter test",
            "flutter build apk --debug",
        ] {
            let request = command_request(serde_json::json!(command), &member);
            assert!(command_execution_is_safe_to_approve(&request, &active_turn, &review).await);
        }
    }

    #[tokio::test]
    async fn approved_bash_allows_non_denied_commands() {
        let dir = tempfile::tempdir().unwrap();
        let mut review = review_context(dir.path(), test_write_gate());
        review.tool_surface = AgentToolSurface::full_bash_approved();
        let (tx, _rx) = mpsc::channel(1);
        let active_turn = Arc::new(Mutex::new(Some(ActiveTurn::new(tx))));
        let allowed = command_request(serde_json::json!("git status"), dir.path());
        assert!(command_execution_is_safe_to_approve(&allowed, &active_turn, &review).await);
        let denied = command_request(
            serde_json::json!("git push --force origin main"),
            dir.path(),
        );
        assert!(!command_execution_is_safe_to_approve(&denied, &active_turn, &review).await);
    }

    fn file_change_item(method: &str, item_id: &str, path: &Path) -> serde_json::Value {
        serde_json::json!({
            "method": method,
            "params": {
                "item": {
                    "id": item_id,
                    "type": "fileChange",
                    "changes": [{ "path": path.to_string_lossy(), "kind": { "type": "update" } }],
                }
            }
        })
    }

    #[tokio::test]
    async fn item_completed_file_change_reports_files_written() {
        use crate::observer::test_support::FilesWrittenRecorder;
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("lib.rs");
        tokio::fs::write(&source, "one\n").await.unwrap();
        let recorder = Arc::new(FilesWrittenRecorder::default());
        let mut review = review_context(dir.path(), test_write_gate());
        review.host_capture = true;
        review.observer = recorder.clone();
        let (tx, _rx) = mpsc::channel(1);
        let active_turn = Arc::new(Mutex::new(Some(ActiveTurn::new(tx))));

        capture_file_change_start(
            &file_change_item("item/started", "file-1", &source),
            &active_turn,
            &review,
        )
        .await;
        assert!(recorder.writes().is_empty(), "nothing is written at start");
        tokio::fs::write(&source, "two\n").await.unwrap();
        refresh_file_change_baseline(
            &file_change_item("item/completed", "file-1", &source),
            &active_turn,
            &review,
        )
        .await;
        let writes = recorder.writes();
        assert_eq!(writes.len(), 1, "{writes:?}");
        assert!(writes[0].path.ends_with("lib.rs"), "{writes:?}");
        assert_eq!(writes[0].before, crate::write_claims::Before::Unknown);
    }

    #[tokio::test]
    async fn repeated_edits_to_one_file_stay_approved() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("lib.rs");
        tokio::fs::write(&source, "one\n").await.unwrap();

        let review = review_context(dir.path(), test_write_gate());
        let (tx, _rx) = mpsc::channel(1);
        let active_turn = Arc::new(Mutex::new(Some(ActiveTurn::new(tx))));

        let first = file_change_item("item/started", "file-1", &source);
        capture_file_change_start(&first, &active_turn, &review).await;
        assert!(file_change_is_safe_to_approve("file-1", &active_turn, &review).await);

        // Codex applies the approved patch, then completes the item.
        tokio::fs::write(&source, "two\n").await.unwrap();
        refresh_file_change_baseline(
            &file_change_item("item/completed", "file-1", &source),
            &active_turn,
            &review,
        )
        .await;

        let second = file_change_item("item/started", "file-2", &source);
        capture_file_change_start(&second, &active_turn, &review).await;
        assert!(
            file_change_is_safe_to_approve("file-2", &active_turn, &review).await,
            "a second patch on a file Codex already edited must not read as foreign drift"
        );

        // Even without an `item/completed`, an approved path keeps its edits.
        tokio::fs::write(&source, "three\n").await.unwrap();
        let third = file_change_item("item/started", "file-3", &source);
        capture_file_change_start(&third, &active_turn, &review).await;
        assert!(file_change_is_safe_to_approve("file-3", &active_turn, &review).await);

        // The proposal still diffs against the turn-start content.
        let active = active_turn.lock().await.take().unwrap();
        assert_eq!(
            active.snapshot.original(&source).cloned().unwrap_or(None),
            Some("one\n".to_string())
        );
    }

    #[tokio::test]
    async fn foreign_write_before_first_approval_is_declined() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("lib.rs");
        tokio::fs::write(&source, "one\n").await.unwrap();

        let review = review_context(dir.path(), test_write_gate());
        let (tx, _rx) = mpsc::channel(1);
        let active_turn = Arc::new(Mutex::new(Some(ActiveTurn::new(tx))));

        let started = file_change_item("item/started", "file-1", &source);
        capture_file_change_start(&started, &active_turn, &review).await;
        tokio::fs::write(&source, "concurrent\n").await.unwrap();

        assert!(
            !file_change_is_safe_to_approve("file-1", &active_turn, &review).await,
            "drift on a path Codex has not been authorised to write must still decline"
        );
    }

    #[tokio::test]
    async fn unattended_fallback_still_approves_cargo_test() {
        use crate::agent_session::tool_agent::policy::ScriptingObserver;

        let dir = tempfile::tempdir().unwrap();
        let mut review = review_context(dir.path(), test_write_gate());
        let observer = Arc::new(ScriptingObserver {
            allow: false,
            prompted: std::sync::Mutex::new(vec![]),
        });
        review.observer = observer.clone();
        let (tx, _rx) = mpsc::channel(1);
        let active_turn = Arc::new(Mutex::new(Some(ActiveTurn::new(tx))));

        // Cargo verification keeps its prompt-free lane.
        let request = command_request(serde_json::json!("cargo test"), dir.path());
        assert!(command_execution_is_safe_to_approve(&request, &active_turn, &review).await);
        assert!(observer.prompted.lock().unwrap().is_empty());

        // Anything else asks the user; a deny declines the command.
        let other = command_request(serde_json::json!("git status"), dir.path());
        assert!(!command_execution_is_safe_to_approve(&other, &active_turn, &review).await);
        assert_eq!(
            observer.prompted.lock().unwrap().as_slice(),
            ["Bash:git status"]
        );
    }

    #[tokio::test]
    async fn unattended_fallback_prompts_and_honours_user_allow() {
        use crate::agent_session::tool_agent::policy::ScriptingObserver;

        let dir = tempfile::tempdir().unwrap();
        let mut review = review_context(dir.path(), test_write_gate());
        let observer = Arc::new(ScriptingObserver {
            allow: true,
            prompted: std::sync::Mutex::new(vec![]),
        });
        review.observer = observer.clone();
        let (tx, _rx) = mpsc::channel(1);
        let active_turn = Arc::new(Mutex::new(Some(ActiveTurn::new(tx))));

        let request = command_request(serde_json::json!("npm install"), dir.path());
        assert!(command_execution_is_safe_to_approve(&request, &active_turn, &review).await);
        assert_eq!(
            observer.prompted.lock().unwrap().as_slice(),
            ["Bash:npm install"]
        );

        // Denylist hits never reach the prompt, even with an allowing user.
        review.tool_surface = AgentToolSurface::full_bash_approved();
        let denied = command_request(
            serde_json::json!("git push --force origin main"),
            dir.path(),
        );
        assert!(!command_execution_is_safe_to_approve(&denied, &active_turn, &review).await);
        assert_eq!(observer.prompted.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_command_that_writes_elsewhere_asks_under_its_own_name() {
        use crate::agent_session::tool_agent::policy::ScriptingObserver;

        let dir = tempfile::tempdir().unwrap();
        let (ws, scratch) = crate::agent_guard::write_rail::tests::rail_layout(dir.path());
        let mut review = review_context(&ws, test_write_gate());
        review.tool_surface = AgentToolSurface::full_bash_approved();
        review.writes = WriteRail::resolve(&ws, &[] as &[PathBuf], true);
        let observer = Arc::new(ScriptingObserver {
            allow: true,
            prompted: std::sync::Mutex::new(vec![]),
        });
        review.observer = observer.clone();
        let (tx, _rx) = mpsc::channel(1);
        let active_turn = Arc::new(Mutex::new(Some(ActiveTurn::new(tx))));

        let in_scratch = format!("touch {}", scratch.join("a").display());
        let request = command_request(serde_json::json!(in_scratch), &ws);
        assert!(command_execution_is_safe_to_approve(&request, &active_turn, &review).await);
        assert!(observer.prompted.lock().unwrap().is_empty());

        // The form Codex sends a command in.
        let outside = serde_json::json!("/bin/bash -lc 'touch ../other/a'");
        let request = command_request(outside, &ws);
        assert!(command_execution_is_safe_to_approve(&request, &active_turn, &review).await);
        let asked = observer.prompted.lock().unwrap().clone();
        assert_eq!(asked.len(), 1);
        assert!(asked[0].starts_with(write_rail::OUTSIDE_WRITE_TOOL_NAME), "{asked:?}");

        // Nobody to ask: declined.
        review.writes = WriteRail::resolve(&ws, &[] as &[PathBuf], false);
        assert!(!command_execution_is_safe_to_approve(&request, &active_turn, &review).await);
        assert_eq!(observer.prompted.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn unattended_fallback_never_prompts_for_network_escalation() {
        use crate::agent_session::tool_agent::policy::ScriptingObserver;

        let dir = tempfile::tempdir().unwrap();
        let mut review = review_context(dir.path(), test_write_gate());
        let observer = Arc::new(ScriptingObserver {
            allow: true,
            prompted: std::sync::Mutex::new(vec![]),
        });
        review.observer = observer.clone();
        let (tx, _rx) = mpsc::channel(1);
        let active_turn = Arc::new(Mutex::new(Some(ActiveTurn::new(tx))));

        let mut network = command_request(serde_json::json!("npm install"), dir.path());
        network["params"]["networkApprovalContext"] =
            serde_json::json!({ "host": "example.com", "protocol": "https" });
        assert!(!command_execution_is_safe_to_approve(&network, &active_turn, &review).await);
        assert!(observer.prompted.lock().unwrap().is_empty());

        // No active turn → declined without a prompt either.
        let idle: SharedActiveTurn = Arc::new(Mutex::new(None));
        let request = command_request(serde_json::json!("npm install"), dir.path());
        assert!(!command_execution_is_safe_to_approve(&request, &idle, &review).await);
        assert!(observer.prompted.lock().unwrap().is_empty());
    }
}
