use std::sync::Arc;

use tokio::sync::mpsc;

use crate::event::Event;

use gaviero_core::history::HistoryRecorder;
use gaviero_core::observer::{
    AcpObserver, ReasoningPart, ToolCallOutcome, ToolOutputOutcome, WriteGateObserver,
};
use gaviero_core::types::WriteProposal;

pub(super) struct TuiWriteGateObserver {
    pub tx: mpsc::UnboundedSender<Event>,
}

impl WriteGateObserver for TuiWriteGateObserver {
    fn on_proposal_created(&self, proposal: &WriteProposal) {
        let _ = self
            .tx
            .send(Event::ProposalCreated(Box::new(proposal.clone())));
    }

    fn on_proposal_updated(&self, proposal_id: u64) {
        let _ = self.tx.send(Event::ProposalUpdated(proposal_id));
    }

    fn on_proposal_finalized(&self, path: &str) {
        let _ = self.tx.send(Event::ProposalFinalized(path.to_string()));
    }
}

pub(super) struct TuiAcpObserver {
    pub tx: mpsc::UnboundedSender<Event>,
    pub conv_id: String,
    /// The turn this observer was built for. History capture is keyed by it,
    /// never by the conversation.
    pub turn_id: String,
    pub history: Arc<HistoryRecorder>,
    /// The turn's write-claim writer: edit-tool and gate writes are
    /// published so concurrent turn reviews can tell whose they are.
    pub claims: Option<Arc<gaviero_core::write_claims::ClaimWriter>>,
}

impl AcpObserver for TuiAcpObserver {
    fn on_files_written(&self, writes: &[gaviero_core::write_claims::FileWrite]) {
        if let Some(c) = &self.claims {
            c.record_all(writes);
        }
    }

    fn on_file_write_begins(&self, path: &std::path::Path) {
        if let Some(c) = &self.claims {
            c.record_before(path);
        }
    }

    fn on_stream_chunk(&self, text: &str) {
        let _ = self.tx.send(Event::StreamChunk {
            conv_id: self.conv_id.clone(),
            text: text.to_string(),
        });
    }

    /// The chat says that the model is thinking, never what: the text would
    /// bury the reply. The phone gets the same status.
    fn on_reasoning(&self, part: ReasoningPart<'_>) {
        if part == ReasoningPart::Start {
            self.on_streaming_status("Thinking...");
        }
    }

    fn on_tool_call_started(&self, tool_name: &str) {
        // `tool_name` is the provider's one-line summary. Reserve the call's
        // history slot now; the record is written when the result arrives,
        // or as summary-only when the turn ends without one.
        self.history.tool_started(&self.turn_id, tool_name);
        let _ = self.tx.send(Event::ToolCallStarted {
            conv_id: self.conv_id.clone(),
            tool_name: tool_name.to_string(),
        });
    }

    fn on_tool_call_completed(&self, outcome: &ToolCallOutcome<'_>) {
        let output = match outcome.output {
            Some(ToolOutputOutcome::Full { content, is_error }) => {
                gaviero_core::history::ToolOutput::Full {
                    content: content.to_string(),
                    is_error,
                }
            }
            Some(ToolOutputOutcome::Summary(text)) => gaviero_core::history::ToolOutput::Summary {
                text: text.to_string(),
            },
            None => gaviero_core::history::ToolOutput::None,
        };
        self.history.tool_completed(
            &self.turn_id,
            gaviero_core::history::tool_call_record(
                outcome.name,
                outcome.tool_use_id.map(str::to_string),
                outcome
                    .duration
                    .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
                outcome.input.cloned(),
                output,
                outcome.summary.map(str::to_string),
            ),
        );
    }

    fn on_streaming_status(&self, status: &str) {
        let _ = self.tx.send(Event::StreamingStatus {
            conv_id: self.conv_id.clone(),
            status: status.to_string(),
        });
    }

    fn on_egress_warning(&self, message: &str) {
        let _ = self.tx.send(Event::EgressWarning {
            conv_id: self.conv_id.clone(),
            message: message.to_string(),
        });
    }

    fn on_background_task_started(&self, task_id: &str, description: &str) {
        let _ = self.tx.send(Event::BackgroundTaskStarted {
            conv_id: self.conv_id.clone(),
            task_id: task_id.to_string(),
            description: description.to_string(),
        });
    }

    fn on_background_task_finished(&self, task_id: &str, status: &str, summary: &str) {
        let _ = self.tx.send(Event::BackgroundTaskFinished {
            conv_id: self.conv_id.clone(),
            task_id: task_id.to_string(),
            status: status.to_string(),
            summary: summary.to_string(),
        });
    }

