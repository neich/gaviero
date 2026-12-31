//! `llamacpp:` — a local llama.cpp `llama-server` driven by the in-process
//! tool agent.
//!
//! llama-server speaks the same OpenAI-compatible chat-completions dialect the
//! `deepseek:` client already handles (SSE, `tool_calls`, `reasoning_content`),
//! so the swarm backend is [`super::deepseek::DeepseekBackend`] running the
//! [`ApiDialect::LlamaCpp`](crate::agent_session::tool_agent::config::ApiDialect)
//! dialect. This module holds what is specific to llama.cpp: what the server
//! reports about itself (`GET /props` → [`ServerFacts`]), the defaults used
//! until it has been asked, and the effort vocabulary.
//!
//! The server, not gaviero, knows which `reasoning_effort` levels its chat
//! template accepts and how large its context is. A session asks once
//! ([`crate::agent_session::tool_agent::ApiClient::probe_server`]) and records
//! the answer here, keyed by model id, so [`super::effort::effort_support`] —
//! synchronous, and the one source of what a model accepts — offers the
//! server's own levels from then on.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use serde_json::Value;

/// Context window gaviero assumes for a llama-server it has not asked yet:
/// `-c 65536`. A session replaces it with the server's `n_ctx` from
/// `GET /props` ([`ServerFacts::context_window`]); a request past the real
/// window fails with HTTP 400 `exceed_context_size_error`.
pub const LLAMACPP_DEFAULT_CONTEXT_WINDOW: usize = 65_536;

/// Levels offered before the server has been asked. llama-server copies
/// `reasoning_effort` into the chat template's kwargs and answers a level the
/// template rejects with HTTP 400. These two are accepted by both template
/// families seen so far: the Qwen3.x templates take `low | medium | high`,
/// Qwen4's takes `low | high | xhigh` and rejects `minimal`, `medium`, `max`.
pub const LLAMACPP_FALLBACK_EFFORT_LEVELS: &[&str] = &["low", "high"];

/// Sent as `reasoning_budget_message` on every request: llama-server inserts
/// it when the reasoning reaches the thinking budget (the server's
/// `--reasoning-budget`, or a request's `reasoning_budget_tokens`), so the
/// model closes its thinking with an instruction to act instead of being cut
/// off mid-thought. The wording is the one reported to stop Qwen4's
/// empty-reply stops (QwenLM/Qwen4#26). gaviero sends no token budget of its
/// own: that stays the server operator's choice.
pub const LLAMACPP_REASONING_BUDGET_MESSAGE: &str =
    "Enough thinking. Now act: call a tool or give the answer.";

/// What a llama-server reports about itself in `GET /props`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerFacts {
    /// The `reasoning_effort` levels the chat template accepts, weakest first
    /// (`chat_template_caps.reasoning_effort_levels`). `Some(vec![])` when the
    /// template takes no effort at all; `None` when the server did not say.
    pub effort_levels: Option<Vec<String>>,
    /// The slot context size (`default_generation_settings.n_ctx`).
    pub context_window: Option<usize>,
    /// Whether the model takes images (`modalities.vision`, true with
    /// `--mmproj`). `None` when the server did not say.
    pub vision: Option<bool>,
}

/// Read [`ServerFacts`] out of a `GET /props` body. Level names gaviero does
/// not know are dropped, the rest ordered weakest first.
pub fn parse_props(props: &Value) -> ServerFacts {
    let caps = props.get("chat_template_caps");
    let listed: Vec<String> = caps
        .and_then(|c| c.get("reasoning_effort_levels"))
        .and_then(Value::as_array)
        .map(|levels| {
            let mut levels: Vec<String> = levels
                .iter()
                .filter_map(Value::as_str)
                .map(|level| level.trim().to_ascii_lowercase())
                .filter(|level| super::effort::level_rank(level).is_some())
                .collect();
            levels.sort_by_key(|level| super::effort::level_rank(level));
            levels.dedup();
            levels
        })
        .unwrap_or_default();
    let takes_no_effort = caps
        .and_then(|c| c.get("supports_reasoning_effort"))
        .and_then(Value::as_bool)
        == Some(false);
    let effort_levels = if takes_no_effort {
        Some(Vec::new())
    } else if listed.is_empty() {
        None
    } else {
        Some(listed)
    };
    let context_window = props
        .pointer("/default_generation_settings/n_ctx")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
        .and_then(|n| usize::try_from(n).ok());
    ServerFacts {
        effort_levels,
        context_window,
        vision: props.pointer("/modalities/vision").and_then(Value::as_bool),
    }
}

/// What each model's server reported, keyed by the API model id (the part
/// after `llamacpp:`). Locked only to read or replace an entry.
static SERVER_FACTS: LazyLock<Mutex<HashMap<String, ServerFacts>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Remember what the server behind `model` reported. The latest probe wins.
pub fn record_server_facts(model: &str, facts: ServerFacts) {
    let mut map = SERVER_FACTS.lock().unwrap_or_else(|e| e.into_inner());
    map.insert(model.trim().to_string(), facts);
}

/// What the server behind `model` last reported, if it has been asked.
pub fn server_facts(model: &str) -> Option<ServerFacts> {
    let map = SERVER_FACTS.lock().unwrap_or_else(|e| e.into_inner());
    map.get(model.trim()).cloned()
}

