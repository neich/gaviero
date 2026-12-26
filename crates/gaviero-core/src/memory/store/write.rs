//! Write-side surface on `MemoryStore`.
//!
//! Carved out of `store/mod.rs` (Phase 4.8). Houses every method
//! that mutates the memories table or its derived vec / fts indexes:
//!
//! - **Legacy namespace CRUD**: `store`, `store_with_privacy`,
//!   `store_with_options`, `get`, `list_keys`, `delete`,
//!   `clear_namespace`, `reindex`. These predate the scoped pipeline
//!   and are kept for the swarm context bundle and a handful of
//!   pre-A2 callers.
//! - **B1 re-embed migration**: `reembed_fetch_rows`,
//!   `reembed_apply_batch`.
//! - **`_gaviero_meta` accessors**: `set_meta_value`,
//!   `get_meta_value` (used by the embedder-stamp path, the C1
//!   backup path, and the Phase 2 sleeptime scheduler).
//! - **Source-staleness helpers**: `check_staleness`, `mark_stale`.
//! - **Scoped write**: `has_content_hash`, `store_scoped` — the
//!   modern hot path: exact duplicates are reinforced, near-duplicates
//!   replaced by the newer text.
//!
//! Private helpers (`reinforce_memory`, `broader_scope_paths`,
//!   `near_duplicates`, `lexical_overlap`) live here too;
//!   `store_scoped` is their only caller.
//!
//! Unrelated reads (`recent_memories*`, `get_memory_kind`,
//! `get_content`, `find_memory_by_tag`) live in
//! `store/panel_ops.rs`. Search reads live in `store/search.rs`
//! and `store/search_legacy.rs`.

use std::collections::HashSet;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension};

use super::{
    MemoryEntry, MemoryStore, SEMANTIC_DEDUP_THRESHOLD, StoreOptions, blob_to_embedding,
    cosine_similarity, embedding_to_blob, file_hash,
};
use crate::memory::schema;
use crate::memory::scope::{StoreResult, WriteMeta, WriteScope};
use crate::memory::trust_defaults::{MemorySource, is_user_written};

impl MemoryStore {
    // ── Legacy namespace writes ────────────────────────────────────

    /// Store a memory entry. Upserts on (namespace, key).
    ///
    /// Embedding is computed BEFORE acquiring the database lock.
    ///
    /// **New callers should enqueue a `WriterMessage` via `WriterHandle`** so
    /// writes serialize with every other memory write on the workspace. This
    /// method remains public for the writer task's internal use and for
    /// in-crate legacy call sites (e.g. `swarm::pipeline`); direct use from
    /// `gaviero-tui` / `gaviero-cli` should be avoided.
    pub async fn store(
        &self,
        namespace: &str,
        key: &str,
        content: &str,
        metadata: Option<&str>,
    ) -> Result<i64> {
        let opts = StoreOptions {
            metadata: metadata.map(|s| s.to_string()),
            ..Default::default()
        };
        self.store_with_options(namespace, key, content, &opts)
            .await
    }

    /// Store a memory entry with explicit privacy level.
    ///
    /// Prefer `store_with_options()` for new code.
    pub async fn store_with_privacy(
        &self,
        namespace: &str,
        key: &str,
        content: &str,
        privacy: &str,
        metadata: Option<&str>,
    ) -> Result<i64> {
        let opts = StoreOptions {
            privacy: privacy.to_string(),
            metadata: metadata.map(|s| s.to_string()),
            ..Default::default()
        };
        self.store_with_options(namespace, key, content, &opts)
            .await
    }

