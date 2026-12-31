//! Claude Code subprocess backend.
//!
//! Implements [`AgentBackend`] by spawning a `claude` subprocess and mapping
//! its NDJSON [`StreamEvent`](crate::acp::protocol::StreamEvent) output
//! into the unified [`UnifiedStreamEvent`] stream.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use anyhow::{Context, Result};
use futures::Stream;
use tokio_stream::wrappers::ReceiverStream;

use crate::acp::protocol::StreamEvent;
use crate::acp::session::{AcpSession, AgentOptions};
use crate::acp::turn::{BG_WAKE_GRACE, TurnCompletion, TurnProgress};
use crate::agent_guard::write_rail::WriteRail;
use crate::write_claims::FileWrite;

use super::shared::request_prompt;
use super::{
    AgentBackend, Capabilities, CompletionRequest, RetrievalToolset, StopReason, TokenUsage,
    UnifiedStreamEvent,
};

/// Backend that spawns Claude Code as a subprocess.
pub struct ClaudeCodeBackend {
    model: String,
    display_name: String,
}

impl ClaudeCodeBackend {
    pub fn new(model: &str) -> Self {
        Self {
            model: model.to_string(),
            display_name: format!("claude:{}", model),
        }
    }
}

#[async_trait::async_trait]
impl AgentBackend for ClaudeCodeBackend {
    async fn stream_completion(
        &self,
        request: CompletionRequest,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<UnifiedStreamEvent>> + Send>>> {
        let system_prompt = request.system_prompt.as_deref().unwrap_or("");
        let prompt = request_prompt(&request);
        let allowed_tools: Vec<&str> = request.allowed_tools.iter().map(|s| s.as_str()).collect();
        let file_attachments: Vec<&std::path::Path> = request
            .file_attachments
            .iter()
            .map(|p| p.as_path())
            .collect();
        let additional_roots: Vec<&std::path::Path> = request
            .additional_roots
            .iter()
            .map(|p| p.as_path())
            .collect();

        // M6: `resume_session_id` deprecated; swarm work units are one-shot
        // (no resume), so this is always None. Allow stays until M10.
        // Tool surface defaults to the legacy hardcoded set — swarm
        // backends pre-date the workspace-driven config and don't have
        // a workspace handle here. Override via the `agent.*Tools`
        // settings is plumbed for chat sessions (see TUI side_panel).
        #[allow(deprecated)]
        let options = AgentOptions {
            effort: request.effort.unwrap_or_else(|| "off".to_string()),
            max_tokens: request.max_tokens.unwrap_or(16384),
            auto_approve: request.auto_approve,
            suppress_hooks: request.suppress_hooks,
            available_tools: None,
            approved_tools: None,
            resume_session_id: None,
            agents_json: request
                .extra
                .iter()
                .find(|(k, _)| k == "agents_json")
                .map(|(_, v)| v.as_str().into()),
            skip_native_instructions: crate::instructions::is_active(
                &request.workspace_root,
                &request.additional_roots,
            ),
            // Nobody answers a question during a run.
            write_rail: WriteRail::resolve(
                &request.workspace_root,
                &request.additional_roots,
                false,
            )
            .map(Box::new),
            claims: request.claims.clone(),
            ..AgentOptions::default()
        };

        // `agents_json` is consumed above (reach-probe second pass). Other
        // `extra { ... }` keys are still unused — log them so DSL knobs
        // aren't silently dropped.
        for (k, v) in &request.extra {
            if k == "agents_json" {
                continue;
            }
            tracing::debug!(
                target: "backend.claude",
                key = %k,
                value = %v,
                "ignoring extra key (claude backend does not consume this yet)"
            );
        }

        let session = AcpSession::spawn(
            &self.model,
            &request.workspace_root,
            &prompt,
            system_prompt,
            &allowed_tools,
            &allowed_tools,
            &options,
            &file_attachments,
            &additional_roots,
        )?;

        let (tx, rx) = tokio::sync::mpsc::channel::<Result<UnifiedStreamEvent>>(64);
        let root = request.workspace_root.clone();

        // Spawn a task that reads NDJSON events and maps them to unified events.
        tokio::spawn(async move {
            let result = drive_session(session, tx.clone(), root).await;
            if let Err(e) = result {
                let _ = tx
                    .send(Ok(UnifiedStreamEvent::Error(format!("{:#}", e))))
                    .await;
                let _ = tx
                    .send(Ok(UnifiedStreamEvent::Done(StopReason::Error)))
                    .await;
            }
        });

        Ok(Box::pin(ReceiverStream::new(rx)))
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            tool_use: true,
            streaming: true,
            vision: true,
            extended_thinking: true,
            max_context_tokens: 200_000,
            supports_system_prompt: true,
            // Claude proposes file edits via native Write/Edit/MultiEdit
            // tool calls — never via in-band <file> markup. Setting this
            // false suppresses the file-block instruction in the system
            // prompt (see swarm::backend::shared::default_editor_system_prompt).
            supports_file_blocks: false,
            // PUSH→PULL Phase 1: the host wires the gaviero MCP server for
            // Claude (.mcp.json via config_synth), so the always-on retrieval
            // tools are live. Symbols stay off (enrichment sidecar off by default).
            retrieval: RetrievalToolset {
                graph_and_memory: true,
                symbols: false,
                exposed: vec![],
            },
        }
    }

