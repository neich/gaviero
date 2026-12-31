//! Claude session (V9 §11 M6).
//!
//! `ClaudeSession` drives the Claude subprocess lifecycle directly,
//! extracted from `acp/client.rs::AcpPipeline::send_prompt_via_claude`.
//! Resume is driven via `ContinuityHandle::ClaudeSessionId` stored on
//! the struct, making this the first provider to own its continuity state
//! entirely within the `AgentSession` boundary.
//!
//! **Lifecycle (V9 §11 M6):** `ClaudeSession` is created once per turn by
//! `registry::create_session` and torn down when `send_turn` resolves.
//! `AcpSession` (subprocess handle) is created inside `send_turn` and torn
//! down before it returns — subprocess lifecycle is per-turn, not per-session.
//! A future milestone (M9+) may persist the handle across turns for warm-start
//! semantics; nothing in M6 blocks that.
//!
//! **Stream contract (M6):** `send_turn` returns an empty stream. All events
//! flow through the `AcpObserver` injected at construction. The stream return
//! type satisfies the `AgentSession` trait; a later milestone migrates the
//! TUI to consume the stream directly.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use anyhow::Result;
use futures::Stream;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::acp::client::{
    PROCESS_WAIT_TIMEOUT, STREAM_IDLE_TIMEOUT, format_tool_summary, is_auth_error, propose_delete,
    propose_write,
};
use crate::acp::protocol::{
    StreamEvent, ToolResultInfo, ToolUseInfo, is_background_subagent_tool, subagent_description,
};
use crate::acp::session::{AcpSession, AgentOptions};
use crate::acp::turn::{BG_WAKE_GRACE, TurnCompletion, TurnProgress};
use crate::agent_guard::claude::ReadCheckAnswer;
use crate::agent_guard::write_rail::{self, WriteRail};
use crate::agent_session::tool_agent::policy::ToolPolicy;
use crate::context_planner::{ContinuityHandle, ContinuityMode, ProviderProfile};
use crate::observer::{AcpObserver, ReasoningPart};
use crate::swarm::backend::AgentBackend as _;
use crate::swarm::backend::UnifiedStreamEvent;
use crate::swarm::backend::shared;
use crate::write_gate::WriteGatePipeline;

use super::background::{
    PendingBg, background_command_label, bg_status, finish_all_pending, finish_all_pending_killed,
    finish_pending_bg, register_pending_bg, shell_command_summary,
};
use super::registry::SessionConstruction;
use super::{AgentSession, Turn};

// ── Tool-call pairing ─────────────────────────────────────────────────────────

/// A `tool_use` block still waiting for its `tool_result`.
struct PendingTool {
    name: String,
    input: serde_json::Value,
    summary: String,
    started: std::time::Instant,
}

/// Pairs Claude `tool_use` blocks with their `tool_result`s so the observer
/// receives each call's raw arguments and result through
/// [`AcpObserver::on_tool_call_completed`]. The one-line
/// `on_tool_call_started` summary is emitted by the caller, unchanged.
#[derive(Default)]
struct ToolCallTracker {
    pending: HashMap<String, PendingTool>,
    /// Pending ids in start order, so [`Self::flush`] reports calls in order.
    order: Vec<String>,
}

impl ToolCallTracker {
    /// Remember a started call. Blocks without an id cannot be paired and
    /// stay summary-only.
    fn started(&mut self, tu: &ToolUseInfo, summary: &str) {
        if tu.id.is_empty() {
            return;
        }
        self.order.push(tu.id.clone());
        self.pending.insert(
            tu.id.clone(),
            PendingTool {
                name: tu.name.clone(),
                input: tu.input.clone(),
                summary: summary.to_string(),
                started: std::time::Instant::now(),
            },
        );
    }

    /// Report every pending call answered by `results`, and the files the
    /// successful edit-tool calls among them wrote ([`AcpObserver::on_files_written`];
    /// relative paths are joined to `root`).
    fn completed(&mut self, results: &[ToolResultInfo], observer: &dyn AcpObserver, root: &Path) {
        let mut writes = Vec::new();
        for result in results {
            let Some(p) = self.pending.remove(&result.tool_use_id) else {
                continue;
            };
            self.order.retain(|id| id != &result.tool_use_id);
            if !result.is_error
                && crate::acp::session::HOST_CAPTURED_EDIT_TOOLS.contains(&p.name.as_str())
            {
                let key = if p.name == "NotebookEdit" {
                    "notebook_path"
                } else {
                    "file_path"
                };
                if let Some(fp) = p.input.get(key).and_then(|v| v.as_str()) {
                    let abs = if Path::new(fp).is_absolute() {
                        PathBuf::from(fp)
                    } else {
                        root.join(fp)
                    };
                    writes.push(crate::write_claims::FileWrite::unknown(abs));
                }
            }
            observer.on_tool_call_completed(&crate::observer::ToolCallOutcome {
                name: &p.name,
                tool_use_id: Some(&result.tool_use_id),
                summary: Some(&p.summary),
                input: Some(&p.input),
                output: Some(crate::observer::ToolOutputOutcome::Full {
                    content: &result.content,
                    is_error: result.is_error,
                }),
                duration: Some(p.started.elapsed()),
            });
        }
        if !writes.is_empty() {
            observer.on_files_written(&writes);
        }
    }

    /// Report calls whose result never arrived (turn ended, cancelled, or
    /// the subprocess died) with their arguments and no result.
    fn flush(&mut self, observer: &dyn AcpObserver) {
        for id in std::mem::take(&mut self.order) {
            if let Some(p) = self.pending.remove(&id) {
                observer.on_tool_call_completed(&crate::observer::ToolCallOutcome {
                    name: &p.name,
                    tool_use_id: Some(&id),
                    summary: Some(&p.summary),
                    input: Some(&p.input),
                    output: None,
                    duration: None,
                });
            }
        }
    }
}

// ── ClaudeSession ─────────────────────────────────────────────────────────────

/// M6 `AgentSession` implementation for Claude Code (`claude:` model prefix).
/// Owns the subprocess lifecycle for one turn and drives resume
/// via `ContinuityHandle::ClaudeSessionId` rather than the deprecated
/// `AgentOptions::resume_session_id` field.
pub struct ClaudeSession {
    write_gate: Arc<Mutex<WriteGatePipeline>>,
    observer: Box<dyn AcpObserver>,
    /// Claude model name, stripped of `claude:` prefix.
    claude_model: String,
    workspace_root: PathBuf,
    /// Sibling workspace folders (workspace-mode multi-folder). Forwarded to
    /// the Claude CLI as repeated `--add-dir` flags so the model can
    /// read/write across folders, not just the primary cwd. Empty in
    /// single-folder mode and per-agent swarm worktrees.
    additional_roots: Vec<PathBuf>,
    agent_id: String,
    conv_id: Option<String>,
    effort: String,
    max_tokens: u32,
    auto_approve: bool,
    /// Snapshotted from `AgentOptions::available_tools` at construction
    /// so per-turn spawn doesn't need to re-resolve workspace settings.
    available_tools: Option<Vec<String>>,
    approved_tools: Option<Vec<String>>,
    exposed_tools: Option<Vec<String>>,
    /// `AgentOptions::tool_policy`: the shell policy gaviero applies when it
    /// answers Claude's outside-read checks itself
    /// ([`crate::agent_guard::claude::answer_read_check`]). `None` falls back
    /// to [`ToolPolicy::resolve`] on the workspace root.
    tool_policy: Option<ToolPolicy>,
    /// `AgentOptions::host_capture`: the host records this turn's changes
    /// itself, so tool edits land without the snapshot → revert → propose
    /// round trip below.
    host_capture: bool,
    /// `AgentOptions::session_read_folders`: the conversation's `/add-dir`
    /// grants, forwarded to `AcpSession::spawn` and the system prompt.
    session_read_folders: Vec<PathBuf>,
    /// `AgentOptions::claims`: the turn's writer, which traces the CLI.
    claims: Option<crate::write_claims::ClaimHandle>,
    profile: ProviderProfile,
    /// Resume handle, initialized from `options.resume_session_id` at
    /// construction. M6: set once and used as input to `AcpSession::spawn`
    /// to pass `--resume <id>`. Updated after `send_turn` via the observer
    /// callback (`on_claude_session_started`) rather than in-struct — the
    /// TUI controller remains the authoritative updater in M6.
    handle: Option<ContinuityHandle>,
    /// Host-owned cancellation signal. When fired (e.g. by the TUI's
    /// `cancel_agent`), the streaming loop breaks out, the subprocess is
    /// killed, and the snapshot revert path runs so no half-applied tool
    /// edits remain on disk.
    cancel_token: CancellationToken,
    /// Findings already reported by the post-turn egress scan, so a secret
    /// repeated in every later request of the session warns once.
    egress_seen: std::collections::HashSet<String>,
}

