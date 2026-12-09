//! Tool input/output schemas (Tier A / A5).
//!
//! Ten tools: nine read-only (`memory_search`, `memory_get`,
//! `memory_ping`, `blast_radius`, `node_doc`, `repo_outline`,
//! `symbol_refs`, `symbol_search`, `symbol_doc`) plus write-adjacent
//! `memory_flag`,
//! which emits a signal that the S2 writer task turns into a trust
//! demotion. It creates and deletes nothing. `memory_ping` writes only
//! to an in-memory probe ledger. Each input/output struct derives
//! `schemars::JsonSchema` so rmcp's tool macro can emit the JSON-RPC
//! schema at server-handshake time.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub const TOOL_MEMORY_SEARCH: &str = "memory_search";
pub const TOOL_BLAST_RADIUS: &str = "blast_radius";
pub const TOOL_NODE_DOC: &str = "node_doc";
pub const TOOL_SYMBOL_SEARCH: &str = "symbol_search";
pub const TOOL_SYMBOL_DOC: &str = "symbol_doc";
pub const TOOL_REPO_OUTLINE: &str = "repo_outline";
pub const TOOL_SYMBOL_REFS: &str = "symbol_refs";
pub const TOOL_MEMORY_GET: &str = "memory_get";
pub const TOOL_MEMORY_FLAG: &str = "memory_flag";
pub const TOOL_MEMORY_PING: &str = "memory_ping";

/// Full in-process surface. Default for `mcp.gavieroServer.exposedTools`
/// so honoring that setting does not shrink the live product contract.
pub const ALL_MCP_TOOLS: &[&str] = &[
    TOOL_MEMORY_SEARCH,
    TOOL_MEMORY_GET,
    TOOL_MEMORY_PING,
    TOOL_BLAST_RADIUS,
    TOOL_NODE_DOC,
    TOOL_REPO_OUTLINE,
    TOOL_SYMBOL_REFS,
    TOOL_SYMBOL_SEARCH,
    TOOL_SYMBOL_DOC,
    TOOL_MEMORY_FLAG,
];

/// Documented lean preset for nested-heavy sessions (P3.2 / README).
pub const LEAN_EXPOSED_TOOLS: &[&str] = &[TOOL_MEMORY_SEARCH, TOOL_MEMORY_GET, TOOL_MEMORY_PING];

// ── memory_search ─────────────────────────────────────────────────

/// Input schema for the `memory_search` MCP tool.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, Default)]
pub struct MemorySearchInput {
    /// Free-form natural-language query. Same shape as a chat prompt's
    /// retrieval query.
    pub query: String,
    /// Optional scope *restriction*. `"repo"` searches only memories
    /// scoped to this repository; `"workspace"` only the workspace
    /// store; `"global"` only the global store. When omitted, retrieval
    /// merges all three via multi-scope vector search, not a
    /// narrow→wide cascade. `"module"` and `"run"` need per-file /
    /// per-run context the MCP surface does not carry and produce an
    /// invalid_params error, as do unknown values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_hint: Option<String>,
    /// Maximum results. Server clamps to [1, 20] to protect token
    /// budget in the calling subprocess.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Tier C / C1.6: lifecycle-class filter. One of `"record"`
    /// (default), `"history"`, `"summary"`, or `"any"`. Records are
    /// the workhorse facts; History is the immutable raw transcript
    /// log (audit data, not normally injected); Summaries are the
    /// session consolidator's output. Subprocess agents should default
    /// to `record` and only opt into `history` or `any` for
    /// audit/forensic queries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

/// A single `memory_search` result row. Field set is the minimum
/// subprocess agents need to decide whether to quote the memory in
/// their next tool call.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct MemorySearchResult {
    pub id: i64,
    pub scope: String,
    #[serde(rename = "type")]
    pub memory_type: String,
    pub text: String,
    pub importance: f32,
    pub trust: f32,
    /// Short ref (first 8 hex characters of the content hash), the id a
    /// `<turn_annotations>` flag names in `supersedes`.
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    pub memory_ref: Option<String>,
    /// When the memory was written (`YYYY-MM-DD`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct MemorySearchOutput {
    pub results: Vec<MemorySearchResult>,
}

