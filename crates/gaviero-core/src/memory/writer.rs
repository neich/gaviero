//! Single-consumer writer task that serializes every write into `MemoryStore`.
//!
//! Transport (currently `tokio::sync::mpsc::UnboundedSender`) is encapsulated
//! behind `WriterHandle`; swapping mpsc for an IPC channel would touch only
//! this file. Callers never hold a `MemoryStore` reference for writes — they
//! enqueue a `WriterMessage` and, if they need confirmation, await the
//! optional `oneshot` ack under [`ACK_TIMEOUT_MS`].
//!
//! Lock discipline: the writer task body never holds a `tokio::sync::Mutex`
//! guard across an `await`, tree-sitter call, or filesystem I/O. Embedding
//! runs inside `MemoryStore::store*` which already sequences "embed first,
//! lock briefly, release" — the task simply funnels messages into those
//! methods without re-acquiring any lock of its own.

#![deny(clippy::await_holding_lock)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use anyhow::{Result, anyhow};
use serde_json::Value as JsonValue;
use tokio::sync::{mpsc, oneshot};

use super::consolidation_llm::ConsolidationLlm;
use super::observer::{ManifestObserver, MemoryObserver};
use super::outcome::{OutcomeLabel, OutcomeReview};
use super::scope::{StoreResult, WriteMeta, WriteScope, store_kind_for_scope};
use super::store::{MemoryStore, StoreOptions};
use super::stores::MemoryStores;
use super::trust_defaults::MemorySource;
pub use super::writer_session::RollbackOutcome;
use super::writer_session::{
    abort_session_consolidate, apply_session_consolidate, process_consolidation_rollback,
    start_session_consolidate,
};

/// Default ack timeout for synchronous variants.
///
/// Sized for the slowest thing a handler does before it can ack, not the
/// fastest. Every acked variant reaches `store_scoped` — an ONNX embed
/// plus up to three cosine dedup scans — or a bulk store operation, and
/// the clock starts at *enqueue*, so time spent waiting behind other
/// messages counts against it too. At the previous 500ms one slow embed
/// made every message queued behind it report a spurious timeout while
/// the writer was still committing them, and the caller had no way to
/// tell that from a real failure. Matches the 30s the restore, forget,
/// and redact paths already use for the same reason.
pub const ACK_TIMEOUT_MS: u64 = 30_000;

/// Upper bound on one extractor call. The writer task handles messages
/// one at a time, so a hung LLM would otherwise stall every later write;
/// a timeout takes the extractor's error path (Run-scope fallback row).
/// Short under `cfg(test)` so the timeout test runs in real time
/// (`tokio::time::pause` needs tokio's `test-util`, not enabled here).
const EXTRACTOR_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_millis(200)
} else {
    Duration::from_secs(120)
};

/// Outcome of a processed write message.
#[derive(Debug, Clone)]
pub enum WriteResult {
    /// New row inserted at the requested scope.
    Inserted(i64),
    /// Existing row at the same scope was reinforced (dedup hit).
    Deduplicated(i64),
    /// Write skipped because the content is already covered by a broader scope.
    AlreadyCovered,
    /// Message was accepted but no store write was performed (placeholder /
    /// not-yet-implemented variants — Phase 3/4 will fill these in).
    Skipped,
    /// Accepted and handed to a background task; the resulting writes
    /// arrive later as their own message. Only
    /// [`WriterMessage::SessionConsolidate`] returns this: its LLM call
    /// runs off the writer task, so "the request was taken" is the most
    /// the caller can be told synchronously.
    ///
    /// Distinct from [`Self::Skipped`] on purpose — "nothing will
    /// happen" and "something is happening elsewhere" are different
    /// answers, and conflating them is what made the old ack timeout
    /// unreadable.
    Queued,
}

impl From<StoreResult> for WriteResult {
    fn from(value: StoreResult) -> Self {
        match value {
            StoreResult::Inserted(id) => Self::Inserted(id),
            StoreResult::Deduplicated(id) => Self::Deduplicated(id),
            StoreResult::AlreadyCovered => Self::AlreadyCovered,
        }
    }
}

/// Outcome of a [`WriterMessage::AgentFlag`].
///
/// `accepted: false` is a *successful* refusal — the row's source is not
/// agent-flaggable (D1) — not an error. Errors are reserved for "the row
/// or its owning store could not be resolved".
#[derive(Debug, Clone)]
pub struct AgentFlagOutcome {
    pub accepted: bool,
    pub detail: String,
}

/// Every write to `MemoryStore` flows through one of these variants.
///
/// `#[non_exhaustive]` so adding variants in future phases does not force
/// every `match` site to update. Production `match` arms SHOULD include a
/// `_ => {}` fallback; tests assert concrete variants.
#[non_exhaustive]
#[derive(Debug)]
pub enum WriterMessage {
    /// User-initiated `/remember` command. Synchronous: caller awaits ack.
    ///
    /// When `scope` is `Some`, the writer uses `store_scoped` with
    /// `WriteMeta::for_source(MemorySource::UserRemember)` (A3 +
    /// A2-aware path). When `scope` is `None`, the writer falls back to
    /// the legacy namespace/key `store_with_options` path for pre-A2
    /// callers. New call sites should pass `Some(scope)`.
    UserRemember {
        namespace: String,
        key: String,
        content: String,
        metadata: Option<String>,
        scope: Option<WriteScope>,
        ack: Option<oneshot::Sender<Result<WriteResult, String>>>,
    },
    /// Legacy namespace/key write with full `StoreOptions`. Used by
    /// compatibility paths that still need staleness metadata.
    Store {
        namespace: String,
        key: String,
        content: String,
        options: StoreOptions,
        ack: Option<oneshot::Sender<Result<WriteResult, String>>>,
    },
    /// Chat turn completed — hand off transcript to the per-turn extractor
    /// (Phase 4). Fire-and-forget; failures are structured-logged.
    TurnComplete {
        session_id: String,
        turn_id: String,
        repo_id: String,
        module_path: Option<String>,
        run_id: String,
        transcript: String,
        annotations: Option<JsonValue>,
    },
    /// Swarm consolidation promoting a run-scope fact to a wider scope.
    /// Optional ack for call sites that need to block on commit.
    SwarmConsolidate {
        scope: WriteScope,
        content: String,
        meta: WriteMeta,
        ack: Option<oneshot::Sender<Result<WriteResult, String>>>,
    },
    /// Run triage retiring the run-scope rows it is done with: each id
    /// that belongs to `run_id` and is not history is soft-deleted
    /// (`DeletedBy::RunTriage`, restorable); other ids are skipped.
    RetireRunMemories {
        run_id: String,
        ids: Vec<i64>,
        ack: Option<oneshot::Sender<Result<WriteResult, String>>>,
    },
    /// TUI memory panel edit (Tier A / A4). `op` distinguishes delete,
    /// pin (trust raise to 1.0), scope change, and text edit. All four
    /// route through the writer task so the Tier S2 single-consumer
    /// invariant holds; the panel never touches `MemoryStore` directly.
    ///
    /// `scope_level` / `repo_id` are the *persisted* scope of the row
    /// being edited (not a new scope — `PanelEditOp::SetScope` carries
    /// that separately). They exist because memory ids are only unique
    /// within one physical DB: the global, workspace, and folder stores
    /// have independent rowid spaces, so an id alone cannot identify a
    /// row. The writer resolves the owning store with
    /// [`store_kind_for_scope`] and refuses the edit when the pair is
    /// inconsistent rather than guessing.
    PanelEdit {
        op: PanelEditOp,
        scope_level: i32,
        repo_id: Option<String>,
        ack: Option<oneshot::Sender<Result<WriteResult, String>>>,
    },
    /// Injection manifest produced by the chat retrieval stage (Phase 3).
    /// Fire-and-forget; Phase 3 adds the actual persistence inside the task.
    InjectionManifest {
        turn_id: String,
        session_id: String,
        payload: JsonValue,
    },
    /// Record how a turn ended. Fire-and-forget; persisted to
    /// `turn_outcomes` in the workspace store.
    OutcomeLabel {
        label: crate::memory::outcome::OutcomeLabel,
    },
    /// Sleeptime consolidation / pruning job (Tier B5). `payload` is
    /// retained for forward-compat with bespoke configs the CLI may
    /// send; defaults are resolved from settings inside the writer
    /// task when `payload` is empty.
    Sleeptime { payload: JsonValue },
    /// Tier B / B5: end-of-session consolidator, phase 1 of 2.
    ///
    /// The writer gathers transcript + recent extractions and builds the
    /// prompt — all cheap reads — then hands the [`ConsolidationLlm`]
    /// call to a background task and acks [`WriteResult::Queued`]
    /// immediately. The model's operations come back as
    /// [`Self::SessionConsolidateApply`].
    ///
    /// The LLM call used to run inline here. It is a full model
    /// round-trip on a whole-session prompt — one measured run took
    /// **3m41s** — and the writer is deliberately single-consumer, so
    /// every other memory write in the process queued behind it for that
    /// whole time while the caller's 30s ack budget expired and reported
    /// a failure for work that in fact succeeded.
    SessionConsolidate {
        session_id: String,
        repo_id: String,
        module_path: Option<String>,
        run_id: String,
        transcript: String,
        ack: Option<oneshot::Sender<Result<WriteResult, String>>>,
    },
    /// Tier B / B5: end-of-session consolidator, phase 2 of 2 — apply
    /// the operations the model produced.
    ///
    /// Normally enqueued by the background task that
    /// [`Self::SessionConsolidate`] spawned, so `ack` is `None`; it is
    /// `Some` when a test drives the apply path directly. Every write
    /// still happens here, on the writer task — the split moves the
    /// *thinking* off it, not the writing.
    SessionConsolidateApply {
        repo_id: String,
        module_path: Option<String>,
        run_id: String,
        batch_id: String,
        candidates: Vec<super::session_consolidator::CandidateBrief>,
        parsed: Box<super::session_consolidator::ConsolidatorResponse>,
        ack: Option<oneshot::Sender<Result<WriteResult, String>>>,
    },
    /// Phase 1 of session consolidation failed after a `batch_id` was
    /// minted: the model call or the JSON parse did not succeed. Writes
    /// one `applied=0` audit row so `/consolidate history` can see it.
    SessionConsolidateAbort {
        run_id: String,
        batch_id: String,
        kind: String,
        error: String,
    },
    /// Tier C / C2.2: restore a single audit row by id, in `store` (audit
    /// ids are per store; resolve a user's reference with
    /// [`MemoryStores::resolve_deletion_ref`]). The handler
    /// reconstructs the original `WriteScope` + `WriteMeta` + content
    /// from `original_row_json` and replays them through
    /// [`MemoryStore::store_scoped`] so dedup decides whether the
    /// payload reinserts cleanly, dedups against a newer row, or is
    /// already covered at a broader scope. Audit row is consumed on
    /// success.
    Restore {
        store: super::scope::StoreKind,
        deletion_id: i64,
        ack: Option<oneshot::Sender<Result<super::store::RestoreOutcome, String>>>,
    },
    /// Tier C / C2.2: restore every still-pending deletion newer than
    /// `since_sql_offset` (a SQLite relative-datetime spec like
    /// `"-7 days"`), in every store. Each row goes through the dedup
    /// pipeline; the per-id outcome is returned so the caller can
    /// summarise.
    RestoreSince {
        since_sql_offset: String,
        ack: Option<oneshot::Sender<Result<Vec<super::store::RestoreOutcome>, String>>>,
    },
    /// Tier C / C2.3: bulk soft-delete by [`super::store::ForgetFilter`],
    /// in every store (reports merged).
    /// `dry_run = true` returns a populated report without writing —
    /// the caller (TUI / CLI) shows the count, the user confirms, and
    /// the live call goes back through the writer task. `deleted_by`
    /// is always `UserCommand` for slash-command and CLI invocations;
    /// the panel's per-row `d` keeps using `PanelEdit { Delete }`.
    BulkForget {
        filter: super::store::ForgetFilter,
        dry_run: bool,
        reason: Option<String>,
        ack: Option<oneshot::Sender<Result<super::store::BulkForgetReport, String>>>,
    },
    /// Tier C / C2.4: `/forget-history` — redact a single history row
    /// in-place. The handler routes through
    /// [`super::store::MemoryStore::redact_history_row`], which is the
    /// **only** code path authorised to disable the C1.3 immutability
    /// trigger besides [`super::store::MemoryStore::compress_history_row`].
    /// One-way per the plan: the audit row stores the post-redaction
    /// tombstone, not the original transcript. `ack` carries the
    /// audit row's id on success.
    RedactHistory {
        memory_id: i64,
        reason: String,
        ack: Option<oneshot::Sender<Result<i64, String>>>,
    },
    /// Agent-raised "this memory is wrong or stale" signal, arriving from
    /// the `memory_flag` MCP tool through
    /// [`crate::mcp::signal::MemorySignalSink`].
    ///
    /// The handler demotes `trust_score` and writes an audit row. It never
    /// creates or deletes memory content, and it refuses user-authored and
    /// History rows outright (D1). `scope_level` / `repo_id` identify the
    /// owning physical DB, same as [`Self::PanelEdit`].
    AgentFlag {
        memory_id: i64,
        scope_level: i32,
        repo_id: Option<String>,
        reason: String,
        ack: Option<oneshot::Sender<Result<AgentFlagOutcome, String>>>,
    },
    /// Tier H / H1: undo a consolidation run by replaying the inverse
    /// of each audited operation. Always acked — a rollback is a
    /// user-initiated mutation whose result they are waiting on.
    ConsolidationRollback {
        run_id: String,
        ack: oneshot::Sender<Result<RollbackOutcome, String>>,
    },
    /// No-op drain barrier. Because the writer processes messages strictly
    /// FIFO, acking this guarantees every message enqueued before it has
    /// been fully processed. Used by headless callers ([`WriterHandle::flush`])
    /// to drain fire-and-forget work (e.g. swarm-finding extraction) before
    /// the process exits.
    Flush { ack: oneshot::Sender<()> },
}

