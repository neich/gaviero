//! Tier S / S1 + S4: provider-agnostic chat memory injection.
//!
//! Chat retrieval is bootstrap-gated (first turn or `/inject`); follow-ups
//! rely on provider resume + MCP `memory_search`. This module owns that
//! retrieval + manifest persistence so TUI, `gaviero-cli`, and headless
//! callers share one path.
//!
//! The helper is deliberately *not* an observer or a WriterMessage
//! producer beyond the manifest enqueue: callers fire whatever their
//! native event channel is from the returned [`ChatMemoryOutcome`].
//! That keeps this module free of TUI / CLI specific types.

use std::path::Path;
use std::sync::Arc;

use serde_json::Value as JsonValue;

use crate::memory::{
    ChatInjection, ChatInjectionConfig, MemoryScope, MemoryStores, RerankConfig, Reranker,
    RetrievalConfig, WriterHandle, WriterMessage, retrieval::retrieve_for_chat_with_reranker,
};
use crate::observer::ChatInjectionSummary;

use super::types::{MemorySelection, PlannerSelections};

/// Inputs for a single chat-turn injection. All fields are borrowed —
/// the caller owns lifetimes so the helper can run inside a spawned
/// task without dictating ownership.
pub struct ChatMemoryRequest<'a> {
    /// Multi-DB registry. Required for retrieval.
    pub stores: &'a Arc<MemoryStores>,
    /// Writer task handle. `None` skips the manifest enqueue
    /// (callers without a writer still get retrieval + the rendered
    /// `<project_memory>` block).
    pub writer: Option<&'a WriterHandle>,
    pub workspace_root: &'a Path,
    /// Optional workspace-folder root. When supplied, repo-scoped
    /// memories from that folder participate in retrieval.
    pub folder_root: Option<&'a Path>,
    /// User message that drives retrieval.
    pub user_prompt: &'a str,
    /// Identifiers used by the manifest persistence path. Both should
    /// be stable for the turn (the caller generates them when it
    /// initiates the turn).
    pub turn_id: &'a str,
    pub session_id: &'a str,
    pub injection_config: &'a ChatInjectionConfig,
    pub retrieval_config: &'a RetrievalConfig,
    pub reranker: Option<&'a dyn Reranker>,
    pub rerank_config: Option<&'a RerankConfig>,
    /// `memory.manifests.enabled` — when false the helper skips
    /// `WriterMessage::InjectionManifest` even if a writer is supplied.
    pub manifests_enabled: bool,
    /// `memory.manifests.captureCandidatePool` — when false the
    /// manifest carries selected ids only (smaller, no candidate pool).
    pub capture_candidate_pool: bool,
    /// Embedder + reranker names recorded on the manifest for
    /// retrospective re-evaluation across model swaps.
    pub embedder_name: &'a str,
    pub reranker_name: Option<&'a str>,
}

/// Result of [`perform_injection`]. Carries both the retrieval
/// outcome (so callers can splice it into `PlannerSelections`) and a
/// lightweight `ChatInjectionSummary` for observer / UI fan-out.
pub struct ChatMemoryOutcome {
    pub injection: Option<ChatInjection>,
    pub summary: ChatInjectionSummary,
    /// The exact manifest payload enqueued to the writer task, when one was
    /// built (an injection happened, manifests are enabled, and a writer was
    /// supplied). Exposed so hosts can show what the memory call returned
    /// without re-querying `injection_manifests`.
    pub manifest_payload: Option<JsonValue>,
    /// Retrieval failed: the turn gets no memory, and hosts show this
    /// message in the conversation.
    pub error: Option<String>,
}

/// Run S1 retrieval without module context.
///
/// This preserves the original API for workspace-wide and headless
/// callers. Interactive callers that captured a module path at turn
/// dispatch should use [`perform_injection_with_module`] so reads and
/// post-turn writes resolve against the same scope.
///
/// On retrieval error this returns an empty outcome with `error` set —
/// the turn proceeds without memory rather than aborting.
pub async fn perform_injection(req: ChatMemoryRequest<'_>) -> ChatMemoryOutcome {
    perform_injection_with_module(req, None).await
}

