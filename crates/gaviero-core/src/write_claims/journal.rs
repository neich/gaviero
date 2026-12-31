//! The on-disk journal: one `writer.json`, one append-only `claims.ndjson`
//! and, when its writes are traced, one `trace.ndjson` with the old contents
//! per writer, in a machine-local directory.

use std::collections::HashMap;
use std::io::{BufRead as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use serde::{Deserialize, Serialize};

use super::attribution::{JournalSnapshot, WriterRecord};
use super::liveness::pid_alive;
use crate::turn_capture::ledger::path_key;
use crate::turn_capture::now_ns;
use crate::turn_capture::store::{atomic_write, hash_file};
use crate::turn_capture::walk::CaptureScope;
use crate::util::fs::simplify_path;
use crate::write_trace::{self, TRACE_VERSION, TraceConfig, TraceLine, WriteTracer};

/// Overrides the journal directory (tests, sandboxes).
pub const CLAIMS_DIR_ENV: &str = "GAVIERO_CLAIMS_DIR";
/// Set for every agent process: the id of its writer. A gaviero that the
/// agent starts registers its own writers as children of it.
pub const WRITER_ID_ENV: &str = "GAVIERO_WRITER_ID";
/// A writer whose end is older than this is garbage-collected.
pub const CLAIM_TTL_NS: i64 = 6 * 60 * 60 * 1_000_000_000;
/// An ended writer keeps its trace at least this long: a turn that is just
/// starting is not in the journal yet, and its window is already open.
const TRACE_GRACE_NS: i64 = 60 * 1_000_000_000;

const WRITER_SUFFIX: &str = ".writer.json";
const CLAIMS_SUFFIX: &str = ".claims.ndjson";
const TRACE_SUFFIX: &str = ".trace.ndjson";
const OBJECTS_SUFFIX: &str = ".objects";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriterKind {
    /// One TUI chat turn.
    ChatTurn,
    /// One swarm agent invocation.
    SwarmAgent,
    /// A swarm run's own pipeline writes (merges, verdict files).
    SwarmRun,
    /// The TUI's own writes: editor saves, review reverts, config synthesis.
    Host,
}

/// A writer's `writer.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriterInfo {
    pub id: String,
    pub kind: WriterKind,
    /// Shown to the user ("gaviero-cli 'fix' · u1", "chat 'Refactor'").
    pub label: String,
    pub pid: u32,
    /// Folders the writer may write in (canonical).
    pub roots: Vec<PathBuf>,
    pub started_ns: i64,
    #[serde(default)]
    pub ended_ns: Option<i64>,
    /// The chat conversation the writer is a turn of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conv: Option<String>,
    /// The writer of the agent that started this gaviero process
    /// ([`WRITER_ID_ENV`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
}

/// A file's state before a claimed write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "sha256", rename_all = "snake_case")]
pub enum Before {
    /// Not observed.
    Unknown,
    /// The file did not exist.
    Absent,
    /// SHA-256 hex of its content.
    Hash(String),
}

/// One line of a `claims.ndjson`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claim {
    /// [`claim_key`] of the path.
    pub key: String,
    pub before: Before,
    /// SHA-256 of the content after the write; `None` = the file is absent.
    #[serde(default)]
    pub after: Option<String>,
    pub at_ns: i64,
}

/// A write an agent or the host just made, as reported by its emitter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileWrite {
    /// Absolute path.
    pub path: PathBuf,
    pub before: Before,
}

impl FileWrite {
    /// A write whose prior state was not observed.
    pub fn unknown(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            before: Before::Unknown,
        }
    }

    /// Hash the file now, before the write happens.
    pub fn before_now(path: impl Into<PathBuf>) -> Self {
        let p = path.into();
        let before = match hash_file(&p) {
            Ok(h) => Before::Hash(h),
            Err(_) if !p.exists() => Before::Absent,
            Err(_) => Before::Unknown,
        };
        Self { path: p, before }
    }
}

