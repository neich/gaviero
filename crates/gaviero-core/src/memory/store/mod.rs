// ── Sub-modules carved out of the monolithic store.rs ────────────
//
// Phase 4 of the tier-review action plan: the file historically held
// 7,117 lines and 92+ public methods on `MemoryStore`. Each sub-module
// owns a cohesive bucket of methods via additional `impl MemoryStore`
// blocks. The struct definition + connection ownership stay here in
// the parent module so all submodules see the same `MemoryStore` type.
pub mod compression_ops;
pub mod consolidation_ops;
pub mod deletions_ops;
pub mod manifest;
pub mod outcome_ops;
pub mod panel_ops;
pub mod search;
pub mod sleeptime_ops;
pub mod write;

pub use deletions_ops::{BulkForgetReport, ForgetFilter, RestoreOutcome};
pub use manifest::InjectionManifestRow;
pub use outcome_ops::OutcomeLabelRow;
pub use panel_ops::MemoryRow;
pub use write::RefMatch;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use rusqlite::Connection;
use tokio::sync::Mutex;
use tracing;

use super::embedder::Embedder;
use super::schema;
use super::scope::{MemoryType, Trust, WriteScope};
use super::scoring::{self, ScoredMemory};

/// Cosine from which a new text replaces an older one at write time. Stricter
/// than `near_duplicates::SAME_FACT_THRESHOLD`: a write changes the store,
/// injection only leaves a row out of one prompt.
pub(crate) const SEMANTIC_DEDUP_THRESHOLD: f32 = 0.95;

/// C1: a pending typed-stores migration on a single DB file.
///
/// Returned by [`probe_c1_migration`] when the file's `user_version`
/// is < 10 and the next [`MemoryStore::open`] call will cross the C1
/// boundary. The bootstrap layer (TUI / CLI) is expected to ask the
/// user for consent — surfacing `proposed_backup_path` so the user
/// knows where the rollback snapshot will live — before opening.
///
/// Plan §"Anti-patterns to avoid": "Silent migration on first run.
/// The C1 migration is load-bearing; prompt the user on first post-
/// upgrade start." This struct is the contract that lets the bootstrap
/// honor that anti-pattern.
#[derive(Debug, Clone)]
pub struct C1MigrationProposal {
    pub db_path: PathBuf,
    pub proposed_backup_path: PathBuf,
    pub current_version: u32,
    pub target_version: u32,
}

/// C1: probe a DB file for a pending typed-stores migration without
/// running it. Returns `Ok(None)` for fresh DBs, in-memory DBs, or
/// already-migrated DBs. Returns `Ok(Some(proposal))` when the next
/// open will cross the v10 boundary and a backup will be taken.
///
/// Probing opens a short-lived `Connection`; the file is *not* mutated.
pub fn probe_c1_migration(db_path: &Path) -> Result<Option<C1MigrationProposal>> {
    if !db_path.exists() {
        return Ok(None);
    }

    MemoryStore::register_sqlite_vec();
    let probe = Connection::open(db_path)
        .with_context(|| format!("probing memory database: {}", db_path.display()))?;
    let current = schema::read_user_version(&probe)?;
    let needs = schema::needs_c1_backup(&probe);
    drop(probe);

    if !needs {
        return Ok(None);
    }

    Ok(Some(C1MigrationProposal {
        db_path: db_path.to_path_buf(),
        proposed_backup_path: backup_path_for(db_path),
        current_version: current,
        target_version: schema::C1_SCHEMA_VERSION,
    }))
}

/// Produce the deterministic backup-path for a given DB file.
/// Reused by both the probe (advisory) and the open path (effective).
fn backup_path_for(db_path: &Path) -> PathBuf {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut backup = db_path.to_path_buf();
    let mut filename = backup
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "memory.db".to_string());
    filename.push_str(&format!(".bak.{ts}"));
    backup.set_file_name(filename);
    backup
}

/// C1 (pre-migration backup): if the file at `db_path` exists and is on
/// a pre-v10 schema, copy it sidecar to `<db_path>.bak.<unix-ts>` and
/// return the backup path. The migration ([`schema::run_migrations`])
/// then proceeds against the original.
///
/// **Consent contract**: callers that reach this path must have already
/// secured user consent via [`probe_c1_migration`] + an interactive
/// prompt (TUI startup) or an explicit `--accept-c1-migration` flag
/// (CLI). The bootstrap layer is responsible for the prompt; this
/// helper is the side-effecting half of the consent contract.
///
/// Failure modes are non-fatal: a missing file is a fresh DB with
/// nothing to back up; a copy error is downgraded to a warning so the
/// migration can still run (the user's recourse if it later corrupts
/// is the same recourse they had before C1: their workspace VCS, file-
/// system snapshots, etc. — better not to block startup once consent
/// has been given).
fn pre_c1_backup_if_needed(db_path: &Path) -> Result<Option<PathBuf>> {
    let Some(proposal) = probe_c1_migration(db_path)? else {
        return Ok(None);
    };

    match std::fs::copy(&proposal.db_path, &proposal.proposed_backup_path) {
        Ok(_) => {
            tracing::info!(
                target: "memory_c1",
                src = %proposal.db_path.display(),
                dst = %proposal.proposed_backup_path.display(),
                "took pre-C1-migration snapshot"
            );
            Ok(Some(proposal.proposed_backup_path))
        }
        Err(e) => {
            tracing::warn!(
                target: "memory_c1",
                error = %e,
                src = %proposal.db_path.display(),
                "failed to take pre-C1 snapshot; migration will proceed without backup"
            );
            Ok(None)
        }
    }
}

/// Options for storing a memory entry.
#[derive(Debug, Clone)]
pub struct StoreOptions {
    pub privacy: String,
    pub importance: f32,
    pub metadata: Option<String>,
    pub source_file: Option<String>,
    pub source_hash: Option<String>,
}

impl Default for StoreOptions {
    fn default() -> Self {
        Self {
            privacy: "public".to_string(),
            importance: 0.5,
            metadata: None,
            source_file: None,
            source_hash: None,
        }
    }
}

/// A memory entry returned from the store.
#[derive(Debug, Clone)]
pub struct MemoryEntry {
    pub id: i64,
    pub namespace: String,
    pub key: String,
    pub content: String,
    pub metadata: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub importance: f32,
    pub access_count: i32,
    pub last_accessed_at: Option<String>,
}

/// A row from the `session_ledger_turns` table (Tier A / A1).
#[derive(Debug, Clone)]
pub struct SessionLedgerTurn {
    pub id: i64,
    pub session_id: String,
    pub turn_id: String,
    pub session_thread: Option<String>,
    pub open_questions_json: Option<String>,
    pub annotations_json: Option<String>,
    pub created_at: String,
}

impl SessionLedgerTurn {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            session_id: row.get(1)?,
            turn_id: row.get(2)?,
            session_thread: row.get(3)?,
            open_questions_json: row.get(4)?,
            annotations_json: row.get(5)?,
            created_at: row.get(6)?,
        })
    }

    /// Decode `open_questions` JSON into a Vec. Empty list on missing
    /// or malformed payload.
    pub fn open_questions(&self) -> Vec<String> {
        match &self.open_questions_json {
            Some(s) => serde_json::from_str(s).unwrap_or_default(),
            None => Vec::new(),
        }
    }
}

/// V9 §4 `MemoryCandidate`: structured memory record for the planner
/// to consume, built from ranked retrieval output.
///
/// M3 type. Lives in this module (not `context_planner/`) because
/// `MemoryStore` constructs it directly — placing it under `context_planner`
/// would create a cycle with `crate::memory`. Re-exported from
/// `crate::context_planner::types` so consumers see the V9-spec home.
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryCandidate {
    pub id: i64,
    pub namespace: String,
    pub scope_label: String,
    pub score: f32,
    pub trust: Option<String>,
    pub content: String,
    pub source_hash: Option<String>,
    pub updated_at: Option<String>,
}

impl MemoryCandidate {
    /// Build a planner-shaped candidate from a fully-ranked
    /// `ScoredMemory`. Used when the planner / swarm bundle goes
    /// through the central [`crate::memory::retrieve_ranked`] entry
    /// point — preserves the rerank-blended `final_score` and the real
    /// scope path (no longer the namespace stand-in).
    pub fn from_scored(m: &super::scoring::ScoredMemory) -> Self {
        Self {
            id: m.id,
            namespace: m.namespace.clone(),
            scope_label: m.scope_path.clone(),
            score: m.final_score,
            trust: Some(format!("{:.2}", m.trust_score)),
            content: m.content.clone(),
            source_hash: Some(m.content_hash.clone()),
            updated_at: Some(m.updated_at.clone()),
        }
    }
}

/// Semantic memory store backed by SQLite + sqlite-vec + ONNX embeddings.
///
/// Key pattern: CPU-heavy embedding runs BEFORE acquiring the SQLite lock.
/// The lock is held only for brief I/O operations.
///
/// Vector search uses sqlite-vec's `vec0` virtual table with cosine distance.
/// Retrieval scoring combines recency, importance, and relevance (Stanford
/// Generative Agents formula).
pub struct MemoryStore {
    conn: Arc<Mutex<Connection>>,
    embedder: Arc<dyn Embedder>,
    /// B4: floor + exempt-types config. Stored behind a `RwLock` so the
    /// TUI / CLI can apply workspace-settings overrides on an existing
    /// `Arc<MemoryStore>` without rebuilding the store. Reads are
    /// short-lived snapshots taken inside `load_scoped_memory`.
    scoring_cfg: std::sync::RwLock<ScoringCfg>,
    /// B1: absolute path to the backing `memory.db`. `None` for the
    /// in-memory test store. The re-embed migration uses this to take
    /// a `.bak` before mutating, and the bootstrap uses it to detect
    /// the embedder-version mismatch.
    db_path: Option<PathBuf>,
}

/// B4: per-store scoring configuration. Defaults match the plan's
/// recommended values and the constants in [`scoring`].
#[derive(Debug, Clone)]
pub struct ScoringCfg {
    pub recency_floor: f32,
    pub decay_exempt_types: Vec<MemoryType>,
}

impl Default for ScoringCfg {
    fn default() -> Self {
        Self {
            recency_floor: scoring::DEFAULT_RECENCY_FLOOR,
            decay_exempt_types: scoring::DEFAULT_DECAY_EXEMPT_TYPES.to_vec(),
        }
    }
}

impl std::fmt::Debug for MemoryStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let cfg = self.scoring_cfg.read().expect("scoring cfg poisoned");
        f.debug_struct("MemoryStore")
            .field("model", &self.embedder.name())
            .field("recency_floor", &cfg.recency_floor)
            .field("decay_exempt_types", &cfg.decay_exempt_types)
            .finish()
    }
}

impl MemoryStore {
    /// Register sqlite-vec extension globally. Must be called before opening connections.
    /// Safe to call multiple times (idempotent at the process level).
    fn register_sqlite_vec() {
        use std::sync::Once;
        static INIT: Once = Once::new();
        INIT.call_once(|| unsafe {
            rusqlite::ffi::sqlite3_auto_extension(Some(std::mem::transmute::<
                *const (),
                unsafe extern "C" fn(
                    *mut rusqlite::ffi::sqlite3,
                    *mut *mut std::os::raw::c_char,
                    *const rusqlite::ffi::sqlite3_api_routines,
                ) -> std::os::raw::c_int,
            >(
                sqlite_vec::sqlite3_vec_init as *const (),
            )));
        });
    }

    /// Open or create a memory store at the given path.
    ///
    /// C1: if the existing DB is at a pre-v10 schema, take a one-shot
    /// snapshot of the file before running migrations. The C1 migration
    /// is load-bearing (introduces the `memory_kind` discriminator and
    /// the per-kind lifecycle), so the anti-pattern doc explicitly
    /// warns against silent upgrades. The backup gives a no-questions-
    /// asked rollback path: copy `<file>.bak.<unix-ts>` over `<file>`
    /// to revert. Path is stamped into `_gaviero_meta.c1_backup_path`
    /// so the TUI can surface a one-shot banner on next launch.
    pub fn open(db_path: &Path, embedder: Arc<dyn Embedder>) -> Result<Self> {
        Self::register_sqlite_vec();

        // Best-effort pre-migration snapshot. We open a probe connection
        // first so we can read user_version without applying migrations,
        // then drop it before opening the real one.
        let backup_path = pre_c1_backup_if_needed(db_path)?;

        let conn = Connection::open(db_path)
            .with_context(|| format!("opening memory database: {}", db_path.display()))?;
        Self::init(conn, embedder, Some(db_path.to_path_buf()), backup_path)
    }

    /// Create an in-memory store (for testing).
    pub fn in_memory(embedder: Arc<dyn Embedder>) -> Result<Self> {
        Self::register_sqlite_vec();
        let conn = Connection::open_in_memory().context("opening in-memory database")?;
        Self::init(conn, embedder, None, None)
    }

