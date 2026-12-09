//! Memory consolidation: run triage.
//!
//! **Run memory triage** ([`Consolidator::consolidate_run`]) runs after a
//! swarm execution or when a chat conversation closes: it promotes durable
//! run-level memories to module or repo scope, then retires (soft-deletes)
//! the run-scope rows it promoted or skipped; rows it could not promote stay.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use tracing;

use super::scope::{WriteMeta, WriteScope};
use super::store::MemoryStore;
use super::stores::MemoryStores;
use super::writer::{WriteResult, WriterConfig, WriterHandle, spawn_writer_task};

/// Wall-clock budget for one [`Consolidator::consolidate_run`] pass.
///
/// The pass awaits a writer ack per promotion and a run can carry an
/// unbounded number of rows, so without a shared deadline its worst case
/// is `rows × ACK_TIMEOUT_MS`. Once the budget is spent the remaining
/// promotions are enqueued without waiting: the writer is FIFO, so they
/// still land, but they are unconfirmed, so their run rows are kept
/// (a later pass for the same run promotes them again and dedups).
const CONSOLIDATION_BUDGET: Duration = Duration::from_secs(90);

/// Slice of [`CONSOLIDATION_BUDGET`] spent draining writes that were
/// already queued when the pass started.
const FLUSH_BUDGET: Duration = Duration::from_secs(30);

/// Below this an ack has no realistic chance of arriving, so stop waiting
/// rather than burn the tail of the budget on timeouts.
const MIN_ACK_BUDGET: Duration = Duration::from_secs(1);

/// Policy for consolidation during store operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConsolidationPolicy {
    /// Automatic dedup and merge flagging on store.
    #[default]
    Auto,
    /// No consolidation — always insert.
    None,
}

/// Result of a consolidation run.
#[derive(Debug, Default)]
pub struct ConsolidationReport {
    pub reinforced: usize,
    pub promoted: usize,
    pub pruned: usize,
}

/// Handles run-memory consolidation and promotion.
///
/// Step 7: holds the multi-DB registry. Reads against run rows go to
/// `stores.workspace()`; promotion analysis fans out across every
/// opened store via
/// [`MemoryStores::opened_stores`] / [`MemoryStores::opened_folder_stores`].
pub struct Consolidator {
    stores: Arc<MemoryStores>,
    writer: WriterHandle,
}

impl Consolidator {
    /// Legacy constructor: wraps a single [`MemoryStore`] in a
    /// single-store-fallback [`MemoryStores`]. Kept for backward
    /// compatibility with call sites that still hold an `Arc<MemoryStore>`
    /// directly. New call sites should use [`Self::with_stores`].
    pub fn new(memory: Arc<MemoryStore>) -> Self {
        Self::with_stores(MemoryStores::from_single_store(memory))
    }

    /// Step 7: registry-aware constructor. The consolidator's writer
    /// dispatches per-scope and the maintenance passes fan out across
    /// every opened DB.
    ///
    /// Spawns a **private** writer task. Any caller that already owns a
    /// writer for these stores must use [`Self::with_stores_and_writer`]
    /// instead: a second writer breaks the single-consumer invariant
    /// (both tasks then contend for the store connection and the ONNX
    /// session), and nothing outside this struct can flush the private
    /// one, so writes still queued when the handle drops race process
    /// exit. This constructor is for standalone / test use.
    pub fn with_stores(stores: Arc<MemoryStores>) -> Self {
        let writer = spawn_writer_task(WriterConfig {
            stores: stores.clone(),
            llm: None,
            observer: None,
            manifest_observer: None,
        });
        Self { stores, writer }
    }

    pub fn new_with_writer(memory: Arc<MemoryStore>, writer: WriterHandle) -> Self {
        Self {
            stores: MemoryStores::from_single_store(memory),
            writer,
        }
    }

    /// Registry + custom writer. Used by call sites (TUI) that already
    /// own a writer handle wired to the same registry.
    pub fn with_stores_and_writer(stores: Arc<MemoryStores>, writer: WriterHandle) -> Self {
        Self { stores, writer }
    }