/// Comparison key of a path: lexically normalized, its parent resolved
/// through symlinks as far as it exists, `/`-separated, case-folded on Windows.
pub fn claim_key(path: &Path) -> String {
    ClaimKeyCache::default().key(path)
}

/// [`claim_key`] for many paths (a whole baseline), canonicalizing each
/// parent directory once.
#[derive(Debug, Default)]
pub struct ClaimKeyCache {
    parents: HashMap<PathBuf, PathBuf>,
}

/// Where `path` really is: its parent resolved through symlinks, as far as it
/// exists.
pub(crate) fn real_path(path: &Path) -> PathBuf {
    ClaimKeyCache::default().real_path(path)
}

impl ClaimKeyCache {
    pub fn key(&mut self, path: &Path) -> String {
        path_key(&self.real_path(path))
    }

    fn real_path(&mut self, path: &Path) -> PathBuf {
        let lexical = crate::agent_session::tool_agent::tools::normalize_lexically(path);
        match (lexical.parent(), lexical.file_name()) {
            (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => self
                .parents
                .entry(parent.to_path_buf())
                .or_insert_with(|| resolve_folder(parent))
                .join(name),
            _ => lexical.clone(),
        }
    }
}

/// `folder` with its symlinks resolved. Of a folder that is gone, the part
/// above it that is still there: a deleted file keeps its key.
pub(crate) fn resolve_folder(folder: &Path) -> PathBuf {
    folder
        .ancestors()
        .find_map(|there| {
            let real = std::fs::canonicalize(there).ok()?;
            let gone = folder.strip_prefix(there).ok()?;
            Some(simplify_path(&real).join(gone))
        })
        .unwrap_or_else(|| folder.to_path_buf())
}

/// File-name-safe form of a writer id.
fn stem(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn canonical_root(r: PathBuf) -> PathBuf {
    let canon = std::fs::canonicalize(&r).unwrap_or(r);
    simplify_path(&canon)
}

/// The journal directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimJournal {
    dir: PathBuf,
}

impl ClaimJournal {
    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// `$GAVIERO_CLAIMS_DIR`, else the machine runtime dir's `claims` folder
    /// (Unix: beside the MCP sockets; Windows: `%LOCALAPPDATA%\gaviero\claims`).
    /// Never inside a workspace. Pure: nothing is created until [`Self::register`].
    pub fn machine_default() -> Option<Self> {
        if let Some(v) = std::env::var_os(CLAIMS_DIR_ENV)
            && !v.is_empty()
        {
            return Some(Self::at(PathBuf::from(v)));
        }
        #[cfg(unix)]
        {
            Some(Self::at(
                crate::mcp::transport::unix_socket_dir().join("claims"),
            ))
        }
        #[cfg(not(unix))]
        {
            Some(Self::at(
                dirs::data_local_dir()?.join("gaviero").join("claims"),
            ))
        }
    }

    fn writer_path(&self, stem: &str) -> PathBuf {
        self.dir.join(format!("{stem}{WRITER_SUFFIX}"))
    }

    fn claims_path(&self, stem: &str) -> PathBuf {
        self.dir.join(format!("{stem}{CLAIMS_SUFFIX}"))
    }

    fn trace_path(&self, stem: &str) -> PathBuf {
        self.dir.join(format!("{stem}{TRACE_SUFFIX}"))
    }

    fn objects_dir(&self, stem: &str) -> PathBuf {
        self.dir.join(format!("{stem}{OBJECTS_SUFFIX}"))
    }

    fn remove_trace(&self, stem: &str) {
        let _ = std::fs::remove_file(self.trace_path(stem));
        let _ = std::fs::remove_dir_all(self.objects_dir(stem));
    }