// ── blast_radius ──────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, Default)]
pub struct BlastRadiusInput {
    /// One or more seed paths (repo-relative). Empty inputs are an
    /// error. An absolute path selects the workspace folder that contains
    /// it; all paths must come from one folder.
    pub paths: Vec<String>,
    /// Graph traversal depth. Clamped to [1, 5]. Defaults to 2 —
    /// matches the chat-path default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth: Option<u32>,
    /// Relation mode: `"all"` (default), `"impact"`, `"callers"`,
    /// `"tests"`, or `"implementations"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Maximum ranked dependent rows. Defaults to 40; values above 200
    /// clamp to 200; 0 returns no dependents. Changed-file and test-gap
    /// rows are always returned and never count against the limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// "dependents" (default): files that use the seeds; "dependencies":
    /// files the seeds use; "both".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<String>,
}

/// One `blast_radius` row. `relation` is set only on the seed rows
/// (`"changed"`) and the test-gap rows (`"test_gap"`); ranked rows carry
/// the requested mode and direction once, on [`BlastRadiusOutput`], plus
/// their own `depth` and `via`. Seed and test-gap rows carry neither.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct BlastRadiusRelation {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relation: Option<String>,
    /// Populated when the Tier D1 NodeDoc schema lands; empty today.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,
    /// C4: mode-weighted personalized PageRank score for this file,
    /// rounded to 3 decimals after ranking. Higher = more relevant for the
    /// requested `mode`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
    /// C3: HippoRAG-style file-level node specificity in [0.0, 1.0],
    /// rounded to 3 decimals. 1.0 = domain-specific, ~0.0 = stop-symbol
    /// heavy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub specificity: Option<f64>,
    /// Hops from the nearest seed; ranked rows only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth: Option<u32>,
    /// The edge that reached this file: "<Kind> <source> -> <target>
    /// L<line>", line in the referencing file. The side in this row's file
    /// is the bare symbol name, the other side a folder-relative
    /// qualified name. Ranked rows only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct BlastRadiusOutput {
    /// Normalized relation mode the dependents were ranked under.
    pub mode: String,
    /// Normalized walk direction: `dependents`, `dependencies` or `both`.
    pub direction: String,
    /// Changed rows, then ranked dependents (best first), then test gaps.
    pub nodes: Vec<BlastRadiusRelation>,
    /// Ranked dependents omitted by `limit`.
    pub not_shown: usize,
    /// True exactly when `not_shown > 0`.
    pub truncated: bool,
}

pub const BLAST_RADIUS_DEFAULT_LIMIT: u32 = 40;
pub const BLAST_RADIUS_MAX_LIMIT: u32 = 200;

/// Resolve `blast_radius.limit`: absent → 40, above 200 → 200, 0 stays 0.
pub fn clamp_blast_limit(limit: Option<u32>) -> usize {
    limit
        .unwrap_or(BLAST_RADIUS_DEFAULT_LIMIT)
        .min(BLAST_RADIUS_MAX_LIMIT) as usize
}

// ── symbol_refs ───────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, Default)]
pub struct SymbolRefsInput {
    /// A symbol's qualified_name as node_doc returns it (`<path>::<name>`).
    /// An absolute `<path>` selects the workspace folder that contains it.
    pub qualified_name: String,
    /// `"callers"`, `"callees"` or `"both"` (default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<String>,
    /// Maximum rows. Defaults to 40; values above 200 clamp to 200; 0
    /// returns none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// One `symbol_refs` row: a symbol one reference away.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct SymbolRef {
    /// `"caller"` or `"callee"`.
    pub role: String,
    /// The other symbol; a file path when the reference sits at file top
    /// level or targets a module.
    pub qualified_name: String,
    /// File of `qualified_name`.
    pub path: String,
    /// 1-based: the call site (callers) or the definition (callees); null
    /// when unknown.
    #[serde(default)]
    pub line: Option<u32>,
    /// `Calls`, `Imports` or `Implements`.
    pub kind: String,
    /// True when the caller is test code (a test file or a Rust test
    /// function).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub test: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct SymbolRefsOutput {
    /// The symbol asked about.
    pub qualified_name: String,
    /// Callers first, then callees.
    pub refs: Vec<SymbolRef>,
    /// Rows omitted by `limit`.
    pub not_shown: usize,
    /// True exactly when `not_shown > 0`.
    pub truncated: bool,
}

