//! In-process MCP server task (Tier A / A5).
//!
//! Listens on the workspace's [`McpEndpoint`] — a Unix domain socket
//! in the per-user runtime dir (`$XDG_RUNTIME_DIR/gaviero/mcp-<hash>.sock`)
//! on Unix, a `\\.\pipe\gaviero-…` named pipe on Windows. Each shim connection is a single MCP session
//! speaking JSON-RPC 2.0 over `AsyncRead + AsyncWrite` — rmcp handles
//! framing, initialize, and tools/list. Gaviero owns only the eleven
//! tool handlers below.
//!
//! **The invariant this module enforces is #11: every write goes
//! through the Tier S2 writer task.** The enforcement at this boundary
//! is that the server holds `Arc<MemoryStores>` for search and a
//! `RepoMap`-backed graph accessor for `blast_radius`, but never a
//! [`crate::memory::WriterHandle`] — there is no code path from here to
//! `store_scoped`. Rejected `memory_store` / `memory_update` /
//! `memory_delete` tools remain unimplementable by construction.
//!
//! Nine of the ten routed tools are strictly read-only. `memory_ping` writes
//! only to an in-memory [`super::probe::ProbeLedger`]. `memory_flag` is
//! write-adjacent: it emits a signal through
//! [`super::signal::MemorySignalSink`] — a narrow trait object, not the
//! writer handle — which the writer task turns into a trust demotion
//! plus an audit row. It creates and deletes nothing. See
//! `mcp/mod.rs`'s header for why read-only is a default posture rather
//! than a hard constraint.
//!
//! The eleventh tool, `ask_user_question` ([`super::ask`]), is outside the
//! router: it exists only on a loopback-HTTP connection that names a chat
//! conversation, and it writes nothing at all.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use rmcp::ServiceExt;
use rmcp::handler::server::tool::ToolCallContext;
use rmcp::handler::server::tool::ToolRouter;
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::model::{CallToolRequestParams, Content, ListToolsResult};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler, tool, tool_handler, tool_router};

use crate::memory::{
    MemoryScope, MemoryStores, RerankConfig, Reranker, RetrievalConfig, retrieve_ranked_with_levels,
};
use crate::repo_map::store::BlastRadiusMode;

use super::observer::{McpCallLogEntry, McpToolCallObserver, NoopMcpObserver};
use super::probe::{PingRecord, ProbeLedger, ping_receipt};
use super::signal::{MemoryFlagRequest, MemorySignalSink};
use super::tools::{
    BlastRadiusInput, BlastRadiusOutput, BlastRadiusRelation, MemoryFlagInput, MemoryFlagOutput,
    MemoryGetInput, MemoryGetOutput, MemoryGetRow, MemoryPingInput, MemoryPingOutput,
    MemorySearchInput, MemorySearchOutput, MemorySearchResult, NodeDoc, NodeDocInput,
    NodeDocSymbol, RepoOutlineEntry, RepoOutlineInput, RepoOutlineOutput,
    SYMBOL_DOC_SNIPPET_MAX_CHARS, SymbolDocImpl, SymbolDocInput, SymbolDocOutput, SymbolRef,
    SymbolRefsInput, SymbolRefsOutput, SymbolSearchHit, SymbolSearchInput, SymbolSearchOutput,
    clamp_blast_depth, clamp_blast_limit, clamp_memory_search_limit, clamp_symbol_refs_limit,
    one_based_line,
    clamp_repo_outline_token_cap, clamp_symbol_search_limit, truncate_symbol_snippet,
};

/// Gaviero's MCP server. One instance lives per workspace; it
/// dispatches tool calls to the ten routed handlers below (nine
/// read-only plus write-adjacent `memory_flag`), and — on a connection
/// that names a chat conversation — to `ask_user_question` ([`super::ask`]).
///
/// `tool_router` is the rmcp-macro-generated dispatch table — see
/// `rmcp::handler::server::router::tool` for the shape.
#[derive(Clone)]
pub struct GavieroMcpServer {
    stores: Arc<MemoryStores>,
    workspace_root: PathBuf,
    /// Folder whose repo scope `memory_search` reaches. Defaults to
    /// `workspace_root`; differs when the host serves a run root below the
    /// folder that owns the workspace memory ([`Self::with_memory_root`]).
    memory_root: PathBuf,
    /// Code graph database for `workspace_root`. Defaults to
    /// `<workspace_root>/.gaviero/code_graph.db` ([`Self::with_graph_db_path`]).
    graph_db_path: PathBuf,
    observer: Arc<dyn McpToolCallObserver>,
    /// B3: retrieval-engine config shared with chat injection. Cloned
    /// per call so per-tool latency budgets stay independent.
    retrieval_cfg: RetrievalConfig,
    /// B2: rerank config + handle. `None` reranker → composite-only.
    rerank_cfg: RerankConfig,
    reranker: Option<Arc<dyn Reranker>>,
    /// C3: per-build specificity configuration applied to mode-weighted
    /// PageRank in the `blast_radius` handler. Defaults to enabled with
    /// the plan's recommended threshold; embedding apps can override
    /// via [`Self::with_specificity`] after construction.
    specificity: crate::repo_map::SpecificityConfig,
    /// C4: per-intent edge weight overrides resolved from
    /// `repoMap.edges.weights.<intent>`. Stored as one preset per
    /// mode so the handler avoids re-walking the settings cascade on
    /// every call. `None` means "use the plan defaults" — set via
    /// [`Self::with_edge_weights`] when the embedding app loads
    /// workspace settings.
    edge_weights: std::collections::HashMap<
        crate::repo_map::store::BlastRadiusMode,
        crate::repo_map::store::EdgeWeights,
    >,
    /// The live code graphs this server reads: one
    /// [`crate::repo_map::GraphService`] per workspace folder, shared with
    /// the host's prompt injection when the host installs them
    /// ([`Self::with_graph_services`]). Without that, a single-folder
    /// registry for `workspace_root` / `graph_db_path` / `graph_excludes` /
    /// `specificity` is created on first use; nothing watches it, so it is
    /// scanned once per process and refreshed only by
    /// [`Self::invalidate_graph_cache`]. Shared by per-connection clones.
    graph_services: Arc<std::sync::OnceLock<crate::repo_map::GraphServices>>,
    /// Extra exclude patterns (from `files.exclude`) for the fallback
    /// graph registry ([`Self::graph_services`]). Scratch dir names in
    /// `repo_map::builder::SKIP_DIRS` always apply; this list is the
    /// host's additional skip set.
    graph_excludes: Vec<String>,
    /// S2.3: when false, `symbol_search` / `symbol_doc` return a clear
    /// error directing the agent to run `--graph --enrich` first.
    symbol_enrichment_enabled: bool,
    /// G2 / OD-2: embedder for symbol-vector queries — the resolved
    /// `repoMap.embedder.model` (default `jina-code`). `None` =
    /// "inherit" (use the memory embedder). Built lazily on the first
    /// symbol call (model load is blocking and may download) and cached
    /// in `symbol_embedder`, shared across per-connection clones.
    symbol_embedder_name: Option<String>,
    symbol_embedder: Arc<tokio::sync::Mutex<Option<Arc<dyn crate::memory::Embedder>>>>,
    /// Option A: gaviero-level MCP permission policy (`mcp.permissions`),
    /// enforced server-side for this server's own tools. A tool the policy
    /// denies is rejected here regardless of how the calling provider was
    /// launched (authoritative even under Claude
    /// `--dangerously-skip-permissions`). Default (empty) allows all.
    permissions: super::McpPermissions,
    /// PUSH→PULL Phase 0: per-connection "first tool call seen" latch. Each
    /// accepted connection is one MCP session, so [`Self::clone_for_connection`]
    /// gives every connection a fresh latch; the first tool call on it stamps
    /// `first_tool_call_initiated = true` in the telemetry entry. Shared by
    /// `Arc` so any per-request clone rmcp makes still sees one latch per
    /// connection.
    first_tool_call_done: Arc<AtomicBool>,
    /// The one seam through which a tool call can cause a write: the
    /// `memory_flag` signal sink. Deliberately an
    /// `Arc<dyn MemorySignalSink>` and *not* a `WriterHandle` — the
    /// server cannot construct a write, pick a scope, or reach a store
    /// through it. `None` (the default, and the state of any server built
    /// without [`Self::with_signal_sink`]) makes `memory_flag` return a
    /// clear error rather than silently no-op.
    signal_sink: Option<Arc<dyn MemorySignalSink>>,
    /// The interactive seam: where `ask_user_question` parks a question.
    /// `None` (every server built without [`Self::with_user_question_sink`],
    /// including the CLI's and the shim's) means the tool is never listed and
    /// every call reports that no interactive host is attached — never a
    /// silent empty answer.
    ///
    /// Held as a trait object for the same reason as `signal_sink`: the server
    /// learns nothing about the TUI, only that a question has somewhere to go.
    user_questions: Option<Arc<dyn super::ask::UserQuestionSink>>,
    /// Optional in-memory ping ledger for `memory_ping`. Unattached
    /// servers still answer the tool; they just do not record.
    probe_ledger: Option<ProbeLedger>,
    /// Instant the server struct was built. Mixed into ping receipts so
    /// two probe runs cannot collide on the same nonce.
    started_at: chrono::DateTime<chrono::Utc>,
    /// `mcp.gavieroServer.exposedTools`. `None` lists the full router
    /// surface (tests / callers that skip the setting). `Some` is the
    /// allow-list; `memory_ping` is always listed unless permissions deny it.
    exposed_tools: Option<Vec<String>>,
    /// Bound on one `blast_radius` graph query ([`GRAPH_QUERY_TIMEOUT`]).
    graph_query_timeout: Duration,
    /// Test hooks: a pause inside the blast query before it starts work,
    /// and a count of blast queries that ran to completion.
    #[cfg(test)]
    blast_test_delay: Duration,
    #[cfg(test)]
    blast_completed: Arc<std::sync::atomic::AtomicUsize>,
    #[allow(dead_code)] // populated and dispatched via the `#[tool_router]` macro
    tool_router: ToolRouter<Self>,
}

/// Rewrite schemars' `Option<T>` idiom, `"type": [T, "null"]`, to the single
/// `"type": T` every vendor's function-calling schema accepts.
///
/// Gemini (Vertex AI) takes function parameters as an OpenAPI-subset `Schema`
/// whose `type` is one enum value; agy forwards MCP input schemas there, so a
/// type array arrives as "no type" and Vertex rejects the *whole* request
/// ("schema didn't specify the schema type field"). An optional property needs
/// no `null` — leaving it out already means "none" — so `null` is dropped;
/// a required one (or an array item, a `$defs` entry …) keeps it as OpenAPI's
/// `"nullable": true`. Arrays with more than one non-null type are left alone
/// (no single-type form exists).
fn single_type_schemas(schema: &mut serde_json::Value, keep_null: bool) {
    match schema {
        serde_json::Value::Object(object) => {
            collapse_type_array(object, keep_null);
            let required: Vec<String> = object
                .get("required")
                .and_then(|r| r.as_array())
                .map(|r| r.iter().filter_map(|n| n.as_str().map(str::to_owned)).collect())
                .unwrap_or_default();
            for (key, value) in object.iter_mut() {
                match (key.as_str(), value) {
                    ("properties", serde_json::Value::Object(properties)) => {
                        for (name, property) in properties.iter_mut() {
                            single_type_schemas(property, required.contains(name));
                        }
                    }
                    ("$defs" | "definitions", serde_json::Value::Object(defs)) => {
                        for def in defs.values_mut() {
                            single_type_schemas(def, true);
                        }
                    }
                    (_, value) => single_type_schemas(value, true),
                }
            }
        }
        serde_json::Value::Array(array) => {
            for value in array {
                single_type_schemas(value, true);
            }
        }
        _ => {}
    }
}

fn collapse_type_array(object: &mut serde_json::Map<String, serde_json::Value>, keep_null: bool) {
    let Some(serde_json::Value::Array(types)) = object.get("type") else {
        return;
    };
    let had_null = types.iter().any(|t| t.as_str() == Some("null"));
    let mut non_null = types.iter().filter(|t| t.as_str() != Some("null")).cloned();
    let (Some(single), None) = (non_null.next(), non_null.next()) else {
        return;
    };
    object.insert("type".into(), single);
    if had_null && keep_null {
        object.insert("nullable".into(), serde_json::Value::Bool(true));
    }
}

fn strip_schema_descriptions(schema: &mut serde_json::Value) {
    if let Some(object) = schema.as_object_mut() {
        object.remove("description");
        object.remove("title");
        for (key, value) in object {
            if matches!(key.as_str(), "properties" | "$defs" | "definitions") {
                if let Some(properties) = value.as_object_mut() {
                    for property in properties.values_mut() {
                        strip_schema_descriptions(property);
                    }
                }
            } else {
                strip_schema_descriptions(value);
            }
        }
    } else if let Some(array) = schema.as_array_mut() {
        for value in array {
            strip_schema_descriptions(value);
        }
    }
}

/// Bound for `blast_radius` so a stuck PageRank cannot hold the chat
/// spinner for the 10–20 minutes observed in `mcp_calls.ndjson`.
const GRAPH_QUERY_TIMEOUT: Duration = Duration::from_secs(12);

// ── repo_outline payload budget ──────────────────────────────────
//
// The cap bounds the whole compact JSON response, estimated as
// `ceil(bytes / 4)` (`super::payload`). Working in bytes: the response is
// `{"entries":[E1,E2,…],"token_estimate":N}`, so it costs the empty
// envelope plus each entry plus one comma per entry after the first. The
// ranker charges every entry `bytes(entry) + 1`, over-counting one comma,
// against `4·cap − bytes(envelope with N = cap)`. `token_estimate` never
// exceeds `cap`, so reserving `cap`'s digits is enough, and the total stays
// ≤ `4·cap − 1` bytes, i.e. ≤ `cap` estimated tokens.

/// Compact bytes of `{"entries":[],"token_estimate":<cap>}`.
fn outline_envelope_bytes(cap: u32) -> usize {
    super::payload::compact_json_len(&RepoOutlineOutput {
        entries: Vec::new(),
        token_estimate: cap,
    })
    .unwrap_or(usize::MAX)
}

/// Byte budget the ranker may spend on entries for `cap`.
fn outline_entry_budget_bytes(cap: u32) -> usize {
    (cap as usize * 4).saturating_sub(outline_envelope_bytes(cap))
}

/// Compact bytes of one `{"rendered":"…"}` entry plus its comma,
/// JSON escaping included.
fn outline_entry_cost_bytes(line: &str) -> usize {
    super::payload::compact_json_len(&RepoOutlineEntry {
        rendered: line.to_string(),
    })
    .map_or(usize::MAX, |b| b + 1)
}

/// Build the response with a self-consistent `token_estimate`: the
/// estimate of the payload that contains it. Adding digits can only grow
/// the estimate, so the fixpoint is reached in a few steps.
fn finish_outline(entries: Vec<RepoOutlineEntry>) -> RepoOutlineOutput {
    let mut out = RepoOutlineOutput {
        entries,
        token_estimate: 0,
    };
    for _ in 0..8 {
        let bytes = super::payload::compact_json_len(&out).unwrap_or(0);
        let estimate = super::payload::estimated_tokens(bytes) as u32;
        if estimate == out.token_estimate {
            break;
        }
        out.token_estimate = estimate;
    }
    out
}

/// Round a score for output, after ranking. Non-finite values have no
/// JSON form and are omitted.
fn round_score(x: f64) -> Option<f64> {
    x.is_finite().then(|| (x * 1000.0).round() / 1000.0)
}

/// Shape a blast-radius walk into the `blast_radius` response.
///
/// Changed rows come first (duplicate seeds collapsed, input order kept),
/// then at most `limit` reached files ranked by full-precision score
/// descending with path ascending as the tie-break, then the test gaps.
/// Scores are rounded only after ranking; NaN ranks last. `not_shown`
/// counts the ranked rows the limit dropped, never seed or test-gap rows.
/// Ranked rows carry their walk `depth` and witness edge (`via`).
fn format_blast_radius(
    seeds: &[String],
    steps: &[crate::repo_map::WalkStep],
    test_gaps: &[String],
    ranks: &std::collections::HashMap<String, (f64, f64)>,
    mode: BlastRadiusMode,
    direction: crate::repo_map::store::WalkDirection,
    limit: usize,
) -> BlastRadiusOutput {
    let lookup = |p: &str| ranks.get(p).copied().unwrap_or((0.0, 1.0));
    let row = |path: &str, relation: Option<&str>| {
        let (score, sp) = lookup(path);
        BlastRadiusRelation {
            path: path.to_string(),
            relation: relation.map(str::to_string),
            purpose: None,
            score: round_score(score),
            specificity: round_score(sp),
            depth: None,
            via: None,
        }
    };

    let mut seen = std::collections::HashSet::new();
    let seed_rows: Vec<&str> = seeds
        .iter()
        .map(String::as_str)
        .filter(|p| seen.insert(*p))
        .collect();

    let mut reached: Vec<(&crate::repo_map::WalkStep, f64)> = steps
        .iter()
        .filter(|s| seen.insert(s.file.as_str()))
        .map(|s| {
            let score = lookup(&s.file).0;
            (s, if score.is_nan() { f64::NEG_INFINITY } else { score })
        })
        .collect();
    reached.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.file.cmp(&b.0.file)));
    let not_shown = reached.len().saturating_sub(limit);
    reached.truncate(limit);

    let mut gaps_seen = std::collections::HashSet::new();
    let mut nodes: Vec<BlastRadiusRelation> = seed_rows.iter().map(|p| row(p, Some("changed"))).collect();
    nodes.extend(reached.iter().map(|(step, _)| BlastRadiusRelation {
        depth: Some(step.depth as u32),
        via: Some(format_via(&step.via, &step.file)),
        ..row(&step.file, None)
    }));
    nodes.extend(
        test_gaps
            .iter()
            .filter(|p| gaps_seen.insert(p.as_str()))
            .map(|p| row(p, Some("test_gap"))),
    );

    BlastRadiusOutput {
        mode: mode.as_str().to_string(),
        direction: direction.as_str().to_string(),
        nodes,
        not_shown,
        truncated: not_shown > 0,
    }
}

/// `blast_radius`'s `via`: `"<Kind> <source> -> <target> L<line>"`, the
/// line 1-based in the referencing file. A side whose file is `row_file`
/// shows the bare symbol name (`"<file>"` for a file-level reference),
/// the other side its full qualified name.
fn format_via(w: &crate::repo_map::store::FileEdgeWitness, row_file: &str) -> String {
    let side = |qn: &str, file: &str| {
        if file == row_file {
            match qn.strip_prefix(file).and_then(|r| r.strip_prefix("::")) {
                Some(name) => name.to_string(),
                None => qn.to_string(),
            }
        } else {
            qn.to_string()
        }
    };
    format!(
        "{} {} -> {} L{}",
        w.kind.as_str(),
        side(&w.source_qn, &w.source_file),
        side(&w.target_qn, &w.target_file),
        w.line + 1
    )
}

/// A folder root as shown in tool output: `/`-separated, no trailing `/`.
fn display_root(service: &crate::repo_map::GraphService) -> String {
    service
        .root()
        .to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_string()
}

#[tool_router]
impl GavieroMcpServer {
    pub fn new(
        stores: Arc<MemoryStores>,
        workspace_root: PathBuf,
        observer: Arc<dyn McpToolCallObserver>,
        retrieval_cfg: RetrievalConfig,
        rerank_cfg: RerankConfig,
        reranker: Option<Arc<dyn Reranker>>,
    ) -> Self {
        Self {
            stores,
            memory_root: workspace_root.clone(),
            graph_db_path: crate::repo_map::graph_builder::graph_db_path(&workspace_root),
            workspace_root,
            observer,
            retrieval_cfg,
            rerank_cfg,
            reranker,
            specificity: crate::repo_map::SpecificityConfig::default(),
            edge_weights: std::collections::HashMap::new(),
            graph_services: Arc::new(std::sync::OnceLock::new()),
            graph_excludes: Vec::new(),
            symbol_enrichment_enabled: false,
            symbol_embedder_name: None,
            symbol_embedder: Arc::new(tokio::sync::Mutex::new(None)),
            permissions: super::McpPermissions::default(),
            first_tool_call_done: Arc::new(AtomicBool::new(false)),
            signal_sink: None,
            user_questions: None,
            probe_ledger: None,
            started_at: chrono::Utc::now(),
            exposed_tools: None,
            graph_query_timeout: GRAPH_QUERY_TIMEOUT,
            #[cfg(test)]
            blast_test_delay: Duration::ZERO,
            #[cfg(test)]
            blast_completed: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            tool_router: Self::tool_router(),
        }
    }

    /// Override the `blast_radius` query bound (default 12 s).
    pub fn with_graph_query_timeout(mut self, timeout: Duration) -> Self {
        self.graph_query_timeout = timeout;
        self
    }

    /// Clone the server for a freshly accepted connection, giving it its own
    /// first-tool-call latch while sharing the warm state (`graph_services`,
    /// reranker) via `Arc`. Each shim connection is one MCP session, so the
    /// latch is per-session rather than process-global.
    pub(crate) fn clone_for_connection(&self) -> Self {
        let mut s = self.clone();
        s.first_tool_call_done = Arc::new(AtomicBool::new(false));
        s
    }

    /// Build and dispatch one tool-call telemetry entry, stamping the
    /// per-connection first-call latch. `session_id` / `turn` are not yet
    /// wired (the shim passes no session identity), so they ride as `None`.
    fn emit_tool_call(
        &self,
        tool_name: &str,
        input: serde_json::Value,
        output: serde_json::Value,
        started: Instant,
        error: Option<String>,
    ) {
        let first = !self.first_tool_call_done.swap(true, Ordering::Relaxed);
        self.observer.on_tool_call(&McpCallLogEntry {
            tool_name: tool_name.to_string(),
            input,
            output,
            duration: started.elapsed(),
            error,
            first_tool_call_initiated: first,
            session_id: None,
            turn: None,
        });
    }

    /// Install the gaviero-level MCP permission policy. Denied tools are
    /// omitted from `tools/list` and rejected on call.
    pub fn with_permissions(mut self, permissions: super::McpPermissions) -> Self {
        self.permissions = permissions;
        self
    }

    /// Restrict `tools/list` to this allow-list. `memory_ping` is still
    /// listed even when omitted here. `mcp.permissions` denies hide tools
    /// from the list as well.
    pub fn with_exposed_tools(mut self, tools: Vec<String>) -> Self {
        self.exposed_tools = Some(tools);
        self
    }

    /// Names currently advertised on `tools/list`.
    pub fn listed_tool_names(&self) -> Vec<String> {
        self.listed_tools()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect()
    }

    fn listed_tools(&self) -> Vec<rmcp::model::Tool> {
        self.tool_router
            .list_all()
            .into_iter()
            .filter(|t| self.tool_is_listed(t.name.as_ref()))
            .map(|mut tool| {
                let mut schema = serde_json::Value::Object((*tool.input_schema).clone());
                strip_schema_descriptions(&mut schema);
                single_type_schemas(&mut schema, true);
                tool.input_schema = Arc::new(schema.as_object().expect("schema object").clone());
                if let Some(output) = &tool.output_schema {
                    let mut schema = serde_json::Value::Object((**output).clone());
                    strip_schema_descriptions(&mut schema);
                    tool.output_schema =
                        Some(Arc::new(schema.as_object().expect("schema object").clone()));
                }
                tool
            })
            .collect()
    }