impl ClaudeSession {
    /// Scan the raw request bodies Claude wrote this turn
    /// (`OTEL_LOG_RAW_API_BODIES`, see `acp::session`) and warn about any
    /// secret-looking value that left for the API. Bodies are deleted; only
    /// the index and findings are kept (`crate::egress::bodies`).
    async fn scan_egress_bodies(&mut self) {
        let root = self.workspace_root.clone();
        let dir = crate::egress::claude_body_dir(&root);
        if !crate::egress::capture_claude_bodies(&root) || !dir.is_dir() {
            return;
        }
        let log = root.join(".gaviero").join("egress").join("claude-requests.ndjson");
        let mut seen = std::mem::take(&mut self.egress_seen);
        let scan_root = root.clone();
        let scanned = tokio::task::spawn_blocking(move || {
            let rows = crate::egress::bodies::scan_claude_bodies(&scan_root, &dir, &log, &mut seen);
            (rows, seen)
        })
        .await;
        let Ok((rows, seen)) = scanned else {
            return;
        };
        self.egress_seen = seen;
        // Fixture-like findings (allowlist marker, test file, dummy value)
        // are logged in full but summarised in one line; only unclassified
        // ones get a warning each.
        let mut fixtures: std::collections::BTreeMap<&'static str, usize> =
            std::collections::BTreeMap::new();
        for row in &rows {
            for finding in &row.findings {
                if finding.is_unclassified() {
                    let source = finding
                        .source
                        .as_deref()
                        .map(|s| format!(" (from {s})"))
                        .unwrap_or_default();
                    self.observer.on_egress_warning(&format!(
                        "Egress: a request to Anthropic ({}) contained a value matching '{}'{source}: {}",
                        row.model, finding.rule, finding.excerpt
                    ));
                } else {
                    *fixtures.entry(finding.classification).or_default() += 1;
                }
            }
        }
        if !fixtures.is_empty() {
            let total: usize = fixtures.values().sum();
            let detail: Vec<String> = fixtures.iter().map(|(k, n)| format!("{n} {k}")).collect();
            self.observer.on_egress_warning(&format!(
                "Egress: {total} fixture-like secret value(s) sent to Anthropic ({}) — logged in \
                 .gaviero/egress/claude-requests.ndjson, not shown.",
                detail.join(", ")
            ));
        }
    }

    /// Construct a new `ClaudeSession` from the unified `SessionConstruction`
    /// args. Called exclusively by `registry::create_session` for Claude
    /// providers (`ContinuityMode::NativeResume`).
    pub(super) fn new(args: SessionConstruction) -> Self {
        // Strip provider prefix — `claude:haiku` → `haiku`,
        // bare `sonnet` → `sonnet`.
        let claude_model = args
            .model
            .strip_prefix("claude:")
            .unwrap_or(&args.model)
            .to_string();

        // M6: resume handle sourced from the (deprecated) AgentOptions field.
        // A later milestone wires this from the ledger's `ContinuityHandle`
        // directly; for now the construction path mirrors `LegacyAgentSession`.
        #[allow(deprecated)]
        let handle = args
            .options
            .resume_session_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|id| ContinuityHandle::ClaudeSessionId(id.to_string()));

        let effort = args.options.effort.clone();
        let max_tokens = args.options.max_tokens;
        let auto_approve = args.options.auto_approve;
        let available_tools = args.options.available_tools.clone();
        let approved_tools = args.options.approved_tools.clone();
        let exposed_tools = args.options.exposed_tools.clone();
        let tool_policy = args.options.tool_policy.clone();
        let host_capture = args.options.host_capture;
        let session_read_folders = args.options.session_read_folders.clone();
        let claims = args.options.claims.clone();

