//! Turn change capture — a host-side, git-free record of every file a chat
//! turn changed, whatever wrote it (edit tools, Bash, a formatter the agent
//! ran, a provider's own process).
//!
//! The host brackets a turn with [`TurnCapture::begin`] / [`TurnCapture::end`]:
//!
//! 1. `begin` refreshes the **baseline** — every file in the capture scope
//!    with its size, mtime and SHA-256, plus a stored copy of its content
//!    (≤ [`MAX_BLOB_BYTES`]). Only files whose (size, mtime) moved since the
//!    last scan are re-read, so a warm `begin` is a stat walk.
//! 2. The agent edits the real tree freely during the turn.
//! 3. `end` walks again and diffs against the turn's starting baseline,
//!    storing the post-turn content of every changed file. The result is a
//!    [`TurnChangeSet`]: added / modified / deleted, with both sides
//!    addressable in the blob store.
//!
//! A pre-turn copy is the price of being generic: once a shell command
//! overwrites a file, its old content is gone unless it was stored first.
//!
//! The walk honours ignore files, and a turn may edit those. A file that a
//! new rule hides is still compared with its baseline, so it is never taken
//! for deleted. A file that was hidden when the turn started and shows up at
//! its end was there all along: it is never `Added`, because rejecting an
//! added file deletes it. When the turn did not touch it, it stays out of the
//! change set and a warning counts it; otherwise it is `Modified` without a
//! pre-turn copy, which can be accepted but not rejected.
//!
//! The capture never decides anything. Review (keep / revert per file or
//! hunk) is the host's, via [`revert`]; pending reviews persist under
//! `<workspace>/.gaviero/turns/pending/` so a restart cannot skip one.
//!
//! Lock discipline: the inner `Mutex` guards small in-memory state only; every
//! walk, hash and file write happens outside it.

pub mod changeset;
pub mod ledger;
pub mod manifest;
pub mod revert;
pub mod store;
pub mod walk;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, mpsc};

use anyhow::{Context, Result};

pub use changeset::{
    BlobRef, ChangeKind, FileChange, FileDecision, LeftOut, PendingReview, ResolvedDecision,
    ReviewedTurn, TurnChangeSet, TurnOutcome,
};

use crate::write_claims::{Before, ClaimJournal, ClaimWriter, FileWrite, Verdict};
pub use ledger::HostWriteLedger;
pub use revert::{RevertOutcome, file_hunks, file_texts, has_drifted, revert_file, revert_hunks};
pub use walk::CaptureScope;

use manifest::{Entry, Manifest, under_any};
use store::{BlobStore, atomic_write, hash_file};
use walk::Observed;

/// Largest file whose content is stored (and therefore revertible).
pub const MAX_BLOB_BYTES: u64 = 8 * 1024 * 1024;
/// First-baseline caps: past either, files are tracked by stat only.
pub const BASELINE_MAX_FILES: usize = 50_000;
pub const BASELINE_MAX_BYTES: u64 = 1 << 30;
/// Reviewed turns whose contents are kept for quick recovery.
pub const RETAINED_TURNS: usize = 5;
/// An mtime this close to the scan cannot prove content is unchanged
/// (coarse timestamps, same-tick rewrites).
const RACY_WINDOW_NS: i64 = 2_000_000_000;
/// Names listed in a note about many files.
const NOTE_GROUPS: usize = 5;

pub(crate) fn now_ns() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

/// Per-workspace capture state, shared by every conversation.
pub struct TurnCapture {
    dir: PathBuf,
    store: BlobStore,
    ledger: HostWriteLedger,
    state: Mutex<State>,
    /// Single background thread for review persistence, started on first use.
    io: OnceLock<mpsc::Sender<IoJob>>,
    /// The host's write-claim writer (`editor`): host writes are published
    /// so other processes' turns can leave them out too.
    host_writer: OnceLock<Arc<ClaimWriter>>,
}

type IoJob = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct State {
    baseline: Option<Manifest>,
    /// Running turns: id → start.
    active: HashMap<String, i64>,
    /// Ended turns that a still-running turn may overlap.
    recent: Vec<RecentTurn>,
}

struct RecentTurn {
    turn_id: String,
    ended_ns: i64,
    keys: HashSet<String>,
}

/// A turn in progress. Hand it back to [`TurnCapture::end`].
pub struct TurnHandle {
    turn_id: String,
    conv_id: Option<String>,
    scope: CaptureScope,
    pre: Manifest,
    /// What an ignore rule kept out of `pre`.
    hidden: walk::Hidden,
    started_ns: i64,
    warnings: Vec<String>,
    /// Root-relative paths that changed since the previous capture, outside
    /// any turn (user edits, `git checkout`, formatters). Logged, not
    /// reviewed. Empty when another turn was running (its writes would be
    /// misattributed).
    pub between_turns: Vec<String>,
    /// Write-claim attribution ([`Self::attribute`]); `None` = every change
    /// is the turn's, as without claims.
    attribution: Option<ClaimAttribution>,
}