    fn tool_is_listed(&self, tool: &str) -> bool {
        if !self.symbol_enrichment_enabled && matches!(tool, "symbol_search" | "symbol_doc") {
            return false;
        }
        if !self.permissions.tool_allowed("gaviero", tool) {
            return false;
        }
        if tool == super::tools::TOOL_MEMORY_PING {
            return true;
        }
        match &self.exposed_tools {
            None => true,
            Some(list) => list.iter().any(|t| t == tool),
        }
    }

    /// Reject a call when the permission policy, the exposed-tool
    /// allow-list, or the enrichment gate hides the tool.
    fn ensure_tool_allowed(&self, tool: &str) -> Result<(), ErrorData> {
        if self.tool_is_listed(tool) {
            Ok(())
        } else {
            Err(ErrorData::invalid_request(
                format!(
                    "gaviero MCP tool {tool:?} is disabled (mcp.permissions, \
                     mcp.gavieroServer.exposedTools, or repoMap.symbolEnrichment.enabled)"
                ),
                None,
            ))
        }
    }

    /// The chat conversation that owns this request, if the connection names
    /// one.
    ///
    /// Only a streamable-HTTP request carries [`super::ask::CONVERSATION_HEADER`]:
    /// rmcp inserts the request's `http::request::Parts` into the handler
    /// context (`transport/streamable_http_server/tower.rs`), and it is cloned
    /// into `RequestContext.extensions` (`service/server.rs`). stdio, the named
    /// pipe and the shim therefore never have one — and never see the tool.
    ///
    /// Takes the `Parts` rather than the context so the gate is testable:
    /// `RequestContext` cannot be built outside rmcp (its `Peer` constructor is
    /// crate-private), while a `Parts` is one `http::Request::builder()` away.
    /// The `list_tools` / `call_tool` callers pass
    /// `context.extensions.get::<http::request::Parts>()` and nothing else.
    fn ask_conversation(parts: Option<&http::request::Parts>) -> Option<String> {
        super::ask::conversation_from(parts?).map(str::to_string)
    }

    /// Whether `ask_user_question` belongs on this connection's `tools/list`.
    ///
    /// Three conditions, all required: an interactive host installed a sink, the
    /// `mcp.permissions` policy allows the tool, and the request names a
    /// conversation to park the question in.
    ///
    /// Deliberately **exempt from `exposedTools`**, the same exemption
    /// `memory_ping` has ([`Self::tool_is_listed`]): that list budgets
    /// *retrieval* tools, and this one is the interactive channel itself. Hiding
    /// it would leave a `dsh:` session unable to ask anything. A deny in
    /// `mcp.permissions` still hides and rejects it.
    fn ask_tool_listed(&self, parts: Option<&http::request::Parts>) -> bool {
        self.user_questions.is_some()
            && self
                .permissions
                .tool_allowed("gaviero", super::ask::TOOL_ASK_USER_QUESTION)
            && Self::ask_conversation(parts).is_some()
    }

    /// Enable symbol MCP tools (`symbol_search`, `symbol_doc`). Requires a
    /// populated `symbol_docs` sidecar from `gaviero-cli --graph --enrich`.
    pub fn with_symbol_enrichment(mut self, enabled: bool) -> Self {
        self.symbol_enrichment_enabled = enabled;
        self
    }

    /// Install the `memory_flag` signal sink. Without it the tool stays
    /// listed but every call errors — the same "listed but gated" shape
    /// as `symbol_enrichment_enabled`, never a silent no-op.
    ///
    /// Post-construction builder so `new`'s signature stays stable across
    /// its three call sites.
    pub fn with_signal_sink(mut self, sink: Arc<dyn MemorySignalSink>) -> Self {
        self.signal_sink = Some(sink);
        self
    }

    /// Install the interactive host that `ask_user_question` parks questions
    /// in. Without it the tool is **not listed at all** (unlike `memory_flag`,
    /// which stays listed and errors): there is nothing a question could reach,
    /// and the schema is not free on every turn.
    ///
    /// Listing additionally requires [`super::ask::CONVERSATION_HEADER`] on the
    /// request, which only a `dsh:` session sends, so no other provider pays
    /// for the tool.
    pub fn with_user_question_sink(
        mut self,
        sink: Arc<dyn super::ask::UserQuestionSink>,
    ) -> Self {
        self.user_questions = Some(sink);
        self
    }

    /// Attach a [`ProbeLedger`] so `memory_ping` records nonce + depth.
    /// Without it the tool still returns a receipt (needed for nested
    /// sessions that inherit a server that was not started as a probe).
    pub fn with_probe_ledger(mut self, ledger: ProbeLedger) -> Self {
        self.probe_ledger = Some(ledger);
        self
    }

    /// G2 / OD-2: set the symbol-vector query embedder — the resolved
    /// `repoMap.embedder.model` setting. Pass `None` for `"inherit"`
    /// (memory embedder). The sidecar's `symbol_embedder` stamp is
    /// checked per call, so a mismatched sidecar errors with a
    /// re-enrich remedy instead of returning cross-model cosine noise.
    pub fn with_symbol_embedder_name(mut self, name: Option<String>) -> Self {
        self.symbol_embedder_name = name;
        self
    }

    /// Resolve the embedder used for symbol-vector queries: the
    /// configured name when set (built lazily, cached, shared across
    /// connection clones), else the memory embedder.
    async fn resolve_symbol_embedder(&self) -> Result<Arc<dyn crate::memory::Embedder>, ErrorData> {
        let Some(name) = &self.symbol_embedder_name else {
            return Ok(self.stores.embedder().clone());
        };
        // Async mutex held across the one-time blocking build on
        // purpose: concurrent first calls must not race two model
        // loads (each can be a download).
        let mut guard = self.symbol_embedder.lock().await;
        if let Some(e) = guard.as_ref() {
            return Ok(e.clone());
        }
        let name_owned = name.clone();
        let built =
            tokio::task::spawn_blocking(move || crate::memory::build_embedder_by_name(&name_owned))
                .await
                .map_err(|e| ErrorData::internal_error(format!("symbol embedder join: {e}"), None))?
                .map_err(|e| {
                    ErrorData::internal_error(
                        format!("loading symbol embedder `{name}` (repoMap.embedder.model): {e}"),
                        None,
                    )
                })?;
        *guard = Some(built.clone());
        Ok(built)
    }

    /// Override the specificity config used by `blast_radius`. Returns
    /// `self` so embedding apps can chain after construction.
    pub fn with_specificity(mut self, cfg: crate::repo_map::SpecificityConfig) -> Self {
        self.specificity = cfg;
        self
    }

    /// C4: install user-resolved per-intent edge weight maps. Pass one
    /// `EdgeWeights` per mode you want to override; modes not present
    /// in the map fall back to the plan's preset at call time. Chain
    /// after construction:
    /// ```ignore
    /// let server = GavieroMcpServer::new(...)
    ///     .with_edge_weights(workspace.resolve_all_edge_weights(root));
    /// ```
    pub fn with_edge_weights(
        mut self,
        weights: std::collections::HashMap<
            crate::repo_map::store::BlastRadiusMode,
            crate::repo_map::store::EdgeWeights,
        >,
    ) -> Self {
        self.edge_weights = weights;
        self
    }

    /// Extra `files.exclude` patterns for the first graph / repo-map build.
    /// Scratch names in `repo_map::builder::SKIP_DIRS` always apply.
    pub fn with_graph_excludes(mut self, excludes: Vec<String>) -> Self {
        self.graph_excludes = excludes;
        self
    }

    /// Reach repo-scoped memory through `root` instead of the served
    /// `workspace_root`. For hosts serving a run root below the folder
    /// that owns the workspace memory; `root` must be a registered folder
    /// for repo scope to be searched.
    pub fn with_memory_root(mut self, root: PathBuf) -> Self {
        self.memory_root = root;
        self
    }

    /// Persist the code graph at `path` instead of
    /// `<workspace_root>/.gaviero/code_graph.db`. The file must hold no
    /// graph of a different scan root.
    pub fn with_graph_db_path(mut self, path: PathBuf) -> Self {
        self.graph_db_path = path;
        self
    }

    /// Read the host's live graphs instead of building a private one. Call
    /// it after the other graph builders (`with_graph_db_path`,
    /// `with_graph_excludes`, `with_specificity`), which only shape the
    /// fallback registry.
    pub fn with_graph_services(mut self, services: crate::repo_map::GraphServices) -> Self {
        let cell = std::sync::OnceLock::new();
        let _ = cell.set(services);
        self.graph_services = Arc::new(cell);
        self
    }

    /// The graph registry; created on first use when the host installed
    /// none (see the field doc).
    pub(crate) fn graph_services(&self) -> &crate::repo_map::GraphServices {
        self.graph_services.get_or_init(|| {
            crate::repo_map::GraphServices::new(vec![crate::repo_map::GraphFolder {
                root: self.workspace_root.clone(),
                db_path: self.graph_db_path.clone(),
                excludes: self.graph_excludes.clone(),
                specificity: self.specificity,
            }])
        })
    }

    /// The primary (first) folder's graph.
    fn primary_graph(&self) -> Result<crate::repo_map::GraphService, ErrorData> {
        self.graph_services()
            .primary()
            .cloned()
            .ok_or_else(|| ErrorData::internal_error("no workspace folder", None))
    }

