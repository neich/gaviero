//! Tier B / B5: sleeptime pass.
//!
//! Bulk hygiene that doesn't fit in the per-turn or per-session
//! latency budgets:
//!
//! 1. **Near-duplicate merge** — within a scope level, find
//!    cosine ≥ 0.92 same-type pairs and merge them. **Source-aware**:
//!    `user_remember` is ground truth and never silently merged
//!    *into*.
//! 2. **KG node-doc refresh** — Tier D1 stub (no-op).
//!
//! Every operation is logged into `sleeptime_audit` so the Tier C2
//! `/forget` audit trail can reverse them by hand. `dry_run = true`
//! short-circuits all writes but still produces audit rows for review.

use std::sync::Arc;

use anyhow::{Context, Result};

use super::store::MemoryStore;
use super::trust_defaults::MemorySource;

/// Settings snapshot for one sleeptime invocation.
#[derive(Debug, Clone)]
pub struct SleeptimeConfig {
    pub enabled: bool,
    pub min_idle_minutes: usize,
    pub weekly_force_run: bool,
    pub near_dup_threshold: f32,
    pub first_run_require_confirm: bool,
    /// When true, all destructive ops are skipped; audit rows are
    /// still produced (with `dry_run = 1`) for review.
    pub dry_run: bool,
    /// C1.4: history rows older than this many days are eligible for
    /// opportunistic zstd compression. Plan default: 90. Set to 0 to
    /// disable the step entirely (storage savings are forfeited).
    pub compress_history_after_days: u32,
    /// C1.4: maximum number of history rows compressed in one
    /// sleeptime pass. Each compression takes one short-lived
    /// transaction with the C1.3 trigger briefly disabled — keeping
    /// the per-pass batch bounded prevents long contention windows.
    pub compress_history_batch: usize,
    /// C2.5: summary rows older than this many days are routed
    /// through `soft_delete_memory(DeletedBy::SleeptimePrune)` so
    /// they ride the shorter 14-day audit retention. Plan default:
    /// 365. Set to 0 to disable the prune step.
    pub prune_summaries_after_days: u32,
}

impl Default for SleeptimeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            min_idle_minutes: 10,
            weekly_force_run: true,
            near_dup_threshold: 0.92,
            first_run_require_confirm: true,
            dry_run: false,
            compress_history_after_days: 90,
            compress_history_batch: 32,
            prune_summaries_after_days: 365,
        }
    }
}

impl SleeptimeConfig {
    /// The `WriterMessage::Sleeptime` payload carrying the settings the
    /// writer-side pass honours (see `writer::parse_sleeptime_payload`).
    pub fn to_payload(&self) -> serde_json::Value {
        serde_json::json!({
            "dry_run": self.dry_run,
            "near_dup_threshold": self.near_dup_threshold,
        })
    }
}

/// Aggregate counts emitted at the end of a sleeptime pass.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SleeptimeReport {
    pub run_id: String,
    pub dry_run: bool,
    pub near_dup_merged: usize,
    pub kg_doc_refreshed: usize,
    /// C1.4: number of history rows zstd-compressed this pass.
    pub history_compressed: usize,
    /// C2.5: number of stale Summary rows routed through the audit
    /// table this pass (`deleted_by = sleeptime_prune`).
    pub summaries_pruned: usize,
    /// Records that were copies of History transcripts, soft-deleted
    /// this pass (dry-run: would be).
    pub history_leaks_removed: usize,
    /// Injection manifests older than [`MANIFEST_RETENTION_DAYS`] deleted
    /// this pass (0 on a dry run).
    pub manifests_pruned: usize,
}

/// Injection manifests (one per chat turn) are kept this long.
pub const MANIFEST_RETENTION_DAYS: u32 = 90;

/// Per-operation observer. Implementations forward to the TUI panel
/// (Tier A4) for live display + persist into `sleeptime_audit` for the
/// audit trail.
pub trait SleeptimeObserver: Send + Sync {
    fn on_operation(&self, op: &SleeptimeOperation);
    fn on_complete(&self, report: &SleeptimeReport);
}

