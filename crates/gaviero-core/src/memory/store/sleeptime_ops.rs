//! Tier B / B5 sleeptime operations on `MemoryStore`.
//!
//! Carved out of `store/mod.rs` (Phase 4.3). Houses the sleeptime
//! near-dup merge, plus the C2.5 summary-prune and the `supersede_memory`
//! soft-delete used by both sleeptime merge logic and the session
//! consolidator. The audit-row helper `log_sleeptime_audit` lives
//! here too — it's the persistence half of every sleeptime op.

use anyhow::{Context, Result};

use super::{MemoryStore, blob_to_embedding, cosine_similarity};
use crate::memory::near_duplicates::Standing;
use crate::memory::scope::MemoryType;
use crate::memory::sleeptime::SleeptimeOperation;
use crate::memory::trust_defaults::MemorySource;

impl MemoryStore {
    /// Insert one row into `sleeptime_audit`. Idempotent at the row
    /// level — repeated runs append; the run_id ties them back.
    pub async fn log_sleeptime_audit(
        &self,
        run_id: &str,
        kind: &str,
        memory_id: Option<i64>,
        related_id: Option<i64>,
        payload: &str,
        dry_run: bool,
    ) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT INTO sleeptime_audit
                 (run_id, kind, memory_id, related_id, payload, dry_run)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![run_id, kind, memory_id, related_id, payload, dry_run as i64],
        )
        .context("inserting sleeptime_audit row")?;
        Ok(())
    }

    /// C2.5: soft-delete every Summary row older than `older_than_days`.
    /// Each match is routed through [`Self::soft_delete_memory`] tagged
    /// `DeletedBy::SleeptimePrune` so it inherits the shorter 14-day
    /// audit retention (per plan §C2). Returns the number of rows
    /// soft-deleted. `dry_run = true` returns the would-be count
    /// without touching anything. Records and History are untouched.
    pub async fn sleeptime_prune_old_summaries(
        &self,
        older_than_days: u32,
        dry_run: bool,
    ) -> Result<usize> {
        let ids: Vec<i64> = {
            let conn = self.conn.lock().await;
            let mut stmt = conn.prepare(
                "SELECT id FROM memories
                  WHERE memory_kind = 'summary'
                    AND created_at < datetime('now', ?1)
                  ORDER BY id ASC",
            )?;
            stmt.query_map(
                rusqlite::params![format!("-{} days", older_than_days)],
                |r| r.get::<_, i64>(0),
            )?
            .filter_map(|r| r.ok())
            .collect()
        };
        if dry_run {
            return Ok(ids.len());
        }
        let mut n = 0;
        for id in ids {
            let reason = format!("sleeptime summary prune (>{older_than_days}d)");
            match self
                .soft_delete_memory(
                    id,
                    super::super::deletions::DeletedBy::SleeptimePrune,
                    Some(&reason),
                    None,
                )
                .await
            {
                Ok(_) => n += 1,
                Err(e) => {
                    tracing::warn!(
                        target: "memory_sleeptime",
                        memory_id = id,
                        error = %e,
                        "summary prune: soft-delete failed"
                    );
                }
            }
        }
        Ok(n)
    }

    /// Record rows that are copies of History transcripts. Run triage used
    /// to promote History rows (`query_by_run` returned them) and kept their
    /// `history:` tag, so an `llm_consolidated` record carrying that tag can
    /// only be such a leak. GLOB, not LIKE: the tag prefix is case-sensitive.
    pub async fn history_leak_ids(&self) -> Result<Vec<i64>> {
        let ids: Vec<i64> = {
            let conn = self.conn.lock().await;
            let mut stmt = conn.prepare(
                "SELECT id FROM memories
                  WHERE memory_kind = 'record'
                    AND source = 'llm_consolidated'
                    AND tag GLOB 'history:*'
                  ORDER BY id ASC",
            )?;
            stmt.query_map([], |r| r.get::<_, i64>(0))?
                .filter_map(|r| r.ok())
                .collect()
        };
        Ok(ids)
    }

    /// Soft-delete every [`Self::history_leak_ids`] row, tagged
    /// `DeletedBy::SleeptimeHistoryLeak` (restorable, sleeptime retention).
    /// `dry_run = true` returns the would-be count without touching anything.
    pub async fn sleeptime_remove_history_leaks(&self, dry_run: bool) -> Result<usize> {
        let ids = self.history_leak_ids().await?;
        if dry_run {
            return Ok(ids.len());
        }
        let mut n = 0;
        for id in ids {
            match self
                .soft_delete_memory(
                    id,
                    super::super::deletions::DeletedBy::SleeptimeHistoryLeak,
                    Some("sleeptime: raw transcript promoted into a record by pre-fix run triage"),
                    None,
                )
                .await
            {
                Ok(_) => n += 1,
                Err(e) => {
                    tracing::warn!(
                        target: "memory_sleeptime",
                        memory_id = id,
                        error = %e,
                        "history-leak cleanup: soft-delete failed"
                    );
                }
            }
        }
        Ok(n)
    }

    /// B5: near-duplicate merge within a scope. Of two records with
    /// cosine ≥ `threshold` and the same memory_type, the one with the
    /// better [`Standing`] stays: user-written, then not demoted, then
    /// newer. Vec rows for the loser are dropped. Returns one
    /// [`SleeptimeOperation::NearDupMerged`] per pair processed.
    pub async fn sleeptime_near_dup_merge(
        &self,
        threshold: f32,
        dry_run: bool,
    ) -> Result<Vec<SleeptimeOperation>> {
        // Pull all rows with their embeddings + source/trust. We hold
        // the lock for the read pass, then drop it before each merge so
        // `soft_delete_memory` can re-acquire.
        struct Row {
            id: i64,
            scope_level: i32,
            // B5 safety: full scope identity (scope_path encodes
            // repo:<id>[:module:<path>] or run:<id>) is required to
            // ensure near-dup merges never cross repo / module / run
            // boundaries. Two memories at scope_level=Repo in different
            // repos must NOT be considered near-duplicates.
            scope_path: String,
            memory_type: MemoryType,
            content_hash: String,
            source: MemorySource,
            trust_score: f32,
            created_at: String,
            embedding: Vec<f32>,
        }

        impl Row {
            fn standing(&self) -> Standing<'_> {
                Standing {
                    id: self.id,
                    created_at: &self.created_at,
                    source: self.source,
                    trust: self.trust_score,
                }
            }
        }

        let rows: Vec<Row> = {
            let conn = self.conn.lock().await;
            let mut stmt = conn
                .prepare(
                    "SELECT id, scope_level, scope_path, memory_type, content_hash,
                            source, trust_score, embedding, created_at
                     FROM memories
                     WHERE superseded_by IS NULL AND embedding IS NOT NULL
                       AND memory_kind = 'record'
                     ORDER BY id",
                )
                .context("preparing near_dup_merge")?;
            let mut out = Vec::new();
            let mut q = stmt.query([]).context("running near_dup_merge")?;
            while let Some(r) = q.next().context("near_dup row")? {
                let id: i64 = r.get(0)?;
                let scope_level: i32 = r.get(1)?;
                let scope_path: Option<String> = r.get(2)?;
                let mt: String = r.get(3)?;
                let ch: Option<String> = r.get(4)?;
                let src: String = r.get(5)?;
                let trust: f32 = r.get(6)?;
                let emb_blob: Vec<u8> = r.get(7)?;
                let embedding = blob_to_embedding(&emb_blob).unwrap_or_default();
                if embedding.is_empty() {
                    continue;
                }
                out.push(Row {
                    id,
                    scope_level,
                    scope_path: scope_path.unwrap_or_default(),
                    memory_type: MemoryType::parse_str(&mt),
                    content_hash: ch.unwrap_or_default(),
                    source: MemorySource::parse_str(&src),
                    trust_score: trust,
                    created_at: r.get(8)?,
                    embedding,
                });
            }
            out
        };

        let mut ops: Vec<SleeptimeOperation> = Vec::new();
        let mut dropped: std::collections::HashSet<i64> = std::collections::HashSet::new();

        for i in 0..rows.len() {
            if dropped.contains(&rows[i].id) {
                continue;
            }
            for j in (i + 1)..rows.len() {
                if dropped.contains(&rows[j].id) {
                    continue;
                }
                // Group strictly by scope identity: same scope_level is
                // necessary but not sufficient (Repo-level rows in two
                // different repos share scope_level but not scope_path).
                // Empty scope_path falls through this check — pre-A4
                // legacy rows lacking scope metadata never merge across
                // each other, which is conservative on purpose.
                if rows[i].scope_level != rows[j].scope_level
                    || rows[i].scope_path != rows[j].scope_path
                    || rows[i].scope_path.is_empty()
                    || rows[i].memory_type != rows[j].memory_type
                {
                    continue;
                }
                if !rows[i].content_hash.is_empty() && rows[i].content_hash == rows[j].content_hash
                {
                    // Exact-content dups already handled by write-time
                    // dedup; skip here so the merge counter stays
                    // honest about *near*-dups.
                    continue;
                }
                let cos = cosine_similarity(&rows[i].embedding, &rows[j].embedding);
                if cos < threshold {
                    continue;
                }
                let (keep, drop) = if rows[i].standing().cmp_to(&rows[j].standing()).is_gt() {
                    (&rows[i], &rows[j])
                } else {
                    (&rows[j], &rows[i])
                };
                let (keep_id, drop_id) = (keep.id, drop.id);
                let (keep_source, drop_source) = (keep.source, drop.source);
                ops.push(SleeptimeOperation::NearDupMerged {
                    keep_id,
                    drop_id,
                    cosine: cos,
                    keep_source,
                    drop_source,
                });
                dropped.insert(drop_id);
                if !dry_run {
                    // C2.5: route the loser through the audit table so
                    // the operation is restorable within the retention
                    // window. `merged_into = keep_id` rides inside
                    // `original_row_json` so a future restore can carry
                    // the merge edge through dedup. Best-effort —
                    // failures are logged but don't abort the sweep.
                    let reason =
                        format!("sleeptime near-dup merge into keep_id={keep_id} cosine={cos:.3}");
                    if let Err(e) = self
                        .soft_delete_memory(
                            drop_id,
                            super::super::deletions::DeletedBy::SleeptimeMerge,
                            Some(&reason),
                            Some(keep_id),
                        )
                        .await
                    {
                        tracing::warn!(
                            target: "memory_sleeptime",
                            drop_id = drop_id,
                            error = %e,
                            "near_dup merge: soft-delete loser failed"
                        );
                    }
                }
                if drop_id == rows[i].id {
                    break;
                }
            }
        }
        Ok(ops)
    }

    /// B5 SUPERSEDE: mark `old_id` as superseded by `new_id`. Soft
    /// delete — the row stays for audit / retrieval-by-id but is
    /// excluded from search via the `superseded_by IS NULL` predicate
    /// the sleeptime loops use.
    pub async fn supersede_memory(&self, old_id: i64, new_id: i64) -> Result<usize> {
        let conn = self.conn.lock().await;
        let n = conn
            .execute(
                "UPDATE memories SET superseded_by = ?1, updated_at = datetime('now')
                 WHERE id = ?2",
                rusqlite::params![new_id, old_id],
            )
            .context("marking superseded")?;
        Ok(n)
    }
}
