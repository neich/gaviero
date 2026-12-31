//! OpenAI-compatible chat-completions client for the in-process tool agent:
//! DeepSeek (`deepseek:`) and a local llama.cpp `llama-server` (`llamacpp:`),
//! which differ only in the request fields and auth [`ApiDialect`] decides.
//!
//! **PR-2 (plan Units 4–5):** real SSE streaming. `delta.content` →
//! [`ApiEvent::Text`], `delta.reasoning_content` → [`ApiEvent::Reasoning`], the
//! final `usage` chunk → [`ApiEvent::Usage`] with cost, and `delta.tool_calls[]`
//! fragments are reassembled by `index` into complete [`ApiEvent::ToolCall`]s.
//! The harness's loop (PR-3) executes those tool calls; this client only
//! produces them.

use std::collections::BTreeMap;
use std::pin::Pin;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use futures::Stream;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use crate::swarm::backend::{StopReason, TokenUsage};
use crate::util::line_buffer::LineBuffer;

use super::config::{ApiClientConfig, ApiDialect, PriceTable};
use super::{ApiClient, ApiEvent, ApiRequest, ToolCall};

/// Chat-completions client (named for its first provider; it serves every
/// [`ApiDialect`]). Holds the resolved config as a `Result` so a
/// key-resolution failure at construction surfaces on the first `complete`
/// call rather than making session construction fallible.
pub struct DeepseekClient {
    cfg: std::result::Result<ApiClientConfig, String>,
    http: reqwest::Client,
}

impl DeepseekClient {
    pub fn new(cfg: Result<ApiClientConfig>) -> Self {
        let label = cfg
            .as_ref()
            .map(|c| c.dialect.label())
            .unwrap_or(ApiDialect::Deepseek.label());
        Self {
            cfg: cfg.map_err(|e| format!("{e:#}")),
            http: crate::egress::client_builder(label)
                .build()
                .unwrap_or_default(),
        }
    }
}

#[async_trait::async_trait]
impl ApiClient for DeepseekClient {
    async fn complete(
        &self,
        request: ApiRequest,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ApiEvent>> + Send>>> {
        let cfg = self.cfg.as_ref().map_err(|e| anyhow!(e.clone()))?;
        let url = format!("{}/chat/completions", cfg.base_url);

        let mut body = json!({
            "model": request.model,
            "messages": request.messages,
            "stream": true,
            // Required for the final SSE chunk to carry token usage.
            "stream_options": { "include_usage": true },
        });
        if !request.tools.is_empty() {
            body["tools"] = Value::Array(request.tools.clone());
        }
        if let Some(mt) = request.max_tokens {
            body["max_tokens"] = json!(mt);
        }
        if let Some(effort) = &request.reasoning_effort {
            // DeepSeek: thinking mode is on for every gaviero turn. The level
            // and the toggle are sent together so neither a model default nor
            // an account default can turn the chain of thought off — see
            // <https://api-docs.deepseek.com/guides/thinking_mode>: on the
            // OpenAI-format endpoint the toggle is a top-level `thinking`
            // object and the level a top-level `reasoning_effort`.
            // llama-server reads the same top-level `reasoning_effort` into the
            // chat template's kwargs and has no `thinking` toggle.
            body["reasoning_effort"] = json!(effort);
            if cfg.dialect.sends_thinking_toggle() {
                body["thinking"] = json!({ "type": "enabled" });
            }
        }
        // Per request, so it applies whatever budget the server runs with;
        // the budget itself stays the server's (`--reasoning-budget`).
        if let Some(message) = cfg.dialect.reasoning_budget_message() {
            body["reasoning_budget_message"] = json!(message);
        }

        let resp = post_with_retry(&self.http, &url, cfg, &body).await?;

        let (tx, rx) = mpsc::channel::<Result<ApiEvent>>(64);
        // Priced at send time: the peak/off-peak rate is fixed by when the
        // request goes out, and the model decides the table.
        let pricing = cfg.price_for(&request.model);
        tokio::spawn(async move {
            let driven = tokio::select! {
                biased;
                // Nobody reads the reply any more. Dropping `resp` closes the
                // connection, so the server can stop generating.
                _ = tx.closed() => return,
                r = drive_sse_stream(resp, &tx, &pricing) => r,
            };
            if let Err(e) = driven {
                let _ = tx.send(Ok(ApiEvent::Error(format!("{e:#}")))).await;
                let _ = tx.send(Ok(ApiEvent::Done(StopReason::Error))).await;
            }
        });

        Ok(Box::pin(ReceiverStream::new(rx)))
    }

    /// `GET /props` on a llama-server (the base URL without its `/v1`).
    /// A server that is still loading (socket activation, 503), has no
    /// `/props`, or answers with something other than JSON yields `None`.
    async fn probe_server(&self) -> Option<crate::swarm::backend::llamacpp::ServerFacts> {
        let cfg = self.cfg.as_ref().ok()?;
        if cfg.dialect != ApiDialect::LlamaCpp {
            return None;
        }
        let url = props_url(&cfg.base_url);
        let mut req = self.http.get(&url).timeout(PROBE_TIMEOUT);
        if !cfg.api_key.expose().is_empty() {
            req = req.bearer_auth(cfg.api_key.expose());
        }
        let resp = match req.send().await {
            Ok(resp) if resp.status().is_success() => resp,
            Ok(resp) => {
                tracing::debug!(target: "tool_agent", %url, status = resp.status().as_u16(), "llama-server /props unavailable");
                return None;
            }
            Err(e) => {
                tracing::debug!(target: "tool_agent", %url, "llama-server /props probe failed: {e}");
                return None;
            }
        };
        match resp.json::<Value>().await {
            Ok(props) => Some(crate::swarm::backend::llamacpp::parse_props(&props)),
            Err(e) => {
                tracing::debug!(target: "tool_agent", %url, "llama-server /props is not JSON: {e}");
                None
            }
        }
    }

    /// `GET /health` on a llama-server: 503 while it loads its model. A
    /// server started on demand may take the connection long before it
    /// answers, so no answer in time counts as loading too. A refused
    /// connection, or a server without `/health`, does not: the request itself
    /// then says what is wrong.
    async fn is_loading(&self) -> bool {
        let Ok(cfg) = self.cfg.as_ref() else {
            return false;
        };
        if cfg.dialect != ApiDialect::LlamaCpp {
            return false;
        }
        let url = root_url(&cfg.base_url, "health");
        let mut req = self.http.get(&url).timeout(PROBE_TIMEOUT);
        if !cfg.api_key.expose().is_empty() {
            req = req.bearer_auth(cfg.api_key.expose());
        }
        match req.send().await {
            Ok(resp) => resp.status().as_u16() == 503,
            Err(e) => e.is_timeout(),
        }
    }
}

impl DeepseekClient {
    /// The model ids of `GET /v1/models`: what the server has in memory first,
    /// else in its own order. Only a server that switches between models
    /// (router mode) says which one that is; any other has its one model
    /// loaded. [`ApiFailure::Loading`] while a server started on demand does
    /// not answer yet, as in [`ApiClient::is_loading`].
    pub(crate) async fn list_models(&self) -> Result<Vec<String>> {
        let cfg = self.cfg.as_ref().map_err(|e| anyhow!(e.clone()))?;
        let url = format!("{}/models", cfg.base_url);
        let mut req = self.http.get(&url).timeout(PROBE_TIMEOUT);
        if !cfg.api_key.expose().is_empty() {
            req = req.bearer_auth(cfg.api_key.expose());
        }
        let answer = async {
            let resp = req.send().await?;
            Ok::<_, reqwest::Error>((resp.status(), resp.text().await?))
        };
        let (status, body) = match answer.await {
            Ok(answer) => answer,
            Err(e) if e.is_timeout() => return Err(anyhow::Error::new(ApiFailure::Loading)),
            Err(e) => return Err(anyhow!("{url} cannot be reached ({e})")),
        };
        if status.as_u16() == 503 {
            return Err(anyhow::Error::new(ApiFailure::Loading));
        }
        anyhow::ensure!(status.is_success(), "{url} answered HTTP {status}");
        let body: Value =
            serde_json::from_str(&body).map_err(|_| anyhow!("{url} did not answer with JSON"))?;
        let models = body.get("data").and_then(|data| data.as_array());
        let mut models: Vec<&Value> = models.into_iter().flatten().collect();
        models.sort_by_key(|model| {
            model.pointer("/status/value").is_some_and(|status| status != "loaded")
        });
        let ids = models.into_iter().filter_map(|model| model.get("id")?.as_str());
        Ok(ids.map(str::to_string).collect())
    }
}

/// Failures of a request that the loop can do something about. Every other
/// one ends the turn with the server's own text.
#[derive(Debug)]
pub(crate) enum ApiFailure {
    /// The server is still loading its model.
    Loading,
    /// The request does not fit into the model's context window.
    ContextExceeded {
        /// How many tokens the server counted, when it says so.
        prompt_tokens: Option<usize>,
        /// What the user is told when shortening does not help.
        detail: String,
    },
}

impl std::fmt::Display for ApiFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Loading => f.write_str("the server is still loading its model"),
            Self::ContextExceeded { detail, .. } => f.write_str(detail),
        }
    }
}

