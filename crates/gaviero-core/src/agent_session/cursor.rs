//! Cursor CLI chat session.
//!
//! Drives the Cursor `agent -p` subprocess for the chat path and surfaces
//! events through the [`AcpObserver`]. Mirrors `ClaudeSession`'s
//! snapshot+revert workflow: every file the CLI's native tool calls touch
//! is snapshotted at the `editToolCall.started` / `writeToolCall.started`
//! event, reverted after the stream ends, and surfaced as a Write Gate
//! proposal carrying the agent's intended content.
//!
//! **Why snapshot+revert (not "propose-only" mode):** the Cursor CLI's
//! `-p`/`--print` headless mode writes to disk by default. `-f`/`--force`
//! is about auto-approving Bash commands, not about deferring write
//! proposals. Probe-confirmed against `agent 2026.05.16-…`.
//!
//! **Continuity:** `NativeResume`. The `system.init` event carries a
//! `session_id` (Cursor's chat / thread id) that we surface via
//! [`AcpObserver::on_cursor_session_started`]. The TUI persists it on the
//! conversation's [`crate::context_planner::SessionLedger`] as a
//! [`ContinuityHandle::CursorThreadId`]; on the next turn the chat path
//! reads the handle back and passes the id to `agent --resume <id>` so
//! Cursor retains model context server-side.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use futures::Stream;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::acp::client::{propose_delete, propose_write};
use crate::acp::protocol::{is_subagent_tool_name, subagent_description};
use crate::context_planner::{ContinuityHandle, ContinuityMode, ProviderProfile};
use crate::observer::{AcpObserver, ReasoningPart};
use crate::swarm::backend::cursor::{
    CursorEvent, cursor_argv, is_auth_error, parse_cursor_event, prepare_cursor_prompt,
    set_cursor_process, tool_display_name, write_tool_args,
};
use crate::swarm::backend::shared;
use crate::swarm::backend::{Capabilities, RetrievalToolset, UnifiedStreamEvent};
use crate::write_gate::WriteGatePipeline;

use super::background::{
    PendingBg, bg_status, finish_all_pending_killed, finish_pending_bg, register_pending_bg,
};
use super::registry::SessionConstruction;
use super::{AgentSession, Turn};

/// Idle wait between NDJSON lines before we send a keepalive status — long
/// `bashToolCall` runs can stall the stream for many seconds; matches
/// `acp::client::STREAM_IDLE_TIMEOUT`.
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Bound the post-stream wait so a wedged subprocess can't hang the chat
/// loop forever. Matches `acp::client::PROCESS_WAIT_TIMEOUT`.
const PROCESS_WAIT_TIMEOUT: Duration = Duration::from_secs(10);

/// Cursor CLI chat session — phase 1 of the V9 provider parity work.
pub struct CursorSession {
    write_gate: Arc<Mutex<WriteGatePipeline>>,
    observer: Box<dyn AcpObserver>,
    /// Cursor model name (`cursor:` prefix already stripped).
    cursor_model: String,
    workspace_root: PathBuf,
    /// Sibling workspace folders (workspace-mode multi-folder). The Cursor
    /// CLI exposes no documented multi-root flag, so the chat path embeds
    /// these in the user message as a `<workspace_folders>` hint — same
    /// fallback `codex_app_server` uses.
    additional_roots: Vec<PathBuf>,
    /// `AgentOptions::session_read_folders`: the conversation's `/add-dir`
    /// grants. Cursor gets them as the `<read_only_folders>` prompt block,
    /// like `agent.permissions.read.extraFolders`.
    session_read_folders: Vec<PathBuf>,
    agent_id: String,
    conv_id: Option<String>,
    profile: ProviderProfile,
    /// Resume handle, seeded at construction from
    /// [`crate::acp::session::AgentOptions::resume_session_id`]. On each
    /// turn it's read back to add `--resume <id>` to the argv so Cursor
    /// resumes the prior chat. The `system.init` event arrives with the
    /// authoritative id (which may differ from the requested one if the
    /// prior session expired); we update the handle in place and surface
    /// it through [`AcpObserver::on_cursor_session_started`] so the TUI
    /// can persist it on the ledger.
    handle: Option<ContinuityHandle>,
    cancel_token: CancellationToken,
    /// `Bash` is in the workspace's approved (and available) tools. With
    /// the turn's `auto_approve`, decides whether `agent -p` gets `--force`
    /// or stays in Cursor's allowlist mode (see `cursor_argv`).
    bash_approved: bool,
    /// MCP tools advertised for the retrieval stanza.
    exposed_tools: Option<Vec<String>>,
    /// `AgentOptions::host_capture` — see `ClaudeSession::host_capture`.
    host_capture: bool,
    /// `AgentOptions::claims`: the turn's writer, which traces the process.
    claims: Option<crate::write_claims::ClaimHandle>,
    /// One-shot Cursor reach warning (plan P0.4: warn-only, no argv switch).
    reach_warned: AtomicBool,
}