    fn ensure_dir(&self) -> anyhow::Result<()> {
        #[cfg(unix)]
        {
            crate::mcp::transport::prepare_unix_socket_dir(&self.dir)
        }
        #[cfg(not(unix))]
        {
            use anyhow::Context as _;
            std::fs::create_dir_all(&self.dir)
                .with_context(|| format!("creating {}", self.dir.display()))
        }
    }

    /// Register a writer: create the directory, collect expired writers and
    /// write `<id>.writer.json`.
    pub fn register(
        &self,
        id: &str,
        kind: WriterKind,
        label: &str,
        roots: Vec<PathBuf>,
    ) -> anyhow::Result<Arc<ClaimWriter>> {
        self.register_for(id, kind, label, roots, None)
    }

    /// [`Self::register`] for a turn of the chat conversation `conv`.
    pub fn register_for(
        &self,
        id: &str,
        kind: WriterKind,
        label: &str,
        roots: Vec<PathBuf>,
        conv: Option<&str>,
    ) -> anyhow::Result<Arc<ClaimWriter>> {
        self.ensure_dir()?;
        self.gc(now_ns());
        let info = WriterInfo {
            id: id.to_string(),
            kind,
            label: label.to_string(),
            pid: std::process::id(),
            roots: roots.into_iter().map(canonical_root).collect(),
            started_ns: now_ns(),
            ended_ns: None,
            conv: conv.map(str::to_string),
            parent: std::env::var(WRITER_ID_ENV).ok().filter(|v| !v.is_empty()),
        };
        atomic_write(&self.writer_path(&stem(id)), &serde_json::to_vec(&info)?)?;
        Ok(Arc::new(ClaimWriter {
            journal: self.clone(),
            info,
            baseline: OnceLock::new(),
            finished: AtomicBool::new(false),
            trace: Trace::default(),
        }))
    }

    /// Every writer still relevant at `since_ns`, with its claims and traced
    /// writes made at or after it. Unreadable files and half-written lines are
    /// skipped.
    pub fn snapshot(&self, since_ns: i64) -> JournalSnapshot {
        let mut snap = self.writers(since_ns);
        for w in &mut snap.writers {
            let stem = stem(&w.info.id);
            w.claims = read_claims(&self.claims_path(&stem), since_ns);
            w.trace = read_trace(&self.trace_path(&stem), since_ns);
        }
        snap
    }

    /// [`Self::snapshot`] without claims and traced writes.
    pub(super) fn writers(&self, since_ns: i64) -> JournalSnapshot {
        let mut writers = Vec::new();
        let mut earlier = Vec::new();
        for (stem, info, writer_path) in self.writer_files() {
            let end = self.effective_end(&stem, &info, &writer_path);
            if end.is_some_and(|e| e < since_ns) {
                earlier.push(info);
                continue;
            }
            writers.push(WriterRecord {
                info,
                effective_end_ns: end,
                claims: Vec::new(),
                trace: Vec::new(),
                objects_dir: self.objects_dir(&stem),
            });
        }
        JournalSnapshot { writers, earlier }
    }

    /// The trace of the writer `id`.
    pub(super) fn trace_of(&self, id: &str) -> PathBuf {
        self.trace_path(&stem(id))
    }

    /// Remove everything of a writer whose effective end is older than
    /// [`CLAIM_TTL_NS`], and return how many there were. The trace and the old
    /// contents of a writer go as soon as no turn can ask for them any more:
    /// the folder is usually in memory.
    pub fn gc(&self, now_ns: i64) -> usize {
        let writers: Vec<_> = self
            .writer_files()
            .into_iter()
            .map(|(stem, info, path)| {
                let end = self.effective_end(&stem, &info, &path);
                (stem, info, path, end)
            })
            .collect();
        // Only chat turns look at the traces of others.
        let oldest_turn = writers
            .iter()
            .filter(|(_, info, _, end)| info.kind == WriterKind::ChatTurn && end.is_none())
            .map(|(_, info, ..)| info.started_ns)
            .min();
        let mut removed = 0;
        for (stem, _, writer_path, end) in &writers {
            let Some(end) = *end else { continue };
            if end < now_ns - CLAIM_TTL_NS {
                let _ = std::fs::remove_file(self.claims_path(stem));
                self.remove_trace(stem);
                if std::fs::remove_file(writer_path).is_ok() {
                    removed += 1;
                }
            } else if end < now_ns - TRACE_GRACE_NS
                && oldest_turn.is_none_or(|started| started > end)
                && trace_has_ended(&self.trace_path(stem))
            {
                self.remove_trace(stem);
            }
        }
        removed
    }