    /// Phase 1: Triage run memories after a swarm execution.
    ///
    /// Scans all run-level memories for the completed run. For each memory,
    /// decides whether to promote to module/repo scope or discard.
    ///
    /// Without LLM: promotes all run memories with importance >= 0.4 to
    /// module scope (if module_path is set) or repo scope.
    ///
    /// Then retires (soft-deletes, restorable) the run rows it is done
    /// with: those skipped for low importance and those whose promotion
    /// the writer confirmed. A row whose promotion failed or was not
    /// confirmed stays at run scope.
    ///
    /// Always terminates: the drain-and-promote phase spends at most
    /// [`CONSOLIDATION_BUDGET`], the retire at most one
    /// [`super::writer::ACK_TIMEOUT_MS`]. Best-effort throughout — a
    /// promotion or retire that cannot be *confirmed* is logged, never
    /// propagated. The only error this returns is a failed read of the
    /// run set, which leaves nothing to report on.
    pub async fn consolidate_run(
        &self,
        run_id: &str,
        repo_id: &str,
    ) -> Result<ConsolidationReport> {
        let deadline = Instant::now() + CONSOLIDATION_BUDGET;
        let mut report = ConsolidationReport::default();

        // Drain writes already queued before reading the run set. The
        // per-turn extractor writes run-scope rows through this same
        // writer right up to the end of the swarm, so triaging without
        // the barrier can miss rows still in flight — and those rows
        // would then be neither promoted nor pruned.
        if tokio::time::timeout(FLUSH_BUDGET, self.writer.flush())
            .await
            .is_err()
        {
            tracing::warn!(
                run_id,
                budget_secs = FLUSH_BUDGET.as_secs(),
                "consolidation: writer still draining; triaging what has landed so far"
            );
        }

        // Run rows live in the workspace store (StoreKind::Workspace
        // routing for WriteScope::Run). Promotions land in the folder
        // DB via the writer, which dispatches by target_store().
        let run_memories = self.stores.workspace().query_by_run(run_id).await?;
        if run_memories.is_empty() {
            tracing::debug!(run_id, "consolidation: no run memories to triage");
            return Ok(report);
        }

        tracing::info!(
            run_id,
            count = run_memories.len(),
            "consolidation: triaging run memories"
        );

        let mut unconfirmed = 0usize;
        // Run rows triage is done with: skipped for low importance, or
        // promoted with a confirmed ack.
        let mut retire: Vec<i64> = Vec::new();
        for mem in &run_memories {
            // Only promote memories with meaningful importance
            if mem.importance < 0.4 {
                retire.push(mem.id);
                continue;
            }

            // Determine target scope: module if we have one, otherwise repo
            let target = if let Some(module_path) = &mem.module_path {
                WriteScope::Module {
                    repo_id: repo_id.to_string(),
                    module_path: module_path.clone(),
                }
            } else {
                WriteScope::Repo {
                    repo_id: repo_id.to_string(),
                }
            };

            let meta = WriteMeta::for_source(super::trust_defaults::MemorySource::LlmConsolidated)
                .with_importance(mem.importance)
                .with_type(mem.memory_type)
                .with_tag(
                    mem.tag
                        .clone()
                        .unwrap_or_else(|| format!("consolidation:run:{run_id}")),
                );
            // Run rows live in the workspace store (`query_by_run` above);
            // the promoted copy keeps their provenance.
            let (source_turn, refs) = self
                .stores
                .workspace()
                .provenance_for(mem.id)
                .await
                .unwrap_or_default();
            let meta = meta.with_provenance(source_turn, refs);

            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining < MIN_ACK_BUDGET {
                // Budget spent. Enqueue without waiting rather than drop
                // the promotion. It is unconfirmed, so the run row stays.
                if self
                    .writer
                    .swarm_consolidate(target, mem.content.clone(), meta)
                    .is_ok()
                {
                    unconfirmed += 1;
                }
                continue;
            }

            let confirmed = match self
                .writer
                .swarm_consolidate_wait_within(target, mem.content.clone(), meta, remaining)
                .await
            {
                Ok(WriteResult::Inserted(_)) => {
                    report.promoted += 1;
                    true
                }
                Ok(WriteResult::Deduplicated(_)) => {
                    report.reinforced += 1;
                    true
                }
                // Already exists at broader scope.
                Ok(WriteResult::AlreadyCovered) | Ok(WriteResult::Skipped) => true,
                // `SwarmConsolidate` is applied inline by the writer and
                // never defers, so this is unreachable in practice; count
                // it as not-yet-promoted rather than silently as success.
                Ok(WriteResult::Queued) => false,
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        memory_id = mem.id,
                        "consolidation: failed to promote run memory; it stays at run scope"
                    );
                    false
                }
            };
            if confirmed {
                retire.push(mem.id);
            }
        }

        if unconfirmed > 0 {
            tracing::warn!(
                run_id,
                unconfirmed,
                budget_secs = CONSOLIDATION_BUDGET.as_secs(),
                "consolidation: budget spent; remaining promotions enqueued unconfirmed"
            );
        }

        // Retire the rows triage is done with. Best-effort: a failure
        // leaves them at run scope until a later `consolidate_run` for
        // the same `run_id`, and must not mask the promotions that landed.
        if !retire.is_empty() {
            match self.writer.retire_run_memories(run_id, retire).await {
                Ok(WriteResult::Inserted(retired)) => {
                    report.pruned = retired as usize;
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!(
                        run_id,
                        error = %e,
                        "consolidation: run-row retire unconfirmed; rows stay at run scope"
                    );
                }
            }
        }

        tracing::info!(
            run_id,
            promoted = report.promoted,
            reinforced = report.reinforced,
            pruned = report.pruned,
            unconfirmed,
            "consolidation: run triage complete"
        );

        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::embedder::Embedder;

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
        ) -> Result<Vec<f32>> {
            let mut vec = vec![0.0f32; 8];
            for (i, byte) in text.bytes().enumerate() {
                vec[i % 8] += byte as f32;
            }
            let norm: f32 = vec.iter().map(|v| v * v).sum::<f32>().sqrt();
            if norm > 0.0 {
                for v in &mut vec {
                    *v /= norm;
                }
            }
            Ok(vec)
        }
    }

    #[tokio::test]
    async fn test_consolidate_run_empty() {
        let store = Arc::new(MemoryStore::in_memory(Arc::new(MockEmbedder)).unwrap());
        let consolidator = Consolidator::new(store);
        let report = consolidator
            .consolidate_run("nonexistent", "repo1")
            .await
            .unwrap();
        assert_eq!(report.promoted, 0);
        assert_eq!(report.pruned, 0);
    }


    /// Embeds slower than the 500ms the ack budget used to allow.
    struct SlowEmbedder;
    #[async_trait::async_trait]
    impl Embedder for SlowEmbedder {
        fn name(&self) -> &str {
            "slow-mock"
        }

        fn dimension(&self) -> usize {
            8
        }

        async fn embed(
            &self,
            text: &str,
            purpose: crate::memory::embedder::EmbeddingPurpose,
        ) -> Result<Vec<f32>> {
            tokio::time::sleep(Duration::from_millis(600)).await;
            MockEmbedder.embed(text, purpose).await
        }
    }

    /// Regression: a `store_scoped` slower than the legacy 500ms ack
    /// budget made every promotion report `writer ack timeout` — and,
    /// because the ack clock starts at *enqueue*, every message queued
    /// behind it as well — while the writer was committing them all
    /// along. The prune then propagated that timeout as a hard error.
    #[tokio::test]
    async fn consolidate_run_confirms_promotions_slower_than_the_legacy_ack_budget() {
        let store = Arc::new(MemoryStore::in_memory(Arc::new(SlowEmbedder)).unwrap());
        let stores = MemoryStores::from_single_store(store.clone());
        let writer = spawn_writer_task(WriterConfig {
            stores: stores.clone(),
            llm: None,
            observer: None,
            manifest_observer: None,
        });

        let run_scope = WriteScope::Run {
            repo_id: "repo1".to_string(),
            run_id: "run1".to_string(),
        };
        let meta = WriteMeta::for_source(crate::memory::trust_defaults::MemorySource::LlmExtracted)
            .with_importance(0.8);
        for text in ["alpha finding about parsers", "omega note on write gates"] {
            store.store_scoped(&run_scope, text, &meta).await.unwrap();
        }

        let consolidator = Consolidator::with_stores_and_writer(stores, writer);
        let report = consolidator.consolidate_run("run1", "repo1").await.unwrap();

        // Promoted vs reinforced depends on the mock's similarity; what
        // matters is that both rows were accounted for rather than lost
        // to a timeout, and that the prune was confirmed.
        assert_eq!(
            report.promoted + report.reinforced,
            2,
            "both run rows should be confirmed (promoted={}, reinforced={})",
            report.promoted,
            report.reinforced
        );
        assert_eq!(
            report.pruned, 2,
            "run rows should be pruned after promotion"
        );
    }

    /// Regression: run triage read History rows through `query_by_run`
    /// and promoted them into Records that kept their `history:` tag.
    #[tokio::test]
    async fn consolidate_run_never_promotes_history_rows() {
        use crate::memory::kind::MemoryKind;
        use crate::memory::trust_defaults::MemorySource;

        let store = Arc::new(MemoryStore::in_memory(Arc::new(MockEmbedder)).unwrap());
        let stores = MemoryStores::from_single_store(store.clone());
        let writer = spawn_writer_task(WriterConfig {
            stores: stores.clone(),
            llm: None,
            observer: None,
            manifest_observer: None,
        });

        let run_scope = WriteScope::Run {
            repo_id: "repo1".to_string(),
            run_id: "run1".to_string(),
        };
        let history_meta = WriteMeta::for_source(MemorySource::RawTranscript)
            .with_kind(MemoryKind::History)
            .with_importance(1.0)
            .with_tag("history:run1:t-1");
        store
            .store_scoped(
                &run_scope,
                "USER: leak probe\nASSISTANT: transcript body",
                &history_meta,
            )
            .await
            .unwrap();
        let normal_meta = WriteMeta::for_source(MemorySource::LlmExtracted).with_importance(0.8);
        store
            .store_scoped(&run_scope, "durable finding about parsers", &normal_meta)
            .await
            .unwrap();

        let consolidator = Consolidator::with_stores_and_writer(stores, writer);
        consolidator.consolidate_run("run1", "repo1").await.unwrap();

        assert!(
            store.history_leak_ids().await.unwrap().is_empty(),
            "run triage must not copy History rows into records"
        );
        assert!(matches!(
            store.find_memory_by_tag("history:run1:t-1").await.unwrap(),
            Some((_, MemoryKind::History, _))
        ));
        assert!(
            matches!(
                store.find_memory_by_tag("consolidation:run:run1").await.unwrap(),
                Some((_, MemoryKind::Record, _))
            ),
            "the normal run row must still be promoted"
        );
    }
}