    /// Resolve a tool path to its folder: an absolute path goes to the
    /// workspace folder that contains it (returned folder-relative,
    /// `/`-separated); a relative path to the primary folder.
    fn resolve_graph_path(
        &self,
        path: &str,
    ) -> Result<(usize, crate::repo_map::GraphService, String), ErrorData> {
        let services = self.graph_services();
        let p = Path::new(path);
        if p.is_absolute() {
            let (idx, service) = services.containing(p).ok_or_else(|| {
                ErrorData::invalid_params(
                    format!("path is outside every workspace folder: {path}"),
                    None,
                )
            })?;
            let rel = p
                .strip_prefix(service.root())
                .map(|r| r.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            if rel.is_empty() {
                return Err(ErrorData::invalid_params(
                    format!("path is a workspace folder root, not a file: {path}"),
                    None,
                ));
            }
            Ok((idx, service.clone(), rel))
        } else {
            Ok((0, self.primary_graph()?, path.replace('\\', "/")))
        }
    }

    /// How a folder-relative path is shown: as is for the primary folder,
    /// absolute (`/`-separated) for any other.
    fn display_path(folder: usize, service: &crate::repo_map::GraphService, rel: &str) -> String {
        if folder == 0 {
            rel.to_string()
        } else {
            format!("{}/{rel}", display_root(service))
        }
    }

    /// Force a full rescan of every folder's graph. Watched hosts (the TUI)
    /// never need it; others call it after a bulk workspace change.
    pub async fn invalidate_graph_cache(&self) {
        self.graph_services().rescan_all();
    }

    /// Phase 1 warmup: start every folder's graph writer (its first job is
    /// the full scan) and wait for the primary folder's, then warm the
    /// reranker's cold ONNX session when one is configured, so the first
    /// real query never lands on a cold start. Best-effort: errors are
    /// logged by the writer and here, never surfaced.
    pub async fn warmup(&self) {
        let services = self.graph_services();
        services.start_all();
        if let Some(primary) = services.primary() {
            primary.flush().await;
        }

        if let Some(reranker) = self.reranker.as_ref()
            && let Err(e) = reranker.warmup().await
        {
            tracing::warn!(
                target: "mcp_server",
                error = %e,
                "reranker warmup failed"
            );
        }
    }

    pub fn with_defaults(stores: Arc<MemoryStores>, workspace_root: PathBuf) -> Self {
        Self::new(
            stores,
            workspace_root,
            Arc::new(NoopMcpObserver) as Arc<dyn McpToolCallObserver>,
            RetrievalConfig::default(),
            RerankConfig::default(),
            None,
        )
    }

    // ── memory_search ───────────────────────────────────────────────
    #[tool(
        name = "memory_search",
        description = "Semantic search over Gaviero memories (repo + workspace + global). Read-only. Token cost: ~50-150 per result.",
        annotations(read_only_hint = true, idempotent_hint = true)
    )]
    async fn memory_search(
        &self,
        Parameters(input): Parameters<MemorySearchInput>,
    ) -> Result<Json<MemorySearchOutput>, ErrorData> {
        self.memory_search_impl(input).await
    }

    /// In-process core of [`Self::memory_search`]. See
    /// [`Self::call_tool_in_process`] for why the `#[tool]` wrapper is split off.
    async fn memory_search_impl(
        &self,
        input: MemorySearchInput,
    ) -> Result<Json<MemorySearchOutput>, ErrorData> {
        self.ensure_tool_allowed("memory_search")?;
        let limit = clamp_memory_search_limit(input.limit);
        // C1.6: resolve the kind filter. Default is `record`; `any`
        // disables filtering; explicit kinds filter to that one
        // class. Unknown values are a loud error so subprocess agents
        // see the contract violation instead of silently falling back.
        let kind_filter = super::tools::resolve_memory_search_kind(input.kind.as_deref())
            .map_err(|e| ErrorData::invalid_params(e, None))?;
        // DRIFT-2: `scope_hint` is a *restriction* over the levels the
        // MCP context can reach. `repo` is reachable because the server
        // knows its own `workspace_root` (see the folder resolution
        // below); `module` and `run` still need per-file / per-run
        // identity that does not cross the shim, so they stay a loud
        // error rather than a silent widen. Unknown values likewise.
        let level_restriction = match input.scope_hint.as_deref() {
            None => None,
            Some("workspace") => Some(crate::memory::scope::SCOPE_WORKSPACE),
            Some("global") => Some(crate::memory::scope::SCOPE_GLOBAL),
            Some("repo") => Some(crate::memory::scope::SCOPE_REPO),
            Some(other @ ("module" | "run")) => {
                return Err(ErrorData::invalid_params(
                    format!(
                        "memory_search.scope_hint: {other:?} needs per-file / per-run context \
                         that the MCP surface does not carry; reachable scopes are 'repo', \
                         'workspace' and 'global' (omit the hint to merge all three)"
                    ),
                    None,
                ));
            }
            Some(other) => {
                return Err(ErrorData::invalid_params(
                    format!(
                        "memory_search.scope_hint: unknown value {other:?}; expected \
                         'repo' | 'workspace' | 'global', or omit to merge all three"
                    ),
                    None,
                ));
            }
        };

        // Repo scope is where the bulk of a mature workspace's memory
        // lives, so the folder identity is supplied from the server's own
        // `memory_root` rather than left as `None` — otherwise
        // `MemoryScope::levels()` emits only [Workspace, Global] and every
        // repo-scoped memory is invisible to subprocess agents.
        //
        // Guarded, not unconditional: `multi_scope_retrieve` propagates
        // `MemoryStores::get`'s "unknown repo_id — not registered in
        // workspace" error, so handing it a folder the registry does not
        // know would turn every search into a hard failure. Registries
        // without the root registered (and `single_store_fallback` off)
        // therefore keep the old [Workspace, Global] behaviour.
        //
        // `module` is deliberately still out of reach: it derives from
        // `owned_paths`, which is per-file context the shim does not carry.
        let repo_folder = {
            let repo_id = crate::memory::repo_id_for_folder(&self.memory_root);
            match self
                .stores
                .get(&crate::memory::StoreKind::Folder { repo_id })
                .await
            {
                Ok(_) => Some(self.memory_root.as_path()),
                Err(_) => None,
            }
        };
        let scope = MemoryScope::from_context(&self.memory_root, repo_folder, None, None);
        let reranker_ref: Option<&dyn Reranker> = self.reranker.as_deref();
        // C1.6: when filtering to a non-default kind, over-fetch so the
        // post-filter can still return up to `limit` results. Cheap
        // (the retrieval pipeline returns scored memories regardless)
        // and bounded by `limit * 4` so we don't accidentally walk the
        // whole DB for a degenerate case.
        let fetch_limit = match kind_filter {
            None | Some(crate::memory::MemoryKind::Record) => limit,
            _ => (limit * 4).clamp(limit, 80),
        };
        let out = retrieve_ranked_with_levels(
            &self.stores,
            &scope,
            &input.query,
            fetch_limit,
            &self.retrieval_cfg,
            reranker_ref,
            Some(&self.rerank_cfg),
            level_restriction,
        )
        .await
        .map_err(|e| ErrorData::internal_error(format!("retrieve_ranked: {e}"), None))?;

        // C1.6: post-filter the candidate list by memory_kind. Each
        // `ScoredMemory` carries the kind read from its own store, so no
        // per-row lookup (and no rowid-collision risk) is involved.
        let mut results: Vec<MemorySearchResult> = Vec::with_capacity(limit);
        for m in out.items.iter() {
            if results.len() >= limit {
                break;
            }
            if kind_filter.is_some_and(|want| m.kind != want) {
                continue;
            }
            results.push(MemorySearchResult {
                id: m.id,
                scope: format_scope(m.scope_level),
                memory_type: m.memory_type.as_str().to_string(),
                text: m.content.clone(),
                importance: m.importance,
                trust: m.trust_score,
                memory_ref: crate::memory::memory_ref(&m.content_hash).map(str::to_string),
                date: m.created_at.get(..10).map(str::to_string),
            });
        }
        Ok(Json(MemorySearchOutput { results }))
    }

    // ── blast_radius ────────────────────────────────────────────────
    #[tool(
        name = "blast_radius",
        description = "Ranked dependents (or dependencies) of file paths with hop depth and the edge that reached each; limit rows (default 40), not_shown counts the rest. Read-only. Token cost: ~30-40 per row.",
        annotations(read_only_hint = true, idempotent_hint = true)
    )]
    async fn blast_radius(
        &self,
        Parameters(input): Parameters<BlastRadiusInput>,
    ) -> Result<Json<BlastRadiusOutput>, ErrorData> {
        self.blast_radius_impl(input).await
    }

    /// In-process core of [`Self::blast_radius`].
    async fn blast_radius_impl(
        &self,
        input: BlastRadiusInput,
    ) -> Result<Json<BlastRadiusOutput>, ErrorData> {
        self.ensure_tool_allowed("blast_radius")?;
        if input.paths.is_empty() {
            return Err(ErrorData::invalid_params(
                "blast_radius requires at least one path",
                None,
            ));
        }
        let depth = clamp_blast_depth(input.depth);
        let mode = BlastRadiusMode::parse(input.mode.as_deref().unwrap_or("all"));
        let direction = match input.direction.as_deref() {
            None => crate::repo_map::store::WalkDirection::Dependents,
            Some(d) => crate::repo_map::store::WalkDirection::parse(d).ok_or_else(|| {
                ErrorData::invalid_params(
                    "direction must be \"dependents\", \"dependencies\" or \"both\"",
                    None,
                )
            })?,
        };
        // Every path must resolve to the same workspace folder's graph.
        let mut resolved = Vec::with_capacity(input.paths.len());
        for p in &input.paths {
            resolved.push(self.resolve_graph_path(p)?);
        }
        let folder = resolved[0].0;
        if resolved.iter().any(|(f, _, _)| *f != folder) {
            return Err(ErrorData::invalid_params(
                "blast_radius paths span workspace folders; pass paths from one folder",
                None,
            ));
        }
        let service = resolved[0].1.clone();
        let paths: Vec<String> = resolved.into_iter().map(|(_, _, rel)| rel).collect();
        let paths_out = paths.clone();
        let specificity = self.specificity;
        let weights = self
            .edge_weights
            .get(&mode)
            .copied()
            .unwrap_or_else(|| crate::repo_map::store::EdgeWeights::default_for(mode));

        // Wait for pending graph updates, then rank on a fresh read
        // connection; both run under the timeout. On timeout the query is
        // cancelled, not merely abandoned: the in-flight SQL statement is
        // interrupted and ranking stops at its next check.
        let cancel = crate::repo_map::store::GraphCancel::new();
        let job = Arc::clone(&cancel);
        #[cfg(test)]
        let (test_delay, completed) = (self.blast_test_delay, Arc::clone(&self.blast_completed));
        let reader = service.clone();
        let compute = async move {
            reader.flush().await;
            tokio::task::spawn_blocking(move || {
                reader.with_reader(|store| {
                    job.attach(store)?;
                    #[cfg(test)]
                    std::thread::sleep(test_delay);
                    job.check()?;
                    let seed_refs: Vec<&str> = paths.iter().map(String::as_str).collect();
                    let witnesses = store.file_edge_witnesses()?;
                    job.check()?;
                    let steps = crate::repo_map::walk_files(&witnesses, &seed_refs, depth as usize, mode, direction);
                    let mut to_rank: Vec<String> = paths.clone();
                    for s in &steps {
                        if !to_rank.contains(&s.file) {
                            to_rank.push(s.file.clone());
                        }
                    }
                    let ranks = crate::repo_map::rank_files_with_weights_cancellable(
                        store,
                        &seed_refs,
                        &to_rank,
                        weights,
                        direction,
                        specificity,
                        &|| job.is_cancelled(),
                    )?;
                    job.check()?;
                    let gaps = store.test_gaps(&seed_refs)?;
                    #[cfg(test)]
                    completed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok((steps, gaps, ranks))
                })
            })
            .await
        };
        let (steps, gaps, ranks) = match tokio::time::timeout(self.graph_query_timeout, compute).await
        {
            Ok(join) => join
                .map_err(|e| ErrorData::internal_error(format!("blast_radius join: {e}"), None))?
                .map_err(|e| ErrorData::internal_error(format!("blast_radius: {e}"), None))?,
            Err(_) => {
                cancel.cancel();
                return Err(ErrorData::internal_error(
                    format!(
                        "blast_radius timed out after {}s. Retry with a single source path.",
                        self.graph_query_timeout.as_secs()
                    ),
                    None,
                ));
            }
        };

        let mut out = format_blast_radius(
            &paths_out,
            &steps,
            &gaps,
            &ranks,
            mode,
            direction,
            clamp_blast_limit(input.limit),
        );
        if folder != 0 {
            for node in &mut out.nodes {
                node.path = Self::display_path(folder, &service, &node.path);
            }
        }
        Ok(Json(out))
    }

    // ── node_doc ────────────────────────────────────────────────────
    #[tool(
        name = "node_doc",
        description = "One file's indexed symbols with 1-based lines; chain qualified_name into symbol_doc. Read-only. Token cost: ~15-25 per symbol.",
        annotations(read_only_hint = true, idempotent_hint = true)
    )]
    async fn node_doc(
        &self,
        Parameters(input): Parameters<NodeDocInput>,
    ) -> Result<Json<NodeDoc>, ErrorData> {
        self.node_doc_impl(input).await
    }

    /// In-process core of [`Self::node_doc`].
    async fn node_doc_impl(&self, input: NodeDocInput) -> Result<Json<NodeDoc>, ErrorData> {
        self.ensure_tool_allowed("node_doc")?;
        let path = input.path.clone();
        let qualified_name = path.clone();
        let (_, service, path_for_graph) = self.resolve_graph_path(&path)?;
        service.flush().await;

        let (symbols, empty_status) = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            service.with_reader(|store| {
                let nodes = store.nodes_for_file(&path_for_graph)?;
                let has_file_node = nodes.iter().any(|n| n.kind == "File");
                let mut symbols = Vec::new();
                for node in nodes {
                    if node.kind == "File" {
                        continue;
                    }
                    let line = one_based_line(node.line_start);
                    // Without a `symbol_docs` row the only "signature" is the
                    // name, which `qualified_name` already ends with. An
                    // enriched row whose signature is just the name is
                    // omitted by the same rule; anything else is kept verbatim.
                    let (signature, doc_snippet) = match store.symbol_doc(&node.qualified_name)? {
                        Some(doc) => {
                            let snippet = (!doc.doc.is_empty()).then(|| {
                                truncate_symbol_snippet(&doc.doc, SYMBOL_DOC_SNIPPET_MAX_CHARS)
                            });
                            ((doc.signature != node.name).then_some(doc.signature), snippet)
                        }
                        None => (None, None),
                    };
                    symbols.push(NodeDocSymbol {
                        qualified_name: node.qualified_name,
                        signature,
                        line,
                        doc_snippet,
                    });
                }
                // An empty result says why, from the persisted extraction
                // status only: no parse on demand, no guess from disk.
                let empty_status = if symbols.is_empty() {
                    let outcome = store.file_extraction(&path_for_graph)?.map(|r| r.outcome);
                    Some(super::tools::node_doc_empty_status(
                        outcome.as_deref(),
                        has_file_node,
                    ))
                } else {
                    None
                };
                Ok((symbols, empty_status))
            })
        })
        .await
        .map_err(|e| ErrorData::internal_error(format!("node_doc join: {e}"), None))?
        .map_err(|e| ErrorData::internal_error(format!("node_doc: {e}"), None))?;

        let (status, note) = empty_status.unzip();
        Ok(Json(NodeDoc {
            qualified_name,
            path,
            symbols,
            purpose: String::new(),
            summary: String::new(),
            status,
            note,
        }))
    }

    // ── symbol_refs ─────────────────────────────────────────────────
    #[tool(
        name = "symbol_refs",
        description = "Function-level callers and callees of one qualified_name from node_doc, with file and line. Read-only. Token cost: ~20-30 per row.",
        annotations(read_only_hint = true, idempotent_hint = true)
    )]
    async fn symbol_refs(
        &self,
        Parameters(input): Parameters<SymbolRefsInput>,
    ) -> Result<Json<SymbolRefsOutput>, ErrorData> {
        self.symbol_refs_impl(input).await
    }

    /// In-process core of [`Self::symbol_refs`].
    async fn symbol_refs_impl(&self, input: SymbolRefsInput) -> Result<Json<SymbolRefsOutput>, ErrorData> {
        self.ensure_tool_allowed("symbol_refs")?;
        let (callers, callees) = match input.direction.as_deref().map(|d| d.trim().to_ascii_lowercase()) {
            None => (true, true),
            Some(d) if d == "both" => (true, true),
            Some(d) if d == "callers" => (true, false),
            Some(d) if d == "callees" => (false, true),
            Some(_) => {
                return Err(ErrorData::invalid_params(
                    "direction must be \"callers\", \"callees\" or \"both\"",
                    None,
                ));
            }
        };
        let Some((file_part, rest)) = input.qualified_name.split_once("::") else {
            return Err(ErrorData::invalid_params(
                "qualified_name must be <path>::<name> (from node_doc); for a whole file use blast_radius",
                None,
            ));
        };
        let (folder, service, rel) = self.resolve_graph_path(file_part)?;
        let qn = format!("{rel}::{rest}");
        service.flush().await;

        let reader = service.clone();
        let rows = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            reader.with_reader(|store| {
                if !store.has_node(&qn)? {
                    return Ok(None);
                }
                let mut rows = Vec::new();
                if callers {
                    for r in store.symbol_callers(&qn)? {
                        let test = r.node_kind.as_deref() == Some("Test")
                            || crate::repo_map::edges::is_test_file(&r.file_path);
                        rows.push(("caller", r, test));
                    }
                }
                if callees {
                    for r in store.symbol_callees(&qn)? {
                        rows.push(("callee", r, false));
                    }
                }
                Ok(Some(rows))
            })
        })
        .await
        .map_err(|e| ErrorData::internal_error(format!("symbol_refs join: {e}"), None))?
        .map_err(|e| ErrorData::internal_error(format!("symbol_refs: {e}"), None))?;
        let Some(rows) = rows else {
            return Err(ErrorData::invalid_params(
                format!(
                    "no symbol {} in the code graph; take qualified_name from node_doc(path)",
                    input.qualified_name
                ),
                None,
            ));
        };

        // A non-primary folder's paths are shown absolute, in the row's
        // `path` and in the file part of each qualified name.
        let show = |path: &str| Self::display_path(folder, &service, path);
        let show_qn = |qn: &str| match qn.split_once("::") {
            Some((file, name)) => format!("{}::{name}", show(file)),
            None => show(qn),
        };
        let limit = clamp_symbol_refs_limit(input.limit);
        let not_shown = rows.len().saturating_sub(limit);
        let refs = rows
            .into_iter()
            .take(limit)
            .map(|(role, r, test)| SymbolRef {
                role: role.to_string(),
                qualified_name: show_qn(&r.qualified_name),
                path: show(&r.file_path),
                line: one_based_line(r.line),
                kind: r.kind.as_str().to_string(),
                test,
            })
            .collect();
        let qualified_name = if folder == 0 {
            input.qualified_name
        } else {
            show_qn(&format!("{rel}::{rest}"))
        };
        Ok(Json(SymbolRefsOutput {
            qualified_name,
            refs,
            not_shown,
            truncated: not_shown > 0,
        }))
    }

    // ── memory_get ──────────────────────────────────────────────────
    #[tool(
        name = "memory_get",
        description = "Fetch the full stored row for one memory_search hit by id and scope. Read-only. Token cost: ~80-200.",
        annotations(read_only_hint = true, idempotent_hint = true)
    )]
    async fn memory_get(
        &self,
        Parameters(input): Parameters<MemoryGetInput>,
    ) -> Result<Json<MemoryGetOutput>, ErrorData> {
        self.memory_get_impl(input).await
    }

    /// Resolve a `scope` string, as `memory_search` returns it, to the
    /// store that owns rows at that scope, the scope level, and the repo
    /// id for folder scopes. `repo` / `module` mean the folder store of
    /// this server's memory root, resolved as `memory_search` does.
    async fn store_for_scope(
        &self,
        tool: &str,
        scope: &str,
    ) -> Result<(Arc<crate::memory::MemoryStore>, i32, Option<String>), ErrorData> {
        use crate::memory::scope::{SCOPE_GLOBAL, SCOPE_MODULE, SCOPE_REPO, SCOPE_RUN, SCOPE_WORKSPACE};
        match scope.trim() {
            "global" => Ok((self.stores.global().clone(), SCOPE_GLOBAL, None)),
            "workspace" => Ok((self.stores.workspace().clone(), SCOPE_WORKSPACE, None)),
            "run" => Ok((self.stores.workspace().clone(), SCOPE_RUN, None)),
            folder @ ("repo" | "module") => {
                let repo_id = crate::memory::repo_id_for_folder(&self.memory_root);
                let store = self
                    .stores
                    .get(&crate::memory::StoreKind::Folder {
                        repo_id: repo_id.clone(),
                    })
                    .await
                    .map_err(|_| {
                        ErrorData::invalid_params(
                            format!("{tool}.scope: no folder store for this workspace root"),
                            None,
                        )
                    })?;
                let level = if folder == "repo" { SCOPE_REPO } else { SCOPE_MODULE };
                Ok((store, level, Some(repo_id)))
            }
            other => Err(ErrorData::invalid_params(
                format!(
                    "{tool}.scope: unknown value {other:?}; expected 'global' | 'workspace' | \
                     'run' | 'repo' | 'module' (as returned by memory_search)"
                ),
                None,
            )),
        }
    }

    /// In-process core of [`Self::memory_get`].
    async fn memory_get_impl(
        &self,
        input: MemoryGetInput,
    ) -> Result<Json<MemoryGetOutput>, ErrorData> {
        self.ensure_tool_allowed("memory_get")?;
        // `scope` names the owning *store* (ids are only unique per
        // physical DB — the BUG-1 lesson).
        let (store, level, _) = self.store_for_scope("memory_get", &input.scope).await?;
        // A row at another level is a different memory that happens to
        // share the id in the same DB: a miss.
        let row = store
            .get_memory_row(input.id)
            .await
            .map_err(|e| ErrorData::internal_error(format!("memory_get: {e}"), None))?
            .filter(|r| r.scope_level == level);
        let out = MemoryGetOutput {
            memory: row.map(|r| MemoryGetRow {
                id: r.id,
                scope: format_scope(r.scope_level),
                kind: r.kind.as_str().to_string(),
                memory_type: r.memory_type.as_str().to_string(),
                text: r.content,
                importance: r.importance,
                trust: r.trust_score,
                created_at: r.created_at,
                updated_at: r.updated_at,
                tag: r.tag,
                access_count: r.access_count,
                accessed_at: r.accessed_at,
                source: r.source.as_str().to_string(),
                refs: r.refs,
                source_turn: r.source_turn,
            }),
        };
        Ok(Json(out))
    }

    // ── memory_ping ─────────────────────────────────────────────────
    #[tool(
        name = "memory_ping",
        description = "Reach-probe ping; records nonce and depth on an in-memory ledger. Token cost: ~20.",
        annotations(read_only_hint = true, idempotent_hint = true)
    )]
    async fn memory_ping(
        &self,
        Parameters(input): Parameters<MemoryPingInput>,
    ) -> Result<Json<MemoryPingOutput>, ErrorData> {
        self.memory_ping_impl(input).await
    }

    /// In-process core of [`Self::memory_ping`].
    async fn memory_ping_impl(
        &self,
        input: MemoryPingInput,
    ) -> Result<Json<MemoryPingOutput>, ErrorData> {
        self.ensure_tool_allowed("memory_ping")?;
        let receipt = ping_receipt(&input.nonce, input.depth, self.started_at);
        let workspace_id = crate::workspace::identity::workspace_id_hex16(&self.workspace_root);
        if let Some(ledger) = &self.probe_ledger {
            ledger.record(PingRecord {
                nonce: input.nonce.clone(),
                depth: input.depth,
                at: chrono::Utc::now(),
                receipt: receipt.clone(),
            });
        }
        Ok(Json(MemoryPingOutput {
            receipt,
            depth: input.depth,
            workspace_id,
        }))
    }

    // ── memory_flag ─────────────────────────────────────────────────
    #[tool(
        name = "memory_flag",
        description = "Demote a stale memory's trust by id and scope; never deletes. Token cost: ~40.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true
        )
    )]
    async fn memory_flag(
        &self,
        Parameters(input): Parameters<MemoryFlagInput>,
    ) -> Result<Json<MemoryFlagOutput>, ErrorData> {
        self.memory_flag_impl(input).await
    }

    /// In-process core of [`Self::memory_flag`].
    async fn memory_flag_impl(
        &self,
        input: MemoryFlagInput,
    ) -> Result<Json<MemoryFlagOutput>, ErrorData> {
        self.ensure_tool_allowed("memory_flag")?;

        let Some(sink) = self.signal_sink.as_ref() else {
            return Err(ErrorData::invalid_request(
                "memory_flag is not wired on this server (no signal sink); \
                 enable it with mcp.flag.enabled and restart the workspace",
                None,
            ));
        };

        // Same routing rule as `memory_get`: `scope` names the owning
        // *store*, because ids are only unique per physical DB.
        let (_, scope_level, repo_id) = self.store_for_scope("memory_flag", &input.scope).await?;

        let reason = input.reason.trim();
        if reason.is_empty() {
            return Err(ErrorData::invalid_params(
                "memory_flag.reason must not be empty — it is recorded in the \
                 audit row so a human can reverse the demotion",
                None,
            ));
        }

        let outcome = sink
            .flag(MemoryFlagRequest {
                memory_id: input.id,
                scope_level,
                repo_id,
                reason: reason.to_string(),
            })
            .await
            .map_err(|e| ErrorData::internal_error(format!("memory_flag: {e}"), None))?;

        Ok(Json(MemoryFlagOutput {
            accepted: outcome.accepted,
            detail: outcome.detail,
        }))
    }

    // ── repo_outline ────────────────────────────────────────────────
    #[tool(
        name = "repo_outline",
        description = "PageRank-ranked code outline lines for mid-run orientation. Read-only. Token cost: compact JSON payload ≤ token_cap (default 2000).",
        annotations(read_only_hint = true, idempotent_hint = true)
    )]
    async fn repo_outline(
        &self,
        Parameters(input): Parameters<RepoOutlineInput>,
    ) -> Result<Json<RepoOutlineOutput>, ErrorData> {
        self.repo_outline_impl(input).await
    }

    /// In-process core of [`Self::repo_outline`].
    async fn repo_outline_impl(
        &self,
        input: RepoOutlineInput,
    ) -> Result<Json<RepoOutlineOutput>, ErrorData> {
        self.ensure_tool_allowed("repo_outline")?;
        let cap = clamp_repo_outline_token_cap(input.token_cap);
        let mode = BlastRadiusMode::parse(input.mode.as_deref().unwrap_or("all"));
        // Seeds pick the folder (all from one); none → the primary folder,
        // ranked unseeded (no file is `OWN`).
        let seed_paths = input.seed_paths.clone().unwrap_or_default();
        let (folder, service, seeds) = if seed_paths.is_empty() {
            (0, self.primary_graph()?, Vec::new())
        } else {
            let mut resolved = Vec::with_capacity(seed_paths.len());
            for seed in &seed_paths {
                resolved.push(self.resolve_graph_path(seed)?);
            }
            let folder = resolved[0].0;
            if resolved.iter().any(|(f, _, _)| *f != folder) {
                return Err(ErrorData::invalid_params(
                    "repo_outline seed_paths span workspace folders; pass seeds from one folder",
                    None,
                ));
            }
            let service = resolved[0].1.clone();
            let seeds: Vec<String> = resolved.into_iter().map(|(_, _, rel)| rel).collect();
            (folder, service, seeds)
        };

        let Some(map) = service.snapshot().await else {
            return Ok(Json(finish_outline(Vec::new())));
        };
        // A non-primary folder's lines carry absolute paths; charge the
        // longer prefix against the budget.
        let prefix_bytes = if folder == 0 {
            0
        } else {
            display_root(&service).len() + 1
        };
        let candidates = tokio::task::spawn_blocking(move || {
            map.rank_with_line_cost(
                &seeds,
                outline_entry_budget_bytes(cap),
                mode,
                &|line: &str| outline_entry_cost_bytes(line) + prefix_bytes,
            )
        })
        .await
        .map_err(|e| ErrorData::internal_error(format!("repo_outline join: {e}"), None))?;

        let entries = candidates
            .into_iter()
            .map(|c| {
                let rendered = if folder == 0 {
                    c.rendered_line
                } else {
                    let rel = c.path.to_string_lossy().into_owned();
                    c.rendered_line
                        .replacen(&rel, &Self::display_path(folder, &service, &rel), 1)
                };
                RepoOutlineEntry { rendered }
            })
            .collect();
        let out = finish_outline(entries);
        debug_assert!(out.token_estimate <= cap, "{} > {cap}", out.token_estimate);
        Ok(Json(out))
    }

    // ── symbol_search ───────────────────────────────────────────────
    #[tool(
        name = "symbol_search",
        description = "Semantic search over enriched symbols. Read-only. Token cost: ~40-100 per hit.",
        annotations(read_only_hint = true, idempotent_hint = true)
    )]
    async fn symbol_search(
        &self,
        Parameters(input): Parameters<SymbolSearchInput>,
    ) -> Result<Json<SymbolSearchOutput>, ErrorData> {
        self.symbol_search_impl(input).await
    }

    /// In-process core of [`Self::symbol_search`].
    async fn symbol_search_impl(
        &self,
        input: SymbolSearchInput,
    ) -> Result<Json<SymbolSearchOutput>, ErrorData> {
        self.ensure_tool_allowed("symbol_search")?;
        if !self.symbol_enrichment_enabled {
            return Err(symbol_tools_disabled_error());
        }
        if input.query.trim().is_empty() {
            return Err(ErrorData::invalid_params(
                "symbol_search requires a non-empty query",
                None,
            ));
        }
        let limit = clamp_symbol_search_limit(input.limit);
        let query_embedder = self.resolve_symbol_embedder().await?;
        let query_emb = query_embedder
            .embed_query(&input.query)
            .await
            .map_err(|e| ErrorData::internal_error(format!("symbol_search embed: {e}"), None))?;
        let query_name = query_embedder.name().to_string();
        let memory_name = self.stores.embedder().name().to_string();

        // Symbol tools serve the primary folder (the enrichment sidecar is
        // per graph DB).
        let service = self.primary_graph()?;
        service.flush().await;
        let hits = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            service.with_reader(|store| {
                // G2 / OD-2: cross-model cosine is noise — verify the
                // sidecar's vectors were built by the query embedder.
                let stamp = store.graph_meta("symbol_embedder")?;
                crate::repo_map::symbol_search::check_symbol_embedder_stamp(
                    stamp.as_deref(),
                    &query_name,
                    &memory_name,
                )?;
                crate::repo_map::symbol_search::search_symbol_docs(store, &query_emb, limit)
            })
        })
        .await
        .map_err(|e| ErrorData::internal_error(format!("symbol_search join: {e}"), None))?
        .map_err(|e| ErrorData::internal_error(format!("symbol_search: {e}"), None))?;

        let results: Vec<SymbolSearchHit> = hits
            .into_iter()
            .map(|hit| {
                let snippet = if hit.doc.doc.is_empty() {
                    None
                } else {
                    Some(truncate_symbol_snippet(
                        &hit.doc.doc,
                        SYMBOL_DOC_SNIPPET_MAX_CHARS,
                    ))
                };
                SymbolSearchHit {
                    qualified_name: hit.doc.qualified_name,
                    file_path: hit.doc.file_path,
                    signature: hit.doc.signature,
                    score: hit.score,
                    doc_snippet: snippet,
                }
            })
            .collect();
        Ok(Json(SymbolSearchOutput { results }))
    }

    // ── symbol_doc ──────────────────────────────────────────────────
    #[tool(
        name = "symbol_doc",
        description = "Full enrichment for one qualified_name from symbol_search or node_doc. Read-only. Token cost: ~80-200.",
        annotations(read_only_hint = true, idempotent_hint = true)
    )]
    async fn symbol_doc(
        &self,
        Parameters(input): Parameters<SymbolDocInput>,
    ) -> Result<Json<SymbolDocOutput>, ErrorData> {
        self.symbol_doc_impl(input).await
    }

    /// In-process core of [`Self::symbol_doc`].
    async fn symbol_doc_impl(
        &self,
        input: SymbolDocInput,
    ) -> Result<Json<SymbolDocOutput>, ErrorData> {
        self.ensure_tool_allowed("symbol_doc")?;
        if !self.symbol_enrichment_enabled {
            return Err(symbol_tools_disabled_error());
        }
        if input.qualified_name.trim().is_empty() {
            return Err(ErrorData::invalid_params(
                "symbol_doc requires qualified_name",
                None,
            ));
        }

        let qn = input.qualified_name.clone();
        let service = self.primary_graph()?;
        service.flush().await;
        let out = tokio::task::spawn_blocking(move || -> anyhow::Result<SymbolDocOutput> {
            service.with_reader(|store| {
                let Some(doc) = store.symbol_doc(&qn)? else {
                    anyhow::bail!("no symbol_docs row for qualified_name `{qn}`");
                };
                let impl_qns = store.implementation_qns_for_trait(&qn)?;
                let mut implementations = Vec::new();
                for impl_qn in impl_qns {
                    if let Some(impl_doc) = store.symbol_doc(&impl_qn)? {
                        let snippet = if impl_doc.doc.is_empty() {
                            None
                        } else {
                            Some(truncate_symbol_snippet(
                                &impl_doc.doc,
                                SYMBOL_DOC_SNIPPET_MAX_CHARS,
                            ))
                        };
                        implementations.push(SymbolDocImpl {
                            qualified_name: impl_qn,
                            signature: impl_doc.signature,
                            doc_snippet: snippet,
                        });
                    }
                }
                Ok(SymbolDocOutput {
                    qualified_name: doc.qualified_name,
                    file_path: doc.file_path,
                    signature: doc.signature,
                    bounds: doc.bounds,
                    doc: doc.doc,
                    role_summary: doc.role_summary,
                    implementations,
                })
            })
        })
        .await
        .map_err(|e| ErrorData::internal_error(format!("symbol_doc join: {e}"), None))?
        .map_err(|e| ErrorData::internal_error(format!("symbol_doc: {e}"), None))?;

        Ok(Json(out))
    }

    // ── in-process (non-MCP) dispatch ───────────────────────────────

    /// Names + schemas of every tool this server currently advertises.
    ///
    /// Same gates as `tools/list` (`mcp.permissions`, `exposedTools`, symbol
    /// enrichment), so an embedding app that runs its own loop sees exactly the
    /// tool surface an MCP client would — including *not* being pointed at
    /// `symbol_search`/`symbol_doc` while the enrichment sidecar is absent.
    pub fn in_process_tool_specs(&self) -> Vec<InProcessToolSpec> {
        self.listed_tools()
            .into_iter()
            .map(|t| InProcessToolSpec {
                name: t.name.to_string(),
                description: t.description.map(|d| d.to_string()).unwrap_or_default(),
                input_schema: serde_json::Value::Object((*t.input_schema).clone()),
            })
            .collect()
    }

    /// Invoke one of this server's tools **without an MCP session**.
    ///
    /// rmcp's `#[tool]` handlers take a [`ToolCallContext`], whose only
    /// constructor requires a live `RequestContext<RoleServer>` — unreachable
    /// for an app that owns the server in-process instead of speaking JSON-RPC
    /// to it. Each handler is therefore a thin wrapper over a `*_impl` core
    /// taking the deserialized input directly, which is precisely the
    /// extraction rmcp's `Parameters<P>` performs (`#[serde(transparent)]` over
    /// `from_value`).
    ///
    /// Gating is unchanged: [`Self::ensure_tool_allowed`] runs here *and* at the
    /// top of every core, so a tool hidden by `mcp.permissions`,
    /// `mcp.gavieroServer.exposedTools`, or the symbol-enrichment flag is
    /// rejected identically over MCP and in-process.
    ///
    /// Errors are flattened to `String` through `ErrorData`'s `Display` so
    /// callers outside this module need no rmcp types.
    ///
    /// This is one of the two observation owners (the other is
    /// `ServerHandler::call_tool`): every invocation that reaches it emits
    /// exactly one telemetry entry — success or failure, including a
    /// rejected or unknown tool and undecodable arguments. The `*_impl`
    /// cores never emit.
    pub async fn call_tool_in_process(
        &self,
        name: &str,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let started = Instant::now();
        let input = args.clone();
        let result = self.dispatch_in_process(name, args).await;
        match &result {
            Ok(output) => self.emit_tool_call(name, input, output.clone(), started, None),
            Err(e) => self.emit_tool_call(
                name,
                input,
                serde_json::Value::Null,
                started,
                Some(e.clone()),
            ),
        }
        result
    }

    async fn dispatch_in_process(
        &self,
        name: &str,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        self.ensure_tool_allowed(name).map_err(|e| e.to_string())?;
        // Arity + remapping are identical for all ten tools, so the mapping
        // table below is the only per-tool code. `tools_are_dispatchable_...`
        // pins this table against `in_process_tool_specs()`.
        macro_rules! call {
            ($tool:literal, $input:ty, $core:ident) => {{
                let input: $input = serde_json::from_value(args)
                    .map_err(|e| format!("invalid arguments for {}: {e}", $tool))?;
                let Json(out) = self.$core(input).await.map_err(|e| e.to_string())?;
                serde_json::to_value(out)
                    .map_err(|e| format!("{}: serializing output failed: {e}", $tool))
            }};
        }
        match name {
            "memory_search" => call!("memory_search", MemorySearchInput, memory_search_impl),
            "blast_radius" => call!("blast_radius", BlastRadiusInput, blast_radius_impl),
            "node_doc" => call!("node_doc", NodeDocInput, node_doc_impl),
            "memory_get" => call!("memory_get", MemoryGetInput, memory_get_impl),
            "memory_ping" => call!("memory_ping", MemoryPingInput, memory_ping_impl),
            "memory_flag" => call!("memory_flag", MemoryFlagInput, memory_flag_impl),
            "repo_outline" => call!("repo_outline", RepoOutlineInput, repo_outline_impl),
            "symbol_refs" => call!("symbol_refs", SymbolRefsInput, symbol_refs_impl),
            "symbol_search" => call!("symbol_search", SymbolSearchInput, symbol_search_impl),
            "symbol_doc" => call!("symbol_doc", SymbolDocInput, symbol_doc_impl),
            other => Err(format!(
                "unknown tool {other:?}: not handled by in-process dispatch"
            )),
        }
    }

    /// Park one question on the conversation's overlay and turn the answer into
    /// a tool result.
    ///
    /// Everything that can go wrong is a `CallToolResult` **error**, not a
    /// dropped call: the model must be able to read what happened and retry.
    /// In particular an `Allow` with no `answers` is an error — reporting
    /// success there would make the model believe a question was answered when
    /// nothing was asked (the same rule `tools/ask.rs` follows).
    ///
    /// Validation runs *before* the sink: an unusable form must never become a
    /// parked question the user has to dismiss.
    async fn ask_user_question_impl(
        &self,
        conv_id: &str,
        args: serde_json::Value,
    ) -> Result<rmcp::model::CallToolResult, ErrorData> {
        let error = |message: String| -> Result<rmcp::model::CallToolResult, ErrorData> {
            Ok(rmcp::model::CallToolResult::error(vec![Content::text(
                message,
            )]))
        };
        if let Err(e) = crate::ask_user::validate_questions(&args) {
            return error(e);
        }
        let Some(sink) = self.user_questions.as_ref() else {
            return error(
                "ask_user_question is not configured (no interactive host attached)".to_string(),
            );
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        sink.ask(conv_id, &args, tx);
        let decision = match rx.await {
            Ok(decision) => decision,
            // A dropped sender is a cancel, by the observer contract.
            Err(_) => {
                return error("the question was cancelled before it was answered".to_string());
            }
        };
        match decision {
            crate::observer::PermissionDecision::Allow { .. } => {
                match crate::ask_user::answers_from(decision.updated_input()) {
                    Some(text) => Ok(rmcp::model::CallToolResult::success(vec![Content::text(text)])),
                    None => error(
                        "the question was allowed but the host returned no answers; \
                         ask the user in prose instead"
                            .to_string(),
                    ),
                }
            }
            crate::observer::PermissionDecision::Deny { message } => error(
                message.unwrap_or_else(|| "the user declined to answer".to_string()),
            ),
        }
    }
}