/// Run S1 retrieval with the module path captured for the current turn.
///
/// `module_path` must use the same repo-relative representation supplied
/// to the post-turn writer. Keeping that value unchanged makes the read
/// scope and write scope symmetric without changing persisted rows or
/// widening module visibility.
///
/// A module requires `req.folder_root`: without a folder there is no
/// stable `repo_id`, so the module context is ignored and retrieval
/// safely falls back to workspace/global scope.
pub async fn perform_injection_with_module(
    req: ChatMemoryRequest<'_>,
    module_path: Option<&str>,
) -> ChatMemoryOutcome {
    if !req.injection_config.enabled {
        return ChatMemoryOutcome {
            injection: None,
            summary: ChatInjectionSummary {
                items_injected: 0,
                pool_size: 0,
                tokens_used: 0,
                token_budget: req.injection_config.token_budget,
            },
            manifest_payload: None,
            error: None,
        };
    }

    let mut scope = MemoryScope::from_context(req.workspace_root, req.folder_root, None, None);
    if scope.repo_id.is_some() {
        scope.module_path = module_path
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(str::to_owned);
    }

    let mut error = None;
    let injection = match retrieve_for_chat_with_reranker(
        req.stores,
        &scope,
        req.user_prompt,
        req.injection_config,
        req.retrieval_config,
        req.reranker,
        req.rerank_config,
    )
    .await
    {
        Ok(inj) => inj,
        Err(e) => {
            tracing::warn!(target: "memory_chat_injection", error = %e, "retrieve_for_chat failed");
            error = Some(format!("{e:#}"));
            None
        }
    };

    let summary = ChatInjectionSummary {
        items_injected: injection.as_ref().map(|i| i.items.len()).unwrap_or(0),
        pool_size: injection.as_ref().map(|i| i.pool.len()).unwrap_or(0),
        tokens_used: injection.as_ref().map(|i| i.tokens_used).unwrap_or(0),
        token_budget: injection
            .as_ref()
            .map(|i| i.token_budget)
            .unwrap_or(req.injection_config.token_budget),
    };

    let mut manifest_payload = None;
    if let Some(ref inj) = injection
        && req.manifests_enabled
        && let Some(writer) = req.writer
    {
        let payload = build_manifest_payload(
            req.user_prompt,
            inj,
            req.capture_candidate_pool,
            req.embedder_name,
            req.reranker_name,
        );
        manifest_payload = Some(payload.clone());
        if let Err(e) = writer.enqueue(WriterMessage::InjectionManifest {
            turn_id: req.turn_id.to_string(),
            session_id: req.session_id.to_string(),
            payload,
        }) {
            tracing::warn!(
                target: "memory_chat_injection",
                error = %e,
                turn_id = req.turn_id,
                "manifest enqueue failed (writer task terminated?)"
            );
        }
    }

    ChatMemoryOutcome {
        injection,
        summary,
        manifest_payload,
        error,
    }
}

/// Tier S / S3: post-turn writer enqueueing.
///
/// Fires `WriterMessage::TurnComplete` (extractor — Tier S / S3) when
/// `extractor_enabled`. Fire-and-forget; the user is never blocked.
/// Failures log at `warn!` only — losing a post-turn enqueue is
/// recoverable, dropping the user response is not.
///
/// Callers handle their own conversation-state bookkeeping (turn-id
/// generation, module-path resolution); this helper just enqueues.
pub struct PostTurnRequest<'a> {
    pub writer: &'a WriterHandle,
    pub session_id: &'a str,
    pub turn_id: &'a str,
    pub repo_id: &'a str,
    pub module_path: Option<String>,
    pub run_id: &'a str,
    pub transcript: String,
    pub annotations: Option<JsonValue>,
    /// `memory.extractor.enabled` resolved for the turn's scope.
    pub extractor_enabled: bool,
}