        Self {
            write_gate: args.write_gate,
            observer: args.observer,
            claude_model,
            workspace_root: args.workspace_root,
            additional_roots: args.additional_roots,
            agent_id: args.agent_id,
            conv_id: args.conv_id,
            effort,
            max_tokens,
            auto_approve,
            available_tools,
            approved_tools,
            exposed_tools,
            tool_policy,
            host_capture,
            session_read_folders,
            claims,
            profile: args.profile,
            handle,
            cancel_token: args.cancel_token,
            egress_seen: std::collections::HashSet::new(),
        }
    }

    /// Reconstruct the enriched prompt and all legacy inputs from the
    /// structured `Turn`, then run the Claude subprocess loop. This is the
    /// core of the Claude streaming path.
    async fn run_claude_turn(&self, turn: &Turn, resume_session_id: Option<String>) -> Result<()> {
        // ── Reconstruct legacy inputs from Turn ──────────────────────────

        // Enriched prompt: user message FIRST (wrapped in <user_message>),
        // then graph block, then memory block. Placing the user's request at
        // the top (rather than the legacy graph → memory → user-msg order)
        // keeps it inside Claude's default 2000-line Read window when this
        // blob is later spilled to `.gaviero/tmp/prompt-*.md` on
        // bootstrap-heavy first turns. The XML tag gives the agent an
        // unambiguous boundary between the user's request and the injected
        // context that follows.
        // Split FileAttachment into (path, content) text refs vs bare-path
        // image/document attachments. Bare paths used to ride on Claude's
        // `--file` flag, but that flag is for downloading remote file
        // resources (format `file_id:relative_path`); using it for local
        // paths errors out with "Session token required for file downloads".
        // Instead, we mention them inside the user message so Claude calls
        // its `Read` tool (which handles PNG/JPG/GIF/WEBP/SVG natively) and
        // we widen `--add-dir` to include each parent so the tool is
        // allowed to access them.
        let mut file_refs: Vec<(String, String)> = Vec::new();
        let mut file_attachments: Vec<PathBuf> = Vec::new();
        for f in &turn.file_refs {
            match &f.content {
                Some(text) => file_refs.push((f.path.to_string_lossy().into_owned(), text.clone())),
                None => file_attachments.push(f.path.clone()),
            }
        }

        let user_message_with_attachments =
            embed_attachment_refs(&turn.user_message, &file_attachments);

        let mut parts: Vec<String> = Vec::new();
        parts.push(format!(
            "<user_message>\n{}\n</user_message>",
            user_message_with_attachments
        ));
        if let Some(block) = shared::render_graph_block(&turn.graph_selections) {
            parts.push(block);
        }
        if let Some(block) = shared::render_memory_block(&turn.memory_selections) {
            parts.push(block);
        }
        if let Some(block) = shared::render_skill_block(&turn.skill_selections) {
            parts.push(block);
        }
        let enriched_prompt = parts.join("\n\n");

        // Conversation history from replay payload (StatelessReplay only;
        // NativeResume sends empty history because Claude keeps it server-side).
        // In M6 Claude always uses NativeResume, so this is always empty.
        // Kept here so the code is correct if ContinuityMode changes later.
        let conversation_history: Vec<(String, String)> = turn
            .replay_history
            .as_ref()
            .map(|p| {
                p.entries
                    .iter()
                    .map(|(r, c)| (super::role_to_string(*r), c.clone()))
                    .collect()
            })
            .unwrap_or_default();

        // ── M0 instrumentation ────────────────────────────────────────────
        let resume_hint = resume_session_id
            .as_deref()
            .map(|id| !id.is_empty())
            .unwrap_or(false);
        let history_chars: usize = conversation_history
            .iter()
            .map(|(r, c)| r.len() + c.len())
            .sum();
        tracing::info!(
            target: "turn_metrics",
            kind = "chat",
            provider = "claude",
            model = %self.claude_model,
            prompt_chars = enriched_prompt.len(),
            replay_chars = history_chars,
            file_refs_count = file_refs.len(),
            file_attachments_count = file_attachments.len(),
            resume_hint,
            "turn_dispatch"
        );

        // GAVIERO.md: discovered over the workspace folders only (not the
        // attachment parents added to `--add-dir` below). This runs on every
        // turn, so a `/compact`, `/reset` or an edited GAVIERO.md is picked up
        // by the next spawn instead of being frozen into a long-lived session.
        let project_instructions = crate::instructions::ProjectInstructions::discover(
            &self.workspace_root,
            &self.additional_roots,
        );
        let skip_native_instructions = project_instructions
            .as_ref()
            .is_some_and(|found| found.replaces_native);

        // ── Build AgentOptions for AcpSession ────────────────────────────
        let options = {
            #[allow(deprecated)]
            AgentOptions {
                effort: self.effort.clone(),
                max_tokens: self.max_tokens,
                auto_approve: self.auto_approve,
                available_tools: self.available_tools.clone(),
                approved_tools: self.approved_tools.clone(),
                resume_session_id,
                // Keeps a background command alive past the parent's first
                // `result` in auto-approve mode too — see `acp::turn`.
                stdin_prompt: true,
                host_capture: self.host_capture,
                skip_native_instructions,
                session_read_folders: self.session_read_folders.clone(),
                // Workspace folders only, never the attachment parents below.
                write_rail: WriteRail::resolve(
                    &self.workspace_root,
                    &self.additional_roots,
                    !self.auto_approve,
                )
                .map(Box::new),
                claims: self.claims.clone(),
                ..AgentOptions::default()
            }
        };

        // ── Tool permission configuration ─────────────────────────────────
        let (available_owned, approved_owned) = options.resolved_tools();
        let available_tools: Vec<&str> = available_owned.iter().map(String::as_str).collect();
        let approved_tools: Vec<&str> = approved_owned.iter().map(String::as_str).collect();

        // System prompt (same as legacy path — from ClaudeCodeBackend capabilities).
        let mut system_prompt = shared::default_editor_system_prompt(
            &crate::swarm::backend::claude_code::ClaudeCodeBackend::new(&self.claude_model)
                .capabilities()
                .with_exposed_tools(self.exposed_tools.as_deref()),
        );
        if let Some(found) = &project_instructions {
            system_prompt.push_str("\n\n");
            system_prompt.push_str(&found.render());
        }
        if let Some(block) = crate::agent_guard::outside_folders_prompt_with_grants(
            &self.workspace_root,
            &self.additional_roots,
            &self.session_read_folders,
        ) {
            system_prompt.push_str("\n\n");
            system_prompt.push_str(&block);
        }

        // Build `build_enriched_prompt`-equivalent for file refs + history.
        // `AcpSession::spawn` takes the enriched prompt directly; we pass the
        // same value that `send_prompt_via_claude` produced via
        // `shared::build_enriched_prompt`.
        let final_prompt = match slash_command_passthrough(&turn.user_message) {
            // Claude runs a slash command (`/compact`, `/init`, a custom
            // command) only when it is the whole stdin message — wrapped in
            // `<user_message>` with context blocks it is read as prose.
            // Verified on Claude Code 2.1.289.
            Some(command) => command.to_string(),
            None => {
                shared::build_enriched_prompt(&enriched_prompt, &conversation_history, &file_refs)
            }
        };

        // Widen `--add-dir` with each unique parent so Claude's Read tool
        // can reach attachments that live outside the workspace (e.g.
        // clipboard images saved under `$XDG_CACHE_HOME/gaviero/attachments`
        // or screenshots in `/tmp`). The workspace root is already added
        // implicitly by `AcpSession::spawn`, so we skip it here.
        let extra_attachment_roots: Vec<PathBuf> = collect_attachment_parents(
            &file_attachments,
            &self.workspace_root,
            &self.additional_roots,
        );
        let attach_refs: Vec<&Path> = file_attachments.iter().map(|p| p.as_path()).collect();
        let additional_root_refs: Vec<&Path> = self
            .additional_roots
            .iter()
            .chain(extra_attachment_roots.iter())
            .map(|p| p.as_path())
            .collect();

        let mut session = AcpSession::spawn(
            &self.claude_model,
            &self.workspace_root,
            &final_prompt,
            &system_prompt,
            &available_tools,
            &approved_tools,
            &options,
            &attach_refs,
            &additional_root_refs,
        )?;

        // ── Streaming loop ────────────────────────────────────────────────
        //
        // Claude file edits flow through native Write/Edit/MultiEdit tool
        // calls (snapshot+revert below). The in-band <file ...> parser is
        // intentionally NOT invoked on this path — instructing the model
        // about it produced false-positive proposals when prose quoted the
        // marker. The text stream is now treated as opaque assistant prose.
        let mut full_text = String::new();
        let mut in_thinking = false;
        // `None` means the file did not exist at snapshot time → revert via
        // unlink. `Some(s)` means the file existed with content `s` → revert
        // by overwriting with `s`. Distinguishing these two cases is what
        // prevents a rejected new-file proposal from leaving an empty stub
        // on disk.
        let mut file_snapshots: HashMap<PathBuf, Option<String>> = HashMap::new();
        let mut read_count: usize = 0;
        let mut idle_count: u32 = 0;
        let mut cancelled = false;
        let mut pending_bg: Vec<PendingBg> = Vec::new();
        let mut tool_tracker = ToolCallTracker::default();
        let mut completion = TurnCompletion::waiting_on_shells();
        // `tool_use` id → command line, to label background command tasks.
        let mut shell_commands: HashMap<String, String> = HashMap::new();
        // The model `system/init` announced, to pick its context window out
        // of `result.modelUsage`.
        let mut session_model = String::new();

        loop {
            let idle_wait = if completion.awaiting_wake() {
                BG_WAKE_GRACE
            } else {
                STREAM_IDLE_TIMEOUT
            };
            // Cancellation is checked first (`biased`) so a token fired while
            // a tool call is mid-flight wins immediately over any newly
            // arrived stream event. The subprocess is killed synchronously
            // below — `kill_on_drop` is only the safety net for surprise
            // task aborts.
            let next = tokio::select! {
                biased;
                _ = self.cancel_token.cancelled() => {
                    cancelled = true;
                    break;
                }
                n = tokio::time::timeout(idle_wait, session.next_event()) => n,
            };

            match next {
                Err(_elapsed) if completion.awaiting_wake() => {
                    tracing::warn!(
                        "Claude did not resume after its background tasks finished; ending turn"
                    );
                    finish_all_pending(
                        &mut pending_bg,
                        "stopped",
                        "Claude did not resume to read it",
                        self.observer.as_ref(),
                    );
                    self.observer.on_message_complete("assistant", &full_text);
                    self.observer.on_message_complete(
                        "system",
                        "Claude did not resume after its background tasks finished, \
                         so this answer may not include their results.",
                    );
                    break;
                }
                Err(_elapsed) => {
                    idle_count += 1;
                    let elapsed_secs = idle_count * STREAM_IDLE_TIMEOUT.as_secs() as u32;
                    if session.try_wait_exited() {
                        tracing::warn!("Claude subprocess exited during idle wait");
                        finish_all_pending_killed(&mut pending_bg, self.observer.as_ref());
                        let stderr = session.stderr_output().await;
                        let msg = if stderr.is_empty() {
                            "Claude process exited unexpectedly during tool execution.\n\
                             Check ~/.cache/gaviero/gaviero.log for details."
                                .to_string()
                        } else {
                            format!("Claude CLI error during tool execution:\n{}", stderr)
                        };
                        self.observer.on_message_complete("system", &msg);
                        break;
                    }
                    self.observer
                        .on_streaming_status(&if pending_bg.is_empty() {
                            format!("Working... ({}s elapsed, tools running)", elapsed_secs)
                        } else {
                            format!("{} ({}s elapsed)", bg_status(&pending_bg), elapsed_secs)
                        });
                    tracing::debug!(
                        "Stream idle for {}s, subprocess still alive — sending keepalive",
                        elapsed_secs
                    );
                    continue;
                }
                Ok(result) => {
                    idle_count = 0;
                    match result {
                        Ok(Some(event)) => {
                            let progress = completion.observe(&event);
                            match event {
                                StreamEvent::ThinkingDelta(text) => {
                                    if !in_thinking {
                                        self.observer.on_reasoning(ReasoningPart::Start);
                                        in_thinking = true;
                                    }
                                    self.observer.on_reasoning(ReasoningPart::Text(&text));
                                }
                                StreamEvent::ContentDelta(text) => {
                                    if in_thinking {
                                        self.observer.on_reasoning(ReasoningPart::End);
                                        in_thinking = false;
                                    }
                                    full_text.push_str(&text);
                                    self.observer.on_stream_chunk(&text);
                                }
                                StreamEvent::ToolUseStart { tool_name, .. } => {
                                    if in_thinking {
                                        self.observer.on_reasoning(ReasoningPart::End);
                                        in_thinking = false;
                                    }
                                    if tool_name == "Read" {
                                        read_count += 1;
                                    }
                                    self.observer
                                        .on_streaming_status(&format!("Using {}...", tool_name));
                                }
                                StreamEvent::ToolInputDelta(_) => {}
                                StreamEvent::AssistantMessage {
                                    text,
                                    tool_uses,
                                    parent_tool_use_id,
                                } => {
                                    if let Some(parent) = parent_tool_use_id.as_deref() {
                                        if !text.is_empty() {
                                            let label = pending_bg
                                                .iter()
                                                .find(|p| {
                                                    p.tool_use_id == parent || p.task_id == parent
                                                })
                                                .map(|p| p.description.as_str())
                                                .unwrap_or("agent");
                                            let chunk = format!("\n[{label}] {text}");
                                            full_text.push_str(&chunk);
                                            self.observer.on_stream_chunk(&chunk);
                                        }
                                    } else if full_text.is_empty() && !text.is_empty() {
                                        full_text = text;
                                    }
                                    for tu in &tool_uses {
                                        let summary = format_tool_summary(
                                            &tu.name,
                                            &tu.input,
                                            &self.workspace_root,
                                        );
                                        self.observer.on_tool_call_started(&summary);
                                        tool_tracker.started(tu, &summary);
                                        if let Some(cmd) = shell_command_summary(&tu.input) {
                                            shell_commands.insert(tu.id.clone(), cmd);
                                        }
                                        if is_background_subagent_tool(&tu.name, &tu.input) {
                                            register_pending_bg(
                                                &mut pending_bg,
                                                "",
                                                &tu.id,
                                                &subagent_description(&tu.input),
                                                self.observer.as_ref(),
                                            );
                                        }
                                    }
                                    // Host capture: the turn's changes are
                                    // recorded by the host, whatever wrote them.
                                    for tu in tool_uses.iter().filter(|_| !self.host_capture) {
                                        if matches!(
                                            tu.name.as_str(),
                                            "Write" | "Edit" | "MultiEdit"
                                        ) && let Some(fp) =
                                            tu.input.get("file_path").and_then(|v| v.as_str())
                                        {
                                            let abs_path = if Path::new(fp).is_absolute() {
                                                PathBuf::from(fp)
                                            } else {
                                                self.workspace_root.join(fp)
                                            };
                                            if let std::collections::hash_map::Entry::Vacant(
                                                entry,
                                            ) = file_snapshots.entry(abs_path)
                                            {
                                                let abs_path = entry.key();
                                                let content = match tokio::fs::read_to_string(
                                                    abs_path,
                                                )
                                                .await
                                                {
                                                    Ok(s) => Some(s),
                                                    Err(e)
                                                        if e.kind()
                                                            == std::io::ErrorKind::NotFound =>
                                                    {
                                                        None
                                                    }
                                                    Err(e) => {
                                                        tracing::warn!(
                                                            "Snapshot read of {} failed ({}); treating as did-not-exist",
                                                            abs_path.display(),
                                                            e
                                                        );
                                                        None
                                                    }
                                                };
                                                tracing::info!(
                                                    "Snapshot before tool {}: {} ({})",
                                                    tu.name,
                                                    abs_path.display(),
                                                    match &content {
                                                        Some(s) => format!("{} bytes", s.len()),
                                                        None => "did not exist".to_string(),
                                                    }
                                                );
                                                entry.insert(content);
                                            }
                                        }
                                    }
                                }
                                // A task that ends with its own tool call
                                // (a subagent's foreground command) is not
                                // a background task.
                                StreamEvent::TaskStarted {
                                    is_backgrounded: Some(false),
                                    ..
                                } => {}
                                StreamEvent::TaskStarted {
                                    task_id,
                                    tool_use_id,
                                    description,
                                    task_type,
                                    ..
                                } => {
                                    let description = if task_type == "local_bash" {
                                        background_command_label(
                                            shell_commands
                                                .get(&tool_use_id)
                                                .unwrap_or(&description),
                                        )
                                    } else {
                                        description
                                    };
                                    register_pending_bg(
                                        &mut pending_bg,
                                        &task_id,
                                        &tool_use_id,
                                        &description,
                                        self.observer.as_ref(),
                                    );
                                }
                                StreamEvent::TaskNotification {
                                    task_id,
                                    tool_use_id,
                                    status,
                                    summary,
                                } => {
                                    finish_pending_bg(
                                        &mut pending_bg,
                                        &task_id,
                                        &tool_use_id,
                                        &status,
                                        &summary,
                                        self.observer.as_ref(),
                                    );
                                    if completion.awaiting_wake() {
                                        self.observer.on_streaming_status(
                                            "Background tasks finished — waiting for Claude...",
                                        );
                                    }
                                }
                                StreamEvent::UserToolResults { results } => {
                                    tool_tracker.completed(
                                        &results,
                                        self.observer.as_ref(),
                                        &self.workspace_root,
                                    );
                                    // A background launch's result is only its
                                    // ack; it finishes on `task_notification`.
                                    // A refused launch is no longer tracked by
                                    // `completion`, so its error lands here.
                                    for result in results
                                        .iter()
                                        .filter(|r| !completion.is_launch_ack(&r.tool_use_id))
                                    {
                                        let (status, summary) = if result.is_error {
                                            ("failed", result.content.as_str())
                                        } else {
                                            ("completed", "")
                                        };
                                        finish_pending_bg(
                                            &mut pending_bg,
                                            "",
                                            &result.tool_use_id,
                                            status,
                                            summary,
                                            self.observer.as_ref(),
                                        );
                                    }
                                }
                                StreamEvent::ResultEvent {
                                    is_error,
                                    result_text,
                                    usage,
                                    context_windows,
                                    ..
                                } => {
                                    if let Some(window) =
                                        session_context_window(&context_windows, &session_model)
                                    {
                                        self.observer.on_context_window(window);
                                    }
                                    if let Some(u) = usage.as_ref() {
                                        tracing::info!(
                                            target: "turn_metrics",
                                            provider = "claude",
                                            input_tokens = u.input_tokens,
                                            cache_creation = u.cache_creation_input_tokens,
                                            cache_read = u.cache_read_input_tokens,
                                            output_tokens = u.output_tokens,
                                            prefix_tokens = u.prefix_tokens(),
                                            "turn_token_usage"
                                        );
                                        self.observer.on_turn_token_usage(u);
                                    }
                                    if is_error {
                                        finish_all_pending(
                                            &mut pending_bg,
                                            "killed",
                                            "Claude ended the turn with an error",
                                            self.observer.as_ref(),
                                        );
                                        let msg = if is_auth_error(&result_text) {
                                            format!(
                                                "Error: {}\n\nTo re-authenticate, run `claude login` in a terminal, then retry.",
                                                result_text
                                            )
                                        } else {
                                            format!("Error: {}", result_text)
                                        };
                                        self.observer.on_message_complete("system", &msg);
                                        break;
                                    }
                                    if full_text.is_empty() && !result_text.is_empty() {
                                        full_text = result_text.clone();
                                    }
                                    if progress == TurnProgress::Complete {
                                        // Leftover tasks (a subagent's own
                                        // background work) die with the session.
                                        finish_all_pending(
                                            &mut pending_bg,
                                            "stopped",
                                            "still running when Claude finished the turn",
                                            self.observer.as_ref(),
                                        );
                                        self.observer.on_message_complete("assistant", &full_text);
                                        break;
                                    }
                                    // Parent ended its turn while background
                                    // agents or commands run (or before a
                                    // queued wake-up). The prompt stays locked.
                                    // Stay on the stream: Claude resumes the
                                    // parent when they finish, and dropping now
                                    // would kill_on_drop those children.
                                    //
                                    // A task held only by the CLI's own list
                                    // (the per-tool classification missed it)
                                    // is listed too, so the user sees what the
                                    // turn is waiting for.
                                    for task in completion.unclassified_cli_tasks() {
                                        let description = if task.task_type == "local_bash" {
                                            background_command_label(&task.description)
                                        } else {
                                            task.description.clone()
                                        };
                                        register_pending_bg(
                                            &mut pending_bg,
                                            &task.task_id,
                                            "",
                                            &description,
                                            self.observer.as_ref(),
                                        );
                                    }
                                    self.observer.on_streaming_status(&bg_status(&pending_bg));
                                }
                                StreamEvent::PermissionRequest {
                                    tool_name,
                                    description,
                                    request_id,
                                    input,
                                    reason,
                                } => {
                                    // gaviero's own hook asks about a write
                                    // outside the workspace.
                                    if let Some(why) =
                                        reason.message.as_deref().filter(|m| write_rail::is_reason(m))
                                    {
                                        let subject = ["command", "file_path", "notebook_path"]
                                            .into_iter()
                                            .find_map(|key| input.get(key)?.as_str())
                                            .unwrap_or(&description);
                                        let decision = match write_rail::ask_user(
                                            self.observer.as_ref(),
                                            why,
                                            subject,
                                            &input,
                                        )
                                        .await
                                        {
                                            Ok(()) => crate::observer::PermissionDecision::allow(),
                                            Err(answer) => {
                                                crate::observer::PermissionDecision::deny_with_message(
                                                    answer,
                                                )
                                            }
                                        };
                                        session.respond_permission_decision(
                                            &decision,
                                            &request_id,
                                            &input,
                                        );
                                        idle_count = 0;
                                        continue;
                                    }
                                    // Claude's outside-read block asks about
                                    // commands it cannot resolve; gaviero
                                    // answers when every path is inside.
                                    let fallback_policy;
                                    let policy = match &self.tool_policy {
                                        Some(policy) => policy,
                                        None => {
                                            fallback_policy =
                                                ToolPolicy::resolve(&self.workspace_root);
                                            &fallback_policy
                                        }
                                    };
                                    let answer = crate::agent_guard::claude::answer_read_check(
                                        &tool_name,
                                        &reason,
                                        &input,
                                        policy,
                                        approved_owned.iter().any(|t| t == "Bash"),
                                        session.working_dirs(),
                                    );
                                    let description = match answer {
                                        ReadCheckAnswer::Allow => {
                                            tracing::info!(
                                                target: "agent_guard",
                                                "Permission request for '{}': allowed by gaviero \
                                                 (outside-read check, every path inside the workspace)",
                                                tool_name
                                            );
                                            session.respond_permission_decision(
                                                &crate::observer::PermissionDecision::allow(),
                                                &request_id,
                                                &input,
                                            );
                                            idle_count = 0;
                                            continue;
                                        }
                                        ReadCheckAnswer::Outside(note) => {
                                            format!("{description} — {note}")
                                        }
                                        ReadCheckAnswer::Pass(why) => {
                                            tracing::debug!(
                                                target: "agent_guard",
                                                "Permission request for '{}' left to the user: {}",
                                                tool_name,
                                                why
                                            );
                                            description
                                        }
                                    };
                                    let (tx, rx) = tokio::sync::oneshot::channel::<
                                        crate::observer::PermissionDecision,
                                    >();
                                    self.observer.on_permission_request(
                                        &tool_name,
                                        &description,
                                        &input,
                                        tx,
                                    );
                                    let decision = rx.await.unwrap_or_else(|_| {
                                        crate::observer::PermissionDecision::deny()
                                    });
                                    tracing::info!(
                                        "Permission request for '{}': {}",
                                        tool_name,
                                        if decision.is_allow() {
                                            "allowed"
                                        } else {
                                            "denied"
                                        }
                                    );
                                    session.respond_permission_decision(
                                        &decision,
                                        &request_id,
                                        &input,
                                    );
                                    idle_count = 0;
                                }
                                StreamEvent::SystemInit { session_id, model } => {
                                    if !model.is_empty() {
                                        self.observer.on_model_reported(&model);
                                        session_model = model;
                                    }
                                    // Claude woke the parent to read finished
                                    // agents; keep its reply apart from the last.
                                    if progress == TurnProgress::WakeTurn && !full_text.is_empty() {
                                        full_text.push_str("\n\n");
                                        self.observer.on_stream_chunk("\n\n");
                                    }
                                    #[allow(deprecated)]
                                    let asked = options.resume_session_id.as_deref();
                                    let resume_accepted = match asked {
                                        Some(asked_id)
                                            if !asked_id.is_empty() && !session_id.is_empty() =>
                                        {
                                            asked_id == session_id
                                        }
                                        _ => false,
                                    };
                                    tracing::info!(
                                        target: "turn_metrics",
                                        provider = "claude",
                                        session_id = %session_id,
                                        resume_accepted,
                                        "session_init"
                                    );
                                    if !session_id.is_empty() {
                                        self.observer.on_claude_session_started(&session_id);
                                    }
                                }
                                // Consumed by `completion`.
                                StreamEvent::BackgroundTasksChanged { .. } => {}
                                StreamEvent::CompactBoundary {
                                    trigger,
                                    pre_tokens,
                                    post_tokens,
                                } => {
                                    tracing::info!(
                                        target: "turn_metrics",
                                        provider = "claude",
                                        trigger = %trigger,
                                        pre_tokens = ?pre_tokens,
                                        post_tokens = ?post_tokens,
                                        "context_compacted"
                                    );
                                    self.observer.on_context_compacted(
                                        &trigger,
                                        pre_tokens,
                                        post_tokens,
                                    );
                                }
                                StreamEvent::Unknown(_) => {}
                            }
                        }
                        Ok(None) => {
                            if !pending_bg.is_empty() {
                                let n = finish_all_pending_killed(
                                    &mut pending_bg,
                                    self.observer.as_ref(),
                                );
                                if !full_text.is_empty() {
                                    self.observer.on_message_complete("assistant", &full_text);
                                }
                                self.observer.on_message_complete(
                                    "system",
                                    &format!(
                                        "Claude ended the turn while {n} background task(s) were still running. \
                                         They were stopped with the session and their results were not returned."
                                    ),
                                );
                            } else if !full_text.is_empty() {
                                self.observer.on_message_complete("assistant", &full_text);
                            } else {
                                let exit_status = match tokio::time::timeout(
                                    PROCESS_WAIT_TIMEOUT,
                                    session.wait(),
                                )
                                .await
                                {
                                    Ok(status) => status.ok(),
                                    Err(_) => {
                                        tracing::warn!("Process wait timed out on EOF, killing");
                                        session.kill();
                                        None
                                    }
                                };
                                tokio::task::yield_now().await;
                                let stderr = session.stderr_output().await;
                                let exit_info = match exit_status {
                                    Some(s) => format!(" (exit code: {})", s),
                                    None => String::new(),
                                };
                                let msg = if stderr.is_empty() {
                                    format!(
                                        "Claude process exited without output{}\n\
                                         Check ~/.cache/gaviero/gaviero.log for details.",
                                        exit_info
                                    )
                                } else {
                                    let base =
                                        format!("Claude CLI error{}:\n{}", exit_info, stderr);
                                    if is_auth_error(&stderr) {
                                        format!(
                                            "{}\n\nTo re-authenticate, run `claude login` in a terminal, then retry.",
                                            base
                                        )
                                    } else {
                                        base
                                    }
                                };
                                self.observer.on_message_complete("system", &msg);
                            }
                            break;
                        }
                        Err(e) => {
                            finish_all_pending(
                                &mut pending_bg,
                                "killed",
                                "the Claude stream failed",
                                self.observer.as_ref(),
                            );
                            self.observer
                                .on_message_complete("system", &format!("Stream error: {}", e));
                            break;
                        }
                    }
                }
            }
        }

        if in_thinking {
            self.observer.on_reasoning(ReasoningPart::End);
        }
        tool_tracker.flush(self.observer.as_ref());

        if cancelled {
            // Transactional cancel: kill the subprocess immediately so no
            // further tool calls fire, then fall through to the snapshot
            // revert path so any tool edits already on disk are rolled back
            // (and surfaced as proposals — never auto-applied).
            tracing::info!("Claude session cancelled by host — killing subprocess");
            session.kill();
            finish_all_pending(
                &mut pending_bg,
                "cancelled",
                "cancelled by user",
                self.observer.as_ref(),
            );
            self.observer
                .on_streaming_status("Cancelling — reverting in-flight edits...");
            // Reap the subprocess so we don't leave a zombie. SIGKILL on the
            // child means this should be near-instant; bound it anyway.
            let _ = tokio::time::timeout(PROCESS_WAIT_TIMEOUT, session.wait()).await;
        } else {
            // The prompt went in on stdin (`stdin_prompt`); EOF lets the CLI
            // exit instead of waiting for another message.
            session.close_stdin();
            // Wait for subprocess to finish.
            self.observer.on_streaming_status("Finalizing...");
            match tokio::time::timeout(PROCESS_WAIT_TIMEOUT, session.wait()).await {
                Ok(Ok(status)) => tracing::info!("Claude subprocess exited: {}", status),
                Ok(Err(e)) => tracing::warn!("Error waiting for claude subprocess: {}", e),
                Err(_) => {
                    tracing::warn!(
                        "Claude subprocess did not exit within {}s, killing",
                        PROCESS_WAIT_TIMEOUT.as_secs()
                    );
                    session.kill();
                }
            }
        }

        tracing::info!(
            target: "turn_metrics",
            provider = "claude",
            read_count,
            "turn_read_count"
        );

        // Create proposals from snapshotted files.
        if !file_snapshots.is_empty() {
            let total = file_snapshots.len();
            tracing::info!(
                "Processing {} file snapshots for tool-based proposals",
                total
            );
            self.observer.on_streaming_status(&format!(
                "Processing {} file change{}...",
                total,
                if total == 1 { "" } else { "s" }
            ));
            let snapshots: Vec<(PathBuf, Option<String>)> = file_snapshots.into_iter().collect();
            for (i, (abs_path, original)) in snapshots.iter().enumerate() {
                // Read current on-disk state. ENOENT here means the tool
                // ultimately did not produce a file at this path (e.g. a
                // failed Write). Treat as "no change" against a missing
                // baseline.
                let current = match tokio::fs::read_to_string(abs_path).await {
                    Ok(s) => Some(s),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                    Err(e) => {
                        tracing::warn!(
                            "Post-tool read of {} failed ({}); skipping",
                            abs_path.display(),
                            e
                        );
                        continue;
                    }
                };
                if current.as_deref() == original.as_deref() {
                    tracing::info!("Snapshot unchanged: {}", abs_path.display());
                    continue;
                }
                tracing::info!(
                    "File changed by tool: {} (orig={}, new={})",
                    abs_path.display(),
                    match original {
                        Some(s) => format!("{} bytes", s.len()),
                        None => "did not exist".to_string(),
                    },
                    match &current {
                        Some(s) => format!("{} bytes", s.len()),
                        None => "did not exist".to_string(),
                    },
                );
                if total > 1 {
                    self.observer.on_streaming_status(&format!(
                        "Processing file {}/{}...",
                        i + 1,
                        total
                    ));
                }
                // Drift check: between the post-tool read above and this
                // revert, another writer (a peer agent, the user, or a
                // background task) may have changed the file. If we revert
                // blindly we'd clobber that write. Re-read and bail out if
                // the on-disk content no longer matches `current`.
                let on_disk_now = match tokio::fs::read_to_string(abs_path).await {
                    Ok(s) => Some(s),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                    Err(e) => {
                        tracing::warn!(
                            "Drift-check read of {} failed ({}); skipping revert",
                            abs_path.display(),
                            e
                        );
                        continue;
                    }
                };
                if on_disk_now.as_deref() != current.as_deref() {
                    let msg = format!(
                        "⚠ Disk drifted on {} between tool completion and revert — skipping revert and proposal to avoid clobbering a concurrent write.",
                        abs_path.display()
                    );
                    tracing::warn!("{}", msg);
                    self.observer.on_message_complete("system", &msg);
                    continue;
                }
                // Revert to the snapshotted state. The proposal carries the
                // tool's intended change; review will re-apply it on accept.
                //
                // Critical: if the file did NOT exist at snapshot time, we
                // must UNLINK it — not write an empty string. Otherwise
                // rejecting a new-file proposal leaves a zero-byte stub on
                // disk (the bug that produced the `x` file in the audit).
                let revert_result = match original {
                    Some(orig) => tokio::fs::write(abs_path, orig).await,
                    None => match tokio::fs::remove_file(abs_path).await {
                        Ok(()) => Ok(()),
                        // Already gone (tool removed it itself, or a peer
                        // task cleaned up). Idempotent revert.
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                        Err(e) => Err(e),
                    },
                };
                if let Err(e) = revert_result {
                    tracing::error!("Failed to revert {}: {}", abs_path.display(), e);
                    continue;
                }
                let rel_path = abs_path
                    .strip_prefix(&self.workspace_root)
                    .unwrap_or(abs_path.as_path());
                // Two paths: write/edit (`current=Some`) goes through
                // `propose_write`; delete (`current=None`, `original=Some`)
                // goes through `propose_delete`. `(None, None)` means the
                // file never existed — nothing to propose.
                let proposal_result = match (current.as_deref(), original.as_deref()) {
                    (Some(new_content), _) => {
                        propose_write(
                            &self.write_gate,
                            self.observer.as_ref(),
                            &self.workspace_root,
                            &self.agent_id,
                            self.conv_id.as_deref(),
                            rel_path,
                            new_content,
                        )
                        .await
                    }
                    (None, Some(orig)) => {
                        propose_delete(
                            &self.write_gate,
                            self.observer.as_ref(),
                            &self.workspace_root,
                            &self.agent_id,
                            self.conv_id.as_deref(),
                            rel_path,
                            orig,
                        )
                        .await
                    }
                    (None, None) => Ok(()),
                };
                if let Err(e) = proposal_result {
                    tracing::error!(
                        "Failed to create proposal for {}: {}",
                        abs_path.display(),
                        e
                    );
                }
            }
        }

        if cancelled {
            // Surface a terminal message so the chat finalises cleanly. The
            // observer side has already torn down the streaming task; this
            // is what gets rendered as the conversation's last entry.
            self.observer
                .on_message_complete("system", "Cancelled by user.");
        }

        Ok(())
    }
}

