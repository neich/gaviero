//! The on-disk record model for `<workspace>/.gaviero/history/turns.ndjson`.
//!
//! One JSON object per line, tagged by `kind`, schema-versioned per line
//! (`v`, never a header, so the file stays append-only and greppable).
//! Every record carries `ts` (RFC3339 UTC) and `seq` (per-turn, strictly
//! increasing); `conv_id` / `turn_id` are absent only on records the
//! writer could not attribute to a turn (see [`Attribution`]).
//!
//! Forward compatibility is a hard rule: old lines must keep parsing
//! forever, so new fields are additive and `#[serde(default)]`. Nothing
//! in the agent / planner / writer / MCP paths ever reads this file — it
//! is a write-only audit artefact.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::tokens::Estimator;

/// Truncate `s` to at most `cap` bytes on a char boundary. Returns the
/// (possibly shortened) text and whether anything was dropped.
///
/// Tool results and MCP payloads are stored nowhere else, so truncation is
/// real data loss: every record that can truncate carries a
/// `*_truncated` flag and the panel renders the cap boundary. Estimates
/// are always computed from the *untruncated* text.
pub fn truncate_bytes(s: &str, cap: usize) -> (String, bool) {
    if s.len() <= cap {
        return (s.to_string(), false);
    }
    let mut end = cap;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    (s[..end].to_string(), true)
}

/// How a finished tool call's result was captured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureMode {
    /// The provider handed us raw args and results.
    Full,
    /// The provider exposes only a one-line summary string.
    SummaryOnly,
}

/// The result of a tool call, as far as the provider exposed it.
///
/// `None` is *not* the same as an empty result: it means the provider
/// never reports results for this tool (or the call was still in flight
/// when the turn ended), and the panel says so explicitly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolOutput {
    /// Raw result text plus the provider's error flag.
    Full { content: String, is_error: bool },
    /// Only a summary string exists (e.g. a rendered tool-call line).
    Summary { text: String },
    /// No result was reported by this provider.
    None,
}

impl ToolOutput {
    /// True when no payload at all was captured.
    pub fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }
}

/// Whether an MCP record could be tied to a turn.
///
/// `McpCallLogEntry` carries no `conv_id` and the server is shared across
/// turns and conversations, so attribution is inferred: with exactly one
/// streaming conversation at the moment of the call the turn is known;
/// with zero or several it is not, and the record is kept but labelled
/// rather than silently dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Attribution {
    /// Exactly one conversation was streaming — this is its turn.
    TurnInferred,
    /// Zero or more than one conversation was streaming.
    Unattributed,
}

/// Exact provider-reported usage for one turn. Mirrors
/// `acp::protocol::TokenUsage` so this module never depends on the ACP
/// parsing types; the call site converts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderUsage {
    pub input_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub cache_read_input_tokens: u64,
    pub output_tokens: u64,
}

impl ProviderUsage {
    /// Tokens the model was conditioned on at the end of the turn —
    /// the context-window reading.
    pub fn prefix_tokens(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.cache_creation_input_tokens)
            .saturating_add(self.cache_read_input_tokens)
    }
}

/// One record's payload, tagged by `kind`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HistoryKind {
    TurnStart(TurnStart),
    ToolCall(ToolCall),
    McpCall(McpCall),
    MemoryInjection(MemoryInjection),
    TurnEnd(TurnEnd),
    FilesChanged(FilesChanged),
    TurnReview(TurnReview),
}

impl HistoryKind {
    /// The `kind` tag, for readers and the panel.
    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::TurnStart(_) => "turn_start",
            Self::ToolCall(_) => "tool_call",
            Self::McpCall(_) => "mcp_call",
            Self::MemoryInjection(_) => "memory_injection",
            Self::TurnEnd(_) => "turn_end",
            Self::FilesChanged(_) => "files_changed",
            Self::TurnReview(_) => "turn_review",
        }
    }
}

