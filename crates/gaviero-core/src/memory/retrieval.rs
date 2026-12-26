//! Centralised memory retrieval (Tier S / S1 + Tier B / B2 + B3).
//!
//! Every retrieval surface — chat injection, MCP `memory_search`, the TUI
//! memory panel's search bar, and the eval harness — funnels through
//! [`retrieve_ranked`]. The chat path adds prompt-rendering on top via
//! [`retrieve_for_chat_with_reranker`]; the other surfaces consume the
//! ranked pool directly.
//!
//! Pipeline (single source of truth):
//!
//! 1. Run [`MemoryStore::search_scoped`] with the configured retrieval
//!    mode (`merged` per B3, or `cascade` behind a kill switch).
//! 2. If a reranker is supplied and enabled, score `(query, candidate)`
//!    pairs jointly, **calibrate** the raw logits via sigmoid into
//!    `[0, 1]`, and blend with the composite score (`w * cal + (1-w) *
//!    composite`). Calibration is required so the blend stays in a
//!    comparable range — raw logits would otherwise dominate.
//! 3. Return the ranked top-K plus a per-candidate pool trace
//!    ([`CandidatePoolEntry`]) recording raw + calibrated + blended
//!    scores for the S4 manifest writer.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::Result;

use super::scope::{
    MemoryScope, MemoryType, SCOPE_GLOBAL, SCOPE_MODULE, SCOPE_REPO, SCOPE_WORKSPACE,
};
use super::near_duplicates::outdated;
use super::scoring::{MemoryKey, ScoredMemory, SearchConfig};
use super::stores::MemoryStores;
use super::trust_defaults::MemorySource;

/// Footer line appended to a constitution `<project_memory>` block so
/// subprocess agents know the archive is MCP `memory_search`.
pub const CONSTITUTION_ARCHIVE_HINT: &str =
    "# archive → memory_search; code → repo_outline / node_doc. Skip grepable facts.\n";

/// Settings block for chat-turn memory injection.
///
/// Parsed from `.gaviero/settings.json` key `memory.chatInjection`. Defaults
/// match constitution injection: Workspace ∪ Repo ∪ Module, Global off,
/// 5 items, 400-token budget, similarity floor 0.3.
#[derive(Debug, Clone)]
pub struct ChatInjectionConfig {
    /// Master switch. When false, `retrieve_for_chat` returns `None` without
    /// touching the store. Matches `memory.chatInjection.enabled`.
    pub enabled: bool,
    /// Which scope levels to admit into the candidate pool. Items outside
    /// this set are dropped with `exclusion_reason = "scope_filter"`.
    pub scopes: ScopeMix,
    /// Hard cap on memories injected (post-budget trim).
    pub max_items: usize,
    /// Approx token budget for the rendered block (4 chars/token heuristic;
    /// plan allows conservative under-count).
    pub token_budget: usize,
    /// Similarity floor; items below are dropped with
    /// `exclusion_reason = "below_min_similarity"`.
    pub min_similarity: f32,
    /// Reranker floor (raw logit; `memory.chatInjection.minRerankScore`,
    /// default 0): a reranked item below it is dropped with
    /// `exclusion_reason = "below_min_rerank_score"`. Items the reranker
    /// did not score (reranker off or failed) are never cut by it.
    pub min_rerank_score: f32,
    /// When true (default), only constitution-admitted rows enter the
    /// first-turn prompt. MCP `memory_search` remains the archive.
    pub constitution_only: bool,
    /// Types admitted when `constitution_only` is set, in addition to
    /// `UserRemember` / `UserPanel` sources. Empty still admits user sources.
    pub constitution_types: Vec<MemoryType>,
}

impl Default for ChatInjectionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            scopes: ScopeMix::default(),
            max_items: 5,
            token_budget: 400,
            min_similarity: 0.3,
            min_rerank_score: 0.0,
            constitution_only: true,
            constitution_types: Self::default_constitution_types(),
        }
    }
}

impl ChatInjectionConfig {
    pub fn default_constitution_types() -> Vec<MemoryType> {
        vec![
            MemoryType::Decision,
            MemoryType::Convention,
            MemoryType::Invariant,
            MemoryType::Preference,
        ]
    }

    /// Parse constitution type names from settings. Unknown names are ignored.
    pub fn types_from_names(names: &[String]) -> Vec<MemoryType> {
        names
            .iter()
            .filter_map(|n| match n.to_ascii_lowercase().as_str() {
                "decision" => Some(MemoryType::Decision),
                "convention" => Some(MemoryType::Convention),
                "invariant" => Some(MemoryType::Invariant),
                "preference" => Some(MemoryType::Preference),
                "factual" => Some(MemoryType::Factual),
                "procedural" => Some(MemoryType::Procedural),
                "pattern" => Some(MemoryType::Pattern),
                "gotcha" => Some(MemoryType::Gotcha),
                "lesson" => Some(MemoryType::Lesson),
                "error" => Some(MemoryType::Error),
                _ => None,
            })
            .collect()
    }
}

/// Automatic injection (chat first turn and `/inject`, planner, swarm
/// bundle) admits only `Record` rows. History is audit data; Summaries are
/// archive-only and reachable through MCP `memory_search` kind "summary".
pub fn admit_auto_injection(m: &ScoredMemory) -> bool {
    m.kind.injects_into_chat_by_default()
}

/// Constitution admission (D1). Used by chat injection and the swarm bundle.
pub fn admit_constitution(m: &ScoredMemory, cfg: &ChatInjectionConfig) -> bool {
    if !cfg.constitution_only {
        return true;
    }
    matches!(
        m.source,
        MemorySource::UserRemember | MemorySource::UserPanel
    ) || cfg.constitution_types.contains(&m.memory_type)
}