    /// When the writer made its last write: `None` while its process lives and
    /// it has not finished. A process the agent left behind goes on writing
    /// after the end of the turn, and its trace shows that. A writer that died
    /// without finishing ends when one of its files was last written.
    fn effective_end(&self, stem: &str, info: &WriterInfo, writer_path: &Path) -> Option<i64> {
        let mtime = |p: &Path| {
            std::fs::metadata(p)
                .map(|m| crate::turn_capture::walk::mtime_ns(&m))
                .unwrap_or(0)
        };
        let traced = mtime(&self.trace_path(stem));
        if let Some(e) = info.ended_ns {
            return Some(e.max(traced));
        }
        if pid_alive(info.pid) {
            return None;
        }
        Some(mtime(writer_path).max(mtime(&self.claims_path(stem))).max(traced))
    }

    /// `(stem, info, path)` of every parsable `*.writer.json`.
    fn writer_files(&self) -> Vec<(String, WriterInfo, PathBuf)> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter_map(|e| {
                let path = e.path();
                let stem = path
                    .file_name()?
                    .to_str()?
                    .strip_suffix(WRITER_SUFFIX)?
                    .to_string();
                let info: WriterInfo = serde_json::from_slice(&std::fs::read(&path).ok()?).ok()?;
                Some((stem, info, path))
            })
            .collect()
    }
}

fn read_claims(path: &Path, since_ns: i64) -> Vec<Claim> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|l| serde_json::from_str::<Claim>(l).ok())
        .filter(|c| c.at_ns >= since_ns)
        .collect()
}

fn read_trace(path: &Path, since_ns: i64) -> Vec<TraceLine> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|l| serde_json::from_str::<TraceLine>(l).ok())
        .filter(|l| match l {
            TraceLine::Touch { at_ns, .. } | TraceLine::Ignored { at_ns, .. } => *at_ns >= since_ns,
            TraceLine::End => false,
        })
        .collect()
}

/// The last process of the trace is gone.
fn trace_has_ended(path: &Path) -> bool {
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    std::io::BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .any(|l| matches!(serde_json::from_str(&l), Ok(TraceLine::End)))
}

/// Whether a writer's trace names every write of its agent
/// ([`ClaimWriter::trace_state`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TraceState {
    /// Tracing was not asked for, or does not exist here.
    Off,
    Complete,
    /// Something is missing, and why.
    Incomplete(String),
}

/// The tracing part of a [`ClaimWriter`].
#[derive(Default)]
struct Trace {
    /// Tracing was asked for.
    asked: AtomicBool,
    /// Taken out when the writer finishes.
    tracer: Mutex<Option<Arc<WriteTracer>>>,
    /// Agent processes started so far.
    launches: AtomicU32,
    /// The helper was given one of them.
    attached: AtomicBool,
    /// The agent runs inside gaviero ([`ClaimWriter::trace_in_process`]).
    in_process: AtomicBool,
    /// Bytes of old contents kept by [`ClaimWriter::record_before`].
    kept: AtomicU64,
    /// Why the trace has a gap that the helper does not know of.
    lost: OnceLock<String>,
}