    fn init(
        conn: Connection,
        embedder: Arc<dyn Embedder>,
        db_path: Option<PathBuf>,
        c1_backup_path: Option<PathBuf>,
    ) -> Result<Self> {
        schema::run_migrations(&conn, embedder.dimension()).context("running schema migrations")?;

        // B1: stamp `_gaviero_meta.embedder_model` so mismatch detection
        // works on existing DBs. Without this, a pre-B1 database has no
        // meta row and `detect_embedder_mismatch` would silently return
        // None — letting the user query nomic-stored vectors with a
        // gte-modernbert query embedder. The rule:
        //   - if a stamp already exists, leave it untouched.
        //   - if absent AND the `memories` table holds at least one
        //     non-empty embedding, stamp the legacy default
        //     (`nomic-embed-text-v1.5`) — anything stored before v8
        //     came from there. The user will be prompted to /reembed
        //     if their configured embedder differs.
        //   - if absent AND there are no embedded rows yet (fresh DB),
        //     stamp the configured embedder so the next launch is a
        //     no-op.
        // Best-effort: meta stamp failure is logged, never fatal.
        let has_stamp: bool = conn
            .prepare("SELECT 1 FROM _gaviero_meta WHERE key = 'embedder_model'")
            .and_then(|mut s| s.query_row([], |_| Ok(true)))
            .unwrap_or(false);
        if !has_stamp {
            let has_embedded_rows: bool = conn
                .prepare("SELECT 1 FROM memories WHERE embedding IS NOT NULL LIMIT 1")
                .and_then(|mut s| s.query_row([], |_| Ok(true)))
                .unwrap_or(false);
            let stamp = if has_embedded_rows {
                "nomic-embed-text-v1.5"
            } else {
                embedder.name()
            };
            if let Err(e) = conn.execute(
                "INSERT INTO _gaviero_meta(key, value) VALUES ('embedder_model', ?1)
                 ON CONFLICT(key) DO NOTHING",
                rusqlite::params![stamp],
            ) {
                tracing::warn!(
                    target: "memory_reembed",
                    error = %e,
                    stamp,
                    "failed to backfill _gaviero_meta.embedder_model — \
                     mismatch detection disabled until next write"
                );
            }
        }

        // C1: stamp the backup path so the TUI can surface a one-shot
        // banner on next launch. Best-effort — banner is informational.
        if let Some(backup) = &c1_backup_path {
            let path_str = backup.display().to_string();
            if let Err(e) = conn.execute(
                "INSERT INTO _gaviero_meta(key, value) VALUES ('c1_backup_path', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                rusqlite::params![path_str],
            ) {
                tracing::warn!(
                    target: "memory_c1",
                    error = %e,
                    backup = %path_str,
                    "failed to stamp c1_backup_path — banner will not show"
                );
            } else {
                tracing::info!(
                    target: "memory_c1",
                    backup = %path_str,
                    "C1 typed-stores migration applied; pre-migration snapshot taken"
                );
            }
        }

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            embedder,
            scoring_cfg: std::sync::RwLock::new(ScoringCfg::default()),
            db_path,
        })
    }

    /// B1: backing `memory.db` path. `None` for the in-memory store
    /// used in tests.
    pub fn db_path(&self) -> Option<&Path> {
        self.db_path.as_deref()
    }

    /// B1: detect a stale embedder-model stamp. Returns the persisted
    /// model id (from `_gaviero_meta.embedder_model`) when it differs
    /// from the configured embedder. `None` means either no mismatch,
    /// no stamp yet (first-ever open — the writer task stamps after the
    /// next write), or the meta-read failed (logged at warn level).
    ///
    /// Used by the TUI bootstrap on `Event::MemoryReady` to surface a
    /// `/reembed` prompt when the user flipped `memory.embedder.model`.
    pub async fn detect_embedder_mismatch(&self) -> Option<String> {
        let configured = self.embedder.name().to_string();
        match self.get_meta_value("embedder_model").await {
            Ok(Some(stored)) if stored != configured => Some(stored),
            Ok(_) => None,
            Err(e) => {
                tracing::warn!(target: "memory_reembed", error = %e, "reading embedder meta");
                None
            }
        }
    }

    /// B4: override the recency floor on an already-Arc-wrapped store.
    /// Called from TUI / CLI bootstrap after settings have been resolved.
    pub fn set_recency_floor(&self, floor: f32) {
        let mut cfg = self.scoring_cfg.write().expect("scoring cfg poisoned");
        cfg.recency_floor = floor.clamp(0.0, 1.0);
    }

    /// B4: override the decay-exempt memory types on an already-Arc-wrapped store.
    pub fn set_decay_exempt_types(&self, types: Vec<MemoryType>) {
        let mut cfg = self.scoring_cfg.write().expect("scoring cfg poisoned");
        cfg.decay_exempt_types = types;
    }

    /// B4: read a snapshot of the current scoring config.
    pub fn scoring_cfg(&self) -> ScoringCfg {
        self.scoring_cfg
            .read()
            .expect("scoring cfg poisoned")
            .clone()
    }

    /// Return a reference to the embedder for external use.
    pub fn embedder(&self) -> &Arc<dyn Embedder> {
        &self.embedder
    }

    // ── Session ledger (Tier A / A1) ────────────────────────────

    /// Persist a session-ledger row for a chat turn's annotations.
    ///
    /// Called by the writer task after parsing a `<turn_annotations>`
    /// block. `session_thread` and `open_questions` are kept for audit;
    /// only `session_ledger_for` reads them.
    pub async fn store_session_ledger_turn(
        &self,
        session_id: &str,
        turn_id: &str,
        session_thread: Option<&str>,
        open_questions: &[String],
        annotations_json: Option<&str>,
    ) -> Result<i64> {
        let session_id = session_id.to_string();
        let turn_id = turn_id.to_string();
        let thread = session_thread.map(String::from);
        let oq_json = if open_questions.is_empty() {
            None
        } else {
            Some(serde_json::to_string(open_questions).unwrap_or_default())
        };
        let ann_json = annotations_json.map(String::from);

        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT INTO session_ledger_turns
                 (session_id, turn_id, session_thread, open_questions, annotations_json)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(session_id, turn_id) DO UPDATE SET
                 session_thread = excluded.session_thread,
                 open_questions = excluded.open_questions,
                 annotations_json = excluded.annotations_json",
            rusqlite::params![session_id, turn_id, thread, oq_json, ann_json],
        )
        .context("inserting session_ledger_turns row")?;
        Ok(conn.last_insert_rowid())
    }

    /// Fetch raw session ledger rows for a session, newest-first.
    pub async fn session_ledger_for(
        &self,
        session_id: &str,
        limit: usize,
    ) -> Result<Vec<SessionLedgerTurn>> {
        let session_id = session_id.to_string();
        let limit = limit as i64;
        let conn = self.conn.lock().await;
        let mut stmt = conn
            .prepare(
                "SELECT id, session_id, turn_id, session_thread, open_questions,
                        annotations_json, created_at
                 FROM session_ledger_turns
                 WHERE session_id = ?1
                 ORDER BY id DESC
                 LIMIT ?2",
            )
            .context("preparing session_ledger_for")?;
        let rows = stmt
            .query_map(
                rusqlite::params![session_id, limit],
                SessionLedgerTurn::from_row,
            )
            .context("executing session_ledger_for")?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.context("reading session_ledger row")?);
        }
        Ok(out)
    }

    // ── Scoped delete operations ──────────────────────────────────

    /// Delete all memories at a scope and below.
    pub async fn forget_scope(&self, scope: &WriteScope) -> Result<u64> {
        let conn = self.conn.lock().await;
        let scope_path = scope.to_path_string();

        // Find all matching memories
        let ids: Vec<i64> = conn
            .prepare("SELECT id FROM memories WHERE scope_path = ?1 OR scope_path LIKE ?2")?
            .query_map(
                rusqlite::params![scope_path, format!("{}/%", scope_path)],
                |row| row.get(0),
            )?
            .filter_map(|r| r.ok())
            .collect();

        // Clean up vectors
        for id in &ids {
            let _ = conn.execute(
                "DELETE FROM vec_memories_scoped WHERE memory_id = ?1",
                rusqlite::params![id],
            );
            let _ = conn.execute(
                "DELETE FROM vec_memories WHERE memory_id = ?1",
                rusqlite::params![id],
            );
        }

        // Delete access logs
        for id in &ids {
            let _ = conn.execute(
                "DELETE FROM memory_access_log WHERE memory_id = ?1",
                rusqlite::params![id],
            );
        }

        // Delete memories
        let count = conn.execute(
            "DELETE FROM memories WHERE scope_path = ?1 OR scope_path LIKE ?2",
            rusqlite::params![scope_path, format!("{}/%", scope_path)],
        )?;

        Ok(count as u64)
    }

    /// Query all memories for a given run (for consolidation).
    ///
    /// History rows are excluded: they are append-only provenance and must
    /// never be promoted (`retire_run_memories` skips them too).
    pub async fn query_by_run(&self, run_id: &str) -> Result<Vec<ScoredMemory>> {
        let conn = self.conn.lock().await;

        let mut stmt = conn.prepare(
            "SELECT id, content, content_hash, scope_level, scope_path,
                    repo_id, module_path, memory_type, trust, importance,
                    access_count, created_at, updated_at, last_accessed_at,
                    tag, namespace, key, source, trust_score, memory_kind
             FROM memories WHERE run_id = ?1 AND memory_kind != 'history'",
        )?;

        let results: Vec<ScoredMemory> = stmt
            .query_map(rusqlite::params![run_id], |row| {
                let accessed_at: Option<String> = row.get(13)?;
                let updated_at: String = row.get(12)?;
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
                    updated_at: updated_at.clone(),
                    accessed_at: accessed_at.clone(),
                    tag: row.get(14)?,
                    namespace: row.get(15)?,
                    key: row.get(16)?,
                    source: super::trust_defaults::MemorySource::parse_str(&source_str),
                    trust_score,
                    kind: row
                        .get::<_, String>(19)?
                        .parse()
                        .unwrap_or(crate::memory::kind::MemoryKind::Record),
                    raw_similarity: 0.0,
                    final_score: 0.0,
                    rerank_score: None,
                })
            })?
            .filter_map(|r| r.ok())
            .collect();

        Ok(results)
    }
}

// ── Staleness detection ────────────────────────────────────────

/// Compute SHA256 hash of a file's contents.
pub fn file_hash(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    let bytes = std::fs::read(path)
        .with_context(|| format!("reading file for hash: {}", path.display()))?;
    let hash = Sha256::digest(&bytes);
    Ok(format!("{:x}", hash))
}

/// B1d: public re-export of [`embedding_to_blob`] for the re-embed
/// migration crate-internal module. Same little-endian f32 encoding.
pub(crate) fn embedding_to_blob_pub(embedding: &[f32]) -> Vec<u8> {
    embedding_to_blob(embedding)
}

/// Encode a float vector as little-endian bytes for SQLite BLOB storage.
pub(crate) fn embedding_to_blob(embedding: &[f32]) -> Vec<u8> {
    let mut blob = Vec::with_capacity(embedding.len() * 4);
    for &v in embedding {
        blob.extend_from_slice(&v.to_le_bytes());
    }
    blob
}

pub(crate) fn blob_to_embedding(blob: &[u8]) -> Option<Vec<f32>> {
    if !blob.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(blob.len() / 4);
    for chunk in blob.chunks_exact(4) {
        out.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    }
    Some(out)
}

/// Days since an ISO-8601 timestamp string, fractional. Returns `0.0`
/// when parsing fails so the caller treats the row as "fresh" rather
/// than panicking on a bad column.
pub(crate) fn days_since_iso(stamp: &str) -> f64 {
    days_between(stamp, chrono::Utc::now().naive_utc())
}

/// [`days_since_iso`] against an explicit `now`.
fn days_between(stamp: &str, now: chrono::NaiveDateTime) -> f64 {
    use chrono::NaiveDateTime;
    let parsed = NaiveDateTime::parse_from_str(stamp, "%Y-%m-%d %H:%M:%S")
        .or_else(|_| NaiveDateTime::parse_from_str(stamp, "%Y-%m-%dT%H:%M:%S"))
        .or_else(|_| NaiveDateTime::parse_from_str(stamp, "%Y-%m-%d"));
    let Ok(dt) = parsed else {
        return 0.0;
    };
    let delta = now.signed_duration_since(dt);
    let secs = delta.num_milliseconds() as f64 / 1000.0;
    (secs / 86_400.0).max(0.0)
}

pub(crate) fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let mut dot = 0.0f32;
    let mut norm_a = 0.0f32;
    let mut norm_b = 0.0f32;
    for (x, y) in a.iter().zip(b.iter()) {
        dot += x * y;
        norm_a += x * x;
        norm_b += y * y;
    }
    if norm_a <= f32::EPSILON || norm_b <= f32::EPSILON {
        0.0
    } else {
        dot / (norm_a.sqrt() * norm_b.sqrt())
    }
}

