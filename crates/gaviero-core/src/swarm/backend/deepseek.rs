//! In-process DeepSeek tool-agent backend for swarm work units (Unit 17–18).
//!
//! Unlike stream-only backends, this runs the full multi-round tool loop
//! inside `stream_completion` and emits normalized events on the unified
//! stream. File edits are Option-B direct writes scoped to the work unit.

use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use anyhow::Result;
use futures::Stream;
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_stream::wrappers::UnboundedReceiverStream;
use tokio_util::sync::CancellationToken;

use crate::agent_session::tool_agent::config::ApiDialect;
use crate::agent_session::tool_agent::swarm::{SwarmTurnRequest, run_turn};
use crate::observer::{AcpObserver, ReasoningPart};

use super::{
    AgentBackend, Capabilities, CompletionRequest, RetrievalToolset, StopReason, TokenUsage,
    UnifiedStreamEvent,
};

/// Context window of every DeepSeek chat model gaviero can address
/// (`deepseek-flash` and `deepseek-v4-pro` both declare this `context_window`
/// and 393,216 output tokens — <https://api-docs.deepseek.com/api/list-models>).
/// Shared by the `deepseek:` and `dsh:` profile rows and both backends'
/// capabilities.
pub const DEEPSEEK_CONTEXT_WINDOW: usize = 1_048_576;

/// Whether `model` accepts image input. V4.1-Flash is natively multimodal and
/// the legacy Flash names route to it; V4-Pro is text-only
/// (<https://api-docs.deepseek.com/guides/vision>).
pub fn deepseek_supports_vision(model: &str) -> bool {
    matches!(
        model.trim(),
        "deepseek-flash" | "deepseek-v4-flash" | "deepseek-v4-flash-vision-exp"
    )
}

/// DeepSeek's thinking-mode effort when gaviero names no level.
///
/// The API's own default (see <https://api-docs.deepseek.com/guides/thinking_mode>),
/// pinned explicitly so every request carries a level instead of inheriting
/// whatever the model or account default happens to be.
pub const DEFAULT_DEEPSEEK_REASONING_EFFORT: &str = "high";

/// Map gaviero's provider-neutral `effort` onto DeepSeek's `reasoning_effort`
/// vocabulary.
///
/// DeepSeek's chat API accepts `low | high | max`, and maps a *requested* effort
/// with the table from <https://api-docs.deepseek.com/guides/thinking_mode>
/// (minimal→low, low→low, medium→high, high→high, xhigh→high, max→max,
/// ultra→max). The dsh DeepSeek adapter advertises the same thinking levels as
/// its ACP `reasoning_effort` select (`low | high | max`, plus `off`), so both
/// DeepSeek paths share this one mapping.
///
/// `None` means "gaviero names no level" — `off`/`auto`/unknown are deliberately
/// **not** forwarded as DeepSeek's `off`, which would disable thinking. Callers
/// substitute [`DEFAULT_DEEPSEEK_REASONING_EFFORT`].
pub fn reasoning_effort_for_deepseek(effort: &str) -> Option<&'static str> {
    match effort.trim().to_ascii_lowercase().as_str() {
        "minimal" | "low" => Some("low"),
        "medium" | "high" | "xhigh" => Some("high"),
        "max" | "ultra" => Some("max"),
        _ => None,
    }
}

/// The `reasoning_effort` to send on the DeepSeek chat API.
///
/// Thinking mode is always on for gaviero, so the mapping never yields `off`:
/// an explicit level maps onto `low|high|max`, and anything else
/// (`off`/`auto`/unset/unknown) resolves to `high`. Sending a level that the
/// model cannot do would be a hard API error, which is why unknown values fall
/// back rather than being forwarded verbatim.
pub fn deepseek_reasoning_effort(effort: Option<&str>) -> &'static str {
    match effort.and_then(reasoning_effort_for_deepseek) {
        Some(level) => level,
        None => DEFAULT_DEEPSEEK_REASONING_EFFORT,
    }
}

/// Swarm backend that delegates to the in-process tool-agent harness — against
/// DeepSeek (`deepseek:`) or a local llama-server (`llamacpp:`), which share
/// one OpenAI-compatible dialect ([`ApiDialect`]).
pub struct DeepseekBackend {
    model: String,
    display_name: String,
    dialect: ApiDialect,
}

impl DeepseekBackend {
    pub fn new(model: &str) -> Self {
        Self::with_dialect(model, ApiDialect::Deepseek)
    }

    /// `llamacpp:<model>` — the same harness against `providers.llamacpp.baseUrl`.
    pub fn llamacpp(model: &str) -> Self {
        Self::with_dialect(model, ApiDialect::LlamaCpp)
    }