    /// Store a memory entry with full options control.
    ///
    /// Embedding is computed BEFORE acquiring the database lock.
    /// Writes to both `memories` table and `vec_memories` virtual table.
    pub async fn store_with_options(
        &self,
        namespace: &str,
        key: &str,
        content: &str,
        opts: &StoreOptions,
    ) -> Result<i64> {
        // Compute embedding outside the lock (CPU-heavy)
        let embedding = self
            .embedder
            .embed_document(content)
            .await
            .context("computing embedding")?;
        let embedding_blob = embedding_to_blob(&embedding);
        let model_id = self.embedder.name().to_string();

        let ns = namespace.to_string();
        let k = key.to_string();
        let c = content.to_string();
        let opts = opts.clone();

        // Brief lock for database write
        let conn = self.conn.lock().await;

        // Upsert into memories table
        conn.execute(
            "INSERT INTO memories (namespace, key, content, embedding, model_id, metadata,
                                   privacy, importance, source_file, source_hash)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(namespace, key) DO UPDATE SET
                content = excluded.content,
                embedding = excluded.embedding,
                model_id = excluded.model_id,
                metadata = excluded.metadata,
                privacy = excluded.privacy,
                importance = excluded.importance,
                source_file = excluded.source_file,
                source_hash = excluded.source_hash,
                updated_at = datetime('now')",
            rusqlite::params![
                ns,
                k,
                c,
                embedding_blob,
                model_id,
                opts.metadata,
                opts.privacy,
                opts.importance,
                opts.source_file,
                opts.source_hash
            ],
        )
        .context("inserting memory")?;

        // Get the row id (works for both insert and update)
        let id: i64 = conn
            .query_row(
                "SELECT id FROM memories WHERE namespace = ?1 AND key = ?2",
                rusqlite::params![ns, k],
                |row| row.get(0),
            )
            .context("getting memory id after upsert")?;

        // Upsert into vec_memories for KNN search.
        // vec0 tables don't support INSERT OR REPLACE, so delete first then insert.
        let _ = conn.execute(
            "DELETE FROM vec_memories WHERE memory_id = ?1",
            rusqlite::params![id],
        );
        conn.execute(
            "INSERT INTO vec_memories(memory_id, embedding) VALUES (?1, ?2)",
            rusqlite::params![id, embedding_blob],
        )
        .context("inserting into vec_memories")?;