/// A registered writer. Holds no lock over I/O: every claim is one appended
/// line.
pub struct ClaimWriter {
    journal: ClaimJournal,
    info: WriterInfo,
    /// Pre-write state of the writer's scope (chat turns: the capture
    /// baseline), for claims whose emitter could not hash before writing.
    baseline: OnceLock<(Vec<PathBuf>, HashMap<String, Before>)>,
    finished: AtomicBool,
    trace: Trace,
}

impl std::fmt::Debug for ClaimWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClaimWriter")
            .field("id", &self.info.id)
            .field("kind", &self.info.kind)
            .finish()
    }
}

impl ClaimWriter {
    pub fn info(&self) -> &WriterInfo {
        &self.info
    }

    pub fn id(&self) -> &str {
        &self.info.id
    }

    pub fn journal(&self) -> &ClaimJournal {
        &self.journal
    }

    /// The pre-write state of `roots`, keyed by [`claim_key`]. A second call
    /// is ignored.
    pub fn set_baseline(&self, roots: Vec<PathBuf>, entries: HashMap<String, Before>) {
        let roots = roots.iter().map(|r| simplify_path(r)).collect();
        let _ = self.baseline.set((roots, entries));
    }

    fn baseline_before(&self, path: &Path, key: &str) -> Before {
        let Some((roots, entries)) = self.baseline.get() else {
            return Before::Unknown;
        };
        if let Some(b) = entries.get(key) {
            return b.clone();
        }
        let p = simplify_path(path);
        if roots.iter().any(|r| p.starts_with(r)) {
            Before::Absent
        } else {
            Before::Unknown
        }
    }

    /// Append a claim for `write`, hashing the file's current content.
    /// Errors are logged, never raised.
    pub fn record(&self, write: &FileWrite) {
        let after = hash_file(&write.path).ok();
        let key = claim_key(&write.path);
        let before = match &write.before {
            Before::Unknown => self.baseline_before(&write.path, &key),
            b => b.clone(),
        };
        self.append_claim(Claim { key, before, after, at_ns: now_ns() });
    }

    /// [`Self::record`] for a name in which no link is followed: `after` is
    /// what the walk finds under it.
    pub(crate) fn record_name(&self, name: &Path, after: Option<String>) {
        let key = path_key(name);
        let before = self.baseline_before(name, &key);
        self.append_claim(Claim { key, before, after, at_ns: now_ns() });
    }

    fn append_claim(&self, claim: Claim) {
        if let Err(e) = self.append(&claim) {
            tracing::warn!(
                target: "write_claims",
                "recording a write claim for {} failed: {e:#}",
                claim.key
            );
        }
    }

    pub fn record_all(&self, writes: &[FileWrite]) {
        for w in writes {
            self.record(w);
        }
    }

    fn append(&self, claim: &Claim) -> anyhow::Result<()> {
        let mut line = serde_json::to_string(claim)?;
        line.push('\n');
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let mut file = opts.open(self.journal.claims_path(&stem(&self.info.id)))?;
        file.write_all(line.as_bytes())?;
        Ok(())
    }

    /// Trace the writes of the agent's processes in `scope` from now on
    /// ([`crate::write_trace`]). `false` when that does not work; the agent
    /// then runs untraced. Blocks.
    pub fn start_tracing(&self, scope: &CaptureScope) -> bool {
        self.start_tracing_from(Path::new(&crate::mcp::resolver::resolve_cli_binary()), scope)
    }

    /// [`Self::start_tracing`] with `helper` as the `gaviero-cli`.
    pub fn start_tracing_from(&self, helper: &Path, scope: &CaptureScope) -> bool {
        self.trace_with(scope, |config| WriteTracer::start(helper, config))
    }

    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn start_tracing_in_thread(&self, scope: &CaptureScope) -> bool {
        self.trace_with(scope, WriteTracer::start_in_thread)
    }