/// Append an `<attached_files>` block to the user message listing the
/// absolute paths of any bare-path file attachments, plus a one-line
/// instruction so the model invokes its `Read` tool to view them. Returns
/// the original message unchanged when `attachments` is empty.
fn embed_attachment_refs(user_message: &str, attachments: &[PathBuf]) -> String {
    if attachments.is_empty() {
        return user_message.to_string();
    }
    let paths = attachments
        .iter()
        .map(|p| format!("- {}", p.display()))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "{user_message}\n\n<attached_files>\n{paths}\n</attached_files>\nUse the Read tool to view the attached file(s) above."
    )
}

/// Return the unique parent directories of `attachments`, skipping any that
/// equal `workspace_root` (already added by `AcpSession::spawn`) or are
/// already present in `additional_roots`.
fn collect_attachment_parents(
    attachments: &[PathBuf],
    workspace_root: &Path,
    additional_roots: &[PathBuf],
) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for path in attachments {
        let Some(parent) = path.parent() else {
            continue;
        };
        if parent.as_os_str().is_empty() || parent == workspace_root {
            continue;
        }
        if additional_roots.iter().any(|p| p == parent) {
            continue;
        }
        if out.iter().any(|p| p == parent) {
            continue;
        }
        out.push(parent.to_path_buf());
    }
    out
}