/// The levels `model` accepts, weakest first: the server's own list once a
/// session has asked it, [`LLAMACPP_FALLBACK_EFFORT_LEVELS`] before. Empty
/// when the server said its template takes no effort.
pub fn effort_levels(model: &str) -> Vec<String> {
    server_facts(model)
        .and_then(|facts| facts.effort_levels)
        .unwrap_or_else(|| {
            LLAMACPP_FALLBACK_EFFORT_LEVELS
                .iter()
                .map(|level| level.to_string())
                .collect()
        })
}

/// Map gaviero's provider-neutral `effort` onto the `reasoning_effort` sent to
/// the server behind `model`: the nearest level it accepts
/// ([`super::effort::nearest_level`] over [`effort_levels`]). `None` (for
/// `auto`, `off`, unknown names, or a template that takes no effort) sends no
/// field, so the template's default — or the server's `--reasoning-effort` /
/// `--chat-template-kwargs` — applies.
pub fn reasoning_effort_for_llamacpp(model: &str, effort: &str) -> Option<&'static str> {
    let effort = effort.trim().to_ascii_lowercase();
    super::effort::nearest_level(&effort, &effort_levels(model))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The shape b13112's `/props` returns for Qwen4-35B-A3B (trimmed).
    fn qwen4_props() -> Value {
        json!({
            "default_generation_settings": { "n_ctx": 131072, "params": { "n_predict": -1 } },
            "total_slots": 1,
            "chat_template_caps": {
                "supports_reasoning_effort": true,
                "supports_tool_calls": true,
                "reasoning_effort_levels": ["low", "high", "xhigh"],
                "reasoning_effort_rejected": ["minimal", "medium", "max"]
            }
        })
    }

    #[test]
    fn props_give_levels_and_window() {
        let facts = parse_props(&qwen4_props());
        assert_eq!(
            facts.effort_levels,
            Some(vec!["low".to_string(), "high".to_string(), "xhigh".to_string()])
        );
        assert_eq!(facts.context_window, Some(131_072));
    }

    #[test]
    fn props_levels_are_ordered_and_unknown_names_dropped() {
        let facts = parse_props(&json!({
            "chat_template_caps": { "reasoning_effort_levels": ["XHIGH", "off", "low", "turbo", "low"] }
        }));
        assert_eq!(
            facts.effort_levels,
            Some(vec!["low".to_string(), "xhigh".to_string()])
        );
        assert_eq!(facts.context_window, None);
    }

    #[test]
    fn props_without_levels_say_nothing_and_no_effort_template_says_empty() {
        assert_eq!(parse_props(&json!({})), ServerFacts::default());
        let facts = parse_props(&json!({
            "chat_template_caps": { "supports_reasoning_effort": true }
        }));
        assert_eq!(facts.effort_levels, None);
        let facts = parse_props(&json!({
            "chat_template_caps": { "supports_reasoning_effort": false, "reasoning_effort_levels": ["low"] }
        }));
        assert_eq!(facts.effort_levels, Some(vec![]));
    }

    #[test]
    fn props_say_whether_the_model_views_images() {
        for (props, vision) in [
            (json!({ "modalities": { "vision": true, "audio": false } }), Some(true)),
            (json!({ "modalities": { "vision": false } }), Some(false)),
            (json!({ "modalities": {} }), None),
            (json!({ "modalities": { "vision": "yes" } }), None),
            (json!({}), None),
        ] {
            assert_eq!(parse_props(&props).vision, vision, "{props}");
        }
    }

    /// Before a probe the map stays on the levels every known template takes;
    /// after one it follows the server — `medium` lands on `low`, `max` on
    /// Qwen4's `xhigh`, and nothing outside its list is ever sent.
    #[test]
    fn effort_map_follows_the_server() {
        let model = "llamacpp-test-effort-map";
        for (requested, expected) in [
            ("minimal", Some("low")),
            ("low", Some("low")),
            ("medium", Some("low")),
            ("high", Some("high")),
            ("xhigh", Some("high")),
            ("max", Some("high")),
        ] {
            assert_eq!(reasoning_effort_for_llamacpp(model, requested), expected, "{requested}");
        }
        record_server_facts(model, parse_props(&qwen4_props()));
        for (requested, expected) in [
            ("minimal", Some("low")),
            ("medium", Some("low")),
            ("high", Some("high")),
            (" XHIGH ", Some("xhigh")),
            ("max", Some("xhigh")),
            ("ultra", Some("xhigh")),
        ] {
            assert_eq!(reasoning_effort_for_llamacpp(model, requested), expected, "{requested}");
        }
        for unset in ["auto", "off", "", "turbo"] {
            assert_eq!(reasoning_effort_for_llamacpp(model, unset), None, "{unset:?}");
        }
    }

    #[test]
    fn a_template_without_effort_gets_no_level() {
        let model = "llamacpp-test-no-effort";
        record_server_facts(
            model,
            ServerFacts {
                effort_levels: Some(vec![]),
                context_window: None,
                vision: None,
            },
        );
        assert!(effort_levels(model).is_empty());
        assert_eq!(reasoning_effort_for_llamacpp(model, "high"), None);
    }
}