/// Which scope levels participate in chat injection.
#[derive(Debug, Clone, Copy)]
pub struct ScopeMix {
    pub workspace: bool,
    pub repo: bool,
    pub module: bool,
    pub global: bool,
}

impl Default for ScopeMix {
    fn default() -> Self {
        Self {
            workspace: true,
            repo: true,
            module: true,
            global: false,
        }
    }
}

impl ScopeMix {
    /// Parse a slice of user-provided scope names. Unknown names are ignored
    /// so adding new scopes later doesn't error-out old settings files.
    pub fn from_names(names: &[String]) -> Self {
        let mut mix = Self {
            workspace: false,
            repo: false,
            module: false,
            global: false,
        };
        let mut seen = HashSet::new();
        for n in names {
            match n.to_ascii_lowercase().as_str() {
                "workspace" => {
                    mix.workspace = true;
                    seen.insert("workspace");
                }
                "repo" => {
                    mix.repo = true;
                    seen.insert("repo");
                }
                "module" => {
                    mix.module = true;
                    seen.insert("module");
                }
                "global" => {
                    mix.global = true;
                    seen.insert("global");
                }
                _ => {}
            }
        }
        if seen.is_empty() {
            Self::default()
        } else {
            mix
        }
    }

    fn admits(&self, scope_level: i32) -> bool {
        match scope_level {
            l if l == SCOPE_GLOBAL => self.global,
            l if l == SCOPE_WORKSPACE => self.workspace,
            l if l == SCOPE_REPO => self.repo,
            l if l == SCOPE_MODULE => self.module,
            _ => false,
        }
    }
}

/// Structured outcome of a chat-turn retrieval. Consumed by the prompt
/// assembler (block + items) and by S4's manifest writer (pool).
#[derive(Debug, Clone)]
pub struct ChatInjection {
    /// Memories actually spliced into the prompt, in injection order.
    pub items: Vec<ScoredMemory>,
    /// Rendered `<project_memory>` block. Empty string when `items` is empty
    /// — callers should still test before splicing.
    pub block: String,
    /// Approximate tokens consumed by `block` (chars / 4).
    pub tokens_used: usize,
    /// Configured budget at the time of retrieval.
    pub token_budget: usize,
    /// Full candidate pool with per-item disposition. Written to the S4
    /// manifest verbatim; callers should treat this as opaque.
    pub pool: Vec<CandidatePoolEntry>,
}

/// One row of the S4 candidate-pool trace.
///
/// B2: when the cross-encoder reranker is enabled and the candidate
/// participated in rerank, three rerank fields are populated:
/// `rerank_score` (raw logit, kept for debugging only), `rerank_calibrated`
/// (sigmoid into `[0, 1]`, what the blend actually used), and
/// `blended_score` (`w * cal + (1 - w) * composite`). Otherwise all
/// three are `None` so manifests stay backward-compatible with v1.
#[derive(Debug, Clone)]
pub struct CandidatePoolEntry {
    pub memory_id: i64,
    /// Owning scope level; with `repo_id` and `memory_id` it forms the
    /// row's [`MemoryKey`]. Not written to the manifest.
    pub scope_level: i32,
    /// Owning folder for repo / module rows. Not written to the manifest.
    pub repo_id: Option<String>,
    pub scope_label: String,
    pub namespace: String,
    pub raw_similarity: f32,
    pub composite_score: f32,
    pub selected: bool,
    pub exclusion_reason: Option<String>,
    /// B2: raw cross-encoder logit. `None` when reranker disabled or
    /// the candidate was excluded before reranking ran.
    pub rerank_score: Option<f32>,
    /// B2: sigmoid-calibrated rerank score in `[0, 1]`. Stored
    /// separately from the raw logit so the manifest is interpretable
    /// across model swaps and the blend math is transparent.
    pub rerank_calibrated: Option<f32>,
    /// B2: `w * rerank_calibrated + (1 - w) * composite`. `None` mirrors
    /// `rerank_score`'s semantics.
    pub blended_score: Option<f32>,
}

impl CandidatePoolEntry {
    /// This entry's [`MemoryKey`].
    pub fn memory_key(&self) -> MemoryKey {
        (self.scope_level, self.repo_id.clone(), self.memory_id)
    }
}

/// Settings block for the retrieval engine itself (pool sizing).
///
/// Distinct from [`ChatInjectionConfig`] (which is a chat-only filter
/// layer) and [`super::RerankConfig`] (B2). Resolved from
/// `memory.retrieval.*` at workspace open and threaded into every call.
#[derive(Debug, Clone)]
pub struct RetrievalConfig {
    /// Per-scope vector candidate cap (B3). Caps the pool fed to the
    /// merge stage so a single noisy scope can't dominate.
    pub per_scope_top_k: usize,
    /// Cap on the merged pool *before* rerank (B3). Composite-rank
    /// truncates to this size so the reranker never sees more.
    pub max_merged_pool: usize,
}

impl Default for RetrievalConfig {
    fn default() -> Self {
        Self {
            per_scope_top_k: 20,
            max_merged_pool: 50,
        }
    }
}

/// Output of the central [`retrieve_ranked`] engine.
#[derive(Debug, Clone, Default)]
pub struct RetrievalOutput {
    /// Top-K ranked memories after rerank-blend (when applicable).
    pub items: Vec<ScoredMemory>,
    /// Per-candidate trace covering everything inspected by the engine
    /// (including those excluded by the similarity floor or trimmed
    /// after rerank). Used by the S4 manifest writer verbatim.
    pub pool: Vec<CandidatePoolEntry>,
}