/// Discrete operation for `WriterMessage::PanelEdit` (Tier A / A4).
#[derive(Debug, Clone)]
pub enum PanelEditOp {
    /// Soft-delete the row (`DeletedBy::Panel`; `/restore` brings it back).
    Delete { memory_id: i64 },
    /// Raise `trust_score` on the row. Panel's `p` action sets it to
    /// 1.0; a user override can pass any [0.0, 1.0].
    Pin { memory_id: i64, trust_score: f32 },
    /// Move the row to a new scope: the copy is written first, in the
    /// store that owns `new_scope`, then the original is soft-deleted.
    /// Acks `Inserted(new id)`.
    SetScope {
        memory_id: i64,
        new_scope: WriteScope,
    },
    /// Replace the row's content: the new text is written first at the
    /// row's scope, then the original is soft-deleted. Acks
    /// `Inserted(new id)`.
    UpdateText { memory_id: i64, new_text: String },
}

impl WriterMessage {
    /// Stable, non-PII name for metrics / observer callbacks.
    pub fn kind(&self) -> &'static str {
        match self {
            WriterMessage::UserRemember { .. } => "UserRemember",
            WriterMessage::Store { .. } => "Store",
            WriterMessage::TurnComplete { .. } => "TurnComplete",
            WriterMessage::SwarmConsolidate { .. } => "SwarmConsolidate",
            WriterMessage::RetireRunMemories { .. } => "RetireRunMemories",
            WriterMessage::PanelEdit { .. } => "PanelEdit",
            WriterMessage::InjectionManifest { .. } => "InjectionManifest",
            WriterMessage::OutcomeLabel { .. } => "OutcomeLabel",
            WriterMessage::Sleeptime { .. } => "Sleeptime",
            WriterMessage::SessionConsolidate { .. } => "SessionConsolidate",
            WriterMessage::SessionConsolidateApply { .. } => "SessionConsolidateApply",
            WriterMessage::SessionConsolidateAbort { .. } => "SessionConsolidateAbort",
            WriterMessage::Restore { .. } => "Restore",
            WriterMessage::RestoreSince { .. } => "RestoreSince",
            WriterMessage::BulkForget { .. } => "BulkForget",
            WriterMessage::RedactHistory { .. } => "RedactHistory",
            WriterMessage::AgentFlag { .. } => "AgentFlag",
            WriterMessage::ConsolidationRollback { .. } => "ConsolidationRollback",
            WriterMessage::Flush { .. } => "Flush",
        }
    }
}

/// Construction config for the writer task.
pub struct WriterConfig {
    /// Multi-DB registry. The writer dispatches each operation to the
    /// store identified by [`WriteScope::target_store`] (or the workspace
    /// store for legacy / unscoped paths).
    pub stores: Arc<MemoryStores>,
    /// LLM used by `TurnComplete` extraction (Phase 4). `None` keeps the
    /// writer path alive but falls back to a low-importance run-scope record.
    pub llm: Option<Arc<dyn ConsolidationLlm>>,
    pub observer: Option<Arc<dyn MemoryObserver>>,
    /// Tier A / A4: notified after each `InjectionManifest` row lands,
    /// so the TUI memory panel can refresh its "Injected Now" section.
    pub manifest_observer: Option<Arc<dyn ManifestObserver>>,
}

/// Caller-facing handle to the writer task. Cheap to clone.
#[derive(Clone)]
pub struct WriterHandle {
    inner: Arc<WriterHandleInner>,
}

struct WriterHandleInner {
    tx: mpsc::UnboundedSender<WriterMessage>,
    observer: Option<Arc<dyn MemoryObserver>>,
    enqueued: AtomicU64,
    drained: AtomicU64,
}

/// Weak re-entry point into the writer's own queue.
///
/// The writer task holds only a `Weak` to the handle state on purpose
/// (see [`spawn_writer_task`]): a strong sender living inside the task
/// would keep the channel — and the SQLite handles behind it — alive
/// forever. Work the task spawns and that needs to enqueue a follow-up
/// message goes through this, and degrades to a plain error once the
/// last external handle has dropped.
#[derive(Clone)]
pub(crate) struct Reenqueue(Weak<WriterHandleInner>);

impl Reenqueue {
    /// Enqueue through a temporarily-reconstructed handle, so observer
    /// notifications and queue-depth accounting stay identical to an
    /// external caller's.
    pub(crate) fn send(&self, msg: WriterMessage) -> Result<()> {
        let inner = self
            .0
            .upgrade()
            .ok_or_else(|| anyhow!("writer task is shutting down"))?;
        WriterHandle { inner }.enqueue(msg)
    }
}

/// Run ids with a consolidation LLM call in flight.
///
/// Before the LLM moved off the writer task, two `/consolidate-session`
/// invocations on one conversation serialized behind the single
/// consumer. They now overlap, and because a consolidation run is keyed
/// by `run_id` — the conversation id — two concurrent runs write
/// interleaved audit rows that `recent_consolidation_runs` cannot tell
/// apart and `consolidation_rollback` cannot undo separately. A second
/// request for a run already in flight is refused instead.
pub(crate) type InFlightRuns = Arc<std::sync::Mutex<std::collections::HashSet<String>>>;

impl WriterHandle {
    /// Enqueue a raw message. Fires `on_write_enqueued` synchronously.
    /// Returns an error only if the writer task has terminated.
    pub fn enqueue(&self, msg: WriterMessage) -> Result<()> {
        let kind = msg.kind();
        if let Some(obs) = &self.inner.observer {
            obs.on_write_enqueued(kind);
        }
        let depth = self.inner.enqueued.fetch_add(1, Ordering::Relaxed) + 1
            - self.inner.drained.load(Ordering::Relaxed);
        tracing::debug!(
            target: "memory_writer",
            kind = kind,
            queue_depth = depth,
            "writer enqueue"
        );
        self.inner
            .tx
            .send(msg)
            .map_err(|_| anyhow!("writer task terminated"))
    }

    /// Enqueue a [`WriterMessage::Flush`] barrier and await it. Because the
    /// writer drains strictly FIFO, this resolves only once every message
    /// enqueued *before* this call has been fully processed — including
    /// slow fire-and-forget work like swarm-finding extraction. Headless
    /// callers (the CLI swarm) await this before exit so the runtime does
    /// not cancel in-flight extractor LLM calls. Resolves immediately if
    /// the writer task is already gone (nothing left to drain).
    ///
    /// Flush does **not** wait for [`WriterMessage::SessionConsolidateApply`]
    /// or [`WriterMessage::SessionConsolidateAbort`] spawned after a
    /// `Queued` session-consolidate ack: those messages are enqueued later
    /// from a background task.
    pub async fn flush(&self) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        if self.enqueue(WriterMessage::Flush { ack: tx }).is_err() {
            return Ok(());
        }
        // A receive error means the task dropped its sender (terminated);
        // treat that as "drained" rather than propagating.
        let _ = rx.await;
        Ok(())
    }

    /// Enqueue a legacy-namespace `UserRemember` and await the ack with a
    /// 500ms timeout. Kept for pre-A2 call sites that don't resolve a
    /// `WriteScope`.
    pub async fn user_remember(
        &self,
        namespace: impl Into<String>,
        key: impl Into<String>,
        content: impl Into<String>,
        metadata: Option<String>,
    ) -> Result<WriteResult> {
        let (tx, rx) = oneshot::channel();
        let msg = WriterMessage::UserRemember {
            namespace: namespace.into(),
            key: key.into(),
            content: content.into(),
            metadata,
            scope: None,
            ack: Some(tx),
        };
        self.enqueue(msg)?;
        Self::await_ack(rx).await
    }

    /// A2: enqueue a scoped `UserRemember`. Routes through `store_scoped`
    /// with `MemoryMeta::for_source(MemorySource::UserRemember)` so the
    /// record lands in the proper scope level and carries `trust_score
    /// = 1.0`. Use this from the `/remember*` handlers.
    pub async fn user_remember_scoped(
        &self,
        scope: WriteScope,
        content: impl Into<String>,
    ) -> Result<WriteResult> {
        let (tx, rx) = oneshot::channel();
        // Namespace / key are still needed by the legacy columns; leave
        // them as a stable synthetic value — `store_scoped` derives its
        // own key from the scope path + content hash.
        let msg = WriterMessage::UserRemember {
            namespace: "user_remember".to_string(),
            key: "user_remember".to_string(),
            content: content.into(),
            metadata: None,
            scope: Some(scope),
            ack: Some(tx),
        };
        self.enqueue(msg)?;
        Self::await_ack(rx).await
    }

    async fn await_ack(rx: oneshot::Receiver<Result<WriteResult, String>>) -> Result<WriteResult> {
        Self::await_ack_within(rx, Duration::from_millis(ACK_TIMEOUT_MS)).await
    }

    /// [`Self::await_ack`] with a caller-supplied budget, for call sites
    /// that consolidate several writes under one overall deadline.
    async fn await_ack_within(
        rx: oneshot::Receiver<Result<WriteResult, String>>,
        budget: Duration,
    ) -> Result<WriteResult> {
        match tokio::time::timeout(budget, rx).await {
            Ok(Ok(Ok(r))) => Ok(r),
            Ok(Ok(Err(e))) => Err(anyhow!(e)),
            Ok(Err(_)) => Err(anyhow!("writer dropped ack channel")),
            Err(_) => Err(anyhow!("writer ack timeout after {}ms", budget.as_millis())),
        }
    }

    /// Enqueue a [`WriterMessage::AgentFlag`] and await the writer's
    /// decision under the standard ack budget. Used by the `memory_flag`
    /// MCP tool through [`crate::mcp::signal::MemorySignalSink`].
    pub async fn agent_flag(
        &self,
        memory_id: i64,
        scope_level: i32,
        repo_id: Option<String>,
        reason: impl Into<String>,
    ) -> Result<AgentFlagOutcome> {
        let (tx, rx) = oneshot::channel();
        self.enqueue(WriterMessage::AgentFlag {
            memory_id,
            scope_level,
            repo_id,
            reason: reason.into(),
            ack: Some(tx),
        })?;
        match tokio::time::timeout(Duration::from_millis(ACK_TIMEOUT_MS), rx).await {
            Ok(Ok(Ok(outcome))) => Ok(outcome),
            Ok(Ok(Err(e))) => Err(anyhow!(e)),
            Ok(Err(_)) => Err(anyhow!("writer dropped ack channel")),
            Err(_) => Err(anyhow!("writer ack timeout after {ACK_TIMEOUT_MS}ms")),
        }
    }

    /// Enqueue a `SwarmConsolidate`. `ack.is_some()` blocks the caller on
    /// the subsequent `await`; `None` is fire-and-forget.
    pub fn swarm_consolidate(
        &self,
        scope: WriteScope,
        content: impl Into<String>,
        meta: WriteMeta,
    ) -> Result<()> {
        self.enqueue(WriterMessage::SwarmConsolidate {
            scope,
            content: content.into(),
            meta,
            ack: None,
        })
    }

    /// Enqueue a legacy namespace/key write with full store options.
    pub fn store_with_options(
        &self,
        namespace: impl Into<String>,
        key: impl Into<String>,
        content: impl Into<String>,
        options: StoreOptions,
    ) -> Result<()> {
        self.enqueue(WriterMessage::Store {
            namespace: namespace.into(),
            key: key.into(),
            content: content.into(),
            options,
            ack: None,
        })
    }

    /// Enqueue a consolidation write and wait for the writer ack.
    pub async fn swarm_consolidate_wait(
        &self,
        scope: WriteScope,
        content: impl Into<String>,
        meta: WriteMeta,
    ) -> Result<WriteResult> {
        self.swarm_consolidate_wait_within(
            scope,
            content,
            meta,
            Duration::from_millis(ACK_TIMEOUT_MS),
        )
        .await
    }

    /// [`Self::swarm_consolidate_wait`] bounded by an explicit budget.
    /// Consolidation promotes a whole run's worth of rows one message at
    /// a time and must still terminate, so it spends a single wall-clock
    /// budget across the batch rather than [`ACK_TIMEOUT_MS`] per row.
    pub async fn swarm_consolidate_wait_within(
        &self,
        scope: WriteScope,
        content: impl Into<String>,
        meta: WriteMeta,
        budget: Duration,
    ) -> Result<WriteResult> {
        let (tx, rx) = oneshot::channel();
        self.enqueue(WriterMessage::SwarmConsolidate {
            scope,
            content: content.into(),
            meta,
            ack: Some(tx),
        })?;
        Self::await_ack_within(rx, budget).await
    }

    /// Retire the given run-scope rows through the writer task
    /// ([`WriterMessage::RetireRunMemories`]). `Inserted(n)` = n retired.
    pub async fn retire_run_memories(
        &self,
        run_id: impl Into<String>,
        ids: Vec<i64>,
    ) -> Result<WriteResult> {
        let (tx, rx) = oneshot::channel();
        self.enqueue(WriterMessage::RetireRunMemories {
            run_id: run_id.into(),
            ids,
            ack: Some(tx),
        })?;
        Self::await_ack(rx).await
    }

    /// C2.2: restore a soft-deleted memory by audit id. Embedding +
    /// dedup happen inside the writer task so the caller doesn't need
    /// to hold the store mutex; ack timeout is bumped to 30s because
    /// re-embedding restored content can dwarf the default 500ms used
    /// for hash-only writes.
    pub async fn restore_deletion(
        &self,
        store: super::scope::StoreKind,
        deletion_id: i64,
    ) -> Result<super::store::RestoreOutcome> {
        let (tx, rx) = oneshot::channel();
        self.enqueue(WriterMessage::Restore {
            store,
            deletion_id,
            ack: Some(tx),
        })?;
        Self::await_restore_ack(rx).await
    }

    /// C2.2: restore every still-pending deletion newer than
    /// `since_sql_offset` (a SQLite relative-datetime spec, e.g.
    /// `"-7 days"`). Returns the per-id outcome list so the caller
    /// can render a summary.
    pub async fn restore_deletions_since(
        &self,
        since_sql_offset: impl Into<String>,
    ) -> Result<Vec<super::store::RestoreOutcome>> {
        let (tx, rx) = oneshot::channel();
        self.enqueue(WriterMessage::RestoreSince {
            since_sql_offset: since_sql_offset.into(),
            ack: Some(tx),
        })?;
        match tokio::time::timeout(Duration::from_secs(30), rx).await {
            Ok(Ok(Ok(v))) => Ok(v),
            Ok(Ok(Err(e))) => Err(anyhow!(e)),
            Ok(Err(_)) => Err(anyhow!("writer dropped restore-since ack channel")),
            Err(_) => Err(anyhow!("restore-since ack timeout after 30s")),
        }
    }

    async fn await_restore_ack(
        rx: oneshot::Receiver<Result<super::store::RestoreOutcome, String>>,
    ) -> Result<super::store::RestoreOutcome> {
        match tokio::time::timeout(Duration::from_secs(30), rx).await {
            Ok(Ok(Ok(r))) => Ok(r),
            Ok(Ok(Err(e))) => Err(anyhow!(e)),
            Ok(Err(_)) => Err(anyhow!("writer dropped restore ack channel")),
            Err(_) => Err(anyhow!("restore ack timeout after 30s")),
        }
    }

    /// C2.4: enqueue a `/forget-history` redaction. The caller is
    /// expected to have already collected the two-step `REDACT` user
    /// confirmation; this handle just funnels the message into the
    /// writer task. Returns the audit row id on success. The CI grep
    /// check on `drop_history_immutable_triggers` enforces that the
    /// store-side handler stays the only trigger-disable callsite
    /// besides compression.
    pub async fn redact_history(&self, memory_id: i64, reason: impl Into<String>) -> Result<i64> {
        let (tx, rx) = oneshot::channel();
        self.enqueue(WriterMessage::RedactHistory {
            memory_id,
            reason: reason.into(),
            ack: Some(tx),
        })?;
        match tokio::time::timeout(Duration::from_secs(30), rx).await {
            Ok(Ok(Ok(audit_id))) => Ok(audit_id),
            Ok(Ok(Err(e))) => Err(anyhow!(e)),
            Ok(Err(_)) => Err(anyhow!("writer dropped redact-history ack channel")),
            Err(_) => Err(anyhow!("redact-history ack timeout after 30s")),
        }
    }

    /// C2.3: enqueue a bulk soft-delete. `dry_run = true` returns the
    /// preview report (counts + breakdowns) without writing; live
    /// calls write one audit row per deleted memory. Always tagged
    /// `DeletedBy::UserCommand`; the panel's per-row `d` action
    /// continues to flow through [`WriterMessage::PanelEdit`].
    pub async fn bulk_forget(
        &self,
        filter: super::store::ForgetFilter,
        dry_run: bool,
        reason: Option<String>,
    ) -> Result<super::store::BulkForgetReport> {
        let (tx, rx) = oneshot::channel();
        self.enqueue(WriterMessage::BulkForget {
            filter,
            dry_run,
            reason,
            ack: Some(tx),
        })?;
        match tokio::time::timeout(Duration::from_secs(30), rx).await {
            Ok(Ok(Ok(r))) => Ok(r),
            Ok(Ok(Err(e))) => Err(anyhow!(e)),
            Ok(Err(_)) => Err(anyhow!("writer dropped bulk-forget ack channel")),
            Err(_) => Err(anyhow!("bulk-forget ack timeout after 30s")),
        }
    }

    /// Fire-and-forget turn-complete notification (Phase 4 will handle extraction).
    #[allow(clippy::too_many_arguments)]
    pub fn turn_complete(
        &self,
        session_id: impl Into<String>,
        turn_id: impl Into<String>,
        repo_id: impl Into<String>,
        module_path: Option<String>,
        run_id: impl Into<String>,
        transcript: impl Into<String>,
        annotations: Option<JsonValue>,
    ) -> Result<()> {
        self.enqueue(WriterMessage::TurnComplete {
            session_id: session_id.into(),
            turn_id: turn_id.into(),
            repo_id: repo_id.into(),
            module_path,
            run_id: run_id.into(),
            transcript: transcript.into(),
            annotations,
        })
    }

    pub fn is_alive(&self) -> bool {
        !self.inner.tx.is_closed()
    }

    /// Tier B / B5: enqueue an end-of-session consolidator run.
    /// The ack means prep finished and the model call is running off the
    /// writer ([`WriteResult::Queued`]), not that operations have landed.
    pub async fn session_consolidate(
        &self,
        session_id: impl Into<String>,
        repo_id: impl Into<String>,
        module_path: Option<String>,
        run_id: impl Into<String>,
        transcript: impl Into<String>,
    ) -> Result<WriteResult> {
        let (tx, rx) = oneshot::channel();
        self.enqueue(WriterMessage::SessionConsolidate {
            session_id: session_id.into(),
            repo_id: repo_id.into(),
            module_path,
            run_id: run_id.into(),
            transcript: transcript.into(),
            ack: Some(tx),
        })?;
        Self::await_ack(rx).await
    }

    /// Tier H / H1: undo a consolidation run, blocking until the
    /// writer has replayed every inverse operation.
    pub async fn consolidation_rollback(
        &self,
        run_id: impl Into<String>,
    ) -> Result<RollbackOutcome> {
        let (tx, rx) = oneshot::channel();
        self.enqueue(WriterMessage::ConsolidationRollback {
            run_id: run_id.into(),
            ack: tx,
        })?;
        match tokio::time::timeout(Duration::from_millis(ACK_TIMEOUT_MS), rx).await {
            Ok(Ok(Ok(outcome))) => Ok(outcome),
            Ok(Ok(Err(e))) => Err(anyhow!(e)),
            Ok(Err(_)) => Err(anyhow!("writer dropped ack channel")),
            Err(_) => Err(anyhow!("writer ack timeout after {ACK_TIMEOUT_MS}ms")),
        }
    }

    /// Tier B / B5: enqueue a sleeptime pass. Fire-and-forget; the
    /// caller observes progress via [`SleeptimeObserver`] events.
    pub fn sleeptime(&self, payload: JsonValue) -> Result<()> {
        self.enqueue(WriterMessage::Sleeptime { payload })
    }

    /// Record how a chat turn or swarm unit ended (`turn_outcomes`).
    /// Fire-and-forget; never blocks the caller.
    pub fn outcome_label(&self, label: crate::memory::outcome::OutcomeLabel) -> Result<()> {
        self.enqueue(WriterMessage::OutcomeLabel { label })
    }

    /// Current in-flight queue depth (enqueued minus drained). Exposed for
    /// Phase 2–4 load monitoring.
    pub fn queue_depth(&self) -> u64 {
        let enq = self.inner.enqueued.load(Ordering::Relaxed);
        let drn = self.inner.drained.load(Ordering::Relaxed);
        enq.saturating_sub(drn)
    }
}