    fn name(&self) -> &str {
        &self.display_name
    }

    async fn health_check(&self) -> Result<()> {
        let output = crate::util::spawn::agent_command("claude")
            .arg("--version")
            .output()
            .await
            .context("claude binary not found")?;
        if output.status.success() {
            Ok(())
        } else {
            anyhow::bail!("claude --version exited with {}", output.status)
        }
    }
}

/// Drive the ACP session to completion, sending unified events through the channel.
///
/// Claude proposals flow through native tool calls (`Write`/`Edit`/`MultiEdit`),
/// not through in-band file-block markup. The text stream is forwarded as
/// `TextDelta` only; no in-band parser runs here.
async fn drive_session(
    mut session: AcpSession,
    tx: tokio::sync::mpsc::Sender<Result<UnifiedStreamEvent>>,
    root: PathBuf,
) -> Result<()> {
    // Edit-tool calls hashed at start, claimed on success.
    let mut tracker = EditClaimTracker::default();
    // Whether the message currently being assembled arrived as
    // `ContentDelta`s — see `assistant_text_fallback`.
    let mut streamed_text = false;
    // Set when stdout hits EOF before the turn completed.
    let mut eof_before_done = false;
    // A non-error `result` arrived, so an EOF is a clean end even if the
    // turn never reached `TurnProgress::Complete`.
    let mut saw_result = false;
    let mut any_text = false;
    // A unit that launches background agents spans several parent turns;
    // stopping at the first `result` would kill_on_drop the agents.
    let mut completion = TurnCompletion::default();
    loop {
        let awaiting_wake = completion.awaiting_wake();
        let wake_grace = async move {
            if awaiting_wake {
                tokio::time::sleep(BG_WAKE_GRACE).await
            } else {
                std::future::pending().await
            }
        };
        // Abandonment check. `tx.send(...).is_err()` below only fires on the
        // *next* event, which never arrives when a subprocess wedges — the
        // exact case the dispatch budget exists for. Racing `closed()` against
        // the wait means dropping the stream (timeout, cancel) drops the
        // session here and `kill_on_drop` reaps the child, instead of leaving
        // it running against the provider's API.
        let event = tokio::select! {
            biased;
            _ = tx.closed() => return Ok(()),
            e = session.next_event() => e,
            _ = wake_grace => {
                tracing::warn!(
                    target: "backend.claude",
                    "Claude did not resume after its background agents finished; ending turn"
                );
                let _ = tx
                    .send(Ok(UnifiedStreamEvent::Done(StopReason::EndTurn)))
                    .await;
                break;
            }
        };
        match event {
            Ok(Some(event)) => {
                let progress = completion.observe(&event);
                if progress == TurnProgress::WakeTurn
                    && any_text
                    && tx
                        .send(Ok(UnifiedStreamEvent::TextDelta("\n\n".into())))
                        .await
                        .is_err()
                {
                    return Ok(());
                }
                if let StreamEvent::ResultEvent { is_error, .. } = &event {
                    // An error ends the unit at once. Claude's cost is
                    // cumulative per session and the runner sums `Usage`, so
                    // only the completing `result` is forwarded.
                    if !*is_error && progress != TurnProgress::Complete {
                        saw_result = true;
                        continue;
                    }
                }
                if matches!(event, StreamEvent::ContentDelta(_)) {
                    streamed_text = true;
                }
                // Replay a whole assistant message's text when nothing
                // streamed for it, then reset for the next message.
                let fallback = assistant_text_fallback(&event, streamed_text);
                if matches!(event, StreamEvent::AssistantMessage { .. }) {
                    streamed_text = false;
                }

                if let Some(ev) = tracker.observe(&event, &root)
                    && tx.send(Ok(ev)).await.is_err()
                {
                    return Ok(());
                }
                let mut unified = map_acp_event(&event);
                if let Some(text) = fallback {
                    unified.insert(0, UnifiedStreamEvent::TextDelta(text));
                }
                for ev in unified {
                    if matches!(ev, UnifiedStreamEvent::TextDelta(_)) {
                        any_text = true;
                    }
                    if tx.send(Ok(ev)).await.is_err() {
                        return Ok(()); // receiver dropped
                    }
                }

                // The completing (or an error) `result` ends the stream.
                if matches!(event, StreamEvent::ResultEvent { .. }) {
                    break;
                }
            }
            Ok(None) => {
                // Emitting the terminal event is deferred until after
                // `wait()` below, which is what tells us whether this EOF
                // was a clean end of turn or a dead subprocess.
                eof_before_done = true;
                break;
            }
            Err(e) => {
                let _ = tx
                    .send(Ok(UnifiedStreamEvent::Error(format!("{:#}", e))))
                    .await;
                let _ = tx
                    .send(Ok(UnifiedStreamEvent::Done(StopReason::Error)))
                    .await;
                break;
            }
        }
    }

    let status = session.wait().await;

    if eof_before_done && saw_result {
        // The parent reported its turns but the CLI exited before the
        // background agents finished; the transcript so far stands.
        tracing::warn!(
            target: "backend.claude",
            "claude exited with background agents still running"
        );
        let _ = tx
            .send(Ok(UnifiedStreamEvent::Done(StopReason::EndTurn)))
            .await;
    } else if eof_before_done {
        // stdout closed before any `result` line: the CLI died before it
        // could report — bad flag, failed auth, crash. A non-zero exit here
        // is an error, not a clean end of turn; reporting `EndTurn` gave the
        // runner an empty, successful transcript and left the operator with
        // no diagnostic at all. stderr is the only place the reason lives.
        let failed = status.as_ref().map(|s| !s.success()).unwrap_or(true);
        if failed {
            let stderr = session.stderr_output_final().await;
            let code = match status.as_ref() {
                Ok(s) => match s.code() {
                    Some(c) => c.to_string(),
                    None => "signal".to_string(),
                },
                Err(e) => format!("unknown ({e})"),
            };
            let detail = if stderr.trim().is_empty() {
                "no stderr output".to_string()
            } else {
                stderr
            };
            let msg =
                format!("claude exited with status {code} before producing a result: {detail}");
            tracing::error!(target: "backend.claude", "{}", msg);
            let _ = tx.send(Ok(UnifiedStreamEvent::Error(msg))).await;
            let _ = tx
                .send(Ok(UnifiedStreamEvent::Done(StopReason::Error)))
                .await;
        } else {
            let _ = tx
                .send(Ok(UnifiedStreamEvent::Done(StopReason::EndTurn)))
                .await;
        }
    }

    Ok(())
}