    fn on_context_window(&self, tokens: u64) {
        let _ = self.tx.send(Event::ContextWindow {
            conv_id: self.conv_id.clone(),
            tokens,
        });
    }

    fn on_model_reported(&self, model: &str) {
        self.history.note_model_reported(&self.turn_id, model);
    }

    fn on_context_compacted(
        &self,
        trigger: &str,
        pre_tokens: Option<u64>,
        post_tokens: Option<u64>,
    ) {
        let _ = self.tx.send(Event::ContextCompacted {
            conv_id: self.conv_id.clone(),
            trigger: trigger.to_string(),
            pre_tokens,
            post_tokens,
        });
    }

    fn on_permission_request(
        &self,
        tool_name: &str,
        description: &str,
        input: &serde_json::Value,
        respond: tokio::sync::oneshot::Sender<gaviero_core::observer::PermissionDecision>,
    ) {
        let _ = self.tx.send(Event::PermissionRequest {
            conv_id: self.conv_id.clone(),
            tool_name: tool_name.to_string(),
            description: description.to_string(),
            input: input.clone(),
            respond,
        });
    }

    fn on_message_complete(&self, role: &str, content: &str) {
        if role == "assistant" {
            self.history.note_assistant_output(&self.turn_id, content);
        }
        let _ = self.tx.send(Event::MessageComplete {
            conv_id: self.conv_id.clone(),
            role: role.to_string(),
            content: content.to_string(),
        });
    }

    fn on_proposal_deferred(
        &self,
        path: &std::path::Path,
        old_content: Option<&str>,
        new_content: &str,
    ) {
        let old_lines = old_content.map(|s| s.lines().count()).unwrap_or(0);
        let new_lines = new_content.lines().count();
        let additions = new_lines.saturating_sub(old_lines);
        let deletions = old_lines.saturating_sub(new_lines);
        let _ = self.tx.send(Event::FileProposalDeferred {
            conv_id: self.conv_id.clone(),
            path: path.to_path_buf(),
            additions,
            deletions,
        });
    }

    fn on_claude_session_started(&self, session_id: &str) {
        let _ = self.tx.send(Event::ClaudeSessionStarted {
            conv_id: self.conv_id.clone(),
            session_id: session_id.to_string(),
        });
    }

    fn on_cursor_session_started(&self, session_id: &str) {
        let _ = self.tx.send(Event::CursorSessionStarted {
            conv_id: self.conv_id.clone(),
            session_id: session_id.to_string(),
        });
    }

    fn on_acp_session_started(&self, session_id: &str) {
        let _ = self.tx.send(Event::AcpSessionStarted {
            conv_id: self.conv_id.clone(),
            session_id: session_id.to_string(),
        });
    }

    fn on_memory_injected(&self, summary: &gaviero_core::observer::ChatInjectionSummary) {
        let _ = self.tx.send(Event::ChatMemoryInjected {
            conv_id: self.conv_id.clone(),
            items_injected: summary.items_injected,
            pool_size: summary.pool_size,
            tokens_used: summary.tokens_used,
            token_budget: summary.token_budget,
            error: None,
        });
    }

    fn on_turn_token_usage(&self, usage: &gaviero_core::acp::protocol::TokenUsage) {
        self.history.note_usage(
            &self.turn_id,
            gaviero_core::history::ProviderUsage {
                input_tokens: usage.input_tokens,
                cache_creation_input_tokens: usage.cache_creation_input_tokens,
                cache_read_input_tokens: usage.cache_read_input_tokens,
                output_tokens: usage.output_tokens,
            },
        );
        let _ = self.tx.send(Event::TurnTokenUsage {
            conv_id: self.conv_id.clone(),
            usage: usage.clone(),
        });
    }

    fn on_turn_cost_usd(&self, cost: f64) {
        let _ = self.tx.send(Event::TurnCostUpdate {
            conv_id: self.conv_id.clone(),
            cost_usd: cost,
        });
    }

    fn on_tool_agent_edits(&self, paths: &[std::path::PathBuf]) {
        let _ = self.tx.send(Event::ToolAgentEditsPending {
            paths: paths.to_vec(),
        });
    }
}