/// Spawn the writer task and return a handle. Safe to call once per workspace.
pub fn spawn_writer_task(cfg: WriterConfig) -> WriterHandle {
    let (tx, rx) = mpsc::unbounded_channel::<WriterMessage>();
    let observer = cfg.observer.clone();
    let inner = Arc::new(WriterHandleInner {
        tx,
        observer: observer.clone(),
        enqueued: AtomicU64::new(0),
        drained: AtomicU64::new(0),
    });
    let handle = WriterHandle {
        inner: inner.clone(),
    };
    // The task gets only a Weak reference to the handle state: `inner`
    // owns the channel's sole sender, so an Arc here would keep the
    // channel open from inside the task and make it immortal — the
    // task (and its `stores` SQLite handles) must instead exit once
    // every external `WriterHandle` has dropped and the queue drained.
    // (On Windows a leaked task pins `memory.db` against deletion.)
    tokio::spawn(writer_task(rx, cfg, Arc::downgrade(&inner)));
    handle
}

/// Main drain loop. One message at a time — serialization of writes is the
/// whole point. If this ever needs parallelism, bound the channel and fan
/// out within the task body; do not add a second consumer to the channel.
async fn writer_task(
    mut rx: mpsc::UnboundedReceiver<WriterMessage>,
    cfg: WriterConfig,
    state: Weak<WriterHandleInner>,
) {
    let WriterConfig {
        stores,
        llm,
        observer,
        manifest_observer,
    } = cfg;
    let reenqueue = Reenqueue(state.clone());
    let in_flight: InFlightRuns = Default::default();

    while let Some(msg) = rx.recv().await {
        // Drain barrier: ack and move on. Reaching it in FIFO order means
        // every prior *queued* message has been processed to completion.
        // It does not wait for SessionConsolidateApply/Abort that a
        // background task may still enqueue after a Queued ack.
        if let WriterMessage::Flush { ack } = msg {
            if let Some(s) = state.upgrade() {
                s.drained.fetch_add(1, Ordering::Relaxed);
            }
            let _ = ack.send(());
            continue;
        }
        let kind = msg.kind();
        // `None` upgrade = every handle already dropped; we're just
        // draining the tail of the queue before exiting.
        let drained = state
            .upgrade()
            .map(|s| s.drained.fetch_add(1, Ordering::Relaxed) + 1)
            .unwrap_or(0);
        tracing::debug!(
            target: "memory_writer",
            kind = kind,
            drained = drained,
            "writer drain"
        );

        // Snapshot manifest id pair before the message is consumed so
        // `ManifestObserver::on_manifest_persisted` can fire with the
        // right key after a successful commit.
        let manifest_ids: Option<(String, String)> = match &msg {
            WriterMessage::InjectionManifest {
                turn_id,
                session_id,
                ..
            } => Some((turn_id.clone(), session_id.clone())),
            _ => None,
        };

        let outcome = process_message(&stores, llm.as_ref(), &reenqueue, &in_flight, msg).await;
        match outcome {
            Ok(result) => {
                if let Some(obs) = &observer {
                    obs.on_write_committed(kind, &result);
                }
                if let (Some(obs), Some((turn_id, session_id))) =
                    (&manifest_observer, &manifest_ids)
                {
                    obs.on_manifest_persisted(turn_id, session_id);
                }
            }
            Err(err) => {
                tracing::error!(
                    target: "memory_writer",
                    kind = kind,
                    error = %err,
                    "writer task: message failed"
                );
                if let Some(obs) = &observer {
                    obs.on_write_failed(kind, &err.to_string());
                }
            }
        }
    }

    tracing::info!(target: "memory_writer", "writer task exiting (channel closed)");
}

