//! The multi-round in-process agent loop (DeepSeek plan Unit 6).
//!
//! Each round: send the message array + tool schemas → stream the reply
//! (text/reasoning to the observer, tool calls collected) → if the model
//! requested tools, execute them in-process, append the assistant tool-call
//! message and one `tool` result message per call, and loop; otherwise the
//! round's text is the final answer.
//!
//! Two hard caps bound a runaway model: `max_rounds` and an optional
//! `cost_ceiling_usd` (accumulated from per-round [`crate::swarm::backend::TokenUsage::cost_usd`]).

use anyhow::Result;
use futures::{Stream, StreamExt};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;
use std::pin::Pin;
use tokio_util::sync::CancellationToken;

use crate::observer::{AcpObserver, ReasoningPart};
use crate::workspace::{Workspace, settings};

use super::client::ApiFailure;
use super::conversation::Conversation;
use super::loading::{CANCELLED, LoadWait, complete_when_loaded};
use super::tools::{ToolCtx, ToolRegistry};
use super::{ApiClient, ApiEvent, ApiRequest, ToolCall};

/// Rounds allowed in one turn before the loop stops and hands off.
///
/// 40 covers a focused change; broad refactors that legitimately need many
/// reads can raise it per workspace with `agent.toolAgent.maxRounds`. Every
/// round is one billed API call, so this is a cost bound as much as a
/// runaway bound — and hitting it costs one *more* call, the hand-off round.
pub const DEFAULT_MAX_ROUNDS: u32 = 40;

/// Instruction appended for the post-cap hand-off round only. Never replayed
/// into the next turn as a user message: it is part of this request's local
/// `messages` vector, which is dropped when the turn returns.
const HANDOFF_INSTRUCTION: &str = "You have hit this turn's tool-call budget, so tools are
now disabled and you cannot continue working. Do not apologise and do not
restate the plan. Report only what the next turn needs to resume without
re-deriving it: (1) what you already established or changed, naming the exact
files and symbols; (2) what you verified and how; (3) the concrete next steps
that remain. Assume the reader has none of your tool output.";

/// Asks for the summary that takes the place of the earlier messages when the
/// context is nearly full. Like the hand-off instruction it is part of one
/// request only.
const SUMMARY_INSTRUCTION: &str = "Your context is nearly full. Write a summary that lets you \
go on without the earlier messages: what the user asked for, word for word where it matters; \
what was decided; what you did and which files you changed, with their paths; what you found \
out; what is still to do. Do not call a tool.";

/// Sent once per turn after a round that produced neither visible text nor a
/// tool call (a reasoning-only reply, or nothing): Qwen4 can stop right after
/// thinking. A short instruction at the *end* of the context is what restored
/// correct behaviour in the reported cases (QwenLM/Qwen4#16, 79/80), where the
/// same rule in the system prompt did not.
const EMPTY_ROUND_NUDGE: &str = "Your last reply ended without an answer or a tool call. \
Act now: call a tool, or give your final answer.";

/// Identical calls (same tool, same arguments) in one turn after which each
/// result carries a note telling the model to stop repeating itself.
const REPEAT_NUDGE_AT: u32 = 3;

/// Identical calls after which the call is not run and the turn hands off.
const REPEAT_STOP_AT: u32 = 5;

/// Tools whose success changes the files, so a repeated read or search after
/// them is legitimate: a successful call resets the repeat counts.
const EDIT_TOOLS: [&str; 3] = ["Write", "Edit", "MultiEdit"];

/// Tools that a cancelled turn drops half-way: they run or wait for something
/// outside. A file tool ends at once by itself, and a write dropped after it
/// has begun would land after the turn's revert. `Agent` watches the turn's
/// token itself.
const DROPPED_ON_CANCEL: [&str; 4] = ["Bash", "BashOutput", "WebFetch", "WebSearch"];

/// How much of a tool call's invalid arguments the model gets to see again.
const BAD_ARGS_SHOWN: usize = 2000;

/// What the model sent as a tool call's arguments when it is not valid JSON.
struct BadArguments {
    raw: String,
    error: String,
}

impl BadArguments {
    /// The result of the call that is not run. `truncated`: the server cut
    /// the reply off, so sending the same call again would end the same way.
    fn answer(&self, truncated: bool) -> String {
        if truncated {
            return "Error: your reply was cut off at the server's token limit in the middle of \
                    this call. Send a smaller call, for example fewer changes at a time."
                .to_string();
        }
        let sent: String = self.raw.chars().take(BAD_ARGS_SHOWN).collect();
        format!(
            "Error: the arguments were not valid JSON: {}. What you sent: {sent}. \
             Send the call again with valid JSON.",
            self.error
        )
    }
}

/// Runaway bounds for one turn.
#[derive(Clone)]
pub(crate) struct LoopLimits {
    pub max_rounds: u32,
    pub cost_ceiling_usd: Option<f64>,
    /// How long a request waits for a server that is loading its model.
    pub load_wait: LoadWait,
}

impl Default for LoopLimits {
    fn default() -> Self {
        Self {
            max_rounds: DEFAULT_MAX_ROUNDS,
            cost_ceiling_usd: None,
            load_wait: LoadWait::default(),
        }
    }
}

impl LoopLimits {
    /// Resolve both bounds from the workspace cascade.
    ///
    /// `agent.toolAgent.maxRounds` (default [`DEFAULT_MAX_ROUNDS`]): an
    /// unparseable or zero value falls back to the default rather than
    /// disabling the bound — an unbounded tool loop is never the intent, and
    /// the plan that introduced this cap makes it mandatory.
    ///
    /// `agent.toolAgent.costCeilingUsd` (default: none): the turn's spend,
    /// priced per model and per peak window, after which the loop stops and
    /// asks for the same hand-off the round cap does.
    pub fn from_workspace(workspace: &Workspace, root: Option<&Path>) -> Self {
        let max_rounds = workspace
            .resolve_setting(settings::AGENT_TOOL_AGENT_MAX_ROUNDS, root)
            .as_u64()
            .filter(|n| *n > 0)
            .map(|n| n.min(u32::MAX as u64) as u32)
            .unwrap_or(DEFAULT_MAX_ROUNDS);
        let cost_ceiling_usd = parse_cost_ceiling(
            workspace.resolve_setting_opt(settings::AGENT_TOOL_AGENT_COST_CEILING_USD, root),
        );
        Self {
            max_rounds,
            cost_ceiling_usd,
            load_wait: LoadWait::default(),
        }
    }
}

/// Result of a turn. `visible` is the accumulated assistant-visible text (for
/// `on_message_complete`); `error` is `Some` when the turn failed (the partial
/// `visible` is still returned, matching `ObservedStreamSession`).
pub(crate) struct LoopOutcome {
    pub visible: String,
    /// The last message alone, without what was said between the tool calls.
    /// Empty when the turn failed.
    pub answer: String,
    pub error: Option<String>,
    pub total_cost_usd: f64,
}

impl LoopOutcome {
    fn answered(visible: String, answer: &str, total_cost_usd: f64) -> Self {
        Self {
            visible,
            answer: answer.trim().to_string(),
            error: None,
            total_cost_usd,
        }
    }

    fn failed(visible: String, error: String, total_cost_usd: f64) -> Self {
        Self {
            visible,
            answer: String::new(),
            error: Some(error),
            total_cost_usd,
        }
    }