pub const SYMBOL_REFS_DEFAULT_LIMIT: u32 = 40;
pub const SYMBOL_REFS_MAX_LIMIT: u32 = 200;

/// Resolve `symbol_refs.limit`: absent → 40, above 200 → 200, 0 stays 0.
pub fn clamp_symbol_refs_limit(limit: Option<u32>) -> usize {
    limit
        .unwrap_or(SYMBOL_REFS_DEFAULT_LIMIT)
        .min(SYMBOL_REFS_MAX_LIMIT) as usize
}

// ── node_doc ──────────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, Default)]
pub struct NodeDocInput {
    pub path: String,
}

/// One symbol entry returned by `node_doc`.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct NodeDocSymbol {
    pub qualified_name: String,
    /// Enriched signature. Omitted when it would only repeat the symbol
    /// name (the last `::` segment of `qualified_name`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    /// 1-based start line, or null when the graph has none for this node.
    #[serde(default)]
    pub line: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc_snippet: Option<String>,
}

/// Node documentation for one file. `symbols` carries stable
/// `qualified_name` values for chaining to `symbol_doc`.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct NodeDoc {
    pub path: String,
    /// File-level graph key (same as `path` for File nodes).
    pub qualified_name: String,
    #[serde(default)]
    pub symbols: Vec<NodeDocSymbol>,
    #[serde(default)]
    pub purpose: String,
    #[serde(default)]
    pub summary: String,
    /// Set only when `symbols` is empty: why, from the graph's persisted
    /// extraction status. One of the `repo_map::extraction` outcome names
    /// (`no_definitions`, `parse_size_excluded`, `generated_excluded`, …),
    /// `unknown` (indexed before statuses were recorded) or `not_indexed`
    /// (not in the graph). Never inferred from the file on disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Set only when `symbols` is empty: a short factual reading of `status`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// `status` and `note` for an empty `node_doc` result. `outcome` is the
/// persisted extraction outcome of the path, if any; `has_file_node` says
/// whether the graph holds the path at all.
pub fn node_doc_empty_status(outcome: Option<&str>, has_file_node: bool) -> (String, String) {
    use crate::repo_map::extraction::{ExtractionOutcome as O, MAX_FILE_BYTES, MAX_PARSE_BYTES};
    let Some(raw) = outcome else {
        return if has_file_node {
            (
                "unknown".into(),
                "indexed before extraction status was recorded; rebuild the graph \
                 (gaviero-cli --graph) to learn why it has no symbols"
                    .into(),
            )
        } else {
            (
                "not_indexed".into(),
                "not in the code graph: not a supported source file, excluded, or absent".into(),
            )
        };
    };
    let note = match O::parse(raw) {
        Some(O::Symbols) => {
            "extraction recorded symbols but none are stored; rebuild the graph".to_string()
        }
        Some(O::NoDefinitions) => "parsed; the file defines no symbols".to_string(),
        Some(O::UnsupportedGrammar) => "no tree-sitter grammar for this file type".to_string(),
        Some(O::LanguageSetupFailed) => "the grammar for this file type failed to load".to_string(),
        Some(O::ParseTimeout) => "the parse exceeded the 2 s limit".to_string(),
        Some(O::ParseFailed) => "the parser returned no syntax tree".to_string(),
        Some(O::ReadFailed) => "the file could not be read as UTF-8 text".to_string(),
        Some(O::ReadSizeExcluded) => format!("over the {MAX_FILE_BYTES}-byte read limit; not read"),
        Some(O::ParseSizeExcluded) => {
            format!("over the {MAX_PARSE_BYTES}-byte parse limit; symbols not extracted")
        }
        Some(O::GeneratedExcluded) => {
            "generated source (@generated header); symbols not extracted".to_string()
        }
        None => format!("unrecognised extraction status {raw:?}"),
    };
    (raw.to_string(), note)
}

/// A stored 0-based start line as a 1-based `node_doc` line. Missing,
/// negative, or unrepresentable values give `None`, never a made-up line.
pub fn one_based_line(line_start: Option<i64>) -> Option<u32> {
    line_start
        .and_then(|l| u32::try_from(l).ok())
        .and_then(|l| l.checked_add(1))
}

