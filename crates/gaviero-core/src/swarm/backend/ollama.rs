//! Streaming Ollama backend.
//!
//! Implements [`AgentBackend`] using Ollama's `/api/chat` endpoint with
//! streaming NDJSON. Replaces the old non-streaming `/api/generate` backend.

use std::pin::Pin;

use anyhow::{Context, Result};
use futures::Stream;
use tokio_stream::wrappers::ReceiverStream;

use crate::acp::protocol::parse_file_blocks;
use crate::util::line_buffer::LineBuffer;

use super::shared::request_prompt;
use super::{
    AgentBackend, Capabilities, CompletionRequest, RetrievalToolset, StopReason, TokenUsage,
    UnifiedStreamEvent,
};

/// Streaming Ollama backend using `/api/chat`.
pub struct OllamaStreamBackend {
    base_url: String,
    model: String,
    display_name: String,
    client: reqwest::Client,
}

impl OllamaStreamBackend {
    pub fn new(base_url: &str, model: &str) -> Self {
        let base = base_url.trim_end_matches('/').to_string();
        Self {
            display_name: format!("ollama:{}", model),
            base_url: base,
            model: model.to_string(),
            client: crate::egress::client_builder("ollama")
                .build()
                .unwrap_or_default(),
        }
    }
}

#[async_trait::async_trait]
impl AgentBackend for OllamaStreamBackend {
    async fn stream_completion(
        &self,
        request: CompletionRequest,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<UnifiedStreamEvent>> + Send>>> {
        let url = format!("{}/api/chat", self.base_url);
        let prompt = request_prompt(&request);

        let mut messages = Vec::new();

        // System message
        if let Some(ref sys) = request.system_prompt
            && !sys.is_empty()
        {
            messages.push(serde_json::json!({
                "role": "system",
                "content": sys,
            }));
        }

        // User message
        messages.push(serde_json::json!({
            "role": "user",
            "content": prompt,
        }));

        let mut body = serde_json::json!({
            "model": self.model,
            "messages": messages,
            "stream": true,
        });
        if let Some(max_tokens) = request.max_tokens {
            body["options"] = serde_json::json!({
                "num_predict": max_tokens,
            });
        }

        // Ollama doesn't yet consume `extra { ... }` keys — a future milestone
        // could fold recognised keys (e.g. `temperature`, `num_ctx`) into the
        // request body. Log so users see unhonoured DSL knobs.
        for (k, v) in &request.extra {
            tracing::debug!(
                target: "backend.ollama",
                key = %k,
                value = %v,
                "ignoring extra key (ollama backend does not consume this yet)"
            );
        }

        let response = self
            .client
            .post(&url)
            .json(&body)
            .send()
            .await
            .context("sending request to Ollama /api/chat")?;

        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            anyhow::bail!("Ollama returned {}: {}", status, text);
        }

        let (tx, rx) = tokio::sync::mpsc::channel::<Result<UnifiedStreamEvent>>(64);

        tokio::spawn(async move {
            let result = drive_ollama_stream(response, tx.clone()).await;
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
            tool_use: false,
            streaming: true,
            vision: false,
            extended_thinking: false,
            max_context_tokens: 8192,
            supports_system_prompt: true,
            supports_file_blocks: true,
            // Ollama has no gaviero MCP tools wired (stream-only) → no pull stanza.
            retrieval: RetrievalToolset::default(),
        }
    }

    fn name(&self) -> &str {
        &self.display_name
    }

    async fn health_check(&self) -> Result<()> {
        let url = format!("{}/api/tags", self.base_url);
        let resp = self
            .client
            .get(&url)
            .send()
            .await
            .context("Ollama health check failed")?;
        if resp.status().is_success() {
            Ok(())
        } else {
            anyhow::bail!("Ollama health check returned {}", resp.status())
        }
    }
}

/// Drive the streaming response, parsing NDJSON lines and emitting unified events.
///
/// Consumers stop at `Done`, so it is always the last event. `<file>` blocks
/// go out right before it, and only for a reply that reached its final
/// message without an error: a reply cut short may hold half an edit.
async fn drive_ollama_stream(
    mut response: reqwest::Response,
    tx: tokio::sync::mpsc::Sender<Result<UnifiedStreamEvent>>,
) -> Result<()> {
    let mut reply = Reply::default();
    let mut lines = LineBuffer::default();

    // NDJSON lines may be split across chunks.
    while reply.done.is_none() {
        let chunk = tokio::select! {
            chunk = response.chunk() => chunk?,
            // Nobody reads any more; the next chunk may never come.
            _ = tx.closed() => return Ok(()),
        };
        let Some(chunk) = chunk else {
            // The last line may lack its newline.
            if let Some(line) = lines.take_rest()
                && !reply.forward(&line, &tx).await
            {
                return Ok(());
            }
            break;
        };
        lines.push(&chunk);
        while reply.done.is_none()
            && let Some(line) = lines.next_line()
        {
            if !line.is_empty() && !reply.forward(&line, &tx).await {
                return Ok(());
            }
        }
    }

    let mut last = Vec::new();
    match reply.done {
        _ if reply.failed => last.push(UnifiedStreamEvent::Done(StopReason::Error)),
        None => {
            last.push(UnifiedStreamEvent::Error(
                "Ollama's reply ended before its final message".into(),
            ));
            last.push(UnifiedStreamEvent::Done(StopReason::Error));
        }
        Some(reason) => {
            for (path, content) in parse_file_blocks(&reply.text) {
                last.push(UnifiedStreamEvent::FileBlock { path, content });
            }
            last.push(UnifiedStreamEvent::Done(reason));
        }
    }
    for event in last {
        if tx.send(Ok(event)).await.is_err() {
            return Ok(()); // receiver dropped
        }
    }
    Ok(())
}

/// What the stream has said so far.
#[derive(Default)]
struct Reply {
    text: String,
    /// An `Error` went out.
    failed: bool,
    /// The final message arrived. Held back until the file blocks are out.
    done: Option<StopReason>,
}

impl Reply {
    /// Pass on the events of one line. `false` when the receiver is gone.
    async fn forward(
        &mut self,
        line: &str,
        tx: &tokio::sync::mpsc::Sender<Result<UnifiedStreamEvent>>,
    ) -> bool {
        for event in parse_ollama_chunk(line) {
            match &event {
                UnifiedStreamEvent::Done(reason) => {
                    self.done = Some(reason.clone());
                    continue;
                }
                UnifiedStreamEvent::TextDelta(text) => self.text.push_str(text),
                UnifiedStreamEvent::Error(_) => self.failed = true,
                _ => {}
            }
            if tx.send(Ok(event)).await.is_err() {
                return false;
            }
        }
        true
    }
}

/// Parse a single NDJSON line from Ollama's `/api/chat` streaming response.
pub fn parse_ollama_chunk(line: &str) -> Vec<UnifiedStreamEvent> {
    let mut out = Vec::new();

    let json: serde_json::Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => {
            out.push(UnifiedStreamEvent::Error(format!(
                "Ollama JSON parse error: {}",
                e
            )));
            return out;
        }
    };