/// The journal a turn is attributed against, and the turn's own writer.
/// (Named so it does not collide with `history::Attribution`.)
pub struct ClaimAttribution {
    pub journal: ClaimJournal,
    pub writer: Arc<ClaimWriter>,
}

impl TurnHandle {
    pub fn turn_id(&self) -> &str {
        &self.turn_id
    }

    /// When the turn's window opened.
    pub fn started_ns(&self) -> i64 {
        self.started_ns
    }

    /// The turn's baseline as write-claim before-states: every captured file
    /// under the scope roots, keyed by [`crate::write_claims::claim_key`]
    /// (`Unknown` past the baseline cap). For [`ClaimWriter::set_baseline`].
    pub fn claim_baseline(&self) -> (Vec<PathBuf>, HashMap<String, Before>) {
        let mut keys = crate::write_claims::ClaimKeyCache::default();
        let entries = self
            .pre
            .in_scope(&self.scope.roots)
            .map(|(path, e)| {
                let before = match &e.sha256 {
                    Some(h) => Before::Hash(h.clone()),
                    None => Before::Unknown,
                };
                (keys.key(path), before)
            })
            .collect();
        (self.scope.roots.clone(), entries)
    }

    /// Attribute this turn's changes against `journal` at [`TurnCapture::end`]:
    /// changes another writer provably made are left out, unclaimed ones made
    /// while other agents ran are tagged. `writer` is the turn's own.
    pub fn attribute(mut self, journal: ClaimJournal, writer: Arc<ClaimWriter>) -> Self {
        self.attribution = Some(ClaimAttribution { journal, writer });
        self
    }
}

/// Result of [`TurnCapture::end`].
#[derive(Debug)]
pub struct TurnEnd {
    pub set: TurnChangeSet,
    /// Other turns whose pending review gained an overlap mark.
    pub overlapped_reviews: Vec<String>,
}

#[derive(Default)]
struct Budget {
    files: usize,
    stored_bytes: u64,
    capped: bool,
}

impl TurnCapture {
    /// Capture state at `<root>/.gaviero/turns`.
    pub fn for_workspace(root: &Path) -> Arc<Self> {
        Self::with_dir(root.join(".gaviero").join("turns"))
    }