async fn process_message(
    stores: &Arc<MemoryStores>,
    llm: Option<&Arc<dyn ConsolidationLlm>>,
    reenqueue: &Reenqueue,
    in_flight: &InFlightRuns,
    msg: WriterMessage,
) -> Result<WriteResult> {
    match msg {
        WriterMessage::UserRemember {
            namespace,
            key,
            content,
            metadata,
            scope,
            ack,
        } => match scope {
            Some(scope) => {
                // A2/A3: scoped user_remember. `WriteMeta` is built with
                // `MemorySource::UserRemember` (trust_score = 1.0) and
                // importance bumped to 0.8 per the legacy `/remember`
                // behaviour. Cross-DB dedup against broader scopes
                // happens inside `MemoryStores::store_scoped`.
                let meta = WriteMeta::for_source(MemorySource::UserRemember).with_importance(0.8);
                let res = stores
                    .store_scoped(&scope, &content, &meta)
                    .await
                    .map(WriteResult::from);
                send_ack(ack, &res);
                res
            }
            None => {
                // Legacy path: namespace/key write for pre-A2 callers.
                // Routes to workspace store (legacy semantics).
                let opts = StoreOptions {
                    importance: 0.8,
                    metadata,
                    ..Default::default()
                };
                let store = stores.workspace().clone();
                let res = store
                    .store_with_options(&namespace, &key, &content, &opts)
                    .await
                    .map(WriteResult::Inserted);
                send_ack(ack, &res);
                res
            }
        },
        WriterMessage::Store {
            namespace,
            key,
            content,
            options,
            ack,
        } => {
            // Legacy namespace/key — workspace store.
            let store = stores.workspace().clone();
            let res = store
                .store_with_options(&namespace, &key, &content, &options)
                .await
                .map(WriteResult::Inserted);
            send_ack(ack, &res);
            res
        }
        WriterMessage::SwarmConsolidate {
            scope,
            content,
            meta,
            ack,
        } => {
            let res = stores
                .store_scoped(&scope, &content, &meta)
                .await
                .map(WriteResult::from);
            send_ack(ack, &res);
            res
        }
        WriterMessage::RetireRunMemories { run_id, ids, ack } => {
            // Run rows live in the workspace store (per StoreKind routing).
            let store = stores.workspace().clone();
            let res = store.retire_run_memories(&run_id, &ids).await.map(|deleted| {
                if deleted == 0 {
                    WriteResult::Skipped
                } else {
                    WriteResult::Inserted(deleted as i64)
                }
            });
            send_ack(ack, &res);
            res
        }
        WriterMessage::PanelEdit {
            op,
            scope_level,
            repo_id,
            ack,
        } => {
            // Route to the DB that owns the row. No workspace fallback:
            // an unresolvable (scope_level, repo_id) pair means we would
            // be mutating an unrelated row that happens to share the id
            // in another DB.
            let res = match store_kind_for_scope(scope_level, repo_id.as_deref()) {
                Some(kind) => match stores.get(&kind).await {
                    Ok(store) => process_panel_edit(stores, &store, op).await,
                    Err(e) => Err(e),
                },
                None => Err(anyhow!(
                    "panel edit: cannot resolve the store owning scope_level \
                     {scope_level} (repo_id {repo_id:?}) — refusing to guess"
                )),
            };
            send_ack(ack, &res);
            res
        }
        WriterMessage::AgentFlag {
            memory_id,
            scope_level,
            repo_id,
            reason,
            ack,
        } => {
            let res =
                process_agent_flag(stores, memory_id, scope_level, repo_id.as_deref(), &reason)
                    .await;
            if let Some(tx) = ack {
                let payload = match &res {
                    Ok(outcome) => Ok(outcome.clone()),
                    Err(e) => Err(e.to_string()),
                };
                let _ = tx.send(payload);
            }
            res.map(|outcome| {
                if outcome.accepted {
                    WriteResult::Inserted(memory_id)
                } else {
                    WriteResult::Skipped
                }
            })
        }
        WriterMessage::TurnComplete {
            session_id,
            turn_id,
            repo_id,
            module_path,
            run_id,
            transcript,
            annotations,
        } => {
            // Annotation flags and extractor rows carry their own scope,
            // which may target any of the three physical DBs — the whole
            // registry goes in so `MemoryStores::store_scoped` can route
            // by `WriteScope::target_store`. History rows and the session
            // ledger stay on the workspace store (see below).
            process_turn_complete(
                stores,
                llm,
                session_id,
                turn_id,
                repo_id,
                module_path,
                run_id,
                transcript,
                annotations,
            )
            .await
        }
        WriterMessage::InjectionManifest {
            turn_id,
            session_id,
            payload,
        } => {
            // S4: persist the manifest, fire-and-forget semantics. Any
            // error is returned to the writer loop which logs it —
            // manifest-write failure never fails the turn.
            // Forensic log lives in the workspace store.
            let store = stores.workspace().clone();
            let id = store
                .store_injection_manifest(&turn_id, &session_id, "chat", &payload)
                .await
                .map_err(|e| anyhow!("persist injection_manifests: {e}"))?;
            Ok(WriteResult::Inserted(id))
        }
        WriterMessage::OutcomeLabel { label } => {
            // Outcome labels live in the workspace store next to the
            // History rows they are keyed to.
            stores
                .workspace()
                .upsert_outcome_label(&label)
                .await
                .map_err(|e| anyhow!("persist turn_outcomes: {e}"))?;
            // The turn's memories were stored before this message: they are
            // enqueued when the answer completes, the review ends later.
            if matches!(
                label.review,
                Some(OutcomeReview::Reverted | OutcomeReview::Undone)
            ) {
                demote_rejected_turn(stores, &label).await;
            }
            Ok(WriteResult::Skipped)
        }
        WriterMessage::Sleeptime { payload } => {
            let cfg = parse_sleeptime_payload(&payload);
            let _ = stores.open_all_folders().await;
            let mut targets: Vec<Arc<MemoryStore>> = Vec::new();
            let workspace_store = stores.workspace().clone();
            targets.push(workspace_store.clone());
            for store in stores.opened_folder_stores().await {
                if !targets.iter().any(|s| Arc::ptr_eq(s, &store)) {
                    targets.push(store);
                }
            }
            let mut last_report = None;
            for store in &targets {
                match super::sleeptime::run_sleeptime(store, &cfg, None).await {
                    Ok(report) => {
                        tracing::info!(
                            target: "memory_sleeptime",
                            run_id = %report.run_id,
                            dry_run = report.dry_run,
                            near_dup_merged = report.near_dup_merged,
                            manifests_pruned = report.manifests_pruned,
                            "sleeptime complete"
                        );
                        last_report = Some(report);
                    }
                    Err(e) => return Err(anyhow!("sleeptime: {e}")),
                }
            }
            if let Some(report) = last_report
                && !report.dry_run
                && let Err(e) = workspace_store
                    .set_meta_value("last_sleeptime_at", &chrono::Utc::now().to_rfc3339())
                    .await
            {
                tracing::warn!(
                    target: "memory_sleeptime",
                    error = %e,
                    "failed to stamp last_sleeptime_at"
                );
            }
            Ok(WriteResult::Skipped)
        }
        WriterMessage::SessionConsolidate {
            session_id,
            repo_id,
            module_path,
            run_id,
            transcript,
            ack,
        } => {
            // Run rows come from the workspace store; the repo / module
            // memories it works on live in the folder store
            // (`writer_session::session_stores`).
            let res = start_session_consolidate(
                stores,
                llm,
                reenqueue,
                in_flight,
                session_id,
                repo_id,
                module_path,
                run_id,
                transcript,
            )
            .await;
            send_ack(ack, &res);
            res
        }
        WriterMessage::SessionConsolidateApply {
            repo_id,
            module_path,
            run_id,
            batch_id,
            candidates,
            parsed,
            ack,
        } => {
            // Release the in-flight slot whatever happens, so a failed
            // run never wedges the conversation out of consolidating
            // again.
            let res = apply_session_consolidate(
                stores,
                repo_id,
                module_path,
                &run_id,
                &batch_id,
                &candidates,
                *parsed,
            )
            .await;
            if let Ok(mut guard) = in_flight.lock() {
                guard.remove(&run_id);
            }
            send_ack(ack, &res);
            res
        }
        WriterMessage::SessionConsolidateAbort {
            run_id,
            batch_id,
            kind,
            error,
        } => {
            let store = stores.workspace().clone();
            let res = abort_session_consolidate(&store, &run_id, &batch_id, &kind, &error).await;
            if let Ok(mut guard) = in_flight.lock() {
                guard.remove(&run_id);
            }
            res
        }
        WriterMessage::ConsolidationRollback { run_id, ack } => {
            let res = rollback_in_every_store(stores, &run_id).await;
            send_ack_typed(Some(ack), &res);
            res.map(|_| WriteResult::Skipped)
        }
        WriterMessage::Restore {
            store,
            deletion_id,
            ack,
        } => {
            // The audit row lives in the store that owned the memory.
            let res = match stores.get(&store).await {
                Ok(owner) => owner.restore_deletion(deletion_id).await,
                Err(e) => Err(e),
            };
            send_ack_typed(ack, &res);
            res.map(|outcome| match outcome {
                super::store::RestoreOutcome::Inserted { new_memory_id, .. } => {
                    WriteResult::Inserted(new_memory_id)
                }
                super::store::RestoreOutcome::Deduplicated {
                    surviving_memory_id,
                    ..
                } => WriteResult::Deduplicated(surviving_memory_id),
                super::store::RestoreOutcome::AlreadyCovered { .. } => WriteResult::AlreadyCovered,
                super::store::RestoreOutcome::Refused { .. } => WriteResult::Skipped,
            })
        }
        WriterMessage::RestoreSince {
            since_sql_offset,
            ack,
        } => {
            let res = stores.restore_deletions_since_all(&since_sql_offset).await;
            send_ack_typed(ack, &res);
            res.map(|_| WriteResult::Skipped)
        }
        WriterMessage::RedactHistory {
            memory_id,
            reason,
            ack,
        } => {
            let store = stores.workspace().clone();
            let res = store.redact_history_row(memory_id, &reason).await;
            send_ack_typed(ack, &res);
            res.map(WriteResult::Inserted)
        }
        WriterMessage::Flush { ack } => {
            // The receive loop intercepts `Flush` as a drain barrier before
            // reaching here; this arm only satisfies match exhaustiveness.
            // Ack defensively in case that ever changes.
            let _ = ack.send(());
            Ok(WriteResult::Skipped)
        }
        WriterMessage::BulkForget {
            filter,
            dry_run,
            reason,
            ack,
        } => {
            let res = stores
                .bulk_forget_all(
                    &filter,
                    dry_run,
                    reason.as_deref(),
                    super::deletions::DeletedBy::UserCommand,
                )
                .await;
            send_ack_typed(ack, &res);
            res.map(|report| {
                if dry_run || report.deleted == 0 {
                    WriteResult::Skipped
                } else {
                    WriteResult::Inserted(report.deleted as i64)
                }
            })
        }
    }
}

/// C2.2: shared `send_ack` helper for variants whose ack carries a
/// non-`WriteResult` payload (e.g. [`super::store::RestoreOutcome`]).
/// Mirrors [`send_ack`] but is generic over the payload so each
/// variant can have its own oneshot type without duplicated code.
fn send_ack_typed<T: Clone>(ack: Option<oneshot::Sender<Result<T, String>>>, res: &Result<T>) {
    if let Some(tx) = ack {
        let payload = match res {
            Ok(v) => Ok(v.clone()),
            Err(e) => Err(e.to_string()),
        };
        let _ = tx.send(payload);
    }
}

/// Resolve sleeptime config from a writer-message payload. Empty
/// payload → defaults; `{"dry_run": true}` flips dry-run.
fn parse_sleeptime_payload(payload: &JsonValue) -> super::sleeptime::SleeptimeConfig {
    let mut cfg = super::sleeptime::SleeptimeConfig::default();
    if let Some(b) = payload.get("dry_run").and_then(|v| v.as_bool()) {
        cfg.dry_run = b;
    }
    if let Some(t) = payload.get("near_dup_threshold").and_then(|v| v.as_f64()) {
        cfg.near_dup_threshold = t as f32;
    }
    cfg
}

/// Dispatch a TUI panel edit through the store (Tier A / A4). `store`
/// is the one that owns the row.
///
/// All four ops enforce the Tier S2 single-consumer invariant — the
/// panel hands the op to the writer task, never calls `MemoryStore`
/// directly.
async fn process_panel_edit(
    stores: &MemoryStores,
    store: &Arc<MemoryStore>,
    op: PanelEditOp,
) -> Result<WriteResult> {
    // C1: the panel cannot mutate history rows. Guard at the writer
    // task before the operation reaches the DB; the SQL immutability
    // trigger added in C1.3 is the second line of defense.
    let target_id = match &op {
        PanelEditOp::Delete { memory_id }
        | PanelEditOp::Pin { memory_id, .. }
        | PanelEditOp::SetScope { memory_id, .. }
        | PanelEditOp::UpdateText { memory_id, .. } => *memory_id,
    };
    if let Some(super::kind::MemoryKind::History) = store.get_memory_kind(target_id).await? {
        return Err(anyhow!(
            "panel cannot edit history row {target_id} — history is append-only \
             (use /forget-history to redact)"
        ));
    }

    match op {
        PanelEditOp::Delete { memory_id } => {
            // C2.1: soft-delete through the audit table so `/restore`
            // can reinstate within the retention window. The history
            // refusal upstream guarantees we never reach this branch
            // for a history row, but soft_delete_memory enforces it
            // again as belt-and-braces.
            match store
                .soft_delete_memory(memory_id, super::deletions::DeletedBy::Panel, None, None)
                .await
            {
                Ok(audit_id) => Ok(WriteResult::Inserted(audit_id)),
                Err(e) => {
                    // Distinguish "row not found" (cosmetic — the
                    // panel's view raced ahead of the user) from a
                    // real failure.
                    if format!("{e}").contains("not found") {
                        Ok(WriteResult::Skipped)
                    } else {
                        Err(e)
                    }
                }
            }
        }
        PanelEditOp::Pin {
            memory_id,
            trust_score,
        } => {
            let clamped = super::trust_defaults::clamp_trust(trust_score);
            store.set_trust_score(memory_id, clamped).await?;
            Ok(WriteResult::Inserted(memory_id))
        }
        PanelEditOp::SetScope {
            memory_id,
            new_scope,
        } => rewrite_panel_row(stores, store, memory_id, Some(new_scope), None).await,
        PanelEditOp::UpdateText {
            memory_id,
            new_text,
        } => rewrite_panel_row(stores, store, memory_id, None, Some(new_text)).await,
    }
}

/// Panel set-scope / edit-text (C4). Writes the replacement **first**,
/// through the registry so it lands in the store that owns its scope,
/// and only then soft-deletes the old row (`DeletedBy::Panel`,
/// restorable). A write that fails or is refused leaves the old row as
/// it was. The old row never counts as a duplicate or as coverage of
/// its own replacement, except that an unchanged row at an unchanged
/// scope deduplicates onto itself, which is a no-op.
async fn rewrite_panel_row(
    stores: &MemoryStores,
    owner: &Arc<MemoryStore>,
    memory_id: i64,
    new_scope: Option<WriteScope>,
    new_text: Option<String>,
) -> Result<WriteResult> {
    let (scope, content, meta) = owner.rewrite_source(memory_id).await?;
    let scope = new_scope.unwrap_or(scope);
    let content = new_text.unwrap_or(content);
    let target = stores.get(&scope.target_store()).await?;
    let same_store = Arc::ptr_eq(&target, owner);

    let new_id = match stores
        .store_scoped_replacing(&scope, &content, &meta, Some((owner, memory_id)))
        .await?
    {
        StoreResult::Deduplicated(n) if same_store && n == memory_id => {
            return Ok(WriteResult::Inserted(memory_id));
        }
        StoreResult::Inserted(n) | StoreResult::Deduplicated(n) => n,
        StoreResult::AlreadyCovered => {
            return Err(anyhow!("already covered at a broader scope; nothing changed"));
        }
    };
    owner
        .soft_delete_memory(
            memory_id,
            super::deletions::DeletedBy::Panel,
            None,
            same_store.then_some(new_id),
        )
        .await?;
    Ok(WriteResult::Inserted(new_id))
}

/// Audit `kind` recorded in `sleeptime_audit` for an applied agent flag.
/// Shares the table with the sleeptime operations so the Tier C2
/// `/forget` audit trail can reverse a demotion by hand — the convention
/// `memory/sleeptime.rs` sets for every trust-changing path.
const AGENT_FLAG_AUDIT_KIND: &str = "agent_flag";

/// Audit `kind` for a memory demoted because the user rejected every change
/// of the turn that wrote it, or undid that turn.
const TURN_REJECTED_AUDIT_KIND: &str = "turn_rejected";

/// D1: demote one memory's trust in response to an agent flag.
///
/// Refuses user-authored and History rows (returns `accepted: false`,
/// which is a successful call). Errors only when the owning store or the
/// row itself cannot be resolved — never falls back to another DB.
async fn process_agent_flag(
    stores: &Arc<MemoryStores>,
    memory_id: i64,
    scope_level: i32,
    repo_id: Option<&str>,
    reason: &str,
) -> Result<AgentFlagOutcome> {
    use super::trust_defaults::{flagged_trust, is_agent_flaggable};

    let kind = store_kind_for_scope(scope_level, repo_id).ok_or_else(|| {
        anyhow!(
            "memory_flag: cannot resolve the store owning scope_level {scope_level} \
             (repo_id {repo_id:?})"
        )
    })?;
    let store = stores.get(&kind).await?;
    let row = store
        .get_memory_row(memory_id)
        .await?
        .ok_or_else(|| anyhow!("memory_flag: no memory {memory_id} in the {kind:?} store"))?;
    // Workspace and run rows share a DB (and an aliased folder DB is the
    // workspace DB): the id must name a row at the requested level.
    if row.scope_level != scope_level {
        return Err(anyhow!(
            "memory_flag: memory {memory_id} in the {kind:?} store is at scope level {}, \
             not {scope_level}",
            row.scope_level
        ));
    }

    if !is_agent_flaggable(row.source) {
        return Ok(AgentFlagOutcome {
            accepted: false,
            detail: format!("{} rows are not agent-flaggable", row.source.as_str()),
        });
    }

    let prior = row.trust_score;
    let next = flagged_trust(row.source, prior);
    let payload = serde_json::json!({
        "memory_id": memory_id,
        "scope_level": scope_level,
        "repo_id": repo_id,
        "source": row.source.as_str(),
        "trust_before": prior,
        "trust_after": next,
        "reason": reason,
    });
    set_trust_with_audit(&store, &row, next, AGENT_FLAG_AUDIT_KIND, &payload).await?;
    Ok(AgentFlagOutcome {
        accepted: true,
        detail: format!("trust {prior:.2} → {next:.2}"),
    })
}