/// The message itself when it is a Claude slash command (`/compact keep
/// the paths`, `/init`, `/my-cmd:sub`) — the chat's `//` pass-through and
/// `/compact` produce these. A message that merely starts with a path
/// (`/usr/bin is missing`) is not one: the command name allows only
/// letters, digits, `-`, `_` and `:`.
fn slash_command_passthrough(user_message: &str) -> Option<&str> {
    let message = user_message.trim();
    let rest = message.strip_prefix('/')?;
    let name = rest.split(char::is_whitespace).next().unwrap_or("");
    let is_command = name.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':'));
    is_command.then_some(message)
}

/// The session model's window among `result.modelUsage` entries. A turn
/// that ran subagents on another model reports several; prefer the one the
/// session announced in `system/init`, else the only entry.
fn session_context_window(windows: &[(String, u64)], session_model: &str) -> Option<u64> {
    windows
        .iter()
        .find(|(model, _)| !session_model.is_empty() && model == session_model)
        .or_else(|| (windows.len() == 1).then(|| &windows[0]))
        .map(|(_, window)| *window)
}

// ── AgentSession impl ─────────────────────────────────────────────────────────

#[async_trait::async_trait]
impl AgentSession for ClaudeSession {
    async fn send_turn(
        &mut self,
        turn: Turn,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<UnifiedStreamEvent>> + Send>>> {
        // Extract resume id from the continuity handle (M6: drives resume via
        // `ContinuityHandle::ClaudeSessionId` rather than the legacy field).
        let resume_session_id = match &self.handle {
            Some(ContinuityHandle::ClaudeSessionId(id)) if !id.is_empty() => Some(id.clone()),
            _ => None,
        };

        let result = self.run_claude_turn(&turn, resume_session_id).await;
        self.scan_egress_bodies().await;
        result?;

        // M6: return empty stream — events flow through the observer.
        // A later milestone migrates the TUI to consume the stream directly.
        Ok(Box::pin(futures::stream::empty()))
    }

    fn continuity_mode(&self) -> ContinuityMode {
        self.profile.continuity_mode
    }

    fn continuity_handle(&self) -> Option<&ContinuityHandle> {
        self.handle.as_ref()
    }

    async fn close(self: Box<Self>) {
        // Subprocess is spawned per send_turn and torn down when that future
        // resolves — nothing to release here in M6.
    }
}

#[cfg(test)]
mod tests {
    use super::{
        collect_attachment_parents, embed_attachment_refs, session_context_window,
        slash_command_passthrough,
    };
    use std::path::{Path, PathBuf};