/// One advertised tool, flattened for callers that drive the server in-process
/// instead of over MCP (see [`GavieroMcpServer::call_tool_in_process`]).
#[derive(Clone, Debug)]
pub struct InProcessToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema for the tool's arguments (the MCP `inputSchema`).
    pub input_schema: serde_json::Value,
}

#[tool_handler]
impl ServerHandler for GavieroMcpServer {
    async fn list_tools(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let mut tools = self.listed_tools();
        // Context-dependent extra: `listed_tools()` stays context-free so the
        // in-process callers, the size pins and every non-HTTP connection keep
        // exactly the router surface they had.
        if self.ask_tool_listed(context.extensions.get::<http::request::Parts>()) {
            tools.push(super::ask::tool_definition());
        }
        Ok(ListToolsResult {
            tools,
            ..Default::default()
        })
    }

    /// The MCP observation owner (stdio, pipe and loopback HTTP all land
    /// here). One telemetry entry per invocation, emitted after the router
    /// returns, so a gate rejection, an unknown tool, undecodable arguments
    /// and a core failure are observed exactly like a success. The logged
    /// output is the logical payload (`structuredContent`) once, not also
    /// its `content` text copy.
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::CallToolResult, ErrorData> {
        let started = Instant::now();
        let name = request.name.to_string();
        let input = request
            .arguments
            .clone()
            .map(serde_json::Value::Object)
            .unwrap_or(serde_json::Value::Null);
        let result = if request.name.as_ref() == super::ask::TOOL_ASK_USER_QUESTION {
            let parts = context.extensions.get::<http::request::Parts>();
            match Self::ask_conversation(parts) {
                Some(conv_id) if self.ask_tool_listed(parts) => {
                    // `input` is the same arguments the telemetry tail logs.
                    self.ask_user_question_impl(&conv_id, input.clone()).await
                }
                // Not listed on this connection, so this call is out of
                // contract: report it the same way a permission-denied tool is
                // reported rather than parking a question nobody can answer.
                _ => Err(ErrorData::invalid_request(
                    "gaviero MCP tool \"ask_user_question\" is not available on this \
                     connection (it needs an interactive host, mcp.permissions allowing it \
                     and an x-gaviero-conversation request header)",
                    None,
                )),
            }
        } else {
            match self.ensure_tool_allowed(&request.name) {
                Ok(()) => {
                    let tcc = ToolCallContext::new(self, request, context);
                    self.tool_router.call(tcc).await
                }
                Err(e) => Err(e),
            }
        };
        let (output, error) = match &result {
            Ok(r) if r.is_error == Some(true) => (
                serde_json::Value::Null,
                Some(super::client::render_call_result(r)),
            ),
            Ok(r) => (
                r.structured_content.clone().unwrap_or(serde_json::Value::Null),
                None,
            ),
            Err(e) => (serde_json::Value::Null, Some(e.to_string())),
        };
        self.emit_tool_call(&name, input, output, started, error);
        result
    }

    fn get_tool(&self, name: &str) -> Option<rmcp::model::Tool> {
        if name == super::ask::TOOL_ASK_USER_QUESTION {
            // This method carries no `RequestContext`, so the conversation
            // header cannot be checked here. It is only used by rmcp for
            // task-support validation, and `call_tool` re-checks header,
            // permissions and sink before anything is parked — the reply below
            // can never be a way to call the tool.
            return (self.user_questions.is_some()
                && self
                    .permissions
                    .tool_allowed("gaviero", super::ask::TOOL_ASK_USER_QUESTION))
            .then(super::ask::tool_definition);
        }
        if !self.tool_is_listed(name) {
            return None;
        }
        self.tool_router.get(name).cloned()
    }
}

fn symbol_tools_disabled_error() -> ErrorData {
    ErrorData::invalid_params(
        "symbol_search/symbol_doc are disabled: repoMap.symbolEnrichment.enabled was \
         false when this MCP server started (the flag is read once at startup). Set it \
         to true in .gaviero/settings.json and restart gaviero, then run \
         `gaviero-cli --graph --enrich` once to populate the symbol_docs sidecar.",
        None,
    )
}

fn format_scope(level: i32) -> String {
    match level {
        0 => "global",
        1 => "workspace",
        2 => "repo",
        3 => "module",
        4 => "run",
        _ => "unknown",
    }
    .to_string()
}

// ── Accept loop (Unix socket / Windows named pipe) ────────────────

/// Handle returned by `spawn_mcp_server` — lets the caller signal
/// shutdown when the workspace closes.
pub struct McpServerHandle {
    shutdown: tokio::sync::broadcast::Sender<()>,
    join: tokio::task::JoinHandle<()>,
    pub endpoint: super::McpEndpoint,
    /// Path of `mcp-endpoint.json` when [`Self::with_endpoint_descriptor`]
    /// ran. Removed on shutdown so `--resolve` does not chase a dead pid.
    descriptor_path: Option<PathBuf>,
    http: Option<super::http::HttpListenerHandle>,
}

impl McpServerHandle {
    /// Persist `<root>/.gaviero/mcp-endpoint.json` for shim `--resolve`.
    /// Write failures are logged; the server still serves on the pipe/socket.
    /// Also unlinks a dead `<root>/.gaviero/mcp.sock` left by a build that
    /// bound the socket inside the workspace.
    pub fn with_endpoint_descriptor(mut self, root: &std::path::Path) -> Self {
        super::transport::remove_stale_legacy_socket(root);
        let mut desc = super::endpoint_file::McpEndpointDescriptor::from_listener(
            root,
            &self.endpoint,
            std::process::id(),
        );
        if let Some(http) = &self.http {
            desc.http_url = Some(http.endpoint.url.clone());
            desc.http_token_path = Some(http.endpoint.token_path.clone());
        }
        match super::endpoint_file::write_descriptor(root, &desc) {
            Ok(path) => self.descriptor_path = Some(path),
            Err(e) => tracing::warn!(
                target: "mcp_server",
                error = %e,
                "failed to write mcp-endpoint.json"
            ),
        }
        self
    }

    /// Attach the loopback HTTP listener (P2). Rewrites the descriptor
    /// when one was already written.
    pub fn with_http_listener(
        mut self,
        http: super::http::HttpListenerHandle,
        root: &std::path::Path,
    ) -> Self {
        self.http = Some(http);
        if self.descriptor_path.is_some() {
            self = self.with_endpoint_descriptor(root);
        }
        self
    }

    pub fn http_endpoint(&self) -> Option<&super::http::HttpEndpoint> {
        self.http.as_ref().map(|h| &h.endpoint)
    }

    /// Signal the accept loop to stop and await its exit. Idempotent.
    pub async fn shutdown(self) {
        let _ = self.shutdown.send(());
        let _ = self.join.await;
        if let Some(http) = self.http {
            http.shutdown().await;
        }
        // Best-effort socket-file cleanup. Named pipes vanish with the
        // last open handle — nothing to remove on the pipe arm.
        if let super::McpEndpoint::Unix(path) = &self.endpoint {
            let _ = std::fs::remove_file(path);
        }
        if let Some(path) = self.descriptor_path {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Serve one accepted connection on its own task: per-connection
/// clone (fresh first-tool-call latch, shared warm caches), absorb
/// dual-era `server/discover` probes, then rmcp over the remaining
/// `AsyncRead + AsyncWrite` halves.
fn spawn_connection<S>(server: &GavieroMcpServer, stream: S)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + 'static,
{
    let server_clone = server.clone_for_connection();
    tokio::spawn(async move {
        serve_connection(server_clone, stream).await;
    });
}

async fn serve_connection<S>(server: GavieroMcpServer, stream: S)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + 'static,
{
    let (mut rx, mut tx) = tokio::io::split(stream);
    let prefix = match super::legacy_handshake::absorb_discover_probes(&mut rx, &mut tx).await {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(
                target: "mcp_server",
                error = %e,
                "legacy MCP handshake failed"
            );
            return;
        }
    };
    if prefix.is_empty() {
        tracing::debug!(
            target: "mcp_server",
            "MCP connection closed during server/discover probe"
        );
        return;
    }
    use tokio::io::AsyncReadExt as _;
    let rx = std::io::Cursor::new(prefix).chain(rx);
    match server.serve((rx, tx)).await {
        Ok(svc) => {
            let _ = svc.waiting().await;
        }
        Err(e) => {
            tracing::warn!(
                target: "mcp_server",
                error = %e,
                "rmcp serve failed"
            );
        }
    }
}

/// Spawn the MCP server accept loop on the workspace endpoint —
/// Unix domain socket on Unix, named pipe on Windows.
pub fn spawn_mcp_server(
    server: GavieroMcpServer,
    endpoint: &super::McpEndpoint,
) -> Result<McpServerHandle> {
    match endpoint {
        super::McpEndpoint::Unix(path) => spawn_unix(server, path.clone()),
        super::McpEndpoint::Pipe(name) => spawn_pipe(server, name.clone()),
    }
}

#[cfg(unix)]
fn spawn_unix(server: GavieroMcpServer, socket_path: PathBuf) -> Result<McpServerHandle> {
    use tokio::net::UnixListener;

    if let Some(parent) = socket_path.parent() {
        super::transport::prepare_unix_socket_dir(parent)?;
    }
    // Remove any stale socket from a previous run.
    let _ = std::fs::remove_file(&socket_path);
    let listener = UnixListener::bind(&socket_path)
        .with_context(|| format!("binding MCP socket at {}", socket_path.display()))?;
    let (shutdown, mut shutdown_rx) = tokio::sync::broadcast::channel::<()>(1);
    let socket_path_accept = socket_path.clone();

    let join = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown_rx.recv() => {
                    tracing::info!(
                        target: "mcp_server",
                        socket = %socket_path_accept.display(),
                        "shutdown signal received"
                    );
                    break;
                }
                accept = listener.accept() => {
                    let (stream, _addr) = match accept {
                        Ok(a) => a,
                        Err(e) => {
                            tracing::warn!(target: "mcp_server", error = %e, "accept failed");
                            continue;
                        }
                    };
                    spawn_connection(&server, stream);
                }
            }
        }
    });

    Ok(McpServerHandle {
        shutdown,
        join,
        endpoint: super::McpEndpoint::Unix(socket_path),
        descriptor_path: None,
        http: None,
    })
}

#[cfg(not(unix))]
fn spawn_unix(_server: GavieroMcpServer, socket_path: PathBuf) -> Result<McpServerHandle> {
    anyhow::bail!(
        "MCP server: Unix-socket endpoint {} is not supported on this platform \
         (use a named-pipe endpoint)",
        socket_path.display()
    )
}

/// Windows: multi-instance named-pipe accept loop. A fresh pipe
/// instance must exist *before* the connected one is handed off, or a
/// fast second client hits `ERROR_FILE_NOT_FOUND` between accepts —
/// mirrors tokio's documented server pattern. The first instance sets
/// `first_pipe_instance(true)` so another process can't squat the
/// name; the default DACL (current user) is the ACL policy.
#[cfg(windows)]
fn spawn_pipe(server: GavieroMcpServer, pipe_name: String) -> Result<McpServerHandle> {
    use tokio::net::windows::named_pipe::ServerOptions;

    let mut instance = ServerOptions::new()
        .first_pipe_instance(true)
        .create(&pipe_name)
        .with_context(|| format!("creating MCP named pipe {pipe_name}"))?;
    let (shutdown, mut shutdown_rx) = tokio::sync::broadcast::channel::<()>(1);
    let pipe_name_accept = pipe_name.clone();

    let join = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown_rx.recv() => {
                    tracing::info!(
                        target: "mcp_server",
                        pipe = %pipe_name_accept,
                        "shutdown signal received"
                    );
                    break;
                }
                connected = instance.connect() => {
                    if let Err(e) = connected {
                        tracing::warn!(target: "mcp_server", error = %e, "pipe connect failed");
                        continue;
                    }
                    // Next instance first, then hand off the connected one.
                    let next = match ServerOptions::new().create(&pipe_name_accept) {
                        Ok(n) => n,
                        Err(e) => {
                            tracing::warn!(
                                target: "mcp_server",
                                error = %e,
                                "creating next pipe instance failed — accept loop stopping"
                            );
                            spawn_connection(&server, instance);
                            break;
                        }
                    };
                    let stream = std::mem::replace(&mut instance, next);
                    spawn_connection(&server, stream);
                }
            }
        }
    });

    Ok(McpServerHandle {
        shutdown,
        join,
        endpoint: super::McpEndpoint::Pipe(pipe_name),
        descriptor_path: None,
        http: None,
    })
}