    fn cancelled(visible: String, total_cost_usd: f64) -> Self {
        Self::failed(visible, CANCELLED.to_string(), total_cost_usd)
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_agent_loop(
    client: &dyn ApiClient,
    tools: &ToolRegistry,
    ctx: &ToolCtx,
    observer: &dyn AcpObserver,
    model: &str,
    reasoning_effort: Option<&str>,
    conversation: impl Into<Conversation>,
    limits: &LoopLimits,
    cancel: &CancellationToken,
) -> LoopOutcome {
    let api = Api {
        client,
        observer,
        cancel,
        load_wait: &limits.load_wait,
        model,
        reasoning_effort,
    };
    let schemas = tools.schemas(ctx);
    let mut conversation: Conversation = conversation.into();
    conversation.set_tools(&schemas);
    let mut visible = String::new();
    let mut in_thinking = false;
    let mut total_cost = 0.0_f64;
    // Whether this turn already retried an empty round.
    let mut nudged_empty = false;
    // `name + args` → calls this turn since the last successful edit.
    let mut call_counts: HashMap<String, u32> = HashMap::new();

    for round in 0..limits.max_rounds {
        if cancel.is_cancelled() {
            return LoopOutcome::cancelled(visible, total_cost);
        }

        // A server with one slot can keep a request waiting for minutes.
        let completed = tokio::select! {
            biased;
            _ = cancel.cancelled() => return LoopOutcome::cancelled(visible, total_cost),
            r = api.send(&mut conversation, &schemas, None, &mut total_cost) => r,
        };
        let mut stream = match completed {
            Ok(s) => s,
            Err(e) => return LoopOutcome::failed(visible, format!("{e:#}"), total_cost),
        };

        let mut round_text = String::new();
        let mut round_reasoning = String::new();
        let mut tool_calls: Vec<ToolCall> = Vec::new();
        // Calls of this round whose arguments are not valid JSON, by their
        // place in `tool_calls`, where they stand with empty arguments.
        let mut bad_args: HashMap<usize, BadArguments> = HashMap::new();
        let mut round_err: Option<String> = None;
        let mut round_truncated = false;

        loop {
            let event = tokio::select! {
                _ = cancel.cancelled() => {
                    return LoopOutcome::cancelled(visible, total_cost);
                }
                e = stream.next() => {
                    match e {
                        None => break,
                        Some(ev) => ev,
                    }
                }
            };

            match event {
                Ok(ApiEvent::Text(t)) => {
                    if in_thinking {
                        observer.on_reasoning(ReasoningPart::End);
                        in_thinking = false;
                    }
                    observer.on_stream_chunk(&t);
                    round_text.push_str(&t);
                    visible.push_str(&t);
                }
                Ok(ApiEvent::Reasoning(t)) => {
                    if !in_thinking {
                        observer.on_reasoning(ReasoningPart::Start);
                        in_thinking = true;
                    }
                    observer.on_reasoning(ReasoningPart::Text(&t));
                    round_reasoning.push_str(&t);
                }
                Ok(ApiEvent::ToolCall(call)) => tool_calls.push(call),
                Ok(ApiEvent::BadToolCall { id, name, raw_args, error }) => {
                    bad_args.insert(tool_calls.len(), BadArguments { raw: raw_args, error });
                    // Replayed with `{}`: a server refuses a history that
                    // holds arguments which are not JSON.
                    tool_calls.push(ToolCall { id, name, args: json!({}) });
                }
                Ok(ApiEvent::Usage(usage)) => {
                    if let Some(c) = usage.cost_usd {
                        total_cost += c;
                    }
                    conversation.calibrate(usage.input_tokens as usize);
                    report_usage(observer, &usage);
                }
                Ok(ApiEvent::Truncated) => round_truncated = true,
                Ok(ApiEvent::Done(_)) => break,
                Ok(ApiEvent::Error(m)) => round_err = Some(m),
                Err(e) => {
                    round_err = Some(format!("{e:#}"));
                    break;
                }
            }
        }
        if in_thinking {
            observer.on_reasoning(ReasoningPart::End);
            in_thinking = false;
        }
        if let Some(e) = round_err {
            return LoopOutcome::failed(visible, e, total_cost);
        }

        if tool_calls.is_empty() {
            let mut answer = round_text.clone();
            if round_truncated {
                // No retry: with no `max_tokens` sent, the limit hit is the
                // server's context window, and a retry would hit it again.
                let marker = "\n\n[stopped: the server cut the reply off at its token limit \
                              (finish_reason \"length\"); the conversation may have filled \
                              its context window]\n\n";
                observer.on_stream_chunk(marker);
                visible.push_str(marker);
                answer.push_str(marker);
            } else if round_text.trim().is_empty() {
                // Only with a round left: on the last one the loop would fall
                // through to the hand-off, whose instruction must follow tool
                // results, never this nudge.
                if !nudged_empty && round + 1 < limits.max_rounds {
                    nudged_empty = true;
                    observer.on_streaming_status("Empty reply; asking the model to continue...");
                    conversation.push_unsaved(json!({
                        "role": "assistant",
                        "content": "",
                        "reasoning_content": round_reasoning,
                    }));
                    conversation
                        .push_unsaved(json!({ "role": "user", "content": EMPTY_ROUND_NUDGE }));
                    continue;
                }
                let marker =
                    "\n\n[stopped: the model ended its turn without a reply or a tool call]\n\n";
                observer.on_stream_chunk(marker);
                visible.push_str(marker);
                answer.push_str(marker);
            }
            conversation.push(assistant_text_msg(&answer, &round_reasoning));
            return LoopOutcome::answered(visible, &answer, total_cost);
        }

        conversation.push(assistant_tool_call_msg(
            &round_text,
            &tool_calls,
            &round_reasoning,
        ));
        let mut repeat_stop: Option<String> = None;
        for (index, call) in tool_calls.iter().enumerate() {
            let bad = bad_args.get(&index);
            if cancel.is_cancelled() {
                return LoopOutcome::cancelled(visible, total_cost);
            }
            let summary = crate::acp::client::format_tool_summary(
                &call.name,
                &call.args,
                &ctx.workspace_root,
            );
            observer.on_tool_call_started(&summary);
            observer.on_streaming_status(&format!("Using {}...", call.name));

            let started = std::time::Instant::now();
            // To ask a running command again is no repeat.
            let repeats = if call.name == "BashOutput" {
                0
            } else {
                let key = match bad {
                    Some(bad) => format!("{}\u{1f}{}", call.name, bad.raw),
                    None => format!("{}\u{1f}{}", call.name, call.args),
                };
                let n = call_counts.entry(key).or_insert(0);
                *n += 1;
                *n
            };
            let (content, is_error) = if repeats >= REPEAT_STOP_AT {
                repeat_stop.get_or_insert_with(|| call.name.clone());
                (
                    format!(
                        "Not run: this is call {repeats} to {} with exactly these arguments \
                         in this turn. The turn is stopping.",
                        call.name
                    ),
                    true,
                )
            } else {
                let (mut content, is_error) = match (bad, tools.get(&call.name)) {
                    (Some(bad), _) => (bad.answer(round_truncated), true),
                    (None, Some(tool)) => {
                        let run = tool.run(call.args.clone(), ctx);
                        let outcome = if DROPPED_ON_CANCEL.contains(&call.name.as_str()) {
                            tokio::select! {
                                biased;
                                _ = cancel.cancelled() => {
                                    return LoopOutcome::cancelled(visible, total_cost);
                                }
                                o = run => o,
                            }
                        } else {
                            run.await
                        };
                        total_cost += outcome.cost_usd;
                        (outcome.content, outcome.is_error)
                    }
                    (None, None) => (format!("Error: unknown tool '{}'", call.name), true),
                };
                if repeats >= REPEAT_NUDGE_AT {
                    content.push_str(&format!(
                        "\n\n[gaviero: you have made this exact {} call {repeats} times this \
                         turn. Do not repeat it: use the results you already have, try a \
                         different approach, or give your answer.]",
                        call.name
                    ));
                }
                (content, is_error)
            };
            if !is_error && EDIT_TOOLS.contains(&call.name.as_str()) {
                call_counts.clear();
            }
            observer.on_tool_call_completed(&crate::observer::ToolCallOutcome {
                name: &call.name,
                tool_use_id: (!call.id.is_empty()).then_some(call.id.as_str()),
                summary: Some(&summary),
                input: Some(&call.args),
                output: Some(crate::observer::ToolOutputOutcome::Full {
                    content: &content,
                    is_error,
                }),
                duration: Some(started.elapsed()),
            });
            conversation.push(tool_result_msg(&call.id, &content));
        }

        // A model calling the same tool with the same arguments over and over
        // is looping; a hand-off ends the turn with what it has established.
        if let Some(name) = repeat_stop {
            let marker = format!(
                "\n\n[stopped: {name} was called {REPEAT_STOP_AT} times with the same \
                 arguments; asking for a hand-off]\n\n"
            );
            return api
                .finish_with_handoff(conversation, &marker, visible, total_cost)
                .await;
        }

        // Checked only here, after this round's tool results are appended, so
        // the hand-off's `user` instruction never follows an unanswered
        // assistant `tool_calls` message.
        if let Some(ceiling) = limits.cost_ceiling_usd
            && total_cost >= ceiling
        {
            let marker = format!(
                "\n\n[stopped: cost ceiling ${ceiling:.4} reached (spent ${total_cost:.4}); \
                 asking for a hand-off]\n\n"
            );
            return api
                .finish_with_handoff(conversation, &marker, visible, total_cost)
                .await;
        }
    }

    let marker = format!(
        "\n\n[stopped: reached the {}-round tool limit; asking for a hand-off]\n\n",
        limits.max_rounds
    );
    api.finish_with_handoff(conversation, &marker, visible, total_cost)
        .await
}

type ReplyStream = Pin<Box<dyn Stream<Item = Result<ApiEvent>> + Send>>;

/// What every request of a turn has in common.
struct Api<'a> {
    client: &'a dyn ApiClient,
    observer: &'a dyn AcpObserver,
    cancel: &'a CancellationToken,
    load_wait: &'a LoadWait,
    model: &'a str,
    reasoning_effort: Option<&'a str>,
}

/// The text of a round without tools.
struct TextReply {
    text: String,
    /// The model finished it: not cancelled, failed or cut off.
    complete: bool,
}

impl Api<'_> {
    async fn request(&self, messages: Vec<Value>, tools: &[Value]) -> Result<ReplyStream> {
        let request = ApiRequest {
            model: self.model.to_string(),
            messages,
            tools: tools.to_vec(),
            // Deliberately unset. In thinking mode DeepSeek defaults
            // `max_tokens` to 64K (128K at `max` effort), and reasoning tokens
            // count against it. `agent.maxTokens` defaults to 16 384, which
            // would cut long chains of thought off mid-reasoning.
            max_tokens: None,
            // Also for the hand-off and the summary: those rounds have to sum
            // up everything the turn established.
            reasoning_effort: self.reasoning_effort.map(str::to_string),
        };
        complete_when_loaded(self.client, self.observer, self.cancel, self.load_wait, request)
            .await
    }

    /// Send the conversation, with `instruction` as a last user message.
    /// It is shortened first when it nearly fills the window, and once more
    /// when the server refuses it as too long. A second refusal is returned.
    async fn send(
        &self,
        conversation: &mut Conversation,
        tools: &[Value],
        instruction: Option<&str>,
        cost: &mut f64,
    ) -> Result<ReplyStream> {
        if conversation.is_nearly_full() {
            self.shorten(conversation, false, cost).await;
        }
        let failure = match self.request(conversation.request(instruction), tools).await {
            Ok(stream) => return Ok(stream),
            Err(e) => e,
        };
        let Some(ApiFailure::ContextExceeded { prompt_tokens, .. }) = failure.downcast_ref() else {
            return Err(failure);
        };
        conversation.refused(*prompt_tokens);
        if !self.shorten(conversation, true, cost).await {
            return Err(failure);
        }
        self.request(conversation.request(instruction), tools).await
    }

    /// Make the conversation smaller, and tell the user. Returns whether it
    /// did. The cost of the summary is added to `cost`.
    async fn shorten(
        &self,
        conversation: &mut Conversation,
        refused: bool,
        cost: &mut f64,
    ) -> bool {
        if !conversation.can_be_shortened() {
            return false;
        }
        let before = conversation.estimate();
        let target = conversation.target(refused);
        conversation.clear_old_results(target);
        if conversation.estimate() > target && conversation.has_history() {
            conversation.make_room_for_summary();
            self.observer
                .on_streaming_status("Context nearly full: writing a summary...");
            let summary = self.summary(conversation, cost).await;
            if !summary.is_some_and(|text| conversation.replace_with_summary(&text)) {
                conversation.drop_oldest(target);
            }
        }
        conversation.shortened();

        let after = conversation.estimate();
        if after >= before {
            return false;
        }
        tracing::info!(target: "turn_metrics", before, after, refused, "conversation_shortened");
        self.observer
            .on_context_compacted("auto", Some(before as u64), Some(after as u64));
        self.observer
            .on_streaming_status("Context nearly full: shortened it...");
        true
    }