    // A failure after the reply has started arrives as a line of its own.
    if let Some(error) = json.get("error").and_then(|e| e.as_str()) {
        out.push(UnifiedStreamEvent::Error(format!("Ollama: {error}")));
        return out;
    }

    // The final chunk may carry text too.
    if let Some(content) = json
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_str())
        && !content.is_empty()
    {
        out.push(UnifiedStreamEvent::TextDelta(content.to_string()));
    }

    // Thinking content (if model supports it)
    if let Some(thinking) = json
        .get("message")
        .and_then(|m| m.get("thinking"))
        .and_then(|t| t.as_str())
        && !thinking.is_empty()
    {
        out.push(UnifiedStreamEvent::ThinkingDelta(thinking.to_string()));
    }

    let done = json.get("done").and_then(|v| v.as_bool()).unwrap_or(false);
    if done {
        // Final chunk: extract usage metrics
        let eval_count = json.get("eval_count").and_then(|v| v.as_u64()).unwrap_or(0);
        let prompt_eval_count = json
            .get("prompt_eval_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let total_duration_ns = json
            .get("total_duration")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);

        out.push(UnifiedStreamEvent::Usage(TokenUsage {
            input_tokens: prompt_eval_count,
            output_tokens: eval_count,
            cost_usd: None, // local model, no cost
            duration_ms: if total_duration_ns > 0 {
                Some(total_duration_ns / 1_000_000)
            } else {
                None
            },
        }));
        out.push(UnifiedStreamEvent::Done(StopReason::EndTurn));
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use std::path::PathBuf;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    // Test 11: Ollama NDJSON parsing (all variants)
    #[test]
    fn test_parse_ollama_content_chunk() {
        let line = r#"{"model":"qwen","created_at":"2025-01-01T00:00:00Z","message":{"role":"assistant","content":"Hello"},"done":false}"#;
        let events = parse_ollama_chunk(line);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0], UnifiedStreamEvent::TextDelta("Hello".into()));
    }

    #[test]
    fn test_parse_ollama_done_chunk() {
        let line = r#"{"model":"qwen","done":true,"total_duration":500000000,"eval_count":50,"prompt_eval_count":10}"#;
        let events = parse_ollama_chunk(line);
        assert_eq!(events.len(), 2);
        assert!(matches!(
            &events[0],
            UnifiedStreamEvent::Usage(u) if u.output_tokens == 50 && u.input_tokens == 10 && u.duration_ms == Some(500)
        ));
        assert_eq!(events[1], UnifiedStreamEvent::Done(StopReason::EndTurn));
    }

    #[test]
    fn test_parse_ollama_malformed_json() {
        let events = parse_ollama_chunk("not json at all");
        assert_eq!(events.len(), 1);
        assert!(matches!(&events[0], UnifiedStreamEvent::Error(_)));
    }

    #[test]
    fn test_parse_ollama_empty_content_skipped() {
        let line = r#"{"model":"qwen","message":{"role":"assistant","content":""},"done":false}"#;
        let events = parse_ollama_chunk(line);
        assert!(events.is_empty());
    }

    #[test]
    fn test_parse_ollama_thinking_chunk() {
        let line = r#"{"model":"qwen","message":{"role":"assistant","content":"","thinking":"Let me think..."},"done":false}"#;
        let events = parse_ollama_chunk(line);
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0],
            UnifiedStreamEvent::ThinkingDelta("Let me think...".into())
        );
    }

    // Test 12: Ollama capabilities
    #[test]
    fn test_ollama_capabilities() {
        let backend = OllamaStreamBackend::new("http://localhost:11434", "qwen");
        let caps = backend.capabilities();
        assert!(!caps.tool_use);
        assert!(caps.streaming);
        assert!(!caps.vision);
        assert!(caps.supports_system_prompt);
        assert!(caps.supports_file_blocks);
    }

    // Test 13: Mock HTTP streaming response
    #[tokio::test]
    async fn test_ollama_stream_via_mock_server() {
        let mock_server = MockServer::start().await;

        let ndjson_body = [
            r#"{"model":"qwen","message":{"role":"assistant","content":"Hello"},"done":false}"#,
            r#"{"model":"qwen","message":{"role":"assistant","content":" world"},"done":false}"#,
            r#"{"model":"qwen","done":true,"total_duration":100000000,"eval_count":2,"prompt_eval_count":5}"#,
        ]
        .join("\n");

        Mock::given(method("POST"))
            .and(path("/api/chat"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(ndjson_body)
                    .insert_header("content-type", "application/x-ndjson"),
            )
            .mount(&mock_server)
            .await;

        let backend = OllamaStreamBackend::new(&mock_server.uri(), "qwen");
        let req = CompletionRequest {
            prompt: "test".into(),
            system_prompt: Some("be helpful".into()),
            workspace_root: PathBuf::from("/tmp"),
            auto_approve: true,
            suppress_hooks: true,
            ..CompletionRequest::default()
        };

        let mut stream = backend.stream_completion(req).await.unwrap();
        let mut events = Vec::new();
        while let Some(ev) = stream.next().await {
            events.push(ev.unwrap());
        }

        assert!(events.len() >= 4); // 2 text + usage + done
        assert_eq!(events[0], UnifiedStreamEvent::TextDelta("Hello".into()));
        assert_eq!(events[1], UnifiedStreamEvent::TextDelta(" world".into()));
        assert!(matches!(&events[2], UnifiedStreamEvent::Usage(u) if u.output_tokens == 2));
        assert_eq!(events[3], UnifiedStreamEvent::Done(StopReason::EndTurn));
    }

    // Test 14: Mock HTTP server error (500)
    #[tokio::test]
    async fn test_ollama_server_error() {
        let mock_server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/api/chat"))
            .respond_with(ResponseTemplate::new(500).set_body_string("internal error"))
            .mount(&mock_server)
            .await;

        let backend = OllamaStreamBackend::new(&mock_server.uri(), "qwen");
        let req = CompletionRequest {
            prompt: "test".into(),
            workspace_root: PathBuf::from("/tmp"),
            auto_approve: true,
            suppress_hooks: true,
            ..CompletionRequest::default()
        };

        let result = backend.stream_completion(req).await;
        assert!(result.is_err());
        let err = result.err().unwrap();
        assert!(err.to_string().contains("500"));
    }

    // Test 15: Mock HTTP health check
    #[tokio::test]
    async fn test_ollama_health_check_success() {
        let mock_server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/api/tags"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"models": []})),
            )
            .mount(&mock_server)
            .await;

        let backend = OllamaStreamBackend::new(&mock_server.uri(), "qwen");
        assert!(backend.health_check().await.is_ok());
    }

    #[tokio::test]
    async fn test_ollama_health_check_failure() {
        // Use a port that's definitely not running anything
        let backend = OllamaStreamBackend::new("http://127.0.0.1:1", "qwen");
        assert!(backend.health_check().await.is_err());
    }

    // Test 16: File block extraction from streamed Ollama response
    #[tokio::test]
    async fn test_ollama_file_block_extraction() {
        let mock_server = MockServer::start().await;

        let ndjson_body = [
            r#"{"model":"qwen","message":{"role":"assistant","content":"<file path=\"src/lib.rs\">\nmod foo;\n</file>"},"done":false}"#,
            r#"{"model":"qwen","done":true,"total_duration":50000000,"eval_count":5,"prompt_eval_count":3}"#,
        ]
        .join("\n");

        Mock::given(method("POST"))
            .and(path("/api/chat"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(ndjson_body)
                    .insert_header("content-type", "application/x-ndjson"),
            )
            .mount(&mock_server)
            .await;

        let backend = OllamaStreamBackend::new(&mock_server.uri(), "qwen");
        let req = CompletionRequest {
            prompt: "test".into(),
            workspace_root: PathBuf::from("/tmp"),
            auto_approve: true,
            suppress_hooks: true,
            ..CompletionRequest::default()
        };

        let mut stream = backend.stream_completion(req).await.unwrap();
        let mut events = Vec::new();
        while let Some(ev) = stream.next().await {
            events.push(ev.unwrap());
        }

        // Should contain a FileBlock event
        let file_blocks: Vec<_> = events
            .iter()
            .filter(|e| matches!(e, UnifiedStreamEvent::FileBlock { .. }))
            .collect();
        assert_eq!(file_blocks.len(), 1);
        assert!(matches!(
            file_blocks[0],
            UnifiedStreamEvent::FileBlock { path, content }
                if path == &PathBuf::from("src/lib.rs") && content.contains("mod foo;")
        ));
    }

    const BLOCK: &str = r#"{"message":{"content":"<file path=\"a.txt\">\nhi\n</file>"},"done":false}"#;
    const FINAL: &str = r#"{"done":true,"eval_count":2,"prompt_eval_count":5}"#;

    /// Every event of a reply made of `lines`.
    async fn events_of(lines: &[&str]) -> Vec<UnifiedStreamEvent> {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/chat"))
            .respond_with(ResponseTemplate::new(200).set_body_string(lines.join("\n")))
            .mount(&server)
            .await;
        events_from(&server.uri()).await
    }

    async fn events_from(url: &str) -> Vec<UnifiedStreamEvent> {
        let request = CompletionRequest {
            prompt: "test".into(),
            workspace_root: PathBuf::from("/tmp"),
            ..CompletionRequest::default()
        };
        OllamaStreamBackend::new(url, "qwen")
            .stream_completion(request)
            .await
            .unwrap()
            .map(|event| event.unwrap())
            .collect()
            .await
    }

    fn file_blocks(events: &[UnifiedStreamEvent]) -> usize {
        events
            .iter()
            .filter(|e| matches!(e, UnifiedStreamEvent::FileBlock { .. }))
            .count()
    }

    #[tokio::test]
    async fn file_blocks_arrive_before_done() {
        // Every consumer stops reading at `Done`.
        let events = events_of(&[BLOCK, FINAL]).await;
        assert_eq!(file_blocks(&events), 1, "{events:?}");
        assert!(
            matches!(
                events.as_slice(),
                [
                    ..,
                    UnifiedStreamEvent::FileBlock { .. },
                    UnifiedStreamEvent::Done(StopReason::EndTurn)
                ]
            ),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn a_reply_without_its_final_message_is_an_error_and_applies_nothing() {
        let events = events_of(&[BLOCK]).await;
        assert_eq!(file_blocks(&events), 0, "{events:?}");
        assert!(
            matches!(
                events.as_slice(),
                [
                    UnifiedStreamEvent::TextDelta(_),
                    UnifiedStreamEvent::Error(why),
                    UnifiedStreamEvent::Done(StopReason::Error)
                ] if why == "Ollama's reply ended before its final message"
            ),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn an_error_line_is_reported() {
        let error = r#"{"error":"model runner has unexpectedly stopped"}"#;
        for lines in [&[BLOCK, error][..], &[BLOCK, error, FINAL]] {
            let events = events_of(lines).await;
            assert_eq!(file_blocks(&events), 0, "{events:?}");
            assert_eq!(
                events
                    .iter()
                    .filter(|e| matches!(e, UnifiedStreamEvent::Error(_)))
                    .collect::<Vec<_>>(),
                [&UnifiedStreamEvent::Error(
                    "Ollama: model runner has unexpectedly stopped".into()
                )]
            );
            assert_eq!(
                events.last(),
                Some(&UnifiedStreamEvent::Done(StopReason::Error))
            );
        }
    }

    #[tokio::test]
    async fn text_in_the_final_chunk_is_kept() {
        let last = r#"{"message":{"content":"</file>","thinking":"hm"},"done":true,"eval_count":2}"#;
        let first = r#"{"message":{"content":"<file path=\"a.txt\">\nhi\n"},"done":false}"#;
        let events = events_of(&[first, last]).await;
        assert!(
            matches!(
                events.as_slice(),
                [
                    UnifiedStreamEvent::TextDelta(_),
                    UnifiedStreamEvent::TextDelta(text),
                    UnifiedStreamEvent::ThinkingDelta(thinking),
                    UnifiedStreamEvent::Usage(_),
                    UnifiedStreamEvent::FileBlock { .. },
                    UnifiedStreamEvent::Done(StopReason::EndTurn)
                ] if text == "</file>" && thinking == "hm"
            ),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn a_character_split_between_two_chunks_is_intact() {
        let reply = format!("{}\n{FINAL}\n", r#"{"message":{"content":"café"},"done":false}"#);
        let url = crate::util::line_buffer::serve_in_chunks(
            "application/x-ndjson",
            crate::util::line_buffer::cut_inside_e_acute(&reply),
        )
        .await;
        let events = events_from(&url).await;
        assert_eq!(events[0], UnifiedStreamEvent::TextDelta("café".into()));
        assert_eq!(
            events.last(),
            Some(&UnifiedStreamEvent::Done(StopReason::EndTurn))
        );
    }
}