impl std::error::Error for ApiFailure {}

impl ApiFailure {
    /// The failure a refused request stands for, `None` for all the others.
    fn from_refusal(dialect: ApiDialect, status: u16, body: &str, detail: &str) -> Option<Self> {
        match status {
            503 if dialect == ApiDialect::LlamaCpp
                && (body.contains("\"unavailable_error\"") || body.contains("Loading model")) =>
            {
                Some(Self::Loading)
            }
            400 if body.contains("exceed_context_size_error")
                || body.contains("maximum context length") =>
            {
                let prompt_tokens = serde_json::from_str::<Value>(body)
                    .ok()
                    .and_then(|v| v.pointer("/error/n_prompt_tokens")?.as_u64())
                    .map(|n| n as usize);
                Some(Self::ContextExceeded {
                    prompt_tokens,
                    detail: detail.to_string(),
                })
            }
            _ => None,
        }
    }
}

/// How long the client waits for `/props`, `/health` and `/v1/models`.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

fn props_url(base_url: &str) -> String {
    root_url(base_url, "props")
}

/// `/props` and `/health` live at the server root, beside the
/// OpenAI-compatible `/v1`.
fn root_url(base_url: &str, endpoint: &str) -> String {
    let base = base_url.trim_end_matches('/');
    let root = base.strip_suffix("/v1").unwrap_or(base);
    format!("{root}/{endpoint}")
}

const MAX_API_RETRIES: u32 = 4;

/// POST with exponential backoff + jitter on 429 / 5xx (Unit 15). A failure
/// the loop handles itself comes back at once as an [`ApiFailure`].
async fn post_with_retry(
    http: &reqwest::Client,
    url: &str,
    cfg: &ApiClientConfig,
    body: &serde_json::Value,
) -> Result<reqwest::Response> {
    let server = cfg.dialect.display_name();
    let mut attempt = 0u32;
    loop {
        let mut req = http.post(url).json(body);
        // An empty key means "send none" (a llama-server without --api-key).
        if !cfg.api_key.expose().is_empty() {
            req = req.bearer_auth(cfg.api_key.expose());
        }
        let resp = req.send().await.with_context(|| match cfg.dialect {
            ApiDialect::Deepseek => "sending request to DeepSeek /chat/completions".to_string(),
            ApiDialect::LlamaCpp => format!(
                "sending request to llama.cpp at {url} — is llama-server running? \
                 (set providers.llamacpp.baseUrl if it listens elsewhere)"
            ),
        })?;

        if resp.status().is_success() {
            return Ok(resp);
        }

        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        let detail = format!("{server} returned {status}: {text}");
        if let Some(failure) =
            ApiFailure::from_refusal(cfg.dialect, status.as_u16(), &text, &detail)
        {
            return Err(anyhow::Error::new(failure));
        }
        if !is_retryable_status(status.as_u16()) || attempt >= MAX_API_RETRIES {
            anyhow::bail!(detail);
        }

        let delay = retry_delay(attempt);
        tracing::warn!(
            target: "tool_agent",
            server,
            status = status.as_u16(),
            attempt,
            delay_ms = delay.as_millis(),
            "chat-completions request retrying after transient error"
        );
        tokio::time::sleep(delay).await;
        attempt += 1;
    }
}