    /// Ask the model to sum up the conversation. When the server refuses even
    /// that as too long, the oldest turns go and it is asked once more. `None`
    /// when there is no summary.
    async fn summary(&self, conversation: &mut Conversation, cost: &mut f64) -> Option<String> {
        let mut asked_again = false;
        let stream = loop {
            let request = self.request(conversation.request(Some(SUMMARY_INSTRUCTION)), &[]);
            let failure = match request.await {
                Ok(stream) => break stream,
                Err(e) => e,
            };
            if let Some(ApiFailure::ContextExceeded { prompt_tokens, .. }) = failure.downcast_ref()
                && !asked_again
            {
                asked_again = true;
                conversation.refused(*prompt_tokens);
                if conversation.make_room_for_summary() {
                    continue;
                }
            }
            tracing::warn!("no summary of the conversation: {failure:#}");
            return None;
        };
        let reply = self.read_text(stream, false, cost).await;
        reply.complete.then_some(reply.text)
    }

    /// Read the reply to a request without tools. With `stream_text` the text
    /// and the token usage go to the observer as they come.
    async fn read_text(
        &self,
        mut stream: ReplyStream,
        stream_text: bool,
        cost: &mut f64,
    ) -> TextReply {
        let mut text = String::new();
        let mut complete = true;
        loop {
            let event = tokio::select! {
                _ = self.cancel.cancelled() => {
                    return TextReply { text: String::new(), complete: false };
                }
                e = stream.next() => match e {
                    None => break,
                    Some(ev) => ev,
                },
            };
            match event {
                Ok(ApiEvent::Text(t)) => {
                    if stream_text {
                        self.observer.on_stream_chunk(&t);
                    }
                    text.push_str(&t);
                }
                Ok(ApiEvent::Usage(usage)) => {
                    *cost += usage.cost_usd.unwrap_or(0.0);
                    if stream_text {
                        report_usage(self.observer, &usage);
                    }
                }
                Ok(ApiEvent::Truncated) => complete = false,
                // A tools-disabled request should not yield calls; ignore any
                // that arrive rather than inventing tool results for them.
                Ok(
                    ApiEvent::ToolCall(_) | ApiEvent::BadToolCall { .. } | ApiEvent::Reasoning(_),
                ) => {}
                Ok(ApiEvent::Done(_)) => break,
                Ok(ApiEvent::Error(_)) | Err(_) => {
                    complete = false;
                    break;
                }
            }
        }
        TextReply {
            text: text.trim().to_string(),
            complete,
        }
    }

    /// End a turn that hit a budget (rounds or dollars).
    ///
    /// The cap is a budget, not a failure. Spend one final tools-disabled round
    /// so the model hands off in prose instead of the transcript ending on a
    /// bare marker: that hand-off is what lets a "continue" resume rather than
    /// re-explore. The conversation ends on `tool` results (every round appends
    /// its results before either cap is checked), so appending a `user`
    /// instruction is valid — an unanswered `assistant` tool_calls message
    /// would be rejected by the API. The hand-off's own cost is part of the
    /// turn's spend.
    async fn finish_with_handoff(
        &self,
        mut conversation: Conversation,
        marker: &str,
        mut visible: String,
        mut total_cost: f64,
    ) -> LoopOutcome {
        self.observer.on_stream_chunk(marker);
        visible.push_str(marker);

        let mut answer = marker.trim().to_string();
        if let Some(handoff) = self.handoff_round(&mut conversation, &mut total_cost).await {
            visible.push_str(&format!("\n\n{handoff}"));
            answer.push_str(&format!("\n\n{handoff}"));
        }
        conversation.push(assistant_text_msg(&answer, ""));
        LoopOutcome::answered(visible, &answer, total_cost)
    }

    /// Final tools-disabled round after a budget trips.
    ///
    /// Returns the model's hand-off text (`None` when the call failed, was
    /// cancelled, or produced nothing). Text is streamed to the observer and
    /// also returned so the caller can fold it into the turn's visible output —
    /// that is what the TUI stores as the assistant transcript and replays next
    /// turn.
    async fn handoff_round(
        &self,
        conversation: &mut Conversation,
        cost: &mut f64,
    ) -> Option<String> {
        // No schemas: the model cannot keep working, only report.
        let completed = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return None,
            r = self.send(conversation, &[], Some(HANDOFF_INSTRUCTION), cost) => r,
        };
        let stream = match completed {
            Ok(stream) => stream,
            Err(e) => {
                tracing::warn!("tool-agent hand-off round failed: {e:#}");
                return None;
            }
        };
        let text = self.read_text(stream, true, cost).await.text;
        (!text.is_empty()).then_some(text)
    }
}

fn report_usage(observer: &dyn AcpObserver, usage: &crate::swarm::backend::TokenUsage) {
    observer.on_turn_token_usage(&crate::acp::protocol::TokenUsage {
        input_tokens: usage.input_tokens,
        cache_creation_input_tokens: 0,
        cache_read_input_tokens: 0,
        output_tokens: usage.output_tokens,
    });
}

/// Parse `agent.toolAgent.costCeilingUsd`: a positive, finite dollar amount.
/// Absent or `0` means no ceiling; any other unusable value (negative, a
/// string, …) also means none, but is logged so the operator learns it was
/// ignored.
fn parse_cost_ceiling(value: Option<Value>) -> Option<f64> {
    let value = value?;
    match value.as_f64() {
        Some(usd) if usd.is_finite() && usd > 0.0 => Some(usd),
        Some(0.0) => None,
        _ => {
            tracing::warn!(
                "ignoring {} = {value}: expected a positive dollar amount",
                settings::AGENT_TOOL_AGENT_COST_CEILING_USD
            );
            None
        }
    }
}

/// Build the assistant message that carries `tool_calls`. OpenAI requires
/// `function.arguments` to be a JSON *string*.
///
/// `reasoning_content` is set **unconditionally** — `""` when the round
/// streamed no reasoning. DeepSeek's thinking-mode guide: "For requests
/// carrying the `tools` parameter, the `reasoning_content` must be fully passed
/// back to the API in all subsequent requests … If your code does not
/// correctly pass back `reasoning_content`, the API will return a 400 error."
/// Omitting the key on an empty round is exactly the shape that rule rejects.
fn assistant_tool_call_msg(text: &str, calls: &[ToolCall], reasoning: &str) -> Value {
    let tool_calls: Vec<Value> = calls
        .iter()
        .map(|c| {
            json!({
                "id": c.id,
                "type": "function",
                "function": { "name": c.name, "arguments": c.args.to_string() }
            })
        })
        .collect();
    json!({
        "role": "assistant",
        "content": if text.is_empty() { Value::Null } else { json!(text) },
        "reasoning_content": reasoning,
        "tool_calls": tool_calls,
    })
}

/// The last message of a turn: no request follows it, but the next turn sends
/// it again.
fn assistant_text_msg(text: &str, reasoning: &str) -> Value {
    json!({ "role": "assistant", "content": text.trim(), "reasoning_content": reasoning })
}