/// One file a turn changed. Mirrors `turn_capture::FileChange` so this module
/// never depends on the capture types; the call site converts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedFile {
    /// Root-relative path, `/`-separated.
    pub path: String,
    /// `added` | `modified` | `deleted`.
    pub change: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_sha256: Option<String>,
    #[serde(default)]
    pub revertible: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overlap_with: Vec<String>,
    /// Concurrent agent writers whose activity may explain this unclaimed
    /// change (`turn_capture::FileChange::maybe_from`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub maybe_from: Vec<String>,
}

/// A change another writer provably made, left out of the turn's review (root-relative path).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeftOutFile {
    pub path: String,
    /// The writer's label.
    pub writer: String,
}

/// What a turn changed on disk (host-side turn capture), or — with
/// `between_turns` — what changed outside any turn before it started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilesChanged {
    /// `completed` | `cancelled` | `failed`.
    pub outcome: String,
    pub files: Vec<ChangedFile>,
    /// Sensitive paths the host restored automatically.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auto_reverted: Vec<String>,
    /// Paths changed between the previous capture and this turn's start.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub between_turns: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// Changes other writers provably made, left out of the review.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left_out: Vec<LeftOutFile>,
}

/// The user's review of a turn's changes, written when it is finalized.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnReview {
    pub decisions: Vec<ReviewDecision>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewDecision {
    pub path: String,
    /// `kept` | `reverted` | `reverted_hunks` | `failed`.
    pub result: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// A complete line of `turns.ndjson`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryRecord {
    /// Schema version. Present on every line (never a header) so a
    /// truncated file still parses line by line.
    pub v: u8,
    /// RFC3339 UTC capture time.
    pub ts: String,
    /// Owning conversation. `None` only when the writer could not
    /// attribute the record to a turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conv_id: Option<String>,
    /// `"{conv_id}-{millis}"` — the same string already used for the
    /// memory manifest, so the two artefacts join on one key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    /// Per-turn sequence number, assigned when the record's slot is taken.
    /// A tool call reserves its slot when it *starts* but is written when it
    /// *completes*, so file order can differ from `seq` order; readers sort
    /// a turn's records by `seq` (file order breaks ties).
    pub seq: u32,
    #[serde(flatten)]
    pub payload: HistoryKind,
}

/// Current schema version written on new lines.
pub const SCHEMA_VERSION: u8 = 1;

/// The full initial prompt plus turn identity — the only place the
/// verbatim prompt is known before the agent is spawned.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnStart {
    pub provider: String,
    /// The model as requested, e.g. `claude:opus`.
    pub model: String,
    /// The concrete `provider:model` sent for it, e.g.
    /// `claude:claude-opus-5-5`. Missing on lines from older builds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_resolved: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conv_title: Option<String>,
    pub workspace_root: String,
    /// The user's prompt, verbatim (truncated only at
    /// `HISTORY_MAX_PROMPT_BYTES`).
    pub prompt: String,
    pub prompt_bytes: usize,
    #[serde(default)]
    pub prompt_truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens_est: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimator: Option<Estimator>,
    /// The first turn after `/reset`, `/clear` or `/handoff` in this
    /// conversation: where "since the last reset" starts (the Overview
    /// recap). The conversation id survives a reset, so this is the only
    /// trace of one in the log.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub after_reset: bool,
    /// The gaviero build, editor prompt and GAVIERO.md files behind the
    /// turn. Missing on lines from older builds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<crate::harness::HarnessStamp>,
    /// The prompt-queue item this turn ran (`q<n>`, `crate::prompt_queue`):
    /// the turn is that item's block of work. Missing for turns typed into
    /// the chat and on lines from older builds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_item: Option<String>,
    /// The skills gaviero put into the prompt, in prompt order. Missing when
    /// there were none and on lines from older builds. A skill the provider
    /// loads by itself is not seen here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<SkillUse>,
}

/// One skill a turn's prompt carried.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillUse {
    pub name: String,
    /// Attached by the skill's own `paths:` rule; otherwise the user called
    /// it with `$name`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub by_path: bool,
}