impl CursorSession {
    /// Construct a new `CursorSession`. Called exclusively by
    /// `registry::create_session` for Cursor providers
    /// (`ContinuityMode::NativeResume && profile.provider == "cursor"`).
    pub(super) fn new(args: SessionConstruction) -> Self {
        let cursor_model = args
            .model
            .strip_prefix("cursor:")
            .unwrap_or(&args.model)
            .to_string();

        // The TUI feeds the prior chat id back via the (deprecated)
        // `resume_session_id` field on `AgentOptions`. Allow stays until
        // M10 retires the field across all provider sessions.
        #[allow(deprecated)]
        let handle = args
            .options
            .resume_session_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|id| ContinuityHandle::CursorThreadId(id.to_string()));

        // Same resolution Claude uses for `--allowedTools`: approved tools
        // filtered to the available surface.
        let bash_approved = args.options.resolved_tools().1.iter().any(|t| t == "Bash");

        Self {
            write_gate: args.write_gate,
            observer: args.observer,
            cursor_model,
            workspace_root: args.workspace_root,
            additional_roots: args.additional_roots,
            session_read_folders: args.options.session_read_folders.clone(),
            agent_id: args.agent_id,
            conv_id: args.conv_id,
            profile: args.profile,
            handle,
            cancel_token: args.cancel_token,
            bash_approved,
            exposed_tools: args.options.exposed_tools.clone(),
            host_capture: args.options.host_capture,
            claims: args.options.claims,
            reach_warned: AtomicBool::new(false),
        }
    }

    async fn run_cursor_turn(&mut self, turn: &Turn) -> Result<()> {
        if !self.reach_warned.swap(true, Ordering::Relaxed)
            && let Some(msg) = crate::mcp::reach::cursor_reach_status(
                &crate::mcp::ReachPolicy::for_workspace(&self.workspace_root),
            )
        {
            self.observer.on_streaming_status(msg);
        }
        // ── Reconstruct the enriched prompt ─────────────────────────────
        let user_message = embed_workspace_folders(
            &turn.user_message,
            &self.workspace_root,
            &self.additional_roots,
        );

        let mut parts: Vec<String> = Vec::new();
        parts.push(format!("<user_message>\n{}\n</user_message>", user_message));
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

        // Replay history: phase 1 is StatelessReplay so the planner gives
        // us a payload to embed in the prompt. NativeResume promotion will
        // strip this in favour of `--resume <id>` continuity.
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

        // File refs: keep only ones with content. Cursor's `Read` tool
        // handles binary attachments natively when paths are mentioned in
        // prose, but the chat path passes inline text content the same way
        // Codex does to avoid burning extra Read tool calls.
        let file_refs: Vec<(String, String)> = turn
            .file_refs
            .iter()
            .filter_map(|f| {
                f.content
                    .as_ref()
                    .map(|c| (f.path.to_string_lossy().into_owned(), c.clone()))
            })
            .collect();

        // System prompt: same vocabulary as the swarm CursorBackend so the
        // cached prefix stays consistent across paths.
        let backend_caps = Capabilities {
            tool_use: true,
            streaming: true,
            vision: false,
            extended_thinking: true,
            max_context_tokens: 200_000,
            supports_system_prompt: true,
            supports_file_blocks: false,
            retrieval: RetrievalToolset {
                graph_and_memory: true,
                symbols: false,
                exposed: vec![],
            },
        }
        .with_exposed_tools(self.exposed_tools.as_deref());
        // GAVIERO.md rides the prompt; `.cursorignore` keeps Cursor's own
        // AGENTS.md / CLAUDE.md out (`instructions::sync_cursorignore`).
        let system_prompt = crate::instructions::append_to_system_prompt_with_grants(
            shared::default_editor_system_prompt(&backend_caps),
            &self.workspace_root,
            &self.additional_roots,
            &self.session_read_folders,
        );
        let user_prompt =
            shared::build_enriched_prompt(&enriched_prompt, &conversation_history, &file_refs);
        let combined_prompt = format!("{system_prompt}\n\n{user_prompt}");
        // Held until this function returns (after child.wait) so the
        // spilled file survives the whole `agent` turn.
        let (_prompt_tempfile, argv_prompt) =
            prepare_cursor_prompt(&self.workspace_root, &combined_prompt)?;

        // ── M0 instrumentation ──────────────────────────────────────────
        let history_chars: usize = conversation_history
            .iter()
            .map(|(r, c)| r.len() + c.len())
            .sum();
        tracing::info!(
            target: "turn_metrics",
            kind = "chat",
            provider = "cursor",
            model = %self.cursor_model,
            prompt_chars = combined_prompt.len(),
            replay_chars = history_chars,
            file_refs_count = file_refs.len(),
            "turn_dispatch"
        );

        // ── Spawn subprocess ────────────────────────────────────────────
        //
        // Resume id: extracted from the typed handle the TUI persisted on
        // the prior turn (`ContinuityHandle::CursorThreadId`). The first
        // turn of a new conversation passes `None`; the `system.init`
        // event below installs the freshly minted id so subsequent turns
        // round-trip server-side context via `--resume <id>`.
        let resume_id: Option<String> = match &self.handle {
            Some(ContinuityHandle::CursorThreadId(id)) if !id.is_empty() => Some(id.clone()),
            _ => None,
        };

        // `--force` only when Bash is approved for this workspace or the
        // user pre-approved the turn (`/autoapprove`); otherwise the
        // translated allowlist is the only shell Cursor will run.
        let force_shell = turn.auto_approve || self.bash_approved;
        // Read policy: Cursor honours hooks, not `cli.json` Read denies. With
        // host capture the TUI has written the file before the turn (a host
        // write), so this call is normally a no-op and never shows up in TURN
        // REVIEW.
        match crate::agent_guard::cursor::ensure_cursor_hooks(
            &self.workspace_root,
            &crate::mcp::resolver::resolve_cli_binary(),
        ) {
            Ok(changed) => {
                let claims = self.claims.as_ref().filter(|_| !self.host_capture);
                if let (Some(path), Some(c)) = (changed, claims) {
                    c.writer.record(&crate::write_claims::FileWrite::unknown(path));
                }
            }
            Err(e) => tracing::warn!(error = %e, "cursor: could not write .cursor/hooks.json"),
        }
        let mut cmd = crate::util::spawn::agent_command("agent");
        for arg in cursor_argv(
            &self.cursor_model,
            &self.workspace_root,
            resume_id.as_deref(),
            force_shell,
        ) {
            cmd.arg(arg);
        }
        // Sets `HOOK_POLICY_ENV` too, resolved for the same root as the hooks.
        set_cursor_process(&mut cmd, &self.workspace_root, &self.additional_roots)?;
        cmd.arg(&argv_prompt)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        if let Some(c) = &self.claims {
            c.writer.trace_command(&mut cmd);
        }
        let mut child = cmd.spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                anyhow::anyhow!(
                    "spawning cursor `agent` subprocess: {e}\n\
                     The `agent` CLI binary was not found on PATH. \
                     Install it from https://cursor.com/cli (curl https://cursor.com/install -fsS | bash)."
                )
            } else if crate::util::spawn::is_batch_arg_error(&e) {
                anyhow::anyhow!(
                    "spawning cursor `agent` subprocess: {e}\n\
                     `agent` resolved to a batch-file shim, which cannot receive \
                     multi-line prompt arguments on Windows. gaviero bypasses the \
                     standard cursor-agent install layout automatically but did not \
                     recognize this one — update the Cursor CLI (`agent update`) or \
                     reinstall it from https://cursor.com/cli."
                )
            } else {
                anyhow::anyhow!("spawning cursor `agent` subprocess: {e}")
            }
        })?;

        let stdout = child
            .stdout
            .take()
            .context("cursor `agent` stdout unavailable")?;
        let stderr = child
            .stderr
            .take()
            .context("cursor `agent` stderr unavailable")?;

        // Drain stderr in the background so the OS pipe buffer can't fill
        // and block the subprocess mid-tool-call.
        let stderr_handle = tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            let mut buf = Vec::new();
            let _ = reader.read_to_end(&mut buf).await;
            String::from_utf8_lossy(&buf).into_owned()
        });

        // ── Streaming loop ──────────────────────────────────────────────
        let mut lines = BufReader::new(stdout).lines();
        let mut full_text = String::new();
        let mut last_segment_text = String::new();
        let mut in_thinking = false;
        let mut snapshots: HashMap<PathBuf, Option<String>> = HashMap::new();
        let mut pending_writes: HashMap<String, (PathBuf, String)> = HashMap::new();
        let mut error_msg: Option<String> = None;
        let mut idle_count: u32 = 0;
        let mut cancelled = false;
        let mut session_id_captured: Option<String> = None;
        let mut pending_bg: Vec<PendingBg> = Vec::new();
        let mut result_seen = false;
        let mut killed_bg: Option<usize> = None;

        loop {
            let next = tokio::select! {
                biased;
                _ = self.cancel_token.cancelled() => {
                    cancelled = true;
                    break;
                }
                line = tokio::time::timeout(STREAM_IDLE_TIMEOUT, lines.next_line()) => line,
            };

            match next {
                Err(_elapsed) => {
                    idle_count += 1;
                    let elapsed_secs = idle_count * STREAM_IDLE_TIMEOUT.as_secs() as u32;
                    if let Ok(Some(_)) = child.try_wait() {
                        tracing::warn!(
                            "cursor subprocess exited during idle wait at {}s",
                            elapsed_secs
                        );
                        if !pending_bg.is_empty() {
                            killed_bg = Some(finish_all_pending_killed(
                                &mut pending_bg,
                                self.observer.as_ref(),
                            ));
                        }
                        break;
                    }
                    self.observer
                        .on_streaming_status(&if pending_bg.is_empty() {
                            format!("Working... ({}s elapsed, tools running)", elapsed_secs)
                        } else {
                            format!("{} ({}s elapsed)", bg_status(&pending_bg), elapsed_secs)
                        });
                    continue;
                }
                Ok(Ok(Some(line))) => {
                    idle_count = 0;
                    let Some(event) = parse_cursor_event(&line) else {
                        continue;
                    };
                    if self
                        .dispatch_event(
                            event,
                            &mut full_text,
                            &mut last_segment_text,
                            &mut in_thinking,
                            &mut snapshots,
                            &mut pending_writes,
                            &mut error_msg,
                            &mut session_id_captured,
                            &mut pending_bg,
                            &mut result_seen,
                        )
                        .await
                    {
                        break;
                    }
                }
                Ok(Ok(None)) => {
                    // EOF without a `result` event — surface stderr if any.
                    if !pending_bg.is_empty() {
                        killed_bg = Some(finish_all_pending_killed(
                            &mut pending_bg,
                            self.observer.as_ref(),
                        ));
                    }
                    break;
                }
                Ok(Err(e)) => {
                    error_msg = Some(format!("cursor stream read error: {e}"));
                    break;
                }
            }
        }

        if !pending_bg.is_empty() && killed_bg.is_none() {
            killed_bg = Some(finish_all_pending_killed(
                &mut pending_bg,
                self.observer.as_ref(),
            ));
        }

        if in_thinking {
            self.observer.on_reasoning(ReasoningPart::End);
        }

        // ── Cleanup / cancel handling ──────────────────────────────────
        if cancelled {
            tracing::info!("cursor session cancelled by host — killing subprocess");
            let _ = child.start_kill();
            self.observer
                .on_streaming_status("Cancelling — reverting in-flight edits...");
            let _ = tokio::time::timeout(PROCESS_WAIT_TIMEOUT, child.wait()).await;
        } else {
            // Wait for the subprocess to exit so we can surface its stderr
            // before returning. Bound to avoid wedging the chat loop.
            self.observer.on_streaming_status("Finalizing...");
            match tokio::time::timeout(PROCESS_WAIT_TIMEOUT, child.wait()).await {
                Ok(Ok(status)) => tracing::info!("cursor subprocess exited: {}", status),
                Ok(Err(e)) => tracing::warn!("waiting for cursor subprocess: {}", e),
                Err(_) => {
                    tracing::warn!(
                        "cursor subprocess did not exit within {}s, killing",
                        PROCESS_WAIT_TIMEOUT.as_secs()
                    );
                    let _ = child.start_kill();
                }
            }
        }

        let stderr_text = stderr_handle.await.unwrap_or_default();

        // ── Surface a final assistant / system message ─────────────────
        if full_text.is_empty() && !last_segment_text.is_empty() {
            // No deltas were captured but the consolidated `assistant`
            // event(s) carried text — fall back to that so the user sees
            // the model's reply even if `--stream-partial-output` got
            // disabled by a future CLI flag change.
            full_text = last_segment_text.clone();
        }

        // ── Snapshot revert + Write Gate proposals ──────────────────────
        //
        // Walk every file we snapshotted at tool-call-start. For each:
        //   1. Re-read disk; this is what the CLI's tool ultimately wrote.
        //   2. Compare against snapshot. If unchanged, skip.
        //   3. Drift-check: read disk again to make sure nothing else
        //      raced in. If the second read differs, bail with a system
        //      message rather than clobbering a concurrent writer.
        //   4. Revert (write snapshot bytes back, or unlink for new files).
        //   5. Propose the new content (or deletion) through the Write Gate.
        //
        // Mirrors the post-stream loop in `agent_session::claude::run_claude_turn`.
        if !snapshots.is_empty() {
            let total = snapshots.len();
            self.observer.on_streaming_status(&format!(
                "Processing {} file change{}...",
                total,
                if total == 1 { "" } else { "s" }
            ));
            let entries: Vec<(PathBuf, Option<String>)> = snapshots.into_iter().collect();
            for (i, (abs_path, original)) in entries.iter().enumerate() {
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
                if total > 1 {
                    self.observer.on_streaming_status(&format!(
                        "Processing file {}/{}...",
                        i + 1,
                        total
                    ));
                }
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
                        "⚠ Disk drifted on {} between tool completion and revert — \
                         skipping revert and proposal to avoid clobbering a concurrent write.",
                        abs_path.display()
                    );
                    tracing::warn!("{}", msg);
                    self.observer.on_message_complete("system", &msg);
                    continue;
                }
                // Revert.
                let revert_result = match original {
                    Some(orig) => tokio::fs::write(abs_path, orig).await,
                    None => match tokio::fs::remove_file(abs_path).await {
                        Ok(()) => Ok(()),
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

        // Capture session id on the session struct so AgentSession::continuity_handle
        // can return it for the M4 conversation ledger.
        if let Some(id) = session_id_captured {
            self.handle = Some(ContinuityHandle::CursorThreadId(id));
        }

        // Terminal message: either the agent's reply, an explicit error,
        // or a cancellation note.
        if cancelled {
            self.observer
                .on_message_complete("system", "Cancelled by user.");
        } else if let Some(msg) = error_msg.clone() {
            let hint = if is_auth_error(&stderr_text) || is_auth_error(&msg) {
                "\n\nTo re-authenticate, run `agent login` in a terminal, then retry."
            } else {
                ""
            };
            let body = if msg.is_empty() {
                format!("cursor `agent` reported an error.{hint}")
            } else {
                format!("Error: {msg}{hint}")
            };
            self.observer.on_message_complete("system", &body);
        } else if !full_text.is_empty() {
            self.observer.on_message_complete("assistant", &full_text);
        } else if !stderr_text.trim().is_empty() {
            let hint = if is_auth_error(&stderr_text) {
                "\n\nTo re-authenticate, run `agent login` in a terminal, then retry."
            } else {
                ""
            };
            self.observer.on_message_complete(
                "system",
                &format!(
                    "cursor `agent` produced no output.\n{}{hint}",
                    stderr_text.trim()
                ),
            );
        } else {
            self.observer.on_message_complete(
                "system",
                "cursor `agent` produced no output. \
                 Check that the agent is logged in (`agent whoami`).",
            );
        }

        if let Some(n) = killed_bg
            && !cancelled
        {
            self.observer.on_message_complete(
                "system",
                &format!(
                    "Cursor ended the turn while {n} background agent(s) were still running. \
                     Those agents were stopped with the session and their findings were not returned."
                ),
            );
        }

        if error_msg.is_some() && !cancelled {
            anyhow::bail!("cursor turn failed");
        }
        Ok(())
    }

    /// Dispatch a single parsed [`CursorEvent`] against the streaming
    /// state. Returns `true` when the caller should break out of the
    /// streaming loop (terminal `result` with no in-flight Task/Agent).
    #[allow(clippy::too_many_arguments)]
    async fn dispatch_event(
        &mut self,
        event: CursorEvent,
        full_text: &mut String,
        last_segment_text: &mut String,
        in_thinking: &mut bool,
        snapshots: &mut HashMap<PathBuf, Option<String>>,
        pending_writes: &mut HashMap<String, (PathBuf, String)>,
        error_msg: &mut Option<String>,
        session_id_captured: &mut Option<String>,
        pending_bg: &mut Vec<PendingBg>,
        result_seen: &mut bool,
    ) -> bool {
        match event {
            CursorEvent::SystemInit { session_id, model } => {
                // Passed on as it is: Cursor may give a display name (`Auto`).
                if !model.is_empty() {
                    self.observer.on_model_reported(&model);
                }
                if !session_id.is_empty() {
                    self.observer.on_cursor_session_started(&session_id);
                    *session_id_captured = Some(session_id);
                }
                false
            }
            CursorEvent::UserEcho => false,
            CursorEvent::AssistantDelta(text) => {
                if *in_thinking {
                    self.observer.on_reasoning(ReasoningPart::End);
                    *in_thinking = false;
                }
                self.observer.on_stream_chunk(&text);
                full_text.push_str(&text);
                false
            }
            CursorEvent::AssistantSegment(text) => {
                // Don't print — the deltas already covered this segment.
                // We retain the text as a fallback for the (unlikely) case
                // where the CLI emitted no deltas for a turn.
                *last_segment_text = text;
                false
            }
            CursorEvent::ThinkingDelta(text) => {
                if !*in_thinking {
                    self.observer.on_reasoning(ReasoningPart::Start);
                    *in_thinking = true;
                }
                self.observer.on_reasoning(ReasoningPart::Text(&text));
                false
            }
            CursorEvent::ThinkingCompleted => {
                if *in_thinking {
                    self.observer.on_reasoning(ReasoningPart::End);
                    *in_thinking = false;
                }
                false
            }
            CursorEvent::ToolCallStarted {
                id,
                name,
                args_json,
            } => {
                if *in_thinking {
                    self.observer.on_reasoning(ReasoningPart::End);
                    *in_thinking = false;
                }
                let tool_label = tool_display_name(&name);
                self.observer.on_tool_call_started(&tool_label);
                self.observer
                    .on_streaming_status(&format!("Using {}...", tool_label));

                if is_subagent_tool_name(&tool_label) {
                    let args: serde_json::Value =
                        serde_json::from_str(&args_json).unwrap_or(serde_json::Value::Null);
                    register_pending_bg(
                        pending_bg,
                        "",
                        &id,
                        &subagent_description(&args),
                        self.observer.as_ref(),
                    );
                }

                // Snapshot the target file BEFORE the tool finishes. The
                // CLI runs the tool concurrently with NDJSON emission, so
                // by the time we see `completed` the file may already
                // contain the new content. Reading on `started` gives us
                // the pre-change baseline most of the time; we still
                // drift-check post-stream before reverting.
                if let Some((rel_or_abs, proposed)) = write_tool_args(&name, &args_json) {
                    let abs_path = if rel_or_abs.is_absolute() {
                        rel_or_abs.clone()
                    } else {
                        self.workspace_root.join(&rel_or_abs)
                    };
                    // Host capture records the turn's changes itself; an
                    // empty map also skips the post-stream revert/propose.
                    if !self.host_capture && !snapshots.contains_key(&abs_path) {
                        let snapshot = match tokio::fs::read_to_string(&abs_path).await {
                            Ok(s) => Some(s),
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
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
                            "Snapshot before cursor tool {}: {} ({})",
                            tool_label,
                            abs_path.display(),
                            match &snapshot {
                                Some(s) => format!("{} bytes", s.len()),
                                None => "did not exist".to_string(),
                            }
                        );
                        snapshots.insert(abs_path.clone(), snapshot);
                    }
                    pending_writes.insert(id, (abs_path, proposed));
                }
                false
            }
            CursorEvent::ToolCallCompleted { id, name, .. } => {
                if let Some((abs_path, _)) = pending_writes.remove(&id) {
                    self.observer
                        .on_files_written(&[crate::write_claims::FileWrite::unknown(abs_path)]);
                }
                if is_subagent_tool_name(&tool_display_name(&name)) {
                    finish_pending_bg(pending_bg, "", &id, "completed", "", self.observer.as_ref());
                    if *result_seen && pending_bg.is_empty() {
                        return true;
                    }
                }
                false
            }
            CursorEvent::ResultSuccess { text, usage, .. } => {
                if let Some(u) = usage.as_ref() {
                    tracing::info!(
                        target: "turn_metrics",
                        provider = "cursor",
                        input_tokens = u.input_tokens,
                        output_tokens = u.output_tokens,
                        "turn_token_usage"
                    );
                    self.observer
                        .on_turn_token_usage(&crate::acp::protocol::TokenUsage {
                            input_tokens: u.input_tokens,
                            cache_creation_input_tokens: 0,
                            cache_read_input_tokens: 0,
                            output_tokens: u.output_tokens,
                        });
                }
                if full_text.is_empty() && !text.is_empty() {
                    *full_text = text;
                }
                *result_seen = true;
                if pending_bg.is_empty() {
                    true
                } else {
                    self.observer.on_streaming_status(&bg_status(pending_bg));
                    false
                }
            }
            CursorEvent::ResultError { message, usage } => {
                if let Some(u) = usage.as_ref() {
                    self.observer
                        .on_turn_token_usage(&crate::acp::protocol::TokenUsage {
                            input_tokens: u.input_tokens,
                            cache_creation_input_tokens: 0,
                            cache_read_input_tokens: 0,
                            output_tokens: u.output_tokens,
                        });
                }
                *error_msg = Some(message);
                true
            }
        }
    }
}