        Ok(id)
    }

    // ── Point operations ───────────────────────────────────────────

    /// Get a specific memory by namespace and key.
    pub async fn get(&self, namespace: &str, key: &str) -> Result<Option<MemoryEntry>> {
        let conn = self.conn.lock().await;
        let mut stmt = conn.prepare(
            "SELECT id, namespace, key, content, metadata, created_at, updated_at,
                    importance, access_count, last_accessed_at
             FROM memories WHERE namespace = ?1 AND key = ?2",
        )?;

        let entry = stmt.query_row(rusqlite::params![namespace, key], |row| {
            Ok(MemoryEntry {
                id: row.get(0)?,
                namespace: row.get(1)?,
                key: row.get(2)?,
                content: row.get(3)?,
                metadata: row.get(4)?,
                created_at: row.get(5)?,
                updated_at: row.get(6)?,
                importance: row.get(7)?,
                access_count: row.get(8)?,
                last_accessed_at: row.get(9)?,
            })
        });

        match entry {
            Ok(e) => Ok(Some(e)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// List all keys in a namespace.
    pub async fn list_keys(&self, namespace: &str) -> Result<Vec<String>> {
        let conn = self.conn.lock().await;
        let mut stmt =
            conn.prepare("SELECT key FROM memories WHERE namespace = ?1 ORDER BY key")?;
        let keys: Vec<String> = stmt
            .query_map(rusqlite::params![namespace], |row| row.get(0))?
            .filter_map(|r| r.ok())
            .collect();
        Ok(keys)
    }

    /// Delete a specific memory by namespace and key.
    pub async fn delete(&self, namespace: &str, key: &str) -> Result<bool> {
        let conn = self.conn.lock().await;

        // Get id for vec_memories cleanup
        let id: Option<i64> = conn
            .prepare("SELECT id FROM memories WHERE namespace = ?1 AND key = ?2")?
            .query_row(rusqlite::params![namespace, key], |row| row.get(0))
            .ok();

        let rows = conn.execute(
            "DELETE FROM memories WHERE namespace = ?1 AND key = ?2",
            rusqlite::params![namespace, key],
        )?;

        // Clean up vec_memories
        if let Some(id) = id {
            let _ = conn.execute(
                "DELETE FROM vec_memories WHERE memory_id = ?1",
                rusqlite::params![id],
            );
        }

        Ok(rows > 0)
    }

    /// Clear all memories in a namespace.
    pub async fn clear_namespace(&self, namespace: &str) -> Result<usize> {
        let conn = self.conn.lock().await;

        // Collect ids for vec_memories cleanup
        let ids: Vec<i64> = conn
            .prepare("SELECT id FROM memories WHERE namespace = ?1")?
            .query_map(rusqlite::params![namespace], |row| row.get(0))?
            .filter_map(|r| r.ok())
            .collect();

        let rows = conn.execute(
            "DELETE FROM memories WHERE namespace = ?1",
            rusqlite::params![namespace],
        )?;

        // Clean up vec_memories
        for id in &ids {
            let _ = conn.execute(
                "DELETE FROM vec_memories WHERE memory_id = ?1",
                rusqlite::params![id],
            );
        }

        Ok(rows)
    }

    // ── Maintenance operations ─────────────────────────────────────

    /// Reindex all memories with the current embedder.
    /// Useful when switching embedding models.
    pub async fn reindex(&self, namespace: &str) -> Result<usize> {
        // Read all entries outside the lock
        let entries = {
            let conn = self.conn.lock().await;
            let mut stmt = conn.prepare("SELECT id, content FROM memories WHERE namespace = ?1")?;
            let entries: Vec<(i64, String)> = stmt
                .query_map(rusqlite::params![namespace], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?
                .filter_map(|r| r.ok())
                .collect();
            entries
        };

        // Compute embeddings outside the lock (CPU-heavy)
        let model_id = self.embedder.name().to_string();
        let mut updates = Vec::with_capacity(entries.len());
        for (id, content) in &entries {
            let embedding = self.embedder.embed_document(content).await?;
            updates.push((*id, embedding_to_blob(&embedding)));
        }

        // Write back with a brief lock
        let conn = self.conn.lock().await;
        for (id, blob) in &updates {
            // Update memories table
            conn.execute(
                "UPDATE memories SET embedding = ?1, model_id = ?2, updated_at = datetime('now')
                 WHERE id = ?3",
                rusqlite::params![blob, model_id, id],
            )?;
            // Update vec_memories
            conn.execute(
                "INSERT OR REPLACE INTO vec_memories(memory_id, embedding) VALUES (?1, ?2)",
                rusqlite::params![id, blob],
            )?;
        }

        Ok(updates.len())
    }

    // ── B1d: Re-embed migration plumbing ───────────────────────────

    /// Read every memory row's `(id, content, current model_id)` for
    /// the re-embed migration. Held briefly under the lock; the caller
    /// embeds outside the lock and writes via [`Self::reembed_apply_batch`].
    pub async fn reembed_fetch_rows(&self) -> Result<Vec<(i64, String, Option<String>)>> {
        let conn = self.conn.lock().await;
        let mut stmt = conn.prepare("SELECT id, content, model_id FROM memories ORDER BY id")?;
        let rows: Vec<(i64, String, Option<String>)> = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })?
            .filter_map(|r| r.ok())
            .collect();
        Ok(rows)
    }

    /// Commit a batch of re-embedded rows: updates `memories.embedding`
    /// and `memories.model_id`, and replaces both vec virtual-table rows.
    /// Brief lock held only for the batch's writes.
    pub async fn reembed_apply_batch(
        &self,
        updates: &[(i64, Vec<u8>)],
        new_model_id: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().await;
        let tx = conn.unchecked_transaction()?;
        for (id, blob) in updates {
            tx.execute(
                "UPDATE memories SET embedding = ?1, model_id = ?2,
                        updated_at = datetime('now') WHERE id = ?3",
                rusqlite::params![blob, new_model_id, id],
            )?;
            // sqlite-vec: replace by delete-then-insert (vec0 has no UPSERT).
            tx.execute(
                "DELETE FROM vec_memories_scoped WHERE memory_id = ?1",
                rusqlite::params![id],
            )?;
            // Pull scope_level back from memories so the vec partition
            // matches; cheap because rows we just touched are hot.
            let scope_level: i32 = tx
                .query_row(
                    "SELECT scope_level FROM memories WHERE id = ?1",
                    rusqlite::params![id],
                    |r| r.get(0),
                )
                .unwrap_or(1);
            tx.execute(
                "INSERT INTO vec_memories_scoped(memory_id, embedding, scope_level)
                 VALUES (?1, ?2, ?3)",
                rusqlite::params![id, blob, scope_level],
            )?;
            // Legacy (unscoped) table — kept in sync best-effort.
            let _ = tx.execute(
                "DELETE FROM vec_memories WHERE memory_id = ?1",
                rusqlite::params![id],
            );
            let _ = tx.execute(
                "INSERT INTO vec_memories(memory_id, embedding) VALUES (?1, ?2)",
                rusqlite::params![id, blob],
            );
        }
        tx.commit()?;
        Ok(())
    }

    // ── _gaviero_meta accessors ────────────────────────────────────

    /// Set a key in `_gaviero_meta`. Used by the re-embed migration to
    /// stamp `embedder_model` only after the final batch commits.
    pub async fn set_meta_value(&self, key: &str, value: &str) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT INTO _gaviero_meta(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            rusqlite::params![key, value],
        )?;
        Ok(())
    }

    /// Read a key from `_gaviero_meta`. Returns `None` when absent.
    pub async fn get_meta_value(&self, key: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().await;
        let v: Option<String> = conn
            .prepare("SELECT value FROM _gaviero_meta WHERE key = ?1")?
            .query_row(rusqlite::params![key], |row| row.get(0))
            .ok();
        Ok(v)
    }

    // ── Source-staleness ──────────────────────────────────────────

    /// Check for stale memories whose source files have changed.
    ///
    /// Returns (memory_id, source_file, old_hash, new_hash) for each mismatch.
    pub async fn check_staleness(
        &self,
        files: &[std::path::PathBuf],
    ) -> Result<Vec<(i64, String, String, String)>> {
        let conn = self.conn.lock().await;

        let mut stale = Vec::new();
        for path in files {
            let current_hash = match file_hash(path) {
                Ok(h) => h,
                Err(_) => continue,
            };
            let path_str = path.to_string_lossy().to_string();

            let mut stmt = conn.prepare(
                "SELECT id, source_hash FROM memories
                 WHERE source_file = ?1 AND source_hash IS NOT NULL AND source_hash != ?2",
            )?;
            let rows: Vec<(i64, String)> = stmt
                .query_map(rusqlite::params![path_str, current_hash], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?
                .filter_map(|r| r.ok())
                .collect();

            for (id, old_hash) in rows {
                stale.push((id, path_str.clone(), old_hash, current_hash.clone()));
            }
        }

        Ok(stale)
    }

    /// Mark memories as stale by setting importance to 0.0 (soft-delete via scoring).
    pub async fn mark_stale(&self, memory_ids: &[i64]) -> Result<usize> {
        if memory_ids.is_empty() {
            return Ok(0);
        }
        let conn = self.conn.lock().await;
        let mut count = 0;
        for id in memory_ids {
            count += conn.execute(
                "UPDATE memories SET importance = 0.0, updated_at = datetime('now') WHERE id = ?1",
                rusqlite::params![id],
            )?;
        }
        Ok(count)
    }

    // ── Scoped write path ──────────────────────────────────────────

    /// Probe whether a content-hash row already exists at the given
    /// `(scope_level, scope_path)` in this store. Used by the
    /// [`super::super::stores::MemoryStores`] registry to detect
    /// cross-DB coverage by a broader scope before delegating the
    /// actual write to the target store. Rows in `except` do not count.
    pub async fn has_content_hash(
        &self,
        scope_level: i32,
        scope_path: &str,
        content_hash: &str,
        except: &[i64],
    ) -> Result<bool> {
        let conn = self.conn.lock().await;
        let ids = matching_active_ids(&conn, content_hash, scope_level, scope_path, None)?;
        Ok(ids.iter().any(|id| !except.contains(id)))
    }

    /// Store a memory at a specific scope level. The newest text wins.
    ///
    /// - Same text at the same scope → reinforce (bump access_count) and
    ///   date it today. A superseded row restated word for word is put back
    ///   in play.
    /// - Same text at a broader scope → skip (already covered).
    /// - Nearly the same text at the same scope (same type and kind, word
    ///   overlap ≥ 0.75, cosine ≥ 0.95) → insert, and mark the older rows
    ///   superseded by it. Two exceptions: text that differs only in white
    ///   space or a final full stop reinforces the old row, and a row the
    ///   user wrote is never replaced by text from an agent.
    /// - Nearly the same text at a broader scope → insert beside it, except
    ///   in those two cases, where the broader row covers it.
    ///
    /// Superseded rows never cover or absorb a new write. At run scope
    /// nothing is replaced.
    pub async fn store_scoped(
        &self,
        scope: &WriteScope,
        content: &str,
        meta: &WriteMeta,
    ) -> Result<StoreResult> {
        self.store_scoped_inner(scope, content, meta, WriteMode::Statement { ignore: &[] })
            .await
    }

    /// [`Self::store_scoped`] for a fact that replaces the rows in
    /// `ignore`, which the caller retires itself: the near-duplicate and
    /// the broader-scope checks skip them (a row moved to a narrower scope
    /// would otherwise be "covered" by itself). An exact match at the same
    /// scope still deduplicates.
    pub async fn store_scoped_replacing(
        &self,
        scope: &WriteScope,
        content: &str,
        meta: &WriteMeta,
        ignore: &[i64],
    ) -> Result<StoreResult> {
        self.store_scoped_inner(scope, content, meta, WriteMode::Statement { ignore })
            .await
    }

    /// Put a deleted memory back as it was. Only an exact duplicate absorbs
    /// it, it replaces nothing, and it keeps its `created_at`, so a newer
    /// near-duplicate still counts as the newer one.
    pub(super) async fn store_scoped_restored(
        &self,
        scope: &WriteScope,
        content: &str,
        meta: &WriteMeta,
        created_at: Option<&str>,
    ) -> Result<StoreResult> {
        self.store_scoped_inner(scope, content, meta, WriteMode::Restore { created_at })
            .await
    }

    /// Active, agent-replaceable records a short ref names: rows whose
    /// content hash starts with `memory_ref` (8 lowercase hex characters,
    /// see `retrieval::memory_ref`), `memory_kind = 'record'`, not
    /// superseded, at scope levels 0–3 (with the `repo_id` / `module_path`
    /// their scope needs), and from a source an agent may flag — never
    /// user-authored or History rows. Anything else as `memory_ref` finds
    /// nothing.
    pub async fn find_by_ref(&self, memory_ref: &str) -> Result<Vec<RefMatch>> {
        let valid = memory_ref.len() == 8
            && memory_ref
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if !valid {
            return Ok(Vec::new());
        }
        let conn = self.conn.lock().await;
        let mut stmt = conn.prepare(
            "SELECT id, content_hash, scope_level, repo_id, module_path, source
               FROM memories
              WHERE substr(content_hash, 1, 8) = ?1
                AND memory_kind = 'record'
                AND superseded_by IS NULL
                AND scope_level BETWEEN 0 AND 3
                AND (scope_level < 2 OR repo_id IS NOT NULL)
                AND (scope_level <> 3 OR module_path IS NOT NULL)
              ORDER BY id",
        )?;
        let rows = stmt
            .query_map(rusqlite::params![memory_ref], |r| {
                Ok(RefMatch {
                    id: r.get(0)?,
                    content_hash: r.get(1)?,
                    scope_level: r.get(2)?,
                    repo_id: r.get(3)?,
                    module_path: r.get(4)?,
                    source: crate::memory::trust_defaults::MemorySource::parse_str(
                        r.get::<_, Option<String>>(5)?.as_deref().unwrap_or(""),
                    ),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows
            .into_iter()
            .filter(|m| crate::memory::trust_defaults::is_agent_flaggable(m.source))
            .collect())
    }

    async fn store_scoped_inner(
        &self,
        scope: &WriteScope,
        content: &str,
        meta: &WriteMeta,
        mode: WriteMode<'_>,
    ) -> Result<StoreResult> {
        let (ignore, restored_from) = match mode {
            WriteMode::Statement { ignore } => (ignore, None),
            WriteMode::Restore { created_at } => (&[][..], Some(created_at)),
        };
        let hash = schema::content_hash(content);
        let scope_level = scope.level_int();
        let scope_path = scope.to_path_string();
        let kind_str = meta.kind.as_str();
        // C1: History rows are append-only with no dedup. Each turn
        // writes a fresh transcript row even if its content somehow
        // hashes equal to an earlier one. Records and Summaries dedup
        // only against same-kind rows so a record's hash does not
        // collide with a history row carrying the same body.
        let skip_dedup = meta.kind == crate::memory::kind::MemoryKind::History;
        // Provenance (v19): serialised before the lock.
        let refs_json: Option<String> = if meta.refs.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&meta.refs).context("serialising refs")?)
        };

        // Compute embedding outside the lock
        let embedding = self
            .embedder
            .embed_document(content)
            .await
            .context("computing embedding for scoped store")?;
        let embedding_blob = embedding_to_blob(&embedding);
        let model_id = self.embedder.name().to_string();

        let conn = self.conn.lock().await;

        let ancestor_paths = broader_scope_paths(scope);
        // Near-duplicates the new text replaces.
        let mut replaced: Vec<i64> = Vec::new();

        if !skip_dedup {
            // Exact duplicate at the same scope (and same kind). An active
            // row wins over a superseded one.
            let existing: Option<i64> = conn
                .prepare(
                    "SELECT id FROM memories
                     WHERE content_hash = ?1 AND scope_path = ?2 AND memory_kind = ?3
                     ORDER BY superseded_by IS NOT NULL
                     LIMIT 1",
                )?
                .query_row(rusqlite::params![hash, scope_path, kind_str], |row| row.get(0))
                .optional()
                .context("looking for an exact duplicate")?;

            if existing.is_none() {
                for (level, ancestor_path) in &ancestor_paths {
                    let covered =
                        matching_active_ids(&conn, &hash, *level, ancestor_path, Some(kind_str))?
                            .iter()
                            .any(|id| !ignore.contains(id));
                    if covered {
                        tracing::debug!(level, "scoped store: already covered at broader scope");
                        return Ok(StoreResult::AlreadyCovered);
                    }
                }
            }

            let by_user = is_user_written(meta.source_kind);
            if restored_from.is_none() && scope_level != crate::memory::scope::SCOPE_RUN {
                let skip: Vec<i64> = ignore.iter().copied().chain(existing).collect();
                let near =
                    near_duplicates(&conn, content, &embedding, scope_level, &scope_path, meta, &skip)?;
                if !by_user && let Some(kept) = near.iter().find(|n| is_user_written(n.source)) {
                    reinforce_memory(&conn, kept.id)?;
                    tracing::info!(
                        id = kept.id,
                        scope_path,
                        "scoped store: the user's own memory says nearly the same and stays"
                    );
                    return Ok(StoreResult::Deduplicated(kept.id));
                }
                if existing.is_none()
                    && let Some(same) = near.iter().find(|n| same_text(content, &n.content))
                {
                    reinforce_memory(&conn, same.id)?;
                    tracing::debug!(id = same.id, scope_path, "scoped store: same text at same scope");
                    return Ok(StoreResult::Deduplicated(same.id));
                }
                replaced = near.iter().map(|n| n.id).collect();
            }

            if let Some(id) = existing {
                // Said again word for word: back in play, and as new as this
                // statement. A restored row brings no new statement.
                conn.execute(
                    "UPDATE memories
                        SET superseded_by = NULL,
                            created_at = CASE WHEN ?2 THEN created_at ELSE datetime('now') END
                      WHERE id = ?1",
                    rusqlite::params![id, restored_from.is_some()],
                )
                .context("renewing a restated memory")?;
                reinforce_memory(&conn, id)?;
                retire_replaced(&conn, &replaced, id)?;
                tracing::debug!(id, "scoped store: deduplicated at same scope");
                return Ok(StoreResult::Deduplicated(id));
            }

            if restored_from.is_none() {
                for (level, ancestor_path) in &ancestor_paths {
                    let covered =
                        near_duplicates(&conn, content, &embedding, *level, ancestor_path, meta, ignore)?
                            .iter()
                            .any(|n| {
                                same_text(content, &n.content)
                                    || (!by_user && is_user_written(n.source))
                            });
                    if covered {
                        tracing::debug!(
                            level,
                            scope_path = %ancestor_path,
                            "scoped store: covered by a near-duplicate at broader scope"
                        );
                        return Ok(StoreResult::AlreadyCovered);
                    }
                }
            }
        }

        // Insert new memory
        let namespace = meta.tag.as_deref().unwrap_or("default");
        let key = format!("scoped:{}:{}", scope_path, &hash[..12]);

        conn.execute(
            "INSERT INTO memories (
                namespace, key, content, embedding, model_id,
                scope_level, scope_path, repo_id, module_path, run_id,
                content_hash, memory_type, trust, tag,
                importance, privacy, source, trust_score, memory_kind,
                refs_json, source_turn, created_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, 'public', ?16, ?17, ?18, ?19, ?20,
                      COALESCE(?21, datetime('now')))",
            rusqlite::params![
                namespace,
                key,
                content,
                embedding_blob,
                model_id,
                scope_level,
                scope_path,
                scope.repo_id(),
                scope.module_path(),
                match scope {
                    WriteScope::Run { run_id, .. } => Some(run_id.as_str()),
                    _ => None,
                },
                hash,
                meta.memory_type.as_str(),
                meta.trust.as_str(),
                meta.tag.as_deref(),
                meta.importance,
                meta.source_kind.as_str(),
                meta.trust_score,
                meta.kind.as_str(),
                refs_json.as_deref(),
                meta.source_turn.as_deref(),
                restored_from.flatten(),
            ],
        )
        .context("inserting scoped memory")?;

        let id: i64 = conn.last_insert_rowid();

        // Insert into scoped vec table
        let _ = conn.execute(
            "DELETE FROM vec_memories_scoped WHERE memory_id = ?1",
            rusqlite::params![id],
        );
        conn.execute(
            "INSERT INTO vec_memories_scoped(memory_id, embedding, scope_level)
             VALUES (?1, ?2, ?3)",
            rusqlite::params![id, embedding_blob, scope_level],
        )
        .context("inserting into vec_memories_scoped")?;

        // Also insert into legacy vec_memories for backward compat
        let _ = conn.execute(
            "DELETE FROM vec_memories WHERE memory_id = ?1",
            rusqlite::params![id],
        );
        conn.execute(
            "INSERT INTO vec_memories(memory_id, embedding) VALUES (?1, ?2)",
            rusqlite::params![id, embedding_blob],
        )
        .context("inserting into legacy vec_memories")?;

        retire_replaced(&conn, &replaced, id)?;
        tracing::debug!(id, scope_path, "scoped store: inserted new memory");
        Ok(StoreResult::Inserted(id))
    }
}