// ── repo_outline ──────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, Default)]
pub struct RepoOutlineInput {
    /// Seed paths for personalized PageRank (repo-relative, glob-aware
    /// — same matching as agent `owned_paths`). Omitted, empty, or `.`
    /// means no personalization: a global ranking of the whole workspace
    /// in which no file is `OWN`. An absolute path selects the workspace
    /// folder that contains it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed_paths: Option<Vec<String>>,
    /// Token budget for the outline. Server clamps to [100, 8000];
    /// default 2000 to protect the calling subprocess's token budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_cap: Option<u32>,
    /// Edge-weight intent: `"all"` (default), `"impact"`, `"callers"`,
    /// `"tests"`, or `"implementations"` — mirrors `blast_radius.mode`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
}

/// One ranked outline entry. `rendered` is byte-compatible with the
/// corresponding line of the turn-1 `<repo_outline>` injection and already
/// carries the path and a two-decimal specificity; the list order is the
/// rank.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct RepoOutlineEntry {
    pub rendered: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct RepoOutlineOutput {
    pub entries: Vec<RepoOutlineEntry>,
    /// Estimated tokens of this whole response as compact JSON, this field
    /// included (`ceil(bytes / 4)`, see `mcp::payload`). Always ≤ the
    /// effective token cap. Not a count of MCP envelope, pretty-printing or
    /// model tokens.
    pub token_estimate: u32,
}

pub const REPO_OUTLINE_MIN_TOKEN_CAP: u32 = 100;
pub const REPO_OUTLINE_MAX_TOKEN_CAP: u32 = 8000;
pub const REPO_OUTLINE_DEFAULT_TOKEN_CAP: u32 = 2000;

/// Clamp `repo_outline.token_cap` to [100, 8000] (default 2000).
pub fn clamp_repo_outline_token_cap(cap: Option<u32>) -> u32 {
    cap.unwrap_or(REPO_OUTLINE_DEFAULT_TOKEN_CAP)
        .clamp(REPO_OUTLINE_MIN_TOKEN_CAP, REPO_OUTLINE_MAX_TOKEN_CAP)
}

// ── memory_get ────────────────────────────────────────────────────

/// Input schema for `memory_get`. `scope` is required because a bare
/// id is ambiguous across the physical DBs (independent rowid spaces —
/// the BUG-1 root cause); pass the `scope` string a `memory_search`
/// result carries.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, Default)]
pub struct MemoryGetInput {
    /// Row id from a `memory_search` result.
    pub id: i64,
    /// Owning scope, as returned by `memory_search`: `"global"` |
    /// `"workspace"` | `"run"` | `"repo"` | `"module"` (repo and module
    /// mean this workspace root's folder).
    pub scope: String,
}

/// Full memory row for one `memory_search` hit.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct MemoryGetRow {
    pub id: i64,
    pub scope: String,
    /// Lifecycle class: `record` | `history` | `summary`.
    pub kind: String,
    #[serde(rename = "type")]
    pub memory_type: String,
    pub text: String,
    pub importance: f32,
    pub trust: f32,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    pub access_count: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accessed_at: Option<String>,
    /// Write origin, e.g. `llm_annotated`.
    pub source: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_turn: Option<String>,
}

/// `memory` is `None` on an id/scope miss — a miss is an empty result,
/// not an error.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct MemoryGetOutput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<MemoryGetRow>,
}

// ── memory_ping ───────────────────────────────────────────────────

/// Input schema for `memory_ping`. Nested reach probes call this with
/// a run-scoped `nonce` and a nesting `depth` (0 = top-level session).
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, Default)]
pub struct MemoryPingInput {
    /// Opaque probe nonce. Verdicts count only matching ledger rows.
    pub nonce: String,
    /// Nesting depth: `0` for the parent session, `1` for a subagent.
    pub depth: u8,
}

/// Output of `memory_ping`. `receipt` is derived by the server so a
/// nested agent that *claims* a ping cannot fake a verified nested hit.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct MemoryPingOutput {
    pub receipt: String,
    pub depth: u8,
    pub workspace_id: String,
}

// ── memory_flag ───────────────────────────────────────────────────