/// The interactive half of the MCP server: `dsh:`'s `ask_user_question` parks a
/// question here, on the same `Event::PermissionRequest` path an in-process
/// `AskUserQuestion` uses.
///
/// That reuse is the whole point — `PendingPermission::new` keys the overlay on
/// the input *shape*, so the same card renders whether the question came from
/// Claude, from gaviero's own agent loop, or from dsh over MCP. Nothing here
/// re-renders or re-validates: the input is forwarded verbatim, because the
/// overlay parses it.
///
/// The conversation id comes from the MCP request header rather than from this
/// struct: one sink serves every connection, and the server resolves which chat
/// asked. Sending fails only after the TUI has exited, and dropping the
/// `respond` sender is the documented "cancelled" path — the parked MCP call
/// then reports that the question was never answered.
pub(super) struct TuiUserQuestionSink {
    pub tx: mpsc::UnboundedSender<Event>,
}

impl gaviero_core::mcp::UserQuestionSink for TuiUserQuestionSink {
    fn ask(
        &self,
        conv_id: &str,
        input: &serde_json::Value,
        respond: tokio::sync::oneshot::Sender<gaviero_core::observer::PermissionDecision>,
    ) {
        let description = gaviero_core::ask_user::first_question(input)
            .unwrap_or("Clarifying question")
            .to_string();
        let _ = self.tx.send(Event::PermissionRequest {
            conv_id: conv_id.to_string(),
            tool_name: gaviero_core::mcp::TOOL_ASK_USER_QUESTION.to_string(),
            description,
            input: input.clone(),
            respond,
        });
    }
}

/// A4: forwards `MemoryObserver` callbacks from the writer task to the
/// TUI event loop. Fires on every write the writer task processes, so
/// the memory panel's "Recently Written" section can refresh in real
/// time. Debouncing / rate-limiting lives on the panel side.
pub(super) struct TuiMemoryObserver {
    pub tx: mpsc::UnboundedSender<Event>,
}

impl gaviero_core::memory::MemoryObserver for TuiMemoryObserver {
    fn on_write_enqueued(&self, _kind: &str) {
        let _ = self.tx.send(Event::MemoryWriteEnqueued);
    }
    fn on_write_committed(&self, _kind: &str, _result: &gaviero_core::memory::WriteResult) {
        let _ = self.tx.send(Event::MemoryWriteCommitted);
    }
    fn on_write_failed(&self, kind: &str, error: &str) {
        let _ = self.tx.send(Event::MemoryWriteFailed {
            kind: kind.to_string(),
            error: error.to_string(),
        });
    }
}

/// A4: forwards `ManifestObserver::on_manifest_persisted` to the TUI
/// event loop so the panel's "Injected Now" section can re-query the
/// just-landed manifest without polling.
pub(super) struct TuiManifestObserver {
    pub tx: mpsc::UnboundedSender<Event>,
}

impl gaviero_core::memory::observer::ManifestObserver for TuiManifestObserver {
    fn on_manifest_persisted(&self, turn_id: &str, _session_id: &str) {
        let _ = self.tx.send(Event::MemoryManifestPersisted {
            turn_id: turn_id.to_string(),
        });
    }
}

/// A5: forwards read-only MCP tool calls into the TUI event loop, and
/// records each call's verbatim request and response in the history log.
/// The history write is direct (not via the event loop), so the status-bar
/// event keeps its small shape.
pub(super) struct TuiMcpObserver {
    pub tx: mpsc::UnboundedSender<Event>,
    pub history: Arc<HistoryRecorder>,
}