/// Enqueue post-turn writer messages per [`PostTurnRequest`].
///
/// Returns `()` regardless of enqueue outcome — the message is
/// intentionally fire-and-forget. Errors from a terminated writer
/// task are logged but never propagated.
pub fn enqueue_post_turn(req: PostTurnRequest<'_>) {
    if req.extractor_enabled
        && let Err(e) = req.writer.turn_complete(
            req.session_id,
            req.turn_id,
            req.repo_id,
            req.module_path,
            req.run_id,
            req.transcript,
            req.annotations,
        )
    {
        tracing::warn!(
            target: "memory_post_turn",
            error = %e,
            turn_id = req.turn_id,
            "TurnComplete enqueue failed (writer task terminated?)"
        );
    }
}

/// Splice an injection into `PlannerSelections::memory_selections` as
/// a single pre-rendered block, matching the contract the provider
/// renderers expect (entries with `id.is_none() && namespace.is_none()`
/// are emitted as `content` verbatim).
///
/// No-op when the injection is `None` or carries an empty block.
pub fn splice_into_selections(
    injection: Option<ChatInjection>,
    selections: &mut PlannerSelections,
) {
    if let Some(inj) = injection
        && !inj.items.is_empty()
        && !inj.block.is_empty()
    {
        selections.memory_selections.push(MemorySelection {
            id: None,
            namespace: None,
            scope_label: None,
            score: None,
            trust: None,
            content: inj.block,
            source_hash: None,
            updated_at: None,
        });
    }
}

/// Add the project's pinned follow-ups (`<card dir>/.gaviero/follow-ups.json`)
/// to a new chat as a `<follow_ups>` block, the same all-`None`
/// [`MemorySelection`] shape as [`splice_into_selections`]. Returns the
/// block's estimated tokens (4 bytes each); 0 when nothing is pinned or the
/// file cannot be read. Needs no memory store.
pub fn splice_follow_ups(card_dir: &Path, selections: &mut PlannerSelections) -> usize {
    let Ok(file) = crate::overview::read_follow_ups(card_dir) else {
        return 0;
    };
    let Some(block) = crate::overview::render_follow_ups_block(&file.pinned) else {
        return 0;
    };
    let tokens = block.len().div_ceil(4);
    selections.memory_selections.push(MemorySelection {
        id: None,
        namespace: None,
        scope_label: None,
        score: None,
        trust: None,
        content: block,
        source_hash: None,
        updated_at: None,
    });
    tokens
}

