//! The cross-project Overview: one [`Board`] built from what every gaviero
//! on the machine already records, for the session host's pinned Overview
//! tab.
//!
//! **Sources** (all read-only, all safe to read while gaviero writes them):
//! TUI beacons ([`crate::instance_status`]), `gaviero-cli` run records
//! ([`crate::swarm::live_run`], their `workspace` field), each project's
//! HISTORY (`<state root>/.gaviero/history/turns.ndjson`, tail-read
//! incrementally by [`HistoryTail`]; the agents' `session_thread` and
//! `open_questions` come from the `<turn_annotations>` block kept in
//! `turn_end.assistant_excerpt`), SWARM run records
//! (`<root>/.gaviero/swarm-runs/`), pending turn reviews
//! (`<state root>/.gaviero/turns/pending/`), the user's note
//! (`<card dir>/.gaviero/standing.md`) and pinned follow-ups
//! (`<card dir>/.gaviero/follow-ups.json`, [`read_follow_ups`]).
//!
//! **Cards.** One per opened workspace: the `.gaviero-workspace` file, else
//! the folder. A card is shown while something runs there or it saw
//! activity within [`WINDOW_MS`]. Live cards come first; within each group
//! the card with the newest turn response (a turn's end) leads.
//!
//! **Needs you.** Permission and question waits, pending turn reviews,
//! failed or interrupted runs, and turns or runs that finished after the
//! host's seen mark for the item; oldest first.
//!
//! **Recap** ([`build_recap`]), on demand for one card: the project's recent
//! segments — the latest stretch of work since a `/reset`, plus up to four
//! earlier ones from the 48 h before it, from any conversation — with each
//! segment's turns, decisions, notes, open questions and what the newest
//! response says is left. Deterministic.
//!
//! **Summary** ([`summary`]): the same segments in plain language, written
//! by a model (`overview.summary.model`, default `claude:sonnet`) and cached
//! machine-locally per segment.

mod build;
mod follow_ups;
mod history_tail;
mod recap;
pub mod summary;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

pub use build::OverviewCache;
pub use follow_ups::{
    DismissedQuestion, FollowUpEdit, FollowUpsFile, MAX_PINNED, PinnedFollowUp, edit_follow_ups,
    follow_ups_path, read_follow_ups, render_follow_ups_block,
};
pub use history_tail::{HistoryTail, TAIL_BYTES, TurnDigest};
pub use recap::{
    RECAP_MAX_ITEMS, RECAP_MAX_SEGMENTS, RECAP_MAX_TURNS, RECAP_TAIL_BYTES, Recap,
    ResponseDigest, SEGMENT_LOOKBACK_MS, SegmentRecap, TurnRecap, build_recap, response_digest,
};
pub use summary::{
    DEFAULT_SUMMARY_MODEL, ProjectSummary, SegmentSummary, SummaryConfig, SummaryItem,
    SummaryJob, SummaryState, SummaryStore,
};

use crate::instance_status::{InstanceStatus, Liveness, SwarmStatus};
use crate::swarm::live_run::LiveRun;

/// How far back a project without running work stays on the board.
pub const WINDOW_MS: i64 = crate::instance_status::RETAIN_MS;
/// Activity lines kept per card (the expanded view).
pub const MAX_ACTIVITY: usize = 10;
/// Open questions kept per card.
pub const MAX_QUESTIONS: usize = 10;