    fn with_dialect(model: &str, dialect: ApiDialect) -> Self {
        Self {
            model: model.to_string(),
            display_name: format!("{}:{}", dialect.label(), model),
            dialect,
        }
    }

    fn capabilities_for_swarm(model: &str, dialect: ApiDialect) -> Capabilities {
        Capabilities {
            tool_use: true,
            streaming: true,
            vision: dialect.supports_vision(model),
            extended_thinking: true,
            max_context_tokens: dialect.context_window(),
            supports_system_prompt: true,
            supports_file_blocks: false,
            // Which of gaviero's MCP tools the agent gets depends on the run's
            // MCP settings, not on the backend: `runner::gaviero_tool_names`
            // fills this in. A one-shot call has none.
            retrieval: RetrievalToolset::default(),
        }
    }
}

/// Bridges harness observer callbacks into [`UnifiedStreamEvent`]s on a channel.
///
/// The callbacks are synchronous, so the channel is unbounded: an event sent
/// from a task of its own could be overtaken by a later one, `Done` included.
struct StreamBridge {
    tx: mpsc::UnboundedSender<Result<UnifiedStreamEvent>>,
}

impl StreamBridge {
    /// Fails only when the stream was dropped; the turn is cancelled then.
    fn emit(&self, event: UnifiedStreamEvent) {
        let _ = self.tx.send(Ok(event));
    }
}

impl AcpObserver for StreamBridge {
    fn on_stream_chunk(&self, text: &str) {
        self.emit(UnifiedStreamEvent::TextDelta(text.to_string()));
    }

    fn on_reasoning(&self, part: ReasoningPart<'_>) {
        // Whoever reads the stream frames it.
        if let ReasoningPart::Text(text) = part {
            self.emit(UnifiedStreamEvent::ThinkingDelta(text.to_string()));
        }
    }

    fn on_tool_call_started(&self, summary: &str) {
        let name = summary
            .split_whitespace()
            .next()
            .unwrap_or("tool")
            .to_string();
        self.emit(UnifiedStreamEvent::ToolCallStart {
            id: String::new(),
            name,
            args: Value::Null,
        });
    }

    fn on_streaming_status(&self, _status: &str) {}

    fn on_message_complete(&self, _role: &str, _content: &str) {}

    fn on_proposal_deferred(&self, _path: &Path, _old_content: Option<&str>, _new_content: &str) {}

    fn on_turn_token_usage(&self, usage: &crate::acp::protocol::TokenUsage) {
        self.emit(UnifiedStreamEvent::Usage(TokenUsage {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cost_usd: None,
            duration_ms: None,
        }));
    }
}

