//! Instance status — the beacon every gaviero TUI publishes on the machine,
//! so one place (the session host's Overview tab, the phone's instance row)
//! can tell what every running gaviero is doing.
//!
//! **Layout.** One directory per machine: `$GAVIERO_STATUS_DIR`, else
//! `<data local dir>/gaviero/status` (`~/.local/share/gaviero/status`,
//! `%LOCALAPPDATA%\gaviero\status`) — persistent on purpose, so the record of
//! a TUI that closed survives a reboot for the 7-day project list; never
//! inside a workspace (sync clients). Each TUI owns one file,
//! `tui-<pid>-<started_ms>.json` ([`InstanceStatus`]), rewritten through a
//! temporary file whenever its content changes and at least every
//! [`HEARTBEAT`]. A clean exit stamps `ended_ms` and keeps the file; files
//! of ended or crashed instances older than [`RETAIN_MS`] are collected
//! when the next beacon starts.
//!
//! **Liveness** ([`InstanceStatus::liveness`]): `ended_ms` set → ended; the
//! pid gone → crashed; not written for [`STALE_AFTER_MS`] → stale; else live.
//!
//! The beacon writes from its own thread ([`StatusBeacon`]); the TUI only
//! sends it the status, so the event loop never touches the disk.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Overrides the machine directory (tests, sandboxes).
pub const STATUS_DIR_ENV: &str = "GAVIERO_STATUS_DIR";
/// A live beacon is rewritten at least this often, changed or not.
pub const HEARTBEAT: Duration = Duration::from_secs(30);
/// A beacon not written for this long belongs to a stuck process.
pub const STALE_AFTER_MS: i64 = 90_000;
/// Ended and crashed beacons are kept this long (the Overview's window).
pub const RETAIN_MS: i64 = 7 * 24 * 60 * 60 * 1000;

const VERSION: u8 = 1;
const PREFIX: &str = "tui-";
const SUFFIX: &str = ".json";

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstanceKind {
    #[default]
    Tui,
}

/// What one conversation is doing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConvState {
    #[default]
    Idle,
    Working,
    WaitingPermission,
    WaitingQuestion,
    /// A turn review is pending: the turn is over, the user decides next.
    Review,
}

impl ConvState {
    /// The agent cannot continue until the user answers.
    pub fn is_waiting(self) -> bool {
        matches!(self, Self::WaitingPermission | Self::WaitingQuestion)
    }

    /// A turn is still going (streaming, or paused on the user).
    pub fn in_turn(self) -> bool {
        matches!(
            self,
            Self::Working | Self::WaitingPermission | Self::WaitingQuestion
        )
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConvStatus {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub state: ConvState,
    /// When `state` last changed (or the beacon first saw it).
    #[serde(default)]
    pub state_since_ms: i64,
    /// When the last turn of this conversation ended, as seen by the beacon.
    #[serde(default)]
    pub last_turn_end_ms: Option<i64>,
    #[serde(default)]
    pub background_agents: u16,
}

/// The TUI SWARM panel's run.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SwarmStatus {
    pub label: String,
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub done: u16,
    #[serde(default)]
    pub failed: u16,
    #[serde(default)]
    pub total: u16,
    #[serde(default)]
    pub cost_usd: f64,
    #[serde(default)]
    pub started_ms: i64,
}

/// One TUI's beacon file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstanceStatus {
    pub v: u8,
    #[serde(default)]
    pub kind: InstanceKind,
    #[serde(default)]
    pub pid: u32,
    #[serde(default)]
    pub started_ms: i64,
    #[serde(default)]
    pub updated_ms: i64,
    #[serde(default)]
    pub ended_ms: Option<i64>,
    /// What the user opened: the `.gaviero-workspace` file, else the folder.
    /// The Overview's card key.
    #[serde(default)]
    pub target: PathBuf,
    /// The folder holding `.gaviero/{history,turns}` (the first root).
    #[serde(default)]
    pub state_root: PathBuf,
    #[serde(default)]
    pub roots: Vec<PathBuf>,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub editor_only: bool,
    #[serde(default)]
    pub in_session_host: bool,
    #[serde(default)]
    pub conversations: Vec<ConvStatus>,
    #[serde(default)]
    pub swarm: Option<SwarmStatus>,
    /// The newest `session_thread` any conversation's agent reported.
    #[serde(default)]
    pub thread: Option<String>,
}

