//! Tier B / B3 scoped retrieval surface on `MemoryStore`.
//!
//! Carved out of `store/mod.rs` (Phase 4.7b). Houses the merged
//! multi-scope retrieval pipeline:
//!
//! - the public entry points `search_scoped`, `multi_scope_retrieve`,
//!   `retrieve_at_level` (registry-driven per-store path), and
//!   `search_at_level`,
//! - the per-scope vector plumbing: `vec_search_at_level` (scope
//!   conditions in its SQL) and `load_scoped_memory`,
//! - the no-search level lister `list_at_level`.
//!

use std::collections::HashMap;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension};

use super::{MemoryStore, days_since_iso, embedding_to_blob};
use crate::memory::kind::MemoryKind;
use crate::memory::scope::{MemoryScope, MemoryType, ScopeFilter, Trust};
use crate::memory::scoring::{self, ScoredMemory, SearchConfig};
use crate::memory::trust_defaults::MemorySource;

impl MemoryStore {
    /// B3-aware scope-aware search across all admissible scope levels.
    ///
    /// B3: this is the merged-multi-scope path. All scope levels
    /// participate in a single ranking pool — the cascade with the
    /// 0.70 early-exit is gone. Scope bias survives as the soft
    /// `scope_weight` multiplier already applied inside scoring.
    pub async fn search_scoped(&self, config: &SearchConfig) -> Result<Vec<ScoredMemory>> {
        self.multi_scope_retrieve(config).await
    }