    #[test]
    fn slash_commands_pass_through_bare() {
        assert_eq!(
            slash_command_passthrough("  /compact Keep the paths.\n"),
            Some("/compact Keep the paths.")
        );
        assert_eq!(slash_command_passthrough("/init"), Some("/init"));
        assert_eq!(
            slash_command_passthrough("/frontend:review src"),
            Some("/frontend:review src")
        );
        assert_eq!(slash_command_passthrough("/usr/bin is missing"), None);
        assert_eq!(slash_command_passthrough("/ leading space"), None);
        assert_eq!(slash_command_passthrough("/1st"), None);
        assert_eq!(slash_command_passthrough("please /compact"), None);
        assert_eq!(slash_command_passthrough(""), None);
    }

    #[test]
    fn the_session_models_window_wins_over_a_subagents() {
        let windows = vec![
            ("claude-haiku-4-5-20251001".to_string(), 200_000),
            ("claude-opus-5-5".to_string(), 1_000_000),
        ];
        assert_eq!(
            session_context_window(&windows, "claude-opus-5-5"),
            Some(1_000_000)
        );
        // Several models and no match: no guess.
        assert_eq!(session_context_window(&windows, "other"), None);
        assert_eq!(
            session_context_window(&windows[..1], ""),
            Some(200_000),
            "a single entry is the session model"
        );
        assert_eq!(session_context_window(&[], "claude-opus-5-5"), None);
    }