/// Is the instance behind a beacon still there?
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Liveness {
    Live,
    /// The process exists but stopped writing.
    Stale,
    /// It exited through its normal path.
    Ended,
    /// The process is gone without saying so.
    Crashed,
}

impl Liveness {
    /// The process is still running (live or stale).
    pub fn is_running(self) -> bool {
        matches!(self, Self::Live | Self::Stale)
    }
}

impl InstanceStatus {
    /// A beacon for this process, nothing reported yet.
    pub fn new(target: PathBuf, state_root: PathBuf, roots: Vec<PathBuf>, name: String) -> Self {
        let now = now_ms();
        Self {
            v: VERSION,
            kind: InstanceKind::Tui,
            pid: std::process::id(),
            started_ms: now,
            updated_ms: now,
            ended_ms: None,
            target,
            state_root,
            roots,
            name,
            editor_only: false,
            in_session_host: false,
            conversations: Vec::new(),
            swarm: None,
            thread: None,
        }
    }

    /// `tui-<pid>-<started_ms>.json`.
    pub fn file_name(&self) -> String {
        format!("{PREFIX}{}-{}{SUFFIX}", self.pid, self.started_ms)
    }

    pub fn liveness(&self, now_ms: i64) -> Liveness {
        if self.ended_ms.is_some() {
            Liveness::Ended
        } else if !crate::write_claims::pid_alive(self.pid) {
            Liveness::Crashed
        } else if now_ms - self.updated_ms > STALE_AFTER_MS {
            Liveness::Stale
        } else {
            Liveness::Live
        }
    }

    /// Equal apart from the heartbeat time.
    fn same_content(&self, other: &Self) -> bool {
        let mut a = self.clone();
        a.updated_ms = other.updated_ms;
        a == *other
    }
}

/// Stamps when each conversation's state changed and when its turns ended,
/// from successive observations of the state alone.
#[derive(Debug, Default)]
pub struct ConvStateClock {
    seen: HashMap<String, (ConvState, i64, Option<i64>)>,
}

impl ConvStateClock {
    pub fn new() -> Self {
        Self::default()
    }

    /// `(state_since_ms, last_turn_end_ms)` for `id` now in `state`. A turn
    /// ends when a conversation leaves an in-turn state for idle or review.
    pub fn observe(&mut self, id: &str, state: ConvState, now_ms: i64) -> (i64, Option<i64>) {
        match self.seen.get_mut(id) {
            None => {
                self.seen.insert(id.to_string(), (state, now_ms, None));
                (now_ms, None)
            }
            Some(entry) if entry.0 == state => (entry.1, entry.2),
            Some(entry) => {
                if entry.0.in_turn() && !state.in_turn() {
                    entry.2 = Some(now_ms);
                }
                entry.0 = state;
                entry.1 = now_ms;
                (entry.1, entry.2)
            }
        }
    }

    /// Forget conversations that are gone.
    pub fn retain(&mut self, ids: &[&str]) {
        self.seen.retain(|id, _| ids.contains(&id.as_str()));
    }
}

/// The machine's beacon directory.
#[derive(Debug, Clone)]
pub struct StatusDir {
    dir: PathBuf,
}

impl StatusDir {
    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// `$GAVIERO_STATUS_DIR` when set and non-empty, else
    /// `<data local dir>/gaviero/status`. Pure: nothing is created here.
    pub fn machine_default() -> Option<Self> {
        if let Some(v) = std::env::var_os(STATUS_DIR_ENV).filter(|v| !v.is_empty()) {
            return Some(Self::at(PathBuf::from(v)));
        }
        Some(Self::at(dirs::data_local_dir()?.join("gaviero").join("status")))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Every readable beacon with its liveness, most recently written first.
    /// Unreadable or malformed files are skipped.
    pub fn list(&self, now_ms: i64) -> Vec<(InstanceStatus, Liveness)> {
        let mut out: Vec<(InstanceStatus, Liveness)> = self
            .read_all()
            .into_iter()
            .map(|(_, status)| {
                let live = status.liveness(now_ms);
                (status, live)
            })
            .collect();
        out.sort_by(|a, b| b.0.updated_ms.cmp(&a.0.updated_ms));
        out
    }

    /// Remove ended and crashed beacons not written for [`RETAIN_MS`].
    /// Returns how many went.
    pub fn gc(&self, now_ms: i64) -> usize {
        self.read_all()
            .into_iter()
            .filter(|(_, s)| {
                !s.liveness(now_ms).is_running() && now_ms - s.updated_ms > RETAIN_MS
            })
            .filter(|(path, _)| std::fs::remove_file(path).is_ok())
            .count()
    }

    fn read_all(&self) -> Vec<(PathBuf, InstanceStatus)> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter(|e| {
                let name = e.file_name();
                let name = name.to_string_lossy();
                name.starts_with(PREFIX) && name.ends_with(SUFFIX)
            })
            .filter_map(|e| {
                let text = std::fs::read_to_string(e.path()).ok()?;
                let status: InstanceStatus = serde_json::from_str(&text).ok()?;
                Some((e.path(), status))
            })
            .collect()
    }