/// Set one row's trust and write the `kind` audit row that holds the value
/// from before. Without that row the change could not be reversed, which no
/// other trust-changing path in the codebase allows.
async fn set_trust_with_audit(
    store: &MemoryStore,
    row: &super::store::MemoryRow,
    next: f32,
    kind: &str,
    payload: &JsonValue,
) -> Result<()> {
    store.set_trust_score(row.id, next).await?;
    if let Err(e) = store
        .log_sleeptime_audit(kind, kind, Some(row.id), None, &payload.to_string(), false)
        .await
    {
        tracing::warn!(
            target: "memory_writer",
            memory_id = row.id,
            kind = kind,
            error = %e,
            "trust change audit row write failed"
        );
    }
    tracing::info!(
        target: "memory_writer",
        memory_id = row.id,
        kind = kind,
        source = row.source.as_str(),
        trust_before = row.trust_score,
        trust_after = next,
        "memory trust lowered"
    );
    Ok(())
}

/// The user rejected every file of a turn, or undid it: lower the trust of
/// the memories that turn wrote, as `memory_flag` does.
///
/// A flag picks its own scope, so the rows can be in any store. Rows the user
/// wrote, preferences and History are left alone (a preference says something
/// about the user, not about the rejected change). A row is demoted at most
/// once per turn, so an undo after a rejection changes nothing, and neither
/// does a later label on a row whose trust the user raised again. Memories a
/// demoted row replaced are put back in play. Best effort: the label is stored
/// already, and a store that fails is only logged.
async fn demote_rejected_turn(stores: &Arc<MemoryStores>, label: &OutcomeLabel) {
    let turn = history_tag(&label.session_id, &label.turn_id);
    if let Err(e) = stores.open_all_folders().await {
        tracing::warn!(
            target: "memory_writer",
            turn = %turn,
            error = %e,
            "rejected turn: not every folder store could be opened"
        );
    }
    for store in stores.opened_stores().await {
        if let Err(e) = demote_rejected_turn_in(&store, &turn, label).await {
            tracing::warn!(
                target: "memory_writer",
                turn = %turn,
                error = %e,
                "rejected turn: its memories keep their trust in one store"
            );
        }
    }
}

async fn demote_rejected_turn_in(
    store: &MemoryStore,
    turn: &str,
    label: &OutcomeLabel,
) -> Result<()> {
    use super::trust_defaults::{flagged_trust, is_agent_flaggable};

    for id in store
        .live_ids_of_turn_without_audit(turn, TURN_REJECTED_AUDIT_KIND)
        .await?
    {
        let Some(row) = store.get_memory_row(id).await? else {
            continue;
        };
        if !is_agent_flaggable(row.source)
            || row.kind == super::kind::MemoryKind::History
            || row.memory_type == super::scope::MemoryType::Preference
        {
            continue;
        }
        let next = flagged_trust(row.source, row.trust_score);
        if next >= row.trust_score {
            continue;
        }
        let payload = serde_json::json!({
            "memory_id": id,
            "scope_level": row.scope_level,
            "source": row.source.as_str(),
            "trust_before": row.trust_score,
            "trust_after": next,
            "turn": turn,
            "review": label.review.map(OutcomeReview::as_str),
        });
        set_trust_with_audit(store, &row, next, TURN_REJECTED_AUDIT_KIND, &payload).await?;
        store.reinstate_replaced_by(id, Some(turn)).await?;
    }
    Ok(())
}

/// Per-turn memory path (Tier S / S3).
///
/// The History row and, for an annotated turn, the session-ledger row and
/// the block's flags are written first. A `<turn_annotations>` block that
/// parses — even with no flags — ends the turn there: `Inserted(last flag
/// id)` or `Skipped`, with no extractor call and no raw fallback row. Only
/// a turn without a parseable block runs the extractor:
///
/// Flow:
/// 1. Invoke the configured `ConsolidationLlm` against the version-pinned
///    extractor prompt.
/// 2. Parse 0–5 candidates; drop below-threshold importance.
/// 3. Resolve each `scope_hint` to a concrete `WriteScope`, build
///    `WriteMeta` with `source="llm_extracted"` + `trust=Medium`, and
///    call `MemoryStores::store_scoped`, which routes the row to the DB
///    named by [`WriteScope::target_store`] and then delegates to that
///    store's own SHA + cosine dedup (see `stores.rs` / `store.rs`).
///
/// Scope routing matters here: a flag or extraction declaring `global` /
/// `repo` / `module` scope belongs in the global or folder DB. Writing it
/// to the workspace DB makes it unreachable — retrieval asks the global
/// store for Global-level rows and folder stores for Repo/Module-level
/// rows (`MemoryStores::multi_scope_retrieve`).
/// 4. On LLM unavailable / JSON parse failure: write one Run-scope raw
///    record so the turn is never lost.
///
/// **Never blocks the chat event loop** — this runs inside the writer
/// task, which the chat path enqueues into and returns from immediately.
/// Per-stage latency is logged via `tracing` with a correlation id built
/// from `turn_id` for post-hoc perf work.
#[allow(clippy::too_many_arguments)]
async fn process_turn_complete(
    stores: &Arc<MemoryStores>,
    llm: Option<&Arc<dyn ConsolidationLlm>>,
    session_id: String,
    turn_id: String,
    repo_id: String,
    module_path: Option<String>,
    run_id: String,
    transcript: String,
    annotations: Option<JsonValue>,
) -> Result<WriteResult> {
    use super::annotations as ann_mod;
    use super::extractor;

    let started = std::time::Instant::now();

    // ── C1: persist the immutable History row first ───────────────────
    //
    // Every TurnComplete now also writes a `kind = history` row carrying
    // the verbatim transcript at Run scope. The row is the source of
    // truth for every derived record. Plan §C1: "History-write failure
    // does not lose records and vice versa." We capture errors but
    // never propagate — the annotations and extractor paths below still
    // run even if this write fails.
    //
    // History rows are Run scope, which routes to the workspace store by
    // definition (`store_kind_for_scope`), so this one stays store-local.
    let history_id = write_history_row(
        stores.workspace(),
        &session_id,
        &turn_id,
        &repo_id,
        &run_id,
        &transcript,
    )
    .await
    .unwrap_or_else(|e| {
        tracing::warn!(
            target: "memory_history",
            turn_id = %turn_id,
            error = %e,
            "history-row write failed; proceeding to extractor path"
        );
        None
    });
    if let Some(id) = history_id {
        tracing::debug!(
            target: "memory_history",
            turn_id = %turn_id,
            history_id = id,
            "history row persisted"
        );
    }
    // Provenance (v19): every row derived from this turn points back at
    // its History row by tag — only when that row exists.
    let source_turn = history_id.map(|_| history_tag(&session_id, &turn_id));

    // ── A1: persist session-ledger row + annotated flags ─────────────
    //
    // `annotations` is `Some(serde_json::Value)` when the chat path
    // parsed a `<turn_annotations>` block. The writer task:
    //   1. persists `session_thread` + `open_questions` to
    //      `session_ledger_turns` (audit only; read by `session_ledger_for`),
    //   2. inserts each flag as an `LlmAnnotated` memory through
    //      `store_scoped` (SHA-256 + cosine dedup lives inside the
    //      store, so same-content-at-broader-scope is still a no-op).
    //
    // A block that parses — even one with no flags — is the agent's own
    // account of what the turn taught, so it replaces the extractor: no
    // LLM call and no raw fallback row (early return below). Only a
    // missing or unparseable block runs the extractor.
    let mut annotated_ids: Vec<i64> = Vec::new();
    let mut annotations_parsed = false;
    if let Some(raw) = &annotations {
        match serde_json::from_value::<ann_mod::TurnAnnotations>(raw.clone()) {
            Ok(parsed) => {
                annotations_parsed = true;
                // Persist session ledger row (best-effort). The ledger is
                // workspace-level bookkeeping, not a scoped memory.
                let annotations_json = serde_json::to_string(&parsed).ok();
                if let Err(e) = stores
                    .workspace()
                    .store_session_ledger_turn(
                        &session_id,
                        &turn_id,
                        parsed.session_thread.as_deref(),
                        &parsed.open_questions,
                        annotations_json.as_deref(),
                    )
                    .await
                {
                    tracing::warn!(
                        target: "memory_annotations",
                        turn_id = %turn_id,
                        error = %e,
                        "session_ledger write failed"
                    );
                }

                // Insert each flag as an LlmAnnotated memory.
                for f in &parsed.flags {
                    let ext_shape = super::extractor::ExtractedMemory {
                        kind: f.kind.clone(),
                        scope_hint: f.scope.clone(),
                        text: f.text.clone(),
                        importance: f.importance,
                        refs: f.refs.clone(),
                    };
                    let mut meta = super::extractor::build_annotated_write_meta(&ext_shape);
                    if let Some(t) = &source_turn {
                        meta = meta.with_source_turn(t.clone());
                    }
                    // A flag that names memories it corrects replaces them;
                    // when none of its refs resolves it is stored as usual.
                    if !f.supersedes.is_empty()
                        && let Some(inserted) = store_replacing_flag(
                            stores,
                            f,
                            &meta,
                            &repo_id,
                            &session_id,
                            &turn_id,
                        )
                        .await
                    {
                        annotated_ids.extend(inserted);
                        continue;
                    }
                    let scope = extractor::resolve_scope(
                        &f.scope,
                        &repo_id,
                        module_path.as_deref(),
                        &run_id,
                    );
                    match stores.store_scoped(&scope, &f.text, &meta).await {
                        Ok(super::scope::StoreResult::Inserted(id)) => {
                            annotated_ids.push(id);
                        }
                        Ok(_) => {}
                        Err(e) => {
                            tracing::warn!(
                                target: "memory_annotations",
                                turn_id = %turn_id,
                                error = %e,
                                "annotated flag store_scoped failed"
                            );
                        }
                    }
                }
            }
            Err(e) => {
                // The JSON shape didn't match — metric this so prompt
                // drift is visible. Fall through to extractor-only.
                tracing::warn!(
                    target: "memory_annotations",
                    turn_id = %turn_id,
                    error = %e,
                    "annotations parse failed — falling through to extractor"
                );
            }
        }
    }
    if annotations_parsed {
        tracing::debug!(
            target: "memory_annotations",
            turn_id = %turn_id,
            inserted = annotated_ids.len(),
            "annotated turn — extractor skipped"
        );
        return Ok(annotated_ids
            .last()
            .map_or(WriteResult::Skipped, |id| WriteResult::Inserted(*id)));
    }

    // ── 1. LLM extraction (or fallback) ──────────────────────────────
    let extractions = match llm {
        Some(llm) => match tokio::time::timeout(
            EXTRACTOR_TIMEOUT,
            extractor::extract(llm.as_ref(), &transcript),
        )
        .await
        .unwrap_or_else(|_| {
            Err(anyhow!(
                "extractor timed out after {} ms",
                EXTRACTOR_TIMEOUT.as_millis()
            ))
        }) {
            Ok(items) => {
                tracing::info!(
                    target: "memory_extractor",
                    turn_id = %turn_id,
                    session_id = %session_id,
                    extracted = items.len(),
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "extractor succeeded"
                );
                items
            }
            Err(e) => {
                tracing::warn!(
                    target: "memory_extractor",
                    turn_id = %turn_id,
                    error = %e,
                    "extractor failed — writing Run-scope fallback"
                );
                return fallback_raw_turn(
                    stores.workspace(),
                    &repo_id,
                    &run_id,
                    &transcript,
                    source_turn.clone(),
                )
                .await;
            }
        },
        None => {
            tracing::debug!(
                target: "memory_extractor",
                turn_id = %turn_id,
                "no ConsolidationLlm configured — writing Run-scope fallback"
            );
            return fallback_raw_turn(
                stores.workspace(),
                &repo_id,
                &run_id,
                &transcript,
                source_turn.clone(),
            )
            .await;
        }
    };

    if extractions.is_empty() {
        tracing::info!(
            target: "memory_extractor",
            turn_id = %turn_id,
            "extractor produced 0 memories"
        );
        return Ok(WriteResult::Skipped);
    }

    // ── 2. Dedup + insert each extraction ────────────────────────────
    let mut last_result = WriteResult::Skipped;
    let mut inserted_count = 0usize;
    for ext in extractions {
        let scope =
            extractor::resolve_scope(&ext.scope_hint, &repo_id, module_path.as_deref(), &run_id);
        let mut meta = extractor::build_write_meta(&ext, extractor::PROMPT_VERSION);
        if let Some(t) = &source_turn {
            meta = meta.with_source_turn(t.clone());
        }
        match stores.store_scoped(&scope, &ext.text, &meta).await {
            Ok(res) => {
                if matches!(res, super::scope::StoreResult::Inserted(_)) {
                    inserted_count += 1;
                }
                last_result = WriteResult::from(res);
            }
            Err(e) => {
                tracing::warn!(
                    target: "memory_extractor",
                    turn_id = %turn_id,
                    kind = %ext.kind,
                    error = %e,
                    "extractor: store_scoped failed for one extraction"
                );
            }
        }
    }

    tracing::info!(
        target: "memory_extractor",
        turn_id = %turn_id,
        inserted = inserted_count,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "extractor turn complete"
    );

    Ok(last_result)
}

/// Batch-id prefix of the audit rows a `supersedes` flag writes
/// (`replace-<turn_id>`). They share the consolidation audit trail so
/// `/consolidate rollback` can undo them, but they are not consolidator
/// runs: the consolidator's own history leaves them out.
pub(crate) const REPLACE_BATCH_PREFIX: &str = "replace-";