/// Text to replay for `event`, or `None` when there is nothing to recover.
///
/// `--include-partial-messages` normally delivers assistant text as
/// `ContentDelta`s; the trailing `AssistantMessage` repeats it and is mapped
/// for its `tool_uses` only, so replaying its text would double the
/// transcript. Synthetic messages carry no deltas at all — an API error
/// ("There's an issue with the selected model …") arrives as a single
/// `AssistantMessage` — and dropping their text is how a 404 became a silent
/// empty turn. Forwarded subagent messages (`parent_tool_use_id`) are left
/// alone: they belong to a nested transcript, not this one.
fn assistant_text_fallback(event: &StreamEvent, streamed_text: bool) -> Option<String> {
    match event {
        StreamEvent::AssistantMessage {
            text,
            parent_tool_use_id: None,
            ..
        } if !streamed_text && !text.trim().is_empty() => Some(text.clone()),
        _ => None,
    }
}

/// Map a single ACP protocol event into zero or more unified events.
///
/// Pure function for testability. Claude file edits flow exclusively through
/// native tool calls (`Write`/`Edit`/`MultiEdit`); this mapper never emits
/// `UnifiedStreamEvent::FileBlock` from text content.
pub fn map_acp_event(event: &StreamEvent) -> Vec<UnifiedStreamEvent> {
    let mut out = Vec::new();

    match event {
        StreamEvent::ContentDelta(text) => {
            out.push(UnifiedStreamEvent::TextDelta(text.clone()));
        }
        StreamEvent::ToolUseStart { .. } => {
            // ACP streams `tool_use_start` before the input JSON has finished
            // arriving, so we have no args to attach. Defer the unified
            // `ToolCallStart` to `AssistantMessage`, which carries each
            // tool_use with its full input — the only point where we can emit
            // a rich summary downstream.
        }
        StreamEvent::ToolInputDelta(json) => {
            // We don't have a tool_use_id in scope for ToolInputDelta.
            // The ACP protocol emits these after ToolUseStart, but the delta
            // doesn't carry the id. We emit with empty id — the runner can
            // correlate by order.
            out.push(UnifiedStreamEvent::ToolCallDelta {
                id: String::new(),
                args_chunk: json.clone(),
            });
        }
        StreamEvent::AssistantMessage { tool_uses, .. } => {
            // `tool_uses` carries the full input JSON per call. Emit a single
            // ToolCallStart-with-args per tool plus the matching ToolCallEnd
            // so downstream observers can format a rich summary.
            for tu in tool_uses {
                out.push(UnifiedStreamEvent::ToolCallStart {
                    id: tu.name.clone(),
                    name: tu.name.clone(),
                    args: tu.input.clone(),
                });
                out.push(UnifiedStreamEvent::ToolCallEnd {
                    id: tu.name.clone(),
                });
            }
        }
        StreamEvent::ResultEvent {
            is_error,
            result_text,
            duration_ms,
            cost_usd,
            usage,
            ..
        } => {
            if *is_error {
                out.push(UnifiedStreamEvent::Error(result_text.clone()));
                out.push(UnifiedStreamEvent::Done(StopReason::Error));
            } else {
                let (input_tokens, output_tokens) = match usage {
                    Some(u) => (u.prefix_tokens(), u.output_tokens),
                    None => (0, 0),
                };
                out.push(UnifiedStreamEvent::Usage(TokenUsage {
                    input_tokens,
                    output_tokens,
                    cost_usd: *cost_usd,
                    duration_ms: *duration_ms,
                }));
                out.push(UnifiedStreamEvent::Done(StopReason::EndTurn));
            }
        }
        StreamEvent::ThinkingDelta(text) => {
            out.push(UnifiedStreamEvent::ThinkingDelta(text.clone()));
        }
        StreamEvent::SystemInit { .. } => {
            // Filtered out — not meaningful for the unified stream
        }
        StreamEvent::TaskStarted { .. }
        | StreamEvent::TaskNotification { .. }
        | StreamEvent::BackgroundTasksChanged { .. }
        | StreamEvent::CompactBoundary { .. }
        | StreamEvent::UserToolResults { .. } => {
            // Background-agent lifecycle: consumed by `TurnCompletion` in
            // `drive_session` to decide which `result` ends the unit.
        }
        StreamEvent::Unknown(_) => {
            // Filtered out — forward-compatibility passthrough
        }
        StreamEvent::PermissionRequest { .. } => {
            // Swarm agents run with auto-approve; permission requests are not expected.
            // If one arrives, it is silently ignored (the subprocess will time out and deny).
        }
    }

    out
}