    /// B3: merged multi-scope retrieval.
    ///
    /// 1. Embed the query **once** (before the SQLite lock).
    /// 2. Acquire the SQLite mutex once and walk every admissible scope
    ///    level under that single lock. The per-scope vector KNN
    ///    reads run sequentially — sqlite-vec ships only a
    ///    single connection in this store, so genuine I/O parallelism
    ///    would need a connection pool (a Tier C refactor). The win
    ///    over the pre-B3 cascade is the cascade's serial early-exit,
    ///    not extra cores.
    /// 3. Merge candidates from all scopes into one pool, dedupe by
    ///    content hash (narrower scope wins on ties so module-specific
    ///    memories don't get masked by a workspace duplicate).
    /// 4. Score each via the existing composite formula; the scope
    ///    multiplier applied inside the scorer carries the (now soft)
    ///    scope bias.
    /// 5. Sort by composite score, truncate to `config.max_results`
    ///    (this is the `memory.retrieval.maxMergedPool` cap when called
    ///    from the central `retrieve_ranked` engine). Reranker
    ///    integration happens above this layer in
    ///    `retrieve_for_chat_with_reranker`.
    pub async fn multi_scope_retrieve(&self, config: &SearchConfig) -> Result<Vec<ScoredMemory>> {
        let query_embedding = self
            .embedder
            .embed_query(&config.query)
            .await
            .context("computing query embedding for multi-scope retrieve")?;
        let query_blob = embedding_to_blob(&query_embedding);

        let conn = self.conn.lock().await;

        let mut accumulated: Vec<ScoredMemory> = Vec::new();
        let mut by_hash: HashMap<String, usize> = HashMap::new();

        for level in config.scope.levels() {
            let scope_level_int = level.level_int();
            if let Some(want) = config.level_restriction
                && scope_level_int != want
            {
                continue;
            }
            let candidate_ids = self.vec_search_at_level(
                &conn,
                &query_blob,
                scope_level_int,
                &level,
                config.per_level_limit,
            )?;

            for (memory_id, raw_sim) in &candidate_ids {
                if *raw_sim < config.similarity_threshold {
                    continue;
                }
                let Some(mem) =
                    self.load_scoped_memory(&conn, *memory_id, *raw_sim, &level)?
                else {
                    continue;
                };

                // Cross-scope dedup: when the same content_hash appears
                // at multiple scopes, keep the one with the higher
                // final_score (which, due to scope_multiplier, will
                // typically be the narrower scope at equal similarity).
                match by_hash.get(&mem.content_hash) {
                    Some(&idx) if accumulated[idx].final_score >= mem.final_score => {}
                    Some(&idx) => {
                        accumulated[idx] = mem;
                    }
                    None => {
                        by_hash.insert(mem.content_hash.clone(), accumulated.len());
                        accumulated.push(mem);
                    }
                }
            }
            // No early-exit (B3): every scope's candidates flow into
            // the merged pool unconditionally.
        }

        accumulated.sort_by(|a, b| {
            b.final_score
                .partial_cmp(&a.final_score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        accumulated.truncate(config.max_results);
        Ok(accumulated)
    }

    /// Per-store, per-level retrieval. Returns scored memories for
    /// ONE scope level on this store. No cross-scope dedup and no
    /// truncation — those happen at the merge layer in
    /// `super::stores::MemoryStores::multi_scope_retrieve`.
    ///
    /// Acquires this store's connection lock briefly. Callers from
    /// the registry pass the precomputed query embedding so it isn't
    /// recomputed per-store.
    pub async fn retrieve_at_level(
        &self,
        query_blob: &[u8],
        level: &ScopeFilter,
        config: &SearchConfig,
    ) -> Result<Vec<ScoredMemory>> {
        let conn = self.conn.lock().await;
        let scope_level_int = level.level_int();
        let candidate_ids = self.vec_search_at_level(
            &conn,
            query_blob,
            scope_level_int,
            level,
            config.per_level_limit,
        )?;
        let mut out = Vec::with_capacity(candidate_ids.len());
        for (memory_id, raw_sim) in &candidate_ids {
            if *raw_sim < config.similarity_threshold {
                continue;
            }
            if let Some(mem) = self.load_scoped_memory(&conn, *memory_id, *raw_sim, level)? {
                out.push(mem);
            }
        }
        Ok(out)
    }

    /// Query memories at a specific scope level (for consolidation diagnostics).
    pub async fn search_at_level(
        &self,
        level: &ScopeFilter,
        query: &str,
        limit: usize,
    ) -> Result<Vec<ScoredMemory>> {
        if query.is_empty() {
            // Return all memories at this level
            let conn = self.conn.lock().await;
            return self.list_at_level(&conn, level, limit);
        }

        // Merged search over a single-level scope
        let scope = MemoryScope {
            global_db: std::path::PathBuf::new(),
            workspace_db: std::path::PathBuf::new(),
            repo_db: None,
            workspace_id: String::new(),
            repo_id: level.repo_id().map(String::from),
            module_path: level.module_path().map(String::from),
            run_id: level.run_id().map(String::from),
        };

        let config = SearchConfig {
            query: query.to_string(),
            max_results: limit,
            per_level_limit: limit,
            similarity_threshold: 0.0,
            scope,
            level_restriction: None,
        };

        self.search_scoped(&config).await
    }

    // ── Internal helpers for scoped search ─────────────────────────

    /// Vector KNN search filtered to a scope level.
    ///
    /// C5/B4: also filters by `m.model_id = active_embedder.name()`
    /// so memories embedded by a previous model don't pollute results
    /// after an embedder swap. Without this, a 768-dim row joined to a
    /// 1024-dim query vector would either be rejected by sqlite-vec or
    /// return a meaningless distance.
    ///
    /// The scope's own columns (repo_id, module_path, run_id) and "not
    /// superseded" are conditions on the joined `memories` row. `CROSS JOIN` keeps the
    /// vector table as the outer loop, so the KNN picks the nearest `k`
    /// at the level first and the conditions then filter them — the
    /// same rows the former per-id post-filter kept. Row errors are
    /// returned, never skipped.
    pub(super) fn vec_search_at_level(
        &self,
        conn: &Connection,
        query_blob: &[u8],
        scope_level: i32,
        level: &ScopeFilter,
        limit: usize,
    ) -> Result<Vec<(i64, f32)>> {
        // Over-fetch to leave room for the scope conditions.
        let fetch_k = (limit * 3) as i64;
        let active_model_id = self.embedder.name();

        let mut params: Vec<&dyn rusqlite::types::ToSql> =
            vec![&query_blob, &fetch_k, &scope_level, &active_model_id];
        let scope_sql = match level {
            ScopeFilter::Global | ScopeFilter::Workspace => "",
            ScopeFilter::Repo { repo_id } => {
                params.push(repo_id);
                " AND m.repo_id = ?5"
            }
            ScopeFilter::Module {
                repo_id,
                module_path,
            } => {
                params.extend([repo_id as &dyn rusqlite::types::ToSql, module_path]);
                " AND m.repo_id = ?5 AND m.module_path = ?6"
            }
            ScopeFilter::Run { repo_id, run_id } => {
                params.extend([repo_id as &dyn rusqlite::types::ToSql, run_id]);
                " AND m.repo_id = ?5 AND m.run_id = ?6"
            }
        };
        let sql = format!(
            "SELECT v.memory_id, v.distance
             FROM vec_memories_scoped v
             CROSS JOIN memories m ON m.id = v.memory_id
             WHERE v.embedding MATCH ?1 AND k = ?2 AND v.scope_level = ?3
               AND m.model_id = ?4 AND m.superseded_by IS NULL{scope_sql}"
        );
        let mut stmt = conn.prepare(&sql).context("preparing scoped KNN")?;
        let rows = stmt.query_map(params.as_slice(), |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, f32>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows.take(limit) {
            let (id, distance) = row.context("reading scoped KNN row")?;
            // Convert L2 distance to cosine similarity
            out.push((id, (1.0 - distance * distance / 2.0).max(0.0)));
        }
        Ok(out)
    }

    /// Embeddings of `ids` made by the active embedder, by id. Ids without
    /// one are left out.
    pub async fn embeddings_of(&self, ids: &[i64]) -> Result<Vec<(i64, Vec<f32>)>> {
        let conn = self.conn.lock().await;
        let mut stmt = conn.prepare(
            "SELECT embedding FROM memories
              WHERE id = ?1 AND model_id = ?2 AND embedding IS NOT NULL",
        )?;
        let mut out = Vec::with_capacity(ids.len());
        for &id in ids {
            let blob: Option<Vec<u8>> = stmt
                .query_row(rusqlite::params![id, self.embedder.name()], |r| r.get(0))
                .optional()
                .context("reading a memory's embedding")?;
            if let Some(e) = blob.as_deref().and_then(super::blob_to_embedding) {
                out.push((id, e));
            }
        }
        Ok(out)
    }

    /// Load a full ScoredMemory from the database.
    fn load_scoped_memory(
        &self,
        conn: &Connection,
        memory_id: i64,
        raw_similarity: f32,
        level: &ScopeFilter,
    ) -> Result<Option<ScoredMemory>> {
        // B4: snapshot the scoring config once per row (cheap RwLock read).
        let scoring_cfg = self.scoring_cfg();
        // B5: exclude superseded rows from retrieval. SUPERSEDE soft-
        // deletes by setting `superseded_by`; the row stays in storage
        // for audit (and for retrieval-by-id paths), but it must not
        // surface through scoped search. The vector search leaves them
        // out already; this covers the other callers.
        let result = conn
            .prepare(
                "SELECT id, content, content_hash, scope_level, scope_path,
                    repo_id, module_path, memory_type, trust, importance,
                    access_count, created_at, updated_at, last_accessed_at,
                    tag, namespace, key, source, trust_score, memory_kind
             FROM memories WHERE id = ?1 AND superseded_by IS NULL",
            )?
            .query_row(rusqlite::params![memory_id], |row| {
                let accessed_at: Option<String> = row.get(13)?;
                let updated_at: String = row.get(12)?;
                let trust_str: String = row.get(8)?;
                let type_str: String = row.get(7)?;
                let importance: f32 = row.get(9)?;
                let access_count: i32 = row.get(10)?;
                let source_str: String = row.get(17)?;
                let trust_score: f32 = row.get(18)?;

                let trust = Trust::parse_str(&trust_str);
                let source = MemorySource::parse_str(&source_str);
                let memory_type = MemoryType::parse_str(&type_str);
                let days = days_since_iso(&updated_at);

                // A3: score from the fine-grained per-row trust_score, not
                // the legacy 3-level enum. Keeps the legacy column in the
                // SELECT for backward compat / audit but stops reading it
                // into the formula.
                //
                // B4: pass `memory_type` plus the configured floor +
                // exempt-type list so reference memories (decision /
                // convention / invariant / preference / gotcha) keep
                // recency = 1.0 and other types floor at the configured
                // value (default 0.35) instead of decaying to zero.
                let final_score = scoring::score_with_trust_score(
                    raw_similarity,
                    importance,
                    days,
                    trust_score,
                    level,
                    memory_type,
                    scoring_cfg.recency_floor,
                    &scoring_cfg.decay_exempt_types,
                );

                Ok(ScoredMemory {
                    id: row.get(0)?,
                    content: row.get(1)?,
                    content_hash: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    scope_level: row.get(3)?,
                    scope_path: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                    repo_id: row.get(5)?,
                    module_path: row.get(6)?,
                    memory_type,
                    trust,
                    importance,
                    access_count,
                    created_at: row.get(11)?,
                    updated_at,
                    accessed_at,
                    tag: row.get(14)?,
                    namespace: row.get(15)?,
                    key: row.get(16)?,
                    source,
                    trust_score,
                    kind: kind_column(row, 19)?,
                    raw_similarity,
                    final_score,
                    rerank_score: None,
                })
            });

        match result {
            Ok(m) => Ok(Some(m)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// List all memories at a level without embedding search.
    pub(super) fn list_at_level(
        &self,
        conn: &Connection,
        level: &ScopeFilter,
        limit: usize,
    ) -> Result<Vec<ScoredMemory>> {
        let (sql, params_vec): (&str, Vec<Box<dyn rusqlite::types::ToSql>>) = match level {
            ScopeFilter::Global => (
                "SELECT id, content, content_hash, scope_level, scope_path,
                        repo_id, module_path, memory_type, trust, importance,
                        access_count, created_at, updated_at, last_accessed_at,
                        tag, namespace, key, source, trust_score, memory_kind
                 FROM memories WHERE scope_level = 0 LIMIT ?1",
                vec![Box::new(limit as i64)],
            ),
            ScopeFilter::Workspace => (
                "SELECT id, content, content_hash, scope_level, scope_path,
                        repo_id, module_path, memory_type, trust, importance,
                        access_count, created_at, updated_at, last_accessed_at,
                        tag, namespace, key, source, trust_score, memory_kind
                 FROM memories WHERE scope_level = 1 LIMIT ?1",
                vec![Box::new(limit as i64)],
            ),
            ScopeFilter::Repo { repo_id } => (
                "SELECT id, content, content_hash, scope_level, scope_path,
                        repo_id, module_path, memory_type, trust, importance,
                        access_count, created_at, updated_at, last_accessed_at,
                        tag, namespace, key, source, trust_score, memory_kind
                 FROM memories WHERE scope_level = 2 AND repo_id = ?1 LIMIT ?2",
                vec![Box::new(repo_id.clone()), Box::new(limit as i64)],
            ),
            ScopeFilter::Module {
                repo_id,
                module_path,
            } => (
                "SELECT id, content, content_hash, scope_level, scope_path,
                        repo_id, module_path, memory_type, trust, importance,
                        access_count, created_at, updated_at, last_accessed_at,
                        tag, namespace, key, source, trust_score, memory_kind
                 FROM memories WHERE scope_level = 3 AND repo_id = ?1 AND module_path = ?2 LIMIT ?3",
                vec![
                    Box::new(repo_id.clone()),
                    Box::new(module_path.clone()),
                    Box::new(limit as i64),
                ],
            ),
            ScopeFilter::Run { repo_id, run_id } => (
                "SELECT id, content, content_hash, scope_level, scope_path,
                        repo_id, module_path, memory_type, trust, importance,
                        access_count, created_at, updated_at, last_accessed_at,
                        tag, namespace, key, source, trust_score, memory_kind
                 FROM memories WHERE scope_level = 4 AND repo_id = ?1 AND run_id = ?2 LIMIT ?3",
                vec![
                    Box::new(repo_id.clone()),
                    Box::new(run_id.clone()),
                    Box::new(limit as i64),
                ],
            ),
        };

        let params_refs: Vec<&dyn rusqlite::types::ToSql> =
            params_vec.iter().map(|p| p.as_ref()).collect();

        let mut stmt = conn.prepare(sql)?;
        let results = stmt
            .query_map(params_refs.as_slice(), |row| {
                let trust_str: String = row.get(8)?;
                let type_str: String = row.get(7)?;
                let source_str: String = row.get(17)?;
                let trust_score: f32 = row.get(18)?;
                Ok(ScoredMemory {
                    id: row.get(0)?,
                    content: row.get(1)?,
                    content_hash: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    scope_level: row.get(3)?,
                    scope_path: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                    repo_id: row.get(5)?,
                    module_path: row.get(6)?,
                    memory_type: MemoryType::parse_str(&type_str),
                    trust: Trust::parse_str(&trust_str),
                    importance: row.get(9)?,
                    access_count: row.get(10)?,
                    created_at: row.get(11)?,
                    updated_at: row.get(12)?,
                    accessed_at: row.get(13)?,
                    tag: row.get(14)?,
                    namespace: row.get(15)?,
                    key: row.get(16)?,
                    source: MemorySource::parse_str(&source_str),
                    trust_score,
                    kind: kind_column(row, 19)?,
                    raw_similarity: 0.0,
                    final_score: 0.0,
                    rerank_score: None,
                })
            })?
            .collect::<rusqlite::Result<Vec<ScoredMemory>>>()
            .context("listing memories at a level")?;

        Ok(results)
    }
}

/// A row's `memory_kind` column (row id in column 0). An unknown value
/// is an error naming the row — never read as `Record`.
fn kind_column(row: &rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<MemoryKind> {
    let id: i64 = row.get(0)?;
    row.get::<_, String>(idx)?.parse().map_err(|e: String| {
        rusqlite::Error::FromSqlConversionFailure(
            idx,
            rusqlite::types::Type::Text,
            format!("memory {id}: {e}").into(),
        )
    })
}