/// Central retrieval engine.
///
/// The single entry point used by chat injection, MCP `memory_search`,
/// the TUI memory panel, and the eval harness. Surface-specific
/// filtering (scope mix, min-similarity floor, token budget, prompt
/// rendering) layers on top — never inside this function.
///
/// Returns the ranked pool plus a candidate-pool trace; callers that
/// only need the items can ignore `pool`. On rerank failure (model
/// error, latency budget exceeded), retrieval silently degrades to
/// composite-only ranking — never errors.
pub async fn retrieve_ranked(
    stores: &Arc<MemoryStores>,
    memory_scope: &MemoryScope,
    query: &str,
    limit: usize,
    retrieval_cfg: &RetrievalConfig,
    reranker: Option<&dyn crate::memory::Reranker>,
    rerank_cfg: Option<&crate::memory::RerankConfig>,
) -> Result<RetrievalOutput> {
    retrieve_ranked_with_levels(
        stores,
        memory_scope,
        query,
        limit,
        retrieval_cfg,
        reranker,
        rerank_cfg,
        None,
    )
    .await
}

/// [`retrieve_ranked`] with an optional single-level scope restriction
/// (a `SCOPE_*` constant threaded into [`SearchConfig::level_restriction`]).
/// Backs the MCP `memory_search.scope_hint` parameter; every other
/// surface passes `None` via [`retrieve_ranked`].
#[allow(clippy::too_many_arguments)]
pub async fn retrieve_ranked_with_levels(
    stores: &Arc<MemoryStores>,
    memory_scope: &MemoryScope,
    query: &str,
    limit: usize,
    retrieval_cfg: &RetrievalConfig,
    reranker: Option<&dyn crate::memory::Reranker>,
    rerank_cfg: Option<&crate::memory::RerankConfig>,
    level_restriction: Option<i32>,
) -> Result<RetrievalOutput> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Ok(RetrievalOutput::default());
    }

    // Oversample target: when the reranker is on, we want enough
    // candidates to actually reorder the top-K; otherwise grow modestly
    // beyond `limit` so post-trim doesn't lose good hits.
    let rerank_active = reranker.is_some() && rerank_cfg.map(|c| c.enabled).unwrap_or(false);
    let pool_target = if rerank_active {
        rerank_cfg
            .map(|c| c.pool_size.max(limit))
            .unwrap_or(retrieval_cfg.max_merged_pool)
    } else {
        (limit * 4).max(20)
    };
    let oversample = pool_target.min(retrieval_cfg.max_merged_pool.max(limit));

    let search_cfg = SearchConfig::new(trimmed, memory_scope.clone())
        .with_max_results(oversample)
        .with_per_level_limit(retrieval_cfg.per_scope_top_k)
        .with_level_restriction(level_restriction);
    let raw = stores.multi_scope_retrieve(&search_cfg).await?;

    let mut pool: Vec<CandidatePoolEntry> = raw
        .iter()
        .map(|m| CandidatePoolEntry {
            memory_id: m.id,
            scope_level: m.scope_level,
            repo_id: m.repo_id.clone(),
            scope_label: format_scope_label(m),
            namespace: m.namespace.clone(),
            raw_similarity: m.raw_similarity,
            composite_score: m.final_score,
            selected: true,
            exclusion_reason: None,
            rerank_score: None,
            rerank_calibrated: None,
            blended_score: None,
        })
        .collect();
    let mut kept: Vec<ScoredMemory> = raw;

    // ── B2: rerank stage (calibrated blend) ───────────────────────
    if rerank_active && !kept.is_empty() {
        let cfg = rerank_cfg.expect("rerank_active implies rerank_cfg");
        let pool_size = cfg.pool_size.max(1).min(retrieval_cfg.max_merged_pool);
        kept.truncate(pool_size);

        let texts: Vec<&str> = kept.iter().map(|m| m.content.as_str()).collect();
        let rr = reranker.expect("rerank_active implies reranker");

        let started = std::time::Instant::now();
        let result = rr.rerank(trimmed, &texts).await;
        let elapsed = started.elapsed();

        match result {
            Ok(scores) if scores.len() == kept.len() => {
                if elapsed.as_millis() as u64 > cfg.max_latency_ms {
                    tracing::warn!(
                        target: "memory_rerank",
                        elapsed_ms = elapsed.as_millis() as u64,
                        budget_ms = cfg.max_latency_ms,
                        "rerank exceeded latency budget — applied this turn"
                    );
                }
                let blend_meta =
                    crate::memory::apply_reranker_blend(&mut kept, &scores, cfg.blend_weight);
                let mut by_key: HashMap<MemoryKey, (f32, f32, f32)> = HashMap::new();
                for (m, (r, cal, b)) in kept.iter().zip(blend_meta.iter()) {
                    by_key.insert(m.memory_key(), (*r, *cal, *b));
                }
                for entry in pool.iter_mut() {
                    if let Some((r, cal, b)) = by_key.get(&entry.memory_key()) {
                        entry.rerank_score = Some(*r);
                        entry.rerank_calibrated = Some(*cal);
                        entry.blended_score = Some(*b);
                    }
                }
            }
            Ok(scores) => {
                tracing::warn!(
                    target: "memory_rerank",
                    expected = kept.len(),
                    got = scores.len(),
                    "rerank wrong score count; falling back to composite"
                );
            }
            Err(e) => {
                tracing::warn!(
                    target: "memory_rerank",
                    error = %e,
                    "rerank failed; falling back to composite"
                );
            }
        }
    }

    // Trim to the caller's requested top-K. Mark trimmed candidates in
    // the pool trace as `selected = false` with reason `top_k_trim` so
    // the manifest reflects exactly what the caller saw.
    if kept.len() > limit {
        kept.truncate(limit);
    }
    let kept_keys: HashSet<MemoryKey> = kept.iter().map(ScoredMemory::memory_key).collect();
    for entry in pool.iter_mut() {
        if entry.selected && !kept_keys.contains(&entry.memory_key()) {
            entry.selected = false;
            entry.exclusion_reason = Some("top_k_trim".to_string());
        }
    }

    Ok(RetrievalOutput { items: kept, pool })
}