    #[test]
    fn embed_attachment_refs_returns_original_when_no_attachments() {
        let msg = "look at this";
        assert_eq!(embed_attachment_refs(msg, &[]), msg);
    }

    #[test]
    fn embed_attachment_refs_appends_paths_and_read_tool_hint() {
        let msg = "what is in the screenshots?";
        let attachments = vec![PathBuf::from("/tmp/a.png"), PathBuf::from("/var/foo/b.jpg")];
        let out = embed_attachment_refs(msg, &attachments);
        assert!(out.contains("what is in the screenshots?"));
        assert!(out.contains("<attached_files>"));
        assert!(out.contains("- /tmp/a.png"));
        assert!(out.contains("- /var/foo/b.jpg"));
        assert!(out.contains("</attached_files>"));
        assert!(out.contains("Use the Read tool"));
    }

    #[test]
    fn collect_attachment_parents_skips_workspace_root_and_dedupes() {
        let workspace = PathBuf::from("/work/proj");
        let additional = vec![PathBuf::from("/work/lib")];
        let attachments = vec![
            PathBuf::from("/work/proj/notes.md"), // under workspace → skip
            PathBuf::from("/tmp/a.png"),
            PathBuf::from("/tmp/b.png"),      // dedup
            PathBuf::from("/work/lib/c.png"), // already in additional → skip
            PathBuf::from("/home/me/d.png"),
        ];
        let parents = collect_attachment_parents(&attachments, &workspace, &additional);
        let parents: Vec<&Path> = parents.iter().map(|p| p.as_path()).collect();
        assert_eq!(parents, vec![Path::new("/tmp"), Path::new("/home/me")]);
    }