/// Build the JSON payload persisted to the `injection_manifests`
/// table. Schema versioning: `v1-composite` for composite-only,
/// `v2-rerank-blend` when any candidate carries a reranker score.
/// Both shapes are additive so a v1 reader can still parse v2.
fn build_manifest_payload(
    query_text: &str,
    inj: &ChatInjection,
    include_pool: bool,
    embedder_name: &str,
    reranker_name: Option<&str>,
) -> JsonValue {
    let selected_ids: Vec<i64> = inj.items.iter().map(|m| m.id).collect();
    // Owning scope per selected row. Global / workspace / folder DBs have
    // independent rowid spaces, so a manifest reader needs (scope_level,
    // repo_id) to look each id up in the store that owns it.
    let selected: Vec<JsonValue> = inj
        .items
        .iter()
        .map(|m| {
            serde_json::json!({
                "id": m.id,
                "scope_level": m.scope_level,
                "repo_id": m.repo_id,
            })
        })
        .collect();
    let any_reranked = inj.pool.iter().any(|c| c.rerank_score.is_some());
    let schema_version = if any_reranked { 2 } else { 1 };
    let scoring_formula_version = if any_reranked {
        "v2-rerank-blend"
    } else {
        "v1-composite"
    };

    let mut payload = serde_json::json!({
        "schema_version": schema_version,
        "scoring_formula_version": scoring_formula_version,
        "embedder_name": embedder_name,
        "query_text": query_text,
        "selected_ids": selected_ids,
        "selected": selected,
        "token_budget_used": inj.tokens_used,
        "token_budget_limit": inj.token_budget,
    });

    if let Some(name) = reranker_name {
        payload["reranker_name"] = JsonValue::String(name.to_string());
    }

    // Stable scope distribution summary keyed by scope label so the
    // panel and CLI can render cross-scope balance per turn without
    // re-scanning the pool. BTreeMap is intentional — diffs across
    // replays compare identically.
    {
        use std::collections::BTreeMap;
        let mut by_scope: BTreeMap<String, (u64, u64)> = BTreeMap::new();
        for c in &inj.pool {
            let entry = by_scope.entry(c.scope_label.clone()).or_default();
            entry.0 += 1;
            if c.selected {
                entry.1 += 1;
            }
        }
        let dist: Vec<JsonValue> = by_scope
            .into_iter()
            .map(|(label, (in_pool, selected))| {
                serde_json::json!({
                    "scope_label": label,
                    "count_in_pool": in_pool,
                    "count_selected": selected,
                })
            })
            .collect();
        payload["scope_distribution"] = JsonValue::Array(dist);
    }

    if include_pool {
        let pool: Vec<JsonValue> = inj
            .pool
            .iter()
            .map(|c| {
                serde_json::json!({
                    "memory_id": c.memory_id,
                    "scope_label": c.scope_label,
                    "namespace": c.namespace,
                    "raw_similarity": c.raw_similarity,
                    "composite_score": c.composite_score,
                    "selected": c.selected,
                    "exclusion_reason": c.exclusion_reason,
                    "rerank_score": c.rerank_score,
                    "blended_score": c.blended_score,
                })
            })
            .collect();
        payload["candidate_pool"] = JsonValue::Array(pool);
    }

    payload
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{MemoryServices, ScopeMix, WriteMeta, WriteScope, hash_path};

    #[test]
    fn follow_ups_block_lists_pins() {
        use crate::overview::{FollowUpEdit, edit_follow_ups};
        let dir = tempfile::tempdir().unwrap();
        for text in ["Finish the lexer", "Release   notes\nfor 0.2"] {
            edit_follow_ups(dir.path(), &FollowUpEdit::Pin { text: text.into() }, 1).unwrap();
        }
        let mut selections = PlannerSelections::default();
        let tokens = splice_follow_ups(dir.path(), &mut selections);
        assert_eq!(selections.memory_selections.len(), 1);
        let sel = &selections.memory_selections[0];
        assert!(sel.id.is_none() && sel.namespace.is_none() && sel.scope_label.is_none());
        let block = &sel.content;
        assert!(block.starts_with("<follow_ups>\n"), "{block}");
        assert!(block.contains("- f1: Finish the lexer\n"), "{block}");
        assert!(block.contains("- f2: Release notes for 0.2\n"), "{block}");
        assert!(block.contains("\"follow_ups_done\""), "{block}");
        assert!(block.ends_with("</follow_ups>"), "{block}");
        assert_eq!(tokens, block.len().div_ceil(4));
    }

    #[test]
    fn no_pins_no_block() {
        let dir = tempfile::tempdir().unwrap();
        let mut selections = PlannerSelections::default();
        assert_eq!(splice_follow_ups(dir.path(), &mut selections), 0);
        assert!(selections.memory_selections.is_empty());
        // An unreadable file adds nothing either.
        let path = crate::overview::follow_ups_path(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "nope").unwrap();
        assert_eq!(splice_follow_ups(dir.path(), &mut selections), 0);
        assert!(selections.memory_selections.is_empty());
    }

    fn null_injection_config(enabled: bool) -> ChatInjectionConfig {
        ChatInjectionConfig {
            enabled,
            scopes: ScopeMix {
                workspace: true,
                repo: true,
                module: true,
                global: false,
            },
            max_items: 5,
            token_budget: 400,
            min_similarity: 0.0,
            min_rerank_score: f32::NEG_INFINITY,
            ..ChatInjectionConfig::default()
        }
    }

    fn null_retrieval_config() -> RetrievalConfig {
        RetrievalConfig::default()
    }

    #[tokio::test]
    async fn disabled_config_returns_empty_outcome_without_touching_writer() {
        let services = MemoryServices::for_tests_in_memory().unwrap();
        let cfg = null_injection_config(false);
        let rcfg = null_retrieval_config();
        let outcome = perform_injection(ChatMemoryRequest {
            stores: &services.stores,
            writer: Some(&services.writer),
            workspace_root: std::path::Path::new("/tmp/wsx"),
            folder_root: None,
            user_prompt: "hello",
            turn_id: "t-1",
            session_id: "s-1",
            injection_config: &cfg,
            retrieval_config: &rcfg,
            reranker: None,
            rerank_config: None,
            manifests_enabled: true,
            capture_candidate_pool: true,
            embedder_name: "null",
            reranker_name: None,
        })
        .await;
        assert!(outcome.injection.is_none());
        assert!(outcome.manifest_payload.is_none());
        assert_eq!(outcome.summary.items_injected, 0);
        assert_eq!(outcome.summary.token_budget, 400);
    }

    #[tokio::test]
    async fn outcome_carries_the_manifest_payload_it_enqueued() {
        let services = MemoryServices::for_tests_in_memory().unwrap();
        let root = std::path::Path::new("/tmp/wsx");
        let content = "manifest payload sentinel";
        services
            .stores
            .store_scoped(&WriteScope::Workspace, content, &WriteMeta::user_remember())
            .await
            .unwrap();

        let cfg = null_injection_config(true);
        let rcfg = null_retrieval_config();
        let request = |manifests_enabled| ChatMemoryRequest {
            stores: &services.stores,
            writer: Some(&services.writer),
            workspace_root: root,
            folder_root: None,
            user_prompt: content,
            turn_id: "t-manifest",
            session_id: "s-manifest",
            injection_config: &cfg,
            retrieval_config: &rcfg,
            reranker: None,
            rerank_config: None,
            manifests_enabled,
            capture_candidate_pool: true,
            embedder_name: "null",
            reranker_name: None,
        };

        let outcome = perform_injection(request(true)).await;
        let injection = outcome
            .injection
            .as_ref()
            .expect("stored row is retrievable");
        let payload = outcome
            .manifest_payload
            .expect("manifests enabled with a writer → payload built");
        assert_eq!(payload["query_text"], content);
        assert_eq!(
            payload["selected_ids"].as_array().map(Vec::len),
            Some(injection.items.len())
        );

        let outcome = perform_injection(request(false)).await;
        assert!(outcome.injection.is_some());
        assert!(
            outcome.manifest_payload.is_none(),
            "no manifest → no payload"
        );
    }

    /// Ids are only unique within their owning store, so the
    /// manifest must record every selected row's scope alongside the
    /// legacy `selected_ids` list.
    #[tokio::test]
    async fn manifest_payload_records_selected_scope() {
        let services = MemoryServices::for_tests_in_memory().unwrap();
        let root = std::path::Path::new("/tmp/wsx");
        let content = "selected scope sentinel";
        services
            .stores
            .store_scoped(&WriteScope::Workspace, content, &WriteMeta::user_remember())
            .await
            .unwrap();
        services
            .stores
            .store_scoped(
                &WriteScope::Global,
                "selected scope sentinel global",
                &WriteMeta::user_remember(),
            )
            .await
            .unwrap();

        let cfg = null_injection_config(true);
        let rcfg = null_retrieval_config();
        let outcome = perform_injection(ChatMemoryRequest {
            stores: &services.stores,
            writer: Some(&services.writer),
            workspace_root: root,
            folder_root: None,
            user_prompt: content,
            turn_id: "t-selected",
            session_id: "s-selected",
            injection_config: &cfg,
            retrieval_config: &rcfg,
            reranker: None,
            rerank_config: None,
            manifests_enabled: true,
            capture_candidate_pool: true,
            embedder_name: "null",
            reranker_name: None,
        })
        .await;
        let injection = outcome.injection.as_ref().expect("rows are retrievable");
        let payload = outcome.manifest_payload.expect("payload built");

        let selected = payload["selected"].as_array().expect("selected array");
        assert_eq!(selected.len(), injection.items.len());
        assert!(!selected.is_empty());
        for (entry, item) in selected.iter().zip(&injection.items) {
            assert_eq!(entry["id"], serde_json::json!(item.id));
            assert_eq!(entry["scope_level"], serde_json::json!(item.scope_level));
            assert_eq!(entry["repo_id"], serde_json::json!(item.repo_id));
        }
        let ids: Vec<i64> = injection.items.iter().map(|m| m.id).collect();
        assert_eq!(payload["selected_ids"], serde_json::json!(ids));
    }

    #[tokio::test]
    async fn module_context_makes_module_memory_retrievable() {
        let services = MemoryServices::for_tests_in_memory().unwrap();
        let root = std::path::Path::new("/tmp/wsx");
        let repo_id = hash_path(root);
        let module_path = "crates/gaviero-core/src";
        let content = "module-local retrieval sentinel";

        services
            .stores
            .store_scoped(
                &WriteScope::Module {
                    repo_id,
                    module_path: module_path.to_string(),
                },
                content,
                &WriteMeta::user_remember(),
            )
            .await
            .unwrap();

        let cfg = null_injection_config(true);
        let rcfg = null_retrieval_config();
        let outcome = perform_injection_with_module(
            ChatMemoryRequest {
                stores: &services.stores,
                writer: None,
                workspace_root: root,
                folder_root: Some(root),
                user_prompt: content,
                turn_id: "t-module",
                session_id: "s-module",
                injection_config: &cfg,
                retrieval_config: &rcfg,
                reranker: None,
                rerank_config: None,
                manifests_enabled: false,
                capture_candidate_pool: true,
                embedder_name: "null",
                reranker_name: None,
            },
            Some(module_path),
        )
        .await;

        let injection = outcome
            .injection
            .expect("module context should make the module row eligible");
        assert!(
            injection.items.iter().any(|item| {
                item.content == content && item.module_path.as_deref() == Some(module_path)
            }),
            "expected the matching module-scoped row in the injection"
        );
    }

    #[tokio::test]
    async fn post_turn_disabled_flags_skip_enqueue() {
        // Both flags off → no writer messages, no panics, no errors.
        let services = MemoryServices::for_tests_in_memory().unwrap();
        let depth_before = services.writer.queue_depth();
        enqueue_post_turn(PostTurnRequest {
            writer: &services.writer,
            session_id: "s-1",
            turn_id: "t-1",
            repo_id: "abc",
            module_path: None,
            run_id: "r-1",
            transcript: "user: hi\nassistant: hi back".into(),
            annotations: None,
            extractor_enabled: false,
        });
        // The writer task is async; just confirm we didn't enqueue
        // anything on the synchronous side.
        assert_eq!(services.writer.queue_depth(), depth_before);
    }

    #[tokio::test]
    async fn empty_store_yields_empty_injection() {
        let services = MemoryServices::for_tests_in_memory().unwrap();
        let cfg = null_injection_config(true);
        let rcfg = null_retrieval_config();
        let outcome = perform_injection(ChatMemoryRequest {
            stores: &services.stores,
            writer: Some(&services.writer),
            workspace_root: std::path::Path::new("/tmp/wsx"),
            folder_root: None,
            user_prompt: "any prompt",
            turn_id: "t-1",
            session_id: "s-1",
            injection_config: &cfg,
            retrieval_config: &rcfg,
            reranker: None,
            rerank_config: None,
            manifests_enabled: true,
            capture_candidate_pool: true,
            embedder_name: "null",
            reranker_name: None,
        })
        .await;
        // No writes → retrieval surfaces nothing → injection is None.
        assert_eq!(outcome.summary.items_injected, 0);
    }

    /// A failing retrieval gives the turn no memory and reports why.
    #[tokio::test]
    async fn chat_injection_error_is_reported() {
        let stores = crate::memory::MemoryStores::for_tests_in_memory(std::sync::Arc::new(
            crate::memory::embedder::FailingEmbedder,
        ))
        .unwrap();
        let cfg = null_injection_config(true);
        let rcfg = null_retrieval_config();
        let outcome = perform_injection(ChatMemoryRequest {
            stores: &stores,
            writer: None,
            workspace_root: std::path::Path::new("/tmp/wsx"),
            folder_root: None,
            user_prompt: "hello",
            turn_id: "t-err",
            session_id: "s-err",
            injection_config: &cfg,
            retrieval_config: &rcfg,
            reranker: None,
            rerank_config: None,
            manifests_enabled: true,
            capture_candidate_pool: true,
            embedder_name: "failing",
            reranker_name: None,
        })
        .await;
        assert!(outcome.injection.is_none());
        assert_eq!(outcome.summary.items_injected, 0);
        let error = outcome.error.expect("retrieval error is reported");
        assert!(error.contains("embedder offline"), "{error}");
    }
}