/// Where the text given to `store_scoped_inner` comes from.
enum WriteMode<'a> {
    /// Said now: it replaces its near-duplicates, except the rows in
    /// `ignore`.
    Statement { ignore: &'a [i64] },
    /// A deleted row coming back, with the time it was first written.
    Restore { created_at: Option<&'a str> },
}

/// A stored memory a short ref names ([`MemoryStore::find_by_ref`]).
#[derive(Debug, Clone)]
pub struct RefMatch {
    pub id: i64,
    pub content_hash: String,
    pub scope_level: i32,
    pub repo_id: Option<String>,
    pub module_path: Option<String>,
    pub source: crate::memory::trust_defaults::MemorySource,
}

impl RefMatch {
    /// The scope the row lives at, as a write target.
    pub fn write_scope(&self) -> Option<WriteScope> {
        use crate::memory::scope::{SCOPE_GLOBAL, SCOPE_MODULE, SCOPE_REPO, SCOPE_WORKSPACE};
        match self.scope_level {
            SCOPE_GLOBAL => Some(WriteScope::Global),
            SCOPE_WORKSPACE => Some(WriteScope::Workspace),
            SCOPE_REPO => Some(WriteScope::Repo {
                repo_id: self.repo_id.clone()?,
            }),
            SCOPE_MODULE => Some(WriteScope::Module {
                repo_id: self.repo_id.clone()?,
                module_path: self.module_path.clone()?,
            }),
            _ => None,
        }
    }
}

// ── Private helpers used only by `store_scoped` ───────────────────

/// Ids of the active (not superseded) rows with `content_hash` at
/// `(scope_level, scope_path)`, optionally of one `memory_kind`.
fn matching_active_ids(
    conn: &Connection,
    content_hash: &str,
    scope_level: i32,
    scope_path: &str,
    kind: Option<&str>,
) -> Result<Vec<i64>> {
    let mut stmt = conn.prepare(
        "SELECT id FROM memories
          WHERE content_hash = ?1 AND scope_level = ?2 AND scope_path = ?3
            AND (?4 IS NULL OR memory_kind = ?4) AND superseded_by IS NULL",
    )?;
    let ids = stmt
        .query_map(
            rusqlite::params![content_hash, scope_level, scope_path, kind],
            |r| r.get(0),
        )?
        .collect::<rusqlite::Result<Vec<i64>>>()?;
    Ok(ids)
}

fn reinforce_memory(conn: &Connection, id: i64) -> Result<()> {
    conn.execute(
        "UPDATE memories SET access_count = access_count + 1,
                last_accessed_at = datetime('now'),
                updated_at = datetime('now')
         WHERE id = ?1",
        rusqlite::params![id],
    )?;
    Ok(())
}

fn broader_scope_paths(scope: &WriteScope) -> Vec<(i32, String)> {
    use crate::memory::scope::{SCOPE_GLOBAL, SCOPE_REPO, SCOPE_WORKSPACE};

    match scope {
        WriteScope::Global => Vec::new(),
        WriteScope::Workspace => vec![(SCOPE_GLOBAL, "global".to_string())],
        WriteScope::Repo { .. } => vec![
            (SCOPE_WORKSPACE, "workspace".to_string()),
            (SCOPE_GLOBAL, "global".to_string()),
        ],
        WriteScope::Module { repo_id, .. } | WriteScope::Run { repo_id, .. } => vec![
            (SCOPE_REPO, format!("repo:{repo_id}")),
            (SCOPE_WORKSPACE, "workspace".to_string()),
            (SCOPE_GLOBAL, "global".to_string()),
        ],
    }
}

struct NearDuplicate {
    id: i64,
    content: String,
    source: MemorySource,
}

/// Active rows at `(scope_level, scope_path)` of `meta`'s type and kind that
/// say nearly the same as `content`, newest first, leaving out `skip`.
fn near_duplicates(
    conn: &Connection,
    content: &str,
    embedding: &[f32],
    scope_level: i32,
    scope_path: &str,
    meta: &WriteMeta,
    skip: &[i64],
) -> Result<Vec<NearDuplicate>> {
    let mut stmt = conn.prepare(
        "SELECT id, content, source, embedding FROM memories
         WHERE scope_level = ?1
           AND scope_path = ?2
           AND memory_type = ?3
           AND memory_kind = ?4
           AND superseded_by IS NULL
           AND embedding IS NOT NULL
         ORDER BY created_at DESC, id DESC",
    )?;
    let mut rows = stmt.query(rusqlite::params![
        scope_level,
        scope_path,
        meta.memory_type.as_str(),
        meta.kind.as_str()
    ])?;
    let mut near = Vec::new();
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let other: String = row.get(1)?;
        if skip.contains(&id) || lexical_overlap(content, &other) < 0.75 {
            continue;
        }
        let blob: Vec<u8> = row.get(3)?;
        if blob_to_embedding(&blob)
            .is_some_and(|e| cosine_similarity(embedding, &e) >= SEMANTIC_DEDUP_THRESHOLD)
        {
            near.push(NearDuplicate {
                id,
                content: other,
                source: MemorySource::parse_str(
                    row.get::<_, Option<String>>(2)?.as_deref().unwrap_or(""),
                ),
            });
        }
    }
    Ok(near)
}