#[async_trait::async_trait]
impl AgentBackend for DeepseekBackend {
    async fn stream_completion(
        &self,
        request: CompletionRequest,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<UnifiedStreamEvent>> + Send>>> {
        let exposed = request.exposed_tools.clone();
        let system = request.system_prompt.unwrap_or_else(|| {
            let mut capabilities = Self::capabilities_for_swarm(&self.model, self.dialect);
            capabilities.tool_use = !request.allowed_tools.is_empty();
            super::shared::default_editor_system_prompt(
                &capabilities.with_exposed_tools(exposed.as_deref()),
            )
        });
        let (tx, rx) = mpsc::unbounded_channel::<Result<UnifiedStreamEvent>>();
        let bridge = Arc::new(StreamBridge { tx });
        let model = self.model.clone();

        let swarm_req = SwarmTurnRequest {
            model,
            workspace_root: request.workspace_root.clone(),
            additional_roots: request.additional_roots,
            scope: request.file_scope,
            system_prompt: system,
            user_prompt: request.prompt,
            allowed_tools: request.allowed_tools,
            auto_approve: request.auto_approve,
            tool_policy: request.tool_policy,
            effort: request.effort,
            dialect: self.dialect,
            claims: request.claims.map(|c| c.writer),
            mcp: request.mcp,
        };

        tokio::spawn(async move {
            let cancel = CancellationToken::new();
            // The stream ends when the last pointer to the bridge is gone, so
            // nothing may keep one beyond the turn.
            let turn = run_turn(swarm_req, bridge.clone(), &cancel);
            tokio::pin!(turn);
            let outcome = tokio::select! {
                outcome = &mut turn => outcome,
                // The stream was dropped: a timeout or a cancelled run. The
                // turn stops and takes back what it wrote.
                () = bridge.tx.closed() => {
                    cancel.cancel();
                    turn.await
                }
            };

            if !outcome.modified_paths.is_empty() {
                bridge.emit(UnifiedStreamEvent::PathsModified(outcome.modified_paths));
            }

            if outcome.total_cost_usd > 0.0 {
                bridge.emit(UnifiedStreamEvent::Usage(TokenUsage {
                    input_tokens: 0,
                    output_tokens: 0,
                    cost_usd: Some(outcome.total_cost_usd),
                    duration_ms: None,
                }));
            }

            let stop = match outcome.error {
                Some(err) => {
                    bridge.emit(UnifiedStreamEvent::Error(err));
                    StopReason::Error
                }
                None => StopReason::EndTurn,
            };
            bridge.emit(UnifiedStreamEvent::Done(stop));
        });

        Ok(Box::pin(UnboundedReceiverStream::new(rx)))
    }

    fn capabilities(&self) -> Capabilities {
        Self::capabilities_for_swarm(&self.model, self.dialect)
    }

    fn name(&self) -> &str {
        &self.display_name
    }

    async fn health_check(&self) -> Result<()> {
        // Key resolution is lazy; a missing key surfaces on the first turn.
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_includes_model() {
        let backend = DeepseekBackend::new("deepseek-v4-pro");
        assert_eq!(backend.name(), "deepseek:deepseek-v4-pro");
    }

    #[test]
    fn capabilities_match_tool_agent() {
        let caps = DeepseekBackend::capabilities_for_swarm("deepseek-v4-pro", ApiDialect::Deepseek);
        assert!(caps.tool_use);
        assert!(!caps.supports_file_blocks);
        assert_eq!(caps.max_context_tokens, DEEPSEEK_CONTEXT_WINDOW);
        assert!(!caps.vision, "V4-Pro is text-only");
        assert!(DeepseekBackend::capabilities_for_swarm("deepseek-flash", ApiDialect::Deepseek).vision);
    }

    #[test]
    fn llamacpp_backend_runs_the_llamacpp_dialect() {
        let backend = DeepseekBackend::llamacpp("qwen3.8-27b");
        assert_eq!(backend.name(), "llamacpp:qwen3.8-27b");
        let caps = backend.capabilities();
        assert!(caps.tool_use && !caps.supports_file_blocks && !caps.vision);
        assert_eq!(
            caps.max_context_tokens,
            crate::swarm::backend::llamacpp::LLAMACPP_DEFAULT_CONTEXT_WINDOW
        );
    }

    #[test]
    fn vision_follows_the_flash_family() {
        for model in [
            "deepseek-flash",
            "deepseek-v4-flash",
            "deepseek-v4-flash-vision-exp",
        ] {
            assert!(deepseek_supports_vision(model), "{model}");
        }
        assert!(!deepseek_supports_vision("deepseek-v4-pro"));
        assert!(!deepseek_supports_vision("deepseek-chat"));
    }

    /// The exact table from the DeepSeek thinking-mode guide, shared by the
    /// dsh ACP path and the in-process chat client.
    #[test]
    fn effort_vocabulary_maps_onto_deepseek_levels() {
        for (requested, expected) in [
            ("minimal", Some("low")),
            ("low", Some("low")),
            ("medium", Some("high")),
            ("high", Some("high")),
            ("xhigh", Some("high")),
            ("max", Some("max")),
            ("ultra", Some("max")),
        ] {
            assert_eq!(
                reasoning_effort_for_deepseek(requested),
                expected,
                "requested {requested}"
            );
        }
        // Case/whitespace tolerant, like the other providers' effort maps.
        assert_eq!(reasoning_effort_for_deepseek(" ULTRA "), Some("max"));
        assert_eq!(reasoning_effort_for_deepseek("Medium"), Some("high"));
    }

    #[test]
    fn off_and_auto_never_map_to_thinking_off() {
        // Thinking mode is always on, so `off`/`auto`/unknown must not become
        // DeepSeek's `off` reasoning value.
        for requested in ["off", "auto", "", "   ", "OFF", "AUTO", "unknown"] {
            assert_eq!(reasoning_effort_for_deepseek(requested), None, "{requested:?}");
        }
    }

    #[test]
    fn unset_effort_resolves_to_the_thinking_default() {
        assert_eq!(deepseek_reasoning_effort(Some("max")), "max");
        assert_eq!(deepseek_reasoning_effort(Some("minimal")), "low");
        for unset in [None, Some("off"), Some("auto"), Some(""), Some("turbo")] {
            assert_eq!(
                deepseek_reasoning_effort(unset),
                DEFAULT_DEEPSEEK_REASONING_EFFORT,
                "{unset:?} must keep thinking on at the default level"
            );
        }
        assert_eq!(DEFAULT_DEEPSEEK_REASONING_EFFORT, "high");
    }
}