#[cfg(not(windows))]
fn spawn_pipe(_server: GavieroMcpServer, pipe_name: String) -> Result<McpServerHandle> {
    anyhow::bail!("MCP server: named-pipe endpoint {pipe_name} is only supported on Windows")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::embedder::Embedder;
    use anyhow::Result as AResult;

    struct MockEmbedder;
    #[async_trait::async_trait]
    impl Embedder for MockEmbedder {
        fn name(&self) -> &str {
            "mock"
        }

        fn dimension(&self) -> usize {
            8
        }

        async fn embed(
            &self,
            text: &str,
            _purpose: crate::memory::embedder::EmbeddingPurpose,
        ) -> AResult<Vec<f32>> {
            let mut v = vec![0.0f32; 8];
            for (i, b) in text.bytes().enumerate() {
                v[i % 8] += b as f32;
            }
            let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            if norm > 0.0 {
                for x in &mut v {
                    *x /= norm;
                }
            }
            Ok(v)
        }
    }

    fn fixture() -> GavieroMcpServer {
        let embedder = Arc::new(MockEmbedder) as Arc<dyn Embedder>;
        let stores = MemoryStores::for_tests_in_memory(embedder).unwrap();
        GavieroMcpServer::with_defaults(stores, std::path::PathBuf::from("/tmp"))
    }

    #[tokio::test]
    async fn memory_search_returns_empty_on_cold_store() {
        let s = fixture();
        let out = s
            .memory_search(Parameters(MemorySearchInput {
                query: "anything".into(),
                scope_hint: None,
                limit: Some(5),
                kind: None,
            }))
            .await
            .unwrap();
        assert!(out.0.results.is_empty());
    }

    #[tokio::test]
    async fn memory_search_result_carries_ref_and_date() {
        use crate::memory::scope::{MemoryType, WriteMeta, WriteScope};
        use crate::memory::trust_defaults::MemorySource;

        let s = fixture();
        let text = "teal giraffe naming convention";
        s.stores
            .workspace()
            .store_scoped(
                &WriteScope::Workspace,
                text,
                &WriteMeta::for_source(MemorySource::LlmAnnotated).with_type(MemoryType::Decision),
            )
            .await
            .unwrap();
        let out = s
            .memory_search(Parameters(MemorySearchInput {
                query: text.into(),
                scope_hint: None,
                limit: Some(5),
                kind: None,
            }))
            .await
            .unwrap();
        let hit = out.0.results.iter().find(|r| r.text == text).expect("found");
        let want = crate::memory::schema::content_hash(text)[..8].to_string();
        assert_eq!(hit.memory_ref.as_deref(), Some(want.as_str()));
        let date = hit.date.as_deref().expect("date");
        assert_eq!(date.len(), 10, "{date}");
        let json = serde_json::to_value(hit).unwrap();
        assert_eq!(json["ref"], serde_json::json!(want));
    }

    /// C1.6: memory_search default-records-only filter excludes
    /// history rows even when retrieval ranks them at the top.
    #[tokio::test]
    async fn memory_search_default_filter_excludes_history() {
        use crate::memory::kind::MemoryKind;
        use crate::memory::scope::{MemoryType, WriteMeta, WriteScope};
        use crate::memory::trust_defaults::MemorySource;

        let s = fixture();
        // Seed two rows at the same scope: one record, one history,
        // both phrased the same so retrieval ranks them similarly.
        let scope = WriteScope::Workspace;
        let record_meta = WriteMeta::for_source(MemorySource::UserRemember)
            .with_type(MemoryType::Decision)
            .with_tag("c16-record");
        let history_meta = WriteMeta::for_source(MemorySource::RawTranscript)
            .with_kind(MemoryKind::History)
            .with_type(MemoryType::Factual)
            .with_tag("c16-history");
        let store = s.stores.workspace().clone();
        store
            .store_scoped(&scope, "purple elephant convention", &record_meta)
            .await
            .unwrap();
        store
            .store_scoped(
                &scope,
                "purple elephant convention seen in transcript",
                &history_meta,
            )
            .await
            .unwrap();

        // Default kind (None → Record) — only the record row survives.
        let out = s
            .memory_search(Parameters(MemorySearchInput {
                query: "purple elephant convention".into(),
                scope_hint: None,
                limit: Some(10),
                kind: None,
            }))
            .await
            .unwrap();
        assert!(!out.0.results.is_empty());
        for r in &out.0.results {
            // History rows are RawTranscript-sourced and tagged
            // "c16-history"; their text contains "transcript".
            assert!(
                !r.text.contains("transcript"),
                "default filter must exclude history rows: {r:?}"
            );
        }

        // Explicit kind=history — record row is excluded.
        let out = s
            .memory_search(Parameters(MemorySearchInput {
                query: "purple elephant convention".into(),
                scope_hint: None,
                limit: Some(10),
                kind: Some("history".into()),
            }))
            .await
            .unwrap();
        for r in &out.0.results {
            assert!(
                r.text.contains("transcript"),
                "history filter must exclude record rows: {r:?}"
            );
        }

        // kind=any — both can come through (ordering depends on
        // retrieval scoring; we only assert at least one of each).
        let out = s
            .memory_search(Parameters(MemorySearchInput {
                query: "purple elephant convention".into(),
                scope_hint: None,
                limit: Some(10),
                kind: Some("any".into()),
            }))
            .await
            .unwrap();
        let any_record = out.0.results.iter().any(|r| !r.text.contains("transcript"));
        let any_history = out.0.results.iter().any(|r| r.text.contains("transcript"));
        assert!(any_record, "any-filter must include records");
        assert!(any_history, "any-filter must include history");
    }

    /// BUG-1 fixture: distinct global and workspace in-memory DBs with
    /// independent rowid spaces (no single-store aliasing).
    fn split_fixture() -> GavieroMcpServer {
        let embedder = Arc::new(MockEmbedder) as Arc<dyn Embedder>;
        let stores = MemoryStores::for_tests_split_in_memory(embedder).unwrap();
        GavieroMcpServer::with_defaults(stores, std::path::PathBuf::from("/tmp"))
    }

    /// BUG-1: a Record living only in the global DB must survive the
    /// default kind filter. Pre-fix, the kind lookup was hard-coded to
    /// the workspace DB, missed the global id, and dropped the row.
    #[tokio::test]
    async fn memory_search_default_filter_sees_global_records_across_stores() {
        use crate::memory::scope::{MemoryType, WriteMeta, WriteScope};
        use crate::memory::trust_defaults::MemorySource;

        let s = split_fixture();
        let meta = WriteMeta::for_source(MemorySource::UserRemember)
            .with_type(MemoryType::Decision)
            .with_tag("bug1-global-record");
        s.stores
            .global()
            .store_scoped(&WriteScope::Global, "orange giraffe convention", &meta)
            .await
            .unwrap();

        let out = s
            .memory_search(Parameters(MemorySearchInput {
                query: "orange giraffe convention".into(),
                scope_hint: None,
                limit: Some(10),
                kind: None,
            }))
            .await
            .unwrap();
        assert!(
            out.0
                .results
                .iter()
                .any(|r| r.text.contains("orange giraffe") && r.scope == "global"),
            "global record must survive the default kind filter: {:?}",
            out.0.results
        );
    }

    /// BUG-1: id collision across DBs. Global id N is a Record while
    /// workspace id N is a History row; the default filter must use
    /// each row's kind as read from its own store. Pre-fix, the global
    /// record's kind resolved via the colliding workspace row
    /// (History) and the record was wrongly dropped.
    #[tokio::test]
    async fn memory_search_kind_filter_routes_lookup_to_owning_store_on_id_collision() {
        use crate::memory::kind::MemoryKind;
        use crate::memory::scope::{MemoryType, StoreResult, WriteMeta, WriteScope};
        use crate::memory::trust_defaults::MemorySource;

        let s = split_fixture();
        let record_meta = WriteMeta::for_source(MemorySource::UserRemember)
            .with_type(MemoryType::Decision)
            .with_tag("bug1-collision-record");
        let history_meta = WriteMeta::for_source(MemorySource::RawTranscript)
            .with_kind(MemoryKind::History)
            .with_type(MemoryType::Factual)
            .with_tag("bug1-collision-history");
        let gid = match s
            .stores
            .global()
            .store_scoped(
                &WriteScope::Global,
                "purple elephant convention",
                &record_meta,
            )
            .await
            .unwrap()
        {
            StoreResult::Inserted(id) => id,
            other => panic!("expected fresh insert, got {other:?}"),
        };
        let wid = match s
            .stores
            .workspace()
            .store_scoped(
                &WriteScope::Workspace,
                "purple elephant convention seen in transcript",
                &history_meta,
            )
            .await
            .unwrap()
        {
            StoreResult::Inserted(id) => id,
            other => panic!("expected fresh insert, got {other:?}"),
        };
        // Precondition: the ids collide across the two DBs, and each
        // DB reports a different kind for that id.
        assert_eq!(
            gid, wid,
            "fresh in-memory DBs must hand out the same first id"
        );
        assert_eq!(
            s.stores.global().get_memory_kind(gid).await.unwrap(),
            Some(MemoryKind::Record)
        );
        assert_eq!(
            s.stores.workspace().get_memory_kind(wid).await.unwrap(),
            Some(MemoryKind::History)
        );

        let out = s
            .memory_search(Parameters(MemorySearchInput {
                query: "purple elephant convention".into(),
                scope_hint: None,
                limit: Some(10),
                kind: None,
            }))
            .await
            .unwrap();
        assert!(
            out.0
                .results
                .iter()
                .any(|r| r.scope == "global" && !r.text.contains("transcript")),
            "global record must be returned despite the id collision: {:?}",
            out.0.results
        );
        // The workspace History row stays excluded under the default filter.
        assert!(
            out.0.results.iter().all(|r| !r.text.contains("transcript")),
            "history row must not leak through the default filter: {:?}",
            out.0.results
        );
    }

    /// DRIFT-2 (scope_hint): restriction semantics over the reachable
    /// levels. `"global"` returns only global rows, `"workspace"` only
    /// workspace rows, omitted merges both; folder/run hints and
    /// unknown values are loud invalid_params errors.
    #[tokio::test]
    async fn memory_search_scope_hint_restricts_levels() {
        use crate::memory::scope::{MemoryType, WriteMeta, WriteScope};
        use crate::memory::trust_defaults::MemorySource;

        let s = split_fixture();
        let meta = |tag: &str| {
            WriteMeta::for_source(MemorySource::UserRemember)
                .with_type(MemoryType::Decision)
                .with_tag(tag)
        };
        s.stores
            .global()
            .store_scoped(
                &WriteScope::Global,
                "quantum banana global fact",
                &meta("hint-global"),
            )
            .await
            .unwrap();
        s.stores
            .workspace()
            .store_scoped(
                &WriteScope::Workspace,
                "quantum banana workspace fact",
                &meta("hint-workspace"),
            )
            .await
            .unwrap();

        let search = |hint: Option<&str>| {
            let hint = hint.map(String::from);
            let s = &s;
            async move {
                s.memory_search(Parameters(MemorySearchInput {
                    query: "quantum banana fact".into(),
                    scope_hint: hint,
                    limit: Some(10),
                    kind: None,
                }))
                .await
            }
        };

        let both = search(None).await.unwrap().0.results;
        assert!(both.iter().any(|r| r.scope == "global"), "{both:?}");
        assert!(both.iter().any(|r| r.scope == "workspace"), "{both:?}");

        let only_global = search(Some("global")).await.unwrap().0.results;
        assert!(!only_global.is_empty());
        assert!(
            only_global.iter().all(|r| r.scope == "global"),
            "{only_global:?}"
        );

        let only_ws = search(Some("workspace")).await.unwrap().0.results;
        assert!(!only_ws.is_empty());
        assert!(
            only_ws.iter().all(|r| r.scope == "workspace"),
            "{only_ws:?}"
        );

        // `module` / `run` still need per-file / per-run identity that
        // does not cross the shim. `repo` is no longer in this list — the
        // server supplies its own workspace_root as the folder, so repo
        // scope is reachable (see `memory_search_reaches_repo_scope`).
        for bad in ["module", "run", "solar"] {
            match search(Some(bad)).await {
                Err(err) => {
                    assert!(err.message.contains("scope_hint"), "{bad}: {}", err.message)
                }
                Ok(_) => panic!("scope_hint {bad:?} must error"),
            }
        }

        // This fixture registers no folders, so the repo level is skipped
        // by the guard and the restriction simply matches nothing —
        // it must not error.
        let only_repo = search(Some("repo")).await.unwrap().0.results;
        assert!(
            only_repo.is_empty(),
            "no folder is registered here, so repo scope has nothing to return: {only_repo:?}"
        );
    }

    /// C1.6: unknown kinds produce a clear MCP invalid_params error,
    /// not a silent fallback.
    #[tokio::test]
    async fn memory_search_unknown_kind_is_invalid_params() {
        let s = fixture();
        let r = s
            .memory_search(Parameters(MemorySearchInput {
                query: "x".into(),
                scope_hint: None,
                limit: None,
                kind: Some("episode".into()),
            }))
            .await;
        assert!(r.is_err());
    }

    #[tokio::test]
    async fn blast_radius_rejects_empty_paths() {
        let s = fixture();
        let res = s
            .blast_radius(Parameters(BlastRadiusInput {
                paths: vec![],
                ..Default::default()
            }))
            .await;
        assert!(res.is_err());
    }

    // ── blast_radius formatting (X1) ────────────────────────────────

    /// Seeds, walk steps (every `affected` file that is not a seed, at
    /// depth 1, reached by a `Calls` edge into the first seed) and gaps.
    struct Walked {
        seeds: Vec<String>,
        steps: Vec<crate::repo_map::WalkStep>,
        gaps: Vec<String>,
    }

    fn impact(changed: &[&str], affected: &[&str], gaps: &[&str]) -> Walked {
        let own = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let seed = changed.first().copied().unwrap_or("src/seed.rs");
        let mut seen: std::collections::HashSet<&str> = changed.iter().copied().collect();
        let steps = affected
            .iter()
            .filter(|p| seen.insert(**p))
            .map(|p| crate::repo_map::WalkStep {
                file: p.to_string(),
                depth: 1,
                via: crate::repo_map::store::FileEdgeWitness {
                    source_file: p.to_string(),
                    target_file: seed.to_string(),
                    kind: crate::repo_map::store::EdgeKind::Calls,
                    source_qn: format!("{p}::caller"),
                    target_qn: format!("{seed}::target"),
                    line: 4,
                },
            })
            .collect();
        Walked {
            seeds: own(changed),
            steps,
            gaps: own(gaps),
        }
    }

    fn fmt_blast(
        w: &Walked,
        ranks: &std::collections::HashMap<String, (f64, f64)>,
        mode: BlastRadiusMode,
        limit: usize,
    ) -> BlastRadiusOutput {
        format_blast_radius(
            &w.seeds,
            &w.steps,
            &w.gaps,
            ranks,
            mode,
            crate::repo_map::store::WalkDirection::Dependents,
            limit,
        )
    }

    fn ranks(rows: &[(&str, f64)]) -> std::collections::HashMap<String, (f64, f64)> {
        rows.iter()
            .map(|(p, s)| (p.to_string(), (*s, 0.87654)))
            .collect()
    }

    fn dependent_paths(out: &BlastRadiusOutput) -> Vec<&str> {
        out.nodes
            .iter()
            .filter(|n| n.relation.is_none())
            .map(|n| n.path.as_str())
            .collect()
    }

    /// `n` dependents `d000..` with strictly decreasing scores.
    fn many(n: usize) -> (Vec<String>, std::collections::HashMap<String, (f64, f64)>) {
        let paths: Vec<String> = (0..n).map(|i| format!("src/d{i:03}.rs")).collect();
        let r = paths
            .iter()
            .enumerate()
            .map(|(i, p)| (p.clone(), (1.0 - i as f64 / 1000.0, 1.0)))
            .collect();
        (paths, r)
    }

    #[test]
    fn blast_format_bounds_dependents_and_counts_omissions() {
        for (n, limit, shown, not_shown) in [
            (0, 40, 0, 0),
            (40, 40, 40, 0),
            (41, 40, 40, 1),
            (41, 0, 0, 41),
            (250, clamp_blast_limit(Some(10_000)), 200, 50),
            (45, clamp_blast_limit(None), 40, 5),
        ] {
            let (paths, r) = many(n);
            let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
            let mut affected = vec!["src/seed.rs"];
            affected.extend(refs.iter().copied());
            let out = fmt_blast(
                &impact(&["src/seed.rs"], &affected, &["src/seed.rs"]),
                &r,
                BlastRadiusMode::Impact,
                limit,
            );
            let deps = dependent_paths(&out);
            assert_eq!(deps.len(), shown, "n={n} limit={limit}");
            assert_eq!(deps, refs[..shown].to_vec(), "best-ranked first");
            assert_eq!(out.not_shown, not_shown, "n={n} limit={limit}");
            assert_eq!(out.truncated, not_shown > 0);
            // Seed and test-gap rows survive every limit, including 0.
            assert_eq!(out.nodes.first().unwrap().relation.as_deref(), Some("changed"));
            assert_eq!(out.nodes.last().unwrap().relation.as_deref(), Some("test_gap"));
            assert_eq!(out.mode, "impact");
        }
    }

    #[test]
    fn blast_format_is_stable_for_ties_and_sql_order() {
        let r = ranks(&[
            ("src/b.rs", 0.5),
            ("src/a.rs", 0.5),
            ("src/c.rs", 0.5),
            ("src/hi.rs", 0.9),
            // Both round to 0.123; full precision decides the order.
            ("src/r2.rs", 0.1231),
            ("src/r1.rs", 0.1234),
        ]);
        let orders: [&[&str]; 2] = [
            &["src/b.rs", "src/r2.rs", "src/a.rs", "src/hi.rs", "src/c.rs", "src/r1.rs"],
            &["src/r1.rs", "src/c.rs", "src/hi.rs", "src/a.rs", "src/r2.rs", "src/b.rs"],
        ];
        let outs: Vec<String> = orders
            .iter()
            .map(|affected| {
                let out = fmt_blast(
                    &impact(&["src/seed.rs"], affected, &[]),
                    &r,
                    BlastRadiusMode::All,
                    40,
                );
                assert_eq!(
                    dependent_paths(&out),
                    ["src/hi.rs", "src/a.rs", "src/b.rs", "src/c.rs", "src/r1.rs", "src/r2.rs"]
                );
                serde_json::to_string(&out).unwrap()
            })
            .collect();
        assert_eq!(outs[0], outs[1], "SQL row order must not leak into the output");
    }

    #[test]
    fn blast_format_collapses_duplicate_seeds_and_drops_non_finite_scores() {
        let mut r = ranks(&[("src/x.rs", 0.2)]);
        r.insert("src/nan.rs".into(), (f64::NAN, f64::INFINITY));
        let out = fmt_blast(
            &impact(
                &["src/s.rs", "src/t.rs", "src/s.rs"],
                &["src/s.rs", "src/nan.rs", "src/t.rs", "src/x.rs"],
                &["src/s.rs", "src/s.rs"],
            ),
            &r,
            BlastRadiusMode::Callers,
            40,
        );
        let changed: Vec<&str> = out
            .nodes
            .iter()
            .filter(|n| n.relation.as_deref() == Some("changed"))
            .map(|n| n.path.as_str())
            .collect();
        assert_eq!(changed, ["src/s.rs", "src/t.rs"]);
        assert_eq!(dependent_paths(&out), ["src/x.rs", "src/nan.rs"], "NaN ranks last");
        let gaps = out
            .nodes
            .iter()
            .filter(|n| n.relation.as_deref() == Some("test_gap"))
            .count();
        assert_eq!(gaps, 1);
        let nan_row = out.nodes.iter().find(|n| n.path == "src/nan.rs").unwrap();
        assert!(nan_row.score.is_none() && nan_row.specificity.is_none());
        serde_json::to_string(&out).expect("non-finite scores never reach JSON");
    }

    #[test]
    fn blast_format_emits_the_compact_shape() {
        let out = fmt_blast(
            &impact(&["src/s.rs"], &["src/s.rs", "src/x.rs"], &[]),
            &ranks(&[("src/x.rs", 0.123456789)]),
            BlastRadiusMode::parse("not-a-mode"),
            40,
        );
        let v = serde_json::to_value(&out).unwrap();
        assert_eq!(v["mode"], "all", "unknown modes keep normalizing to all");
        assert_eq!(v["not_shown"], 0);
        assert_eq!(v["truncated"], false);
        let dep = &v["nodes"][1];
        assert_eq!(dep["path"], "src/x.rs");
        assert_eq!(dep["score"], 0.123);
        assert_eq!(dep["specificity"], 0.877);
        for gone in ["qualified_name", "distance", "relation"] {
            assert!(dep.get(gone).is_none(), "dependent row must not carry {gone}: {dep}");
        }
        assert_eq!(dep["depth"], 1);
        assert_eq!(dep["via"], "Calls caller -> src/s.rs::target L5");
        assert_eq!(v["direction"], "dependents");
        assert_eq!(v["nodes"][0]["relation"], "changed");
        assert!(v["nodes"][0].get("depth").is_none() && v["nodes"][0].get("via").is_none());
    }

    /// A workspace where `src/core.rs` has `callers` dependents.
    fn fan_out_workspace(callers: usize) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("core.rs"), "pub fn gv_core_target() {}\n").unwrap();
        for i in 0..callers {
            std::fs::write(
                src.join(format!("caller_{i:02}.rs")),
                format!("pub fn gv_caller_{i:02}() {{ gv_core_target(); }}\n"),
            )
            .unwrap();
        }
        dir
    }

    #[tokio::test]
    async fn blast_radius_bounds_a_real_graph() {
        let dir = fan_out_workspace(45);
        let embedder = Arc::new(MockEmbedder) as Arc<dyn Embedder>;
        let stores = MemoryStores::for_tests_in_memory(embedder).unwrap();
        let s = GavieroMcpServer::with_defaults(stores, dir.path().to_path_buf());
        let call = |limit: Option<u32>| {
            let s = s.clone();
            async move {
                s.blast_radius(Parameters(BlastRadiusInput {
                    paths: vec!["src/core.rs".into()],
                    depth: Some(1),
                    mode: Some("callers".into()),
                    limit,
                    direction: None,
                }))
                .await
                .unwrap()
                .0
            }
        };
        let default = call(None).await;
        assert_eq!(default.mode, "callers");
        assert_eq!(dependent_paths(&default).len(), 40);
        assert_eq!(default.not_shown, 5);
        assert!(default.truncated);
        let all = call(Some(200)).await;
        assert_eq!(dependent_paths(&all).len(), 45);
        assert!(!all.truncated);
        // The description's "~30-40 per row" hint: rows here use short
        // paths, so they must come in under the top of that band.
        let bytes = serde_json::to_string(&all).unwrap().len();
        let per_row = bytes.div_ceil(4) / all.nodes.len();
        assert!(per_row <= 40, "{per_row} estimated tokens per row");
        assert_eq!(
            dependent_paths(&default),
            dependent_paths(&all)[..40].to_vec(),
            "the limit keeps the best-ranked prefix"
        );
        let none = call(Some(0)).await;
        assert!(dependent_paths(&none).is_empty());
        assert_eq!(none.not_shown, 45);
        assert_eq!(none.nodes[0].path, "src/core.rs");
    }

    /// `src/top.rs::top` calls `src/mid.rs::mid`, which calls
    /// `src/core.rs::target`.
    fn chain_workspace() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        std::fs::write(src.join("lib.rs"), "mod core;\nmod mid;\nmod top;\n").unwrap();
        std::fs::write(src.join("core.rs"), "pub fn target() {}\n").unwrap();
        std::fs::write(src.join("mid.rs"), "use crate::core::target;\npub fn mid() { target(); }\n").unwrap();
        std::fs::write(src.join("top.rs"), "use crate::mid::mid;\npub fn top() { mid(); }\n").unwrap();
        dir
    }

    async fn blast(
        s: &GavieroMcpServer,
        path: &str,
        direction: Option<&str>,
    ) -> Result<BlastRadiusOutput, ErrorData> {
        s.blast_radius(Parameters(BlastRadiusInput {
            paths: vec![path.into()],
            depth: Some(2),
            direction: direction.map(str::to_string),
            ..Default::default()
        }))
        .await
        .map(|j| j.0)
    }

    fn row<'a>(out: &'a BlastRadiusOutput, path: &str) -> &'a BlastRadiusRelation {
        out.nodes
            .iter()
            .find(|n| n.path == path && n.relation.is_none())
            .unwrap_or_else(|| panic!("{path} not ranked: {:?}", out.nodes))
    }

    #[tokio::test]
    async fn blast_radius_reports_depth_and_via() {
        let dir = chain_workspace();
        let s = refs_server(dir.path());
        let out = blast(&s, "src/core.rs", None).await.unwrap();
        assert_eq!(out.direction, "dependents");
        let mid = row(&out, "src/mid.rs");
        assert_eq!(mid.depth, Some(1));
        let via = mid.via.as_deref().unwrap();
        assert!(via.starts_with("Calls mid -> src/core.rs::target L"), "{via}");
        assert_eq!(row(&out, "src/top.rs").depth, Some(2));
    }

    #[tokio::test]
    async fn blast_radius_walks_dependencies() {
        let dir = chain_workspace();
        let s = refs_server(dir.path());
        let out = blast(&s, "src/top.rs", Some("dependencies")).await.unwrap();
        assert_eq!(out.direction, "dependencies");
        assert_eq!(row(&out, "src/mid.rs").depth, Some(1));
        assert_eq!(row(&out, "src/core.rs").depth, Some(2));
    }

    #[tokio::test]
    async fn blast_radius_rejects_an_unknown_direction() {
        let dir = chain_workspace();
        let s = refs_server(dir.path());
        let err = blast(&s, "src/core.rs", Some("sideways")).await.unwrap_err();
        assert!(err.message.contains("dependencies"), "{}", err.message);
    }

    // ── symbol_refs ─────────────────────────────────────────────────

    /// `src/caller.rs::calls_it` calls `src/core.rs::target`.
    fn refs_workspace() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        std::fs::write(src.join("lib.rs"), "mod core;\nmod caller;\n").unwrap();
        std::fs::write(src.join("core.rs"), "pub fn target() {}\n").unwrap();
        std::fs::write(
            src.join("caller.rs"),
            "use crate::core::target;\npub fn calls_it() { target(); }\n",
        )
        .unwrap();
        dir
    }

    fn refs_server(dir: &std::path::Path) -> GavieroMcpServer {
        let embedder = Arc::new(MockEmbedder) as Arc<dyn Embedder>;
        let stores = MemoryStores::for_tests_in_memory(embedder).unwrap();
        GavieroMcpServer::with_defaults(stores, dir.to_path_buf())
    }

    async fn refs_of(
        s: &GavieroMcpServer,
        qn: &str,
        direction: Option<&str>,
        limit: Option<u32>,
    ) -> Result<SymbolRefsOutput, ErrorData> {
        s.symbol_refs(Parameters(SymbolRefsInput {
            qualified_name: qn.into(),
            direction: direction.map(str::to_string),
            limit,
        }))
        .await
        .map(|j| j.0)
    }

    #[tokio::test]
    async fn symbol_refs_lists_callers_and_callees() {
        let dir = refs_workspace();
        let s = refs_server(dir.path());
        let callers = refs_of(&s, "src/core.rs::target", Some("callers"), None).await.unwrap();
        assert!(
            callers.refs.iter().any(|r| r.role == "caller"
                && r.qualified_name == "src/caller.rs::calls_it"
                && r.path == "src/caller.rs"
                && r.kind == "Calls"
                && r.line == Some(2)),
            "{:?}",
            callers.refs
        );
        assert!(callers.refs.iter().all(|r| r.role == "caller"));

        let callees = refs_of(&s, "src/caller.rs::calls_it", None, None).await.unwrap();
        assert!(
            callees.refs.iter().any(|r| r.role == "callee"
                && r.qualified_name == "src/core.rs::target"
                && r.path == "src/core.rs"
                && r.line == Some(1)),
            "{:?}",
            callees.refs
        );
        assert_eq!(callees.qualified_name, "src/caller.rs::calls_it");
    }

    #[tokio::test]
    async fn symbol_refs_rejects_a_bare_path_and_unknown_symbols() {
        let dir = refs_workspace();
        let s = refs_server(dir.path());
        let bare = refs_of(&s, "src/core.rs", None, None).await.unwrap_err();
        assert!(bare.message.contains("blast_radius"), "{}", bare.message);
        let unknown = refs_of(&s, "src/core.rs::nope", None, None).await.unwrap_err();
        assert!(unknown.message.contains("node_doc"), "{}", unknown.message);
        let sideways = refs_of(&s, "src/core.rs::target", Some("sideways"), None)
            .await
            .unwrap_err();
        assert!(sideways.message.contains("direction"), "{}", sideways.message);
    }

    #[tokio::test]
    async fn symbol_refs_respects_limit() {
        let dir = refs_workspace();
        let s = refs_server(dir.path());
        let out = refs_of(&s, "src/core.rs::target", None, Some(0)).await.unwrap();
        assert!(out.refs.is_empty());
        assert!(out.not_shown >= 1);
        assert!(out.truncated);
    }

    // ── observation ownership (X4) ──────────────────────────────────

    #[derive(Default)]
    struct RecordingObserver(std::sync::Mutex<Vec<McpCallLogEntry>>);

    impl McpToolCallObserver for RecordingObserver {
        fn on_tool_call(&self, entry: &McpCallLogEntry) {
            self.0.lock().unwrap().push(entry.clone());
        }
    }

    impl RecordingObserver {
        fn take(&self) -> Vec<McpCallLogEntry> {
            std::mem::take(&mut *self.0.lock().unwrap())
        }
    }

    struct FailingSink;

    #[async_trait::async_trait]
    impl MemorySignalSink for FailingSink {
        async fn flag(
            &self,
            _req: MemoryFlagRequest,
        ) -> anyhow::Result<super::super::signal::MemoryFlagOutcome> {
            anyhow::bail!("writer unavailable")
        }
    }

    fn observed_server(
        root: &std::path::Path,
    ) -> (GavieroMcpServer, Arc<RecordingObserver>) {
        let recorder = Arc::new(RecordingObserver::default());
        let embedder = Arc::new(MockEmbedder) as Arc<dyn Embedder>;
        let stores = MemoryStores::for_tests_in_memory(embedder).unwrap();
        let s = GavieroMcpServer::new(
            stores,
            root.to_path_buf(),
            recorder.clone() as Arc<dyn McpToolCallObserver>,
            RetrievalConfig::default(),
            RerankConfig::default(),
            None,
        );
        (s, recorder)
    }

    /// Serve `server` over an in-memory duplex and connect a real rmcp
    /// client — the same path a shim connection takes.
    async fn mcp_client(
        server: &GavieroMcpServer,
    ) -> rmcp::service::RunningService<rmcp::RoleClient, ()> {
        let (client_end, server_end) = tokio::io::duplex(256 * 1024);
        spawn_connection(server, server_end);
        let (r, w) = tokio::io::split(client_end);
        ().serve(rmcp::transport::async_rw::AsyncRwTransport::new_client(r, w))
            .await
            .expect("client initialize")
    }

    /// One call through either entry point: `Ok(output)` or `Err(message)`.
    async fn invoke(
        via_mcp: Option<&rmcp::service::RunningService<rmcp::RoleClient, ()>>,
        server: &GavieroMcpServer,
        name: &str,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        match via_mcp {
            None => server.call_tool_in_process(name, args).await,
            Some(client) => {
                let mut params = CallToolRequestParams::new(name.to_string());
                if let serde_json::Value::Object(map) = args {
                    params = params.with_arguments(map);
                }
                match client.peer().call_tool(params).await {
                    Ok(r) if r.is_error == Some(true) => Err(format!("{:?}", r.content)),
                    Ok(r) => Ok(r.structured_content.unwrap_or(serde_json::Value::Null)),
                    Err(e) => Err(e.to_string()),
                }
            }
        }
    }

    /// `(tool, args, expect_ok)` covering a success and the failure kinds
    /// of every advertised tool except the gate-only cases tested below.
    fn observation_cases() -> Vec<(&'static str, serde_json::Value, bool)> {
        use serde_json::json;
        vec![
            ("memory_search", json!({"query": "x"}), true),
            ("memory_search", json!({}), false),
            ("memory_search", json!({"query": "x", "kind": "episode"}), false),
            ("blast_radius", json!({"paths": ["src/core.rs"]}), true),
            ("blast_radius", json!({"paths": ["src/core.rs"], "limit": 0}), true),
            ("blast_radius", json!({"paths": []}), false),
            ("blast_radius", json!({"paths": ["a"], "limit": -1}), false),
            ("blast_radius", json!({"paths": ["a"], "limit": 1.5}), false),
            ("blast_radius", json!({"paths": ["a"], "limit": "10"}), false),
            ("node_doc", json!({"path": "src/core.rs"}), true),
            ("node_doc", json!({"path": 7}), false),
            ("memory_get", json!({"id": 1, "scope": "workspace"}), true),
            ("memory_get", json!({"id": 1, "scope": "repo"}), true),
            ("memory_get", json!({"id": 1, "scope": "cosmic"}), false),
            ("memory_ping", json!({"nonce": "n", "depth": 0}), true),
            ("memory_ping", json!({"nonce": "n", "depth": 300}), false),
            ("memory_flag", json!({"id": 1, "scope": "workspace", "reason": "stale"}), true),
            ("memory_flag", json!({"id": 1, "scope": "workspace", "reason": "  "}), false),
            ("memory_flag", json!({"id": 1, "scope": "cosmic", "reason": "stale"}), false),
            ("memory_flag", json!({"id": 1, "scope": "workspace"}), false),
            ("repo_outline", json!({}), true),
            ("symbol_search", json!({"query": "  "}), false),
            ("symbol_doc", json!({"qualified_name": "src/core.rs::nope"}), false),
            ("definitely_not_a_tool", json!({}), false),
        ]
    }

    #[tokio::test]
    async fn every_invocation_is_observed_exactly_once_on_both_entry_points() {
        let dir = fan_out_workspace(3);
        let sink = Arc::new(RecordingSink {
            accepted: true,
            ..Default::default()
        });
        let (s, recorder) = observed_server(dir.path());
        let s = s.with_signal_sink(sink.clone()).with_symbol_enrichment(true);
        let client = mcp_client(&s).await;

        for via_mcp in [false, true] {
            let path = if via_mcp { "mcp" } else { "in-process" };
            let flags_before = sink.seen.lock().unwrap().len();
            for (tool, args, expect_ok) in observation_cases() {
                let result = invoke(via_mcp.then_some(&client), &s, tool, args.clone()).await;
                assert_eq!(result.is_ok(), expect_ok, "{path} {tool} {args}: {result:?}");
                let rows = recorder.take();
                assert_eq!(rows.len(), 1, "{path} {tool} {args}: one row per invocation");
                let row = &rows[0];
                assert_eq!(row.tool_name, tool);
                assert_eq!(row.input, args, "{path} {tool}: input recorded as sent");
                match &result {
                    Ok(output) => {
                        assert!(row.error.is_none(), "{path} {tool}");
                        assert_eq!(&row.output, output, "{path} {tool}: logical payload once");
                    }
                    Err(_) => {
                        assert!(row.error.is_some(), "{path} {tool} {args}");
                        assert!(row.output.is_null(), "{path} {tool}: no payload on failure");
                    }
                }
            }
            assert_eq!(
                sink.seen.lock().unwrap().len() - flags_before,
                1,
                "{path}: exactly one signal, from the one successful flag"
            );
        }
        client.cancel().await.ok();
    }

    /// X8: the final payloads are identical through both dispatch paths,
    /// byte for byte as compact JSON.
    #[tokio::test]
    async fn both_entry_points_return_the_same_logical_payload() {
        let dir = fan_out_workspace(45);
        let sink = Arc::new(RecordingSink {
            accepted: true,
            ..Default::default()
        });
        let (s, _rec) = observed_server(dir.path());
        let s = s.with_signal_sink(sink).with_symbol_enrichment(true);
        let client = mcp_client(&s).await;
        let mut compared = 0;
        for (tool, args, expect_ok) in observation_cases() {
            if !expect_ok {
                continue;
            }
            let local = invoke(None, &s, tool, args.clone()).await.unwrap();
            let remote = invoke(Some(&client), &s, tool, args.clone()).await.unwrap();
            assert_eq!(
                serde_json::to_string(&local).unwrap(),
                serde_json::to_string(&remote).unwrap(),
                "{tool} {args}"
            );
            compared += 1;
        }
        assert!(compared >= 8, "{compared}");
        client.cancel().await.ok();
    }

    #[tokio::test]
    async fn gate_rejections_are_observed_on_both_entry_points() {
        let dir = fan_out_workspace(1);
        let (denied, denied_rec) = observed_server(dir.path());
        let denied = denied.with_permissions(super::super::McpPermissions {
            allow: vec![],
            deny: vec!["gaviero:blast_radius".into()],
        });
        let (hidden, hidden_rec) = observed_server(dir.path());
        let hidden = hidden.with_exposed_tools(vec!["memory_search".into()]);
        // Enrichment off: both symbol tools are hidden, not just failing.
        let (plain, plain_rec) = observed_server(dir.path());
        let (unwired, unwired_rec) = observed_server(dir.path());
        let failing = observed_server(dir.path());
        let failing_rec = failing.1.clone();
        let failing = failing.0.with_signal_sink(Arc::new(FailingSink));

        let flag = serde_json::json!({"id": 1, "scope": "workspace", "reason": "r"});
        let cases: Vec<(&GavieroMcpServer, &RecordingObserver, &str, serde_json::Value)> = vec![
            (&denied, &*denied_rec, "blast_radius", serde_json::json!({"paths": ["src/core.rs"]})),
            (&hidden, &*hidden_rec, "node_doc", serde_json::json!({"path": "src/core.rs"})),
            (&plain, &*plain_rec, "symbol_search", serde_json::json!({"query": "x"})),
            (&plain, &*plain_rec, "symbol_doc", serde_json::json!({"qualified_name": "a::b"})),
            (&unwired, &*unwired_rec, "memory_flag", flag.clone()),
            (&failing, &*failing_rec, "memory_flag", flag),
        ];
        for (server, rec, tool, args) in cases {
            let client = mcp_client(server).await;
            for via_mcp in [false, true] {
                let result = invoke(via_mcp.then_some(&client), server, tool, args.clone()).await;
                assert!(result.is_err(), "{tool} via_mcp={via_mcp}: {result:?}");
                let rows = rec.take();
                assert_eq!(rows.len(), 1, "{tool} via_mcp={via_mcp}");
                assert_eq!(rows[0].tool_name, tool);
                assert!(rows[0].error.is_some());
                assert!(rows[0].output.is_null());
            }
            client.cancel().await.ok();
        }
    }

    /// The in-process path preserves the exact error text callers saw
    /// before observation moved outward.
    #[tokio::test]
    async fn in_process_errors_keep_their_messages() {
        let (s, _rec) = observed_server(std::path::Path::new("/tmp"));
        let err = s
            .call_tool_in_process("memory_flag", serde_json::json!({"id": 1, "scope": "workspace", "reason": "r"}))
            .await
            .unwrap_err();
        assert!(err.contains("mcp.flag.enabled"), "{err}");
        let err = s
            .call_tool_in_process("blast_radius", serde_json::json!({"paths": ["a"], "limit": -1}))
            .await
            .unwrap_err();
        assert!(err.starts_with("invalid arguments for blast_radius"), "{err}");
    }

    /// A timed-out `blast_radius` is cancelled, not abandoned: its blocking
    /// work stops instead of running on after the caller gave up, and the
    /// next call works normally.
    #[tokio::test]
    async fn a_timed_out_blast_radius_stops_its_work() {
        let dir = fan_out_workspace(5);
        let mut s = outline_server(dir.path());
        s.blast_test_delay = Duration::from_millis(400);
        s.graph_query_timeout = Duration::from_millis(50);
        let input = || BlastRadiusInput {
            paths: vec!["src/core.rs".into()],
            ..Default::default()
        };
        let err = match s.blast_radius(Parameters(input())).await {
            Err(e) => e,
            Ok(_) => panic!("expected the timeout"),
        };
        assert!(err.message.contains("timed out"), "{}", err.message);
        // Give the abandoned job time to finish if it were still running.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(
            s.blast_completed.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the cancelled query must not run to completion"
        );

        s.blast_test_delay = Duration::ZERO;
        s.graph_query_timeout = GRAPH_QUERY_TIMEOUT;
        let out = s.blast_radius(Parameters(input())).await.unwrap().0;
        assert_eq!(out.nodes[0].path, "src/core.rs");
        assert_eq!(s.blast_completed.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn serve_survives_discover_then_initialize() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let (client, server_end) = tokio::io::duplex(8192);
        spawn_connection(&fixture(), server_end);
        let (client_r, mut client_w) = tokio::io::split(client);
        let mut client_r = BufReader::new(client_r);

        client_w
            .write_all(
                br#"{"jsonrpc":"2.0","id":"server-discover-probe-1","method":"server/discover","params":{}}
"#,
            )
            .await
            .unwrap();
        client_w.flush().await.unwrap();

        let mut probe = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            client_r.read_line(&mut probe),
        )
        .await
        .expect("timed out waiting for discover error")
        .unwrap();
        let probe_json: serde_json::Value = serde_json::from_str(probe.trim()).unwrap();
        assert_eq!(probe_json["id"], "server-discover-probe-1");
        assert_eq!(probe_json["error"]["code"], -32601);

        client_w
            .write_all(
                br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"gaviero-test","version":"0"}}}