    pub fn with_dir(dir: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            store: BlobStore::new(dir.join("objects")),
            dir,
            ledger: HostWriteLedger::default(),
            state: Mutex::new(State::default()),
            io: OnceLock::new(),
            host_writer: OnceLock::new(),
        })
    }

    pub fn store(&self) -> &BlobStore {
        &self.store
    }

    /// Host writes (editor saves, reverts) to exclude from attribution.
    pub fn ledger(&self) -> &HostWriteLedger {
        &self.ledger
    }

    /// Publish host writes through `writer` too. A second call is ignored.
    pub fn set_host_writer(&self, writer: Arc<ClaimWriter>) {
        let _ = self.host_writer.set(writer);
    }

    /// Record a host write (`None` = the host removed the file): in the
    /// in-process ledger, and as a claim of the host writer when one is set.
    pub fn record_host_write(&self, path: &Path, content: Option<&[u8]>) {
        self.ledger.record(path, content);
        if let Some(w) = self.host_writer.get() {
            w.record(&FileWrite::unknown(path));
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    // ── Turn bracket ─────────────────────────────────────────────

    /// Refresh the baseline and open a turn. Blocking (walks + hashes): call
    /// from `spawn_blocking`.
    pub fn begin(
        &self,
        turn_id: &str,
        conv_id: Option<&str>,
        scope: CaptureScope,
    ) -> Result<TurnHandle> {
        let started_ns = now_ns();
        let (cached, others_active) = {
            let st = self.lock();
            (st.baseline.clone(), !st.active.is_empty())
        };
        let prev = match cached {
            Some(m) => m,
            None => self.load_baseline(),
        };

        let (observed, hidden) = walk::walk_with_hidden(&scope);
        let mut budget = Budget::default();
        let mut next = Manifest::default();
        let mut between = Vec::new();

        for (path, o) in &observed {
            let old = prev.entries.get(path);
            let entry = match old.filter(|e| self.reusable(e, o)) {
                Some(e) => {
                    let mut e = e.clone();
                    e.root = o.root.clone();
                    e.rel = o.rel.clone();
                    // A chmod leaves the mtime alone: always take the fresh stat's.
                    e.mode = o.mode;
                    e
                }
                // A store that cannot be written fails the whole turn bracket,
                // before any state changes: the caller then falls back to the
                // Write Gate. Skipping the file instead would drop it from the
                // baseline and let the agent's edits to it land unreviewed.
                None => match self.capture(o, started_ns, &mut budget)? {
                    Some(e) => e,
                    None => continue,
                },
            };
            budget.files += 1;
            if entry.stored {
                budget.stored_bytes += entry.size;
            }
            // A first-ever baseline has nothing to compare against.
            if !prev.entries.is_empty() && old.map(|e| &e.sha256) != Some(&entry.sha256) {
                between.push(entry.rel.clone());
            }
            next.entries.insert(path.clone(), entry);
        }
        for (path, e) in prev.in_scope(&scope.roots) {
            if !observed.contains_key(path) {
                between.push(e.rel.clone());
            }
        }
        // Keep other scopes' entries (another conversation's roots).
        for (path, e) in &prev.entries {
            if !under_any(path, &scope.roots) {
                next.entries.insert(path.clone(), e.clone());
            }
        }

        let mut warnings = Vec::new();
        if budget.capped {
            warnings.push(format!(
                "turn capture baseline capped at {BASELINE_MAX_FILES} files / {} MiB; \
                 files past the cap are tracked without content and cannot be reverted",
                BASELINE_MAX_BYTES >> 20
            ));
        }

        {
            let mut st = self.lock();
            st.baseline = Some(next.clone());
            st.active.insert(turn_id.to_string(), started_ns);
        }
        self.save_baseline(&next);

        Ok(TurnHandle {
            turn_id: turn_id.to_string(),
            conv_id: conv_id.map(str::to_string),
            scope,
            pre: next,
            hidden,
            started_ns,
            warnings,
            between_turns: if others_active { Vec::new() } else { between },
            attribution: None,
        })
    }

    /// Close a turn and compute what it changed. Blocking: `spawn_blocking`.
    pub fn end(&self, handle: TurnHandle, outcome: TurnOutcome) -> Result<TurnEnd> {
        let TurnHandle {
            turn_id,
            conv_id,
            scope,
            pre,
            hidden,
            started_ns,
            mut warnings,
            attribution,
            ..
        } = handle;
        let scan_ns = now_ns();
        let mut observed = walk::walk(&scope);
        // Files a new ignore rule hides. They are compared like the others,
        // but stay out of the new baseline, which holds what a walk lists.
        let mut unlisted: HashSet<PathBuf> = HashSet::new();
        for (path, e) in pre.in_scope(&scope.roots) {
            if !observed.contains_key(path)
                && let Some(o) = still_there(e, path)
            {
                observed.insert(path.clone(), o);
                unlisted.insert(path.clone());
            }
        }
        let mut budget = Budget::default();
        let mut scoped = Manifest::default();
        let mut files = Vec::new();
        // Hidden at the start, visible now, and not touched by the turn.
        let mut untouched: Vec<String> = Vec::new();

        for (path, o) in &observed {
            let before = pre.entries.get(path);
            if let Some(e) = before.filter(|e| self.reusable(e, o)) {
                if !unlisted.contains(path) {
                    let mut e = e.clone();
                    e.mode = o.mode;
                    scoped.entries.insert(path.clone(), e);
                }
                budget.files += 1;
                continue;
            }
            let after = match self.capture(o, scan_ns, &mut budget) {
                Ok(Some(after)) => after,
                Ok(None) => continue,
                // The store broke mid-turn. The change must still reach the
                // review — listed by hash, without content to diff or revert.
                Err(e) => {
                    let Ok(hash) = hash_file(&o.path) else {
                        continue;
                    };
                    warnings.push(format!("{e:#}; listed without its content"));
                    Entry {
                        root: o.root.clone(),
                        rel: o.rel.clone(),
                        size: o.size,
                        mtime_ns: o.mtime_ns,
                        sha256: Some(hash),
                        stored: false,
                        racy: o.mtime_ns >= scan_ns - RACY_WINDOW_NS,
                        mode: o.mode,
                    }
                }
            };
            budget.files += 1;
            if after.stored {
                budget.stored_bytes += after.size;
            }
            match before {
                Some(b) if b.sha256.is_some() && b.sha256 == after.sha256 => {}
                Some(b) => files.push(change(path, ChangeKind::Modified, Some(b), Some(&after))),
                None if hidden.contains(path) => {
                    if changed_at_ns(path).is_some_and(|at| at < started_ns - RACY_WINDOW_NS) {
                        untouched.push(after.rel.clone());
                    } else {
                        let unknown = Entry {
                            sha256: None,
                            stored: false,
                            ..after.clone()
                        };
                        files.push(change(
                            path,
                            ChangeKind::Modified,
                            Some(&unknown),
                            Some(&after),
                        ));
                    }
                }
                None => files.push(change(path, ChangeKind::Added, None, Some(&after))),
            }
            if !unlisted.contains(path) {
                scoped.entries.insert(path.clone(), after);
            }
        }
        for (path, b) in pre.in_scope(&scope.roots) {
            if !observed.contains_key(path) {
                files.push(change(path, ChangeKind::Deleted, Some(b), None));
            }
        }

        files.retain(|c| !self.ledger.attributes(&c.path, c.after_hash(), started_ns));
        let mut left_out = Vec::new();
        if let Some(a) = &attribution {
            files = attribute_files(a, files, started_ns, scan_ns, &mut left_out, &mut warnings);
        }
        let no_copy: Vec<String> = files
            .iter()
            .filter(|c| hidden.contains(&c.path))
            .map(|c| c.rel.clone())
            .collect();
        warnings.extend(un_ignored_notes(&untouched, &no_copy));
        for c in &mut files {
            c.binary =
                self.is_binary_side(c.before.as_ref()) || self.is_binary_side(c.after.as_ref());
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));

        let keys: HashSet<String> = files.iter().map(|c| c.key()).collect();
        let mut overlapped: Vec<(String, HashSet<String>)> = Vec::new();
        {
            let mut st = self.lock();
            st.active.remove(&turn_id);
            for r in &st.recent {
                if r.ended_ns >= started_ns {
                    let common: HashSet<String> = r.keys.intersection(&keys).cloned().collect();
                    if !common.is_empty() {
                        overlapped.push((r.turn_id.clone(), common));
                    }
                }
            }
            st.recent.push(RecentTurn {
                turn_id: turn_id.clone(),
                ended_ns: scan_ns,
                keys: keys.clone(),
            });
            let horizon = st.active.values().copied().min();
            match horizon {
                Some(h) => st.recent.retain(|r| r.ended_ns >= h),
                None => st.recent.clear(),
            }

            let mut base = st.baseline.take().unwrap_or_default();
            base.entries.retain(|p, _| !under_any(p, &scope.roots));
            base.entries.extend(scoped.entries);
            st.baseline = Some(base);
        }
        let base = self.lock().baseline.clone().unwrap_or_default();
        self.save_baseline(&base);

        for c in &mut files {
            for (other, common) in &overlapped {
                if common.contains(&c.key()) {
                    c.overlap_with.push(other.clone());
                }
            }
        }
        let mut touched = Vec::new();
        for (other, common) in &overlapped {
            if self.mark_overlap(other, &turn_id, common) {
                touched.push(other.clone());
            }
        }

        if budget.capped {
            warnings.push("files past the baseline cap were tracked without content".into());
        }
        let set = TurnChangeSet {
            turn_id,
            conv_id,
            started_at_ms: started_ns / 1_000_000,
            ended_at_ms: scan_ns / 1_000_000,
            outcome,
            files,
            warnings,
            auto_reverted: Vec::new(),
            left_out,
        };
        if let Some(a) = &attribution {
            a.writer.finish();
        }
        Ok(TurnEnd {
            set,
            overlapped_reviews: touched,
        })
    }

    /// Restore every sensitive path in `set` (`.env`, keys, …) to its pre-turn
    /// state and drop it from the review. Exemptions follow
    /// `agent.permissions.sensitivePaths.allow` of the path's own root.
    pub fn auto_revert_sensitive(&self, set: &mut TurnChangeSet) {
        let mut kept = Vec::with_capacity(set.files.len());
        for c in std::mem::take(&mut set.files) {
            let policy = crate::scope_enforcer::SensitivePolicy::resolve(&c.root);
            if policy.refusal(Path::new(&c.rel)).is_none() {
                kept.push(c);
                continue;
            }
            match revert_file(self, &c, true) {
                Ok(RevertOutcome::Reverted | RevertOutcome::AlreadyAtBefore) => {
                    set.warnings.push(format!(
                        "{}: sensitive path changed by the agent — reverted",
                        c.rel
                    ));
                    set.auto_reverted.push(c.rel.clone());
                }
                Ok(other) => {
                    set.warnings.push(format!(
                        "{}: sensitive path changed by the agent and could not be reverted ({other:?})",
                        c.rel
                    ));
                    kept.push(c);
                }
                Err(e) => {
                    set.warnings.push(format!(
                        "{}: sensitive path changed by the agent; revert failed: {e:#}",
                        c.rel
                    ));
                    kept.push(c);
                }
            }
        }
        set.files = kept;
    }

    fn reusable(&self, e: &Entry, o: &Observed) -> bool {
        e.size == o.size
            && e.mtime_ns == o.mtime_ns
            && !e.racy
            && match (&e.sha256, e.stored) {
                (Some(h), true) => self.store.contains(h),
                _ => true,
            }
    }

    /// Hash (and store, under the caps) one observed file. `Ok(None)` skips a
    /// file that vanished or cannot be read; `Err` means the blob store
    /// itself cannot be written.
    fn capture(&self, o: &Observed, scan_ns: i64, budget: &mut Budget) -> Result<Option<Entry>> {
        let racy = o.mtime_ns >= scan_ns - RACY_WINDOW_NS;
        if budget.files >= BASELINE_MAX_FILES || budget.stored_bytes >= BASELINE_MAX_BYTES {
            budget.capped = true;
            return Ok(Some(Entry {
                root: o.root.clone(),
                rel: o.rel.clone(),
                size: o.size,
                mtime_ns: o.mtime_ns,
                sha256: None,
                stored: false,
                racy,
                mode: o.mode,
            }));
        }
        if o.size <= MAX_BLOB_BYTES {
            let Ok(bytes) = std::fs::read(&o.path) else {
                return Ok(None);
            };
            let hash = self
                .store
                .put(&bytes)
                .with_context(|| format!("turn capture: storing {}", o.path.display()))?;
            Ok(Some(Entry {
                root: o.root.clone(),
                rel: o.rel.clone(),
                size: bytes.len() as u64,
                mtime_ns: o.mtime_ns,
                sha256: Some(hash),
                stored: true,
                racy,
                mode: o.mode,
            }))
        } else {
            let Ok(hash) = hash_file(&o.path) else {
                return Ok(None);
            };
            Ok(Some(Entry {
                root: o.root.clone(),
                rel: o.rel.clone(),
                size: o.size,
                mtime_ns: o.mtime_ns,
                sha256: Some(hash),
                stored: false,
                racy,
                mode: o.mode,
            }))
        }
    }

    fn is_binary_side(&self, side: Option<&BlobRef>) -> bool {
        let Some(b) = side else {
            return false;
        };
        let (Some(hash), true) = (&b.sha256, b.stored) else {
            return true;
        };
        match self.store.get(hash) {
            Ok(bytes) => bytes.contains(&0) || std::str::from_utf8(&bytes).is_err(),
            Err(_) => true,
        }
    }

    /// Add `other_turn` to the overlap list of `turn_id`'s pending review.
    fn mark_overlap(&self, turn_id: &str, other_turn: &str, keys: &HashSet<String>) -> bool {
        let Some(mut review) = self.load_pending_one(turn_id) else {
            return false;
        };
        let mut changed = false;
        for c in &mut review.set.files {
            if keys.contains(&c.key()) && !c.overlap_with.iter().any(|t| t == other_turn) {
                c.overlap_with.push(other_turn.to_string());
                changed = true;
            }
        }
        if changed && let Err(e) = self.save_pending(&review) {
            tracing::warn!("turn capture: saving overlap mark failed: {e:#}");
        }
        changed
    }

    // ── Persistence ──────────────────────────────────────────────

    fn baseline_path(&self) -> PathBuf {
        self.dir.join("baseline.json")
    }

    fn pending_dir(&self) -> PathBuf {
        self.dir.join("pending")
    }

    fn sets_dir(&self) -> PathBuf {
        self.dir.join("sets")
    }

    fn pinned_dir(&self) -> PathBuf {
        self.dir.join("pinned")
    }

    /// Keep turn `turn_id`'s archive and contents past [`RETAINED_TURNS`]
    /// until [`Self::unpin_turn`]: a prompt-queue block stays rebuildable
    /// while its item is listed. A marker file per turn, so the pin holds
    /// across restarts and whichever process collects garbage.
    pub fn pin_turn(&self, turn_id: &str) -> Result<()> {
        let dir = self.pinned_dir();
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        atomic_write(&dir.join(file_stem(turn_id)), b"")
    }

    /// Drop the pin [`Self::pin_turn`] set; normal retention applies again.
    pub fn unpin_turn(&self, turn_id: &str) {
        let _ = std::fs::remove_file(self.pinned_dir().join(file_stem(turn_id)));
    }

    /// File stems of the pinned turns.
    fn pinned_stems(&self) -> HashSet<String> {
        std::fs::read_dir(self.pinned_dir())
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| !name.starts_with('.'))
            .collect()
    }

    fn load_baseline(&self) -> Manifest {
        std::fs::read(self.baseline_path())
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    fn save_baseline(&self, m: &Manifest) {
        let result = (|| -> Result<()> {
            std::fs::create_dir_all(&self.dir)?;
            atomic_write(&self.baseline_path(), &serde_json::to_vec(m)?)
        })();
        if let Err(e) = result {
            tracing::warn!("turn capture: saving baseline failed: {e:#}");
        }
    }

    /// Persist a pending review (create or update).
    pub fn save_pending(&self, review: &PendingReview) -> Result<()> {
        let dir = self.pending_dir();
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let path = dir.join(format!("{}.json", file_stem(&review.set.turn_id)));
        atomic_write(&path, &serde_json::to_vec_pretty(review)?)
    }

    fn load_pending_one(&self, turn_id: &str) -> Option<PendingReview> {
        let path = self
            .pending_dir()
            .join(format!("{}.json", file_stem(turn_id)));
        std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
    }

    /// Every pending review on disk, oldest first.
    pub fn load_pending(&self) -> Vec<PendingReview> {
        let mut out: Vec<PendingReview> = read_json_dir(&self.pending_dir());
        out.sort_by_key(|r| r.set.ended_at_ms);
        out
    }

    pub fn remove_pending(&self, turn_id: &str) {
        let path = self
            .pending_dir()
            .join(format!("{}.json", file_stem(turn_id)));
        let _ = std::fs::remove_file(path);
    }

    /// Archive a reviewed turn, drop its pending file, and collect garbage.
    pub fn archive(&self, reviewed: &ReviewedTurn) -> Result<()> {
        let dir = self.sets_dir();
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let path = dir.join(format!("{}.json", file_stem(&reviewed.set.turn_id)));
        atomic_write(&path, &serde_json::to_vec_pretty(reviewed)?)?;
        self.remove_pending(&reviewed.set.turn_id);
        self.gc();
        Ok(())
    }

    // ── Background persistence ───────────────────────────────────

    /// Run `job` on this capture's single I/O thread. Jobs run in submission
    /// order, so an archive can never be overtaken by an earlier save of the
    /// same review (which would resurrect it as pending).
    fn enqueue(&self, job: IoJob) {
        let tx = self.io.get_or_init(|| {
            let (tx, rx) = mpsc::channel::<IoJob>();
            let spawned = std::thread::Builder::new()
                .name("turn-capture-io".into())
                .spawn(move || {
                    for job in rx {
                        job();
                    }
                });
            if let Err(e) = spawned {
                tracing::warn!("turn capture I/O thread failed to start: {e}");
            }
            tx
        });
        // The thread is gone (or never started): run on the caller instead.
        if let Err(mpsc::SendError(job)) = tx.send(job) {
            job();
        }
    }

    /// [`Self::save_pending`] off the caller's thread, in order with the other
    /// background writes.
    pub fn save_pending_later(self: &Arc<Self>, review: PendingReview) {
        let this = Arc::clone(self);
        self.enqueue(Box::new(move || {
            if let Err(e) = this.save_pending(&review) {
                tracing::warn!("saving turn review {} failed: {e:#}", review.set.turn_id);
            }
        }));
    }

    /// [`Self::archive`] (including its blob GC) off the caller's thread.
    pub fn archive_later(self: &Arc<Self>, reviewed: ReviewedTurn) {
        let this = Arc::clone(self);
        self.enqueue(Box::new(move || {
            if let Err(e) = this.archive(&reviewed) {
                tracing::warn!(
                    "archiving turn review {} failed: {e:#}",
                    reviewed.set.turn_id
                );
            }
        }));
    }

    /// [`Self::gc`] off the caller's thread.
    pub fn gc_later(self: &Arc<Self>) {
        let this = Arc::clone(self);
        self.enqueue(Box::new(move || {
            this.gc();
        }));
    }

    /// Block until every background write queued so far has landed.
    pub fn flush(&self) {
        if self.io.get().is_none() {
            return;
        }
        let (done_tx, done_rx) = mpsc::channel();
        self.enqueue(Box::new(move || {
            let _ = done_tx.send(());
        }));
        let _ = done_rx.recv();
    }

    /// Reviewed turns still within retention, newest first: the last
    /// [`RETAINED_TURNS`] plus pinned ones — the same rule [`Self::gc`] keeps.
    pub fn recent_reviewed(&self) -> Vec<ReviewedTurn> {
        let mut out: Vec<ReviewedTurn> = read_json_dir(&self.sets_dir());
        out.sort_by_key(|r| std::cmp::Reverse(r.set.ended_at_ms));
        let pinned = self.pinned_stems();
        out.into_iter()
            .enumerate()
            .filter(|(i, r)| retained(*i, &r.set.turn_id, &pinned))
            .map(|(_, r)| r)
            .collect()
    }

    /// Apply a review's decisions and archive it. Files without a decision
    /// are kept. `force` lists [`FileChange::key`]s whose revert may overwrite
    /// changes made after the turn ended (the user confirmed).
    pub fn resolve(&self, review: &PendingReview, force: &HashSet<String>) -> ReviewedTurn {
        let mut resolved = std::collections::BTreeMap::new();
        for c in &review.set.files {
            let key = c.key();
            let forced = force.contains(&key);
            let result = match review.decisions.get(&key).unwrap_or(&FileDecision::Keep) {
                FileDecision::Keep => ResolvedDecision::Kept,
                FileDecision::Revert => outcome_of(revert_file(self, c, forced), None),
                FileDecision::RevertHunks(h) if h.is_empty() => ResolvedDecision::Kept,
                FileDecision::RevertHunks(h) => {
                    outcome_of(revert_hunks(self, c, h, forced), Some(h.len()))
                }
            };
            resolved.insert(key, result);
        }
        let reviewed = ReviewedTurn {
            set: review.set.clone(),
            resolved,
        };
        if let Err(e) = self.archive(&reviewed) {
            tracing::warn!(
                "turn capture: archiving {} failed: {e:#}",
                review.set.turn_id
            );
        }
        reviewed
    }

    /// Keep blobs referenced by the baseline, pending reviews, the last
    /// [`RETAINED_TURNS`] reviewed turns and pinned turns
    /// ([`Self::pin_turn`]); delete older archives and the rest
    /// (blobs touched within [`store::GC_GRACE`] survive — a concurrent turn
    /// may not have persisted the manifest that references them yet).
    pub fn gc(&self) -> usize {
        self.gc_with_grace(store::GC_GRACE)
    }

    pub(crate) fn gc_with_grace(&self, grace: std::time::Duration) -> usize {
        let mut keep: HashSet<String> = HashSet::new();
        let baseline = {
            let cached = self.lock().baseline.clone();
            cached.unwrap_or_else(|| self.load_baseline())
        };
        keep.extend(
            baseline
                .entries
                .values()
                .filter(|e| e.stored)
                .filter_map(|e| e.sha256.clone()),
        );
        for review in self.load_pending() {
            pin_set(&mut keep, &review.set);
        }
        let pinned = self.pinned_stems();
        let mut archived: Vec<(PathBuf, ReviewedTurn)> = read_json_dir_with_paths(&self.sets_dir());
        archived.sort_by_key(|(_, r)| std::cmp::Reverse(r.set.ended_at_ms));
        for (i, (path, reviewed)) in archived.iter().enumerate() {
            if retained(i, &reviewed.set.turn_id, &pinned) {
                pin_set(&mut keep, &reviewed.set);
            } else {
                let _ = std::fs::remove_file(path);
            }
        }
        self.store.gc_with_grace(&keep, grace)
    }
}