fn tool_result_msg(call_id: &str, content: &str) -> Value {
    json!({ "role": "tool", "tool_call_id": call_id, "content": content })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::swarm::backend::{StopReason, TokenUsage};
    use crate::types::FileScope;
    use anyhow::Result;
    use futures::Stream;
    use serde_json::json;
    use std::collections::VecDeque;
    use std::path::Path;
    use std::pin::Pin;
    use std::sync::Mutex;

    use super::super::tools::{Tool, ToolOutcome};

    /// Client that replays a scripted list of event batches, one per round.
    struct ScriptedClient {
        rounds: Mutex<VecDeque<Vec<ApiEvent>>>,
    }

    #[async_trait::async_trait]
    impl ApiClient for ScriptedClient {
        async fn complete(
            &self,
            _request: ApiRequest,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<ApiEvent>> + Send>>> {
            let batch = self
                .rounds
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| vec![ApiEvent::Done(StopReason::EndTurn)]);
            Ok(Box::pin(futures::stream::iter(batch.into_iter().map(Ok))))
        }
    }

    struct EchoTool;
    #[async_trait::async_trait]
    impl Tool for EchoTool {
        fn name(&self) -> &str {
            "echo"
        }
        fn schema(&self) -> Value {
            json!({ "type": "function", "function": { "name": "echo", "parameters": { "type": "object", "properties": {} } } })
        }
        async fn run(&self, args: Value, _ctx: &ToolCtx) -> ToolOutcome {
            ToolOutcome::ok(format!("echoed:{args}"))
        }
    }

    struct NoopObserver;
    impl AcpObserver for NoopObserver {
        fn on_stream_chunk(&self, _t: &str) {}
        fn on_tool_call_started(&self, _t: &str) {}
        fn on_streaming_status(&self, _t: &str) {}
        fn on_message_complete(&self, _r: &str, _c: &str) {}
        fn on_proposal_deferred(&self, _p: &Path, _o: Option<&str>, _n: &str) {}
    }

    fn ctx() -> ToolCtx {
        ToolCtx {
            workspace_root: std::env::temp_dir(),
            additional_roots: vec![],
            scope: FileScope::default(),
            snapshot: None,
            policy: crate::agent_session::tool_agent::policy::ToolPolicy::default(),
            auto_approve: false,
            observer: None,
            sensitive: crate::scope_enforcer::SensitivePolicy::default(),
            claims: None,
            background: Default::default(),
        }
    }

    fn initial_messages() -> Vec<Value> {
        vec![
            json!({ "role": "system", "content": "sys" }),
            json!({ "role": "user", "content": "go" }),
        ]
    }

    /// Client that records each `ApiRequest` then replays scripted events.
    struct RecordingClient {
        rounds: Mutex<VecDeque<Vec<ApiEvent>>>,
        seen: Mutex<Vec<Vec<Value>>>,
        seen_effort: Mutex<Vec<Option<String>>>,
    }

    #[async_trait::async_trait]
    impl ApiClient for RecordingClient {
        async fn complete(
            &self,
            request: ApiRequest,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<ApiEvent>> + Send>>> {
            self.seen.lock().unwrap().push(request.messages);
            self.seen_effort
                .lock()
                .unwrap()
                .push(request.reasoning_effort.clone());
            let batch = self
                .rounds
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| vec![ApiEvent::Done(StopReason::EndTurn)]);
            Ok(Box::pin(futures::stream::iter(batch.into_iter().map(Ok))))
        }
    }

    #[tokio::test]
    async fn assistant_tool_call_replay_includes_reasoning_content() {
        let client = RecordingClient {
            rounds: Mutex::new(VecDeque::from(vec![
                vec![
                    ApiEvent::Reasoning("let me think".into()),
                    tool_call("echo"),
                    ApiEvent::Done(StopReason::ToolUse),
                ],
                vec![
                    ApiEvent::Text("ok".into()),
                    ApiEvent::Done(StopReason::EndTurn),
                ],
            ])),
            seen: Mutex::new(Vec::new()),
            seen_effort: Mutex::new(Vec::new()),
        };
        let tools = ToolRegistry::new(vec![Box::new(EchoTool)]);
        let cancel = CancellationToken::new();
        let outcome = run_agent_loop(
            &client,
            &tools,
            &ctx(),
            &NoopObserver,
            "deepseek-v4-pro",
            None,
            initial_messages(),
            &LoopLimits::default(),
            &cancel,
        )
        .await;
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        let seen = client.seen.lock().unwrap();
        assert!(
            seen.len() >= 2,
            "expected a second request after the tool round"
        );
        let assistant = seen[1]
            .iter()
            .find(|m| m.get("role").and_then(|r| r.as_str()) == Some("assistant"))
            .expect("assistant tool-call message on second request");
        assert_eq!(assistant["reasoning_content"], "let me think");
    }

    /// A tool-call round that streamed no reasoning still carries the key: the
    /// API rejects a tools-bearing history whose assistant turns lack it.
    #[test]
    fn tool_call_message_carries_empty_reasoning_content() {
        let calls = vec![ToolCall {
            id: "call_1".into(),
            name: "echo".into(),
            args: json!({}),
        }];
        let msg = assistant_tool_call_msg("", &calls, "");
        assert_eq!(msg.get("reasoning_content"), Some(&json!("")));
        assert!(msg["content"].is_null());
    }

    /// The resolved effort is attached to *every* API call in the turn — the
    /// tool rounds and the capped hand-off — so thinking mode cannot silently
    /// drift back to the provider default mid-turn.
    #[tokio::test]
    async fn reasoning_effort_reaches_every_request_in_the_turn() {
        let client = RecordingClient {
            rounds: Mutex::new(VecDeque::from(vec![
                vec![tool_call("echo"), ApiEvent::Done(StopReason::ToolUse)],
                vec![
                    ApiEvent::Text("done".into()),
                    ApiEvent::Done(StopReason::EndTurn),
                ],
            ])),
            seen: Mutex::new(Vec::new()),
            seen_effort: Mutex::new(Vec::new()),
        };
        let tools = ToolRegistry::new(vec![Box::new(EchoTool)]);
        let cancel = CancellationToken::new();
        let outcome = run_agent_loop(
            &client,
            &tools,
            &ctx(),
            &NoopObserver,
            "deepseek-v4-pro",
            Some("max"),
            initial_messages(),
            &LoopLimits::default(),
            &cancel,
        )
        .await;
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        let seen = client.seen_effort.lock().unwrap();
        assert_eq!(seen.len(), 2, "one request per round: {seen:?}");
        assert!(
            seen.iter().all(|e| e.as_deref() == Some("max")),
            "every round must carry the resolved effort: {seen:?}"
        );
    }

    fn tool_call(name: &str) -> ApiEvent {
        ApiEvent::ToolCall(ToolCall {
            id: "call_1".into(),
            name: name.into(),
            args: json!({ "x": 1 }),
        })
    }

    #[tokio::test]
    async fn executes_tool_then_returns_final_answer() {
        let client = ScriptedClient {
            rounds: Mutex::new(VecDeque::from(vec![
                vec![tool_call("echo"), ApiEvent::Done(StopReason::ToolUse)],
                vec![
                    ApiEvent::Text("done: 42".into()),
                    ApiEvent::Usage(TokenUsage {
                        input_tokens: 5,
                        output_tokens: 2,
                        cost_usd: Some(0.001),
                        duration_ms: None,
                    }),
                    ApiEvent::Done(StopReason::EndTurn),
                ],
            ])),
        };
        let tools = ToolRegistry::new(vec![Box::new(EchoTool)]);
        let cancel = CancellationToken::new();
        let outcome = run_agent_loop(
            &client,
            &tools,
            &ctx(),
            &NoopObserver,
            "deepseek-v4-pro",
            None,
            initial_messages(),
            &LoopLimits::default(),
            &cancel,
        )
        .await;
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert!(outcome.visible.contains("done: 42"));
        assert!((outcome.total_cost_usd - 0.001).abs() < 1e-9);
    }

    #[tokio::test]
    async fn unknown_tool_feeds_error_then_continues() {
        let client = ScriptedClient {
            rounds: Mutex::new(VecDeque::from(vec![
                vec![tool_call("nope"), ApiEvent::Done(StopReason::ToolUse)],
                vec![
                    ApiEvent::Text("recovered".into()),
                    ApiEvent::Done(StopReason::EndTurn),
                ],
            ])),
        };
        let tools = ToolRegistry::new(vec![Box::new(EchoTool)]);
        let cancel = CancellationToken::new();
        let outcome = run_agent_loop(
            &client,
            &tools,
            &ctx(),
            &NoopObserver,
            "m",
            None,
            initial_messages(),
            &LoopLimits::default(),
            &cancel,
        )
        .await;
        assert!(outcome.error.is_none());
        assert!(outcome.visible.contains("recovered"));
    }

    fn recording(rounds: Vec<Vec<ApiEvent>>) -> RecordingClient {
        RecordingClient {
            rounds: Mutex::new(VecDeque::from(rounds)),
            seen: Mutex::new(Vec::new()),
            seen_effort: Mutex::new(Vec::new()),
        }
    }

    async fn run_with(client: &dyn ApiClient, observer: &dyn AcpObserver) -> LoopOutcome {
        let tools = ToolRegistry::new(vec![Box::new(EchoTool), Box::new(FakeEdit)]);
        run_agent_loop(
            client,
            &tools,
            &ctx(),
            observer,
            "m",
            None,
            initial_messages(),
            &LoopLimits::default(),
            &CancellationToken::new(),
        )
        .await
    }

    /// A reasoning-only round (Qwen4 stopping right after its thinking) is
    /// retried once: the round's reasoning on an empty assistant message, then
    /// the nudge as the last message of the context.
    #[tokio::test]
    async fn empty_round_is_retried_once_with_a_nudge() {
        let client = recording(vec![
            vec![
                ApiEvent::Reasoning("hmm".into()),
                ApiEvent::Done(StopReason::EndTurn),
            ],
            vec![
                ApiEvent::Text("answer".into()),
                ApiEvent::Done(StopReason::EndTurn),
            ],
        ]);
        let outcome = run_with(&client, &NoopObserver).await;
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert_eq!(outcome.visible, "answer");
        let seen = client.seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "exactly one retry");
        let retry = &seen[1];
        let n = retry.len();
        assert_eq!(retry[n - 2]["role"], "assistant");
        assert_eq!(retry[n - 2]["reasoning_content"], "hmm");
        assert_eq!(retry[n - 1]["role"], "user");
        assert_eq!(retry[n - 1]["content"], EMPTY_ROUND_NUDGE);
    }

    /// The retry is spent once per turn: a second empty round ends the turn
    /// with a visible marker instead of a silent stop.
    #[tokio::test]
    async fn second_empty_round_ends_with_a_marker() {
        let client = recording(vec![
            vec![ApiEvent::Done(StopReason::EndTurn)],
            vec![
                ApiEvent::Reasoning("still thinking".into()),
                ApiEvent::Done(StopReason::EndTurn),
            ],
            vec![
                ApiEvent::Text("never requested".into()),
                ApiEvent::Done(StopReason::EndTurn),
            ],
        ]);
        let outcome = run_with(&client, &NoopObserver).await;
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert!(
            outcome.visible.contains("without a reply or a tool call"),
            "{}",
            outcome.visible
        );
        assert!(!outcome.visible.contains("never requested"));
        assert_eq!(client.seen.lock().unwrap().len(), 2);
    }

    /// On the last allowed round there is no retry (it would leave the nudge
    /// for the hand-off to follow): the turn ends with the marker.
    #[tokio::test]
    async fn empty_last_round_is_not_retried() {
        let client = recording(vec![
            vec![
                ApiEvent::Reasoning("hmm".into()),
                ApiEvent::Done(StopReason::EndTurn),
            ],
            vec![
                ApiEvent::Text("never requested".into()),
                ApiEvent::Done(StopReason::EndTurn),
            ],
        ]);
        let tools = ToolRegistry::new(vec![Box::new(EchoTool)]);
        let limits = LoopLimits {
            max_rounds: 1,
            cost_ceiling_usd: None,
            ..Default::default()
        };
        let outcome = run_agent_loop(
            &client,
            &tools,
            &ctx(),
            &NoopObserver,
            "m",
            None,
            initial_messages(),
            &limits,
            &CancellationToken::new(),
        )
        .await;
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert!(
            outcome.visible.contains("without a reply or a tool call"),
            "{}",
            outcome.visible
        );
        assert_eq!(client.seen.lock().unwrap().len(), 1);
    }

    /// A reply cut off at the server's token limit is reported, not retried:
    /// with no `max_tokens` sent, the limit is the context window.
    #[tokio::test]
    async fn truncated_round_is_reported_without_a_retry() {
        let client = recording(vec![
            vec![
                ApiEvent::Reasoning("long thought".into()),
                ApiEvent::Truncated,
                ApiEvent::Done(StopReason::EndTurn),
            ],
            vec![
                ApiEvent::Text("never requested".into()),
                ApiEvent::Done(StopReason::EndTurn),
            ],
        ]);
        let outcome = run_with(&client, &NoopObserver).await;
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert!(
            outcome.visible.contains("finish_reason \"length\""),
            "{}",
            outcome.visible
        );
        assert_eq!(client.seen.lock().unwrap().len(), 1);
    }

    /// Five identical calls: the 3rd and 4th results carry the note, the 5th
    /// is not run, and the turn hands off.
    #[tokio::test]
    async fn repeated_identical_calls_are_nudged_then_stopped() {
        let mut rounds: Vec<Vec<ApiEvent>> = (0..5)
            .map(|_| vec![tool_call("echo"), ApiEvent::Done(StopReason::ToolUse)])
            .collect();
        rounds.push(vec![
            ApiEvent::Text("looped on echo; next: try grep".into()),
            ApiEvent::Done(StopReason::EndTurn),
        ]);
        let client = recording(rounds);
        let observer = CompletionObserver::default();
        let outcome = run_with(&client, &observer).await;
        assert!(outcome.error.is_none(), "{:?}", outcome.error);

        let completed = observer.completed.lock().unwrap().clone();
        assert_eq!(completed.len(), 5);
        assert!(!completed[1].content.contains("[gaviero:"), "{}", completed[1].content);
        assert!(
            completed[2].content.starts_with("echoed:")
                && completed[2].content.contains("this exact echo call 3 times"),
            "{}",
            completed[2].content
        );
        assert!(completed[3].content.contains("4 times"), "{}", completed[3].content);
        assert!(
            completed[4].content.starts_with("Not run: this is call 5"),
            "{}",
            completed[4].content
        );
        assert!(completed[4].is_error);
        assert!(
            outcome.visible.contains("echo was called 5 times"),
            "{}",
            outcome.visible
        );
        assert!(outcome.visible.contains("next: try grep"), "{}", outcome.visible);
        let seen = client.seen.lock().unwrap();
        assert_eq!(seen.len(), 6, "five tool rounds, then the hand-off");
        assert_eq!(
            seen[5].last().unwrap()["content"],
            HANDOFF_INSTRUCTION,
            "the last request is the tools-disabled hand-off"
        );
    }

    /// Asking a running command again is how a model waits for it.
    #[cfg(unix)]
    #[tokio::test]
    async fn waiting_for_a_command_is_not_a_repeat() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            workspace_root: dir.path().to_path_buf(),
            auto_approve: true,
            ..ctx()
        };
        let call = |name: &str, args: Value| {
            let call = ToolCall { id: "c".into(), name: name.into(), args };
            vec![ApiEvent::ToolCall(call), ApiEvent::Done(StopReason::ToolUse)]
        };
        let mut rounds =
            vec![call("Bash", json!({ "command": "sleep 60", "run_in_background": true }))];
        rounds.extend((0..10).map(|_| call("BashOutput", json!({ "bash_id": "bash_1" }))));
        rounds.push(vec![ApiEvent::Text("done".into()), ApiEvent::Done(StopReason::EndTurn)]);
        let client = recording(rounds);
        let observer = CompletionObserver::default();
        let outcome = run_agent_loop(
            &client,
            &ToolRegistry::full_chat(),
            &ctx,
            &observer,
            "m",
            None,
            initial_messages(),
            &LoopLimits::default(),
            &CancellationToken::new(),
        )
        .await;
        assert_eq!((outcome.visible.as_str(), outcome.error), ("done", None));
        let completed = observer.completed.lock().unwrap().clone();
        assert_eq!(completed.len(), 11);
        for asked in &completed[1..] {
            assert_eq!((asked.content.as_str(), asked.is_error), ("running\n(no new output)", false));
        }
        assert_eq!(ctx.background.stop_all().await, ["sleep 60"]);
    }

    fn bad_call(name: &str, raw_args: &str) -> ApiEvent {
        ApiEvent::BadToolCall {
            id: "bad_1".into(),
            name: name.into(),
            raw_args: raw_args.into(),
            error: format!("tool '{name}' has malformed arguments JSON: key must be a string"),
        }
    }

    /// Invalid JSON is the model's mistake to correct: it gets the error as
    /// the call's result, the replayed call holds `{}` (a server refuses a
    /// history with arguments that are not JSON), and the turn goes on.
    #[tokio::test]
    async fn invalid_arguments_go_back_to_the_model_and_the_turn_goes_on() {
        let client = recording(vec![
            vec![bad_call("echo", "{not json"), ApiEvent::Done(StopReason::ToolUse)],
            vec![
                ApiEvent::Text("corrected".into()),
                ApiEvent::Done(StopReason::EndTurn),
            ],
        ]);
        let observer = CompletionObserver::default();
        let outcome = run_with(&client, &observer).await;
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert_eq!(outcome.visible, "corrected");

        let seen = client.seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        let n = seen[1].len();
        let call = &seen[1][n - 2]["tool_calls"][0];
        assert_eq!(call["id"], "bad_1");
        assert_eq!(call["function"]["name"], "echo");
        assert_eq!(call["function"]["arguments"], "{}");
        let result = &seen[1][n - 1];
        assert_eq!(result["role"], "tool");
        assert_eq!(result["tool_call_id"], "bad_1");
        let text = result["content"].as_str().unwrap();
        assert!(text.starts_with("Error: the arguments were not valid JSON:"), "{text}");
        assert!(text.contains("malformed arguments"), "{text}");
        assert!(text.contains("What you sent: {not json."), "{text}");

        assert_eq!(observer.started.lock().unwrap().len(), 1);
        let completed = observer.completed.lock().unwrap();
        assert_eq!(completed.len(), 1);
        assert!(completed[0].is_error);
    }

    /// Only the first 2000 characters go back, cut at a character.
    #[test]
    fn long_invalid_arguments_are_cut() {
        let bad = BadArguments {
            raw: "é".repeat(BAD_ARGS_SHOWN + 500),
            error: "x".into(),
        };
        assert_eq!(bad.answer(false).matches('é').count(), BAD_ARGS_SHOWN);
    }

    /// One bad call does not cost the round its good one, and the results
    /// keep the order of the calls.
    #[tokio::test]
    async fn a_good_call_beside_a_bad_one_still_runs() {
        let client = recording(vec![
            vec![
                bad_call("echo", "{oops"),
                tool_call("echo"),
                ApiEvent::Done(StopReason::ToolUse),
            ],
            vec![
                ApiEvent::Text("done".into()),
                ApiEvent::Done(StopReason::EndTurn),
            ],
        ]);
        let outcome = run_with(&client, &NoopObserver).await;
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        let seen = client.seen.lock().unwrap();
        let n = seen[1].len();
        let calls = seen[1][n - 3]["tool_calls"].as_array().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0]["function"]["arguments"], "{}");
        assert_eq!(calls[1]["function"]["arguments"], "{\"x\":1}");
        assert_eq!(seen[1][n - 2]["tool_call_id"], "bad_1");
        assert!(seen[1][n - 2]["content"].as_str().unwrap().starts_with("Error:"));
        assert_eq!(seen[1][n - 1]["tool_call_id"], "call_1");
        assert_eq!(seen[1][n - 1]["content"], "echoed:{\"x\":1}");
    }

    /// The same broken call over and over is a loop like any other.
    #[tokio::test]
    async fn repeated_bad_calls_end_in_the_handoff() {
        let mut rounds: Vec<Vec<ApiEvent>> = (0..5)
            .map(|_| vec![bad_call("echo", "{oops"), ApiEvent::Done(StopReason::ToolUse)])
            .collect();
        rounds.push(vec![
            // A call in the tools-disabled round is ignored.
            bad_call("echo", "{oops"),
            ApiEvent::Text("could not call echo".into()),
            ApiEvent::Done(StopReason::EndTurn),
        ]);
        let client = recording(rounds);
        let outcome = run_with(&client, &NoopObserver).await;
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert!(outcome.visible.contains("echo was called 5 times"), "{}", outcome.visible);
        assert!(outcome.visible.contains("could not call echo"), "{}", outcome.visible);
        assert_eq!(client.seen.lock().unwrap().len(), 6);
    }

    /// Bad calls are told apart by what was sent, not by the `{}` they are
    /// replayed with: five different ones are five attempts, not a loop.
    #[tokio::test]
    async fn different_bad_calls_are_not_a_repeat() {
        let mut rounds: Vec<Vec<ApiEvent>> = (0..5)
            .map(|i| {
                vec![bad_call("echo", &format!("{{oops {i}")), ApiEvent::Done(StopReason::ToolUse)]
            })
            .collect();
        rounds.push(vec![
            ApiEvent::Text("finished".into()),
            ApiEvent::Done(StopReason::EndTurn),
        ]);
        let client = recording(rounds);
        let outcome = run_with(&client, &NoopObserver).await;
        assert_eq!(outcome.visible, "finished");
    }

    /// Cut off in the middle of a call: sending the same call again would be
    /// cut off again, so the model is asked for a smaller one.
    #[tokio::test]
    async fn a_call_cut_off_at_the_token_limit_asks_for_a_smaller_one() {
        let client = recording(vec![
            vec![
                bad_call("echo", "{\"content\": \"half of a fi"),
                ApiEvent::Truncated,
                ApiEvent::Done(StopReason::EndTurn),
            ],
            vec![
                ApiEvent::Text("in two parts".into()),
                ApiEvent::Done(StopReason::EndTurn),
            ],
        ]);
        let outcome = run_with(&client, &NoopObserver).await;
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert_eq!(outcome.visible, "in two parts");
        let seen = client.seen.lock().unwrap();
        let text = seen[1].last().unwrap()["content"].as_str().unwrap().to_string();
        assert!(text.contains("cut off at the server's token limit"), "{text}");
        assert!(text.contains("Send a smaller call"), "{text}");
        assert!(!text.contains("half of a fi"), "{text}");
    }

    /// A successful edit changes what a repeated read or command returns, so
    /// it resets the counts: eight identical calls around one edit never stop.
    #[tokio::test]
    async fn a_successful_edit_resets_the_repeat_counts() {
        let mut rounds: Vec<Vec<ApiEvent>> = Vec::new();
        for _ in 0..4 {
            rounds.push(vec![tool_call("echo"), ApiEvent::Done(StopReason::ToolUse)]);
        }
        rounds.push(vec![tool_call("Edit"), ApiEvent::Done(StopReason::ToolUse)]);
        for _ in 0..4 {
            rounds.push(vec![tool_call("echo"), ApiEvent::Done(StopReason::ToolUse)]);
        }
        rounds.push(vec![
            ApiEvent::Text("finished".into()),
            ApiEvent::Done(StopReason::EndTurn),
        ]);
        let client = recording(rounds);
        let observer = CompletionObserver::default();
        let outcome = run_with(&client, &observer).await;
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert_eq!(outcome.visible, "finished");
        let completed = observer.completed.lock().unwrap().clone();
        assert_eq!(completed.len(), 9);
        assert!(completed.iter().all(|c| !c.content.starts_with("Not run")));
        assert!(!completed[6].content.contains("[gaviero:"), "2nd call after the edit");
        assert!(completed[7].content.contains("3 times"), "3rd call after the edit");
    }

    /// An `Edit` that always succeeds, for the repeat-reset test.
    struct FakeEdit;
    #[async_trait::async_trait]
    impl Tool for FakeEdit {
        fn name(&self) -> &str {
            "Edit"
        }
        fn schema(&self) -> Value {
            json!({ "type": "function", "function": { "name": "Edit", "parameters": { "type": "object", "properties": {} } } })
        }
        async fn run(&self, _args: Value, _ctx: &ToolCtx) -> ToolOutcome {
            ToolOutcome::ok("edited".to_string())
        }
    }

    #[derive(Clone)]
    struct Completed {
        name: String,
        id: Option<String>,
        summary: Option<String>,
        input: Value,
        content: String,
        is_error: bool,
    }

    /// Records started summaries and completed tool calls.
    #[derive(Default)]
    struct CompletionObserver {
        started: Mutex<Vec<String>>,
        completed: Mutex<Vec<Completed>>,
    }
    impl AcpObserver for CompletionObserver {
        fn on_stream_chunk(&self, _t: &str) {}
        fn on_tool_call_started(&self, t: &str) {
            self.started.lock().unwrap().push(t.to_string());
        }
        fn on_tool_call_completed(&self, o: &crate::observer::ToolCallOutcome<'_>) {
            let Some(crate::observer::ToolOutputOutcome::Full { content, is_error }) = o.output
            else {
                panic!("tool agent always reports a full result");
            };
            assert!(o.duration.is_some());
            self.completed.lock().unwrap().push(Completed {
                name: o.name.to_string(),
                id: o.tool_use_id.map(str::to_string),
                summary: o.summary.map(str::to_string),
                input: o.input.cloned().unwrap_or(Value::Null),
                content: content.to_string(),
                is_error,
            });
        }
        fn on_streaming_status(&self, _t: &str) {}
        fn on_message_complete(&self, _r: &str, _c: &str) {}
        fn on_proposal_deferred(&self, _p: &Path, _o: Option<&str>, _n: &str) {}
    }

    #[tokio::test]
    async fn tool_completion_reports_raw_args_and_result() {
        let client = ScriptedClient {
            rounds: Mutex::new(VecDeque::from(vec![
                vec![
                    tool_call("echo"),
                    ApiEvent::ToolCall(ToolCall {
                        id: "call_2".into(),
                        name: "nope".into(),
                        args: json!({}),
                    }),
                    ApiEvent::Done(StopReason::ToolUse),
                ],
                vec![
                    ApiEvent::Text("done".into()),
                    ApiEvent::Done(StopReason::EndTurn),
                ],
            ])),
        };
        let tools = ToolRegistry::new(vec![Box::new(EchoTool)]);
        let observer = CompletionObserver::default();
        let outcome = run_agent_loop(
            &client,
            &tools,
            &ctx(),
            &observer,
            "m",
            None,
            initial_messages(),
            &LoopLimits::default(),
            &CancellationToken::new(),
        )
        .await;
        assert!(outcome.error.is_none());

        let started = observer.started.lock().unwrap().clone();
        let completed = observer.completed.lock().unwrap().clone();
        assert_eq!(completed.len(), 2);
        let echo = &completed[0];
        assert_eq!(echo.name, "echo");
        assert_eq!(echo.id.as_deref(), Some("call_1"));
        assert_eq!(echo.summary.as_deref(), Some(started[0].as_str()));
        assert_eq!(echo.input, json!({ "x": 1 }));
        assert_eq!(echo.content, "echoed:{\"x\":1}");
        assert!(!echo.is_error);
        let unknown = &completed[1];
        assert_eq!(unknown.name, "nope");
        assert!(unknown.content.contains("unknown tool"));
        assert!(unknown.is_error);
    }

    #[tokio::test]
    async fn max_rounds_caps_runaway() {
        let mut rounds = VecDeque::new();
        for _ in 0..10 {
            rounds.push_back(vec![tool_call("echo"), ApiEvent::Done(StopReason::ToolUse)]);
        }
        let client = ScriptedClient {
            rounds: Mutex::new(rounds),
        };
        let tools = ToolRegistry::new(vec![Box::new(EchoTool)]);
        let cancel = CancellationToken::new();
        let limits = LoopLimits {
            max_rounds: 3,
            cost_ceiling_usd: None,
            ..Default::default()
        };
        let outcome = run_agent_loop(
            &client,
            &tools,
            &ctx(),
            &NoopObserver,
            "m",
            None,
            initial_messages(),
            &limits,
            &cancel,
        )
        .await;
        assert!(outcome.error.is_none());
        assert!(
            outcome.visible.contains("3-round tool limit"),
            "got: {}",
            outcome.visible
        );
        // The hand-off round was requested but the scripted client had no
        // batch left, so it returned no text: the turn must still be a clean
        // success with the marker intact, not an error.
        assert!(
            outcome.visible.trim_end().ends_with("hand-off]"),
            "got: {}",
            outcome.visible
        );
    }

    /// Hitting the cap must produce a *usable* hand-off, not a bare marker:
    /// that text is what the next turn replays, so without it a "continue"
    /// re-derives everything the capped turn had already established.
    #[tokio::test]
    async fn cap_trip_runs_a_handoff_round_and_keeps_its_text() {
        let mut rounds = VecDeque::new();
        for _ in 0..3 {
            rounds.push_back(vec![tool_call("echo"), ApiEvent::Done(StopReason::ToolUse)]);
        }
        rounds.push_back(vec![
            ApiEvent::Text("read src/a.rs; edited B::c; next: cargo test".into()),
            ApiEvent::Done(StopReason::EndTurn),
        ]);
        let client = ScriptedClient {
            rounds: Mutex::new(rounds),
        };
        let tools = ToolRegistry::new(vec![Box::new(EchoTool)]);
        let cancel = CancellationToken::new();
        let limits = LoopLimits {
            max_rounds: 3,
            cost_ceiling_usd: None,
            ..Default::default()
        };
        let outcome = run_agent_loop(
            &client,
            &tools,
            &ctx(),
            &NoopObserver,
            "m",
            None,
            initial_messages(),
            &limits,
            &cancel,
        )
        .await;
        assert!(outcome.error.is_none());
        assert!(outcome.visible.contains("3-round tool limit"));
        assert!(
            outcome.visible.contains("next: cargo test"),
            "hand-off text must reach the turn output: {}",
            outcome.visible
        );
    }

    fn priced_tool_round(cost: f64) -> Vec<ApiEvent> {
        vec![
            tool_call("echo"),
            ApiEvent::Usage(TokenUsage {
                input_tokens: 10,
                output_tokens: 1,
                cost_usd: Some(cost),
                duration_ms: None,
            }),
            ApiEvent::Done(StopReason::ToolUse),
        ]
    }

    /// The dollar ceiling trips like the round cap: it stops after the round's
    /// tool results are appended, then runs the hand-off — whose own cost is
    /// part of the turn's spend.
    #[tokio::test]
    async fn cost_ceiling_trip_runs_a_handoff_and_counts_its_cost() {
        let client = ScriptedClient {
            rounds: Mutex::new(VecDeque::from(vec![
                priced_tool_round(0.6),
                priced_tool_round(0.6),
                vec![
                    ApiEvent::Text("spent the budget on src/a.rs; next: tests".into()),
                    ApiEvent::Usage(TokenUsage {
                        input_tokens: 10,
                        output_tokens: 5,
                        cost_usd: Some(0.1),
                        duration_ms: None,
                    }),
                    ApiEvent::Done(StopReason::EndTurn),
                ],
            ])),
        };
        let tools = ToolRegistry::new(vec![Box::new(EchoTool)]);
        let limits = LoopLimits {
            max_rounds: 10,
            cost_ceiling_usd: Some(1.0),
            ..Default::default()
        };
        let outcome = run_agent_loop(
            &client,
            &tools,
            &ctx(),
            &NoopObserver,
            "m",
            None,
            initial_messages(),
            &limits,
            &CancellationToken::new(),
        )
        .await;
        assert!(outcome.error.is_none());
        assert!(
            outcome.visible.contains("cost ceiling $1.0000 reached"),
            "{}",
            outcome.visible
        );
        assert!(outcome.visible.contains("next: tests"), "{}", outcome.visible);
        assert!((outcome.total_cost_usd - 1.3).abs() < 1e-9);
    }

    #[test]
    fn cost_ceiling_accepts_only_positive_amounts() {
        assert_eq!(parse_cost_ceiling(Some(json!(2.5))), Some(2.5));
        assert_eq!(parse_cost_ceiling(Some(json!(3))), Some(3.0));
        assert_eq!(parse_cost_ceiling(None), None);
        assert_eq!(parse_cost_ceiling(Some(json!(0))), None);
        assert_eq!(parse_cost_ceiling(Some(json!(-1.0))), None);
        assert_eq!(parse_cost_ceiling(Some(json!("5"))), None);
    }

    /// A cancelled turn must not spend an extra API call on the hand-off.
    #[tokio::test]
    async fn cancelled_turn_skips_the_handoff_round() {
        let client = ScriptedClient {
            rounds: Mutex::new(VecDeque::new()),
        };
        let tools = ToolRegistry::new(vec![Box::new(EchoTool)]);
        let cancel = CancellationToken::new();
        let limits = LoopLimits {
            max_rounds: 0,
            cost_ceiling_usd: None,
            ..Default::default()
        };
        cancel.cancel();
        let outcome = run_agent_loop(
            &client,
            &tools,
            &ctx(),
            &NoopObserver,
            "m",
            None,
            initial_messages(),
            &limits,
            &cancel,
        )
        .await;
        assert!(outcome.visible.contains("0-round tool limit"));
        assert!(!outcome.visible.contains("next: cargo test"));
    }

    #[test]
    fn loop_limits_resolve_from_the_workspace_cascade() {
        let dir = tempfile::tempdir().unwrap();
        let single =
            |dir: &std::path::Path| crate::workspace::Workspace::single_folder(dir.to_path_buf());
        assert_eq!(
            LoopLimits::from_workspace(&single(dir.path()), Some(dir.path())).max_rounds,
            DEFAULT_MAX_ROUNDS
        );

        let gaviero = dir.path().join(".gaviero");
        std::fs::create_dir_all(&gaviero).unwrap();
        std::fs::write(
            gaviero.join("settings.json"),
            r#"{ "agent": { "toolAgent": { "maxRounds": 120 } } }"#,
        )
        .unwrap();
        assert_eq!(
            LoopLimits::from_workspace(&single(dir.path()), Some(dir.path())).max_rounds,
            120
        );

        // Zero must not unbind the loop — an unbounded tool loop is never the
        // intent, so it falls back to the default cap.
        std::fs::write(
            gaviero.join("settings.json"),
            r#"{ "agent": { "toolAgent": { "maxRounds": 0 } } }"#,
        )
        .unwrap();
        assert_eq!(
            LoopLimits::from_workspace(&single(dir.path()), Some(dir.path())).max_rounds,
            DEFAULT_MAX_ROUNDS
        );
        assert_eq!(
            LoopLimits::from_workspace(&single(dir.path()), Some(dir.path())).cost_ceiling_usd,
            None
        );

        std::fs::write(
            gaviero.join("settings.json"),
            r#"{ "agent": { "toolAgent": { "costCeilingUsd": 0.25 } } }"#,
        )
        .unwrap();
        assert_eq!(
            LoopLimits::from_workspace(&single(dir.path()), Some(dir.path())).cost_ceiling_usd,
            Some(0.25)
        );
    }

    #[tokio::test]
    async fn bash_denied_feeds_error_to_model() {
        use std::sync::Arc;

        use crate::agent_session::tool_agent::policy::ScriptingObserver;

        let client = ScriptedClient {
            rounds: Mutex::new(VecDeque::from(vec![
                vec![
                    ApiEvent::ToolCall(ToolCall {
                        id: "c1".into(),
                        name: "Bash".into(),
                        args: json!({ "command": "npm install" }),
                    }),
                    ApiEvent::Done(StopReason::ToolUse),
                ],
                vec![
                    ApiEvent::Text("ok".into()),
                    ApiEvent::Done(StopReason::EndTurn),
                ],
            ])),
        };
        let tools = ToolRegistry::full_chat();
        let observer = Arc::new(ScriptingObserver {
            allow: false,
            prompted: Mutex::new(vec![]),
        });
        let mut ctx = ctx();
        ctx.observer = Some(observer.clone());
        let cancel = CancellationToken::new();
        let outcome = run_agent_loop(
            &client,
            &tools,
            &ctx,
            observer.as_ref(),
            "m",
            None,
            initial_messages(),
            &LoopLimits::default(),
            &cancel,
        )
        .await;
        assert!(outcome.error.is_none());
        assert_eq!(observer.prompted.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn pre_cancelled_returns_error() {
        let client = ScriptedClient {
            rounds: Mutex::new(VecDeque::new()),
        };
        let tools = ToolRegistry::new(vec![Box::new(EchoTool)]);
        let cancel = CancellationToken::new();
        cancel.cancel();
        let outcome = run_agent_loop(
            &client,
            &tools,
            &ctx(),
            &NoopObserver,
            "m",
            None,
            initial_messages(),
            &LoopLimits::default(),
            &cancel,
        )
        .await;
        assert_eq!(outcome.error.as_deref(), Some("turn cancelled"));
    }

    /// Refuses the first `refusals` requests with "loading its model", then
    /// answers "hello". `/health` is not asked: `is_loading` stays false.
    struct Loading {
        refusals: Mutex<u32>,
    }
    #[async_trait::async_trait]
    impl ApiClient for Loading {
        async fn complete(
            &self,
            _request: ApiRequest,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<ApiEvent>> + Send>>> {
            let mut left = self.refusals.lock().unwrap();
            if *left > 0 {
                *left -= 1;
                return Err(anyhow::Error::new(
                    crate::agent_session::tool_agent::client::ApiFailure::Loading,
                ));
            }
            Ok(Box::pin(futures::stream::iter(
                [ApiEvent::Text("hello".into()), ApiEvent::Done(StopReason::EndTurn)].map(Ok),
            )))
        }
    }

    fn short_wait(poll_ms: u64, limit_ms: u64, max_rounds: u32) -> LoopLimits {
        LoopLimits {
            max_rounds,
            load_wait: LoadWait {
                poll: std::time::Duration::from_millis(poll_ms),
                limit: std::time::Duration::from_millis(limit_ms),
            },
            ..Default::default()
        }
    }

    async fn run_limited(client: &dyn ApiClient, limits: &LoopLimits) -> LoopOutcome {
        run_agent_loop(
            client,
            &ToolRegistry::new(vec![Box::new(EchoTool)]),
            &ctx(),
            &NoopObserver,
            "m",
            None,
            initial_messages(),
            limits,
            &CancellationToken::new(),
        )
        .await
    }

    /// The request is sent again until the model is loaded, and the wait
    /// leaves no trace in the answer. The hand-off waits the same way.
    #[tokio::test]
    async fn a_refused_request_is_sent_again_once_the_model_is_loaded() {
        let client = Loading {
            refusals: Mutex::new(2),
        };
        let outcome = run_limited(&client, &short_wait(1, 60_000, 40)).await;
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert_eq!(outcome.visible, "hello");

        let client = Loading {
            refusals: Mutex::new(2),
        };
        let outcome = run_limited(&client, &short_wait(1, 60_000, 0)).await;
        assert!(outcome.visible.contains("0-round tool limit"));
        assert!(outcome.visible.ends_with("hello"), "{}", outcome.visible);
    }

    #[tokio::test]
    async fn a_model_that_never_loads_ends_the_turn() {
        let client = Loading {
            refusals: Mutex::new(u32::MAX),
        };
        let outcome = run_limited(&client, &short_wait(2, 20, 40)).await;
        assert_eq!(
            outcome.error.as_deref(),
            Some("the server is still loading its model after 20ms")
        );
        assert!(outcome.visible.is_empty());
    }

    /// Against HTTP, as llama-server does it: seven refusals, more than the
    /// client's own retries would bear, then a normal answer.
    #[tokio::test]
    async fn seven_503_loading_model_then_a_normal_answer() {
        use super::super::client::DeepseekClient;
        use super::super::config::{ApiClientConfig, ApiDialect, ApiKey};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let loading = r#"{"error":{"code":503,"message":"Loading model","type":"unavailable_error"}}"#;
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/health"))
            .respond_with(ResponseTemplate::new(503).set_body_string(loading))
            .up_to_n_times(3)
            .expect(3)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/health"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"status":"ok"}"#))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(503).set_body_string(loading))
            .up_to_n_times(7)
            .expect(7)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ready\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
            ))
            .expect(1)
            .mount(&server)
            .await;
        let client = DeepseekClient::new(Ok(ApiClientConfig {
            base_url: format!("{}/v1", server.uri()),
            api_key: ApiKey::new(""),
            pricing: None,
            dialect: ApiDialect::LlamaCpp,
        }));
        let outcome = run_limited(&client, &short_wait(2, 60_000, 40)).await;
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert_eq!(outcome.visible, "ready");
    }

    /// Refuses the first `refusals` requests as too long; the rest is the
    /// script's. Every request is recorded.
    struct TooLong {
        refusals: Mutex<u32>,
        prompt_tokens: Option<usize>,
        script: RecordingClient,
    }
    #[async_trait::async_trait]
    impl ApiClient for TooLong {
        async fn complete(
            &self,
            request: ApiRequest,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<ApiEvent>> + Send>>> {
            {
                let mut left = self.refusals.lock().unwrap();
                if *left > 0 {
                    *left -= 1;
                    self.script.seen.lock().unwrap().push(request.messages);
                    return Err(anyhow::Error::new(ApiFailure::ContextExceeded {
                        prompt_tokens: self.prompt_tokens,
                        detail: "llama.cpp returned 400: too long".into(),
                    }));
                }
            }
            self.script.complete(request).await
        }
    }

    fn say(text: &str) -> Vec<ApiEvent> {
        vec![
            ApiEvent::Text(text.into()),
            ApiEvent::Usage(TokenUsage {
                input_tokens: 0,
                output_tokens: 1,
                cost_usd: Some(0.5),
                duration_ms: None,
            }),
            ApiEvent::Done(StopReason::EndTurn),
        ]
    }

    /// What the user is told while the conversation is shortened.
    #[derive(Default)]
    struct ShortenObserver {
        compacted: Mutex<Vec<(String, u64, u64)>>,
        statuses: Mutex<Vec<String>>,
        text: Mutex<String>,
        usages: Mutex<u32>,
    }
    impl AcpObserver for ShortenObserver {
        fn on_stream_chunk(&self, t: &str) {
            self.text.lock().unwrap().push_str(t);
        }
        fn on_tool_call_started(&self, _t: &str) {}
        fn on_streaming_status(&self, t: &str) {
            self.statuses.lock().unwrap().push(t.to_string());
        }
        fn on_turn_token_usage(&self, _usage: &crate::acp::protocol::TokenUsage) {
            *self.usages.lock().unwrap() += 1;
        }
        fn on_context_compacted(&self, trigger: &str, pre: Option<u64>, post: Option<u64>) {
            self.compacted.lock().unwrap().push((
                trigger.to_string(),
                pre.expect("an estimate"),
                post.expect("an estimate"),
            ));
        }
        fn on_message_complete(&self, _r: &str, _c: &str) {}
        fn on_proposal_deferred(&self, _p: &Path, _o: Option<&str>, _n: &str) {}
    }

    /// Ten earlier turns of 2,000 characters each (about 5,800 tokens at the
    /// first estimate), then "go".
    fn long_chat(window: Option<usize>) -> Conversation {
        let mut messages = vec![json!({ "role": "system", "content": "sys" })];
        for i in 0..10 {
            messages.push(json!({ "role": "user", "content": format!("q{i} {}", "q".repeat(1_000)) }));
            messages.push(json!({
                "role": "assistant", "content": format!("a{i} {}", "a".repeat(1_000)),
                "reasoning_content": "",
            }));
        }
        messages.push(json!({ "role": "user", "content": "go" }));
        Conversation::new(messages, window)
    }

    async fn run_chat(
        client: &dyn ApiClient,
        observer: &dyn AcpObserver,
        conversation: Conversation,
        max_rounds: u32,
    ) -> LoopOutcome {
        run_agent_loop(
            client,
            &ToolRegistry::new(vec![Box::new(EchoTool)]),
            &ctx(),
            observer,
            "m",
            None,
            conversation,
            &LoopLimits {
                max_rounds,
                ..Default::default()
            },
            &CancellationToken::new(),
        )
        .await
    }

    /// Above 80 % of the window the model sums up what was said, and the
    /// request holds the summary in place of the earlier turns. The user sees
    /// that it happened, not the summary.
    #[tokio::test]
    async fn a_nearly_full_context_is_summarised_before_the_request() {
        let client = recording(vec![say("we agreed on X"), say("answer")]);
        let observer = ShortenObserver::default();
        let outcome = run_chat(&client, &observer, long_chat(Some(7_000)), 40).await;
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert_eq!(outcome.visible, "answer");
        assert_eq!(*observer.text.lock().unwrap(), "answer");
        assert_eq!(*observer.usages.lock().unwrap(), 1, "the summary's usage is not the turn's");
        assert_eq!(outcome.total_cost_usd, 1.0, "its cost is");

        let seen = client.seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].last().unwrap()["content"], SUMMARY_INSTRUCTION);
        assert_eq!(seen[1].len(), 2, "{:#?}", seen[1]);
        assert_eq!(
            seen[1][1]["content"],
            "<conversation_summary>\nwe agreed on X\n</conversation_summary>\n\ngo"
        );

        let compacted = observer.compacted.lock().unwrap();
        assert_eq!(compacted.len(), 1);
        let (trigger, before, after) = &compacted[0];
        assert_eq!(trigger, "auto");
        assert!(after < before, "{before} → {after}");
        assert!(
            observer.statuses.lock().unwrap().contains(&"Context nearly full: shortened it...".to_string())
        );
    }

    /// The hand-off's request is fitted into the window like any other.
    #[tokio::test]
    async fn the_handoff_is_shortened_too() {
        let client = recording(vec![say("summary"), say("handed off")]);
        let outcome =
            run_chat(&client, &NoopObserver, long_chat(Some(7_000)), 0).await;
        assert!(outcome.visible.ends_with("handed off"), "{}", outcome.visible);
        let seen = client.seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[1].len(), 3);
        assert_eq!(seen[1][2]["content"], HANDOFF_INSTRUCTION);
    }

    /// No summary, no harm: the oldest turns go instead. A reply that was cut
    /// off is no summary either.
    #[tokio::test]
    async fn without_a_summary_the_oldest_turns_go() {
        let cut_off = vec![
            ApiEvent::Text("we agr".into()),
            ApiEvent::Truncated,
            ApiEvent::Done(StopReason::EndTurn),
        ];
        for no_summary in [vec![ApiEvent::Done(StopReason::EndTurn)], cut_off] {
            let client = recording(vec![no_summary, say("answer")]);
            let outcome =
                run_chat(&client, &NoopObserver, long_chat(Some(7_000)), 40).await;
            assert_eq!(outcome.visible, "answer");
            let seen = client.seen.lock().unwrap();
            let sent = &seen[1];
            assert!(sent.len() > 2 && sent.len() < 22, "{}", sent.len());
            assert_eq!(sent[0]["content"], "sys");
            assert_eq!(sent[1]["role"], "user");
            assert_eq!(sent.last().unwrap()["content"], "go");
            assert!(!sent[1].to_string().contains("q0 "), "the oldest one went");
        }
    }

    /// The estimate was too low: the server refuses, the conversation is
    /// shortened and sent once more, and the turn succeeds.
    #[tokio::test]
    async fn a_refusal_as_too_long_is_retried_once_with_less() {
        for prompt_tokens in [Some(40_000), None] {
            let client = TooLong {
                refusals: Mutex::new(1),
                prompt_tokens,
                script: recording(vec![say("summary"), say("answer")]),
            };
            let observer = ShortenObserver::default();
            // Far from full by the estimate.
            let outcome = run_chat(&client, &observer, long_chat(Some(30_000)), 40).await;
            assert!(outcome.error.is_none(), "{:?}", outcome.error);
            assert_eq!(outcome.visible, "answer");
            assert_eq!(observer.compacted.lock().unwrap().len(), 1);
            let seen = client.script.seen.lock().unwrap();
            assert_eq!(seen.len(), 3, "refused, summary, retry");
            assert!(seen[2].len() < seen[0].len());
        }
    }

    /// A second refusal ends the turn with what the server said.
    #[tokio::test]
    async fn a_second_refusal_ends_the_turn() {
        let client = TooLong {
            refusals: Mutex::new(u32::MAX),
            prompt_tokens: Some(40_000),
            script: recording(vec![]),
        };
        let outcome = run_chat(&client, &NoopObserver, long_chat(Some(30_000)), 40).await;
        assert_eq!(outcome.error.as_deref(), Some("llama.cpp returned 400: too long"));
        let seen = client.script.seen.lock().unwrap();
        assert_eq!(seen.len(), 3, "refused, no summary either, refused");
    }

    /// The estimate was so low that not even the request for the summary
    /// fits: it is asked for again without the oldest turns.
    #[tokio::test]
    async fn a_summary_that_is_too_long_to_ask_for_is_asked_for_with_less() {
        for prompt_tokens in [Some(9_000), None] {
            let client = TooLong {
                refusals: Mutex::new(1),
                prompt_tokens,
                script: recording(vec![say("we agreed on X"), say("answer")]),
            };
            let outcome = run_chat(&client, &NoopObserver, long_chat(Some(7_000)), 40).await;
            assert_eq!(outcome.visible, "answer");
            let seen = client.script.seen.lock().unwrap();
            assert_eq!(seen.len(), 3, "refused, summary, answer");
            assert!(seen[1].len() < seen[0].len());
            assert_eq!(seen[1][1]["role"], "user", "whole turns went");
            assert_eq!(seen[1].last().unwrap()["content"], SUMMARY_INSTRUCTION);
            assert_eq!(seen[2].len(), 2, "{:#?}", seen[2]);
            assert!(seen[2][1].to_string().contains("we agreed on X"));
        }
    }

    /// With nothing to leave out, or no window to fit it into, the same
    /// request is not sent twice.
    #[tokio::test]
    async fn a_refusal_that_cannot_be_helped_is_not_retried() {
        let only_the_request = Conversation::new(initial_messages(), Some(30_000));
        for conversation in [only_the_request, long_chat(None)] {
            let client = TooLong {
                refusals: Mutex::new(u32::MAX),
                prompt_tokens: Some(40_000),
                script: recording(vec![]),
            };
            let outcome = run_chat(&client, &NoopObserver, conversation, 40).await;
            assert_eq!(outcome.error.as_deref(), Some("llama.cpp returned 400: too long"));
            assert_eq!(client.script.seen.lock().unwrap().len(), 1);
        }
    }

    /// The size the server counts is what the next estimate builds on: the
    /// same chat that seemed small is shortened once a reply has said how
    /// large it was.
    #[tokio::test]
    async fn a_reported_prompt_size_is_learned() {
        let client = recording(vec![
            vec![
                tool_call("echo"),
                ApiEvent::Usage(TokenUsage {
                    input_tokens: 12_000,
                    output_tokens: 1,
                    cost_usd: None,
                    duration_ms: None,
                }),
                ApiEvent::Done(StopReason::ToolUse),
            ],
            say("summary"),
            say("answer"),
        ]);
        let outcome = run_chat(&client, &NoopObserver, long_chat(Some(14_000)), 40).await;
        assert_eq!(outcome.visible, "answer");
        let seen = client.seen.lock().unwrap();
        assert_eq!(seen.len(), 3);
        let last = &seen[2];
        assert_eq!(last.len(), 4, "system, request, and the round that just ran");
        assert_eq!(last[3]["content"], "echoed:{\"x\":1}");
    }

    /// A cancel ends the wait for a loading model at once.
    #[tokio::test]
    async fn a_cancel_ends_the_wait_for_a_loading_model() {
        let client = Loading {
            refusals: Mutex::new(u32::MAX),
        };
        let cancel = CancellationToken::new();
        let limits = short_wait(60_000, 600_000, 40);
        let tools = ToolRegistry::new(vec![]);
        let ctx = ctx();
        let started = std::time::Instant::now();
        let (outcome, ()) = tokio::join!(
            run_agent_loop(
                &client,
                &tools,
                &ctx,
                &NoopObserver,
                "m",
                None,
                initial_messages(),
                &limits,
                &cancel,
            ),
            async {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                cancel.cancel();
            }
        );
        assert!(started.elapsed().as_secs() < 30, "it slept on");
        assert_eq!(outcome.error.as_deref(), Some("turn cancelled"));
    }
}