fn is_retryable_status(code: u16) -> bool {
    code == 429 || (500..600).contains(&code)
}

fn retry_delay(attempt: u32) -> Duration {
    let base_ms = 500u64.saturating_mul(1u64 << attempt.min(6));
    let jitter = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64 % 250)
        .unwrap_or(0);
    Duration::from_millis(base_ms.saturating_add(jitter))
}

/// Reassembles `tool_calls[]` fragments streamed across SSE deltas. The API
/// sends `id` + `function.name` once and the `function.arguments` JSON string
/// in pieces, keyed by a stable `index`.
#[derive(Default)]
struct ToolCallAccumulator {
    calls: BTreeMap<u64, PartialToolCall>,
}

#[derive(Default)]
struct PartialToolCall {
    id: String,
    name: String,
    args: String,
}

impl ToolCallAccumulator {
    fn ingest(&mut self, fragments: &[Value]) {
        for frag in fragments {
            let idx = frag.get("index").and_then(|i| i.as_u64()).unwrap_or(0);
            let entry = self.calls.entry(idx).or_default();
            if let Some(id) = frag.get("id").and_then(|x| x.as_str())
                && !id.is_empty()
            {
                entry.id = id.to_string();
            }
            if let Some(func) = frag.get("function") {
                if let Some(name) = func.get("name").and_then(|x| x.as_str())
                    && !name.is_empty()
                {
                    entry.name = name.to_string();
                }
                if let Some(args) = func.get("arguments").and_then(|x| x.as_str()) {
                    entry.args.push_str(args);
                }
            }
        }
    }

    /// Drain the accumulated calls, parsing each arguments string into JSON via
    /// [`parse_tool_arguments`]. Empty arguments parse to `{}`; a genuine parse
    /// failure yields an [`ApiEvent::BadToolCall`] with the raw text, which the
    /// loop answers with an error the model can act on. Draining leaves the
    /// accumulator empty so a second flush is a harmless no-op.
    fn drain(&mut self) -> Vec<ApiEvent> {
        std::mem::take(&mut self.calls)
            .into_values()
            .map(|p| match parse_tool_arguments(&p.name, &p.args) {
                Ok(args) => ApiEvent::ToolCall(ToolCall {
                    id: p.id,
                    name: p.name,
                    args,
                }),
                Err(error) => ApiEvent::BadToolCall {
                    id: p.id,
                    name: p.name,
                    raw_args: p.args,
                    error,
                },
            })
            .collect()
    }
}

/// Parse a tool call's `arguments` string into JSON, tolerating the sloppy
/// serialization OpenAI-compatible models routinely emit.
///
/// `serde_json` is strict about RFC 8259: a raw control character (0x00–0x1F)
/// inside a string literal is a hard error. But models emit multi-line tool
/// arguments — most often `MultiEdit` with literal newlines (and tab-indented
/// Rust) in `old_string`/`new_string` — with the control characters *unescaped*,
/// which failed the entire turn with "malformed arguments JSON". On a strict
/// parse failure we retry once with in-string control characters escaped in
/// place; the decoded string is byte-identical to what the model meant.
///
/// Returns `Err(message)` only when the arguments are unparseable even after
/// that repair, so real model mistakes still reach the model, as the result of
/// an [`ApiEvent::BadToolCall`].
fn parse_tool_arguments(name: &str, raw: &str) -> std::result::Result<Value, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Value::Object(Default::default()));
    }
    let strict_err = match serde_json::from_str(trimmed) {
        Ok(value) => return Ok(value),
        Err(e) => e,
    };
    let repaired = escape_control_chars_in_strings(trimmed);
    if repaired != trimmed
        && let Ok(value) = serde_json::from_str(&repaired)
    {
        return Ok(value);
    }
    Err(format!(
        "tool '{name}' has malformed arguments JSON: {strict_err}"
    ))
}

/// Escape raw control characters that sit *inside* JSON string literals.
///
/// Text outside a string is copied verbatim (there a newline or tab is legal
/// JSON whitespace, and anything else is a different failure that escaping
/// cannot fix). Already-escaped sequences such as `\n` or `\"` are preserved,
/// so a correctly serialized payload is returned unchanged.
fn escape_control_chars_in_strings(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 16);
    let mut in_string = false;
    let mut escaped = false;
    for ch in raw.chars() {
        if !in_string {
            if ch == '"' {
                in_string = true;
            }
            out.push(ch);
            continue;
        }
        if escaped {
            escaped = false;
            out.push(ch);
            continue;
        }
        match ch {
            '\\' => {
                escaped = true;
                out.push(ch);
            }
            '"' => {
                in_string = false;
                out.push(ch);
            }
            c if (c as u32) < 0x20 => match c {
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                '\u{08}' => out.push_str("\\b"),
                '\u{0c}' => out.push_str("\\f"),
                other => out.push_str(&format!("\\u{:04x}", other as u32)),
            },
            c => out.push(c),
        }
    }
    out
}

async fn flush_tool_calls(acc: &mut ToolCallAccumulator, tx: &mpsc::Sender<Result<ApiEvent>>) {
    for event in acc.drain() {
        let _ = tx.send(Ok(event)).await;
    }
}

fn usage_from(usage: &Value, pricing: &PriceTable) -> TokenUsage {
    let g = |k: &str| usage.get(k).and_then(|t| t.as_u64()).unwrap_or(0);
    let prompt = g("prompt_tokens");
    let completion = g("completion_tokens");
    let cache_hit = g("prompt_cache_hit_tokens");
    let cache_miss = usage
        .get("prompt_cache_miss_tokens")
        .and_then(|t| t.as_u64())
        .unwrap_or_else(|| prompt.saturating_sub(cache_hit));
    TokenUsage {
        input_tokens: prompt,
        output_tokens: completion,
        cost_usd: Some(pricing.cost_usd(cache_hit, cache_miss, completion)),
        duration_ms: None,
    }
}

fn map_finish_reason(reason: &str) -> StopReason {
    match reason {
        "tool_calls" => StopReason::ToolUse,
        _ => StopReason::EndTurn,
    }
}