/// Everything one build reads besides the files under each project.
#[derive(Debug, Clone, Default)]
pub struct OverviewInputs {
    pub beacons: Vec<(InstanceStatus, Liveness)>,
    pub cli_runs: Vec<LiveRun>,
    /// Local targets the host knows (open tabs, recents): folders or
    /// `.gaviero-workspace` files.
    pub targets: Vec<PathBuf>,
    /// Item key → time up to which the user has seen it (ms).
    pub seen: BTreeMap<String, i64>,
    /// Items that finished before this are seen.
    pub seen_since_ms: i64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Board {
    /// Every card's items, oldest first.
    pub needs_you: Vec<NeedsYou>,
    /// Live cards first, each group newest [`ProjectCard::last_response_ms`]
    /// first, then by [`ProjectCard::last_activity_ms`] and name.
    pub cards: Vec<ProjectCard>,
    pub built_ms: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProjectCard {
    pub key: PathBuf,
    pub name: String,
    pub card_dir: PathBuf,
    pub state_root: PathBuf,
    pub roots: Vec<PathBuf>,
    pub live: LiveSummary,
    pub needs_you: Vec<NeedsYou>,
    /// Newest first, at most [`MAX_ACTIVITY`].
    pub activity: Vec<ActivityLine>,
    pub standing: Standing,
    pub today: Today,
    /// Newest turn, run or instance exit; `now` while the card is live.
    pub last_activity_ms: i64,
    /// When the newest turn response arrived (a turn's end, from HISTORY or
    /// a beacon); 0 when none in the window. The board's sort key.
    pub last_response_ms: i64,
    /// The user's pinned follow-ups, in pinned order.
    pub follow_ups: Vec<FollowUp>,
}

/// One pinned follow-up on a card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FollowUp {
    pub id: String,
    pub text: String,
    /// A turn newer than the pin (or the user's last "not done") lists the
    /// id in `follow_ups_done`. Only the user removes the pin.
    pub done_claimed: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LiveSummary {
    /// Running TUIs on this card.
    pub instances: Vec<InstanceRef>,
    pub working: usize,
    pub waiting: usize,
    pub review: usize,
    /// `gaviero-cli` runs still going.
    pub runs_running: usize,
    /// A SWARM panel run still going.
    pub swarm: Option<SwarmStatus>,
}

impl LiveSummary {
    pub fn is_live(&self) -> bool {
        !self.instances.is_empty() || self.runs_running > 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceRef {
    pub pid: u32,
    pub in_session_host: bool,
    pub stale: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NeedsKind {
    WaitingPermission,
    WaitingQuestion,
    Review,
    RunFailed,
    RunInterrupted,
    Finished,
}

impl NeedsKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::WaitingPermission => "permission",
            Self::WaitingQuestion => "question",
            Self::Review => "review",
            Self::RunFailed => "run failed",
            Self::RunInterrupted => "run interrupted",
            Self::Finished => "finished",
        }
    }

    /// Waits and failures (amber) versus reviews and finishes (blue).
    pub fn is_alert(self) -> bool {
        matches!(
            self,
            Self::WaitingPermission | Self::WaitingQuestion | Self::RunFailed | Self::RunInterrupted
        )
    }

    /// Leaves only when the user dismisses it or visits its tab.
    pub fn is_dismissable(self) -> bool {
        matches!(self, Self::Finished | Self::RunFailed | Self::RunInterrupted)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeedsYou {
    pub kind: NeedsKind,
    /// Seen-mark key ([`item_key_conv`] / [`item_key_run`]).
    pub item_key: String,
    pub card_key: PathBuf,
    pub project: String,
    pub conv_id: Option<String>,
    pub run_id: Option<String>,
    /// The TUI (conversation items) or `gaviero-cli` (CLI runs) behind it.
    pub pid: Option<u32>,
    pub title: String,
    pub since_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityKind {
    Turn,
    SwarmRun,
    CliRun,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ActivityLine {
    pub at_ms: i64,
    pub kind: ActivityKind,
    /// The member folder, for runs in a multi-folder workspace.
    pub folder: Option<String>,
    /// Conversation title or script name.
    pub title: String,
    /// The agent's `session_thread`, else the prompt head; for runs, the
    /// message or agent counts.
    pub summary: String,
    pub files: usize,
    pub kept: usize,
    pub reverted: usize,
    pub outcome: String,
    pub cost_usd: Option<f64>,
    pub conv_id: Option<String>,
    pub run_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Standing {
    /// The user's note: the first non-empty line of `standing.md`.
    pub note: Option<String>,
    /// The newest `session_thread`: (text, conversation title, time).
    pub thread: Option<(String, String, i64)>,
    /// Still-open questions, newest first.
    pub open_questions: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Today {
    pub turns: usize,
    pub runs: usize,
    pub cost_usd: f64,
}

/// `conv:<card key>:<conv id>`.
pub fn item_key_conv(card_key: &Path, conv_id: &str) -> String {
    format!("conv:{}:{conv_id}", card_key.display())
}

/// `run:<run id>`.
pub fn item_key_run(run_id: &str) -> String {
    format!("run:{run_id}")
}

/// Where a card's `.gaviero/` lives: beside a `.gaviero-workspace` file,
/// else in the folder itself (as `Workspace::gaviero_dir`).
pub fn card_dir_for(target: &Path) -> PathBuf {
    if is_workspace_file(target) {
        target
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| target.to_path_buf())
    } else {
        target.to_path_buf()
    }
}

pub(crate) fn is_workspace_file(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()) == Some("gaviero-workspace")
}

/// `<card dir>/.gaviero/standing.md`.
pub fn note_path(card_dir: &Path) -> PathBuf {
    card_dir.join(".gaviero").join("standing.md")
}

/// The note's first non-empty line.
pub fn read_note(card_dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(note_path(card_dir)).ok()?;
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(str::to_string)
}

/// Replace the note (temporary file + rename). Empty text removes it.
/// Turn capture never scans `.gaviero/standing.md`, so this host write needs
/// no ledger entry.
pub fn write_note(card_dir: &Path, text: &str) -> Result<()> {
    let path = note_path(card_dir);
    let text = text.trim();
    if text.is_empty() {
        return match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).with_context(|| format!("removing {}", path.display())),
        };
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    crate::turn_capture::store::atomic_write(&path, format!("{text}\n").as_bytes())
}

#[cfg(test)]
mod tests;