/// Pairs Claude edit-tool `tool_use`s with their results to emit
/// [`UnifiedStreamEvent::FilesWritten`]: each file is hashed when the
/// `tool_use` arrives (before Claude runs the tool) and claimed when its
/// result reports success.
#[derive(Default)]
struct EditClaimTracker {
    pending: HashMap<String, FileWrite>,
}

impl EditClaimTracker {
    fn observe(&mut self, event: &StreamEvent, root: &Path) -> Option<UnifiedStreamEvent> {
        match event {
            StreamEvent::AssistantMessage { tool_uses, .. } => {
                for tu in tool_uses {
                    if tu.id.is_empty()
                        || !crate::acp::session::HOST_CAPTURED_EDIT_TOOLS.contains(&tu.name.as_str())
                    {
                        continue;
                    }
                    let key = if tu.name == "NotebookEdit" {
                        "notebook_path"
                    } else {
                        "file_path"
                    };
                    let Some(fp) = tu.input.get(key).and_then(|v| v.as_str()) else {
                        continue;
                    };
                    let abs = if Path::new(fp).is_absolute() {
                        PathBuf::from(fp)
                    } else {
                        root.join(fp)
                    };
                    self.pending
                        .insert(tu.id.clone(), FileWrite::before_now(abs));
                }
                None
            }
            StreamEvent::UserToolResults { results } => {
                let mut written = Vec::new();
                for r in results {
                    if let Some(w) = self.pending.remove(&r.tool_use_id)
                        && !r.is_error
                    {
                        written.push(w);
                    }
                }
                (!written.is_empty()).then_some(UnifiedStreamEvent::FilesWritten(written))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::protocol::ToolUseInfo;

    #[test]
    fn edit_claim_tracker_hashes_at_tool_start_and_emits_on_success() {
        use crate::acp::protocol::ToolResultInfo;
        use crate::write_claims::Before;
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.txt");
        std::fs::write(&a, "old").unwrap();
        let mut tracker = EditClaimTracker::default();
        let assistant = |id: &str| StreamEvent::AssistantMessage {
            text: String::new(),
            tool_uses: vec![ToolUseInfo {
                name: "Write".into(),
                input: serde_json::json!({ "file_path": "a.txt", "content": "new" }),
                id: id.into(),
            }],
            parent_tool_use_id: None,
        };
        let results = |id: &str, is_error: bool| StreamEvent::UserToolResults {
            results: vec![ToolResultInfo {
                tool_use_id: id.into(),
                content: String::new(),
                is_error,
            }],
        };

        assert_eq!(tracker.observe(&assistant("t1"), dir.path()), None);
        // Claude runs the tool after the hash was taken.
        std::fs::write(&a, "new").unwrap();
        assert_eq!(
            tracker.observe(&results("t1", false), dir.path()),
            Some(UnifiedStreamEvent::FilesWritten(vec![FileWrite {
                path: a.clone(),
                before: Before::Hash(crate::turn_capture::store::hash_bytes(b"old")),
            }]))
        );

        // A failing result claims nothing (and forgets the call).
        assert_eq!(tracker.observe(&assistant("t2"), dir.path()), None);
        assert_eq!(tracker.observe(&results("t2", true), dir.path()), None);
        assert_eq!(tracker.observe(&results("t2", false), dir.path()), None);
        // Non-edit tools are ignored.
        let bash = StreamEvent::AssistantMessage {
            text: String::new(),
            tool_uses: vec![ToolUseInfo {
                name: "Bash".into(),
                input: serde_json::json!({ "command": "echo > a.txt" }),
                id: "t3".into(),
            }],
            parent_tool_use_id: None,
        };
        assert_eq!(tracker.observe(&bash, dir.path()), None);
        assert_eq!(tracker.observe(&results("t3", false), dir.path()), None);
    }

    // Test 6: ACP → Unified event mapping (all variants)
    #[test]
    fn test_map_content_delta() {
        let events = map_acp_event(&StreamEvent::ContentDelta("hello".into()));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0], UnifiedStreamEvent::TextDelta("hello".into()));
    }

    #[test]
    fn test_map_tool_use_start_defers_until_assistant_message() {
        // ToolUseStart fires before input JSON has finished arriving, so
        // claude_code.rs holds emission until AssistantMessage where each
        // tool_use carries full input. ToolUseStart itself emits no events.
        let events = map_acp_event(&StreamEvent::ToolUseStart {
            tool_name: "Read".into(),
            tool_use_id: "t1".into(),
        });
        assert!(events.is_empty());
    }

    #[test]
    fn test_map_tool_input_delta() {
        let events = map_acp_event(&StreamEvent::ToolInputDelta(r#"{"file_path":"#.into()));
        assert_eq!(events.len(), 1);
        assert!(
            matches!(&events[0], UnifiedStreamEvent::ToolCallDelta { args_chunk, .. } if args_chunk == r#"{"file_path":"#)
        );
    }

    #[test]
    fn test_map_result_success() {
        let events = map_acp_event(&StreamEvent::ResultEvent {
            is_error: false,
            result_text: "ok".into(),
            duration_ms: Some(1500),
            cost_usd: Some(0.02),
            usage: None,
            context_windows: vec![],
        });
        assert_eq!(events.len(), 2);
        assert!(
            matches!(&events[0], UnifiedStreamEvent::Usage(u) if u.cost_usd == Some(0.02) && u.duration_ms == Some(1500))
        );
        assert_eq!(events[1], UnifiedStreamEvent::Done(StopReason::EndTurn));
    }

    #[test]
    fn test_map_result_success_propagates_usage_tokens() {
        // T1: when Claude reports a `usage` object, the swarm path must
        // surface input/output tokens (input = full prefix size) instead
        // of zero — otherwise downstream cost estimators are blind.
        let events = map_acp_event(&StreamEvent::ResultEvent {
            is_error: false,
            result_text: "ok".into(),
            duration_ms: Some(1500),
            cost_usd: Some(0.02),
            usage: Some(crate::acp::protocol::TokenUsage {
                input_tokens: 100,
                cache_creation_input_tokens: 200,
                cache_read_input_tokens: 5_000,
                output_tokens: 42,
            }),
            context_windows: vec![],
        });
        match &events[0] {
            UnifiedStreamEvent::Usage(u) => {
                assert_eq!(u.input_tokens, 5_300, "prefix = 100+200+5000");
                assert_eq!(u.output_tokens, 42);
            }
            other => panic!("expected Usage event, got {:?}", other),
        }
    }

    #[test]
    fn test_map_result_error() {
        let events = map_acp_event(&StreamEvent::ResultEvent {
            is_error: true,
            result_text: "rate limit".into(),
            duration_ms: None,
            cost_usd: None,
            usage: None,
            context_windows: vec![],
        });
        assert_eq!(events.len(), 2);
        assert_eq!(events[0], UnifiedStreamEvent::Error("rate limit".into()));
        assert_eq!(events[1], UnifiedStreamEvent::Done(StopReason::Error));
    }

    #[test]
    fn test_map_system_init_filtered() {
        let events = map_acp_event(&StreamEvent::SystemInit {
            session_id: "s1".into(),
            model: "sonnet".into(),
        });
        assert!(events.is_empty());
    }

    #[test]
    fn test_map_unknown_filtered() {
        let events = map_acp_event(&StreamEvent::Unknown(serde_json::json!({"type": "foo"})));
        assert!(events.is_empty());
    }

    #[test]
    fn test_map_assistant_message_emits_tool_end() {
        let input = serde_json::json!({"file_path": "src/lib.rs"});
        let events = map_acp_event(&StreamEvent::AssistantMessage {
            text: "done".into(),
            tool_uses: vec![ToolUseInfo {
                name: "Read".into(),
                input: input.clone(),
                id: "toolu_1".into(),
            }],
            parent_tool_use_id: None,
        });
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[0],
            UnifiedStreamEvent::ToolCallStart {
                id: "Read".into(),
                name: "Read".into(),
                args: input,
            }
        );
        assert_eq!(
            events[1],
            UnifiedStreamEvent::ToolCallEnd { id: "Read".into() }
        );
    }

    // Regression: in-band file-block markup in the assistant text stream
    // must NOT produce FileBlock events on the Claude path. Claude file
    // edits flow through native tool calls only.
    #[test]
    fn test_text_stream_does_not_emit_file_blocks() {
        let chunk = "Here:\n<example path=\"a.rs\">body</example>\nDone.";
        let events = map_acp_event(&StreamEvent::ContentDelta(chunk.into()));
        assert_eq!(events.len(), 1);
        assert!(matches!(&events[0], UnifiedStreamEvent::TextDelta(_)));
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, UnifiedStreamEvent::FileBlock { .. })),
            "Claude path must never emit FileBlock from text"
        );
    }