/// Retrieve memory for a single chat turn.
///
/// Returns `None` when injection is disabled or the query is empty. Returns
/// `Some(ChatInjection)` with `items.is_empty()` when the pool has no
/// admissible candidates — callers can distinguish "injection off" from
/// "nothing found" by inspecting `items` / `pool`.
///
/// This is the no-reranker variant kept for backward compatibility.
/// See [`retrieve_for_chat_with_reranker`] for the B2-enabled path.
pub async fn retrieve_for_chat(
    stores: &Arc<MemoryStores>,
    memory_scope: &MemoryScope,
    query: &str,
    config: &ChatInjectionConfig,
) -> Result<Option<ChatInjection>> {
    retrieve_for_chat_with_reranker(
        stores,
        memory_scope,
        query,
        config,
        &RetrievalConfig::default(),
        None,
        None,
    )
    .await
}

/// B2: retrieve memory for chat with an optional reranker.
///
/// Thin wrapper around the central [`retrieve_ranked`] engine that
/// applies the chat-specific filter layer (scope mix, min-similarity,
/// max-items, token budget) and renders the `<project_memory>` block.
pub async fn retrieve_for_chat_with_reranker(
    stores: &Arc<MemoryStores>,
    memory_scope: &MemoryScope,
    query: &str,
    config: &ChatInjectionConfig,
    retrieval_cfg: &RetrievalConfig,
    reranker: Option<&dyn crate::memory::Reranker>,
    rerank_cfg: Option<&crate::memory::RerankConfig>,
) -> Result<Option<ChatInjection>> {
    if !config.enabled {
        return Ok(None);
    }
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    // Pull a pool large enough to survive the chat filters; the engine
    // caps at `max_merged_pool` so we never blow up unbounded.
    let engine_limit = (config.max_items * 4).max(40);
    let out = retrieve_ranked(
        stores,
        memory_scope,
        trimmed,
        engine_limit,
        retrieval_cfg,
        reranker,
        rerank_cfg,
    )
    .await?;

    let RetrievalOutput {
        items: ranked,
        mut pool,
    } = out;

    let embeddings = embeddings_or_none(stores, &ranked).await;
    let (block, items, tokens_used) = apply_chat_filters(ranked, &embeddings, &mut pool, config);

    Ok(Some(ChatInjection {
        items,
        block,
        tokens_used,
        token_budget: config.token_budget,
        pool,
    }))
}

/// Embeddings for [`outdated`]. When they cannot be read the rule is skipped:
/// an outdated memory in the prompt is better than none at all.
pub(crate) async fn embeddings_or_none(
    stores: &Arc<MemoryStores>,
    rows: &[ScoredMemory],
) -> HashMap<MemoryKey, Vec<f32>> {
    stores.embeddings_for(rows).await.unwrap_or_else(|e| {
        tracing::warn!(target: "memory_retrieval", error = %format!("{e:#}"),
            "embeddings not read; outdated near-duplicates are not dropped");
        HashMap::new()
    })
}

/// Chat-side filtering (kind, scope mix, similarity and rerank floors,
/// constitution), then `max_items` and the token budget. Marks every
/// excluded entry in `pool` so the S4 manifest matches what the caller
/// saw. Rows are matched by [`MemoryKey`]: the same id can exist in
/// several stores. Returns the block, the emitted items and the tokens used.
fn apply_chat_filters(
    ranked: Vec<ScoredMemory>,
    embeddings: &HashMap<MemoryKey, Vec<f32>>,
    pool: &mut [CandidatePoolEntry],
    config: &ChatInjectionConfig,
) -> (String, Vec<ScoredMemory>, usize) {
    // Chat-side filtering: scope mix, min-similarity floor, reranker floor.
    let mut kept: Vec<ScoredMemory> = Vec::with_capacity(ranked.len());
    let mut filter_reasons: HashMap<MemoryKey, &'static str> = HashMap::new();
    let in_scope: Vec<&ScoredMemory> = ranked
        .iter()
        .filter(|m| admit_auto_injection(m) && config.scopes.admits(m.scope_level))
        .collect();
    let outdated = outdated(&in_scope, embeddings);
    for m in ranked {
        if !admit_auto_injection(&m) {
            filter_reasons.insert(m.memory_key(), "kind_filter");
            continue;
        }
        if !config.scopes.admits(m.scope_level) {
            filter_reasons.insert(m.memory_key(), "scope_filter");
            continue;
        }
        if m.raw_similarity < config.min_similarity {
            filter_reasons.insert(m.memory_key(), "below_min_similarity");
            continue;
        }
        if m.rerank_score.is_some_and(|s| s < config.min_rerank_score) {
            filter_reasons.insert(m.memory_key(), "below_min_rerank_score");
            continue;
        }
        if !admit_constitution(&m, config) {
            filter_reasons.insert(m.memory_key(), "constitution_filter");
            continue;
        }
        if outdated.contains(&m.memory_key()) {
            filter_reasons.insert(m.memory_key(), "outdated_by_newer");
            continue;
        }
        kept.push(m);
    }

    // Apply max_items first, then token budget via render_block.
    kept.truncate(config.max_items);
    let (block, items, tokens_used) =
        render_block(&kept, config.token_budget, config.constitution_only);

    // Reflect chat filters / budget trims in the pool trace so the
    // S4 manifest matches what the caller actually saw.
    let kept_keys: HashSet<MemoryKey> = items.iter().map(ScoredMemory::memory_key).collect();
    for entry in pool.iter_mut() {
        let key = entry.memory_key();
        if let Some(reason) = filter_reasons.get(&key) {
            entry.selected = false;
            entry.exclusion_reason = Some((*reason).to_string());
        } else if entry.selected && !kept_keys.contains(&key) {
            entry.selected = false;
            entry.exclusion_reason = Some("token_budget".to_string());
        }
    }

    (block, items, tokens_used)
}