impl SkillUse {
    /// `gated-batch, lint (by path)`: a turn's skills in one line.
    pub fn list(skills: &[SkillUse]) -> String {
        skills
            .iter()
            .map(|s| match s.by_path {
                true => format!("{} (by path)", s.name),
                false => s.name.clone(),
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// One tool call: arguments and result, or an explicit summary-only marker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub tool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_use_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Raw tool arguments. `None` when the provider exposes only a summary.
    #[serde(default)]
    pub input: Option<Value>,
    pub output: ToolOutput,
    /// The provider's one-line summary, when it produced one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    pub capture: CaptureMode,
    #[serde(default)]
    pub input_truncated: bool,
    #[serde(default)]
    pub output_truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens_est: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens_est: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimator: Option<Estimator>,
}

/// One MCP tool call: request and response, verbatim.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpCall {
    pub tool: String,
    pub input: Value,
    pub output: Value,
    pub duration_us: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub empty_result: bool,
    #[serde(default)]
    pub input_truncated: bool,
    #[serde(default)]
    pub output_truncated: bool,
    pub input_tokens_est: usize,
    pub output_tokens_est: usize,
    pub estimator: Estimator,
    pub attribution: Attribution,
}

/// The chat memory call and its rendered response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryInjection {
    pub items_injected: usize,
    pub pool_size: usize,
    pub tokens_used_est: usize,
    pub token_budget: usize,
    pub estimator: Estimator,
    /// The rendered `<project_memory>` block that went into the prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_block: Option<String>,
    #[serde(default)]
    pub response_block_truncated: bool,
    /// The exact manifest payload the writer task persisted, when manifests
    /// are enabled. `None` is valid (counts only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest: Option<Value>,
    /// True when the manifest exceeded the JSON cap. The candidate pool is
    /// dropped first (`candidate_pool_omitted` records its length); only if
    /// the rest is still too large is the manifest replaced by the head of
    /// its serialization as a string.
    #[serde(default)]
    pub manifest_truncated: bool,
}

/// Turn end — exact totals when the provider reports them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnEnd {
    pub cancelled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub proposal_count: usize,
    pub assistant_bytes: usize,
    #[serde(default)]
    pub assistant_truncated: bool,
    /// The assistant's response for the turn — every assistant message,
    /// newline-joined — with secret-looking values redacted. Whole unless it
    /// exceeds `HISTORY_MAX_ASSISTANT_BYTES` (then `assistant_truncated`).
    /// Lines written before that cap was raised hold an 8 KiB head. The name
    /// stays `excerpt` so old lines keep parsing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant_excerpt: Option<String>,
    pub output_tokens_est: usize,
    pub estimator: Estimator,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bootstrap_tokens_est: Option<usize>,
    /// Present only when the provider reported authoritative usage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<ProviderUsage>,
    /// `"provider"` when `usage` came from the provider, never a heuristic.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_source: Option<String>,
    /// The model the provider said it ran the turn on, as it wrote it.
    /// Only Claude and Cursor say so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_reported: Option<String>,
}

impl TurnEnd {
    /// A turn end carrying only what the dispatching task knows. The
    /// recorder fills the assistant output, its estimate, the bootstrap
    /// measurement, and the reported model from what it latched during the
    /// turn.
    pub fn new(cancelled: bool, error: Option<String>, proposal_count: usize) -> Self {
        Self {
            cancelled,
            error,
            proposal_count,
            assistant_bytes: 0,
            assistant_truncated: false,
            assistant_excerpt: None,
            output_tokens_est: 0,
            estimator: Estimator::WordsX13,
            bootstrap_tokens_est: None,
            usage: None,
            usage_source: None,
            model_reported: None,
        }
    }