    // ── assistant-text fallback (swallowed-error regression) ────────────

    fn assistant(text: &str, parent: Option<&str>) -> StreamEvent {
        StreamEvent::AssistantMessage {
            text: text.into(),
            tool_uses: vec![],
            parent_tool_use_id: parent.map(str::to_string),
        }
    }

    #[test]
    fn assistant_text_replayed_when_nothing_streamed() {
        // The exact shape of a model_not_found turn: one synthetic assistant
        // message, no ContentDelta before it. Its text is the only place the
        // failure reason exists.
        let msg = "There's an issue with the selected model (sonnet-5).";
        assert_eq!(
            assistant_text_fallback(&assistant(msg, None), false),
            Some(msg.to_string())
        );
    }

    #[test]
    fn assistant_text_not_replayed_after_deltas() {
        // Normal streaming turn — replaying would duplicate the transcript.
        assert_eq!(
            assistant_text_fallback(&assistant("hello", None), true),
            None
        );
    }

    #[test]
    fn assistant_text_fallback_skips_subagent_and_empty_messages() {
        // Forwarded subagent text belongs to a nested transcript.
        assert_eq!(
            assistant_text_fallback(&assistant("nested", Some("toolu_1")), false),
            None
        );
        // Tool-only messages carry no text worth replaying.
        assert_eq!(
            assistant_text_fallback(&assistant("   ", None), false),
            None
        );
        // Non-assistant events are never a fallback source.
        assert_eq!(
            assistant_text_fallback(&StreamEvent::ContentDelta("x".into()), false),
            None
        );
    }