/// Input schema for `memory_flag`. `scope` is required for the same
/// reason as [`MemoryGetInput`]: a bare id is ambiguous across the
/// physical DBs (independent rowid spaces — the BUG-1 root cause).
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, Default)]
pub struct MemoryFlagInput {
    /// Row id from a `memory_search` result.
    pub id: i64,
    /// Owning scope, as returned by `memory_search`: `"global"` |
    /// `"workspace"` | `"run"` | `"repo"` | `"module"` (repo and module
    /// mean this workspace root's folder).
    pub scope: String,
    /// Why the memory is wrong or stale. Recorded verbatim in the audit
    /// row so a human can reverse the demotion by hand.
    pub reason: String,
}

/// Outcome of a `memory_flag` call. `accepted: false` is a *successful*
/// call that declined to mutate — user-authored and History rows are not
/// agent-flaggable — not a protocol error.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct MemoryFlagOutput {
    pub accepted: bool,
    pub detail: String,
}

// ── symbol_search / symbol_doc (S2.3 / PR-3) ─────────────────────

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, Default)]
pub struct SymbolSearchInput {
    /// Natural-language query over symbol signatures + docs.
    pub query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct SymbolSearchHit {
    pub qualified_name: String,
    pub file_path: String,
    pub signature: String,
    pub score: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc_snippet: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct SymbolSearchOutput {
    pub results: Vec<SymbolSearchHit>,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, Default)]
pub struct SymbolDocInput {
    /// Graph `qualified_name` (`{path}::{symbol}`), e.g. from `symbol_search`.
    pub qualified_name: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct SymbolDocImpl {
    pub qualified_name: String,
    pub signature: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc_snippet: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct SymbolDocOutput {
    pub qualified_name: String,
    pub file_path: String,
    pub signature: String,
    pub bounds: String,
    pub doc: String,
    pub role_summary: String,
    /// Trait impls linked via `Implements` edges (when `qualified_name` is a trait).
    #[serde(default)]
    pub implementations: Vec<SymbolDocImpl>,
}

pub const SYMBOL_SEARCH_MIN_LIMIT: usize = 1;
pub const SYMBOL_SEARCH_MAX_LIMIT: usize = 20;
pub const SYMBOL_SEARCH_DEFAULT_LIMIT: usize = 5;
pub const SYMBOL_DOC_SNIPPET_MAX_CHARS: usize = 480;

/// Clamp `symbol_search.limit` to [1, 20].
pub fn clamp_symbol_search_limit(limit: Option<u32>) -> usize {
    let n = limit.unwrap_or(SYMBOL_SEARCH_DEFAULT_LIMIT as u32) as usize;
    n.clamp(SYMBOL_SEARCH_MIN_LIMIT, SYMBOL_SEARCH_MAX_LIMIT)
}

pub fn truncate_symbol_snippet(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push('…');
    out
}

/// Clamp `memory_search.limit` to the server-enforced range. Plan
/// §A5 calls for <100ms latency on a populated DB; capping at 20 keeps
/// subprocess token budget tight.
pub const MEMORY_SEARCH_MIN_LIMIT: usize = 1;
pub const MEMORY_SEARCH_MAX_LIMIT: usize = 20;
pub const MEMORY_SEARCH_DEFAULT_LIMIT: usize = 5;

/// Clamp helper shared by the server handler.
pub fn clamp_memory_search_limit(limit: Option<u32>) -> usize {
    let n = limit.unwrap_or(MEMORY_SEARCH_DEFAULT_LIMIT as u32) as usize;
    n.clamp(MEMORY_SEARCH_MIN_LIMIT, MEMORY_SEARCH_MAX_LIMIT)
}

/// Clamp `blast_radius.depth` to [1, 5].
pub fn clamp_blast_depth(depth: Option<u32>) -> u32 {
    depth.unwrap_or(2).clamp(1, 5)
}

/// C1.6: resolve the optional `memory_search.kind` parameter to a
/// concrete filter. Returns:
/// - `Ok(Some(MemoryKind))` to filter by exactly that kind (the
///   common case — `"record"` is the documented default and the
///   strongly-recommended choice).
/// - `Ok(None)` for `"any"` (explicit unfiltered cross-kind search).
/// - `Err(...)` for unknown values so subprocess agents see a clear
///   error rather than silently falling through to the default.
pub fn resolve_memory_search_kind(
    kind: Option<&str>,
) -> std::result::Result<Option<crate::memory::MemoryKind>, String> {
    use std::str::FromStr;
    match kind {
        None | Some("record") => Ok(Some(crate::memory::MemoryKind::Record)),
        Some("any") => Ok(None),
        Some(other) => crate::memory::MemoryKind::from_str(other)
            .map(Some)
            .map_err(|e| {
                format!(
                    "memory_search.kind: unknown value {other:?}; expected \
                     'record' | 'history' | 'summary' | 'any' ({e})"
                )
            }),
    }
}

/// C1.6: default kind constant for documentation / tests.
pub const MEMORY_SEARCH_DEFAULT_KIND: &str = "record";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_search_limit_clamps() {
        assert_eq!(clamp_memory_search_limit(None), MEMORY_SEARCH_DEFAULT_LIMIT);
        assert_eq!(clamp_memory_search_limit(Some(0)), MEMORY_SEARCH_MIN_LIMIT);
        assert_eq!(
            clamp_memory_search_limit(Some(999)),
            MEMORY_SEARCH_MAX_LIMIT
        );
    }

    #[test]
    fn blast_depth_defaults_and_clamps() {
        assert_eq!(clamp_blast_depth(None), 2);
        assert_eq!(clamp_blast_depth(Some(0)), 1);
        assert_eq!(clamp_blast_depth(Some(99)), 5);
    }

    #[test]
    fn one_based_line_converts_or_gives_none() {
        assert_eq!(one_based_line(Some(0)), Some(1));
        assert_eq!(one_based_line(Some(41)), Some(42));
        assert_eq!(one_based_line(None), None);
        assert_eq!(one_based_line(Some(-1)), None);
        assert_eq!(one_based_line(Some(i64::MAX)), None);
        assert_eq!(one_based_line(Some(u32::MAX as i64)), None, "no wrap on +1");
        assert_eq!(one_based_line(Some(u32::MAX as i64 - 1)), Some(u32::MAX));
    }

    #[test]
    fn node_doc_symbol_serializes_compactly() {
        let sym = NodeDocSymbol {
            qualified_name: "src/a.rs::f".into(),
            signature: None,
            line: None,
            doc_snippet: None,
        };
        assert_eq!(
            serde_json::to_string(&sym).unwrap(),
            r#"{"qualified_name":"src/a.rs::f","line":null}"#
        );
    }

    #[test]
    fn blast_limit_defaults_clamps_and_keeps_zero() {
        assert_eq!(clamp_blast_limit(None), 40);
        assert_eq!(clamp_blast_limit(Some(0)), 0);
        assert_eq!(clamp_blast_limit(Some(41)), 41);
        assert_eq!(clamp_blast_limit(Some(200)), 200);
        assert_eq!(clamp_blast_limit(Some(201)), 200);
        assert_eq!(clamp_blast_limit(Some(u32::MAX)), 200);
    }

    #[test]
    fn blast_limit_decoding_rejects_non_u32_values() {
        let ok = |s: &str| serde_json::from_str::<BlastRadiusInput>(s).map(|i| i.limit);
        assert_eq!(ok(r#"{"paths":["a"]}"#).unwrap(), None);
        assert_eq!(ok(r#"{"paths":["a"],"limit":null}"#).unwrap(), None);
        assert_eq!(ok(r#"{"paths":["a"],"limit":7}"#).unwrap(), Some(7));
        for bad in [
            r#"{"paths":["a"],"limit":-1}"#,
            r#"{"paths":["a"],"limit":1.5}"#,
            r#"{"paths":["a"],"limit":"10"}"#,
            r#"{"paths":["a"],"limit":4294967296}"#,
        ] {
            assert!(ok(bad).is_err(), "{bad} must fail decoding");
        }
    }

    #[test]
    fn memory_search_input_parses_from_minimal_json() {
        let input: MemorySearchInput = serde_json::from_str(r#"{"query":"foo"}"#).unwrap();
        assert_eq!(input.query, "foo");
        assert!(input.scope_hint.is_none());
        assert!(input.limit.is_none());
        // C1.6: kind defaults to None on the wire (resolver maps it
        // to Record at call time).
        assert!(input.kind.is_none());
    }

    #[test]
    fn memory_search_input_round_trips_kind_field() {
        let input: MemorySearchInput =
            serde_json::from_str(r#"{"query":"foo","kind":"history"}"#).unwrap();
        assert_eq!(input.kind.as_deref(), Some("history"));
    }

    /// C1.6: the resolver defines the contract for memory_search.kind:
    /// missing or "record" → Record; "history"/"summary" → that kind;
    /// "any" → no filter; unknown → loud error.
    #[test]
    fn resolve_memory_search_kind_default_is_record() {
        use crate::memory::MemoryKind;
        assert_eq!(
            resolve_memory_search_kind(None).unwrap(),
            Some(MemoryKind::Record)
        );
        assert_eq!(
            resolve_memory_search_kind(Some("record")).unwrap(),
            Some(MemoryKind::Record)
        );
    }

    #[test]
    fn resolve_memory_search_kind_explicit_kinds() {
        use crate::memory::MemoryKind;
        assert_eq!(
            resolve_memory_search_kind(Some("history")).unwrap(),
            Some(MemoryKind::History)
        );
        assert_eq!(
            resolve_memory_search_kind(Some("summary")).unwrap(),
            Some(MemoryKind::Summary)
        );
    }

    #[test]
    fn resolve_memory_search_kind_any_returns_no_filter() {
        assert_eq!(resolve_memory_search_kind(Some("any")).unwrap(), None);
    }

    #[test]
    fn resolve_memory_search_kind_rejects_unknown() {
        let err = resolve_memory_search_kind(Some("episode")).unwrap_err();
        assert!(err.contains("episode"), "{err}");
        assert!(err.contains("expected"), "{err}");
    }

    #[test]
    fn tool_names_are_stable() {
        assert_eq!(TOOL_MEMORY_SEARCH, "memory_search");
        assert_eq!(TOOL_BLAST_RADIUS, "blast_radius");
        assert_eq!(TOOL_NODE_DOC, "node_doc");
        assert_eq!(TOOL_SYMBOL_REFS, "symbol_refs");
        assert_eq!(TOOL_SYMBOL_SEARCH, "symbol_search");
        assert_eq!(TOOL_SYMBOL_DOC, "symbol_doc");
        assert_eq!(TOOL_REPO_OUTLINE, "repo_outline");
        assert_eq!(TOOL_MEMORY_GET, "memory_get");
        assert_eq!(TOOL_MEMORY_FLAG, "memory_flag");
        assert_eq!(TOOL_MEMORY_PING, "memory_ping");
        assert_eq!(ALL_MCP_TOOLS.len(), 10);
        assert_eq!(clamp_symbol_refs_limit(None), 40);
        assert_eq!(clamp_symbol_refs_limit(Some(500)), 200);
        assert_eq!(clamp_symbol_refs_limit(Some(0)), 0);
        assert_eq!(
            LEAN_EXPOSED_TOOLS,
            [TOOL_MEMORY_SEARCH, TOOL_MEMORY_GET, TOOL_MEMORY_PING]
        );
        // C1.6: documented default kind is record.
        assert_eq!(MEMORY_SEARCH_DEFAULT_KIND, "record");
    }

    #[test]
    fn repo_outline_token_cap_clamps() {
        assert_eq!(
            clamp_repo_outline_token_cap(None),
            REPO_OUTLINE_DEFAULT_TOKEN_CAP
        );
        assert_eq!(
            clamp_repo_outline_token_cap(Some(1)),
            REPO_OUTLINE_MIN_TOKEN_CAP
        );
        assert_eq!(
            clamp_repo_outline_token_cap(Some(999_999)),
            REPO_OUTLINE_MAX_TOKEN_CAP
        );
    }

    #[test]
    fn symbol_search_limit_clamps() {
        assert_eq!(clamp_symbol_search_limit(None), SYMBOL_SEARCH_DEFAULT_LIMIT);
        assert_eq!(clamp_symbol_search_limit(Some(0)), SYMBOL_SEARCH_MIN_LIMIT);
        assert_eq!(clamp_symbol_search_limit(Some(99)), SYMBOL_SEARCH_MAX_LIMIT);
    }
}