/// Drive the SSE body: split into `data:` events, decode deltas, emit normalized
/// [`ApiEvent`]s. Tool-call fragments are buffered and flushed when the choice's
/// `finish_reason` arrives (or at stream end).
async fn drive_sse_stream(
    mut resp: reqwest::Response,
    tx: &mpsc::Sender<Result<ApiEvent>>,
    pricing: &PriceTable,
) -> Result<()> {
    let mut lines = LineBuffer::default();
    let mut acc = ToolCallAccumulator::default();
    let mut finish = StopReason::EndTurn;

    while let Some(chunk) = resp.chunk().await? {
        lines.push(&chunk);

        while let Some(line) = lines.next_line() {
            let Some(data) = line.strip_prefix("data:") else {
                continue; // blank lines, comments, event: fields
            };
            let data = data.trim();
            if data == "[DONE]" {
                flush_tool_calls(&mut acc, tx).await;
                let _ = tx.send(Ok(ApiEvent::Done(finish))).await;
                return Ok(());
            }

            let value: Value = match serde_json::from_str(data) {
                Ok(v) => v,
                Err(e) => {
                    let _ = tx
                        .send(Ok(ApiEvent::Error(format!("SSE JSON parse error: {e}"))))
                        .await;
                    continue;
                }
            };

            // Final chunk (with include_usage) carries usage and empty choices.
            if let Some(usage) = value.get("usage").filter(|u| !u.is_null()) {
                let _ = tx
                    .send(Ok(ApiEvent::Usage(usage_from(usage, pricing))))
                    .await;
            }

            let Some(choice) = value.pointer("/choices/0") else {
                continue;
            };
            if let Some(delta) = choice.get("delta") {
                if let Some(content) = delta.get("content").and_then(|c| c.as_str())
                    && !content.is_empty()
                {
                    let _ = tx.send(Ok(ApiEvent::Text(content.to_string()))).await;
                }
                if let Some(reasoning) = delta.get("reasoning_content").and_then(|r| r.as_str())
                    && !reasoning.is_empty()
                {
                    let _ = tx
                        .send(Ok(ApiEvent::Reasoning(reasoning.to_string())))
                        .await;
                }
                if let Some(fragments) = delta.get("tool_calls").and_then(|t| t.as_array()) {
                    acc.ingest(fragments);
                }
            }
            if let Some(reason) = choice.get("finish_reason").and_then(|f| f.as_str()) {
                finish = map_finish_reason(reason);
                // Tool-call fragments are complete once finish_reason lands.
                flush_tool_calls(&mut acc, tx).await;
                if reason == "length" {
                    let _ = tx.send(Ok(ApiEvent::Truncated)).await;
                }
            }
        }
    }

    // Stream ended without an explicit `[DONE]` line.
    flush_tool_calls(&mut acc, tx).await;
    let _ = tx.send(Ok(ApiEvent::Done(finish))).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::config::{ApiClientConfig, ApiKey, PriceTable};
    use super::super::{ApiEvent, ApiRequest, ToolCall};
    use super::*;
    use futures::StreamExt;
    use wiremock::matchers::{body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn cfg(base: &str) -> ApiClientConfig {
        ApiClientConfig {
            base_url: base.trim_end_matches('/').to_string(),
            api_key: ApiKey::new("test-key"),
            // A fixed override keeps the expected cost independent of the
            // wall clock (peak vs off-peak).
            pricing: Some(PriceTable {
                cache_hit_in: 0.07,
                cache_miss_in: 0.56,
                out: 1.68,
            }),
            dialect: ApiDialect::Deepseek,
        }
    }

    /// A llama-server started without `--api-key`, as `resolve_llamacpp`
    /// builds it when no key is configured.
    fn llamacpp_cfg(base: &str) -> ApiClientConfig {
        ApiClientConfig {
            base_url: base.trim_end_matches('/').to_string(),
            api_key: ApiKey::new(""),
            pricing: None,
            dialect: ApiDialect::LlamaCpp,
        }
    }

    /// The llama.cpp dialect sends the level llama-server's template reads,
    /// never DeepSeek's `thinking` toggle, and no `Authorization` header when
    /// no key is configured.
    #[tokio::test]
    async fn llamacpp_sends_effort_without_thinking_toggle_or_auth() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(body_partial_json(json!({
                "reasoning_effort": "medium",
                "stream_options": { "include_usage": true }
            })))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string("data: [DONE]\n\n"),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = DeepseekClient::new(Ok(llamacpp_cfg(&server.uri())));
        let request = ApiRequest {
            model: "qwen3.8-27b".into(),
            messages: vec![json!({ "role": "user", "content": "hi" })],
            tools: vec![],
            max_tokens: None,
            reasoning_effort: Some("medium".into()),
        };
        let mut stream = client.complete(request).await.unwrap();
        while stream.next().await.is_some() {}

        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 1);
        let body: Value = serde_json::from_slice(&received[0].body).unwrap();
        assert!(body.get("thinking").is_none(), "no DeepSeek toggle: {body}");
        assert_eq!(
            body["reasoning_budget_message"],
            crate::swarm::backend::llamacpp::LLAMACPP_REASONING_BUDGET_MESSAGE,
            "the budget message rides every llama.cpp request: {body}"
        );
        assert!(
            body.get("reasoning_budget_tokens").is_none(),
            "the budget itself stays the server's: {body}"
        );
        assert!(
            !received[0].headers.contains_key("authorization"),
            "no key configured, so no Authorization header"
        );
    }

    /// DeepSeek has no thinking-budget fields.
    #[tokio::test]
    async fn deepseek_sends_no_budget_message() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string("data: [DONE]\n\n"),
            )
            .mount(&server)
            .await;
        let client = DeepseekClient::new(Ok(cfg(&server.uri())));
        let request = ApiRequest {
            model: "deepseek-v4-pro".into(),
            messages: vec![json!({ "role": "user", "content": "hi" })],
            tools: vec![],
            max_tokens: None,
            reasoning_effort: Some("high".into()),
        };
        let mut stream = client.complete(request).await.unwrap();
        while stream.next().await.is_some() {}
        let received = server.received_requests().await.unwrap();
        let body: Value = serde_json::from_slice(&received[0].body).unwrap();
        assert!(body.get("reasoning_budget_message").is_none(), "{body}");
    }

    /// `/props` sits at the server root beside `/v1`; the probe reads the
    /// template's effort levels and the slot context size from it.
    #[tokio::test]
    async fn llamacpp_probe_reads_props_beside_v1() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/props"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "default_generation_settings": { "n_ctx": 131072 },
                "chat_template_caps": {
                    "supports_reasoning_effort": true,
                    "reasoning_effort_levels": ["low", "high", "xhigh"],
                    "reasoning_effort_rejected": ["minimal", "medium", "max"]
                }
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = DeepseekClient::new(Ok(llamacpp_cfg(&format!("{}/v1/", server.uri()))));
        let facts = client.probe_server().await.expect("props parsed");
        assert_eq!(
            facts.effort_levels,
            Some(vec!["low".to_string(), "high".to_string(), "xhigh".to_string()])
        );
        assert_eq!(facts.context_window, Some(131_072));
    }

    /// A server still loading its model (socket activation answers 503), a
    /// body that is not JSON, or no server at all: the caller keeps its
    /// defaults. DeepSeek is never probed.
    #[tokio::test]
    async fn llamacpp_probe_failures_yield_none() {
        let loading = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/props"))
            .respond_with(ResponseTemplate::new(503).set_body_string("Loading model"))
            .mount(&loading)
            .await;
        let client = DeepseekClient::new(Ok(llamacpp_cfg(&format!("{}/v1", loading.uri()))));
        assert_eq!(client.probe_server().await, None);

        let garbled = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/props"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<html>"))
            .mount(&garbled)
            .await;
        let client = DeepseekClient::new(Ok(llamacpp_cfg(&format!("{}/v1", garbled.uri()))));
        assert_eq!(client.probe_server().await, None);

        let client = DeepseekClient::new(Ok(llamacpp_cfg("http://127.0.0.1:9/v1")));
        assert_eq!(client.probe_server().await, None);

        let deepseek = MockServer::start().await;
        let client = DeepseekClient::new(Ok(cfg(&deepseek.uri())));
        assert_eq!(client.probe_server().await, None);
        assert!(deepseek.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn props_url_strips_v1() {
        assert_eq!(props_url("http://127.0.0.1:8090/v1"), "http://127.0.0.1:8090/props");
        assert_eq!(props_url("http://127.0.0.1:8090/v1/"), "http://127.0.0.1:8090/props");
        assert_eq!(props_url("http://gpu-box:9000"), "http://gpu-box:9000/props");
    }

    /// A reply cut off at a token limit is reported, so the loop does not
    /// take it for a finished answer.
    #[tokio::test]
    async fn length_finish_yields_truncated_before_done() {
        let body = [
            r#"data: {"choices":[{"finish_reason":null,"index":0,"delta":{"reasoning_content":"thinking..."}}]}"#,
            r#"data: {"choices":[{"finish_reason":"length","index":0,"delta":{}}]}"#,
            "data: [DONE]",
            "",
        ]
        .join("\n\n");
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(body),
            )
            .mount(&server)
            .await;
        let client = DeepseekClient::new(Ok(llamacpp_cfg(&server.uri())));
        let request = ApiRequest {
            model: "qwen4-35b-a3b".into(),
            messages: vec![json!({ "role": "user", "content": "hi" })],
            tools: vec![],
            max_tokens: None,
            reasoning_effort: None,
        };
        let events: Vec<ApiEvent> = client
            .complete(request)
            .await
            .unwrap()
            .map(|e| e.unwrap())
            .collect()
            .await;
        let truncated = events
            .iter()
            .position(|e| matches!(e, ApiEvent::Truncated))
            .expect("Truncated emitted");
        let done = events
            .iter()
            .position(|e| matches!(e, ApiEvent::Done(_)))
            .expect("Done emitted");
        assert!(truncated < done, "{events:?}");
    }

    /// llama-server's stream, as captured from v1.1.0 (Qwen3.8 template):
    /// reasoning deltas, a tool call whose id has no `call_` prefix and whose
    /// arguments arrive in fragments, the finish chunk, then a usage chunk
    /// reporting cache hits as `prompt_tokens_details.cached_tokens`.
    #[tokio::test]
    async fn llamacpp_stream_yields_reasoning_tool_call_and_free_usage() {
        let body = [
            r#"data: {"choices":[{"finish_reason":null,"index":0,"delta":{"role":"assistant","content":null}}],"object":"chat.completion.chunk"}"#,
            r#"data: {"choices":[{"finish_reason":null,"index":0,"delta":{"reasoning_content":"Read it."}}],"object":"chat.completion.chunk"}"#,
            r#"data: {"choices":[{"finish_reason":null,"index":0,"delta":{"tool_calls":[{"index":0,"id":"OoEgmK2l95YvtvjQ0unUaYeyxbmMaKBT","type":"function","function":{"name":"Read","arguments":"{"}}]}}],"object":"chat.completion.chunk"}"#,
            r#"data: {"choices":[{"finish_reason":null,"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"file_path\":\"calc.py\"}"}}]}}],"object":"chat.completion.chunk"}"#,
            r#"data: {"choices":[{"finish_reason":"tool_calls","index":0,"delta":{}}],"object":"chat.completion.chunk"}"#,
            r#"data: {"choices":[],"usage":{"completion_tokens":62,"prompt_tokens":317,"total_tokens":379,"prompt_tokens_details":{"cached_tokens":300}},"timings":{"cache_n":300}}"#,
            "data: [DONE]",
            "",
        ]
        .join("\n\n");

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(body),
            )
            .mount(&server)
            .await;
        let client = DeepseekClient::new(Ok(llamacpp_cfg(&server.uri())));
        let request = ApiRequest {
            model: "qwen3.8-27b".into(),
            messages: vec![json!({ "role": "user", "content": "hi" })],
            tools: vec![],
            max_tokens: None,
            reasoning_effort: None,
        };
        let mut stream = client.complete(request).await.unwrap();
        let mut events = Vec::new();
        while let Some(e) = stream.next().await {
            events.push(e.unwrap());
        }

        assert!(matches!(&events[0], ApiEvent::Reasoning(r) if r == "Read it."));
        match &events[1] {
            ApiEvent::ToolCall(ToolCall { id, name, args }) => {
                assert_eq!(id, "OoEgmK2l95YvtvjQ0unUaYeyxbmMaKBT");
                assert_eq!(name, "Read");
                assert_eq!(args, &json!({ "file_path": "calc.py" }));
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }
        match &events[2] {
            ApiEvent::Usage(u) => {
                assert_eq!((u.input_tokens, u.output_tokens), (317, 62));
                assert_eq!(u.cost_usd, Some(0.0), "local inference is free");
            }
            other => panic!("expected Usage, got {other:?}"),
        }
        assert!(matches!(events[3], ApiEvent::Done(StopReason::ToolUse)));
    }

    /// Nothing listening: the error must say which server and how to point
    /// gaviero at it, not "DeepSeek".
    #[tokio::test]
    async fn llamacpp_connection_error_names_the_server() {
        // Bind and drop a listener so the port is (almost certainly) closed.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let client = DeepseekClient::new(Ok(llamacpp_cfg(&format!("http://127.0.0.1:{port}/v1"))));
        let request = ApiRequest {
            model: "x".into(),
            messages: vec![json!({ "role": "user", "content": "hi" })],
            tools: vec![],
            max_tokens: None,
            reasoning_effort: None,
        };
        let err = match client.complete(request).await {
            Ok(_) => panic!("nothing listens there"),
            Err(e) => format!("{e:#}"),
        };
        assert!(err.contains("llama-server running"), "{err}");
        assert!(err.contains("providers.llamacpp.baseUrl"), "{err}");
        assert!(!err.contains("DeepSeek"), "{err}");
    }

    async fn run_sse(server_body: String) -> Vec<ApiEvent> {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(server_body),
            )
            .mount(&server)
            .await;

        let client = DeepseekClient::new(Ok(cfg(&server.uri())));
        let request = ApiRequest {
            model: "deepseek-v4-pro".into(),
            messages: vec![json!({ "role": "user", "content": "hi" })],
            tools: vec![],
            max_tokens: None,
            reasoning_effort: Some("high".into()),
        };
        let mut stream = client.complete(request).await.unwrap();
        let mut events = Vec::new();
        while let Some(e) = stream.next().await {
            events.push(e.unwrap());
        }
        events
    }

    #[tokio::test]
    async fn streams_content_deltas_then_usage_and_done() {
        let body = [
            r#"data: {"choices":[{"index":0,"delta":{"role":"assistant","content":"Hello"},"finish_reason":null}]}"#,
            "",
            r#"data: {"choices":[{"index":0,"delta":{"content":" world"},"finish_reason":null}]}"#,
            "",
            r#"data: {"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
            "",
            r#"data: {"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":2,"prompt_cache_hit_tokens":80,"prompt_cache_miss_tokens":20}}"#,
            "",
            "data: [DONE]",
            "",
        ]
        .join("\n");

        let events = run_sse(body).await;
        assert!(matches!(&events[0], ApiEvent::Text(t) if t == "Hello"));
        assert!(matches!(&events[1], ApiEvent::Text(t) if t == " world"));
        match &events[2] {
            ApiEvent::Usage(u) => {
                assert_eq!(u.input_tokens, 100);
                assert_eq!(u.output_tokens, 2);
                let expected = (80.0 * 0.07 + 20.0 * 0.56 + 2.0 * 1.68) / 1_000_000.0;
                assert!((u.cost_usd.unwrap() - expected).abs() < 1e-12);
            }
            other => panic!("expected Usage, got {other:?}"),
        }
        assert!(matches!(events[3], ApiEvent::Done(StopReason::EndTurn)));
    }

    #[tokio::test]
    async fn sends_reasoning_effort_and_enables_thinking() {
        // The request body must carry both DeepSeek's OpenAI-format toggle and
        // the resolved level; a body that omits either fails the matcher and
        // wiremock answers 404, which surfaces as a `complete` error.
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(body_partial_json(json!({
                "reasoning_effort": "max",
                "thinking": { "type": "enabled" }
            })))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string("data: [DONE]\n\n"),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = DeepseekClient::new(Ok(cfg(&server.uri())));
        let request = ApiRequest {
            model: "deepseek-v4-pro".into(),
            messages: vec![json!({ "role": "user", "content": "hi" })],
            tools: vec![],
            max_tokens: None,
            reasoning_effort: Some("max".into()),
        };
        let mut stream = client.complete(request).await.unwrap();
        while stream.next().await.is_some() {}
    }

    #[tokio::test]
    async fn omits_thinking_when_no_effort_is_requested() {
        // `None` means the provider default is left alone; the toggle must not
        // be asserted for a caller that asked for no reasoning control.
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string("data: [DONE]\n\n"),
            )
            .mount(&server)
            .await;

        let client = DeepseekClient::new(Ok(cfg(&server.uri())));
        let request = ApiRequest {
            model: "deepseek-v4-pro".into(),
            messages: vec![json!({ "role": "user", "content": "hi" })],
            tools: vec![],
            max_tokens: None,
            reasoning_effort: None,
        };
        let mut stream = client.complete(request).await.unwrap();
        while stream.next().await.is_some() {}

        let requests = server.received_requests().await.unwrap();
        let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert!(body.get("reasoning_effort").is_none(), "{body}");
        assert!(body.get("thinking").is_none(), "{body}");
    }

    #[tokio::test]
    async fn streams_reasoning_before_content() {
        let body = [
            r#"data: {"choices":[{"index":0,"delta":{"reasoning_content":"Let me think"},"finish_reason":null}]}"#,
            "",
            r#"data: {"choices":[{"index":0,"delta":{"content":"Answer"},"finish_reason":null}]}"#,
            "",
            r#"data: {"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
            "",
            "data: [DONE]",
        ]
        .join("\n");

        let events = run_sse(body).await;
        assert!(matches!(&events[0], ApiEvent::Reasoning(t) if t == "Let me think"));
        assert!(matches!(&events[1], ApiEvent::Text(t) if t == "Answer"));
        assert!(matches!(events[2], ApiEvent::Done(StopReason::EndTurn)));
    }

    #[tokio::test]
    async fn assembles_tool_call_across_fragments() {
        // `function.arguments` arrives split across two deltas and must be
        // concatenated by `index` before JSON-parsing.
        let body = [
            r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"Read","arguments":"{\"file_path\":"}}]},"finish_reason":null}]}"#,
            "",
            r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"src/x.rs\"}"}}]},"finish_reason":null}]}"#,
            "",
            r#"data: {"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            "",
            "data: [DONE]",
        ]
        .join("\n");

        let events = run_sse(body).await;
        let calls: Vec<&ToolCall> = events
            .iter()
            .filter_map(|e| match e {
                ApiEvent::ToolCall(c) => Some(c),
                _ => None,
            })
            .collect();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(calls[0].name, "Read");
        assert_eq!(calls[0].args["file_path"], "src/x.rs");
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ApiEvent::Done(StopReason::ToolUse)))
        );
    }

    #[tokio::test]
    async fn tolerates_raw_newlines_in_multiedit_arguments() {
        // Sloppy serialization seen in the wild: `arguments` carries *literal*
        // newlines inside `new_string` (raw 0x0A, not the escaped `\\n`),
        // which strict `serde_json` rejects. Before the repair fallback this
        // killed the whole turn with "tool 'MultiEdit' has malformed arguments
        // JSON: control character (\u0000-\u001F) found while parsing a string".
        let body = [
            r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_me","type":"function","function":{"name":"MultiEdit","arguments":"{\"file_path\":\"src/x.rs\",\"edits\":[{\"old_string\":\"a\",\"new_string\":\"line1\nline2\"}]}"}}]},"finish_reason":null}]}"#,
            "",
            r#"data: {"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            "",
            "data: [DONE]",
        ]
        .join("\n");

        let events = run_sse(body).await;
        assert!(
            !events.iter().any(|e| matches!(e, ApiEvent::Error(_))),
            "raw newlines in arguments must be repaired, got {events:?}"
        );
        let call = events
            .iter()
            .find_map(|e| match e {
                ApiEvent::ToolCall(c) => Some(c),
                _ => None,
            })
            .expect("expected a repaired MultiEdit tool call");
        assert_eq!(call.id, "call_me");
        assert_eq!(call.name, "MultiEdit");
        assert_eq!(call.args["file_path"], "src/x.rs");
        // The decoded string is exactly what the model meant: one real newline.
        assert_eq!(call.args["edits"][0]["new_string"], "line1\nline2");
    }

    #[tokio::test]
    async fn malformed_tool_arguments_are_reported_as_a_bad_call() {
        let body = [
            r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c","type":"function","function":{"name":"Read","arguments":"{not json"}}]},"finish_reason":null}]}"#,
            "",
            r#"data: {"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            "",
            "data: [DONE]",
        ]
        .join("\n");

        let events = run_sse(body).await;
        assert!(
            events.iter().any(|e| matches!(
                e,
                ApiEvent::BadToolCall { id, name, raw_args, error }
                    if id == "c"
                        && name == "Read"
                        && raw_args == "{not json"
                        && error.contains("malformed arguments")
            )),
            "expected a bad tool call, got {events:?}"
        );
        assert!(
            !events.iter().any(|e| matches!(e, ApiEvent::Error(_))),
            "a bad call must not fail the turn: {events:?}"
        );
    }

    #[test]
    fn empty_arguments_parse_to_empty_object() {
        assert_eq!(parse_tool_arguments("Read", "").unwrap(), json!({}));
        assert_eq!(parse_tool_arguments("Read", "  \n").unwrap(), json!({}));
    }

    #[test]
    fn unrepairable_arguments_still_error() {
        let err = parse_tool_arguments("Read", "{not json").unwrap_err();
        assert!(err.contains("malformed arguments"), "{err}");
        // A raw newline cannot rescue text that is not a JSON document.
        assert!(parse_tool_arguments("Read", "{no\tjson\n").is_err());
    }

    #[test]
    fn clean_arguments_pass_through_untouched() {
        let raw = r#"{"file_path":"src/x.rs","edits":[{"old_string":"a\nb","new_string":"c"}]}"#;
        assert_eq!(escape_control_chars_in_strings(raw), raw);
        assert_eq!(
            parse_tool_arguments("MultiEdit", raw).unwrap()["edits"][0]["old_string"],
            "a\nb"
        );
    }

    #[test]
    fn escapes_control_chars_inside_strings_only() {
        // Raw tab/newline inside a string get escaped; JSON whitespace *outside*
        // strings is left alone; a pre-escaped `\\n` is not double-escaped.
        let raw = "{\"a\": \"x\ty\",\n \"b\": \"p\nq\", \"c\": \"keep\\nthis\"}";
        let repaired = escape_control_chars_in_strings(raw);
        assert!(repaired.contains("\\t") && repaired.contains("\\n"));
        let value: Value = serde_json::from_str(&repaired).expect("repaired parses");
        assert_eq!(value["a"], "x\ty");
        assert_eq!(value["b"], "p\nq");
        assert_eq!(value["c"], "keep\nthis");
    }

    #[tokio::test]
    async fn http_error_surfaces() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(401).set_body_string("unauthorized"))
            .mount(&server)
            .await;

        let client = DeepseekClient::new(Ok(cfg(&server.uri())));
        let request = ApiRequest {
            model: "x".into(),
            messages: vec![],
            tools: vec![],
            max_tokens: None,
            reasoning_effort: None,
        };
        let result = client.complete(request).await;
        assert!(result.is_err());
        assert!(result.err().unwrap().to_string().contains("401"));
    }

    #[tokio::test]
    async fn retries_429_then_streams() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(429).set_body_string("rate limited"))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        let ok_body = [
            r#"data: {"choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":null}]}"#,
            "",
            r#"data: {"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
            "",
            "data: [DONE]",
            "",
        ]
        .join("\n");
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(ok_body),
            )
            .mount(&server)
            .await;

        let client = DeepseekClient::new(Ok(cfg(&server.uri())));
        let request = ApiRequest {
            model: "x".into(),
            messages: vec![json!({ "role": "user", "content": "hi" })],
            tools: vec![],
            max_tokens: None,
            reasoning_effort: Some("low".into()),
        };
        let mut stream = client.complete(request).await.unwrap();
        let mut saw_text = false;
        while let Some(e) = stream.next().await {
            if matches!(e.unwrap(), ApiEvent::Text(_)) {
                saw_text = true;
            }
        }
        assert!(saw_text);
    }

    /// The error of one request to a server that always answers `status` with
    /// `body`, and how many requests it got.
    async fn refusal(cfg_for: fn(&str) -> ApiClientConfig, status: u16, body: &str) -> (anyhow::Error, usize) {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(status).set_body_string(body))
            .mount(&server)
            .await;
        let client = DeepseekClient::new(Ok(cfg_for(&server.uri())));
        let request = ApiRequest {
            model: "x".into(),
            messages: vec![json!({ "role": "user", "content": "hi" })],
            tools: vec![],
            max_tokens: None,
            reasoning_effort: None,
        };
        let failure = match client.complete(request).await {
            Ok(_) => panic!("the server refuses every request"),
            Err(e) => e,
        };
        (failure, server.received_requests().await.unwrap().len())
    }

    /// A model that is loading is not retried four times and given up on: the
    /// loop is told and waits as long as it takes.
    #[tokio::test]
    async fn a_loading_model_is_reported_at_once() {
        for body in [
            r#"{"error":{"code":503,"message":"Loading model","type":"unavailable_error"}}"#,
            r#"{"error":{"code":503,"type":"unavailable_error"}}"#,
        ] {
            let (failure, requests) = refusal(llamacpp_cfg, 503, body).await;
            assert!(
                matches!(failure.downcast_ref(), Some(ApiFailure::Loading)),
                "{failure:#}"
            );
            assert_eq!(requests, 1);
        }
    }

    /// Any other 503 keeps its retries, and so does DeepSeek's whatever it says.
    #[tokio::test]
    async fn another_503_is_still_retried() {
        let server = MockServer::start().await;
        for (route, body) in [("/v1", "proxy: no backend"), ("/ds", "Loading model")] {
            Mock::given(method("POST"))
                .and(path(format!("{route}/chat/completions")))
                .respond_with(ResponseTemplate::new(503).set_body_string(body))
                .up_to_n_times(1)
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path(format!("{route}/chat/completions")))
                .respond_with(
                    ResponseTemplate::new(200).set_body_string("data: [DONE]\n"),
                )
                .expect(1)
                .mount(&server)
                .await;
        }
        let request = ApiRequest {
            model: "x".into(),
            messages: vec![json!({ "role": "user", "content": "hi" })],
            tools: vec![],
            max_tokens: None,
            reasoning_effort: None,
        };
        let llama = DeepseekClient::new(Ok(llamacpp_cfg(&format!("{}/v1", server.uri()))));
        let deepseek = DeepseekClient::new(Ok(cfg(&format!("{}/ds", server.uri()))));
        let (a, b) = tokio::join!(llama.complete(request.clone()), deepseek.complete(request));
        assert!(a.is_ok() && b.is_ok(), "{:?} {:?}", a.err(), b.err());
    }

    /// Both servers' way of saying "too long", with the text the user got
    /// before; llama-server also says how many tokens it counted.
    #[tokio::test]
    async fn a_prompt_that_is_too_long_is_recognised() {
        let (failure, requests) = refusal(
            llamacpp_cfg,
            400,
            r#"{"error":{"code":400,"message":"the request exceeds the available context size","type":"exceed_context_size_error","n_prompt_tokens":140000,"n_ctx":131072}}"#,
        )
        .await;
        assert_eq!(requests, 1);
        match failure.downcast_ref() {
            Some(ApiFailure::ContextExceeded { prompt_tokens, detail }) => {
                assert_eq!(*prompt_tokens, Some(140_000));
                assert!(detail.contains("400") && detail.contains("exceeds"), "{detail}");
                assert_eq!(&failure.to_string(), detail);
            }
            other => panic!("{other:?}"),
        }

        let (failure, _) = refusal(
            cfg,
            400,
            r#"{"error":{"message":"This model's maximum context length is 1048576 tokens."}}"#,
        )
        .await;
        assert!(
            matches!(
                failure.downcast_ref(),
                Some(ApiFailure::ContextExceeded { prompt_tokens: None, .. })
            ),
            "{failure:#}"
        );

        // Another 400 stays what it was.
        let (failure, _) = refusal(llamacpp_cfg, 400, "bad reasoning_effort").await;
        assert!(failure.downcast_ref::<ApiFailure>().is_none());
        assert!(failure.to_string().contains("bad reasoning_effort"), "{failure:#}");
    }

    #[tokio::test]
    async fn is_loading_reads_health_beside_v1() {
        for (status, loading) in [(200, false), (503, true), (404, false)] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/health"))
                .respond_with(ResponseTemplate::new(status))
                .expect(1)
                .mount(&server)
                .await;
            let client = DeepseekClient::new(Ok(llamacpp_cfg(&format!("{}/v1", server.uri()))));
            assert_eq!(client.is_loading().await, loading, "HTTP {status}");
        }
        // Nobody listens: the request itself says so.
        let client = DeepseekClient::new(Ok(llamacpp_cfg("http://127.0.0.1:9/v1")));
        assert!(!client.is_loading().await);
        // DeepSeek has no such endpoint and is not asked.
        let deepseek = MockServer::start().await;
        let client = DeepseekClient::new(Ok(cfg(&deepseek.uri())));
        assert!(!client.is_loading().await);
        assert!(deepseek.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn missing_key_config_errors_on_complete() {
        let client = DeepseekClient::new(Err(anyhow!("no key")));
        let request = ApiRequest {
            model: "x".into(),
            messages: vec![],
            tools: vec![],
            max_tokens: None,
            reasoning_effort: None,
        };
        assert!(client.complete(request).await.is_err());
    }

    #[tokio::test]
    async fn a_character_split_between_two_chunks_is_intact() {
        let body = "data: {\"choices\":[{\"delta\":{\"content\":\"café\"}}]}\n\ndata: [DONE]\n\n";
        let url = crate::util::line_buffer::serve_in_chunks(
            "text/event-stream",
            crate::util::line_buffer::cut_inside_e_acute(body),
        )
        .await;
        let request = ApiRequest {
            model: "deepseek-flash".into(),
            messages: vec![json!({ "role": "user", "content": "hi" })],
            tools: vec![],
            max_tokens: None,
            reasoning_effort: None,
        };
        let mut stream = DeepseekClient::new(Ok(cfg(&url)))
            .complete(request)
            .await
            .unwrap();
        let mut text = String::new();
        while let Some(event) = stream.next().await {
            if let ApiEvent::Text(piece) = event.unwrap() {
                text.push_str(&piece);
            }
        }
        assert_eq!(text, "café");
    }
}