    fn trace_with(
        &self,
        scope: &CaptureScope,
        start: impl FnOnce(&TraceConfig) -> std::io::Result<WriteTracer>,
    ) -> bool {
        if !write_trace::SUPPORTED {
            return false;
        }
        self.trace.asked.store(true, Ordering::SeqCst);
        let stem = stem(&self.info.id);
        let config = TraceConfig {
            version: TRACE_VERSION,
            trace_file: self.journal.trace_path(&stem),
            objects_dir: self.journal.objects_dir(&stem),
            roots: scope.roots.clone(),
            excludes: scope.excludes.clone(),
            include_ignored: scope.include_ignored.clone(),
        };
        match start(&config) {
            Ok(tracer) => {
                *self.tracer_slot() = Some(Arc::new(tracer));
                true
            }
            Err(e) => {
                tracing::warn!(
                    target: "write_claims",
                    "the writes of {} are not traced: {e}",
                    self.info.label
                );
                self.lose_trace(format!("the write tracer could not be started: {e}"));
                false
            }
        }
    }

    fn tracer_slot(&self) -> std::sync::MutexGuard<'_, Option<Arc<WriteTracer>>> {
        self.trace.tracer.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn tracer(&self) -> Option<Arc<WriteTracer>> {
        self.tracer_slot().clone()
    }

    fn lose_trace(&self, why: String) {
        let _ = self.trace.lost.set(why); // the first reason stays
    }

    /// Call this for every agent process, right before it starts.
    pub fn trace_command(&self, cmd: &mut tokio::process::Command) {
        cmd.env(WRITER_ID_ENV, &self.info.id);
        if !self.trace.asked.load(Ordering::SeqCst) {
            return;
        }
        self.trace.launches.fetch_add(1, Ordering::SeqCst);
        if let Some(tracer) = self.tracer().filter(|t| t.alive()) {
            tracer.attach(cmd);
            self.trace.attached.store(true, Ordering::SeqCst);
        }
    }

    /// The agent runs inside gaviero, which calls [`Self::record_before`] for
    /// its writes: a turn without a traced process is complete, too.
    pub fn trace_in_process(&self) {
        self.trace.in_process.store(true, Ordering::SeqCst);
    }

    /// gaviero is about to write or remove the workspace file `path` for this
    /// writer: note what is in it now. The claim ([`Self::record`]) follows
    /// after the write.
    pub fn record_before(&self, path: &Path) {
        let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        self.append_trace(&path, &[self.look_at(&path)]);
    }

    /// [`Self::record_before`] for a name in which no link is followed. One
    /// that leads through a link names no file for the walk.
    pub(crate) fn record_name_before(&self, name: &Path) {
        let line = match real_path(name) == name {
            true => self.look_at(name),
            false => TraceLine::Touch {
                key: path_key(name),
                before: Before::Absent,
                dir: false,
                stored: false,
                from: None,
                made_ns: None,
                at_ns: now_ns(),
            },
        };
        self.append_trace(name, &[line]);
    }

    /// gaviero gives the workspace file or folder `from` the name `to`, with
    /// `rename`, which must fail when the name is not free. The same two lines
    /// as when a traced process does it, with the time before the rename: who
    /// touches the file under its new name comes later. When it fails there is
    /// nothing to note.
    pub fn record_move(
        &self,
        from: &Path,
        to: &Path,
        rename: impl FnOnce() -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        let (left, new_key) = (self.look_at(from), claim_key(to));
        let (made_ns, at_ns) = (write_trace::made_ns(from), now_ns());
        rename()?;
        if let TraceLine::Touch { key, dir, .. } = &left {
            let taken = TraceLine::Touch {
                key: new_key,
                before: Before::Absent,
                dir: *dir,
                stored: false,
                from: Some(key.clone()),
                made_ns,
                at_ns,
            };
            self.append_trace(from, &[left, taken]);
        }
        Ok(())
    }

    /// What has the name `path` now, with its content kept.
    fn look_at(&self, path: &Path) -> TraceLine {
        let objects = self.journal.objects_dir(&stem(&self.info.id));
        let (before, stored, dir) = write_trace::save_before(&objects, path, &self.trace.kept);
        let (key, at_ns) = (claim_key(path), now_ns());
        TraceLine::Touch { key, before, dir, stored, from: None, made_ns: None, at_ns }
    }