/// Render the `<project_memory>` block, stopping once the token budget is
/// exhausted. Returns the block text, the items actually emitted, and the
/// approximate tokens consumed.
fn render_block(
    kept: &[ScoredMemory],
    token_budget: usize,
    constitution_only: bool,
) -> (String, Vec<ScoredMemory>, usize) {
    if kept.is_empty() {
        return (String::new(), Vec::new(), 0);
    }
    const CHARS_PER_TOKEN: usize = 4;
    let char_budget = token_budget.saturating_mul(CHARS_PER_TOKEN);

    let header = "<project_memory>\n";
    let footer = "</project_memory>";
    let hint = if constitution_only {
        CONSTITUTION_ARCHIVE_HINT
    } else {
        ""
    };
    let mut body = String::new();
    let mut emitted: Vec<ScoredMemory> = Vec::new();
    let overhead = header.len() + footer.len();

    for m in kept {
        let line = format!(
            "- [{}] {}{}: {}\n",
            format_scope_label(m),
            m.memory_type.as_str(),
            ref_and_date(m),
            crate::secret_scan::redact(m.content.trim()).0
        );
        let hint_len = if emitted.is_empty() { 0 } else { hint.len() };
        if overhead + body.len() + line.len() + hint_len > char_budget && !emitted.is_empty() {
            break;
        }
        body.push_str(&line);
        emitted.push(m.clone());
    }

    if emitted.is_empty() {
        return (String::new(), Vec::new(), 0);
    }

    let include_hint = !hint.is_empty() && overhead + body.len() + hint.len() <= char_budget;
    let mut out = String::with_capacity(overhead + body.len() + hint.len());
    out.push_str(header);
    out.push_str(&body);
    if include_hint {
        out.push_str(hint);
    }
    out.push_str(footer);
    let tokens_used = out.len().div_ceil(CHARS_PER_TOKEN);
    (out, emitted, tokens_used)
}