/// Stable description of a single sleeptime operation. Serialised into
/// the audit log; the panel renders one line per operation.
#[derive(Debug, Clone, PartialEq)]
pub enum SleeptimeOperation {
    NearDupMerged {
        keep_id: i64,
        drop_id: i64,
        cosine: f32,
        keep_source: MemorySource,
        drop_source: MemorySource,
    },
    KgDocRefreshed {
        module_path: String,
    },
    /// C1.4: a History row's transcript was moved into `content_blob`
    /// as zstd bytes. `original_len` and `compressed_len` give the
    /// per-row compression ratio for telemetry.
    HistoryCompressed {
        memory_id: i64,
        original_len: usize,
        compressed_len: usize,
    },
}

impl SleeptimeOperation {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::NearDupMerged { .. } => "near_dup_merged",
            Self::KgDocRefreshed { .. } => "kg_doc_refreshed",
            Self::HistoryCompressed { .. } => "history_compressed",
        }
    }

    /// Memory id this op operated on (or `None` for sweep-level ops).
    pub fn memory_id(&self) -> Option<i64> {
        match self {
            Self::HistoryCompressed { memory_id, .. } => Some(*memory_id),
            Self::NearDupMerged { keep_id, .. } => Some(*keep_id),
            Self::KgDocRefreshed { .. } => None,
        }
    }

    /// Optional related id (e.g. the merge loser).
    pub fn related_id(&self) -> Option<i64> {
        match self {
            Self::NearDupMerged { drop_id, .. } => Some(*drop_id),
            _ => None,
        }
    }

    /// Opaque payload JSON for the audit table — the renderer in the
    /// panel consumes this verbatim.
    pub fn payload_json(&self) -> serde_json::Value {
        match self {
            Self::NearDupMerged {
                keep_id,
                drop_id,
                cosine,
                keep_source,
                drop_source,
            } => serde_json::json!({
                "keep_id": keep_id,
                "drop_id": drop_id,
                "cosine": cosine,
                "keep_source": keep_source.as_str(),
                "drop_source": drop_source.as_str(),
            }),
            Self::KgDocRefreshed { module_path } => serde_json::json!({
                "module_path": module_path,
            }),
            Self::HistoryCompressed {
                memory_id,
                original_len,
                compressed_len,
            } => serde_json::json!({
                "memory_id": memory_id,
                "original_len": original_len,
                "compressed_len": compressed_len,
                "ratio": if *original_len > 0 {
                    *compressed_len as f64 / *original_len as f64
                } else {
                    0.0
                },
            }),
        }
    }
}

/// Source-aware pick: when merging, the `user_remember` row always
/// wins over an LLM-authored near-duplicate. Returns `(keep, drop)`.
pub fn pick_merge_winner(
    a_id: i64,
    a_source: MemorySource,
    a_trust: f32,
    b_id: i64,
    b_source: MemorySource,
    b_trust: f32,
) -> (i64, i64) {
    use MemorySource::*;
    let user_authored = |s| matches!(s, UserRemember | UserPanel);
    let a_user = user_authored(a_source);
    let b_user = user_authored(b_source);
    if a_user && !b_user {
        (a_id, b_id)
    } else if b_user && !a_user {
        (b_id, a_id)
    } else if a_trust >= b_trust {
        (a_id, b_id)
    } else {
        (b_id, a_id)
    }
}