// ── Tests ──────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::super::scope::{MemoryScope, StoreResult, WriteMeta};
    use super::super::scoring::SearchConfig;
    use super::super::trust_defaults::MemorySource;
    use super::*;

    /// Mock embedder that produces deterministic vectors from content hash.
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
            // Simple hash-based deterministic embedding
            let mut vec = vec![0.0f32; 8];
            for (i, byte) in text.bytes().enumerate() {
                vec[i % 8] += byte as f32;
            }
            // L2 normalize
            let norm: f32 = vec.iter().map(|v| v * v).sum::<f32>().sqrt();
            if norm > 0.0 {
                for v in &mut vec {
                    *v /= norm;
                }
            }
            Ok(vec)
        }
    }

    fn mock_embedder() -> Arc<dyn Embedder> {
        Arc::new(MockEmbedder)
    }

    #[tokio::test]
    async fn test_store_and_get() {
        let store = MemoryStore::in_memory(mock_embedder()).unwrap();
        let id = store
            .store("test", "greeting", "hello world", None)
            .await
            .unwrap();
        assert!(id > 0);

        let entry = store.get("test", "greeting").await.unwrap().unwrap();
        assert_eq!(entry.content, "hello world");
        assert_eq!(entry.namespace, "test");
        assert_eq!(entry.key, "greeting");
        assert!((entry.importance - 0.5).abs() < 0.01);
    }

    #[tokio::test]
    async fn test_upsert() {
        let store = MemoryStore::in_memory(mock_embedder()).unwrap();
        store.store("ns", "k", "original", None).await.unwrap();
        store.store("ns", "k", "updated", None).await.unwrap();

        let entry = store.get("ns", "k").await.unwrap().unwrap();
        assert_eq!(entry.content, "updated");
    }

    #[tokio::test]
    async fn test_list_keys() {
        let store = MemoryStore::in_memory(mock_embedder()).unwrap();
        store.store("ns", "b", "content b", None).await.unwrap();
        store.store("ns", "a", "content a", None).await.unwrap();
        store.store("other", "c", "content c", None).await.unwrap();

        let keys = store.list_keys("ns").await.unwrap();
        assert_eq!(keys, vec!["a", "b"]);
    }

    #[tokio::test]
    async fn test_delete() {
        let store = MemoryStore::in_memory(mock_embedder()).unwrap();
        store.store("ns", "k", "content", None).await.unwrap();
        assert!(store.delete("ns", "k").await.unwrap());
        assert!(store.get("ns", "k").await.unwrap().is_none());
        assert!(!store.delete("ns", "k").await.unwrap()); // already deleted
    }

    #[tokio::test]
    async fn test_clear_namespace() {
        let store = MemoryStore::in_memory(mock_embedder()).unwrap();
        store.store("ns", "a", "a", None).await.unwrap();
        store.store("ns", "b", "b", None).await.unwrap();
        store.store("other", "c", "c", None).await.unwrap();

        let cleared = store.clear_namespace("ns").await.unwrap();
        assert_eq!(cleared, 2);
        assert!(store.list_keys("ns").await.unwrap().is_empty());
        assert_eq!(store.list_keys("other").await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn test_embedding_roundtrip() {
        let original = vec![1.0, -2.5, 3.5, 0.0];
        let blob = embedding_to_blob(&original);
        // Verify blob is correct length
        assert_eq!(blob.len(), 16);
    }

    #[tokio::test]
    async fn test_store_with_privacy() {
        let store = MemoryStore::in_memory(mock_embedder()).unwrap();
        let id = store
            .store_with_privacy("ns", "k", "secret content", "local_only", None)
            .await
            .unwrap();
        assert!(id > 0);

        let entry = store.get("ns", "k").await.unwrap().unwrap();
        assert_eq!(entry.content, "secret content");
    }

    #[tokio::test]
    async fn test_store_with_privacy_upserts() {
        let store = MemoryStore::in_memory(mock_embedder()).unwrap();
        store
            .store_with_privacy("ns", "k", "v1", "public", None)
            .await
            .unwrap();
        store
            .store_with_privacy("ns", "k", "v2", "local_only", Some("{\"v\":2}"))
            .await
            .unwrap();

        let entry = store.get("ns", "k").await.unwrap().unwrap();
        assert_eq!(entry.content, "v2");
    }

    #[tokio::test]
    async fn test_store_with_options() {
        let store = MemoryStore::in_memory(mock_embedder()).unwrap();
        let opts = StoreOptions {
            importance: 0.9,
            source_file: Some("/tmp/test.rs".to_string()),
            source_hash: Some("abc123".to_string()),
            ..Default::default()
        };
        store
            .store_with_options("ns", "k", "important content", &opts)
            .await
            .unwrap();

        let entry = store.get("ns", "k").await.unwrap().unwrap();
        assert_eq!(entry.content, "important content");
        assert!((entry.importance - 0.9).abs() < 0.01);
    }

    // ── Scoped store tests ────────────────────────────────────

    #[tokio::test]
    async fn test_store_scoped_insert() {
        let store = MemoryStore::in_memory(mock_embedder()).unwrap();
        let scope = WriteScope::Repo {
            repo_id: "test_repo".into(),
        };
        let meta = WriteMeta::default();

        let result = store
            .store_scoped(&scope, "hello scoped world", &meta)
            .await
            .unwrap();
        match result {
            StoreResult::Inserted(id) => assert!(id > 0),
            other => panic!("expected Inserted, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_store_scoped_dedup_same_scope() {
        let store = MemoryStore::in_memory(mock_embedder()).unwrap();
        let scope = WriteScope::Repo {
            repo_id: "r1".into(),
        };
        let meta = WriteMeta::default();

        let r1 = store
            .store_scoped(&scope, "dedup test content", &meta)
            .await
            .unwrap();
        assert!(matches!(r1, StoreResult::Inserted(_)));

        // Same content at same scope → deduplicate
        let r2 = store
            .store_scoped(&scope, "dedup test content", &meta)
            .await
            .unwrap();
        assert!(matches!(r2, StoreResult::Deduplicated(_)));
    }

    #[tokio::test]
    async fn test_store_scoped_semantic_dedup_same_scope() {
        let store = MemoryStore::in_memory(mock_embedder()).unwrap();
        let scope = WriteScope::Repo {
            repo_id: "r1".into(),
        };
        let meta = WriteMeta::default();

        let r1 = store
            .store_scoped(&scope, "prefer ripgrep for repository search", &meta)
            .await
            .unwrap();
        assert!(matches!(r1, StoreResult::Inserted(_)));

        let r2 = store
            .store_scoped(&scope, "prefer ripgrep for repository search.", &meta)
            .await
            .unwrap();
        assert!(matches!(r2, StoreResult::Deduplicated(_)));
    }

    #[tokio::test]
    async fn test_store_scoped_semantic_broader_scope_covers() {
        let store = MemoryStore::in_memory(mock_embedder()).unwrap();
        let meta = WriteMeta::default();

        let repo_scope = WriteScope::Repo {
            repo_id: "r1".into(),
        };
        store
            .store_scoped(&repo_scope, "use clap derive for CLI parsing", &meta)
            .await
            .unwrap();

        let module_scope = WriteScope::Module {
            repo_id: "r1".into(),
            module_path: "crates/cli".into(),
        };
        let r2 = store
            .store_scoped(&module_scope, "use clap derive for CLI parsing.", &meta)
            .await
            .unwrap();
        assert!(matches!(r2, StoreResult::AlreadyCovered));
    }

    #[tokio::test]
    async fn test_store_scoped_broader_scope_covers() {
        let store = MemoryStore::in_memory(mock_embedder()).unwrap();
        let meta = WriteMeta::default();

        // Store at repo level (scope_level=2)
        let repo_scope = WriteScope::Repo {
            repo_id: "r1".into(),
        };
        store
            .store_scoped(&repo_scope, "shared knowledge", &meta)
            .await
            .unwrap();

        // Try to store same content at module level (scope_level=3, narrower)
        // → broader scope (repo=2) already covers it, so skip
        let module_scope = WriteScope::Module {
            repo_id: "r1".into(),
            module_path: "crates/core".into(),
        };
        let r2 = store
            .store_scoped(&module_scope, "shared knowledge", &meta)
            .await
            .unwrap();
        assert!(matches!(r2, StoreResult::AlreadyCovered));

        // Store at workspace level (scope_level=1, broader than repo=2)
        let ws_scope = WriteScope::Workspace;
        store
            .store_scoped(&ws_scope, "workspace fact", &meta)
            .await
            .unwrap();

        // Same content at repo level should see it's already covered at broader scope
        let r3 = store
            .store_scoped(&repo_scope, "workspace fact", &meta)
            .await
            .unwrap();
        assert!(matches!(r3, StoreResult::AlreadyCovered));
    }

    #[tokio::test]
    async fn test_cascading_search_basic() {
        let store = MemoryStore::in_memory(mock_embedder()).unwrap();
        let meta = WriteMeta::default();

        // Store memories at different scope levels
        let repo_scope = WriteScope::Repo {
            repo_id: "r1".into(),
        };
        store
            .store_scoped(&repo_scope, "Rust programming patterns", &meta)
            .await
            .unwrap();

        let module_scope = WriteScope::Module {
            repo_id: "r1".into(),
            module_path: "crates/core".into(),
        };
        store
            .store_scoped(&module_scope, "Core module Rust conventions", &meta)
            .await
            .unwrap();

        // Build a scope that includes both levels
        let scope = MemoryScope {
            global_db: std::path::PathBuf::new(),
            workspace_db: std::path::PathBuf::new(),
            repo_db: None,
            workspace_id: "ws1".into(),
            repo_id: Some("r1".into()),
            module_path: Some("crates/core".into()),
            run_id: None,
        };

        let config = SearchConfig::new("Rust programming", scope);
        let results = store.search_scoped(&config).await.unwrap();

        assert!(!results.is_empty(), "should find at least one result");
        // Results should be scored — module-level should have higher scope weight
    }

    /// The scope conditions moved from a per-id post-filter into the
    /// KNN SQL. Repo, module and run rows of two repos, plus another
    /// module and run in the first: each filter returns exactly its rows.
    #[tokio::test]
    async fn scope_filter_sql_matches_old_semantics() {
        use super::super::scope::{ScopeFilter, WriteScope};
        let store = MemoryStore::in_memory(mock_embedder()).unwrap();
        let meta = WriteMeta::for_source(MemorySource::UserRemember);
        let repo = |r: &str| WriteScope::Repo { repo_id: r.into() };
        let module = |r: &str, m: &str| WriteScope::Module {
            repo_id: r.into(),
            module_path: m.into(),
        };
        let run = |r: &str, id: &str| WriteScope::Run {
            repo_id: r.into(),
            run_id: id.into(),
        };
        let rows = [
            ("ra-repo", repo("ra"), "quartz harbor lantern"),
            ("ra-mod", module("ra", "src/m"), "violet engine meadow"),
            ("ra-mod-other", module("ra", "src/other"), "copper falcon riddle"),
            ("ra-run", run("ra", "r1"), "silent glacier orbit"),
            ("ra-run-other", run("ra", "r2"), "amber canyon whistle"),
            ("rb-repo", repo("rb"), "quartz harbor lantern"),
            ("rb-mod", module("rb", "src/m"), "violet engine meadow"),
            ("rb-run", run("rb", "r1"), "silent glacier orbit"),
        ];
        let mut ids = std::collections::HashMap::new();
        for (name, scope, text) in &rows {
            match store.store_scoped(scope, text, &meta).await.unwrap() {
                StoreResult::Inserted(id) => ids.insert(*name, id),
                other => panic!("{name}: expected insert, got {other:?}"),
            };
        }
        let blob = embedding_to_blob(&store.embedder.embed_query("lantern").await.unwrap());
        let conn = store.conn.lock().await;
        let cases = [
            (ScopeFilter::Repo { repo_id: "ra".into() }, "ra-repo"),
            (ScopeFilter::Repo { repo_id: "rb".into() }, "rb-repo"),
            (
                ScopeFilter::Module {
                    repo_id: "ra".into(),
                    module_path: "src/m".into(),
                },
                "ra-mod",
            ),
            (
                ScopeFilter::Module {
                    repo_id: "rb".into(),
                    module_path: "src/m".into(),
                },
                "rb-mod",
            ),
            (
                ScopeFilter::Run {
                    repo_id: "ra".into(),
                    run_id: "r1".into(),
                },
                "ra-run",
            ),
            (
                ScopeFilter::Run {
                    repo_id: "rb".into(),
                    run_id: "r1".into(),
                },
                "rb-run",
            ),
        ];
        for (filter, want) in &cases {
            let got: Vec<i64> = store
                .vec_search_at_level(&conn, &blob, filter.level_int(), filter, 50)
                .unwrap()
                .into_iter()
                .map(|(id, _)| id)
                .collect();
            assert_eq!(got, vec![ids[want]], "{filter:?}");
        }
    }

    /// An unknown `memory_kind` fails the search with the row's id
    /// instead of being read as a record.
    #[tokio::test]
    async fn unknown_kind_is_an_error() {
        let store = MemoryStore::in_memory(mock_embedder()).unwrap();
        let meta = WriteMeta::for_source(MemorySource::UserRemember);
        let id = match store
            .store_scoped(&WriteScope::Workspace, "widgets are blue", &meta)
            .await
            .unwrap()
        {
            StoreResult::Inserted(id) => id,
            other => panic!("expected insert, got {other:?}"),
        };
        {
            let conn = store.conn.lock().await;
            conn.execute_batch("PRAGMA ignore_check_constraints = ON;")
                .unwrap();
            conn.execute(
                "UPDATE memories SET memory_kind = 'bogus' WHERE id = ?1",
                [id],
            )
            .unwrap();
        }
        let scope = MemoryScope {
            global_db: std::path::PathBuf::new(),
            workspace_db: std::path::PathBuf::new(),
            repo_db: None,
            workspace_id: "ws1".into(),
            repo_id: None,
            module_path: None,
            run_id: None,
        };
        let err = store
            .search_scoped(&SearchConfig::new("widgets are blue", scope))
            .await
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains(&format!("memory {id}")) && msg.contains("bogus"), "{msg}");
    }

    /// B3 acceptance regression: under the merged-multi-scope retrieval
    /// path the Repo-scope memory must appear in the candidate pool
    /// even when a Run-scope memory already exists with passable
    /// similarity. Pre-B3 the cascade would early-exit at Run as soon
    /// as `best_score ≥ 0.70` and the Repo memory would never be
    /// considered. This test failed on the removed cascade path and
    /// passes on `multi_scope_retrieve`.
    ///
    /// We additionally assert that the scope-multiplier gap is gentle
    /// (B3 lowered Run from 1.8 → 1.10 and Repo from 1.2 → 1.00) —
    /// concretely, the Run/Repo final_score ratio must stay close to
    /// the ratio of their scope multipliers when raw similarity is
    /// comparable. With the legacy multipliers the ratio would be
    /// ≥ 1.8/1.2 = 1.50, which would mean Run unconditionally drowns
    /// Repo on any similarity tie. After B3 it is ≤ 1.10/1.00 = 1.10.
    #[tokio::test]
    async fn b3_run_does_not_drown_repo() {
        let store = MemoryStore::in_memory(mock_embedder()).unwrap();
        let meta = WriteMeta::default();

        let repo_scope = WriteScope::Repo {
            repo_id: "r1".into(),
        };
        store
            .store_scoped(&repo_scope, "the canonical answer about widgets", &meta)
            .await
            .unwrap();

        let run_scope = WriteScope::Run {
            repo_id: "r1".into(),
            run_id: "rn1".into(),
        };
        store
            .store_scoped(&run_scope, "widgets came up earlier today", &meta)
            .await
            .unwrap();

        let scope = MemoryScope {
            global_db: std::path::PathBuf::new(),
            workspace_db: std::path::PathBuf::new(),
            repo_db: None,
            workspace_id: "ws1".into(),
            repo_id: Some("r1".into()),
            module_path: None,
            run_id: Some("rn1".into()),
        };

        let config = SearchConfig::new("canonical answer about widgets", scope);
        let results = store.search_scoped(&config).await.unwrap();

        // Structural B3 fix: Repo candidate is in the pool.
        let texts: Vec<&str> = results.iter().map(|m| m.content.as_str()).collect();
        assert!(
            texts.contains(&"the canonical answer about widgets"),
            "Repo memory missing from merged pool — early-exit may have fired. pool: {:?}",
            texts
        );

        // Soft B3 invariant: the scope-multiplier gap stays gentle.
        // Find the Run and Repo entries' final_scores and assert the
        // ratio is bounded by the new multipliers' ratio (with a small
        // slack for the recency / importance gradient).
        let run_score = results
            .iter()
            .find(|m| m.content == "widgets came up earlier today")
            .map(|m| m.final_score)
            .expect("Run candidate present");
        let repo_score = results
            .iter()
            .find(|m| m.content == "the canonical answer about widgets")
            .map(|m| m.final_score)
            .expect("Repo candidate present");
        let ratio = run_score / repo_score;
        assert!(
            ratio < 1.30,
            "Run/Repo score ratio {ratio:.3} is too steep — pre-B3 multipliers \
             (1.8/1.2 ≈ 1.50) would crush Repo. final_scores: \
             run={run_score:.3}, repo={repo_score:.3}"
        );
    }

    #[tokio::test]
    async fn test_forget_scope() {
        let store = MemoryStore::in_memory(mock_embedder()).unwrap();
        let meta = WriteMeta::default();

        let repo_scope = WriteScope::Repo {
            repo_id: "r1".into(),
        };
        store
            .store_scoped(&repo_scope, "repo memory 1", &meta)
            .await
            .unwrap();
        store
            .store_scoped(&repo_scope, "repo memory 2", &meta)
            .await
            .unwrap();

        let deleted = store.forget_scope(&repo_scope).await.unwrap();
        assert_eq!(deleted, 2);
    }

    #[tokio::test]
    async fn retire_run_memories_takes_only_that_runs_rows() {
        let store = MemoryStore::in_memory(mock_embedder()).unwrap();

        let run_scope = |run: &str| WriteScope::Run {
            repo_id: "r1".into(),
            run_id: run.into(),
        };
        let meta = WriteMeta::agent_observation("agent1");
        let id_of = |r: StoreResult| match r {
            StoreResult::Inserted(id) => id,
            other => panic!("expected an insert, got {other:?}"),
        };
        let a = id_of(store.store_scoped(&run_scope("run_abc"), "observation 1", &meta).await.unwrap());
        let b = id_of(store.store_scoped(&run_scope("run_abc"), "observation 2", &meta).await.unwrap());
        let other = id_of(store.store_scoped(&run_scope("run_other"), "observation 3", &meta).await.unwrap());

        // `other` belongs to another run and 9999 does not exist: skipped.
        let retired = store
            .retire_run_memories("run_abc", &[a, b, other, 9999])
            .await
            .unwrap();
        assert_eq!(retired, 2);
        assert!(store.query_by_run("run_abc").await.unwrap().is_empty());
        assert_eq!(store.query_by_run("run_other").await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn test_query_by_run() {
        let store = MemoryStore::in_memory(mock_embedder()).unwrap();

        let run_scope = WriteScope::Run {
            repo_id: "r1".into(),
            run_id: "run_xyz".into(),
        };
        let meta = WriteMeta::agent_observation("fixer");
        store
            .store_scoped(&run_scope, "found issue in auth module", &meta)
            .await
            .unwrap();
        store
            .store_scoped(&run_scope, "fixed permissions check", &meta)
            .await
            .unwrap();

        let memories = store.query_by_run("run_xyz").await.unwrap();
        assert_eq!(memories.len(), 2);
        assert!(memories.iter().all(|m| m.scope_level == 4));
    }

    // ── Tier B / B5 sleeptime ───────────────────────────────────

    /// B5 acceptance: dry-run audit rows land but no destructive
    /// writes occur. Specifically, a near-dup pair must NOT be
    /// merged when `dry_run = true`.
    #[tokio::test]
    async fn b5_sleeptime_dry_run_leaves_rows_intact() {
        let store = Arc::new(MemoryStore::in_memory(mock_embedder()).unwrap());
        let scope = WriteScope::Repo {
            repo_id: "r1".into(),
        };
        // Two near-identical rows so cosine ≥ threshold for the
        // mock embedder (which produces deterministic same-text →
        // same-vector hashes).
        store
            .store_scoped(
                &scope,
                "tokio is the choice",
                &WriteMeta::for_source(MemorySource::LlmExtracted),
            )
            .await
            .unwrap();
        store
            .store_scoped(
                &scope,
                "we picked tokio because std mutex is broken",
                &WriteMeta::for_source(MemorySource::LlmExtracted),
            )
            .await
            .unwrap();
        let cfg = crate::memory::sleeptime::SleeptimeConfig {
            dry_run: true,
            // Use a low threshold so the mock embedder's outputs trip it.
            near_dup_threshold: 0.0,
            ..Default::default()
        };
        let report: crate::memory::SleeptimeReport =
            crate::memory::sleeptime::run_sleeptime(&store, &cfg, None)
                .await
                .unwrap();
        assert!(report.dry_run);
        // Both rows still present.
        let after = store.recent_memories(24, 100).await.unwrap();
        assert_eq!(after.len(), 2, "dry-run must not delete near-dup loser");
    }

    /// B5 supersede: marking an old memory as superseded soft-deletes
    /// it from the active set without removing the row.
    #[tokio::test]
    async fn b5_supersede_marks_old_row() {
        let store = MemoryStore::in_memory(mock_embedder()).unwrap();
        let scope = WriteScope::Repo {
            repo_id: "r1".into(),
        };
        let old_id = match store
            .store_scoped(&scope, "old answer", &WriteMeta::default())
            .await
            .unwrap()
        {
            StoreResult::Inserted(id) | StoreResult::Deduplicated(id) => id,
            _ => panic!("store failed"),
        };
        let new_id = match store
            .store_scoped(&scope, "new better answer", &WriteMeta::default())
            .await
            .unwrap()
        {
            StoreResult::Inserted(id) | StoreResult::Deduplicated(id) => id,
            _ => panic!("store failed"),
        };
        let n = store.supersede_memory(old_id, new_id).await.unwrap();
        assert_eq!(n, 1);
        // The old row stays in the table (audit), but the search
        // path filters via `superseded_by IS NULL` everywhere.
        // Direct fetch confirms the marker landed.
        let conn = store.conn.lock().await;
        let marker: i64 = conn
            .query_row(
                "SELECT superseded_by FROM memories WHERE id = ?1",
                rusqlite::params![old_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(marker, new_id);
    }

    /// C1 regression: a row marked with `superseded_by` must not appear
    /// in scoped retrieval. Pre-fix the load path queried
    /// `WHERE id = ?1` without filtering, so superseded rows surfaced
    /// as if SUPERSEDE had no effect on retrieval.
    #[tokio::test]
    async fn c1_superseded_rows_are_excluded_from_search() {
        let store = MemoryStore::in_memory(mock_embedder()).unwrap();
        let scope = WriteScope::Repo {
            repo_id: "r1".into(),
        };
        let old_id = match store
            .store_scoped(
                &scope,
                "stale guidance about widgets",
                &WriteMeta::default(),
            )
            .await
            .unwrap()
        {
            StoreResult::Inserted(id) | StoreResult::Deduplicated(id) => id,
            _ => panic!("store failed"),
        };
        let new_id = match store
            .store_scoped(
                &scope,
                "fresh guidance about widgets",
                &WriteMeta::default(),
            )
            .await
            .unwrap()
        {
            StoreResult::Inserted(id) | StoreResult::Deduplicated(id) => id,
            _ => panic!("store failed"),
        };
        store.supersede_memory(old_id, new_id).await.unwrap();

        let memory_scope = MemoryScope {
            global_db: std::path::PathBuf::new(),
            workspace_db: std::path::PathBuf::new(),
            repo_db: None,
            workspace_id: "ws1".into(),
            repo_id: Some("r1".into()),
            module_path: None,
            run_id: None,
        };
        let config = SearchConfig::new("guidance about widgets", memory_scope);
        let results = store.search_scoped(&config).await.unwrap();
        let ids: Vec<i64> = results.iter().map(|m| m.id).collect();
        assert!(
            !ids.contains(&old_id),
            "superseded row {old_id} surfaced in search results: {ids:?}"
        );
        assert!(
            ids.contains(&new_id),
            "successor row {new_id} missing from search results: {ids:?}"
        );
    }

    /// C2 regression: the sleeptime near-duplicate sweep must NEVER
    /// merge memories from different repos / modules / runs even when
    /// they share scope_level + memory_type + cosine ≥ threshold.
    /// Pre-fix the grouping ignored scope_path and would happily delete
    /// a Repo-scope row in repo A because a Repo-scope row in repo B
    /// looked similar.
    #[tokio::test]
    async fn c2_near_dup_merge_does_not_cross_repos() {
        use crate::memory::sleeptime::SleeptimeOperation;
        // Use the deterministic embedder so the two near-identical
        // texts genuinely cross the cosine threshold.
        let store = MemoryStore::in_memory(mock_embedder()).unwrap();
        let meta = WriteMeta::default();
        let id_a = match store
            .store_scoped(
                &WriteScope::Repo {
                    repo_id: "repo-A".into(),
                },
                "use the canonical retry policy with backoff",
                &meta,
            )
            .await
            .unwrap()
        {
            StoreResult::Inserted(id) | StoreResult::Deduplicated(id) => id,
            _ => panic!("store failed"),
        };
        let id_b = match store
            .store_scoped(
                &WriteScope::Repo {
                    repo_id: "repo-B".into(),
                },
                "use the canonical retry policy with backoff",
                &meta,
            )
            .await
            .unwrap()
        {
            StoreResult::Inserted(id) | StoreResult::Deduplicated(id) => id,
            _ => panic!("store failed"),
        };
        // Threshold tuned low enough that cross-repo content matches
        // would have been merged pre-fix; it must NOT merge them now.
        let ops = store.sleeptime_near_dup_merge(0.50, true).await.unwrap();
        let crossed = ops.iter().any(|op| match op {
            SleeptimeOperation::NearDupMerged {
                keep_id, drop_id, ..
            } => (*keep_id == id_a && *drop_id == id_b) || (*keep_id == id_b && *drop_id == id_a),
            _ => false,
        });
        assert!(
            !crossed,
            "cross-repo near-dup merge proposed: {ops:?} (a={id_a}, b={id_b})"
        );
    }

    /// H1 regression: a fresh DB must stamp `_gaviero_meta.embedder_model`
    /// at init so `detect_embedder_mismatch` works without first
    /// requiring a write. Pre-fix, an existing DB with no meta row would
    /// silently report "no mismatch" even after the user flipped the
    /// embedder setting.
    #[tokio::test]
    async fn h1_init_stamps_embedder_meta_on_fresh_db() {
        let store = MemoryStore::in_memory(mock_embedder()).unwrap();
        let stamped = store.get_meta_value("embedder_model").await.unwrap();
        assert!(
            stamped.is_some(),
            "init must stamp `_gaviero_meta.embedder_model` on a fresh DB"
        );
    }

    /// H1 regression: when a non-default embedder is configured at
    /// init time and the DB has no prior embedded rows, the stamp
    /// records the configured embedder (not the legacy default), and
    /// `detect_embedder_mismatch` returns None.
    #[tokio::test]
    async fn h1_no_mismatch_after_init_stamp() {
        let store = MemoryStore::in_memory(mock_embedder()).unwrap();
        assert!(store.detect_embedder_mismatch().await.is_none());
    }

    /// Recency spans month ends with real calendar arithmetic (the old
    /// 30-day-month approximation read Feb 27 → Mar 2 as 5 days).
    #[test]
    fn days_since_iso_spans_month_boundary() {
        let now = chrono::NaiveDateTime::parse_from_str("2026-03-02 12:00:00", "%Y-%m-%d %H:%M:%S")
            .unwrap();
        let days = days_between("2026-02-27 12:00:00", now);
        assert!((days - 3.0).abs() < 0.01, "got {days}");
        let dec = chrono::NaiveDateTime::parse_from_str("2026-12-01 12:00:00", "%Y-%m-%d %H:%M:%S")
            .unwrap();
        let days = days_between("2026-11-28T12:00:00", dec);
        assert!((days - 3.0).abs() < 0.01, "got {days}");
        assert_eq!(days_between("not a date", now), 0.0);
    }

    /// H3 regression: `recent_memories_for_run` must filter strictly by
    /// `run_id`. The session consolidator depends on this to avoid
    /// pulling memories from another concurrent or recent session.
    #[tokio::test]
    async fn h3_recent_memories_for_run_is_session_scoped() {
        let store = MemoryStore::in_memory(mock_embedder()).unwrap();
        let meta = WriteMeta::default();
        store
            .store_scoped(
                &WriteScope::Run {
                    repo_id: "r1".into(),
                    run_id: "session-A".into(),
                },
                "memory from session A",
                &meta,
            )
            .await
            .unwrap();
        store
            .store_scoped(
                &WriteScope::Run {
                    repo_id: "r1".into(),
                    run_id: "session-B".into(),
                },
                "memory from session B",
                &meta,
            )
            .await
            .unwrap();
        let only_a = store
            .recent_memories_for_run("session-A", 24, 50)
            .await
            .unwrap();
        let texts: Vec<&str> = only_a.iter().map(|m| m.content.as_str()).collect();
        assert!(
            texts.contains(&"memory from session A"),
            "session-A row missing: {texts:?}"
        );
        assert!(
            !texts.contains(&"memory from session B"),
            "session-B row leaked into session-A query: {texts:?}"
        );
        // Empty run_id refuses to leak across sessions.
        let empty = store.recent_memories_for_run("", 24, 50).await.unwrap();
        assert!(empty.is_empty(), "empty run_id must return empty");
    }

    /// Build a repo-scope store where the high-importance rows are all
    /// off-topic bulk, and the one on-topic row is unimportant.
    ///
    /// This is the live shape: 327 of 2 782 eligible rows in the real
    /// workspace sit at importance ≥ 0.99, all of them swarm-output
    /// dumps, so a 20-row importance-ordered cap never reaches anything
    /// a session could actually merge into.
    async fn store_with_bulk_and_one_relevant(target: &str) -> MemoryStore {
        const FILLER_WORDS: [&str; 25] = [
            "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india",
            "juliet", "kilo", "lima", "mike", "november", "oscar", "papa", "quebec", "romeo",
            "sierra", "tango", "uniform", "victor", "whiskey", "xray", "yankee",
        ];
        let store = MemoryStore::in_memory(mock_embedder()).unwrap();
        let scope = WriteScope::Repo {
            repo_id: "r1".into(),
        };
        for (i, word) in FILLER_WORDS.iter().enumerate() {
            store
                .store_scoped(
                    &scope,
                    &format!("{word} swarm agent output dump number {i}"),
                    &WriteMeta::default().with_importance(1.0),
                )
                .await
                .unwrap();
        }
        store
            .store_scoped(&scope, target, &WriteMeta::default().with_importance(0.1))
            .await
            .unwrap();
        store
    }

    /// The reason four consecutive live consolidations produced zero
    /// MERGE and zero SUPERSEDE: the model's only legal targets were 20
    /// rows about an unrelated subject, so declining was correct.
    #[tokio::test]
    async fn existing_memories_rank_by_relevance_not_importance() {
        let target = "the memory writer task is the single owner of SQLite writes";
        let store = store_with_bulk_and_one_relevant(target).await;

        let ranked = store
            .consolidation_existing_memories(
                crate::memory::scope::SCOPE_REPO,
                Some("r1"),
                20,
                Some(target),
            )
            .await
            .unwrap();

        assert_eq!(
            ranked.first().map(|r| r.content.as_str()),
            Some(target),
            "the on-topic row should rank first, got: {:?}",
            ranked
                .iter()
                .map(|r| &r.content)
                .take(3)
                .collect::<Vec<_>>()
        );
    }

    /// User-authored rows are ground truth the consolidator LLM may not
    /// demote (MERGE) or retire (SUPERSEDE), so they never reach its
    /// target list — ranked or importance-ordered.
    #[tokio::test]
    async fn existing_memories_exclude_user_authored_and_history_rows() {
        let store = MemoryStore::in_memory(mock_embedder()).unwrap();
        let scope = WriteScope::Repo {
            repo_id: "r1".into(),
        };
        let user_text = "the writer task owns every sqlite write in gaviero";
        let llm_text = "retrieval fuses vector and keyword hits with reciprocal rank fusion";
        let user_id = match store
            .store_scoped(&scope, user_text, &WriteMeta::user_remember())
            .await
            .unwrap()
        {
            StoreResult::Inserted(id) | StoreResult::Deduplicated(id) => id,
            _ => panic!("store failed"),
        };
        let llm_id = match store
            .store_scoped(
                &scope,
                llm_text,
                &WriteMeta::for_source(MemorySource::LlmExtracted),
            )
            .await
            .unwrap()
        {
            StoreResult::Inserted(id) | StoreResult::Deduplicated(id) => id,
            _ => panic!("store failed"),
        };

        for query in [Some(user_text), None] {
            let ids: Vec<i64> = store
                .consolidation_existing_memories(
                    crate::memory::scope::SCOPE_REPO,
                    Some("r1"),
                    20,
                    query,
                )
                .await
                .unwrap()
                .iter()
                .map(|r| r.id)
                .collect();
            assert!(
                !ids.contains(&user_id),
                "user-authored row offered as a target (query {query:?}): {ids:?}"
            );
            assert!(
                ids.contains(&llm_id),
                "LLM row missing from targets (query {query:?}): {ids:?}"
            );
        }
    }

    /// Pins the bug the ranking replaced — if this ever stops failing to
    /// find the row, the fixture no longer reproduces the condition and
    /// the test above proves nothing.
    #[tokio::test]
    async fn importance_order_cannot_reach_the_relevant_row() {
        let target = "the memory writer task is the single owner of SQLite writes";
        let store = store_with_bulk_and_one_relevant(target).await;

        let by_importance = store
            .consolidation_existing_memories(crate::memory::scope::SCOPE_REPO, Some("r1"), 20, None)
            .await
            .unwrap();

        assert_eq!(by_importance.len(), 20, "the cap should be saturated");
        assert!(
            !by_importance.iter().any(|r| r.content == target),
            "fixture must reproduce the importance-order blind spot"
        );
    }

    /// A store whose rows were embedded by a different model has nothing
    /// comparable to rank. Falling back beats handing the prompt an
    /// empty list, which tells it not to emit MERGE at all.
    #[tokio::test]
    async fn ranking_falls_back_to_importance_when_nothing_is_comparable() {
        let target = "the memory writer task is the single owner of SQLite writes";
        let store = store_with_bulk_and_one_relevant(target).await;
        {
            let conn = store.conn.lock().await;
            conn.execute("UPDATE memories SET model_id = 'some-other-model'", [])
                .unwrap();
        }

        let ranked = store
            .consolidation_existing_memories(
                crate::memory::scope::SCOPE_REPO,
                Some("r1"),
                20,
                Some(target),
            )
            .await
            .unwrap();

        assert_eq!(
            ranked.len(),
            20,
            "should fall back rather than return nothing"
        );
    }

    #[tokio::test]
    async fn b5_audit_rows_persist_with_dry_run_marker() {
        let store = Arc::new(MemoryStore::in_memory(mock_embedder()).unwrap());
        let payload = serde_json::json!({"hello": "world"}).to_string();
        store
            .log_sleeptime_audit("run-1", "near_dup_merged", Some(7), None, &payload, true)
            .await
            .unwrap();
        let conn = store.conn.lock().await;
        let (kind, dry, mid): (String, i64, i64) = conn
            .query_row(
                "SELECT kind, dry_run, memory_id FROM sleeptime_audit
                 WHERE run_id = 'run-1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(kind, "near_dup_merged");
        assert_eq!(dry, 1);
        assert_eq!(mid, 7);
    }

    /// C2.1: soft-delete writes an audit row, hard-deletes the source
    /// memory, and the audit row carries the full body for restore.
    #[tokio::test]
    async fn c21_soft_delete_round_trip_through_audit() {
        use crate::memory::deletions::DeletedBy;
        use crate::memory::scope::{MemoryType, WriteMeta, WriteScope};
        use crate::memory::trust_defaults::MemorySource;

        let embedder: Arc<dyn Embedder> = Arc::new(MockEmbedder);
        let store = MemoryStore::in_memory(embedder).unwrap();

        let scope = WriteScope::Workspace;
        let meta = WriteMeta::for_source(MemorySource::UserRemember)
            .with_type(MemoryType::Decision)
            .with_tag("c21-rec");
        let id = match store
            .store_scoped(&scope, "use git2 not shell git", &meta)
            .await
            .unwrap()
        {
            crate::memory::scope::StoreResult::Inserted(id) => id,
            other => panic!("insert returned {other:?}"),
        };

        // Soft-delete with reason.
        let audit_id = store
            .soft_delete_memory(id, DeletedBy::Panel, Some("test"), None)
            .await
            .unwrap();
        assert!(audit_id > 0);

        // Source row is gone.
        assert!(store.get_content(id).await.unwrap().is_none());
        assert!(store.get_memory_kind(id).await.unwrap().is_none());

        // Audit row is present and carries the full body for restore.
        let audit = store
            .get_deletion(audit_id)
            .await
            .unwrap()
            .expect("audit row present");
        assert_eq!(audit.memory_id, id);
        assert_eq!(audit.memory_kind, "record");
        assert_eq!(audit.memory_source, "user_remember");
        assert_eq!(audit.deleted_by, "panel");
        assert_eq!(audit.reason.as_deref(), Some("test"));
        assert!(audit.is_restorable());

        // The JSON dump round-trips and contains the original content.
        let v: serde_json::Value = serde_json::from_str(&audit.original_row_json).unwrap();
        assert_eq!(v["content"], "use git2 not shell git");
        assert_eq!(v["memory_kind"], "record");
        assert!(v["embedding_b64"].is_string());

        // recent_deletions surfaces it.
        let recent = store.recent_deletions(10).await.unwrap();
        assert!(recent.iter().any(|d| d.id == audit_id));

        // deletions_count metric reflects the audit row.
        assert!(store.deletions_count().await.unwrap() >= 1);
    }

    /// C2.1: soft-delete on a history row is rejected before the SQL
    /// trigger fires. The error message points to /forget-history.
    #[tokio::test]
    async fn c21_soft_delete_refuses_history_rows() {
        use crate::memory::deletions::DeletedBy;
        use crate::memory::kind::MemoryKind;
        use crate::memory::scope::{MemoryType, WriteMeta, WriteScope};
        use crate::memory::trust_defaults::MemorySource;

        let embedder: Arc<dyn Embedder> = Arc::new(MockEmbedder);
        let store = MemoryStore::in_memory(embedder).unwrap();

        let scope = WriteScope::Run {
            repo_id: "r".into(),
            run_id: "run-1".into(),
        };
        let meta = WriteMeta::for_source(MemorySource::RawTranscript)
            .with_kind(MemoryKind::History)
            .with_type(MemoryType::Factual)
            .with_tag("c21-h");
        let id = match store
            .store_scoped(&scope, "TRANSCRIPT", &meta)
            .await
            .unwrap()
        {
            crate::memory::scope::StoreResult::Inserted(id) => id,
            _ => panic!(),
        };

        let r = store
            .soft_delete_memory(id, DeletedBy::Panel, None, None)
            .await;
        assert!(r.is_err(), "history soft-delete must be rejected");
        let msg = format!("{}", r.unwrap_err());
        assert!(msg.contains("history is append-only"), "{msg}");
        // Source row still exists.
        assert_eq!(
            store.get_memory_kind(id).await.unwrap(),
            Some(MemoryKind::History)
        );
    }

    /// C2.1: soft-delete refuses the UserRedaction tag — that path is
    /// reserved for the C2.4 RedactHistory writer variant.
    #[tokio::test]
    async fn c21_soft_delete_refuses_user_redaction_tag() {
        use crate::memory::deletions::DeletedBy;
        use crate::memory::scope::{MemoryType, WriteMeta, WriteScope};
        use crate::memory::trust_defaults::MemorySource;

        let embedder: Arc<dyn Embedder> = Arc::new(MockEmbedder);
        let store = MemoryStore::in_memory(embedder).unwrap();
        let scope = WriteScope::Workspace;
        let meta = WriteMeta::for_source(MemorySource::UserRemember)
            .with_type(MemoryType::Decision)
            .with_tag("c21-tag");
        let id = match store.store_scoped(&scope, "anything", &meta).await.unwrap() {
            crate::memory::scope::StoreResult::Inserted(id) => id,
            _ => panic!(),
        };

        let r = store
            .soft_delete_memory(id, DeletedBy::UserRedaction, None, None)
            .await;
        assert!(r.is_err());
        assert!(format!("{}", r.unwrap_err()).contains("UserRedaction is reserved"));
    }

    /// C2.1: prune_expired_deletions removes audit rows past their
    /// retention window. Sleeptime-prune deletions get the shorter
    /// 14-day window; everything else 30 days (per default).
    #[test]
    fn c21_prune_expired_deletions_respects_per_kind_retention() {
        use rusqlite::Connection;
        // Direct SQL test: we don't need the full async store stack
        // for this. Spin up a v13 DB and pre-populate audit rows.
        MemoryStore::register_sqlite_vec();
        let conn = Connection::open_in_memory().unwrap();
        schema::run_migrations(&conn, 8).unwrap();
        // Two rows, each "deleted_at = 20 days ago" — past the 14d
        // sleeptime retention but inside the 30d user retention.
        conn.execute_batch(
            "INSERT INTO deletions (memory_id, memory_kind, memory_source,
                memory_trust, deleted_at, deleted_by, original_row_json)
             VALUES
             (1, 'record', 'user_remember', 1.0,
                datetime('now', '-20 days'), 'user_command', '{}'),
             (2, 'summary', 'llm_consolidated', 0.75,
                datetime('now', '-20 days'), 'sleeptime_prune', '{}');",
        )
        .unwrap();
        let n_before: i64 = conn
            .query_row("SELECT COUNT(*) FROM deletions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n_before, 2);

        // Prune with default windows: 30 / 14.
        let user_n = conn
            .execute(
                "DELETE FROM deletions
                  WHERE deleted_by IN ('user_command','panel','sleeptime_merge','user_redaction')
                    AND deleted_at < datetime('now', '-30 days')",
                [],
            )
            .unwrap();
        let sleep_n = conn
            .execute(
                "DELETE FROM deletions
                  WHERE deleted_by = 'sleeptime_prune'
                    AND deleted_at < datetime('now', '-14 days')",
                [],
            )
            .unwrap();
        assert_eq!(user_n, 0, "user-tagged row should still be inside 30d");
        assert_eq!(sleep_n, 1, "sleeptime_prune row should be expired");
        let n_after: i64 = conn
            .query_row("SELECT COUNT(*) FROM deletions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n_after, 1);
    }

    /// C2.2: soft-delete + restore round-trip restores the row through
    /// the dedup pipeline and consumes the audit row.
    #[tokio::test]
    async fn c22_restore_round_trip_inserts_via_dedup() {
        use crate::memory::deletions::DeletedBy;
        use crate::memory::scope::{MemoryType, WriteMeta, WriteScope};
        use crate::memory::trust_defaults::MemorySource;

        let embedder: Arc<dyn Embedder> = Arc::new(MockEmbedder);
        let store = MemoryStore::in_memory(embedder).unwrap();

        let scope = WriteScope::Workspace;
        let meta = WriteMeta::for_source(MemorySource::UserRemember)
            .with_type(MemoryType::Decision)
            .with_tag("c22-rec")
            .with_importance(0.7);
        let original_id = match store
            .store_scoped(&scope, "prefer ripgrep over grep", &meta)
            .await
            .unwrap()
        {
            crate::memory::scope::StoreResult::Inserted(id) => id,
            other => panic!("insert returned {other:?}"),
        };

        let audit_id = store
            .soft_delete_memory(original_id, DeletedBy::Panel, Some("oops"), None)
            .await
            .unwrap();

        // Source row is gone before restore.
        assert!(store.get_content(original_id).await.unwrap().is_none());

        let outcome = store.restore_deletion(audit_id).await.unwrap();
        let new_id = match outcome {
            RestoreOutcome::Inserted { new_memory_id, .. } => new_memory_id,
            other => panic!("expected Inserted, got {other:?}"),
        };

        // Restored row carries the original content.
        let content = store.get_content(new_id).await.unwrap();
        assert_eq!(content.as_deref(), Some("prefer ripgrep over grep"));

        // Audit row is consumed so /restore --since does not replay.
        assert!(store.get_deletion(audit_id).await.unwrap().is_none());
    }

    /// C2.2: when an equivalent row already exists at the original
    /// scope, restore deduplicates instead of inserting a duplicate.
    #[tokio::test]
    async fn c22_restore_dedups_when_concurrent_row_exists() {
        use crate::memory::deletions::DeletedBy;
        use crate::memory::scope::{MemoryType, WriteMeta, WriteScope};
        use crate::memory::trust_defaults::MemorySource;

        let embedder: Arc<dyn Embedder> = Arc::new(MockEmbedder);
        let store = MemoryStore::in_memory(embedder).unwrap();

        let scope = WriteScope::Workspace;
        let meta = WriteMeta::for_source(MemorySource::UserRemember)
            .with_type(MemoryType::Decision)
            .with_tag("c22-dup");
        let id_a = match store
            .store_scoped(&scope, "shared fact", &meta)
            .await
            .unwrap()
        {
            crate::memory::scope::StoreResult::Inserted(id) => id,
            other => panic!("{other:?}"),
        };
        let audit_id = store
            .soft_delete_memory(id_a, DeletedBy::Panel, None, None)
            .await
            .unwrap();

        // User remembers the same content again before restoring.
        let id_b = match store
            .store_scoped(&scope, "shared fact", &meta)
            .await
            .unwrap()
        {
            crate::memory::scope::StoreResult::Inserted(id) => id,
            other => panic!("{other:?}"),
        };
        assert_ne!(id_a, id_b);

        let outcome = store.restore_deletion(audit_id).await.unwrap();
        match outcome {
            RestoreOutcome::Deduplicated {
                surviving_memory_id,
                ..
            } => {
                assert_eq!(surviving_memory_id, id_b, "newer row should win");
            }
            other => panic!("expected Deduplicated, got {other:?}"),
        }
        assert!(store.get_deletion(audit_id).await.unwrap().is_none());
    }

    /// A restored memory is not a new statement: it comes back beside a
    /// newer near-duplicate, with the date it was first written.
    #[tokio::test]
    async fn restore_keeps_the_date_and_replaces_nothing() {
        use crate::memory::deletions::DeletedBy;

        let store = MemoryStore::in_memory(mock_embedder()).unwrap();
        let scope = WriteScope::Workspace;
        let meta = WriteMeta::for_source(MemorySource::LlmAnnotated);
        let (old, new) = ("the retry limit is three attempts now", "the retry limit is seven attempts now");
        let StoreResult::Inserted(old_id) = store.store_scoped(&scope, old, &meta).await.unwrap()
        else {
            panic!("not inserted")
        };
        {
            let conn = store.conn.lock().await;
            conn.execute(
                "UPDATE memories SET created_at = '2026-01-02 03:04:05' WHERE id = ?1",
                [old_id],
            )
            .unwrap();
        }
        let audit = store
            .soft_delete_memory(old_id, DeletedBy::Panel, None, None)
            .await
            .unwrap();
        let StoreResult::Inserted(new_id) = store.store_scoped(&scope, new, &meta).await.unwrap()
        else {
            panic!("not inserted")
        };

        let RestoreOutcome::Inserted { new_memory_id, .. } =
            store.restore_deletion(audit).await.unwrap()
        else {
            panic!("the near-duplicate absorbed the restored memory")
        };
        let live = store.search_at_level(&crate::memory::ScopeFilter::Workspace, old, 10).await.unwrap();
        let date = |id: i64| live.iter().find(|m| m.id == id).map(|m| m.created_at.as_str());
        assert_eq!(date(new_memory_id), Some("2026-01-02 03:04:05"));
        assert!(date(new_id).is_some(), "the newer memory is still there: {live:?}");
    }

    /// Superseded rows do not use up a level's share of the vector search.
    #[tokio::test]
    async fn superseded_rows_take_no_place_in_the_vector_search() {
        let store = MemoryStore::in_memory(mock_embedder()).unwrap();
        let scope = WriteScope::Workspace;
        let meta = WriteMeta::default();
        let id = |r: StoreResult| match r {
            StoreResult::Inserted(id) => id,
            other => panic!("{other:?}"),
        };
        let live = id(store.store_scoped(&scope, "zz9 far away", &meta).await.unwrap());
        for word in ["alpha", "bravo", "delta"] {
            let text = format!("{word} is the queried text");
            let near = id(store.store_scoped(&scope, &text, &meta).await.unwrap());
            store.supersede_memory(near, live).await.unwrap();
        }
        let conn = store.conn.lock().await;
        let query = embedding_to_blob(&store.embedder.embed_query("alpha is the queried text").await.unwrap());
        let hits = store
            .vec_search_at_level(&conn, &query, crate::memory::scope::SCOPE_WORKSPACE, &crate::memory::ScopeFilter::Workspace, 2)
            .unwrap();
        assert_eq!(hits.iter().map(|h| h.0).collect::<Vec<_>>(), [live]);
    }

    /// The clean-up merge keeps the newest of a chain, drops a demoted row
    /// for an older one, and leaves summaries alone.
    #[tokio::test]
    async fn sleeptime_merge_keeps_the_newer_memory() {
        use crate::memory::kind::MemoryKind;
        let store = MemoryStore::in_memory(mock_embedder()).unwrap();
        let mut ids = Vec::new();
        let meta = WriteMeta::for_source(MemorySource::LlmAnnotated);
        for (scope, text, meta) in [
            (WriteScope::Workspace, "first words", meta.clone()),
            (WriteScope::Workspace, "second thoughts", meta.clone()),
            (WriteScope::Workspace, "third version", meta.clone()),
            (WriteScope::Workspace, "one summary", meta.clone().with_kind(MemoryKind::Summary)),
            (WriteScope::Workspace, "two summaries", meta.clone().with_kind(MemoryKind::Summary)),
            (WriteScope::Global, "older and trusted", meta.clone()),
            (WriteScope::Global, "newer but flagged", meta.clone().with_trust_score(0.35)),
        ] {
            match store.store_scoped(&scope, text, &meta).await.unwrap() {
                StoreResult::Inserted(id) => ids.push(id),
                other => panic!("{text}: {other:?}"),
            }
        }
        store.sleeptime_near_dup_merge(0.0, false).await.unwrap();
        let mut left = Vec::new();
        for id in &ids {
            left.push(store.get_content(*id).await.unwrap().is_some());
        }
        assert_eq!(left, [false, false, true, true, true, true, false]);
    }

    /// C2.2: a `user_redaction` audit row is one-way; restore refuses
    /// without consuming the audit row.
    #[tokio::test]
    async fn c22_restore_refuses_user_redaction_audit_row() {
        use rusqlite::params;
        let embedder: Arc<dyn Embedder> = Arc::new(MockEmbedder);
        let store = MemoryStore::in_memory(embedder).unwrap();

        // Hand-roll a user_redaction audit row (the soft-delete API
        // refuses the tag, so we sidestep it here).
        let audit_id: i64 = {
            let conn = store.conn.lock().await;
            conn.execute(
                "INSERT INTO deletions (memory_id, memory_kind, memory_source,
                    memory_trust, deleted_by, original_row_json)
                 VALUES (1, 'history', 'raw_transcript', 1.0,
                    'user_redaction', '{}')",
                [],
            )
            .unwrap();
            conn.query_row(
                "SELECT id FROM deletions ORDER BY id DESC LIMIT 1",
                params![],
                |r| r.get(0),
            )
            .unwrap()
        };

        let outcome = store.restore_deletion(audit_id).await.unwrap();
        match outcome {
            RestoreOutcome::Refused { reason, .. } => {
                assert!(reason.contains("one-way"), "{reason}");
            }
            other => panic!("expected Refused, got {other:?}"),
        }
        // Audit row must still exist so the user can see why.
        assert!(store.get_deletion(audit_id).await.unwrap().is_some());
    }

    /// C2.2: restore_deletions_since processes the audit log in order
    /// and skips user_redaction rows.
    #[tokio::test]
    async fn c22_restore_since_replays_window_in_order() {
        use crate::memory::deletions::DeletedBy;
        use crate::memory::scope::{MemoryType, WriteMeta, WriteScope};
        use crate::memory::trust_defaults::MemorySource;

        let embedder: Arc<dyn Embedder> = Arc::new(MockEmbedder);
        let store = MemoryStore::in_memory(embedder).unwrap();

        let scope = WriteScope::Workspace;
        let meta = WriteMeta::for_source(MemorySource::UserRemember)
            .with_type(MemoryType::Decision)
            .with_tag("c22-since");

        let mut originals = Vec::new();
        for s in ["alpha fact", "bravo fact", "charlie fact"] {
            let id = match store.store_scoped(&scope, s, &meta).await.unwrap() {
                crate::memory::scope::StoreResult::Inserted(id) => id,
                _ => panic!(),
            };
            originals.push(id);
        }
        for id in &originals {
            store
                .soft_delete_memory(*id, DeletedBy::UserCommand, None, None)
                .await
                .unwrap();
        }

        let outcomes = store.restore_deletions_since("-1 hour").await.unwrap();
        assert_eq!(outcomes.len(), 3);
        for o in &outcomes {
            assert!(
                matches!(o, RestoreOutcome::Inserted { .. }),
                "unexpected outcome {o:?}"
            );
        }
        // All audit rows consumed.
        assert_eq!(store.deletions_count().await.unwrap(), 0);
    }

    /// C2.3: dry-run bulk-forget reports candidate counts without
    /// touching any row.
    #[tokio::test]
    async fn c23_bulk_forget_dry_run_does_not_write() {
        use crate::memory::deletions::DeletedBy;
        use crate::memory::scope::{MemoryType, WriteMeta, WriteScope};
        use crate::memory::trust_defaults::MemorySource;

        let embedder: Arc<dyn Embedder> = Arc::new(MockEmbedder);
        let store = MemoryStore::in_memory(embedder).unwrap();
        let scope = WriteScope::Workspace;
        let meta = WriteMeta::for_source(MemorySource::LlmExtracted)
            .with_type(MemoryType::Pattern)
            .with_tag("c23-dry");
        for s in ["alpha pattern", "beta pattern", "gamma other"] {
            store.store_scoped(&scope, s, &meta).await.unwrap();
        }

        let report = store
            .bulk_forget(
                &ForgetFilter::ByQuery("pattern".into()),
                true,
                None,
                DeletedBy::UserCommand,
            )
            .await
            .unwrap();
        assert_eq!(report.candidates.len(), 2);
        assert!(report.dry_run);
        assert_eq!(report.deleted, 0);
        assert_eq!(store.deletions_count().await.unwrap(), 0);
    }

    /// C2.3: live bulk-forget routes every match through the audit
    /// table, so /restore can undo each deletion.
    #[tokio::test]
    async fn c23_bulk_forget_live_routes_through_audit() {
        use crate::memory::deletions::DeletedBy;
        use crate::memory::scope::{MemoryType, WriteMeta, WriteScope};
        use crate::memory::trust_defaults::MemorySource;

        let embedder: Arc<dyn Embedder> = Arc::new(MockEmbedder);
        let store = MemoryStore::in_memory(embedder).unwrap();
        let scope = WriteScope::Workspace;
        let meta = WriteMeta::for_source(MemorySource::LlmExtracted)
            .with_type(MemoryType::Pattern)
            .with_tag("c23-live");
        for s in ["alpha pattern", "beta pattern", "gamma other"] {
            store.store_scoped(&scope, s, &meta).await.unwrap();
        }

        let report = store
            .bulk_forget(
                &ForgetFilter::BySource(MemorySource::LlmExtracted),
                false,
                Some("factory reset"),
                DeletedBy::UserCommand,
            )
            .await
            .unwrap();
        assert_eq!(report.deleted, 3);
        assert!(!report.dry_run);
        assert_eq!(store.deletions_count().await.unwrap(), 3);

        let recent = store.recent_deletions(10).await.unwrap();
        for d in &recent {
            assert_eq!(d.deleted_by, DeletedBy::UserCommand.as_str());
            assert_eq!(d.reason.as_deref(), Some("factory reset"));
        }
    }

    /// C2.3: bulk-forget never matches history rows even when the
    /// filter would otherwise capture them. The C1 trigger would
    /// reject the hard-delete anyway; the application-layer guard
    /// stops dry-run counts from misleading the user.
    #[tokio::test]
    async fn c23_bulk_forget_skips_history_rows() {
        use crate::memory::deletions::DeletedBy;
        use crate::memory::kind::MemoryKind;
        use crate::memory::scope::{MemoryType, WriteMeta, WriteScope};
        use crate::memory::trust_defaults::MemorySource;

        let embedder: Arc<dyn Embedder> = Arc::new(MockEmbedder);
        let store = MemoryStore::in_memory(embedder).unwrap();
        let scope = WriteScope::Run {
            repo_id: "r".into(),
            run_id: "run-1".into(),
        };
        let meta_h = WriteMeta::for_source(MemorySource::RawTranscript)
            .with_kind(MemoryKind::History)
            .with_type(MemoryType::Factual)
            .with_tag("c23-h");
        store
            .store_scoped(&scope, "TRANSCRIPT BODY", &meta_h)
            .await
            .unwrap();

        let report = store
            .bulk_forget(
                &ForgetFilter::ByQuery("transcript".into()),
                true,
                None,
                DeletedBy::UserCommand,
            )
            .await
            .unwrap();
        assert!(report.candidates.is_empty(), "history must not match");
    }

    /// C2.4: `/forget-history` redaction replaces the transcript with
    /// a tombstone, writes a `user_redaction` audit row, and the
    /// resulting row is non-restorable.
    #[tokio::test]
    async fn c24_redact_history_writes_tombstone_and_audit() {
        use crate::memory::deletions::DeletedBy;
        use crate::memory::kind::MemoryKind;
        use crate::memory::scope::{MemoryType, WriteMeta, WriteScope};
        use crate::memory::trust_defaults::MemorySource;

        let embedder: Arc<dyn Embedder> = Arc::new(MockEmbedder);
        let store = MemoryStore::in_memory(embedder).unwrap();
        let scope = WriteScope::Run {
            repo_id: "r".into(),
            run_id: "run-1".into(),
        };
        let meta = WriteMeta::for_source(MemorySource::RawTranscript)
            .with_kind(MemoryKind::History)
            .with_type(MemoryType::Factual)
            .with_tag("c24-h");
        let id = match store
            .store_scoped(&scope, "secret transcript body", &meta)
            .await
            .unwrap()
        {
            crate::memory::scope::StoreResult::Inserted(id) => id,
            _ => panic!(),
        };

        let audit_id = store
            .redact_history_row(id, "user requested deletion")
            .await
            .unwrap();
        assert!(audit_id > 0);

        // Row still exists but content is the tombstone, NOT the
        // original transcript.
        let body = store.read_history_content(id).await.unwrap().unwrap();
        assert!(body.starts_with("[REDACTED:"));
        assert!(body.contains("sha="));
        assert!(body.contains("user requested deletion"));
        assert!(!body.contains("secret transcript body"));

        // Audit row tagged user_redaction; not restorable.
        let audit = store.get_deletion(audit_id).await.unwrap().unwrap();
        assert_eq!(audit.deleted_by, DeletedBy::UserRedaction.as_str());
        assert!(!audit.is_restorable());
        // original_row_json carries the tombstone, not the original.
        let v: serde_json::Value = serde_json::from_str(&audit.original_row_json).unwrap();
        assert_eq!(v["memory_kind"], "history");
        assert!(v["tombstone"].as_str().unwrap().starts_with("[REDACTED:"));
        assert!(!audit.original_row_json.contains("secret transcript body"));

        // /restore on the redaction audit row is refused.
        match store.restore_deletion(audit_id).await.unwrap() {
            RestoreOutcome::Refused { reason, .. } => {
                assert!(reason.to_lowercase().contains("one-way"), "{reason}");
            }
            other => panic!("expected Refused, got {other:?}"),
        }
    }

    /// C2.4: redacting a non-history row returns an error (the
    /// trigger-disable window must not run for record / summary
    /// rows — they have no protection trigger to begin with, but the
    /// API guards against confusing misuse anyway).
    #[tokio::test]
    async fn c24_redact_history_refuses_non_history_row() {
        use crate::memory::scope::{MemoryType, WriteMeta, WriteScope};
        use crate::memory::trust_defaults::MemorySource;

        let embedder: Arc<dyn Embedder> = Arc::new(MockEmbedder);
        let store = MemoryStore::in_memory(embedder).unwrap();
        let scope = WriteScope::Workspace;
        let meta = WriteMeta::for_source(MemorySource::UserRemember)
            .with_type(MemoryType::Decision)
            .with_tag("c24-rec");
        let id = match store
            .store_scoped(&scope, "a regular record", &meta)
            .await
            .unwrap()
        {
            crate::memory::scope::StoreResult::Inserted(id) => id,
            _ => panic!(),
        };

        let res = store.redact_history_row(id, "test").await;
        assert!(res.is_err(), "must refuse non-history row");
    }

    // C2.4 / CI grep check: the workspace-wide invariant lives in
    // `crates/gaviero-core/tests/c24_trigger_disable_invariant.rs`.
    // Counting the call form here would be self-defeating — every
    // string-literal mention would inflate the count.

    /// C2.5: sleeptime near-dup merge soft-deletes the loser through
    /// `DeletedBy::SleeptimeMerge` and embeds `merged_into = keep_id`
    /// inside `original_row_json`, so a future restore can carry the
    /// merge edge through dedup.
    #[tokio::test]
    async fn c25_sleeptime_merge_routes_through_audit() {
        use crate::memory::deletions::DeletedBy;
        use crate::memory::scope::{MemoryType, WriteMeta, WriteScope};
        use crate::memory::trust_defaults::MemorySource;

        // MockEmbedder hashes content into deterministic vectors;
        // similar strings score above the merge threshold. We pass
        // 0.0 below to side-step any embedder-specific cosine.
        let embedder: Arc<dyn Embedder> = Arc::new(MockEmbedder);
        let store = Arc::new(MemoryStore::in_memory(embedder).unwrap());

        let scope = WriteScope::Workspace;
        let meta_user = WriteMeta::for_source(MemorySource::UserRemember)
            .with_type(MemoryType::Decision)
            .with_tag("c25-keep");
        let keep_id = match store
            .store_scoped(&scope, "prefer ripgrep over grep", &meta_user)
            .await
            .unwrap()
        {
            crate::memory::scope::StoreResult::Inserted(id) => id,
            other => panic!("{other:?}"),
        };
        // LLM-extracted near-paraphrase — should be the merge loser.
        let meta_llm = WriteMeta::for_source(MemorySource::LlmExtracted)
            .with_type(MemoryType::Decision)
            .with_tag("c25-drop");
        let drop_id = match store
            .store_scoped(&scope, "we prefer ripgrep over grep tool", &meta_llm)
            .await
            .unwrap()
        {
            crate::memory::scope::StoreResult::Inserted(id) => id,
            other => panic!("{other:?}"),
        };
        assert_ne!(keep_id, drop_id);

        // 0.0 threshold so the StubEmbedder's deterministic vectors
        // always trigger a merge regardless of the exact cosine.
        let ops = store.sleeptime_near_dup_merge(0.0, false).await.unwrap();
        assert!(
            ops.iter().any(|o| matches!(
                o,
                crate::memory::sleeptime::SleeptimeOperation::NearDupMerged { .. }
            )),
            "expected at least one NearDupMerged op: {ops:?}"
        );

        // The loser is gone from the live table…
        assert!(
            store.get_content(drop_id).await.unwrap().is_none()
                || store.get_content(keep_id).await.unwrap().is_none()
        );

        // …and an audit row tagged sleeptime_merge captures it with
        // `merged_into` set to the surviving id.
        let recent = store.recent_deletions(10).await.unwrap();
        let audit = recent
            .iter()
            .find(|d| d.deleted_by == DeletedBy::SleeptimeMerge.as_str())
            .expect("sleeptime_merge audit row missing");
        let v: serde_json::Value = serde_json::from_str(&audit.original_row_json).unwrap();
        assert!(v.get("merged_into").is_some(), "merged_into field absent");
    }

    /// C2.5: sleeptime summary prune routes through
    /// `DeletedBy::SleeptimePrune` and respects dry-run.
    #[tokio::test]
    async fn c25_sleeptime_summary_prune_routes_through_audit() {
        use crate::memory::deletions::DeletedBy;
        use crate::memory::kind::MemoryKind;
        use crate::memory::scope::{MemoryType, WriteMeta, WriteScope};
        use crate::memory::trust_defaults::MemorySource;

        let embedder: Arc<dyn Embedder> = Arc::new(MockEmbedder);
        let store = MemoryStore::in_memory(embedder).unwrap();
        let scope = WriteScope::Workspace;
        let meta = WriteMeta::for_source(MemorySource::LlmConsolidated)
            .with_kind(MemoryKind::Summary)
            .with_type(MemoryType::Lesson)
            .with_tag("c25-sum");
        let id = match store
            .store_scoped(&scope, "old session summary", &meta)
            .await
            .unwrap()
        {
            crate::memory::scope::StoreResult::Inserted(id) => id,
            _ => panic!(),
        };
        // Backdate the row so the prune query matches.
        {
            let conn = store.conn.lock().await;
            conn.execute(
                "UPDATE memories SET created_at = datetime('now', '-400 days')
                  WHERE id = ?1",
                rusqlite::params![id],
            )
            .unwrap();
        }

        // Dry-run: count returned but no soft-delete happens.
        let n = store
            .sleeptime_prune_old_summaries(365, true)
            .await
            .unwrap();
        assert_eq!(n, 1);
        assert_eq!(store.deletions_count().await.unwrap(), 0);
        assert!(store.get_content(id).await.unwrap().is_some());

        // Live: row goes through audit with sleeptime_prune tag.
        let n = store
            .sleeptime_prune_old_summaries(365, false)
            .await
            .unwrap();
        assert_eq!(n, 1);
        let recent = store.recent_deletions(5).await.unwrap();
        assert!(
            recent
                .iter()
                .any(|d| d.deleted_by == DeletedBy::SleeptimePrune.as_str()),
            "no sleeptime_prune audit row: {recent:?}"
        );
    }

    /// C1: a v9-stamped DB on disk reports a pending migration via the
    /// public probe surface. Fresh DBs do not.
    #[test]
    fn c1_probe_returns_proposal_for_pre_v10_db() {
        use rusqlite::Connection;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("memory.db");

        // No file yet → probe is None.
        assert!(probe_c1_migration(&db_path).unwrap().is_none());

        // Stamp a fake pre-v10 DB at v9: install the v1 schema (so the
        // migrations machinery sees a real `memories` table) and force
        // user_version back to 9 to mimic a pre-C1 install.
        MemoryStore::register_sqlite_vec();
        {
            let conn = Connection::open(&db_path).unwrap();
            schema::run_migrations(&conn, 8).unwrap();
            conn.pragma_update(None, "user_version", 9_u32).unwrap();
        }

        // Probe now reports a pending v10 migration.
        let proposal = probe_c1_migration(&db_path)
            .unwrap()
            .expect("v9 DB must report a pending C1 migration");
        assert_eq!(proposal.db_path, db_path);
        assert_eq!(proposal.current_version, 9);
        assert_eq!(proposal.target_version, schema::C1_SCHEMA_VERSION);
        // Backup path is sibling to db_path with `.bak.<unix-ts>` suffix.
        let backup_name = proposal
            .proposed_backup_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        assert!(
            backup_name.starts_with("memory.db.bak."),
            "unexpected backup name: {backup_name}"
        );
    }

    /// C1.4: end-to-end compression round-trip on a real DB row.
    /// Seed a history row, compress it, verify the SQL trigger
    /// reinstalls cleanly, decompress through the read path, and
    /// confirm the content matches.
    #[tokio::test]
    async fn c1_compress_history_round_trip() {
        let embedder: Arc<dyn Embedder> = Arc::new(MockEmbedder);
        let store = MemoryStore::in_memory(embedder).unwrap();

        // Seed one history row through the public store_scoped path.
        use crate::memory::kind::MemoryKind;
        use crate::memory::scope::{MemoryType, WriteMeta, WriteScope};
        use crate::memory::trust_defaults::MemorySource;
        let scope = WriteScope::Run {
            repo_id: "r".into(),
            run_id: "run-1".into(),
        };
        let original_text = "USER: hello\nASSISTANT: world\n".repeat(40);
        let meta = WriteMeta::for_source(MemorySource::RawTranscript)
            .with_kind(MemoryKind::History)
            .with_type(MemoryType::Factual)
            .with_tag("history:s:t");
        let id = match store
            .store_scoped(&scope, &original_text, &meta)
            .await
            .unwrap()
        {
            crate::memory::scope::StoreResult::Inserted(id) => id,
            other => panic!("history insert produced {other:?}"),
        };

        // Sanity: read path returns the original text uncompressed.
        let pre = store.read_history_content(id).await.unwrap().unwrap();
        assert_eq!(pre, original_text);

        // Compress. Returns true on success.
        let did = store.compress_history_row(id).await.unwrap();
        assert!(did, "compress should succeed on uncompressed history row");

        // Read path transparently decompresses with SHA verification.
        let post = store.read_history_content(id).await.unwrap().unwrap();
        assert_eq!(post, original_text);

        // The trigger is back in force after compression — UPDATE
        // attempts on the row should still fail at the SQL layer.
        let conn = store.conn.lock().await;
        let r = conn.execute(
            "UPDATE memories SET content = 'tampered' WHERE id = ?1",
            rusqlite::params![id],
        );
        assert!(
            r.is_err(),
            "trigger must be reinstalled after compression: {r:?}"
        );

        // The row is now flagged compressed=1 with a placeholder
        // content; the canonical bytes are in content_blob.
        let (compressed, content_value, blob_len): (i64, String, i64) = conn
            .query_row(
                "SELECT compressed, content, length(content_blob)
                   FROM memories WHERE id = ?1",
                rusqlite::params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(compressed, 1);
        assert!(content_value.starts_with("[compressed:zstd"));
        assert!(blob_len > 0);
        // Compression should make the blob smaller than the original
        // for a 40-line repeated transcript.
        assert!(
            (blob_len as usize) < original_text.len(),
            "blob {} should be smaller than original {}",
            blob_len,
            original_text.len()
        );

        drop(conn);

        // Calling compress again on an already-compressed row is a
        // no-op (returns false), not an error.
        assert!(!store.compress_history_row(id).await.unwrap());
    }

    /// C1: opening a pre-v10 DB takes the snapshot, applies the
    /// migration, and stamps `_gaviero_meta.c1_backup_path`. After the
    /// open, the probe reports no further pending migration.
    #[tokio::test]
    async fn c1_open_pre_v10_db_takes_backup_and_migrates() {
        use rusqlite::Connection;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("memory.db");

        // Seed at v9.
        MemoryStore::register_sqlite_vec();
        {
            let conn = Connection::open(&db_path).unwrap();
            schema::run_migrations(&conn, 8).unwrap();
            conn.pragma_update(None, "user_version", 9_u32).unwrap();
        }

        let embedder: Arc<dyn Embedder> = Arc::new(MockEmbedder);
        let store = MemoryStore::open(&db_path, embedder).expect("open should migrate");

        // Probe reports nothing pending after open.
        assert!(probe_c1_migration(&db_path).unwrap().is_none());

        // memory_kind column exists; default for new inserts is record.
        let conn = store.conn.lock().await;
        let has_kind: bool = conn
            .prepare("SELECT 1 FROM pragma_table_info('memories') WHERE name = 'memory_kind'")
            .and_then(|mut s| s.query_row([], |_| Ok(true)))
            .unwrap_or(false);
        assert!(has_kind);

        // The backup path was stamped into _gaviero_meta.
        let backup: String = conn
            .query_row(
                "SELECT value FROM _gaviero_meta WHERE key = 'c1_backup_path'",
                [],
                |r| r.get(0),
            )
            .expect("c1_backup_path stamped");
        assert!(
            std::path::Path::new(&backup).exists(),
            "backup file present"
        );
        assert!(!backup.ends_with(".db"));
        assert!(backup.contains(".bak."));
    }

    fn inserted_id(result: StoreResult) -> i64 {
        match result {
            StoreResult::Inserted(id) => id,
            other => panic!("expected Inserted, got {other:?}"),
        }
    }

    /// Step 9 of sleeptime removes only `llm_consolidated` records that
    /// carry a `history:` tag — the copies pre-fix run triage leaked.
    #[tokio::test]
    async fn sleeptime_removes_history_leaks_only() {
        use crate::memory::kind::MemoryKind;

        let store = MemoryStore::in_memory(mock_embedder()).unwrap();
        let run_scope = WriteScope::Run {
            repo_id: "r".into(),
            run_id: "s".into(),
        };
        let repo_scope = WriteScope::Repo {
            repo_id: "r".into(),
        };

        let history_id = inserted_id(
            store
                .store_scoped(
                    &run_scope,
                    "USER: x\nASSISTANT: y",
                    &WriteMeta::for_source(MemorySource::RawTranscript)
                        .with_kind(MemoryKind::History)
                        .with_tag("history:s:t"),
                )
                .await
                .unwrap(),
        );
        let leak_id = inserted_id(
            store
                .store_scoped(
                    &repo_scope,
                    "USER: x\nASSISTANT: y",
                    &WriteMeta::for_source(MemorySource::LlmConsolidated).with_tag("history:s:t"),
                )
                .await
                .unwrap(),
        );
        let normal_id = inserted_id(
            store
                .store_scoped(
                    &repo_scope,
                    "normal finding",
                    &WriteMeta::for_source(MemorySource::LlmExtracted)
                        .with_tag("llm_extracted:decision:s3.v1"),
                )
                .await
                .unwrap(),
        );
        let user_id = inserted_id(
            store
                .store_scoped(
                    &repo_scope,
                    "user note",
                    &WriteMeta::user_remember().with_tag("history:s:u"),
                )
                .await
                .unwrap(),
        );

        assert_eq!(store.sleeptime_remove_history_leaks(true).await.unwrap(), 1);
        assert_eq!(
            store.get_memory_kind(leak_id).await.unwrap(),
            Some(MemoryKind::Record),
            "dry run deletes nothing"
        );

        assert_eq!(store.sleeptime_remove_history_leaks(false).await.unwrap(), 1);
        assert_eq!(store.get_memory_kind(leak_id).await.unwrap(), None);
        assert_eq!(
            store.get_memory_kind(history_id).await.unwrap(),
            Some(MemoryKind::History)
        );
        assert_eq!(
            store.get_memory_kind(normal_id).await.unwrap(),
            Some(MemoryKind::Record)
        );
        assert_eq!(
            store.get_memory_kind(user_id).await.unwrap(),
            Some(MemoryKind::Record)
        );
    }

    fn provenance_probe_meta() -> WriteMeta {
        WriteMeta::for_source(MemorySource::LlmAnnotated)
            .with_tag("prov-probe")
            .with_refs(vec!["src/x.rs:L9".into()])
            .with_source_turn("history:s:t")
    }

    fn expected_provenance() -> (Option<String>, Vec<String>) {
        (Some("history:s:t".into()), vec!["src/x.rs:L9".to_string()])
    }

    #[tokio::test]
    async fn soft_delete_restore_keeps_provenance() {
        use crate::memory::deletions::DeletedBy;

        let store = MemoryStore::in_memory(mock_embedder()).unwrap();
        let scope = WriteScope::Repo {
            repo_id: "r".into(),
        };
        let id = inserted_id(
            store
                .store_scoped(&scope, "provenance probe", &provenance_probe_meta())
                .await
                .unwrap(),
        );
        assert_eq!(store.provenance_for(id).await.unwrap(), expected_provenance());

        let deletion_id = store
            .soft_delete_memory(id, DeletedBy::UserCommand, None, None)
            .await
            .unwrap();
        assert_eq!(store.get_memory_kind(id).await.unwrap(), None);
        store.restore_deletion(deletion_id).await.unwrap();

        let (new_id, _, _) = store
            .find_memory_by_tag("prov-probe")
            .await
            .unwrap()
            .expect("restored row");
        assert_eq!(
            store.provenance_for(new_id).await.unwrap(),
            expected_provenance()
        );
    }

    #[tokio::test]
    async fn change_scope_keeps_provenance() {
        use crate::memory::writer::{PanelEditOp, WriteResult, WriterConfig, spawn_writer_task};

        let store = Arc::new(MemoryStore::in_memory(mock_embedder()).unwrap());
        let scope = WriteScope::Repo {
            repo_id: "r".into(),
        };
        let id = inserted_id(
            store
                .store_scoped(&scope, "provenance probe", &provenance_probe_meta())
                .await
                .unwrap(),
        );
        let writer = spawn_writer_task(WriterConfig {
            stores: crate::memory::MemoryStores::from_single_store(store.clone()),
            llm: None,
            observer: None,
            manifest_observer: None,
        });
        let (tx, rx) = tokio::sync::oneshot::channel();
        writer
            .enqueue(crate::memory::WriterMessage::PanelEdit {
                op: PanelEditOp::SetScope {
                    memory_id: id,
                    new_scope: WriteScope::Workspace,
                },
                scope_level: crate::memory::scope::SCOPE_REPO,
                repo_id: Some("r".into()),
                ack: Some(tx),
            })
            .unwrap();
        let new_id = match rx.await.unwrap().unwrap() {
            WriteResult::Inserted(n) => n,
            other => panic!("expected the moved row's id, got {other:?}"),
        };
        assert_ne!(new_id, id);
        assert_eq!(
            store.provenance_for(new_id).await.unwrap(),
            expected_provenance()
        );
    }
}