/// Undo one consolidation batch wherever its audit rows are. Session
/// consolidation writes to the workspace store, but a turn's replacements
/// (`replace-<turn_id>`) land in the store of each memory they retire, so
/// every store that holds rows for the batch is rolled back and the
/// outcomes are merged.
async fn rollback_in_every_store(
    stores: &Arc<MemoryStores>,
    batch_key: &str,
) -> Result<RollbackOutcome> {
    if let Err(e) = stores.open_all_folders().await {
        tracing::warn!(
            target: "memory_consolidator",
            error = %e,
            "could not open every folder store; rolling back in the opened ones"
        );
    }
    let mut merged: Option<RollbackOutcome> = None;
    let mut errors: Vec<anyhow::Error> = Vec::new();
    for store in stores.opened_stores().await {
        match store.consolidation_audit_for_batch(batch_key).await {
            Ok(rows) if rows.is_empty() => continue,
            Ok(_) => {}
            Err(e) => {
                errors.push(e);
                continue;
            }
        }
        match process_consolidation_rollback(&store, batch_key).await {
            Ok(outcome) => match merged.as_mut() {
                None => merged = Some(outcome),
                Some(m) => {
                    m.reversed += outcome.reversed;
                    m.skipped += outcome.skipped;
                    m.failed.extend(outcome.failed);
                }
            },
            Err(e) => errors.push(e),
        }
    }
    match merged {
        Some(mut outcome) => {
            outcome.failed.extend(errors.iter().map(|e| format!("{e:#}")));
            Ok(outcome)
        }
        None => match errors.into_iter().next() {
            Some(e) => Err(e),
            None => Err(anyhow!(
                "no consolidation run '{batch_key}' found in the audit trail"
            )),
        },
    }
}

/// Store a flag that names the memories it corrects (`supersedes`) and
/// retire them in its favour.
///
/// Each ref is looked up in the global, workspace, turn-folder and every
/// opened store; a ref whose matches carry different content is ambiguous
/// and ignored. `None` when no ref resolves — the caller stores the flag as
/// usual. Otherwise the new fact is written at the **first** match's scope,
/// in that match's store, so `superseded_by` stays inside one DB; matches in
/// other stores are left in place. Returns the id of a newly inserted row.
///
/// Every retired (or not retired) memory gets one audit row in batch
/// `replace-<turn_id>`, so `/consolidate rollback replace-<turn_id>` undoes
/// the turn's replacements. Only the first applied row of a flag names the
/// new row, and only when it was inserted: rollback walks rows in reverse,
/// reinstates every retired memory first and then deletes the replacement —
/// never a row that existed before.
async fn store_replacing_flag(
    stores: &Arc<MemoryStores>,
    flag: &super::annotations::AnnotationFlag,
    meta: &WriteMeta,
    repo_id: &str,
    session_id: &str,
    turn_id: &str,
) -> Option<Option<i64>> {
    use super::scope::StoreKind;
    use super::store::RefMatch;
    use super::store::consolidation_ops::ConsolidationAuditRow;

    let mut candidates: Vec<Arc<MemoryStore>> =
        vec![stores.global().clone(), stores.workspace().clone()];
    if let Ok(folder) = stores
        .get(&StoreKind::Folder {
            repo_id: repo_id.to_string(),
        })
        .await
    {
        candidates.push(folder);
    }
    candidates.extend(stores.opened_stores().await);
    let mut searched: Vec<Arc<MemoryStore>> = Vec::new();
    for store in candidates {
        if !searched.iter().any(|s| Arc::ptr_eq(s, &store)) {
            searched.push(store);
        }
    }

    let mut olds: Vec<(Arc<MemoryStore>, RefMatch)> = Vec::new();
    for memory_ref in &flag.supersedes {
        let memory_ref = memory_ref.trim();
        let mut hits: Vec<(Arc<MemoryStore>, RefMatch)> = Vec::new();
        for store in &searched {
            match store.find_by_ref(memory_ref).await {
                Ok(found) => hits.extend(found.into_iter().map(|m| (store.clone(), m))),
                Err(e) => tracing::warn!(
                    target: "memory_annotations",
                    turn_id,
                    memory_ref,
                    error = %e,
                    "supersedes lookup failed in one store"
                ),
            }
        }
        let contents: std::collections::HashSet<&str> =
            hits.iter().map(|(_, m)| m.content_hash.as_str()).collect();
        if contents.len() > 1 {
            tracing::warn!(
                target: "memory_annotations",
                turn_id,
                memory_ref,
                matches = contents.len(),
                "supersedes ref names several different memories; ignored"
            );
            continue;
        }
        for hit in hits {
            if !olds
                .iter()
                .any(|(s, m)| Arc::ptr_eq(s, &hit.0) && m.id == hit.1.id)
            {
                olds.push(hit);
            }
        }
    }
    let (target, scope) = {
        let (store, first) = olds.first()?;
        (store.clone(), first.write_scope()?)
    };

    let ignore: Vec<i64> = olds
        .iter()
        .filter(|(s, _)| Arc::ptr_eq(s, &target))
        .map(|(_, m)| m.id)
        .collect();
    let (new_id, inserted, failure) = match target
        .store_scoped_replacing(&scope, &flag.text, meta, &ignore)
        .await
    {
        Ok(StoreResult::Inserted(id)) => (Some(id), true, None),
        Ok(StoreResult::Deduplicated(id)) => (Some(id), false, None),
        Ok(StoreResult::AlreadyCovered) => (
            None,
            false,
            Some("the new text is already covered at a broader scope".to_string()),
        ),
        Err(e) => (None, false, Some(format!("storing the replacement: {e:#}"))),
    };

    let batch_id = format!("{REPLACE_BATCH_PREFIX}{turn_id}");
    let scope_label = scope.to_path_string();
    let mut named_new = false;
    for (store, old) in &olds {
        let (applied, error, memory_id) = if !Arc::ptr_eq(store, &target) {
            (
                false,
                Some("in another memory store than the replacement; not retired".to_string()),
                None,
            )
        } else if let Some(reason) = &failure {
            (false, Some(reason.clone()), None)
        } else if let Some(new) = new_id.filter(|new| *new != old.id) {
            match target.supersede_memory(old.id, new).await {
                Ok(_) => {
                    let memory_id = (inserted && !named_new).then_some(new);
                    named_new = true;
                    (true, None, memory_id)
                }
                Err(e) => (false, Some(format!("{e:#}")), None),
            }
        } else {
            (
                false,
                Some("the new text is this memory; nothing to retire".to_string()),
                None,
            )
        };
        let op_json = serde_json::json!({
            "ref": super::retrieval::memory_ref(&old.content_hash),
            "text": flag.text,
        })
        .to_string();
        if let Err(e) = target
            .log_consolidation_audit(ConsolidationAuditRow {
                run_id: session_id,
                batch_id: &batch_id,
                kind: "supersede",
                memory_id,
                related_id: Some(old.id),
                op_json: &op_json,
                before_json: None,
                after_json: None,
                applied,
                error: error.as_deref(),
                prompt_version: "turn_annotations",
                scope: &scope_label,
                expected_outcome: None,
            })
            .await
        {
            tracing::warn!(
                target: "memory_annotations",
                turn_id,
                error = %e,
                "could not record the replacement audit row"
            );
        }
        if let Some(error) = error {
            tracing::info!(
                target: "memory_annotations",
                turn_id,
                old_id = old.id,
                %error,
                "superseded memory left in place"
            );
        }
    }
    Some(if inserted { new_id } else { None })
}

/// The History tag of one turn: `history:{session_id}:{turn_id}`. Derived
/// rows store it as `source_turn`; outcome labels are keyed the same way.
pub(crate) fn history_tag(session_id: &str, turn_id: &str) -> String {
    format!("history:{session_id}:{turn_id}")
}

/// C1: write a `kind = history` row carrying the verbatim transcript
/// for one chat turn, plus the provenance bundle (`session_id`, `turn_id`,
/// `manifest_id` cross-ref) as a tag-encoded payload so the panel can
/// navigate to the matching S4 manifest. Returns the inserted row id
/// when the write produces a fresh row, `None` otherwise (dedup is
/// disabled for history but the path still passes through `store_scoped`
/// for consistency).
async fn write_history_row(
    store: &Arc<MemoryStore>,
    session_id: &str,
    turn_id: &str,
    repo_id: &str,
    run_id: &str,
    transcript: &str,
) -> Result<Option<i64>> {
    use super::kind::MemoryKind;
    use super::scope::{MemoryType, WriteMeta, WriteScope};
    use super::trust_defaults::MemorySource;

    let scope = WriteScope::Run {
        repo_id: repo_id.to_string(),
        run_id: run_id.to_string(),
    };
    // The tag carries the navigational keys (session_id + turn_id) so
    // the panel can join history rows to manifests without an extra
    // index. Trust = 1.0 from `RawTranscript`. Importance is high
    // because History rows are the audit trail; B4-style decay does
    // not apply since they're not injected into chat anyway.
    let meta = WriteMeta::for_source(MemorySource::RawTranscript)
        .with_kind(MemoryKind::History)
        .with_type(MemoryType::Factual)
        .with_importance(1.0)
        .with_tag(history_tag(session_id, turn_id));

    let res = store
        .store_scoped(&scope, transcript, &meta)
        .await
        .map_err(|e| anyhow!("history store_scoped: {e}"))?;
    Ok(match res {
        super::scope::StoreResult::Inserted(id) => Some(id),
        super::scope::StoreResult::Deduplicated(id) => Some(id),
        super::scope::StoreResult::AlreadyCovered => None,
    })
}

/// Last-resort write for `TurnComplete` when extraction can't run (LLM
/// down, parse error, no backend configured). Writes a single Run-scope
/// record with the raw transcript so the turn isn't lost — consolidation
/// passes can upgrade or prune it later.
///
/// Run scope always resolves to the workspace store, so this takes the
/// concrete store rather than the registry.
async fn fallback_raw_turn(
    store: &Arc<MemoryStore>,
    repo_id: &str,
    run_id: &str,
    transcript: &str,
    source_turn: Option<String>,
) -> Result<WriteResult> {
    use super::scope::{MemoryType, WriteMeta, WriteScope};
    use super::trust_defaults::MemorySource;
    let scope = WriteScope::Run {
        repo_id: repo_id.to_string(),
        run_id: run_id.to_string(),
    };
    // A3: fallback writes — LLM extractor failed, so the record carries
    // the extractor's provenance but a lower importance. Trust_score
    // defaults to 0.6 via `LlmExtracted`; no need to override.
    let meta = WriteMeta::for_source(MemorySource::LlmExtracted)
        .with_type(MemoryType::Factual)
        .with_importance(0.4)
        .with_tag("turn_fallback");
    let meta = match source_turn {
        Some(t) => meta.with_source_turn(t),
        None => meta,
    };
    let trimmed = truncate_transcript(transcript, 2000);
    let res = store
        .store_scoped(&scope, &trimmed, &meta)
        .await
        .map_err(|e| anyhow!("fallback store_scoped: {e}"))?;
    Ok(WriteResult::from(res))
}

fn truncate_transcript(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let cut: String = s.chars().take(max_chars).collect();
        format!("{cut}…")
    }
}