/// Whether the reviewed turn at `rank` (0 = newest) keeps its archive and
/// contents: one of the last [`RETAINED_TURNS`], or pinned.
fn retained(rank: usize, turn_id: &str, pinned: &HashSet<String>) -> bool {
    rank < RETAINED_TURNS || pinned.contains(&file_stem(turn_id))
}

fn outcome_of(r: Result<RevertOutcome>, hunks: Option<usize>) -> ResolvedDecision {
    match r {
        Ok(RevertOutcome::Reverted) => match hunks {
            Some(n) => ResolvedDecision::RevertedHunks(n),
            None => ResolvedDecision::Reverted,
        },
        Ok(RevertOutcome::AlreadyAtBefore) => ResolvedDecision::Reverted,
        Ok(RevertOutcome::Drifted) => {
            ResolvedDecision::Failed("file changed after the turn; revert not confirmed".into())
        }
        Ok(RevertOutcome::NotRevertible(why)) => ResolvedDecision::Failed(why),
        Err(e) => ResolvedDecision::Failed(format!("{e:#}")),
    }
}

fn pin_set(keep: &mut HashSet<String>, set: &TurnChangeSet) {
    for c in &set.files {
        for side in [&c.before, &c.after].into_iter().flatten() {
            if let Some(h) = &side.sha256 {
                keep.insert(h.clone());
            }
        }
    }
}