    #[test]
    fn collect_attachment_parents_ignores_pathless_entries() {
        let workspace = PathBuf::from("/work");
        let attachments = vec![PathBuf::from("just-a-filename")];
        let parents = collect_attachment_parents(&attachments, &workspace, &[]);
        // `Path::parent` returns Some("") for a bare filename → skipped.
        assert!(parents.is_empty());
    }
}

#[cfg(test)]
mod tool_tracker_tests {
    use std::path::Path;
    use std::sync::Mutex as StdMutex;

    use super::ToolCallTracker;
    use crate::acp::protocol::{StreamEvent, parse_stream_line};
    use crate::observer::{AcpObserver, ToolCallOutcome, ToolOutputOutcome};

    /// `(name, id, summary, input, (result text, is_error))`; the result is
    /// `None` for a flushed call.
    type Completion = (
        String,
        Option<String>,
        Option<String>,
        serde_json::Value,
        Option<(String, bool)>,
    );

    #[derive(Default)]
    struct Capture {
        completed: StdMutex<Vec<Completion>>,
        written: StdMutex<Vec<crate::write_claims::FileWrite>>,
    }

    impl AcpObserver for Capture {
        fn on_stream_chunk(&self, _: &str) {}
        fn on_tool_call_started(&self, _: &str) {}
        fn on_streaming_status(&self, _: &str) {}
        fn on_message_complete(&self, _: &str, _: &str) {}
        fn on_proposal_deferred(&self, _: &Path, _: Option<&str>, _: &str) {}
        fn on_tool_call_completed(&self, o: &ToolCallOutcome<'_>) {
            let output = o.output.map(|out| match out {
                ToolOutputOutcome::Full { content, is_error } => (content.to_string(), is_error),
                ToolOutputOutcome::Summary(s) => (s.to_string(), false),
            });
            self.completed.lock().unwrap().push((
                o.name.to_string(),
                o.tool_use_id.map(str::to_string),
                o.summary.map(str::to_string),
                o.input.cloned().unwrap_or_default(),
                output,
            ));
        }
        fn on_files_written(&self, writes: &[crate::write_claims::FileWrite]) {
            self.written.lock().unwrap().extend_from_slice(writes);
        }
    }

    /// Feed recorded stream-json lines through the parser and the tracker
    /// the way `run_claude_turn` does.
    fn drive(lines: &[&str]) -> Vec<Completion> {
        let observer = Capture::default();
        let mut tracker = ToolCallTracker::default();
        for line in lines {
            match parse_stream_line(line).unwrap() {
                StreamEvent::AssistantMessage { tool_uses, .. } => {
                    for tu in &tool_uses {
                        tracker.started(tu, &format!("{} (summary)", tu.name));
                    }
                }
                StreamEvent::UserToolResults { results } => {
                    tracker.completed(&results, &observer, Path::new("/ws"))
                }
                _ => {}
            }
        }
        tracker.flush(&observer);
        observer.completed.into_inner().unwrap()
    }

    const TOOL_USE: &str = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"reading"},{"type":"tool_use","id":"toolu_01","name":"Read","input":{"file_path":"src/a.rs","limit":20}}]}}"#;
    const TOOL_RESULT: &str = r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_01","content":"fn main() {}\n"}]}}"#;

    #[test]
    fn a_tool_use_and_its_result_report_one_completion_with_raw_payloads() {
        let got = drive(&[TOOL_USE, TOOL_RESULT]);
        assert_eq!(got.len(), 1);
        let (name, id, summary, input, output) = &got[0];
        assert_eq!(name, "Read");
        assert_eq!(id.as_deref(), Some("toolu_01"));
        assert_eq!(summary.as_deref(), Some("Read (summary)"));
        assert_eq!(
            input,
            &serde_json::json!({"file_path": "src/a.rs", "limit": 20})
        );
        assert_eq!(output, &Some(("fn main() {}\n".to_string(), false)));
    }

    #[test]
    fn tracker_claims_successful_edit_tools_only() {
        use crate::acp::protocol::{ToolResultInfo, ToolUseInfo};
        use crate::write_claims::FileWrite;
        let observer = Capture::default();
        let mut tracker = ToolCallTracker::default();
        let calls = [
            ("t1", "Write", serde_json::json!({"file_path": "/abs/w.txt", "content": "x"})),
            ("t2", "Edit", serde_json::json!({"file_path": "/abs/e.txt"})),
            ("t3", "Bash", serde_json::json!({"command": "echo > b.txt"})),
            ("t4", "NotebookEdit", serde_json::json!({"notebook_path": "nb/n.ipynb"})),
        ];
        for (id, name, input) in &calls {
            tracker.started(
                &ToolUseInfo {
                    name: name.to_string(),
                    input: input.clone(),
                    id: id.to_string(),
                },
                name,
            );
        }
        let result = |id: &str, is_error: bool| ToolResultInfo {
            tool_use_id: id.into(),
            content: String::new(),
            is_error,
        };
        let root = Path::new("/ws");
        tracker.completed(
            &[
                result("t1", false),
                result("t2", true),
                result("t3", false),
                result("t4", false),
            ],
            &observer,
            root,
        );
        assert_eq!(
            observer.written.into_inner().unwrap(),
            vec![
                FileWrite::unknown("/abs/w.txt"),
                FileWrite::unknown(root.join("nb/n.ipynb")),
            ]
        );
    }

    #[test]
    fn a_tool_use_without_a_result_is_flushed_with_its_arguments() {
        let got = drive(&[TOOL_USE]);
        assert_eq!(got.len(), 1);
        let (name, id, _, input, output) = &got[0];
        assert_eq!(name, "Read");
        assert_eq!(id.as_deref(), Some("toolu_01"));
        assert_eq!(input["file_path"], "src/a.rs");
        assert!(output.is_none());
    }

    #[test]
    fn a_result_for_an_unknown_call_reports_nothing() {
        assert!(drive(&[TOOL_RESULT]).is_empty());
    }
}