fn send_ack(ack: Option<oneshot::Sender<Result<WriteResult, String>>>, res: &Result<WriteResult>) {
    if let Some(tx) = ack {
        let payload = match res {
            Ok(r) => Ok(r.clone()),
            Err(e) => Err(e.to_string()),
        };
        let _ = tx.send(payload);
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use std::sync::Mutex as StdMutex;

    use super::*;
    use crate::memory::embedder::Embedder;

    /// Every setting the scheduler, `/sleep` and `--sleep` resolve must
    /// survive the trip through the writer payload; an empty payload
    /// keeps trust adjustment off.
    #[test]
    fn sleeptime_payload_round_trips_config() {
        let cfg = super::super::sleeptime::SleeptimeConfig {
            dry_run: true,
            near_dup_threshold: 0.8,
            ..Default::default()
        };
        let parsed = parse_sleeptime_payload(&cfg.to_payload());
        assert!(parsed.dry_run);
        assert!((parsed.near_dup_threshold - 0.8).abs() < 1e-6);
        let empty = parse_sleeptime_payload(&serde_json::json!({}));
        assert!(!empty.dry_run);
        assert!((empty.near_dup_threshold - 0.92).abs() < 1e-6);
    }

    /// Minimal in-memory embedder for tests — content-addressed so dedup
    /// against the store has a deterministic but non-zero vector.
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

    #[derive(Default)]
    struct RecordingObserver {
        events: StdMutex<Vec<String>>,
    }

    impl MemoryObserver for RecordingObserver {
        fn on_write_enqueued(&self, kind: &str) {
            self.events.lock().unwrap().push(format!("enqueued:{kind}"));
        }
        fn on_write_committed(&self, kind: &str, _result: &WriteResult) {
            self.events
                .lock()
                .unwrap()
                .push(format!("committed:{kind}"));
        }
        fn on_write_failed(&self, kind: &str, _error: &str) {
            self.events.lock().unwrap().push(format!("failed:{kind}"));
        }
    }

    #[tokio::test]
    async fn user_remember_round_trip_fires_enqueue_then_commit() {
        let embedder = Arc::new(MockEmbedder) as Arc<dyn Embedder>;
        let store = Arc::new(MemoryStore::in_memory(embedder).unwrap());
        let observer = Arc::new(RecordingObserver::default());

        let handle = spawn_writer_task(WriterConfig {
            stores: MemoryStores::from_single_store(store.clone()),
            llm: None,
            observer: Some(observer.clone() as Arc<dyn MemoryObserver>),
            manifest_observer: None,
        });

        let result = handle
            .user_remember("ns", "k1", "hello world", None)
            .await
            .expect("ack within 500ms");

        match result {
            WriteResult::Inserted(id) => assert!(id > 0),
            other => panic!("expected Inserted, got {other:?}"),
        }

        // Give the writer task a moment to run the committed hook (it fires
        // after the ack from within the same message, so a yield is enough).
        tokio::task::yield_now().await;
        // Small wait ensures committed hook records (the ack is sent before
        // the observer call, so in rare scheduling races the observer may
        // log committed after the await returns).
        for _ in 0..10 {
            if observer.events.lock().unwrap().len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let events = observer.events.lock().unwrap().clone();
        assert_eq!(events.len(), 2, "events were: {events:?}");
        assert_eq!(events[0], "enqueued:UserRemember");
        assert_eq!(events[1], "committed:UserRemember");
    }

    #[tokio::test]
    async fn queue_depth_reflects_enqueue_drain() {
        let embedder = Arc::new(MockEmbedder) as Arc<dyn Embedder>;
        let store = Arc::new(MemoryStore::in_memory(embedder).unwrap());
        let handle = spawn_writer_task(WriterConfig {
            stores: MemoryStores::from_single_store(store),
            llm: None,
            observer: None,
            manifest_observer: None,
        });
        // Before any enqueue, depth is 0.
        assert_eq!(handle.queue_depth(), 0);
        let _ = handle
            .user_remember("ns", "k", "c", None)
            .await
            .expect("ack");
        // After the ack round-trip, drained has caught up to enqueued.
        for _ in 0..10 {
            if handle.queue_depth() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(handle.queue_depth(), 0);
    }

    #[test]
    fn writer_message_kind_is_stable() {
        let m = WriterMessage::TurnComplete {
            session_id: "s".into(),
            turn_id: "t".into(),
            repo_id: "repo-1".into(),
            module_path: Some("crates/core".into()),
            run_id: "run-1".into(),
            transcript: "".into(),
            annotations: None,
        };
        assert_eq!(m.kind(), "TurnComplete");
        let m = WriterMessage::OutcomeLabel {
            label: crate::memory::outcome::OutcomeLabel::status(
                crate::memory::outcome::OutcomeOrigin::Chat,
                "s",
                "t",
                crate::memory::outcome::OutcomeStatus::Completed,
                None,
            ),
        };
        assert_eq!(m.kind(), "OutcomeLabel");
    }

    #[tokio::test]
    async fn outcome_label_message_upserts() {
        use crate::memory::outcome::{OutcomeLabel, OutcomeOrigin, OutcomeReview, OutcomeStatus};
        let embedder = Arc::new(MockEmbedder) as Arc<dyn Embedder>;
        let store = Arc::new(MemoryStore::in_memory(embedder).unwrap());
        let handle = spawn_writer_task(WriterConfig {
            stores: MemoryStores::from_single_store(store.clone()),
            llm: None,
            observer: None,
            manifest_observer: None,
        });

        handle
            .outcome_label(OutcomeLabel::status(
                OutcomeOrigin::Chat,
                "conv-o",
                "t-o",
                OutcomeStatus::Completed,
                None,
            ))
            .unwrap();
        handle
            .outcome_label(OutcomeLabel::review(
                OutcomeOrigin::Chat,
                "conv-o",
                "t-o",
                OutcomeReview::Reverted,
                Some(0),
                Some(2),
            ))
            .unwrap();
        handle.flush().await.unwrap();

        let row = store
            .outcome_label("conv-o", "t-o")
            .await
            .unwrap()
            .expect("outcome row");
        assert_eq!(row.status.as_deref(), Some("completed"));
        assert_eq!(row.review.as_deref(), Some("reverted"));
        assert_eq!(row.files_reverted, Some(2));
    }

    /// Stores a turn's rows straight through the registry, then sends the
    /// review label the TUI would send. Global and workspace are separate
    /// databases, so a demotion that looks in one store only is noticed.
    struct RejectedTurn {
        stores: Arc<MemoryStores>,
        handle: WriterHandle,
    }

    impl RejectedTurn {
        fn new() -> Self {
            let embedder = Arc::new(MockEmbedder) as Arc<dyn Embedder>;
            let stores = MemoryStores::for_tests_split_in_memory(embedder).unwrap();
            let handle = spawn_writer_task(WriterConfig {
                stores: stores.clone(),
                llm: None,
                observer: None,
                manifest_observer: None,
            });
            Self { stores, handle }
        }

        async fn row(&self, scope: WriteScope, text: &str, turn: &str, meta: WriteMeta) -> i64 {
            let meta = meta.with_source_turn(history_tag("conv-r", turn));
            match self.stores.store_scoped(&scope, text, &meta).await.unwrap() {
                StoreResult::Inserted(id) => id,
                other => panic!("expected a new row for {text:?}, got {other:?}"),
            }
        }

        async fn review(&self, turn: &str, review: OutcomeReview) {
            use crate::memory::outcome::OutcomeOrigin;
            let label =
                OutcomeLabel::review(OutcomeOrigin::Chat, "conv-r", turn, review, None, None);
            self.handle.outcome_label(label).unwrap();
            self.handle.flush().await.unwrap();
        }

        async fn trust(&self, store: &MemoryStore, id: i64) -> f32 {
            store.get_memory_row(id).await.unwrap().expect("row").trust_score
        }

        async fn audits(&self, store: &MemoryStore, id: i64) -> Vec<JsonValue> {
            store
                .audit_payloads_for_test("turn_rejected", id)
                .await
                .unwrap()
                .iter()
                .map(|p| serde_json::from_str(p).unwrap())
                .collect()
        }
    }

    fn annotated() -> WriteMeta {
        WriteMeta::for_source(MemorySource::LlmAnnotated)
    }

    fn near(a: f64, b: f32) -> bool {
        (a - f64::from(b)).abs() < 1e-4
    }

    #[tokio::test]
    async fn a_rejected_turn_demotes_its_memories_and_writes_an_audit_row() {
        let t = RejectedTurn::new();
        let (workspace, global) = (t.stores.workspace().clone(), t.stores.global().clone());
        let here = t
            .row(WriteScope::Workspace, "aaaa", "t1", annotated())
            .await;
        let everywhere = t.row(WriteScope::Global, "bbbbb", "t1", annotated()).await;
        let other_turn = t
            .row(WriteScope::Workspace, "cccccc", "t2", annotated())
            .await;
        let before = MemorySource::LlmAnnotated.default_trust();
        let after = super::super::trust_defaults::flagged_trust(MemorySource::LlmAnnotated, before);
        assert!(after < before);

        t.review("t1", OutcomeReview::Reverted).await;

        assert_eq!(t.trust(&workspace, here).await, after);
        assert_eq!(t.trust(&global, everywhere).await, after);
        assert_eq!(t.trust(&workspace, other_turn).await, before);
        for (store, id) in [(&workspace, here), (&global, everywhere)] {
            let audits = t.audits(store, id).await;
            assert_eq!(audits.len(), 1);
            assert!(near(audits[0]["trust_before"].as_f64().unwrap(), before));
            assert!(near(audits[0]["trust_after"].as_f64().unwrap(), after));
            assert_eq!(audits[0]["turn"], "history:conv-r:t1");
            assert_eq!(audits[0]["review"], "reverted");
        }
        let label = workspace.outcome_label("conv-r", "t1").await.unwrap();
        assert_eq!(label.unwrap().review.as_deref(), Some("reverted"));
    }

    /// The whole way of a real turn: the annotation block's flags become
    /// memories of the turn, and undoing the turn lowers them.
    #[tokio::test]
    async fn an_undone_turn_demotes_its_memories() {
        let t = RejectedTurn::new();
        let workspace = t.stores.workspace().clone();
        t.handle
            .turn_complete(
                "conv-r",
                "t1",
                "repo-r",
                None,
                "conv-r",
                "USER: q\nASSISTANT: a",
                Some(serde_json::json!({
                    "v": 1,
                    "flags": [{
                        "type": "decision", "importance": 0.8, "scope": "workspace",
                        "text": "the cache key is the sha256 of the file"
                    }]
                })),
            )
            .unwrap();
        t.review("t1", OutcomeReview::Undone).await;

        let (id, _, _) = workspace
            .find_memory_by_tag("llm_annotated:decision")
            .await
            .unwrap()
            .expect("the flag's row");
        assert!(t.trust(&workspace, id).await < MemorySource::LlmAnnotated.default_trust());
        assert_eq!(t.audits(&workspace, id).await[0]["review"], "undone");
        let (history, _, _) = workspace
            .find_memory_by_tag("history:conv-r:t1")
            .await
            .unwrap()
            .expect("the History row");
        assert_eq!(t.trust(&workspace, history).await, 1.0);
    }

    #[tokio::test]
    async fn a_partly_rejected_turn_changes_nothing() {
        let t = RejectedTurn::new();
        let workspace = t.stores.workspace().clone();
        let id = t
            .row(WriteScope::Workspace, "aaaa", "t1", annotated())
            .await;
        for review in [
            OutcomeReview::Partial,
            OutcomeReview::Kept,
            OutcomeReview::NoChanges,
        ] {
            t.review("t1", review).await;
        }
        assert_eq!(
            t.trust(&workspace, id).await,
            MemorySource::LlmAnnotated.default_trust()
        );
        assert!(t.audits(&workspace, id).await.is_empty());
    }

    #[tokio::test]
    async fn a_rejected_turn_leaves_user_rows_and_preferences() {
        use super::super::scope::MemoryType;
        let t = RejectedTurn::new();
        let workspace = t.stores.workspace().clone();
        let user = t
            .row(
                WriteScope::Workspace,
                "aaaa",
                "t1",
                WriteMeta::for_source(MemorySource::UserRemember),
            )
            .await;
        let preference = t
            .row(
                WriteScope::Workspace,
                "bbbbb",
                "t1",
                annotated().with_type(MemoryType::Preference),
            )
            .await;
        let superseded = t
            .row(WriteScope::Workspace, "cccccc", "t1", annotated())
            .await;
        let live = t
            .row(WriteScope::Workspace, "ddddddd", "t1", annotated())
            .await;
        workspace.supersede_memory(superseded, live).await.unwrap();

        t.review("t1", OutcomeReview::Reverted).await;

        let default = MemorySource::LlmAnnotated.default_trust();
        assert_eq!(t.trust(&workspace, user).await, 1.0);
        assert_eq!(t.trust(&workspace, preference).await, default);
        assert_eq!(t.trust(&workspace, superseded).await, default);
        assert!(t.trust(&workspace, live).await < default);
        for id in [user, preference, superseded] {
            assert!(t.audits(&workspace, id).await.is_empty());
        }
    }

    /// What a rejected turn replaced comes back; what it wrote and replaced
    /// itself does not.
    #[tokio::test]
    async fn a_rejected_turn_brings_back_what_it_replaced() {
        let t = RejectedTurn::new();
        let workspace = t.stores.workspace().clone();
        let before = t
            .row(WriteScope::Workspace, "aaaa", "t0", annotated())
            .await;
        let draft = t
            .row(WriteScope::Workspace, "bbbbb", "t1", annotated())
            .await;
        let last = t
            .row(WriteScope::Workspace, "cccccc", "t1", annotated())
            .await;
        workspace.supersede_memory(before, last).await.unwrap();
        workspace.supersede_memory(draft, last).await.unwrap();

        t.review("t1", OutcomeReview::Reverted).await;

        let live: Vec<i64> = workspace
            .search_at_level(&crate::memory::ScopeFilter::Workspace, "aaaa", 10)
            .await
            .unwrap()
            .iter()
            .map(|m| m.id)
            .collect();
        assert!(live.contains(&before), "{live:?}");
        assert!(!live.contains(&draft), "{live:?}");
        let default = MemorySource::LlmAnnotated.default_trust();
        assert_eq!(t.trust(&workspace, before).await, default);
        assert!(t.trust(&workspace, last).await < default);
    }

    /// An undo after a rejection is the same verdict; and a row the user
    /// raised again (the panel's pin) stays where the user put it.
    #[tokio::test]
    async fn a_rejected_turn_is_applied_once() {
        let t = RejectedTurn::new();
        let workspace = t.stores.workspace().clone();
        let id = t
            .row(WriteScope::Workspace, "aaaa", "t1", annotated())
            .await;
        t.review("t1", OutcomeReview::Reverted).await;
        t.review("t1", OutcomeReview::Undone).await;
        assert_eq!(t.audits(&workspace, id).await.len(), 1);

        workspace.set_trust_score(id, 1.0).await.unwrap();
        t.review("t1", OutcomeReview::Undone).await;
        assert_eq!(t.trust(&workspace, id).await, 1.0);
        assert_eq!(t.audits(&workspace, id).await.len(), 1);
    }

    #[tokio::test]
    async fn flush_barrier_drains_prior_messages() {
        let embedder = Arc::new(MockEmbedder) as Arc<dyn Embedder>;
        let store = Arc::new(MemoryStore::in_memory(embedder).unwrap());
        let handle = spawn_writer_task(WriterConfig {
            stores: MemoryStores::from_single_store(store.clone()),
            llm: None,
            observer: None,
            manifest_observer: None,
        });

        handle
            .enqueue(WriterMessage::InjectionManifest {
                turn_id: "t-flush".into(),
                session_id: "conv-flush".into(),
                payload: serde_json::json!({
                    "schema_version": 1,
                    "query_text": "x",
                    "selected_ids": [],
                }),
            })
            .unwrap();

        // No polling: `flush` must not resolve until the FIFO-prior write
        // has been fully processed.
        handle.flush().await.unwrap();

        let rows = store.recent_manifests(10).await.unwrap();
        assert_eq!(rows.len(), 1, "flush must guarantee the prior write landed");
        assert_eq!(rows[0].turn_id, "t-flush");
        assert_eq!(handle.queue_depth(), 0);
    }

    #[tokio::test]
    async fn injection_manifest_round_trip_persists_row() {
        let embedder = Arc::new(MockEmbedder) as Arc<dyn Embedder>;
        let store = Arc::new(MemoryStore::in_memory(embedder).unwrap());
        let handle = spawn_writer_task(WriterConfig {
            stores: MemoryStores::from_single_store(store.clone()),
            llm: None,
            observer: None,
            manifest_observer: None,
        });

        let payload = serde_json::json!({
            "schema_version": 1,
            "query_text": "hello",
            "selected_ids": [1, 2, 3],
        });
        handle
            .enqueue(WriterMessage::InjectionManifest {
                turn_id: "t-1".into(),
                session_id: "conv-1".into(),
                payload,
            })
            .unwrap();

        // Drain — the writer task is async, so poll briefly.
        for _ in 0..20 {
            if !store.recent_manifests(10).await.unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let rows = store.recent_manifests(10).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].turn_id, "t-1");
        assert_eq!(rows[0].session_id, "conv-1");
        assert_eq!(rows[0].source_channel, "chat");
        let parsed: serde_json::Value = serde_json::from_str(&rows[0].payload).unwrap();
        assert_eq!(parsed["query_text"], "hello");
    }

    #[tokio::test]
    async fn a1_turn_complete_with_annotations_writes_flags_and_ledger() {
        // Plan §A1 acceptance: `<turn_annotations>` flags appear in
        // memory tagged `source = llm_annotated`, `trust_score = 0.7`;
        // `session_thread` + `open_questions` land in the ledger.
        let embedder = Arc::new(MockEmbedder) as Arc<dyn Embedder>;
        let store = Arc::new(MemoryStore::in_memory(embedder).unwrap());
        let handle = spawn_writer_task(WriterConfig {
            stores: MemoryStores::from_single_store(store.clone()),
            llm: None,
            observer: None,
            manifest_observer: None,
        });

        let payload = serde_json::json!({
            "v": 1,
            "flags": [
                { "type": "decision", "text": "use git2, never shell git",
                  "importance": 0.9, "scope": "repo", "refs": ["src/git.rs"] }
            ],
            "session_thread": "git backend choice",
            "open_questions": ["what about submodules?"]
        });
        handle
            .turn_complete(
                "conv-1",
                "t-a1",
                "repo-1",
                Some("crates/core".to_string()),
                "conv-1",
                "USER: ...\nASSISTANT: ...",
                Some(payload),
            )
            .unwrap();

        // Allow the async writer task to drain.
        for _ in 0..20 {
            if handle.queue_depth() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let rows = store.session_ledger_for("conv-1", 10).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].turn_id, "t-a1");
        assert_eq!(
            rows[0].session_thread.as_deref(),
            Some("git backend choice")
        );
        assert_eq!(rows[0].open_questions(), vec!["what about submodules?"]);

        // The flag landed as an llm_annotated memory with trust_score 0.7
        // in the concrete repo scope threaded through TurnComplete.
        use crate::memory::ScopeFilter;
        let hits = store
            .search_at_level(
                &ScopeFilter::Repo {
                    repo_id: "repo-1".to_string(),
                },
                "",
                10,
            )
            .await
            .unwrap();
        let annotated = hits
            .iter()
            .find(|m| m.source == crate::memory::MemorySource::LlmAnnotated);
        assert!(
            annotated.is_some(),
            "expected llm_annotated memory; got {:?}",
            hits.iter()
                .map(|m| (m.source, &m.content))
                .collect::<Vec<_>>()
        );
        let annotated = annotated.unwrap();
        assert!((annotated.trust_score - 0.7).abs() < 1e-6);
    }

    #[tokio::test]
    async fn turn_complete_without_llm_writes_run_scope_fallback() {
        let embedder = Arc::new(MockEmbedder) as Arc<dyn Embedder>;
        let store = Arc::new(MemoryStore::in_memory(embedder).unwrap());
        let handle = spawn_writer_task(WriterConfig {
            stores: MemoryStores::from_single_store(store.clone()),
            llm: None,
            observer: None,
            manifest_observer: None,
        });

        handle
            .turn_complete(
                "conv-1",
                "t-fallback",
                "repo-1",
                Some("crates/core".to_string()),
                "conv-1",
                "USER: hello\nASSISTANT: hi back",
                None,
            )
            .unwrap();

        // The fallback inserts at Run scope; wait for drain.
        tokio::time::sleep(Duration::from_millis(80)).await;

        // The fallback writes at Run scope with the provided repo/run id.
        assert_eq!(handle.queue_depth(), 0);
    }

    /// C1.2: TurnComplete writes a `kind = history` row carrying the
    /// verbatim transcript at Run scope, regardless of whether the
    /// extractor LLM is configured (None here).
    #[tokio::test]
    async fn c1_turn_complete_writes_history_row() {
        let embedder = Arc::new(MockEmbedder) as Arc<dyn Embedder>;
        let store = Arc::new(MemoryStore::in_memory(embedder).unwrap());
        let handle = spawn_writer_task(WriterConfig {
            stores: MemoryStores::from_single_store(store.clone()),
            llm: None,
            observer: None,
            manifest_observer: None,
        });

        let transcript = "USER: c1 history check\nASSISTANT: ack";
        handle
            .turn_complete(
                "conv-c1", "t-c1", "repo-c1", None, "conv-c1", transcript, None,
            )
            .unwrap();

        // Drain.
        for _ in 0..40 {
            if handle.queue_depth() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // Read the row through the public lookup and assert it
        // carries the History kind with the transcript intact.
        let tag = "history:conv-c1:t-c1";
        let found = store
            .find_memory_by_tag(tag)
            .await
            .expect("lookup ok")
            .expect("history row must exist");
        let (id, kind, content) = found;
        assert!(id > 0);
        assert_eq!(kind, super::super::kind::MemoryKind::History);
        assert_eq!(content, transcript);

        // get_memory_kind matches.
        let by_id = store.get_memory_kind(id).await.unwrap();
        assert_eq!(by_id, Some(super::super::kind::MemoryKind::History));
    }

    /// Provenance (v19): an annotated flag keeps its `refs` and points
    /// back at the turn's History row through `source_turn`.
    #[tokio::test]
    async fn turn_complete_persists_refs_and_source_turn() {
        let embedder = Arc::new(MockEmbedder) as Arc<dyn Embedder>;
        let store = Arc::new(MemoryStore::in_memory(embedder).unwrap());
        let handle = spawn_writer_task(WriterConfig {
            stores: MemoryStores::from_single_store(store.clone()),
            llm: None,
            observer: None,
            manifest_observer: None,
        });

        handle
            .turn_complete(
                "conv-p",
                "t-p",
                "repo-p",
                None,
                "conv-p",
                "USER: q\nASSISTANT: a",
                Some(serde_json::json!({
                    "v": 1,
                    "flags": [{
                        "type": "decision",
                        "importance": 0.8,
                        "scope": "repo",
                        "text": "provenance probe: cache keys are sha256",
                        "refs": ["src/a.rs:L1", "src/b.rs:L2"]
                    }]
                })),
            )
            .unwrap();
        handle.flush().await.unwrap();

        let (id, _, _) = store
            .find_memory_by_tag("llm_annotated:decision")
            .await
            .unwrap()
            .expect("annotated flag row");
        let row = store.get_memory_row(id).await.unwrap().expect("row");
        assert_eq!(row.refs, ["src/a.rs:L1", "src/b.rs:L2"]);
        assert_eq!(row.source_turn.as_deref(), Some("history:conv-p:t-p"));
    }

    /// C1.2: PanelEdit operations refuse to mutate history rows. The
    /// guard runs in the writer task, before SQL hits the DB. (The
    /// SQL trigger from C1.3 will be the second line of defense.)
    #[tokio::test]
    async fn c1_panel_edit_refuses_to_touch_history() {
        use super::super::scope::{MemoryType, WriteMeta, WriteScope};
        use super::super::trust_defaults::MemorySource;
        let embedder = Arc::new(MockEmbedder) as Arc<dyn Embedder>;
        let store = Arc::new(MemoryStore::in_memory(embedder).unwrap());
        let handle = spawn_writer_task(WriterConfig {
            stores: MemoryStores::from_single_store(store.clone()),
            llm: None,
            observer: None,
            manifest_observer: None,
        });

        // Seed one history row + one record row at the same scope.
        let scope = WriteScope::Run {
            repo_id: "repo-x".into(),
            run_id: "run-x".into(),
        };
        let history_meta = WriteMeta::for_source(MemorySource::RawTranscript)
            .with_kind(super::super::kind::MemoryKind::History)
            .with_type(MemoryType::Factual)
            .with_tag("history-x");
        let record_meta = WriteMeta::for_source(MemorySource::UserRemember)
            .with_type(MemoryType::Decision)
            .with_tag("record-x");

        let history_id = match store
            .store_scoped(&scope, "TRANSCRIPT body", &history_meta)
            .await
            .unwrap()
        {
            super::super::scope::StoreResult::Inserted(id) => id,
            _ => panic!("history insert should succeed"),
        };
        let record_id = match store
            .store_scoped(&scope, "Record body", &record_meta)
            .await
            .unwrap()
        {
            super::super::scope::StoreResult::Inserted(id) => id,
            _ => panic!("record insert should succeed"),
        };

        // Try to delete the history row through the panel — must fail.
        let (tx, rx) = oneshot::channel();
        handle
            .enqueue(WriterMessage::PanelEdit {
                op: PanelEditOp::Delete {
                    memory_id: history_id,
                },
                scope_level: super::super::scope::SCOPE_RUN,
                repo_id: Some("repo-x".into()),
                ack: Some(tx),
            })
            .unwrap();
        let result = tokio::time::timeout(Duration::from_millis(500), rx)
            .await
            .expect("ack within timeout")
            .unwrap();
        assert!(
            result.is_err(),
            "delete of history row must be rejected: {result:?}"
        );
        let err_msg = result.unwrap_err();
        assert!(
            err_msg.contains("history is append-only") || err_msg.contains("history row"),
            "unexpected error: {err_msg}"
        );

        // The record path through the same op still works.
        let (tx, rx) = oneshot::channel();
        handle
            .enqueue(WriterMessage::PanelEdit {
                op: PanelEditOp::Delete {
                    memory_id: record_id,
                },
                scope_level: super::super::scope::SCOPE_RUN,
                repo_id: Some("repo-x".into()),
                ack: Some(tx),
            })
            .unwrap();
        let result = tokio::time::timeout(Duration::from_millis(500), rx)
            .await
            .expect("ack within timeout")
            .unwrap();
        assert!(
            result.is_ok(),
            "delete of record row must succeed: {result:?}"
        );
    }

    // ── Extractor only without an annotations block ──────────────────

    /// Extractor stand-in that counts its calls and finds nothing.
    #[derive(Default)]
    struct CountingLlm {
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl ConsolidationLlm for CountingLlm {
        async fn complete(&self, _prompt: String) -> Result<String> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(r#"{"extractions": []}"#.to_string())
        }
    }

    /// Run one turn straight through `process_turn_complete` and return
    /// the result, the extractor call count and the store.
    async fn run_turn(
        annotations: Option<JsonValue>,
        with_llm: bool,
    ) -> (WriteResult, usize, Arc<MemoryStore>) {
        let embedder = Arc::new(MockEmbedder) as Arc<dyn Embedder>;
        let store = Arc::new(MemoryStore::in_memory(embedder).unwrap());
        let stores = MemoryStores::from_single_store(store.clone());
        let counting = Arc::new(CountingLlm::default());
        let llm: Arc<dyn ConsolidationLlm> = counting.clone();
        let result = process_turn_complete(
            &stores,
            with_llm.then_some(&llm),
            "conv-x".into(),
            "t-x".into(),
            "repo-x".into(),
            None,
            "conv-x".into(),
            "USER: which profile?\nASSISTANT: the dev profile".into(),
            annotations,
        )
        .await
        .unwrap();
        let calls = counting.calls.load(std::sync::atomic::Ordering::SeqCst);
        (result, calls, store)
    }

    async fn history_row_exists(store: &Arc<MemoryStore>) -> bool {
        store
            .find_memory_by_tag("history:conv-x:t-x")
            .await
            .unwrap()
            .is_some()
    }

    #[tokio::test]
    async fn annotated_turn_skips_the_extractor() {
        let (result, calls, store) = run_turn(
            Some(serde_json::json!({
                "v": 1,
                "flags": [{ "type": "decision", "importance": 0.8, "scope": "repo",
                            "text": "integration tests use the dev profile" }],
                "session_thread": "test profile"
            })),
            true,
        )
        .await;
        assert_eq!(calls, 0);
        let WriteResult::Inserted(id) = result else {
            panic!("expected the flag's id, got {result:?}");
        };
        let row = store.get_memory_row(id).await.unwrap().expect("flag row");
        assert_eq!(row.content, "integration tests use the dev profile");
        assert!(history_row_exists(&store).await);
        assert_eq!(store.session_ledger_for("conv-x", 10).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn empty_annotations_skip_the_extractor() {
        let empty = serde_json::json!({ "v": 1, "flags": [] });
        let (result, calls, store) = run_turn(Some(empty.clone()), true).await;
        assert_eq!(calls, 0);
        assert!(matches!(result, WriteResult::Skipped), "{result:?}");
        assert!(history_row_exists(&store).await);
        assert_eq!(store.session_ledger_for("conv-x", 10).await.unwrap().len(), 1);

        // Without an LLM the raw fallback row is not written either.
        let (result, _, _) = run_turn(Some(empty), false).await;
        assert!(matches!(result, WriteResult::Skipped), "{result:?}");
    }

    #[tokio::test]
    async fn missing_annotations_run_the_extractor() {
        let (_, calls, store) = run_turn(None, true).await;
        assert_eq!(calls, 1);
        assert!(history_row_exists(&store).await);
    }

    /// Extractor stand-in that never answers.
    struct HangingLlm;

    #[async_trait::async_trait]
    impl ConsolidationLlm for HangingLlm {
        async fn complete(&self, _prompt: String) -> Result<String> {
            std::future::pending().await
        }
    }

    /// A hung extractor is cut off after `EXTRACTOR_TIMEOUT`; the turn
    /// still gets its History row and the Run-scope fallback row.
    #[tokio::test]
    async fn extractor_timeout_falls_back_to_raw_turn() {
        let embedder = Arc::new(MockEmbedder) as Arc<dyn Embedder>;
        let store = Arc::new(MemoryStore::in_memory(embedder).unwrap());
        let stores = MemoryStores::from_single_store(store.clone());
        let llm: Arc<dyn ConsolidationLlm> = Arc::new(HangingLlm);
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            process_turn_complete(
                &stores,
                Some(&llm),
                "conv-x".into(),
                "t-x".into(),
                "repo-x".into(),
                None,
                "conv-x".into(),
                "USER: which profile?\nASSISTANT: the dev profile".into(),
                None,
            ),
        )
        .await
        .expect("the extractor timeout ends the turn")
        .unwrap();
        let WriteResult::Inserted(id) = result else {
            panic!("expected the fallback row, got {result:?}");
        };
        let fallback = store.find_memory_by_tag("turn_fallback").await.unwrap();
        assert_eq!(fallback.map(|(row_id, _, _)| row_id), Some(id));
        assert!(history_row_exists(&store).await);
    }

    #[tokio::test]
    async fn unparseable_annotations_run_the_extractor() {
        let (_, calls, store) =
            run_turn(Some(serde_json::json!({ "v": 1, "flags": "not a list" })), true).await;
        assert_eq!(calls, 1);
        assert!(history_row_exists(&store).await);
        assert!(store.session_ledger_for("conv-x", 10).await.unwrap().is_empty());
    }
}