/// Mark `replaced` as superseded by `new`.
fn retire_replaced(conn: &Connection, replaced: &[i64], new: i64) -> Result<()> {
    for &old in replaced {
        conn.execute(
            "UPDATE memories SET superseded_by = ?1, updated_at = datetime('now') WHERE id = ?2",
            rusqlite::params![new, old],
        )
        .context("retiring a replaced memory")?;
        tracing::info!(old, new, "scoped store: the newer text replaces a near-duplicate");
    }
    Ok(())
}

/// Whether two texts differ at most in white space and a final full stop.
/// Other punctuation counts: `Alt+,` and `Alt+-` are different keys.
fn same_text(a: &str, b: &str) -> bool {
    fn words(s: &str) -> impl Iterator<Item = &str> {
        s.trim_end().trim_end_matches('.').split_whitespace()
    }
    words(a).eq(words(b))
}

fn lexical_overlap(a: &str, b: &str) -> f32 {
    fn tokens(s: &str) -> HashSet<String> {
        s.split(|c: char| !c.is_alphanumeric())
            .filter(|t| !t.is_empty())
            .map(|t| t.to_ascii_lowercase())
            .collect()
    }

    let a = tokens(a);
    let b = tokens(b);
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let intersection = a.intersection(&b).count() as f32;
    let union = a.union(&b).count() as f32;
    intersection / union
}