/// Append a `<workspace_folders>` hint to the user message listing
/// sibling-folder roots. Cursor's CLI has no documented multi-root flag,
/// so this is the same fallback the Codex app-server path uses for
/// workspace-mode awareness.
fn embed_workspace_folders(
    user_message: &str,
    workspace_root: &Path,
    additional_roots: &[PathBuf],
) -> String {
    if additional_roots.is_empty() {
        return user_message.to_string();
    }
    let mut hint = String::from("\n\n<workspace_folders>\n");
    hint.push_str(&format!("primary: {}\n", workspace_root.display()));
    for r in additional_roots {
        if r.as_os_str().is_empty() || r == workspace_root {
            continue;
        }
        hint.push_str(&format!("sibling: {}\n", r.display()));
    }
    hint.push_str("</workspace_folders>\n");
    hint.push_str(
        "Read freely from any folder above. File edits land in the primary cwd by default.",
    );
    format!("{user_message}{hint}")
}

#[async_trait::async_trait]
impl AgentSession for CursorSession {
    async fn send_turn(
        &mut self,
        turn: Turn,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<UnifiedStreamEvent>> + Send>>> {
        self.run_cursor_turn(&turn).await?;
        // Phase 1 returns an empty stream — events flow through the
        // observer. A later milestone migrates the TUI to consume the
        // stream directly, matching the Claude/Codex path.
        Ok(Box::pin(futures::stream::empty()))
    }

    fn continuity_mode(&self) -> ContinuityMode {
        self.profile.continuity_mode
    }

    fn continuity_handle(&self) -> Option<&ContinuityHandle> {
        self.handle.as_ref()
    }

    async fn close(self: Box<Self>) {
        // Subprocess is spawned per send_turn and torn down before that
        // future resolves — nothing to release here in phase 1.
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feed raw Cursor stream lines to a session that reports to `observer`.
    async fn dispatch_lines(observer: Box<dyn AcpObserver>, root: &Path, lines: &[&str]) {
        use crate::swarm::backend::cursor::parse_cursor_event;

        struct NoGate;
        impl crate::observer::WriteGateObserver for NoGate {
            fn on_proposal_created(&self, _: &crate::types::WriteProposal) {}
            fn on_proposal_updated(&self, _: u64) {}
            fn on_proposal_finalized(&self, _: &str) {}
        }

        let mut session = CursorSession::new(SessionConstruction {
            write_gate: Arc::new(Mutex::new(WriteGatePipeline::new(
                crate::write_gate::WriteMode::Interactive,
                Box::new(NoGate),
            ))),
            observer,
            model: "cursor:auto".into(),
            ollama_base_url: None,
            workspace_root: root.to_path_buf(),
            additional_roots: vec![],
            agent_id: "t".into(),
            conv_id: None,
            options: crate::acp::session::AgentOptions {
                host_capture: true,
                ..Default::default()
            },
            profile: crate::context_planner::build_provider_profile(
                &crate::context_planner::ModelSpec::parse("cursor:auto"),
                &crate::context_planner::RuntimeConfig::default(),
            ),
            cancel_token: CancellationToken::new(),
            mcp_server: None,
        });

        let mut full_text = String::new();
        let mut last_segment = String::new();
        let mut in_thinking = false;
        let mut snapshots = HashMap::new();
        let mut pending_writes = HashMap::new();
        let mut error_msg = None;
        let mut session_id = None;
        let mut pending_bg = Vec::new();
        let mut result_seen = false;
        for line in lines {
            let event = parse_cursor_event(line).unwrap();
            session
                .dispatch_event(
                    event,
                    &mut full_text,
                    &mut last_segment,
                    &mut in_thinking,
                    &mut snapshots,
                    &mut pending_writes,
                    &mut error_msg,
                    &mut session_id,
                    &mut pending_bg,
                    &mut result_seen,
                )
                .await;
        }
    }

    #[tokio::test]
    async fn completed_write_tool_reports_files_written() {
        use crate::observer::test_support::FilesWrittenRecorder;
        use crate::write_claims::FileWrite;

        struct Fwd(Arc<FilesWrittenRecorder>);
        impl AcpObserver for Fwd {
            fn on_stream_chunk(&self, _: &str) {}
            fn on_tool_call_started(&self, _: &str) {}
            fn on_streaming_status(&self, _: &str) {}
            fn on_message_complete(&self, _: &str, _: &str) {}
            fn on_proposal_deferred(&self, _: &Path, _: Option<&str>, _: &str) {}
            fn on_files_written(&self, writes: &[FileWrite]) {
                self.0.on_files_written(writes);
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let recorder = Arc::new(FilesWrittenRecorder::default());
        dispatch_lines(
            Box::new(Fwd(recorder.clone())),
            dir.path(),
            &[
                r#"{"type":"tool_call","subtype":"started","call_id":"c1","tool_call":{"writeToolCall":{"args":{"path":"w.txt","fileText":"hi"}}}}"#,
                r#"{"type":"tool_call","subtype":"started","call_id":"c2","tool_call":{"readToolCall":{"args":{"path":"r.txt"}}}}"#,
                r#"{"type":"tool_call","subtype":"completed","call_id":"c2","tool_call":{"readToolCall":{"result":{}}}}"#,
                r#"{"type":"tool_call","subtype":"completed","call_id":"c1","tool_call":{"writeToolCall":{"result":{}}}}"#,
            ],
        )
        .await;
        assert_eq!(
            recorder.writes(),
            vec![FileWrite::unknown(dir.path().join("w.txt"))]
        );
    }

    /// Reasoning goes to `on_reasoning` and not into the text, and a tool call
    /// ends it.
    #[tokio::test]
    async fn reasoning_is_reported_apart_from_the_text() {
        #[derive(Clone, Default)]
        struct Seen(Arc<std::sync::Mutex<Vec<String>>>);
        impl Seen {
            fn note(&self, what: String) {
                self.0.lock().unwrap().push(what);
            }
        }
        impl AcpObserver for Seen {
            fn on_stream_chunk(&self, text: &str) {
                self.note(format!("text {text}"));
            }
            fn on_reasoning(&self, part: ReasoningPart<'_>) {
                self.note(format!("{part:?}"));
            }
            fn on_tool_call_started(&self, _: &str) {
                self.note("tool".into());
            }
            fn on_streaming_status(&self, _: &str) {}
            fn on_message_complete(&self, _: &str, _: &str) {}
            fn on_proposal_deferred(&self, _: &Path, _: Option<&str>, _: &str) {}
        }

        let dir = tempfile::tempdir().unwrap();
        let seen = Seen::default();
        let thinking = r#"{"type":"thinking","subtype":"delta","text":"hm","session_id":"s-1","timestamp_ms":1}"#;
        dispatch_lines(
            Box::new(seen.clone()),
            dir.path(),
            &[
                thinking,
                r#"{"type":"tool_call","subtype":"started","call_id":"c1","tool_call":{"readToolCall":{"args":{"path":"r.txt"}}}}"#,
                thinking,
                r#"{"type":"thinking","subtype":"completed","session_id":"s-1","timestamp_ms":1}"#,
            ],
        )
        .await;
        let block = ["Start", "Text(\"hm\")", "End"];
        let expected: Vec<&str> = block.into_iter().chain(["tool"]).chain(block).collect();
        assert_eq!(*seen.0.lock().unwrap(), expected);
    }

    #[tokio::test]
    async fn the_init_event_reports_its_model() {
        #[derive(Clone, Default)]
        struct Models(Arc<std::sync::Mutex<Vec<String>>>);
        impl AcpObserver for Models {
            fn on_stream_chunk(&self, _: &str) {}
            fn on_tool_call_started(&self, _: &str) {}
            fn on_streaming_status(&self, _: &str) {}
            fn on_message_complete(&self, _: &str, _: &str) {}
            fn on_proposal_deferred(&self, _: &Path, _: Option<&str>, _: &str) {}
            fn on_model_reported(&self, model: &str) {
                self.0.lock().unwrap().push(model.to_string());
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let models = Models::default();
        dispatch_lines(
            Box::new(models.clone()),
            dir.path(),
            &[
                r#"{"type":"system","subtype":"init","session_id":"s1","model":"Auto"}"#,
                // An init without a model reports nothing.
                r#"{"type":"system","subtype":"init","session_id":"s1"}"#,
            ],
        )
        .await;
        assert_eq!(*models.0.lock().unwrap(), ["Auto"]);
    }

    #[test]
    fn embed_workspace_folders_returns_original_when_no_siblings() {
        let msg = "do the thing";
        assert_eq!(
            embed_workspace_folders(msg, Path::new("/work/proj"), &[]),
            msg
        );
    }

    #[test]
    fn embed_workspace_folders_lists_siblings_and_skips_workspace_root() {
        let msg = "do the thing";
        let workspace = PathBuf::from("/work/proj");
        let siblings = vec![
            PathBuf::from("/work/lib-a"),
            PathBuf::from("/work/proj"), // skip — same as workspace root
            PathBuf::from("/work/lib-b"),
        ];
        let out = embed_workspace_folders(msg, &workspace, &siblings);
        assert!(out.contains("do the thing"));
        assert!(out.contains("<workspace_folders>"));
        assert!(out.contains("primary: /work/proj"));
        assert!(out.contains("sibling: /work/lib-a"));
        assert!(out.contains("sibling: /work/lib-b"));
        // The dedup rule: workspace root must not show up as a sibling
        // even when the caller mistakenly passes it.
        let sibling_workspace = "sibling: /work/proj".to_string();
        assert!(
            !out.contains(&sibling_workspace),
            "workspace root must not be listed as a sibling"
        );
        assert!(out.contains("</workspace_folders>"));
    }
}