"#,
            )
            .await
            .unwrap();
        client_w.flush().await.unwrap();

        let mut init = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            client_r.read_line(&mut init),
        )
        .await
        .expect("timed out waiting for initialize result")
        .unwrap();
        let init_json: serde_json::Value = serde_json::from_str(init.trim()).unwrap();
        assert!(
            init_json.get("result").is_some(),
            "initialize must succeed after discover probe, got {init_json}"
        );
        assert_eq!(init_json["id"], 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn server_accepts_unix_socket_connection() {
        // Smoke test: the accept loop binds the socket, accepts a
        // connection, and doesn't crash. Full MCP protocol
        // exercise (initialize + tools/list + tools/call) would need
        // `rmcp` with the `client` feature — see tests in the
        // `mcp::server::tests` for handler-level coverage.
        use tokio::net::UnixStream;
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("mcp.sock");
        let server = fixture();
        let handle =
            spawn_mcp_server(server, &super::super::McpEndpoint::Unix(sock.clone())).unwrap();

        // Retry connect briefly so accept loop is listening.
        let mut attempts = 0;
        loop {
            if UnixStream::connect(&sock).await.is_ok() {
                break;
            }
            attempts += 1;
            if attempts > 10 {
                panic!("shim connect never succeeded");
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        handle.shutdown().await;
        assert!(
            !sock.exists(),
            "socket file should be cleaned up on shutdown"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn server_accepts_named_pipe_connections() {
        // Windows mirror of the unix accept smoke test, plus a second
        // concurrent client to exercise the multi-instance re-create
        // step in the accept loop.
        use tokio::net::windows::named_pipe::ClientOptions;
        let pipe_name = format!(r"\\.\pipe\gaviero-test-{}", std::process::id());
        let server = fixture();
        let handle =
            spawn_mcp_server(server, &super::super::McpEndpoint::Pipe(pipe_name.clone())).unwrap();

        let mut clients = Vec::new();
        for _ in 0..2 {
            let mut attempts = 0;
            loop {
                match ClientOptions::new().open(&pipe_name) {
                    Ok(c) => {
                        clients.push(c);
                        break;
                    }
                    Err(_) => {
                        attempts += 1;
                        if attempts > 10 {
                            panic!("pipe connect never succeeded");
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    }
                }
            }
        }

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn descriptor_written_and_removed_on_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let embedder = Arc::new(MockEmbedder) as Arc<dyn Embedder>;
        let stores = MemoryStores::for_tests_in_memory(embedder).unwrap();
        let server = GavieroMcpServer::with_defaults(stores, dir.path().to_path_buf());
        #[cfg(windows)]
        let endpoint = super::super::McpEndpoint::Pipe(format!(
            r"\\.\pipe\gaviero-desc-{}",
            std::process::id()
        ));
        #[cfg(unix)]
        let endpoint = super::super::McpEndpoint::Unix(dir.path().join("mcp.sock"));
        let handle = spawn_mcp_server(server, &endpoint)
            .unwrap()
            .with_endpoint_descriptor(dir.path());
        let path = crate::mcp::endpoint_file::McpEndpointDescriptor::path(dir.path());
        assert!(
            path.is_file(),
            "descriptor should exist at {}",
            path.display()
        );
        let desc = crate::mcp::endpoint_file::read_descriptor(&path).unwrap();
        assert_eq!(desc.pid, std::process::id());
        handle.shutdown().await;
        assert!(!path.exists(), "descriptor should be removed on shutdown");
    }

    #[tokio::test]
    async fn node_doc_includes_qualified_name() {
        let s = fixture();
        let out = s
            .node_doc(Parameters(NodeDocInput {
                path: "src/lib.rs".into(),
            }))
            .await
            .unwrap();
        assert_eq!(out.0.path, "src/lib.rs");
        assert_eq!(out.0.qualified_name, "src/lib.rs");
    }

    /// A long, realistic path so the per-symbol cost check below is not
    /// flattered by short names.
    const NODE_DOC_PATH: &str = "crates/gaviero-core/src/repo_map/node_doc_fixture.rs";

    fn node_doc_workspace() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(NODE_DOC_PATH);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            &file,
            "pub fn gv_alpha() {}\n\npub struct GvBeta;\n\npub fn gv_gamma(x: u32) -> u32 { x }\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("README.md"), "# not source\n").unwrap();
        dir
    }

    fn node_doc_server(dir: &std::path::Path) -> GavieroMcpServer {
        let embedder = Arc::new(MockEmbedder) as Arc<dyn Embedder>;
        let stores = MemoryStores::for_tests_in_memory(embedder).unwrap();
        GavieroMcpServer::with_defaults(stores, dir.to_path_buf()).with_symbol_enrichment(true)
    }

    async fn node_doc_of(s: &GavieroMcpServer, path: &str) -> NodeDoc {
        s.node_doc(Parameters(NodeDocInput { path: path.into() }))
            .await
            .unwrap()
            .0
    }

    #[tokio::test]
    async fn node_doc_returns_lines_without_duplicate_signatures() {
        let dir = node_doc_workspace();
        let s = node_doc_server(dir.path());
        let out = node_doc_of(&s, NODE_DOC_PATH).await;

        let by_name: std::collections::HashMap<&str, &NodeDocSymbol> = out
            .symbols
            .iter()
            .map(|sym| (sym.qualified_name.rsplit("::").next().unwrap(), sym))
            .collect();
        assert_eq!(by_name["gv_alpha"].line, Some(1), "stored row 0 is line 1");
        assert_eq!(by_name["GvBeta"].line, Some(3));
        assert_eq!(by_name["gv_gamma"].line, Some(5));
        for sym in &out.symbols {
            assert!(sym.qualified_name.starts_with(&format!("{NODE_DOC_PATH}::")));
            assert!(sym.signature.is_none(), "unenriched rows carry no signature");
        }
        assert!(out.note.is_none());

        let v = serde_json::to_value(&out).unwrap();
        assert!(v.get("signatures").is_none(), "legacy list is gone: {v}");
        assert!(!super::super::telemetry_sink::output_is_empty(&v));

        // The description's "~15-25 per symbol" hint: the marginal cost of
        // a symbol row, measured with a long path and real lines (the fixed
        // header is paid once per call).
        let bytes = serde_json::to_string(&out).unwrap().len();
        let mut header_only = out.clone();
        header_only.symbols.clear();
        let header = serde_json::to_string(&header_only).unwrap().len();
        let per_symbol = (bytes - header).div_ceil(4) / out.symbols.len();
        assert!((15..=25).contains(&per_symbol), "{per_symbol} estimated tokens per symbol");
    }

    #[tokio::test]
    async fn node_doc_keeps_real_enriched_signatures_and_symbol_doc_chaining() {
        let dir = node_doc_workspace();
        let s = node_doc_server(dir.path());
        // Build the graph, then add enrichment rows the way `--enrich` would.
        node_doc_of(&s, NODE_DOC_PATH).await;
        let store = crate::repo_map::store::GraphStore::open(&s.graph_db_path).unwrap();
        let enrich = |symbol: &str, signature: &str, doc: &str| {
            store
                .upsert_symbol_doc(&crate::repo_map::store::SymbolDoc {
                    qualified_name: format!("{NODE_DOC_PATH}::{symbol}"),
                    file_path: NODE_DOC_PATH.into(),
                    file_hash: None,
                    signature: signature.into(),
                    bounds: String::new(),
                    doc: doc.into(),
                    role_summary: String::new(),
                    embedding: None,
                })
                .unwrap();
        };
        enrich("gv_gamma", "pub fn gv_gamma(x: u32) -> u32", "Doubles nothing.");
        // An enriched row whose signature is only the name.
        enrich("GvBeta", "GvBeta", "");

        let out = node_doc_of(&s, NODE_DOC_PATH).await;
        let sym = |name: &str| {
            out.symbols
                .iter()
                .find(|x| x.qualified_name.ends_with(&format!("::{name}")))
                .unwrap()
        };
        assert_eq!(
            sym("gv_gamma").signature.as_deref(),
            Some("pub fn gv_gamma(x: u32) -> u32")
        );
        assert_eq!(sym("gv_gamma").doc_snippet.as_deref(), Some("Doubles nothing."));
        assert_eq!(sym("gv_gamma").line, Some(5));
        assert!(sym("GvBeta").signature.is_none());
        assert!(sym("gv_alpha").signature.is_none());

        let chained = s
            .symbol_doc(Parameters(SymbolDocInput {
                qualified_name: sym("gv_gamma").qualified_name.clone(),
            }))
            .await
            .unwrap()
            .0;
        assert_eq!(chained.signature, "pub fn gv_gamma(x: u32) -> u32");
    }

    #[tokio::test]
    async fn node_doc_explains_empty_results_from_persisted_status() {
        let dir = node_doc_workspace();
        let root = dir.path();
        std::fs::write(root.join("mods.rs"), "mod a;\n// nothing defined here\n").unwrap();
        let mut big = String::from("pub fn gv_big() {}\n");
        while big.len() <= crate::repo_map::extraction::MAX_PARSE_BYTES {
            big.push_str("// padding padding padding padding padding padding\n");
        }
        std::fs::write(root.join("big.rs"), big).unwrap();
        std::fs::write(
            root.join("parser.c"),
            "/* Automatically @generated by tree-sitter v0.25.10 */\nint f(void) { return 0; }\n",
        )
        .unwrap();
        std::fs::write(root.join("bad.rs"), [0xffu8, 0xfe, 0x00]).unwrap();
        let s = node_doc_server(root);

        for (path, status) in [
            ("README.md", "not_indexed"),
            ("src/absent.rs", "not_indexed"),
            ("crates", "not_indexed"),
            ("mods.rs", "no_definitions"),
            ("big.rs", "parse_size_excluded"),
            ("parser.c", "generated_excluded"),
            ("bad.rs", "read_failed"),
        ] {
            let out = node_doc_of(&s, path).await;
            assert!(out.symbols.is_empty(), "{path}");
            assert_eq!(out.status.as_deref(), Some(status), "{path}");
            assert!(out.note.as_deref().is_some_and(|n| !n.is_empty()), "{path}");
            let v = serde_json::to_value(&out).unwrap();
            assert!(super::super::telemetry_sink::output_is_empty(&v), "{path}: {v}");
        }
        // A nonempty result carries neither field.
        let full = node_doc_of(&s, NODE_DOC_PATH).await;
        assert!(full.status.is_none() && full.note.is_none());

        // A graph built before statuses existed says `unknown`, not a guess.
        let conn = rusqlite::Connection::open(&s.graph_db_path).unwrap();
        conn.execute("DELETE FROM file_extraction WHERE file_path = 'mods.rs'", [])
            .unwrap();
        drop(conn);
        assert_eq!(node_doc_of(&s, "mods.rs").await.status.as_deref(), Some("unknown"));
    }

    #[test]
    fn node_doc_status_vocabulary_maps_every_outcome() {
        use crate::repo_map::extraction::ExtractionOutcome;
        let mut notes = std::collections::HashSet::new();
        for o in ExtractionOutcome::ALL {
            let (status, note) = super::super::tools::node_doc_empty_status(Some(o.as_str()), true);
            assert_eq!(status, o.as_str());
            assert!(!note.is_empty() && !note.contains("unrecognised"), "{status}");
            notes.insert(note);
        }
        assert_eq!(notes.len(), ExtractionOutcome::ALL.len(), "one distinct note per outcome");
        assert_eq!(super::super::tools::node_doc_empty_status(None, true).0, "unknown");
        assert_eq!(super::super::tools::node_doc_empty_status(None, false).0, "not_indexed");
        let (status, note) = super::super::tools::node_doc_empty_status(Some("from_the_future"), true);
        assert_eq!(status, "from_the_future");
        assert!(note.contains("unrecognised"));
    }

    #[tokio::test]
    async fn memory_ping_records_nonce_and_depth() {
        let ledger = ProbeLedger::new();
        let s = fixture().with_probe_ledger(ledger.clone());
        let out = s
            .memory_ping(Parameters(MemoryPingInput {
                nonce: "probe-nonce".into(),
                depth: 1,
            }))
            .await
            .unwrap()
            .0;
        assert_eq!(out.depth, 1);
        assert_eq!(out.receipt.len(), 12);
        assert!(!out.workspace_id.is_empty());
        let recs = ledger.records_for_nonce("probe-nonce");
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].depth, 1);
        assert_eq!(recs[0].receipt, out.receipt);
    }

    #[tokio::test]
    async fn memory_ping_without_ledger_still_answers() {
        let s = fixture();
        let out = s
            .memory_ping(Parameters(MemoryPingInput {
                nonce: "no-ledger".into(),
                depth: 0,
            }))
            .await
            .unwrap()
            .0;
        assert_eq!(out.depth, 0);
        assert_eq!(out.receipt.len(), 12);
        assert!(!out.workspace_id.is_empty());
    }

    /// PR-4: `memory_get` routes by the scope string to the owning
    /// store (disambiguating colliding ids), returns the full row,
    /// treats misses (and rows at another level) as empty results, and
    /// rejects folder scopes when the registry has no folder for the
    /// server's root (`split_fixture` registers none).
    #[tokio::test]
    async fn memory_get_returns_row_per_scope_and_empty_on_miss() {
        use crate::memory::scope::{MemoryType, StoreResult, WriteMeta, WriteScope};
        use crate::memory::trust_defaults::MemorySource;

        let s = split_fixture();
        let meta = |tag: &str| {
            WriteMeta::for_source(MemorySource::UserRemember)
                .with_type(MemoryType::Decision)
                .with_tag(tag)
        };
        let gid = match s
            .stores
            .global()
            .store_scoped(
                &WriteScope::Global,
                "global memo about lighthouses",
                &meta("get-global"),
            )
            .await
            .unwrap()
        {
            StoreResult::Inserted(id) => id,
            other => panic!("expected insert, got {other:?}"),
        };
        let wid = match s
            .stores
            .workspace()
            .store_scoped(
                &WriteScope::Workspace,
                "workspace memo about beacons",
                &meta("get-workspace"),
            )
            .await
            .unwrap()
        {
            StoreResult::Inserted(id) => id,
            other => panic!("expected insert, got {other:?}"),
        };
        // Fresh in-memory DBs: the ids collide, which is exactly why
        // the scope parameter exists.
        assert_eq!(gid, wid);

        let get = |id: i64, scope: &str| {
            let scope = scope.to_string();
            let s = &s;
            async move { s.memory_get(Parameters(MemoryGetInput { id, scope })).await }
        };

        let row = get(gid, "global")
            .await
            .unwrap()
            .0
            .memory
            .expect("global row");
        assert_eq!(row.id, gid);
        assert_eq!(row.scope, "global");
        assert_eq!(row.kind, "record");
        assert!(row.text.contains("lighthouses"), "{row:?}");
        assert_eq!(row.tag.as_deref(), Some("get-global"));
        assert_eq!(row.source, "user_remember");

        let row = get(wid, "workspace")
            .await
            .unwrap()
            .0
            .memory
            .expect("workspace row");
        assert_eq!(row.scope, "workspace");
        assert!(row.text.contains("beacons"), "{row:?}");

        // Miss (id that exists in neither store) → empty result.
        let out = get(gid + 999, "workspace").await.unwrap();
        assert!(out.0.memory.is_none());
        // The workspace row asked for as a run row → a miss, not the row.
        let out = get(wid, "run").await.unwrap();
        assert!(out.0.memory.is_none(), "a row at another level is a miss");

        // Folder scopes with no folder store, and unknown values → loud invalid_params.
        for bad in ["repo", "module", "cosmic"] {
            match get(gid, bad).await {
                Err(err) => assert!(
                    err.message.contains("memory_get.scope"),
                    "{bad}: {}",
                    err.message
                ),
                Ok(_) => panic!("scope {bad:?} must error"),
            }
        }
    }

    /// A server whose registry has the workspace root registered as a
    /// folder — i.e. what production looks like. `split_fixture` cannot
    /// exercise repo scope because `for_tests_split_in_memory` registers
    /// no folders at all.
    fn folder_fixture(root: &std::path::Path, global_dir: &std::path::Path) -> GavieroMcpServer {
        let embedder = Arc::new(MockEmbedder) as Arc<dyn Embedder>;
        let workspace = crate::workspace::Workspace::single_folder(root.to_path_buf());
        let stores = MemoryStores::open_with_paths(
            root,
            &workspace,
            embedder,
            "mock".to_string(),
            &global_dir.join("global.db"),
        )
        .expect("open registry");
        GavieroMcpServer::with_defaults(stores, root.to_path_buf())
    }

    /// Repo-scope memories must be reachable from the MCP surface: the
    /// server supplies its own `workspace_root` as the folder, so
    /// `MemoryScope::levels()` includes Repo. Before this, `folder = None`
    /// meant every repo-scoped row was invisible to subprocess agents —
    /// in a mature workspace that is the majority of the corpus.
    #[tokio::test]
    async fn memory_search_reaches_repo_scope() {
        use crate::memory::scope::{MemoryType, WriteMeta, WriteScope};
        use crate::memory::trust_defaults::MemorySource;

        let root = tempfile::tempdir().unwrap();
        let global = tempfile::tempdir().unwrap();
        let s = folder_fixture(root.path(), global.path());
        let repo_id = crate::memory::hash_path(root.path());

        let meta = WriteMeta::for_source(MemorySource::UserRemember)
            .with_type(MemoryType::Decision)
            .with_tag("repo-reachable");
        s.stores
            .store_scoped(
                &WriteScope::Repo {
                    repo_id: repo_id.clone(),
                },
                "purple pelican repo-scoped convention",
                &meta,
            )
            .await
            .unwrap();

        let out = s
            .memory_search(Parameters(MemorySearchInput {
                query: "purple pelican convention".into(),
                scope_hint: None,
                limit: Some(10),
                kind: None,
            }))
            .await
            .unwrap()
            .0
            .results;
        assert!(
            out.iter().any(|r| r.scope == "repo"),
            "repo-scoped memory must be reachable from MCP; got {out:?}"
        );

        // And `scope_hint: "repo"` is now a real restriction rather than
        // an invalid_params error.
        let only_repo = s
            .memory_search(Parameters(MemorySearchInput {
                query: "purple pelican convention".into(),
                scope_hint: Some("repo".into()),
                limit: Some(10),
                kind: None,
            }))
            .await
            .unwrap()
            .0
            .results;
        assert!(!only_repo.is_empty(), "scope_hint=repo returned nothing");
        assert!(
            only_repo.iter().all(|r| r.scope == "repo"),
            "scope_hint=repo must return only repo rows; got {only_repo:?}"
        );
    }

    /// `with_graph_db_path` keeps the graph out of the served root — the
    /// isolated headless mode relies on it to leave the repo's
    /// `.gaviero/` untouched.
    #[tokio::test(flavor = "multi_thread")]
    async fn warmup_builds_the_graph_at_the_configured_path() {
        let root = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("lib.rs"), "pub fn hello() {}").unwrap();
        let db = state.path().join("code_graph.db");
        let embedder = Arc::new(MockEmbedder) as Arc<dyn Embedder>;
        let stores = MemoryStores::for_tests_in_memory(embedder).unwrap();
        let s = GavieroMcpServer::with_defaults(stores, root.path().to_path_buf())
            .with_graph_db_path(db.clone());

        s.warmup().await;

        assert!(db.is_file(), "graph must be persisted at the override path");
        assert!(
            !root.path().join(".gaviero").exists(),
            "the served root must not gain a .gaviero/ directory"
        );
    }

    /// A server rooted below the memory folder (headless run root inside a
    /// discovered workspace) reaches that folder's repo scope through
    /// `with_memory_root`; the served root alone is not a registered folder.
    #[tokio::test]
    async fn memory_search_reaches_repo_scope_through_memory_root() {
        use crate::memory::scope::{MemoryType, WriteMeta, WriteScope};
        use crate::memory::trust_defaults::MemorySource;

        let root = tempfile::tempdir().unwrap();
        let global = tempfile::tempdir().unwrap();
        let run_root = root.path().join("plans").join("x");
        std::fs::create_dir_all(&run_root).unwrap();
        let base = folder_fixture(root.path(), global.path());
        base.stores
            .store_scoped(
                &WriteScope::Repo {
                    repo_id: crate::memory::hash_path(root.path()),
                },
                "teal heron repo-scoped convention",
                &WriteMeta::for_source(MemorySource::UserRemember).with_type(MemoryType::Decision),
            )
            .await
            .unwrap();
        let search = |s: &GavieroMcpServer| {
            let s = s.clone();
            async move {
                s.memory_search(Parameters(MemorySearchInput {
                    query: "teal heron convention".into(),
                    scope_hint: None,
                    limit: Some(10),
                    kind: None,
                }))
                .await
                .unwrap()
                .0
                .results
            }
        };

        let unrooted = GavieroMcpServer::with_defaults(base.stores.clone(), run_root.clone());
        assert!(
            !search(&unrooted).await.iter().any(|r| r.scope == "repo"),
            "an unregistered run root must not reach repo scope on its own"
        );

        let rooted = GavieroMcpServer::with_defaults(base.stores.clone(), run_root)
            .with_memory_root(root.path().to_path_buf());
        let out = search(&rooted).await;
        assert!(
            out.iter().any(|r| r.scope == "repo"),
            "memory_root must expose the owning folder's repo scope; got {out:?}"
        );
    }

    /// The folder guard: a registry that does not know the workspace root
    /// (no folders registered, fallback off) must fall back to
    /// [Workspace, Global] instead of failing every search with
    /// "unknown repo_id — not registered in workspace".
    #[tokio::test]
    async fn memory_search_survives_an_unregistered_workspace_root() {
        use crate::memory::scope::{MemoryType, WriteMeta, WriteScope};
        use crate::memory::trust_defaults::MemorySource;

        let s = split_fixture();
        s.stores
            .workspace()
            .store_scoped(
                &WriteScope::Workspace,
                "amber wombat workspace fact",
                &WriteMeta::for_source(MemorySource::UserRemember).with_type(MemoryType::Decision),
            )
            .await
            .unwrap();

        let out = s
            .memory_search(Parameters(MemorySearchInput {
                query: "amber wombat fact".into(),
                scope_hint: None,
                limit: Some(5),
                kind: None,
            }))
            .await
            .expect("must not error when the root is not a registered folder")
            .0
            .results;
        assert!(out.iter().any(|r| r.scope == "workspace"), "{out:?}");
    }

    /// A recording sink: captures the request the handler builds without
    /// touching a writer or a store.
    #[derive(Default)]
    struct RecordingSink {
        seen: std::sync::Mutex<Vec<super::super::signal::MemoryFlagRequest>>,
        accepted: bool,
    }

    #[async_trait::async_trait]
    impl MemorySignalSink for RecordingSink {
        async fn flag(
            &self,
            req: super::super::signal::MemoryFlagRequest,
        ) -> anyhow::Result<super::super::signal::MemoryFlagOutcome> {
            self.seen.lock().unwrap().push(req);
            Ok(super::super::signal::MemoryFlagOutcome {
                accepted: self.accepted,
                detail: "recorded".into(),
            })
        }
    }

    fn flag_input(id: i64, scope: &str) -> MemoryFlagInput {
        MemoryFlagInput {
            id,
            scope: scope.to_string(),
            reason: "contradicted by the code I just read".into(),
        }
    }

    /// `Json<T>` is not `Debug`, so `expect_err` is unavailable.
    fn expect_flag_error(
        res: Result<Json<MemoryFlagOutput>, ErrorData>,
        context: &str,
    ) -> ErrorData {
        match res {
            Err(e) => e,
            Ok(ok) => panic!(
                "{context}: expected an error, got accepted={}",
                ok.0.accepted
            ),
        }
    }

    /// (ii) Without a sink the tool must error, never silently no-op.
    #[tokio::test]
    async fn memory_flag_without_a_sink_errors() {
        let s = split_fixture();
        let err = expect_flag_error(
            s.memory_flag(Parameters(flag_input(1, "workspace"))).await,
            "unwired server",
        );
        assert!(
            err.message.contains("mcp.flag.enabled"),
            "the error should name the setting that enables it: {}",
            err.message
        );
    }

    /// (iii) Unknown values, and folder scopes when the registry has no
    /// folder for the server's root (`split_fixture` registers none), are
    /// invalid_params — same rule as `memory_get`. A single-folder
    /// workspace reaches repo scope (`memory_get_repo_row_in_single_folder_workspace`).
    #[tokio::test]
    async fn memory_flag_rejects_unreachable_and_unknown_scopes() {
        let sink = Arc::new(RecordingSink {
            accepted: true,
            ..Default::default()
        });
        let s = split_fixture().with_signal_sink(sink.clone());

        for bad in ["repo", "module", "cosmic"] {
            let err = expect_flag_error(s.memory_flag(Parameters(flag_input(1, bad))).await, bad);
            assert!(
                err.message.contains("memory_flag.scope"),
                "{bad}: {}",
                err.message
            );
        }
        assert!(
            sink.seen.lock().unwrap().is_empty(),
            "a rejected scope must never reach the sink"
        );
    }

    /// A single-folder workspace: `repo` resolves to the server root's
    /// folder store (the workspace DB, aliased), `memory_get` returns the
    /// repo row there, and `memory_flag` reaches the sink with the repo
    /// level and repo id.
    #[tokio::test]
    async fn memory_get_repo_row_in_single_folder_workspace() {
        use crate::memory::scope::{SCOPE_REPO, StoreResult, WriteMeta, WriteScope};
        use crate::memory::trust_defaults::MemorySource;

        let root = tempfile::tempdir().unwrap();
        let global = tempfile::tempdir().unwrap();
        let sink = Arc::new(RecordingSink {
            accepted: true,
            ..Default::default()
        });
        let s = folder_fixture(root.path(), global.path()).with_signal_sink(sink.clone());
        let repo_id = crate::memory::repo_id_for_folder(root.path());
        let id = match s
            .stores
            .store_scoped(
                &WriteScope::Repo {
                    repo_id: repo_id.clone(),
                },
                "teal heron repo convention",
                &WriteMeta::for_source(MemorySource::LlmAnnotated),
            )
            .await
            .unwrap()
        {
            StoreResult::Inserted(id) => id,
            other => panic!("expected insert, got {other:?}"),
        };

        let row = s
            .memory_get(Parameters(MemoryGetInput {
                id,
                scope: "repo".into(),
            }))
            .await
            .unwrap()
            .0
            .memory
            .expect("the repo row");
        assert_eq!((row.scope.as_str(), row.text.as_str()), ("repo", "teal heron repo convention"));
        // Same DB, wrong level → a miss.
        let out = s
            .memory_get(Parameters(MemoryGetInput {
                id,
                scope: "workspace".into(),
            }))
            .await
            .unwrap();
        assert!(out.0.memory.is_none());

        s.memory_flag(Parameters(flag_input(id, "repo"))).await.unwrap();
        let seen = sink.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!((seen[0].scope_level, seen[0].repo_id.as_deref()), (SCOPE_REPO, Some(repo_id.as_str())));
    }

    /// (iv) A `mcp.permissions` deny on `gaviero:memory_flag` is
    /// enforced server-side, before the sink is consulted.
    #[tokio::test]
    async fn memory_flag_honours_a_permissions_deny() {
        let sink = Arc::new(RecordingSink {
            accepted: true,
            ..Default::default()
        });
        let permissions = super::super::McpPermissions {
            allow: Vec::new(),
            deny: vec!["gaviero:memory_flag".to_string()],
        };
        let s = split_fixture()
            .with_signal_sink(sink.clone())
            .with_permissions(permissions);

        let err = expect_flag_error(
            s.memory_flag(Parameters(flag_input(1, "workspace"))).await,
            "denied tool",
        );
        assert!(err.message.contains("mcp.permissions"), "{}", err.message);
        assert!(sink.seen.lock().unwrap().is_empty());
    }

    /// The scope string resolves to the `(scope_level, repo_id)` pair the
    /// writer routes on, and an empty reason is refused before it can
    /// reach the audit row.
    #[tokio::test]
    async fn memory_flag_resolves_scope_and_requires_a_reason() {
        let sink = Arc::new(RecordingSink {
            accepted: true,
            ..Default::default()
        });
        let s = split_fixture().with_signal_sink(sink.clone());

        for (scope, expected) in [
            ("global", crate::memory::scope::SCOPE_GLOBAL),
            ("workspace", crate::memory::scope::SCOPE_WORKSPACE),
            ("run", crate::memory::scope::SCOPE_RUN),
        ] {
            let out = s
                .memory_flag(Parameters(flag_input(7, scope)))
                .await
                .expect("wired sink accepts");
            assert!(out.0.accepted);
            let last = sink.seen.lock().unwrap().last().cloned().unwrap();
            assert_eq!(last.memory_id, 7);
            assert_eq!(last.scope_level, expected, "scope {scope}");
            assert!(last.repo_id.is_none());
        }

        let err = expect_flag_error(
            s.memory_flag(Parameters(MemoryFlagInput {
                id: 7,
                scope: "workspace".into(),
                reason: "   ".into(),
            }))
            .await,
            "empty reason",
        );
        assert!(err.message.contains("reason"), "{}", err.message);
    }

    /// PR-3: `repo_outline` returns ranked entries from a real
    /// workspace scan, respects the token cap, and parses modes.
    #[tokio::test]
    async fn repo_outline_returns_budgeted_entries() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("lib.rs"),
            "pub fn alpha() {}\npub fn beta() { alpha(); }\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("util.rs"),
            "pub struct Widget;\npub fn gamma() {}\n",
        )
        .unwrap();
        let embedder = Arc::new(MockEmbedder) as Arc<dyn Embedder>;
        let stores = MemoryStores::for_tests_in_memory(embedder).unwrap();
        let s = GavieroMcpServer::with_defaults(stores, dir.path().to_path_buf());

        let out = s
            .repo_outline(Parameters(RepoOutlineInput {
                seed_paths: None,
                token_cap: Some(150),
                mode: Some("callers".into()),
            }))
            .await
            .unwrap();
        assert!(!out.0.entries.is_empty(), "expected outline entries");
        assert!(
            out.0.token_estimate <= 150,
            "budget exceeded: {}",
            out.0.token_estimate
        );
        for e in &out.0.entries {
            assert!(!e.rendered.is_empty());
        }
    }

    /// `src/seed.rs` calls into `src/zz_target.rs`; `src/aa_unrelated.rs`
    /// links to nothing. Walk order alone would list `aa_` first.
    fn linked_outline_workspace() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("seed.rs"), "pub fn gv_seed_fn() { gv_target_fn(); }\n").unwrap();
        std::fs::write(src.join("zz_target.rs"), "pub fn gv_target_fn() {}\n").unwrap();
        std::fs::write(src.join("aa_unrelated.rs"), "pub fn gv_unrelated_fn() {}\n").unwrap();
        dir
    }

    async fn outline_of(dir: &std::path::Path, seed_paths: Option<Vec<String>>) -> Vec<String> {
        let embedder = Arc::new(MockEmbedder) as Arc<dyn Embedder>;
        let stores = MemoryStores::for_tests_in_memory(embedder).unwrap();
        let s = GavieroMcpServer::with_defaults(stores, dir.to_path_buf());
        s.repo_outline(Parameters(RepoOutlineInput {
            seed_paths,
            token_cap: Some(2000),
            mode: None,
        }))
        .await
        .unwrap()
        .0
        .entries
        .into_iter()
        .map(|e| e.rendered)
        .collect()
    }

    /// The outline ranks over code-graph edges: a file the seed calls is
    /// listed before an unlinked one.
    #[tokio::test]
    async fn repo_outline_ranks_linked_files_first() {
        let dir = linked_outline_workspace();
        let lines = outline_of(dir.path(), Some(vec!["src/seed.rs".into()])).await;
        let at = |needle: &str| {
            lines
                .iter()
                .position(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("{needle} not in {lines:?}"))
        };
        assert!(at("zz_target.rs") < at("aa_unrelated.rs"), "{lines:?}");
    }

    /// Omitted seeds are an unseeded whole-workspace ranking: no `OWN`
    /// lines, and files show their symbol names.
    #[tokio::test]
    async fn repo_outline_default_seed_lists_symbols_without_own() {
        let dir = linked_outline_workspace();
        let lines = outline_of(dir.path(), None).await;
        assert!(!lines.is_empty());
        assert!(lines.iter().all(|l| !l.contains("OWN ")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("(gv_")), "{lines:?}");
    }

    /// A change notified to the server's graph shows up in the next outline
    /// (the live graph, not a cache built once).
    #[tokio::test]
    async fn repo_outline_sees_file_changes_after_notify() {
        let dir = linked_outline_workspace();
        let embedder = Arc::new(MockEmbedder) as Arc<dyn Embedder>;
        let stores = MemoryStores::for_tests_in_memory(embedder).unwrap();
        let s = GavieroMcpServer::with_defaults(stores, dir.path().to_path_buf());
        let outline = |s: GavieroMcpServer| async move {
            s.repo_outline(Parameters(RepoOutlineInput {
                seed_paths: Some(vec!["src/seed.rs".into()]),
                token_cap: Some(2000),
                mode: None,
            }))
            .await
            .unwrap()
            .0
            .entries
            .into_iter()
            .map(|e| e.rendered)
            .collect::<Vec<_>>()
        };
        let before = outline(s.clone()).await;
        assert!(!before.iter().any(|l| l.contains("bb_new.rs")), "{before:?}");

        let new_file = dir.path().join("src").join("bb_new.rs");
        std::fs::write(&new_file, "pub fn gv_new_fn() { gv_seed_fn(); }\n").unwrap();
        s.graph_services().notify_changed(std::slice::from_ref(&new_file));
        let after = outline(s.clone()).await;
        assert!(after.iter().any(|l| l.contains("bb_new.rs")), "{after:?}");
    }

    fn graph_folder(root: &std::path::Path) -> crate::repo_map::GraphFolder {
        crate::repo_map::GraphFolder {
            root: root.to_path_buf(),
            db_path: root.join(".gaviero").join("code_graph.db"),
            excludes: Vec::new(),
            specificity: crate::repo_map::SpecificityConfig::default(),
        }
    }

    /// A server over two folders: the linked outline workspace (primary)
    /// and a second folder where `src/caller.rs` calls `src/core.rs`.
    fn two_folder_server() -> (tempfile::TempDir, tempfile::TempDir, GavieroMcpServer) {
        let primary = linked_outline_workspace();
        let second = tempfile::tempdir().unwrap();
        let src = second.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("core.rs"), "pub fn gv_b_core() {}\n").unwrap();
        std::fs::write(src.join("caller.rs"), "pub fn gv_b_caller() { gv_b_core(); }\n").unwrap();
        let embedder = Arc::new(MockEmbedder) as Arc<dyn Embedder>;
        let stores = MemoryStores::for_tests_in_memory(embedder).unwrap();
        let s = GavieroMcpServer::with_defaults(stores, primary.path().to_path_buf()).with_graph_services(
            crate::repo_map::GraphServices::new(vec![graph_folder(primary.path()), graph_folder(second.path())]),
        );
        (primary, second, s)
    }

    /// An absolute path is served by the folder that contains it, and that
    /// folder's rows come back as absolute paths.
    #[tokio::test]
    async fn blast_radius_serves_the_folder_that_contains_an_absolute_path() {
        let (_primary, second, s) = two_folder_server();
        let core = second.path().join("src").join("core.rs");
        let out = s
            .blast_radius(Parameters(BlastRadiusInput {
                paths: vec![core.to_string_lossy().into_owned()],
                depth: Some(1),
                ..Default::default()
            }))
            .await
            .unwrap()
            .0;
        let root = second.path().to_string_lossy().replace('\\', "/");
        assert_eq!(out.nodes[0].path, format!("{root}/src/core.rs"));
        assert!(
            out.nodes.iter().any(|n| n.path == format!("{root}/src/caller.rs")),
            "{:?}",
            out.nodes.iter().map(|n| &n.path).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn blast_radius_rejects_paths_from_two_folders() {
        let (_primary, second, s) = two_folder_server();
        let core = second.path().join("src").join("core.rs");
        let result = s
            .blast_radius(Parameters(BlastRadiusInput {
                paths: vec!["src/seed.rs".into(), core.to_string_lossy().into_owned()],
                ..Default::default()
            }))
            .await;
        match result {
            Err(e) => assert!(e.message.contains("span workspace folders"), "{}", e.message),
            Ok(_) => panic!("expected invalid_params for paths from two folders"),
        }
    }

    // ── repo_outline payload budget (X5) ────────────────────────────

    /// `n` source files with long, partly non-ASCII paths and several
    /// symbols each, so rich lines, JSON escaping and the path-only
    /// downgrade all matter.
    fn outline_workspace(n: usize) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let deep = dir
            .path()
            .join("crates/gaviero-core/src/a_rather_long_module_directory_name/señal_→");
        std::fs::create_dir_all(&deep).unwrap();
        for i in 0..n {
            let mut src = String::new();
            for j in 0..6 {
                src.push_str(&format!("pub fn gv_outline_symbol_{i:03}_{j}() {{}}\n"));
            }
            if i > 0 {
                src.push_str(&format!(
                    "pub fn gv_link_{i:03}() {{ gv_outline_symbol_{:03}_0(); }}\n",
                    i - 1
                ));
            }
            std::fs::write(deep.join(format!("file_número_{i:03}.rs")), src).unwrap();
        }
        dir
    }

    fn outline_server(root: &std::path::Path) -> GavieroMcpServer {
        let embedder = Arc::new(MockEmbedder) as Arc<dyn Embedder>;
        let stores = MemoryStores::for_tests_in_memory(embedder).unwrap();
        GavieroMcpServer::with_defaults(stores, root.to_path_buf())
    }

    async fn outline(s: &GavieroMcpServer, input: RepoOutlineInput) -> RepoOutlineOutput {
        s.repo_outline(Parameters(input)).await.unwrap().0
    }

    fn payload_tokens(out: &RepoOutlineOutput) -> u32 {
        super::super::payload::estimated_tokens(
            serde_json::to_string(out).unwrap().len(),
        ) as u32
    }

    #[tokio::test]
    async fn outline_payload_stays_within_the_effective_cap() {
        let dir = outline_workspace(150);
        let s = outline_server(dir.path());
        for cap in [Some(0), Some(1), Some(100), Some(150), None, Some(4000), Some(8000), Some(999_999)] {
            let effective = clamp_repo_outline_token_cap(cap);
            let out = outline(
                &s,
                RepoOutlineInput {
                    token_cap: cap,
                    ..Default::default()
                },
            )
            .await;
            let actual = payload_tokens(&out);
            assert_eq!(out.token_estimate, actual, "cap {cap:?}: self-consistent estimate");
            assert!(actual <= effective, "cap {cap:?}: {actual} > {effective}");
            assert!(!out.entries.is_empty(), "cap {cap:?}: useful paths survive the overhead");
            // Stable across calls.
            let again = outline(
                &s,
                RepoOutlineInput {
                    token_cap: cap,
                    ..Default::default()
                },
            )
            .await;
            assert_eq!(
                serde_json::to_string(&out).unwrap(),
                serde_json::to_string(&again).unwrap()
            );
        }
        let big = outline(
            &s,
            RepoOutlineInput {
                token_cap: Some(8000),
                ..Default::default()
            },
        )
        .await;
        let v = serde_json::to_value(&big).unwrap();
        for e in v["entries"].as_array().unwrap() {
            assert_eq!(e.as_object().unwrap().len(), 1, "entries carry only `rendered`: {e}");
        }
    }

    #[tokio::test]
    async fn outline_empty_seeds_mean_the_whole_workspace_and_empty_fits() {
        let dir = outline_workspace(5);
        let s = outline_server(dir.path());
        let none = outline(&s, RepoOutlineInput::default()).await;
        let empty = outline(
            &s,
            RepoOutlineInput {
                seed_paths: Some(vec![]),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(
            serde_json::to_string(&none).unwrap(),
            serde_json::to_string(&empty).unwrap()
        );
        assert_eq!(none.entries.len(), 5);

        let bare = tempfile::tempdir().unwrap();
        let out = outline(
            &outline_server(bare.path()),
            RepoOutlineInput {
                token_cap: Some(100),
                ..Default::default()
            },
        )
        .await;
        assert!(out.entries.is_empty());
        assert_eq!(out.token_estimate, payload_tokens(&out));
        assert!(out.token_estimate <= 100);
    }

    #[test]
    fn outline_entry_cost_counts_escaping_and_the_comma() {
        for line in ["  a.rs (s1.00)", "  dir/\"quoted\" \\back (s0.50)", "  señal_→/x.rs (s1.00)"] {
            let entry = serde_json::to_string(&RepoOutlineEntry {
                rendered: line.to_string(),
            })
            .unwrap();
            assert_eq!(outline_entry_cost_bytes(line), entry.len() + 1, "{line}");
        }
        assert!(outline_entry_cost_bytes("\"") > outline_entry_cost_bytes("a"));
    }

    #[test]
    fn finish_outline_estimate_is_self_consistent_across_digit_boundaries() {
        // Grow the payload byte by byte through the 1→2, 2→3 and 3→4 digit
        // transitions of `token_estimate`.
        for n in 0..4200 {
            let out = finish_outline(vec![RepoOutlineEntry {
                rendered: "x".repeat(n),
            }]);
            assert_eq!(out.token_estimate, payload_tokens(&out), "n={n}");
        }
    }

    #[test]
    fn outline_budget_reserves_the_envelope_for_every_cap() {
        for cap in [100u32, 101, 999, 1000, 2000, 8000] {
            let budget = outline_entry_budget_bytes(cap);
            // Fill exactly to the budget with one entry and check the cap.
            let overhead = outline_entry_cost_bytes("");
            let out = finish_outline(vec![RepoOutlineEntry {
                rendered: "x".repeat(budget - overhead),
            }]);
            assert!(out.token_estimate <= cap, "cap {cap}: {}", out.token_estimate);
            assert_eq!(out.token_estimate, payload_tokens(&out));
        }
    }

    /// PR-3: the permission policy denies `repo_outline` server-side
    /// like any other gaviero tool.
    #[tokio::test]
    async fn repo_outline_denied_by_permission_policy() {
        let embedder = Arc::new(MockEmbedder) as Arc<dyn Embedder>;
        let stores = MemoryStores::for_tests_in_memory(embedder).unwrap();
        let s = GavieroMcpServer::with_defaults(stores, std::path::PathBuf::from("/tmp"))
            .with_permissions(super::super::McpPermissions {
                allow: vec![],
                deny: vec!["gaviero:repo_outline".into()],
            });
        match s
            .repo_outline(Parameters(RepoOutlineInput::default()))
            .await
        {
            Err(err) => assert!(
                err.message.contains("mcp.permissions"),
                "unexpected error: {}",
                err.message
            ),
            Ok(_) => panic!("expected repo_outline to be denied by policy"),
        }
    }

    #[tokio::test]
    async fn symbol_search_disabled_without_enrichment_flag() {
        let s = fixture();
        match s
            .symbol_search(Parameters(SymbolSearchInput {
                query: "handler".into(),
                limit: None,
            }))
            .await
        {
            Err(err) => assert!(err.message.contains("symbolEnrichment")),
            Ok(_) => panic!("expected symbol_search to fail without enrichment"),
        }
    }

    #[tokio::test]
    async fn permission_policy_rejects_denied_tool_server_side() {
        // A per-tool deny is enforced here regardless of how the calling
        // provider was launched — the authoritative gate for gaviero tools.
        let embedder = Arc::new(MockEmbedder) as Arc<dyn Embedder>;
        let stores = MemoryStores::for_tests_in_memory(embedder).unwrap();
        let s = GavieroMcpServer::with_defaults(stores, std::path::PathBuf::from("/tmp"))
            .with_permissions(super::super::McpPermissions {
                allow: vec![],
                deny: vec!["gaviero:blast_radius".into()],
            });

        // Denied tool is rejected with a clear message.
        match s
            .blast_radius(Parameters(BlastRadiusInput {
                paths: vec!["src/lib.rs".into()],
                ..Default::default()
            }))
            .await
        {
            Err(err) => assert!(
                err.message.contains("mcp.permissions"),
                "unexpected error: {}",
                err.message
            ),
            Ok(_) => panic!("expected blast_radius to be denied by policy"),
        }

        // A sibling tool not named in the deny list still runs.
        s.memory_search(Parameters(MemorySearchInput {
            query: "anything".into(),
            scope_hint: None,
            limit: None,
            kind: None,
        }))
        .await
        .expect("memory_search must remain allowed");
    }

    #[test]
    fn default_lists_all_ten_tools() {
        let s = fixture().with_symbol_enrichment(true);
        let names = s.listed_tool_names();
        for tool in super::super::tools::ALL_MCP_TOOLS {
            assert!(
                names.iter().any(|n| n == tool),
                "missing {tool} in {names:?}"
            );
        }
        assert_eq!(names.len(), 10);
    }

    // ── in-process dispatch (Route A: the API-provider tool path) ──────

    /// Every advertised tool must be reachable through
    /// [`GavieroMcpServer::call_tool_in_process`].
    ///
    /// The dispatch is a hand-written `match` (rmcp's `ToolCallContext` cannot
    /// be built without a live session), so a tool added to the router but
    /// forgotten here would be advertised to the model and then fail as
    /// "unknown tool" at call time. This pins the two lists together.
    #[tokio::test]
    async fn every_advertised_tool_is_dispatchable_in_process() {
        let s = fixture().with_symbol_enrichment(true);
        let specs = s.in_process_tool_specs();
        assert_eq!(specs.len(), 10, "expected the full advertised surface");

        for spec in specs {
            // Empty args are not universally invalid (`repo_outline`'s inputs are
            // all optional), so `Ok` is a pass — it proves routing reached the
            // core. Only the dispatch-table miss is a failure.
            match s
                .call_tool_in_process(&spec.name, serde_json::json!({}))
                .await
            {
                Ok(_) => {}
                Err(err) => assert!(
                    !err.contains("not handled by in-process dispatch"),
                    "{} is advertised but missing from the dispatch table: {err}",
                    spec.name
                ),
            }
        }
    }

    #[tokio::test]
    async fn in_process_specs_agree_with_listed_names() {
        let s = fixture().with_symbol_enrichment(true);
        let names: Vec<String> = s.listed_tool_names();
        let spec_names: Vec<String> = s
            .in_process_tool_specs()
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(names, spec_names);
    }

    /// The exposure gate must bind the in-process path too, or an API provider
    /// would reach a tool an MCP client is denied.
    #[tokio::test]
    async fn in_process_call_honours_the_exposure_gate() {
        let s = fixture().with_exposed_tools(vec!["memory_search".into()]);
        s.call_tool_in_process("memory_search", serde_json::json!({}))
            .await
            .expect_err("empty args still fail, but must fail past the gate");
        let err = s
            .call_tool_in_process("blast_radius", serde_json::json!({"paths": ["src/lib.rs"]}))
            .await
            .expect_err("blast_radius is excluded from the exposed set");
        assert!(err.contains("disabled"), "unexpected error: {err}");
    }

    /// Symbol tools require the enrichment sidecar. While it is off they must
    /// be absent from the specs the in-process loop builds its tool list from —
    /// otherwise the model is handed a tool that always errors.
    #[tokio::test]
    async fn in_process_specs_omit_symbol_tools_without_enrichment() {
        let s = fixture();
        let names: Vec<String> = s
            .in_process_tool_specs()
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert!(!names.iter().any(|n| n == "symbol_search"), "{names:?}");
        assert!(!names.iter().any(|n| n == "symbol_doc"), "{names:?}");
        let err = s
            .call_tool_in_process("symbol_search", serde_json::json!({"query": "x"}))
            .await
            .expect_err("enrichment is off");
        assert!(err.contains("disabled"), "unexpected error: {err}");
    }

    /// A name the server does not advertise must not resolve silently. With no
    /// `exposedTools` allow-list the *gate* deliberately passes any name (it
    /// cannot know the router's contents), so the dispatch table itself is the
    /// backstop that rejects it.
    #[tokio::test]
    async fn in_process_call_rejects_an_unadvertised_name() {
        let s = fixture();
        let err = s
            .call_tool_in_process("definitely_not_a_tool", serde_json::json!({}))
            .await
            .expect_err("unknown tool");
        assert!(
            err.contains("not handled by in-process dispatch"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn hidden_tool_absent_from_list_and_rejected_on_call() {
        let s = fixture().with_exposed_tools(vec![
            super::super::tools::TOOL_MEMORY_SEARCH.to_string(),
            super::super::tools::TOOL_MEMORY_PING.to_string(),
        ]);
        let names = s.listed_tool_names();
        assert!(names.contains(&"memory_search".to_string()));
        assert!(names.contains(&"memory_ping".to_string()));
        assert!(!names.contains(&"blast_radius".to_string()));
        assert!(!names.contains(&"node_doc".to_string()));

        match s
            .blast_radius(Parameters(BlastRadiusInput {
                paths: vec!["src/lib.rs".into()],
                ..Default::default()
            }))
            .await
        {
            Err(err) => assert!(
                err.message.contains("disabled"),
                "unexpected error: {}",
                err.message
            ),
            Ok(_) => panic!("hidden blast_radius must be invalid_request"),
        }
    }

    #[test]
    fn memory_ping_stays_listed_when_omitted_from_exposed_set() {
        let s = fixture().with_exposed_tools(vec!["memory_search".into()]);
        let names = s.listed_tool_names();
        assert!(names.contains(&"memory_ping".to_string()));
        assert!(names.contains(&"memory_search".to_string()));
        assert_eq!(names.len(), 2);
    }

    #[test]
    fn permissions_deny_hides_tool_from_list() {
        let s = fixture().with_permissions(super::super::McpPermissions {
            allow: vec![],
            deny: vec!["gaviero:blast_radius".into()],
        });
        let names = s.listed_tool_names();
        assert!(!names.contains(&"blast_radius".to_string()));
        assert!(names.contains(&"memory_search".to_string()));
    }

    fn type_arrays(schema: &serde_json::Value, path: &str, out: &mut Vec<String>) {
        match schema {
            serde_json::Value::Object(object) => {
                if object.get("type").is_some_and(|t| t.is_array()) {
                    out.push(path.to_string());
                }
                for (key, value) in object {
                    type_arrays(value, &format!("{path}/{key}"), out);
                }
            }
            serde_json::Value::Array(array) => {
                for (i, value) in array.iter().enumerate() {
                    type_arrays(value, &format!("{path}[{i}]"), out);
                }
            }
            _ => {}
        }
    }

    /// agy hands MCP input schemas to Gemini, whose `Schema.type` is a single
    /// value: one `["integer","null"]` anywhere fails every agy turn.
    #[test]
    fn listed_input_schemas_use_a_single_type() {
        let s = fixture().with_symbol_enrichment(true);
        let mut bad = Vec::new();
        for tool in s.listed_tools() {
            let schema = serde_json::Value::Object((*tool.input_schema).clone());
            type_arrays(&schema, &tool.name, &mut bad);
        }
        let ask = serde_json::Value::Object((*super::super::ask::tool_definition().input_schema).clone());
        type_arrays(&ask, "ask_user_question", &mut bad);
        assert!(bad.is_empty(), "type arrays in listed input schemas: {bad:?}");

        let blast = s
            .listed_tools()
            .into_iter()
            .find(|t| t.name == "blast_radius")
            .unwrap();
        assert_eq!(
            blast.input_schema["properties"]["depth"],
            serde_json::json!({ "format": "uint32", "minimum": 0, "type": "integer" })
        );
    }

    #[test]
    fn single_type_schemas_keeps_null_only_where_it_means_something() {
        let mut schema = serde_json::json!({
            "type": "object",
            "required": ["must"],
            "properties": {
                "optional": { "type": ["integer", "null"] },
                "must": { "type": ["string", "null"] },
                "list": { "type": ["array", "null"], "items": { "type": ["string", "null"] } },
                "either": { "type": ["string", "integer"] },
                "plain": { "type": "boolean" }
            },
            "$defs": { "Row": { "type": ["object", "null"] } }
        });
        single_type_schemas(&mut schema, true);
        assert_eq!(
            schema,
            serde_json::json!({
                "type": "object",
                "required": ["must"],
                "properties": {
                    "optional": { "type": "integer" },
                    "must": { "type": "string", "nullable": true },
                    "list": { "type": "array", "items": { "type": "string", "nullable": true } },
                    "either": { "type": ["string", "integer"] },
                    "plain": { "type": "boolean" }
                },
                "$defs": { "Row": { "type": "object", "nullable": true } }
            })
        );
    }

    fn compact_tools_json(server: &GavieroMcpServer) -> (String, String) {
        let v: Vec<serde_json::Value> = server
            .listed_tools()
            .into_iter()
            .map(|t| {
                serde_json::json!({
                    "name": t.name,
                    "description": t.description,
                })
            })
            .collect();
        (
            serde_json::to_string(&v).unwrap(),
            serde_json::to_string_pretty(&v).unwrap(),
        )
    }

    #[test]
    fn tools_list_compact_snapshots_and_size_pins() {
        // Pre-shorten compact (name+description, minified) baseline: 2753 bytes
        // (2026-09-14). Full tools/list JSON is ~16 KiB because schemars copies
        // field docs into inputSchema; the 30% / 1200-byte budgets apply to
        // the compact listed-schema the model actually reads as descriptions.
        const PRE_SHORTEN_COMPACT_DEFAULT: usize = 2753;
        let s = fixture();
        let (default_min, default_pretty) = compact_tools_json(&s);
        insta::assert_snapshot!("mcp_tools_list_default", &default_pretty);
        assert!(
            default_min.len() <= PRE_SHORTEN_COMPACT_DEFAULT * 7 / 10,
            "default compact tools/list {} B should be ≤ 70% of {PRE_SHORTEN_COMPACT_DEFAULT}",
            default_min.len()
        );

        let lean = fixture().with_exposed_tools(
            super::super::tools::LEAN_EXPOSED_TOOLS
                .iter()
                .map(|t| t.to_string())
                .collect(),
        );
        let (lean_min, lean_pretty) = compact_tools_json(&lean);
        insta::assert_snapshot!("mcp_tools_list_lean", &lean_pretty);
        assert!(
            lean_min.len() < 1200,
            "lean compact tools/list {} B should be < 1200",
            lean_min.len()
        );
    }

    // ── ask_user_question: dsh's interactive channel ─────────────────

    use super::super::ask::{FakeQuestionReply, FakeQuestionSink};

    fn ask_parts(header: Option<&str>) -> http::request::Parts {
        let mut builder = http::Request::builder()
            .method("POST")
            .uri("http://127.0.0.1:9/mcp");
        if let Some(value) = header {
            builder = builder.header(super::super::ask::CONVERSATION_HEADER, value);
        }
        builder.body(()).unwrap().into_parts().0
    }

    fn question_input() -> serde_json::Value {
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

    fn server_with_sink(reply: FakeQuestionReply) -> (GavieroMcpServer, Arc<FakeQuestionSink>) {
        let sink = FakeQuestionSink::new(reply);
        (
            fixture().with_user_question_sink(sink.clone()),
            sink,
        )
    }

    fn render(result: &rmcp::model::CallToolResult) -> String {
        super::super::client::render_call_result(result)
    }

    #[tokio::test]
    async fn ask_user_question_returns_the_chosen_labels() {
        let (s, sink) = server_with_sink(FakeQuestionReply::FirstOption);
        let out = s
            .ask_user_question_impl("conv-1", question_input())
            .await
            .expect("a parked question is a normal result, not a protocol error");
        assert_ne!(out.is_error, Some(true), "{}", render(&out));
        let text = render(&out);
        assert!(text.contains("Which database?"), "{text}");
        assert!(text.contains("Postgres"), "{text}");
        // The sink got the conversation and the model's input verbatim — the
        // overlay parses that input, so any rewrite would break the card.
        let seen = sink.seen();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, "conv-1");
        assert_eq!(seen[0].1, question_input());
    }

    #[tokio::test]
    async fn a_denied_question_is_a_tool_error_carrying_the_host_message() {
        let (s, _sink) = server_with_sink(FakeQuestionReply::Deny("user said no"));
        let out = s
            .ask_user_question_impl("conv-1", question_input())
            .await
            .unwrap();
        assert_eq!(out.is_error, Some(true));
        assert!(render(&out).contains("user said no"), "{}", render(&out));
    }

    #[tokio::test]
    async fn an_allowed_question_without_answers_is_a_tool_error() {
        // Never a fake success: the model would believe it has an answer.
        let (s, _sink) = server_with_sink(FakeQuestionReply::NoAnswers);
        let out = s
            .ask_user_question_impl("conv-1", question_input())
            .await
            .unwrap();
        assert_eq!(out.is_error, Some(true));
        assert!(render(&out).contains("no answers"), "{}", render(&out));
    }

    #[tokio::test]
    async fn ask_user_question_without_a_sink_is_a_tool_error() {
        let out = fixture()
            .ask_user_question_impl("conv-1", question_input())
            .await
            .unwrap();
        assert_eq!(out.is_error, Some(true));
        assert!(render(&out).contains("not configured"), "{}", render(&out));
    }

    #[tokio::test]
    async fn invalid_questions_never_reach_the_sink() {
        let (s, sink) = server_with_sink(FakeQuestionReply::FirstOption);
        // Five options: over Claude's documented ceiling of four.
        let five = serde_json::json!({
            "questions": [{
                "question": "Pick one",
                "options": [
                    { "label": "a" }, { "label": "b" }, { "label": "c" },
                    { "label": "d" }, { "label": "e" }
                ]
            }]
        });
        let out = s.ask_user_question_impl("conv-1", five).await.unwrap();
        assert_eq!(out.is_error, Some(true));
        assert!(render(&out).contains("at most 4"), "{}", render(&out));
        assert!(
            sink.seen().is_empty(),
            "an unusable form must not become a parked question"
        );
    }

    #[test]
    fn ask_tool_is_listed_only_with_a_sink_permission_and_conversation() {
        let with_sink = fixture().with_user_question_sink(FakeQuestionSink::new(
            FakeQuestionReply::FirstOption,
        ));
        // No HTTP request (stdio / named pipe / shim): no conversation, no tool.
        assert!(!with_sink.ask_tool_listed(None));
        // Header absent from an HTTP request.
        assert!(!with_sink.ask_tool_listed(Some(&ask_parts(None))));
        // The dsh case.
        assert!(with_sink.ask_tool_listed(Some(&ask_parts(Some("conv-1")))));
        // No interactive host installed.
        assert!(!fixture().ask_tool_listed(Some(&ask_parts(Some("conv-1")))));
        // mcp.permissions denies it.
        let denied = with_sink.clone().with_permissions(super::super::McpPermissions {
            allow: vec![],
            deny: vec!["gaviero:ask_user_question".into()],
        });
        assert!(!denied.ask_tool_listed(Some(&ask_parts(Some("conv-1")))));
    }

    #[test]
    fn ask_tool_is_exempt_from_the_exposed_tools_budget() {
        // `exposedTools` budgets retrieval tools; hiding the interactive
        // channel would leave a dsh session unable to ask anything. Same
        // precedent as `memory_ping`.
        let s = fixture()
            .with_user_question_sink(FakeQuestionSink::new(FakeQuestionReply::FirstOption))
            .with_exposed_tools(vec!["memory_search".into()]);
        assert!(s.ask_tool_listed(Some(&ask_parts(Some("conv-1")))));
    }

    #[test]
    fn get_tool_exposes_the_ask_tool_only_when_a_sink_exists() {
        let s = fixture().with_user_question_sink(FakeQuestionSink::new(
            FakeQuestionReply::FirstOption,
        ));
        let tool = s
            .get_tool(super::super::ask::TOOL_ASK_USER_QUESTION)
            .expect("sink installed");
        assert_eq!(tool.name, super::super::ask::TOOL_ASK_USER_QUESTION);
        assert!(fixture().get_tool(super::super::ask::TOOL_ASK_USER_QUESTION).is_none());
    }

    #[test]
    fn the_context_free_tool_list_never_contains_the_ask_tool() {
        // `listed_tools()` has no request context, so it must not advertise a
        // tool whose presence depends on one — the snapshots and the in-process
        // specs are built from it.
        let s = fixture().with_user_question_sink(FakeQuestionSink::new(
            FakeQuestionReply::FirstOption,
        ));
        assert!(
            !s.listed_tool_names()
                .contains(&super::super::ask::TOOL_ASK_USER_QUESTION.to_string())
        );
    }
}