/// Single non-LLM sleeptime entry point. Caller passes a pre-built
/// `SleeptimeConfig` resolved from settings.
///
/// The function never panics on failure of an individual sub-step:
/// a near-dup merge failure doesn't block history compression, etc. Failures are
/// logged at `warn` and surfaced via the report's counters staying
/// at zero for the affected step. The manifest prune runs last and its
/// error is returned.
pub async fn run_sleeptime(
    store: &Arc<MemoryStore>,
    cfg: &SleeptimeConfig,
    observer: Option<&dyn SleeptimeObserver>,
) -> Result<SleeptimeReport> {
    let run_id = format!(
        "sleep-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    );
    let mut report = SleeptimeReport {
        run_id: run_id.clone(),
        dry_run: cfg.dry_run,
        ..Default::default()
    };

    // Step 1 — near-dup merge.
    if let Ok(ops) = store
        .sleeptime_near_dup_merge(cfg.near_dup_threshold, cfg.dry_run)
        .await
    {
        for op in &ops {
            audit(store, &run_id, op, cfg.dry_run).await;
            if let Some(o) = observer {
                o.on_operation(op);
            }
        }
        report.near_dup_merged = ops.len();
    }

    // Step 2 — KG node-doc refresh stub (Tier D1).
    // Intentionally no-op until D1 lands.

    // Step 3 — C1.4 history compression. Pick history rows older than
    // `compress_history_after_days` and zstd-encode them. Never deletes
    // rows; only moves the body from `content` to `content_blob`.
    // Skipped entirely on dry-run (the trigger-disable window must
    // not fire on advisory passes).
    if !cfg.dry_run
        && cfg.compress_history_after_days > 0
        && let Ok(ids) = store
            .list_history_rows_to_compress(
                cfg.compress_history_after_days,
                cfg.compress_history_batch,
            )
            .await
    {
        for id in ids {
            let content = match store.read_history_content(id).await {
                Ok(Some(s)) => s,
                _ => continue,
            };
            let original_len = content.len();
            match store.compress_history_row(id).await {
                Ok(true) => {
                    let compressed_len = store
                        .history_compressed_blob_len(id)
                        .await
                        .unwrap_or(None)
                        .unwrap_or(0);
                    let op = SleeptimeOperation::HistoryCompressed {
                        memory_id: id,
                        original_len,
                        compressed_len,
                    };
                    audit(store, &run_id, &op, false).await;
                    if let Some(o) = observer {
                        o.on_operation(&op);
                    }
                    report.history_compressed += 1;
                }
                Ok(false) => { /* already compressed or not history */ }
                Err(e) => {
                    tracing::warn!(
                        target: "memory_history",
                        memory_id = id,
                        error = %e,
                        "history compression failed; row left uncompressed"
                    );
                }
            }
        }
    }

    // Step 4 — C2.5 summary retention prune. Stale Summary rows are
    // soft-deleted with `DeletedBy::SleeptimePrune` so the audit trail
    // carries them on the shorter 14-day retention. Records and
    // History are untouched. Skipped on dry-run; the prune-count is
    // still computed for the report so the user sees what would
    // happen.
    if cfg.prune_summaries_after_days > 0 {
        match store
            .sleeptime_prune_old_summaries(cfg.prune_summaries_after_days, cfg.dry_run)
            .await
        {
            Ok(n) => {
                report.summaries_pruned = n;
            }
            Err(e) => {
                tracing::warn!(
                    target: "memory_sleeptime",
                    error = %e,
                    "summary retention prune failed"
                );
            }
        }
    }

    // Step 5 — remove History copies leaked by pre-fix run triage
    // (`query_by_run` used to return History rows, so `consolidate_run`
    // promoted transcripts into records). No config flag: the rows are
    // unambiguous (`history_leak_ids`) and restorable.
    match store.sleeptime_remove_history_leaks(cfg.dry_run).await {
        Ok(n) => report.history_leaks_removed = n,
        Err(e) => tracing::warn!(
            target: "memory_sleeptime",
            error = %e,
            "history-leak cleanup failed"
        ),
    }

    // Step 6 — injection manifest retention (one row per chat turn,
    // otherwise unbounded). Last, so its error blocks no other step.
    if !cfg.dry_run {
        report.manifests_pruned = store
            .prune_manifests_older_than(MANIFEST_RETENTION_DAYS)
            .await?;
    }

    if let Some(o) = observer {
        o.on_complete(&report);
    }
    Ok(report)
}

async fn audit(store: &Arc<MemoryStore>, run_id: &str, op: &SleeptimeOperation, dry_run: bool) {
    let payload = op.payload_json().to_string();
    if let Err(e) = store
        .log_sleeptime_audit(
            run_id,
            op.kind(),
            op.memory_id(),
            op.related_id(),
            &payload,
            dry_run,
        )
        .await
        .context("logging sleeptime audit")
    {
        tracing::warn!(
            target: "memory_sleeptime",
            run_id = run_id,
            kind = op.kind(),
            error = %e,
            "audit row write failed"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_remember_always_wins_merge() {
        let (keep, drop) = pick_merge_winner(
            1,
            MemorySource::LlmExtracted,
            0.9,
            2,
            MemorySource::UserRemember,
            0.5,
        );
        assert_eq!(keep, 2);
        assert_eq!(drop, 1);
    }

    #[test]
    fn user_panel_also_wins_over_llm() {
        let (keep, drop) = pick_merge_winner(
            1,
            MemorySource::LlmAnnotated,
            0.95,
            2,
            MemorySource::UserPanel,
            0.5,
        );
        assert_eq!(keep, 2);
        assert_eq!(drop, 1);
    }

    #[test]
    fn between_two_llm_sources_higher_trust_wins() {
        let (keep, drop) = pick_merge_winner(
            1,
            MemorySource::LlmExtracted,
            0.7,
            2,
            MemorySource::LlmAnnotated,
            0.6,
        );
        assert_eq!(keep, 1);
        assert_eq!(drop, 2);
    }

    #[test]
    fn op_payload_round_trips_kind() {
        let op = SleeptimeOperation::HistoryCompressed {
            memory_id: 42,
            original_len: 100,
            compressed_len: 40,
        };
        assert_eq!(op.kind(), "history_compressed");
        assert_eq!(op.memory_id(), Some(42));
        assert!(op.related_id().is_none());
        let p = op.payload_json();
        assert_eq!(p["memory_id"], 42);
    }

    /// One manifest 100 days old and one new: a live pass deletes only
    /// the old one; a dry run deletes nothing.
    #[tokio::test]
    async fn sleeptime_prunes_old_manifests() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("memory.db");
        let embedder = Arc::new(crate::memory::embedder::NullEmbedder::new(8));
        let store = Arc::new(MemoryStore::open(&db, embedder).unwrap());
        let payload = serde_json::json!({ "selected_ids": [] });
        let old = store
            .store_injection_manifest("t-old", "s", "chat", &payload)
            .await
            .unwrap();
        store
            .store_injection_manifest("t-new", "s", "chat", &payload)
            .await
            .unwrap();
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute(
                "UPDATE injection_manifests SET created_at = datetime('now', '-100 days')
                 WHERE id = ?1",
                [old],
            )
            .unwrap();

        let mut cfg = SleeptimeConfig {
            dry_run: true,
            ..SleeptimeConfig::default()
        };
        let report = run_sleeptime(&store, &cfg, None).await.unwrap();
        assert_eq!(report.manifests_pruned, 0);
        assert_eq!(store.recent_manifests(10).await.unwrap().len(), 2);

        cfg.dry_run = false;
        let report = run_sleeptime(&store, &cfg, None).await.unwrap();
        assert_eq!(report.manifests_pruned, 1);
        let left: Vec<String> = store
            .recent_manifests(10)
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.turn_id)
            .collect();
        assert_eq!(left, vec!["t-new".to_string()]);
    }

    #[test]
    fn near_dup_merge_op_carries_both_ids() {
        let op = SleeptimeOperation::NearDupMerged {
            keep_id: 5,
            drop_id: 6,
            cosine: 0.95,
            keep_source: MemorySource::UserRemember,
            drop_source: MemorySource::LlmExtracted,
        };
        assert_eq!(op.memory_id(), Some(5));
        assert_eq!(op.related_id(), Some(6));
    }
}