/// A memory's short ref: the first 8 characters of its content hash, when
/// they are lowercase hex. Agents name a memory by it (`supersedes`); it is
/// the same in every DB, unlike row ids.
pub fn memory_ref(content_hash: &str) -> Option<&str> {
    content_hash
        .get(..8)
        .filter(|r| r.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

/// ` (a1b2c3d4, 2026-05-02)`, leaving out a missing part; empty with neither.
fn ref_and_date(m: &ScoredMemory) -> String {
    let parts: Vec<&str> = [memory_ref(&m.content_hash), m.created_at.get(..10)]
        .into_iter()
        .flatten()
        .collect();
    if parts.is_empty() {
        String::new()
    } else {
        format!(" ({})", parts.join(", "))
    }
}

fn format_scope_label(m: &ScoredMemory) -> String {
    match m.scope_level {
        SCOPE_GLOBAL => "global".to_string(),
        SCOPE_WORKSPACE => "workspace".to_string(),
        SCOPE_REPO => "repo".to_string(),
        SCOPE_MODULE => m
            .module_path
            .clone()
            .map(|p| format!("module:{p}"))
            .unwrap_or_else(|| "module".to_string()),
        _ => m.scope_path.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_mix_defaults_cover_plan_recommendation() {
        let m = ScopeMix::default();
        assert!(m.workspace && m.repo && m.module);
        assert!(!m.global, "plan defaults Global off");
    }

    #[test]
    fn scope_mix_from_names_parses_known_values() {
        let m = ScopeMix::from_names(&["repo".to_string(), "Global".to_string()]);
        assert!(m.repo && m.global);
        assert!(!m.workspace && !m.module);
    }

    #[test]
    fn scope_mix_from_empty_returns_defaults() {
        let m = ScopeMix::from_names(&[]);
        let d = ScopeMix::default();
        assert_eq!(m.workspace, d.workspace);
        assert_eq!(m.global, d.global);
    }

    #[test]
    fn injected_line_shows_ref_and_date() {
        let mut m = scored(1, MemoryType::Decision, MemorySource::LlmAnnotated, "use the gate");
        m.content_hash = "a1b2c3d4e5f6".into();
        m.created_at = "2026-05-02 10:11:12".into();
        let (block, _, _) = render_block(std::slice::from_ref(&m), 400, false);
        assert!(
            block.contains("- [workspace] decision (a1b2c3d4, 2026-05-02): use the gate\n"),
            "{block}"
        );

        m.created_at = String::new();
        let (block, _, _) = render_block(std::slice::from_ref(&m), 400, false);
        assert!(block.contains("- [workspace] decision (a1b2c3d4): use the gate\n"), "{block}");

        m.content_hash = "not-hex!".into();
        let (block, _, _) = render_block(std::slice::from_ref(&m), 400, false);
        assert!(block.contains("- [workspace] decision: use the gate\n"), "{block}");

        assert_eq!(memory_ref("A1B2C3D4"), None);
        assert_eq!(memory_ref("a1b2c3"), None);
        assert_eq!(memory_ref("0123abcdef"), Some("0123abcd"));
    }

    #[test]
    fn render_block_empty_when_no_items() {
        let (block, items, tokens) = render_block(&[], 1000, false);
        assert!(block.is_empty());
        assert!(items.is_empty());
        assert_eq!(tokens, 0);
    }

    #[test]
    fn retrieval_config_defaults_match_plan() {
        let c = RetrievalConfig::default();
        assert_eq!(c.per_scope_top_k, 20);
        assert_eq!(c.max_merged_pool, 50);
    }

    fn scored(
        id: i64,
        memory_type: MemoryType,
        source: MemorySource,
        content: &str,
    ) -> ScoredMemory {
        ScoredMemory {
            id,
            content: content.to_string(),
            content_hash: format!("h{id}"),
            scope_level: SCOPE_WORKSPACE,
            scope_path: "workspace".into(),
            repo_id: None,
            module_path: None,
            memory_type,
            trust: crate::memory::scope::Trust::Medium,
            importance: 0.8,
            access_count: 0,
            created_at: String::new(),
            updated_at: String::new(),
            accessed_at: None,
            tag: None,
            namespace: "ws".into(),
            key: format!("k{id}"),
            source,
            trust_score: 0.8,
            kind: crate::memory::MemoryKind::Record,
            raw_similarity: 0.9,
            final_score: 0.9,
            rerank_score: None,
        }
    }

    fn pool_entry(m: &ScoredMemory) -> CandidatePoolEntry {
        CandidatePoolEntry {
            memory_id: m.id,
            scope_level: m.scope_level,
            repo_id: m.repo_id.clone(),
            scope_label: format_scope_label(m),
            namespace: m.namespace.clone(),
            raw_similarity: m.raw_similarity,
            composite_score: m.final_score,
            selected: true,
            exclusion_reason: None,
            rerank_score: None,
            rerank_calibrated: None,
            blended_score: None,
        }
    }

    /// Global and workspace DBs have independent rowid spaces, so id 1
    /// can be two different rows. The chat filter maps must keep them
    /// apart: one row's exclusion never marks the other.
    #[test]
    fn same_id_in_two_stores_is_kept_twice() {
        let mut global = scored(1, MemoryType::Decision, MemorySource::LlmAnnotated, "global rule");
        global.scope_level = SCOPE_GLOBAL;
        global.scope_path = "global".into();
        let workspace = scored(1, MemoryType::Decision, MemorySource::LlmAnnotated, "ws rule");
        let ranked = vec![global, workspace];

        // Both scopes admitted: both rows are injected and selected.
        let mut cfg = ChatInjectionConfig::default();
        cfg.scopes.global = true;
        let mut pool: Vec<_> = ranked.iter().map(pool_entry).collect();
        let (_, items, _) = apply_chat_filters(ranked.clone(), &HashMap::new(), &mut pool, &cfg);
        assert_eq!(items.len(), 2);
        assert!(pool.iter().all(|e| e.selected && e.exclusion_reason.is_none()));

        // Global off (the default): only the global row is excluded.
        let cfg = ChatInjectionConfig::default();
        assert!(!cfg.scopes.global);
        let mut pool: Vec<_> = ranked.iter().map(pool_entry).collect();
        let (_, items, _) = apply_chat_filters(ranked, &HashMap::new(), &mut pool, &cfg);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].scope_level, SCOPE_WORKSPACE);
        assert!(!pool[0].selected);
        assert_eq!(pool[0].exclusion_reason.as_deref(), Some("scope_filter"));
        assert!(pool[1].selected, "the workspace row with the same id stays selected");
        assert_eq!(pool[1].exclusion_reason, None);
    }

    #[test]
    fn admit_auto_injection_admits_only_records() {
        let mut record = scored(1, MemoryType::Decision, MemorySource::LlmAnnotated, "r");
        record.kind = crate::memory::MemoryKind::Record;
        let mut history = scored(2, MemoryType::Decision, MemorySource::RawTranscript, "h");
        history.kind = crate::memory::MemoryKind::History;
        let mut summary = scored(3, MemoryType::Decision, MemorySource::LlmConsolidated, "s");
        summary.kind = crate::memory::MemoryKind::Summary;
        assert!(admit_auto_injection(&record));
        assert!(!admit_auto_injection(&history));
        assert!(!admit_auto_injection(&summary));
    }

    #[test]
    fn admit_constitution_keeps_user_factual_and_typed_decisions() {
        let cfg = ChatInjectionConfig::default();
        assert!(cfg.constitution_only);
        let extracted = scored(1, MemoryType::Factual, MemorySource::LlmExtracted, "fact");
        let user = scored(2, MemoryType::Factual, MemorySource::UserRemember, "user");
        let decision = scored(3, MemoryType::Decision, MemorySource::LlmAnnotated, "dec");
        assert!(!admit_constitution(&extracted, &cfg));
        assert!(admit_constitution(&user, &cfg));
        assert!(admit_constitution(&decision, &cfg));
        let mut open = cfg.clone();
        open.constitution_only = false;
        assert!(admit_constitution(&extracted, &open));
    }

    #[test]
    fn render_block_redacts_secrets_in_memory_content() {
        let kept = vec![scored(
            1,
            MemoryType::Decision,
            MemorySource::LlmAnnotated,
            "deploy key AKIAABCDEFGHIJKLMNOP lives in vault", // pragma: allowlist secret
        )];
        let (block, _, _) = render_block(&kept, 400, false);
        assert!(block.contains("[REDACTED:aws-access-key-id]"), "{block}");
        assert!(!block.contains("AKIAABCDEFGHIJKLMNOP")); // pragma: allowlist secret
    }

    #[test]
    fn render_block_includes_archive_hint_under_constitution() {
        let kept = vec![scored(
            1,
            MemoryType::Decision,
            MemorySource::LlmAnnotated,
            "use the write gate",
        )];
        let (block, items, tokens) = render_block(&kept, 400, true);
        assert_eq!(items.len(), 1);
        assert!(block.contains(CONSTITUTION_ARCHIVE_HINT.trim_end()));
        assert!(block.contains("</project_memory>"));
        assert!(tokens <= 400);
    }

    #[tokio::test]
    async fn retrieve_for_chat_applies_constitution_filter() {
        use crate::memory::{MemoryServices, WriteMeta, WriteScope, hash_path};

        let services = MemoryServices::for_tests_in_memory().unwrap();
        let root = std::path::Path::new("/tmp/ws-constitution");
        let repo_id = hash_path(root);
        let scope = WriteScope::Repo {
            repo_id: repo_id.clone(),
        };
        services
            .stores
            .store_scoped(
                &scope,
                "extracted factual about hashing",
                // Not the user row's type: the test embedder makes them near-duplicates.
                &WriteMeta::for_source(MemorySource::LlmExtracted).with_type(MemoryType::Procedural),
            )
            .await
            .unwrap();
        services
            .stores
            .store_scoped(
                &scope,
                "user remembered hashing convention",
                &WriteMeta::user_remember().with_type(MemoryType::Factual),
            )
            .await
            .unwrap();
        services
            .stores
            .store_scoped(
                &scope,
                "we decided hashing is sha256",
                &WriteMeta::for_source(MemorySource::LlmAnnotated).with_type(MemoryType::Decision),
            )
            .await
            .unwrap();

        let memory_scope = crate::memory::MemoryScope::from_context(root, Some(root), None, None);
        let mut cfg = ChatInjectionConfig {
            min_similarity: 0.0,
            min_rerank_score: f32::NEG_INFINITY,
            ..ChatInjectionConfig::default()
        };
        let injection = retrieve_for_chat(&services.stores, &memory_scope, "hashing", &cfg)
            .await
            .unwrap()
            .expect("enabled retrieval returns Some");
        assert!(
            injection
                .items
                .iter()
                .all(|m| m.content != "extracted factual about hashing"),
            "extracted factual must be constitution-filtered"
        );
        assert!(
            injection
                .items
                .iter()
                .any(|m| m.content.contains("user remembered")),
            "UserRemember factual must be kept"
        );
        assert!(
            injection.items.iter().any(|m| m.content.contains("sha256")),
            "Decision must be kept"
        );
        assert!(
            injection
                .pool
                .iter()
                .any(|e| e.exclusion_reason.as_deref() == Some("constitution_filter")),
            "manifest must record constitution_filter"
        );
        assert!(
            injection
                .block
                .contains(CONSTITUTION_ARCHIVE_HINT.trim_end())
        );
        assert!(injection.tokens_used <= 400);

        cfg.constitution_only = false;
        let open = retrieve_for_chat(&services.stores, &memory_scope, "hashing", &cfg)
            .await
            .unwrap()
            .expect("enabled retrieval returns Some");
        assert!(
            open.items
                .iter()
                .any(|m| m.content.contains("extracted factual")),
            "kill switch false keeps extracted factual"
        );
        assert!(!open.block.contains(CONSTITUTION_ARCHIVE_HINT.trim_end()));
    }

    /// Scores each candidate by the first word it contains from a fixed
    /// table; unknown text scores 0.
    struct TableReranker(Vec<(&'static str, f32)>);

    #[async_trait::async_trait]
    impl crate::memory::Reranker for TableReranker {
        async fn rerank(&self, _query: &str, candidates: &[&str]) -> Result<Vec<f32>> {
            Ok(candidates
                .iter()
                .map(|c| {
                    self.0
                        .iter()
                        .find(|(word, _)| c.contains(word))
                        .map(|(_, s)| *s)
                        .unwrap_or(0.0)
                })
                .collect())
        }

        fn model_id(&self) -> &str {
            "table"
        }
    }

    async fn three_decisions(root: &std::path::Path) -> Arc<MemoryStores> {
        use crate::memory::{MemoryServices, WriteMeta, WriteScope, hash_path};
        let services = MemoryServices::for_tests_in_memory().unwrap();
        let scope = WriteScope::Repo {
            repo_id: hash_path(root),
        };
        // One type each: the test embedder makes these texts near-duplicates,
        // and the newest of one type would push the others out.
        for (text, memory_type) in [
            ("alpha: the parser decision keeps spans", MemoryType::Decision),
            ("bravo: the parser decision drops trivia", MemoryType::Convention),
            ("charlie: the parser decision about colours", MemoryType::Invariant),
        ] {
            services
                .stores
                .store_scoped(
                    &scope,
                    text,
                    &WriteMeta::for_source(MemorySource::LlmAnnotated).with_type(memory_type),
                )
                .await
                .unwrap();
        }
        services.stores.clone()
    }

    /// Two statements about one thing, both stored: only the newer one is
    /// injected, and the manifest says why the other is not.
    #[tokio::test]
    async fn an_outdated_near_duplicate_is_not_injected() {
        use crate::memory::{MemoryServices, WriteMeta, WriteScope, hash_path};
        let services = MemoryServices::for_tests_in_memory().unwrap();
        let root = std::path::Path::new("/tmp/ws-outdated");
        let repo = WriteScope::Repo {
            repo_id: hash_path(root),
        };
        let meta = WriteMeta::for_source(MemorySource::LlmAnnotated).with_type(MemoryType::Decision);
        for (scope, text) in [
            (&repo, "the reranker stays off, it is too slow on this machine"),
            (&WriteScope::Workspace, "reranker enabled by default since the small model"),
        ] {
            services.stores.store_scoped(scope, text, &meta).await.unwrap();
        }
        let memory_scope = crate::memory::MemoryScope::from_context(root, Some(root), None, None);
        let cfg = ChatInjectionConfig {
            min_similarity: 0.0,
            ..ChatInjectionConfig::default()
        };
        let injection = retrieve_for_chat(&services.stores, &memory_scope, "reranker", &cfg)
            .await
            .unwrap()
            .expect("enabled retrieval returns Some");
        let injected: Vec<&str> = injection.items.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(injected, ["reranker enabled by default since the small model"]);
        let reasons: Vec<&str> = injection
            .pool
            .iter()
            .filter_map(|e| e.exclusion_reason.as_deref())
            .collect();
        assert_eq!(reasons, ["outdated_by_newer"]);
    }

    #[tokio::test]
    async fn rerank_cutoff_drops_low_scores() {
        let root = std::path::Path::new("/tmp/ws-rerank-cutoff");
        let stores = three_decisions(root).await;
        let memory_scope = crate::memory::MemoryScope::from_context(root, Some(root), None, None);
        let cfg = ChatInjectionConfig {
            min_similarity: 0.0,
            token_budget: 2000,
            ..ChatInjectionConfig::default()
        };
        assert_eq!(cfg.min_rerank_score, 0.0);
        let reranker = TableReranker(vec![("alpha", 1.0), ("bravo", 0.0), ("charlie", -0.1)]);
        let rerank_cfg = crate::memory::RerankConfig {
            enabled: true,
            ..crate::memory::RerankConfig::default()
        };
        let injection = retrieve_for_chat_with_reranker(
            &stores,
            &memory_scope,
            "parser decision",
            &cfg,
            &RetrievalConfig::default(),
            Some(&reranker),
            Some(&rerank_cfg),
        )
        .await
        .unwrap()
        .expect("enabled retrieval returns Some");
        let mut kept: Vec<&str> = injection.items.iter().map(|m| &m.content[..5]).collect();
        kept.sort();
        assert_eq!(kept, ["alpha", "bravo"], "a logit of 0 stays, -0.1 goes");
        assert!(
            injection
                .pool
                .iter()
                .any(|e| e.exclusion_reason.as_deref() == Some("below_min_rerank_score")),
            "the manifest records the cutoff"
        );
    }

    #[tokio::test]
    async fn no_rerank_score_means_no_cutoff() {
        let root = std::path::Path::new("/tmp/ws-rerank-none");
        let stores = three_decisions(root).await;
        let memory_scope = crate::memory::MemoryScope::from_context(root, Some(root), None, None);
        let cfg = ChatInjectionConfig {
            min_similarity: 0.0,
            min_rerank_score: 100.0,
            token_budget: 2000,
            ..ChatInjectionConfig::default()
        };
        let injection = retrieve_for_chat(&stores, &memory_scope, "parser decision", &cfg)
            .await
            .unwrap()
            .expect("enabled retrieval returns Some");
        assert_eq!(injection.items.len(), 3, "without a reranker nothing is cut");
        assert!(injection.items.iter().all(|m| m.rerank_score.is_none()));
    }

    /// Summaries are archive-only: even a Decision-typed Summary (which
    /// the constitution filter would admit) never reaches chat injection.
    #[tokio::test]
    async fn retrieve_for_chat_excludes_summary_rows() {
        use crate::memory::{MemoryServices, WriteMeta, WriteScope, hash_path};

        let services = MemoryServices::for_tests_in_memory().unwrap();
        let root = std::path::Path::new("/tmp/ws-summary");
        let repo_id = hash_path(root);
        let scope = WriteScope::Repo {
            repo_id: repo_id.clone(),
        };
        services
            .stores
            .store_scoped(
                &scope,
                "we decided caching uses lru",
                &WriteMeta::for_source(MemorySource::LlmAnnotated).with_type(MemoryType::Decision),
            )
            .await
            .unwrap();
        services
            .stores
            .store_scoped(
                &scope,
                "session summary: caching discussion decided lru eviction",
                &WriteMeta::for_source(MemorySource::LlmConsolidated)
                    .with_type(MemoryType::Decision)
                    .with_kind(crate::memory::MemoryKind::Summary),
            )
            .await
            .unwrap();

        let memory_scope = crate::memory::MemoryScope::from_context(root, Some(root), None, None);
        let cfg = ChatInjectionConfig {
            min_similarity: 0.0,
            min_rerank_score: f32::NEG_INFINITY,
            ..ChatInjectionConfig::default()
        };
        let injection = retrieve_for_chat(&services.stores, &memory_scope, "caching", &cfg)
            .await
            .unwrap()
            .expect("enabled retrieval returns Some");
        assert!(
            injection
                .items
                .iter()
                .any(|m| m.content == "we decided caching uses lru"),
            "the Decision record must be injected"
        );
        assert!(
            injection
                .items
                .iter()
                .all(|m| !m.content.starts_with("session summary")),
            "Summary rows must never be injected automatically"
        );
    }
}