impl gaviero_core::mcp::McpToolCallObserver for TuiMcpObserver {
    fn on_tool_call(&self, entry: &gaviero_core::mcp::McpCallLogEntry) {
        self.history.record_mcp_call(entry);
        let _ = self.tx.send(Event::McpToolCall {
            tool_name: entry.tool_name.clone(),
            duration_ms: entry.duration.as_millis() as u64,
            error: entry.error.clone(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gaviero_core::history::{Attribution, HistoryKind, ToolOutput, TurnStart};
    use gaviero_core::mcp::McpToolCallObserver;

    fn recorder() -> (tempfile::TempDir, Arc<HistoryRecorder>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("turns.ndjson");
        (dir, HistoryRecorder::with_path_and_cap(path, 1 << 20))
    }

    fn start() -> TurnStart {
        TurnStart {
            provider: "claude".into(),
            model: "claude:sonnet".into(),
            conv_title: None,
            workspace_root: "C:/w".into(),
            prompt: "p".into(),
            prompt_bytes: 0,
            prompt_truncated: false,
            input_tokens_est: None,
            estimator: None,
            after_reset: false,
            model_resolved: None,
            harness: None,
            queue_item: None,
            skills: Vec::new(),
        }
    }

    #[test]
    fn mcp_observer_records_verbatim_io_and_still_emits_the_status_event() {
        let (_dir, history) = recorder();
        history.begin_turn("c1", "c1-1", start(), false);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let observer = TuiMcpObserver {
            tx,
            history: history.clone(),
        };
        let entry = gaviero_core::mcp::McpCallLogEntry {
            tool_name: "memory_search".into(),
            input: serde_json::json!({"query": "estimator", "limit": 5}),
            output: serde_json::json!({"results": [{"id": 41, "text": "words×1.3"}]}),
            duration: std::time::Duration::from_millis(4),
            error: None,
            first_tool_call_initiated: true,
            session_id: None,
            turn: None,
        };
        observer.on_tool_call(&entry);

        assert!(matches!(rx.try_recv(), Ok(Event::McpToolCall { .. })));
        let out = gaviero_core::history::read_records(history.path(), false);
        let mcp = out
            .records
            .iter()
            .find_map(|e| match &e.record.payload {
                HistoryKind::McpCall(m) => Some((e.record.turn_id.clone(), m.clone())),
                _ => None,
            })
            .expect("an mcp_call record");
        assert_eq!(mcp.0.as_deref(), Some("c1-1"));
        assert_eq!(mcp.1.input, entry.input);
        assert_eq!(mcp.1.output, entry.output);
        assert_eq!(mcp.1.attribution, Attribution::TurnInferred);
    }

    /// Failed MCP calls now reach the observer: one History record carrying
    /// the error and one status event with `error` set, per call, even in a
    /// burst of rejections.
    #[test]
    fn mcp_observer_records_each_failure_once_with_its_error() {
        let (_dir, history) = recorder();
        history.begin_turn("c1", "c1-1", start(), false);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let observer = TuiMcpObserver {
            tx,
            history: history.clone(),
        };
        for _ in 0..3 {
            observer.on_tool_call(&gaviero_core::mcp::McpCallLogEntry {
                tool_name: "blast_radius".into(),
                input: serde_json::json!({"paths": ["a"], "limit": -1}),
                output: serde_json::Value::Null,
                duration: std::time::Duration::from_millis(1),
                error: Some("invalid arguments for blast_radius".into()),
                first_tool_call_initiated: false,
                session_id: None,
                turn: None,
            });
        }

        let mut events = 0;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                Event::McpToolCall { error, .. } => {
                    assert_eq!(error.as_deref(), Some("invalid arguments for blast_radius"));
                    events += 1;
                }
                _ => panic!("unexpected event"),
            }
        }
        assert_eq!(events, 3);
        let failures: Vec<_> = gaviero_core::history::read_records(history.path(), false)
            .records
            .into_iter()
            .filter_map(|e| match e.record.payload {
                HistoryKind::McpCall(m) => Some(m),
                _ => None,
            })
            .collect();
        assert_eq!(failures.len(), 3, "one History record per call");
        for m in failures {
            assert!(m.error.is_some());
            assert!(m.output.is_null());
        }
    }

    #[test]
    fn acp_observer_pairs_tool_start_and_completion_into_one_record() {
        let (_dir, history) = recorder();
        history.begin_turn("c1", "c1-1", start(), false);
        let (tx, _rx) = mpsc::unbounded_channel();
        let observer = TuiAcpObserver {
            tx,
            conv_id: "c1".into(),
            turn_id: "c1-1".into(),
            history: history.clone(),
            claims: None,
        };
        let input = serde_json::json!({"command": "ls"});
        observer.on_tool_call_started("Bash: ls");
        observer.on_tool_call_completed(&ToolCallOutcome {
            name: "Bash",
            tool_use_id: Some("toolu_9"),
            summary: Some("Bash: ls"),
            input: Some(&input),
            output: Some(ToolOutputOutcome::Full {
                content: "Cargo.toml",
                is_error: false,
            }),
            duration: Some(std::time::Duration::from_millis(12)),
        });
        observer.on_message_complete("assistant", "done");
        history.end_turn("c1-1", gaviero_core::history::TurnEnd::new(false, None, 0));

        let turns = gaviero_core::history::group_turns(
            gaviero_core::history::read_records(history.path(), false).records,
        );
        let calls: Vec<_> = turns[0]
            .records
            .iter()
            .filter_map(|e| match &e.record.payload {
                HistoryKind::ToolCall(c) => Some(c.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(calls.len(), 1, "start + completion must not duplicate");
        assert_eq!(calls[0].tool_use_id.as_deref(), Some("toolu_9"));
        assert_eq!(calls[0].duration_ms, Some(12));
        assert_eq!(calls[0].input.as_ref(), Some(&input));
        assert_eq!(
            calls[0].output,
            ToolOutput::Full {
                content: "Cargo.toml".into(),
                is_error: false
            }
        );
        assert_eq!(turns[0].summary.out_tokens_est, 1);
    }

    #[test]
    fn the_reported_model_is_written_with_the_turn() {
        let (_dir, history) = recorder();
        history.begin_turn("c1", "c1-1", start(), false);
        let (tx, _rx) = mpsc::unbounded_channel();
        let observer = TuiAcpObserver {
            tx,
            conv_id: "c1".into(),
            turn_id: "c1-1".into(),
            history: history.clone(),
            claims: None,
        };
        observer.on_model_reported("claude-opus-5-5");
        history.end_turn("c1-1", gaviero_core::history::TurnEnd::new(false, None, 0));

        let turn = gaviero_core::history::read_turn(history.path(), "c1-1", false)
            .expect("the turn was recorded");
        assert_eq!(
            turn.summary.model_reported.as_deref(),
            Some("claude-opus-5-5")
        );
    }

    // ── dsh's MCP ask-user channel ───────────────────────────────────

    fn ask_input() -> serde_json::Value {
        serde_json::json!({
            "questions": [{
                "question": "Which database?",
                "header": "DB",
                "multiSelect": false,
                "options": [
                    { "label": "Postgres", "description": "relational" },
                    { "label": "SQLite", "description": "embedded" }
                ]
            }]
        })
    }

    #[tokio::test]
    async fn user_question_sink_parks_the_question_on_the_right_conversation() {
        use gaviero_core::mcp::UserQuestionSink as _;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink = TuiUserQuestionSink { tx };
        let (respond, answer) = tokio::sync::oneshot::channel();
        sink.ask("conv-7", &ask_input(), respond);

        let event = rx.try_recv().expect("the question must reach the event loop");
        let Event::PermissionRequest {
            conv_id,
            tool_name,
            description,
            input,
            respond,
        } = event
        else {
            panic!("expected Event::PermissionRequest");
        };
        assert_eq!(conv_id, "conv-7");
        assert_eq!(tool_name, gaviero_core::mcp::TOOL_ASK_USER_QUESTION);
        // The overlay's one-line summary is the first question's text.
        assert_eq!(description, "Which database?");
        // Verbatim: the overlay parses this shape.
        assert_eq!(input, ask_input());

        respond
            .send(gaviero_core::observer::PermissionDecision::allow())
            .ok();
        assert!(answer.await.is_ok(), "the answer must travel back");
    }

    /// The `dsh:` / `agy:` path end to end: the MCP sink parks the question,
    /// real keys pick the "type your own answer" row and type, and the MCP
    /// tool result the agent reads carries the typed text as written.
    #[tokio::test]
    async fn a_dsh_or_agy_question_takes_a_typed_answer() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use gaviero_core::mcp::UserQuestionSink as _;

        let dir = tempfile::tempdir().unwrap();
        let (app_tx, _app_rx) = mpsc::unbounded_channel();
        let mut app = crate::app::App::new(
            gaviero_core::workspace::Workspace::single_folder(dir.path().to_path_buf()),
            app_tx,
        );
        let conv_id = app.chat_state.active_conversation_id().to_string();

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink = TuiUserQuestionSink { tx };
        let (respond, answer) = tokio::sync::oneshot::channel();
        sink.ask(&conv_id, &ask_input(), respond);
        app.handle_event(rx.try_recv().expect("the question reaches the event loop"));

        let press = |app: &mut crate::app::App, code: KeyCode| {
            app.handle_event(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
        };
        // Two options, so `3` is the user's own answer.
        for ch in "3MariaDB, not 10.x".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Enter);

        let decision = answer.await.expect("the answer travels back");
        let text = gaviero_core::ask_user::answers_from(decision.updated_input())
            .expect("an allow with answers");
        assert_eq!(
            text,
            "Answers from the user:\nWhich database?\n  → MariaDB, not 10.x"
        );
        if let Some(state_dir) = gaviero_core::session_state::state_dir_for(dir.path()) {
            let _ = std::fs::remove_dir_all(state_dir);
        }
    }

    #[tokio::test]
    async fn a_closed_event_channel_cancels_the_parked_question() {
        use gaviero_core::mcp::UserQuestionSink as _;

        let (tx, rx) = mpsc::unbounded_channel();
        drop(rx);
        let sink = TuiUserQuestionSink { tx };
        let (respond, answer) = tokio::sync::oneshot::channel();
        sink.ask("conv-7", &ask_input(), respond);

        // The failed send drops the whole event, `respond` included, which the
        // parked MCP call reports as "cancelled" rather than hanging forever.
        assert!(
            answer.await.is_err(),
            "a dropped sender must be observable as a cancel"
        );
    }
}