    #[test]
    fn test_capabilities_disable_in_band_file_blocks() {
        let backend = ClaudeCodeBackend::new("sonnet");
        assert!(
            !backend.capabilities().supports_file_blocks,
            "Claude must not advertise in-band file-block support"
        );
    }

    /// Live check against the installed `claude` CLI: a unit that launches
    /// two background agents must stream until the parent's final answer
    /// and end with exactly one `Done`.
    #[tokio::test]
    #[ignore = "spawns the claude CLI and calls the API"]
    async fn live_background_agents_finish_before_done() {
        use futures::StreamExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let request = CompletionRequest {
            prompt: "Launch two Agent subagents IN PARALLEL, each with run_in_background=true. \
                     Agent A's task: write a four-line poem about the sea, then end its answer \
                     with the word alpha. Agent B's task: the same about mountains, ending with \
                     beta. Do not read their output early. After launching both, end your turn \
                     and wait for their completion notifications. Once BOTH have finished, \
                     reply with exactly: FINAL <A's last word> <B's last word>."
                .into(),
            system_prompt: None,
            workspace_root: dir.path().to_path_buf(),
            additional_roots: vec![],
            allowed_tools: vec!["Agent".into()],
            file_attachments: vec![],
            conversation_history: vec![],
            file_refs: vec![],
            effort: None,
            extra: Vec::new(),
            max_tokens: None,
            auto_approve: true,
            suppress_hooks: true,
            file_scope: crate::types::FileScope::default(),
            tool_policy: None,
            exposed_tools: None,
            write_gate: None,
            claims: None,
            mcp: None,
        };
        let mut stream = ClaudeCodeBackend::new("haiku")
            .stream_completion(request)
            .await
            .expect("spawn claude");
        let mut text = String::new();
        let mut dones = Vec::new();
        let collect = async {
            while let Some(ev) = stream.next().await {
                match ev.expect("stream item") {
                    UnifiedStreamEvent::TextDelta(t) => text.push_str(&t),
                    UnifiedStreamEvent::Done(r) => dones.push(r),
                    _ => {}
                }
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(300), collect)
            .await
            .expect("stream finished");
        assert_eq!(dones, vec![StopReason::EndTurn], "transcript: {text}");
        assert!(text.contains("FINAL alpha beta"), "transcript: {text}");
    }
}