/// Apply write-claim attribution to a turn's changes: drop what another
/// writer provably made (into `left_out`), overlap-mark what both claimed,
/// tag unclaimed changes made while other agent writers ran.
fn attribute_files(
    a: &ClaimAttribution,
    files: Vec<FileChange>,
    started_ns: i64,
    scan_ns: i64,
    left_out: &mut Vec<LeftOut>,
    warnings: &mut Vec<String>,
) -> Vec<FileChange> {
    let snap = a.journal.snapshot(started_ns);
    let mut kept = Vec::with_capacity(files.len());
    for mut c in files {
        match snap.classify(a.writer.id(), started_ns, scan_ns, &c.path, c.after_hash()) {
            Verdict::Foreign(writer) => {
                left_out.push(LeftOut {
                    rel: c.rel.clone(),
                    root: c.root.clone(),
                    writer,
                });
                continue;
            }
            Verdict::Shared(labels) => {
                for l in labels {
                    if !c.overlap_with.contains(&l) {
                        c.overlap_with.push(l);
                    }
                }
            }
            Verdict::Unclaimed(labels) if !labels.is_empty() => c.maybe_from = labels,
            Verdict::Own | Verdict::Unclaimed(_) => {}
        }
        kept.push(c);
    }
    let shared: Vec<&FileChange> = kept.iter().filter(|c| !c.maybe_from.is_empty()).collect();
    if !shared.is_empty() {
        let labels: std::collections::BTreeSet<&str> = shared
            .iter()
            .flat_map(|c| c.maybe_from.iter().map(String::as_str))
            .collect();
        let n = shared.len();
        let s = if n == 1 { "" } else { "s" };
        warnings.push(format!(
            "{n} file{s} marked ⚠shared changed while {} also ran — they may not come from this agent",
            labels.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    kept
}

fn change(
    path: &Path,
    kind: ChangeKind,
    before: Option<&Entry>,
    after: Option<&Entry>,
) -> FileChange {
    let side = |e: &Entry| BlobRef {
        sha256: e.sha256.clone(),
        size: e.size,
        stored: e.stored,
        mode: e.mode,
    };
    let any = before.or(after).expect("a change has at least one side");
    let before_ref = before.map(side);
    let revertible = before_ref
        .as_ref()
        .is_none_or(|b| b.stored && b.sha256.is_some());
    FileChange {
        path: path.to_path_buf(),
        root: any.root.clone(),
        rel: any.rel.clone(),
        kind,
        before: before_ref,
        after: after.map(side),
        revertible,
        binary: false,
        overlap_with: Vec::new(),
        maybe_from: Vec::new(),
    }
}

/// `path` as the walk would list it, when the file is still in that very place.
///
/// Opening the old path is not enough. It also works when a folder was moved
/// and a link left behind, and, on a case-insensitive disk, after `a.txt` was
/// renamed to `A.txt`. The moved copy is then the only content there is.
fn still_there(entry: &Entry, path: &Path) -> Option<Observed> {
    let observed = walk::observe(&entry.root, path)?;
    let (Ok(root), Ok(real)) = (std::fs::canonicalize(&entry.root), std::fs::canonicalize(path))
    else {
        // It is there; only its real place cannot be told.
        return Some(observed);
    };
    // Not `entry.rel`: that is text, and a name need not be valid UTF-8.
    let in_place = matches!(
        (real.strip_prefix(&root), path.strip_prefix(&entry.root)),
        (Ok(real), Ok(rel)) if real == rel
    );
    in_place.then_some(observed)
}

/// When the file or its metadata last changed. On Unix this is the ctime,
/// which, unlike the mtime, no program can set back.
fn changed_at_ns(path: &Path) -> Option<i64> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.ctime()
            .checked_mul(1_000_000_000)?
            .checked_add(meta.ctime_nsec())
    }
    #[cfg(not(unix))]
    {
        let latest = meta.modified().ok()?.max(meta.created().ok()?);
        let since = latest.duration_since(std::time::UNIX_EPOCH).ok()?;
        i64::try_from(since.as_nanos()).ok()
    }
}

/// One line per group of files that an ignore rule hid when the turn started.
fn un_ignored_notes(untouched: &[String], no_copy: &[String]) -> Vec<String> {
    let mut notes = Vec::new();
    match untouched.len() {
        0 => {}
        1 => notes.push(format!(
            "1 file that was ignored when the turn started is visible now; the agent did not \
             touch it, so it is not in this review: {}",
            by_top_folder(untouched)
        )),
        n => notes.push(format!(
            "{n} files that were ignored when the turn started are visible now; the agent did \
             not touch them, so they are not in this review: {}",
            by_top_folder(untouched)
        )),
    }
    match no_copy.len() {
        0 => {}
        1 => notes.push(format!(
            "1 file was ignored when the turn started and changed during it: it can be accepted \
             but not rejected, because there is no earlier copy: {}",
            by_top_folder(no_copy)
        )),
        n => notes.push(format!(
            "{n} files were ignored when the turn started and changed during it: they can be \
             accepted but not rejected, because there is no earlier copy: {}",
            by_top_folder(no_copy)
        )),
    }
    notes
}

/// `data/ (12), a.log`: files grouped by their top-level folder, the largest
/// group first. A group of one is named in full.
fn by_top_folder(rels: &[String]) -> String {
    let mut groups: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for rel in rels {
        let first = rel.split('/').next().unwrap_or(rel);
        groups.entry(first).or_default().push(rel);
    }
    let mut groups: Vec<(&str, Vec<&str>)> = groups.into_iter().collect();
    groups.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(b.0)));
    let hidden = groups.len().saturating_sub(NOTE_GROUPS);
    let mut note = groups
        .iter()
        .take(NOTE_GROUPS)
        .map(|(first, rels)| match rels.as_slice() {
            [only] => only.to_string(),
            _ => format!("{first}/ ({})", rels.len()),
        })
        .collect::<Vec<_>>()
        .join(", ");
    if hidden > 0 {
        note.push_str(&format!(" and {hidden} more"));
    }
    note
}

/// File-name-safe form of a turn id.
fn file_stem(turn_id: &str) -> String {
    turn_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn read_json_dir<T: serde::de::DeserializeOwned>(dir: &Path) -> Vec<T> {
    read_json_dir_with_paths(dir)
        .into_iter()
        .map(|(_, v)| v)
        .collect()
}

fn read_json_dir_with_paths<T: serde::de::DeserializeOwned>(dir: &Path) -> Vec<(PathBuf, T)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .filter_map(|p| {
            let v = serde_json::from_slice(&std::fs::read(&p).ok()?).ok()?;
            Some((p, v))
        })
        .collect()
}

#[cfg(test)]
mod tests;