    /// Write one beacon (temporary file + rename, `0600`).
    pub fn write(&self, status: &InstanceStatus) -> Result<()> {
        if !self.dir.is_dir() {
            std::fs::create_dir_all(&self.dir)
                .with_context(|| format!("creating {}", self.dir.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700));
            }
        }
        let json = serde_json::to_vec_pretty(status)?;
        crate::turn_capture::store::atomic_write(&self.dir.join(status.file_name()), &json)
    }
}

enum Msg {
    Publish(Box<InstanceStatus>),
    End,
}

/// This process's beacon: a writer thread fed by [`Self::publish`].
pub struct StatusBeacon {
    tx: Option<mpsc::Sender<Msg>>,
    handle: Option<std::thread::JoinHandle<usize>>,
}

impl StatusBeacon {
    /// Start writing `status` to `dir`; collects old beacons first.
    pub fn start(dir: StatusDir, status: InstanceStatus) -> Self {
        Self::start_with(dir, status, HEARTBEAT)
    }

    pub(crate) fn start_with(dir: StatusDir, status: InstanceStatus, heartbeat: Duration) -> Self {
        let (tx, rx) = mpsc::channel::<Msg>();
        let handle = std::thread::Builder::new()
            .name("gaviero-status".into())
            .spawn(move || run_beacon(dir, status, heartbeat, rx))
            .ok();
        Self {
            tx: handle.as_ref().map(|_| tx),
            handle,
        }
    }

    /// Report the current status; written only when it changed. Never
    /// blocks. `pid` and `started_ms` stay those of the first status.
    pub fn publish(&self, status: InstanceStatus) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(Msg::Publish(Box::new(status)));
        }
    }

    /// Stamp `ended_ms`, write it and stop the thread. Idempotent.
    pub fn end(&mut self) {
        self.finish();
    }

    /// [`Self::end`], returning how many times the thread wrote the file.
    pub(crate) fn finish(&mut self) -> usize {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Msg::End);
        }
        self.handle
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or(0)
    }
}

impl Drop for StatusBeacon {
    fn drop(&mut self) {
        self.finish();
    }
}

fn run_beacon(
    dir: StatusDir,
    mut last: InstanceStatus,
    heartbeat: Duration,
    rx: mpsc::Receiver<Msg>,
) -> usize {
    dir.gc(now_ms());
    let mut writes = 0usize;
    let write = |status: &mut InstanceStatus, writes: &mut usize| {
        status.updated_ms = now_ms();
        match dir.write(status) {
            Ok(()) => *writes += 1,
            Err(e) => tracing::debug!(error = %e, "status beacon write failed"),
        }
    };
    write(&mut last, &mut writes);
    let mut last_write = Instant::now();
    loop {
        let wait = heartbeat.saturating_sub(last_write.elapsed());
        match rx.recv_timeout(wait) {
            Ok(Msg::Publish(mut next)) => {
                next.pid = last.pid;
                next.started_ms = last.started_ms;
                next.ended_ms = None;
                if !next.same_content(&last) {
                    last = *next;
                    write(&mut last, &mut writes);
                    last_write = Instant::now();
                }
            }
            Ok(Msg::End) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                last.ended_ms = Some(now_ms());
                write(&mut last, &mut writes);
                return writes;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                write(&mut last, &mut writes);
                last_write = Instant::now();
            }
        }
    }
}

#[cfg(test)]
mod tests;