    /// Attach provider usage (and its provenance) if not already present.
    pub fn with_usage(mut self, usage: Option<ProviderUsage>) -> Self {
        if let Some(u) = usage {
            self.usage = Some(u);
            self.usage_source = Some("provider".to_string());
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flattens_kind_tag_and_round_trips() {
        let rec = HistoryRecord {
            v: SCHEMA_VERSION,
            ts: "2026-09-15T18:43:44.512Z".to_string(),
            conv_id: Some("c1".into()),
            turn_id: Some("c1-1".into()),
            seq: 0,
            payload: HistoryKind::TurnStart(TurnStart {
                provider: "claude".into(),
                model: "sonnet".into(),
                conv_title: Some("history panel".into()),
                workspace_root: "C:/w".into(),
                prompt: "do the thing".into(),
                prompt_bytes: 12,
                prompt_truncated: false,
                input_tokens_est: Some(3),
                estimator: Some(Estimator::WordsX13),
                after_reset: false,
                model_resolved: None,
                harness: None,
                queue_item: None,
                skills: Vec::new(),
            }),
        };
        let line = serde_json::to_string(&rec).unwrap();
        // Tagged flat, not nested under a `payload` key.
        assert!(line.contains("\"kind\":\"turn_start\""));
        assert!(line.contains("\"prompt\":\"do the thing\""));
        let back: HistoryRecord = serde_json::from_str(&line).unwrap();
        assert_eq!(back, rec);
    }

    #[test]
    fn turn_start_after_reset_round_trips_and_defaults_false() {
        let mut start = TurnStart {
            provider: "claude".into(),
            model: "claude:opus".into(),
            conv_title: None,
            workspace_root: "/w".into(),
            prompt: "p".into(),
            prompt_bytes: 1,
            prompt_truncated: false,
            input_tokens_est: None,
            estimator: None,
            after_reset: true,
            model_resolved: None,
            harness: None,
            queue_item: None,
            skills: Vec::new(),
        };
        let rec = |start: TurnStart| HistoryRecord {
            v: SCHEMA_VERSION,
            ts: "2026-11-29T10:00:00Z".into(),
            conv_id: Some("c".into()),
            turn_id: Some("c-1".into()),
            seq: 0,
            payload: HistoryKind::TurnStart(start),
        };
        let line = serde_json::to_string(&rec(start.clone())).unwrap();
        assert!(line.contains("\"after_reset\":true"), "{line}");
        let back: HistoryRecord = serde_json::from_str(&line).unwrap();
        assert_eq!(back, rec(start.clone()));
        // `false` is left out, and a line without the key (every line
        // written before the field existed) reads as `false`.
        start.after_reset = false;
        let line = serde_json::to_string(&rec(start)).unwrap();
        assert!(!line.contains("after_reset"), "{line}");
        let old = r#"{"v":1,"ts":"t","conv_id":"c","turn_id":"c-1","seq":0,"kind":"turn_start",
            "provider":"claude","model":"m","workspace_root":"/w","prompt":"p","prompt_bytes":1}"#;
        let HistoryKind::TurnStart(parsed) = serde_json::from_str::<HistoryRecord>(old).unwrap().payload else {
            panic!("not a turn start");
        };
        assert!(!parsed.after_reset);
    }

    #[test]
    fn skills_round_trip_and_a_line_without_them_still_parses() {
        let old = r#"{"v":1,"ts":"t","conv_id":"c","turn_id":"c-1","seq":0,"kind":"turn_start",
            "provider":"claude","model":"m","workspace_root":"/w","prompt":"p","prompt_bytes":1}"#;
        let mut rec: HistoryRecord = serde_json::from_str(old).unwrap();
        let HistoryKind::TurnStart(start) = &mut rec.payload else {
            panic!("not a turn start");
        };
        assert!(start.skills.is_empty());
        start.skills = vec![
            SkillUse { name: "gated-batch".into(), by_path: false },
            SkillUse { name: "lint".into(), by_path: true },
        ];
        assert_eq!(SkillUse::list(&start.skills), "gated-batch, lint (by path)");
        let line = serde_json::to_string(&rec).unwrap();
        assert!(
            line.contains(r#""skills":[{"name":"gated-batch"},{"name":"lint","by_path":true}]"#),
            "{line}"
        );
        assert_eq!(serde_json::from_str::<HistoryRecord>(&line).unwrap(), rec);
        // A turn without skills writes no key.
        let bare: HistoryRecord = serde_json::from_str(old).unwrap();
        assert!(!serde_json::to_string(&bare).unwrap().contains("skills"));
    }

    #[test]
    fn a_line_without_the_harness_fields_still_parses() {
        let old_start = r#"{"v":1,"ts":"2026-12-16T10:00:00.000Z","conv_id":"c","turn_id":"c-1",
            "seq":0,"kind":"turn_start","provider":"claude","model":"claude:opus",
            "conv_title":"t","workspace_root":"/w","prompt":"p","prompt_bytes":1,
            "prompt_truncated":false,"input_tokens_est":2,"estimator":"words_x13"}"#;
        let rec: HistoryRecord = serde_json::from_str(old_start).unwrap();
        let HistoryKind::TurnStart(start) = &rec.payload else {
            panic!("not a turn start");
        };
        assert_eq!(start.model, "claude:opus");
        assert_eq!((&start.model_resolved, &start.harness), (&None, &None));
        let again = serde_json::to_string(&rec).unwrap();
        assert!(!again.contains("model_resolved") && !again.contains("harness"), "{again}");

        let old_end = r#"{"v":1,"ts":"2026-12-16T10:00:09.000Z","conv_id":"c","turn_id":"c-1",
            "seq":1,"kind":"turn_end","cancelled":false,"proposal_count":0,"assistant_bytes":2,
            "assistant_truncated":false,"assistant_excerpt":"ok","output_tokens_est":2,
            "estimator":"words_x13","usage":{"input_tokens":5,"cache_creation_input_tokens":0,
            "cache_read_input_tokens":0,"output_tokens":1},"usage_source":"provider"}"#;
        let rec: HistoryRecord = serde_json::from_str(old_end).unwrap();
        let HistoryKind::TurnEnd(end) = &rec.payload else {
            panic!("not a turn end");
        };
        assert_eq!(end.model_reported, None);
        assert!(!serde_json::to_string(&rec).unwrap().contains("model_reported"));
    }

    #[test]
    fn unparsable_future_field_is_tolerated_on_old_lines() {
        // A missing `ts` is fatal (required), but unknown extra keys are not —
        // that is what keeps the format forward compatible.
        let line = r#"{"v":1,"kind":"turn_end","ts":"t","seq":3,"cancelled":false,
            "proposal_count":0,"assistant_bytes":0,"output_tokens_est":0,
            "estimator":"words_x13","future_field":{"a":1}}"#;
        let rec: HistoryRecord = serde_json::from_str(line).unwrap();
        assert_eq!(rec.payload.kind_str(), "turn_end");
    }

    #[test]
    fn tool_output_variants_serialize_with_kind_tag() {
        let full = ToolOutput::Full {
            content: "ok".into(),
            is_error: false,
        };
        assert_eq!(
            serde_json::to_string(&full).unwrap(),
            r#"{"kind":"full","content":"ok","is_error":false}"#
        );
        assert_eq!(
            serde_json::to_string(&ToolOutput::None).unwrap(),
            r#"{"kind":"none"}"#
        );
    }

    #[test]
    fn truncate_is_char_boundary_safe() {
        let (out, cut) = truncate_bytes("hello", 10);
        assert_eq!(out, "hello");
        assert!(!cut);
        let (out, cut) = truncate_bytes("hello", 3);
        assert_eq!(out, "hel");
        assert!(cut);
        // Multi-byte: 'é' is 2 bytes, so a 1-byte cap keeps nothing.
        let (out, cut) = truncate_bytes("é", 1);
        assert_eq!(out, "");
        assert!(cut);
    }

    #[test]
    fn usage_prefix_sums_cache_buckets() {
        let u = ProviderUsage {
            input_tokens: 10,
            cache_creation_input_tokens: 20,
            cache_read_input_tokens: 30,
            output_tokens: 40,
        };
        assert_eq!(u.prefix_tokens(), 60);
    }

    #[test]
    fn turn_end_with_usage_labels_provenance() {
        let end = TurnEnd {
            cancelled: false,
            error: None,
            proposal_count: 0,
            assistant_bytes: 0,
            assistant_truncated: false,
            assistant_excerpt: None,
            output_tokens_est: 0,
            estimator: Estimator::WordsX13,
            bootstrap_tokens_est: None,
            usage: None,
            usage_source: None,
            model_reported: None,
        };
        let end = end.with_usage(Some(ProviderUsage::default()));
        assert_eq!(end.usage_source.as_deref(), Some("provider"));
    }
}