    /// `path` is for the log.
    fn append_trace(&self, path: &Path, lines: &[TraceLine]) {
        let result = write_trace::open_trace(&self.journal.trace_path(&stem(&self.info.id)))
            .and_then(|mut file| write_trace::append_lines(&mut file, lines));
        if let Err(e) = result {
            tracing::warn!(
                target: "write_claims",
                "noting the write to {} failed: {e}",
                path.display()
            );
            self.lose_trace(format!("a write of gaviero could not be noted: {e}"));
        }
    }

    /// Whether the trace names every write the agent has made so far. Asks the
    /// helper, so it blocks.
    pub fn trace_state(&self) -> TraceState {
        if !self.trace.asked.load(Ordering::SeqCst) {
            return TraceState::Off;
        }
        if let Some(why) = self.trace.lost.get() {
            return TraceState::Incomplete(why.clone());
        }
        let Some(status) = self.tracer().and_then(|t| t.status()) else {
            return TraceState::Incomplete("the write tracer has stopped".into());
        };
        if let Some(why) = status.lost {
            return TraceState::Incomplete(why);
        }
        let launches = self.trace.launches.load(Ordering::SeqCst);
        if status.attached != launches {
            return TraceState::Incomplete(format!(
                "{} of {launches} agent processes ran untraced",
                launches.saturating_sub(status.attached)
            ));
        }
        if launches == 0 && !self.trace.in_process.load(Ordering::SeqCst) {
            return TraceState::Incomplete("no agent process was traced".into());
        }
        TraceState::Complete
    }

    /// The helper is gone while the agent's process runs: from now on every
    /// write of it fails ([`crate::write_trace`]). An agent inside gaviero can
    /// go on, and the commands it starts from now on are not traced.
    pub fn tracer_died(&self) -> bool {
        self.trace.attached.load(Ordering::SeqCst)
            && !self.trace.in_process.load(Ordering::SeqCst)
            && !self.finished.load(Ordering::SeqCst)
            && self.tracer().is_some_and(|t| !t.alive())
    }

    /// Mark the writer ended. Only the first call writes.
    pub fn finish(&self) {
        if self.finished.swap(true, Ordering::SeqCst) {
            return;
        }
        // The helper goes on while something it traces is left, and then ends
        // the trace. Without a helper nothing can follow.
        let tracer = self.tracer_slot().take();
        let trace_path = self.journal.trace_path(&stem(&self.info.id));
        if tracer.is_none() && trace_path.exists() {
            let _ = write_trace::open_trace(&trace_path)
                .and_then(|mut file| write_trace::append_line(&mut file, &TraceLine::End));
        }
        drop(tracer);
        let mut info = self.info.clone();
        info.ended_ns = Some(now_ns());
        let result = serde_json::to_vec(&info)
            .map_err(anyhow::Error::from)
            .and_then(|bytes| {
                atomic_write(&self.journal.writer_path(&stem(&self.info.id)), &bytes)
            });
        if let Err(e) = result {
            tracing::warn!(
                target: "write_claims",
                "finishing write-claim writer {} failed: {e:#}",
                self.info.id
            );
        }
    }
}

impl Drop for ClaimWriter {
    fn drop(&mut self) {
        self.finish()
    }
}

/// A swarm agent's writer, carried on its request.
#[derive(Clone)]
pub struct ClaimHandle {
    pub writer: Arc<ClaimWriter>,
    /// Filter other writers' claimed files out of this agent's reconcile
    /// (`turnReview.attribution`).
    pub consume: bool,
}

impl std::fmt::Debug for ClaimHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClaimHandle")
            .field("id", &self.writer.id())
            .field("consume", &self.consume)
            .finish()
    }
}
