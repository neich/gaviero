//! The record of what one turn changed, and the review decisions on it.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::authors::Author;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnOutcome {
    Completed,
    Cancelled,
    Failed,
}

/// One side (before or after) of a changed file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobRef {
    /// SHA-256 hex. `None` only past the first-baseline cap (stat-tracked).
    pub sha256: Option<String>,
    pub size: u64,
    /// Content is in the blob store (≤ [`super::MAX_BLOB_BYTES`]).
    pub stored: bool,
    /// Unix permission bits; `None` off Unix and in records older than this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
    /// Absolute path.
    pub path: PathBuf,
    /// Workspace folder root the path belongs to.
    pub root: PathBuf,
    /// Root-relative path, `/`-separated (display + history).
    pub rel: String,
    pub kind: ChangeKind,
    /// Pre-turn state; `None` = did not exist.
    pub before: Option<BlobRef>,
    /// Post-turn state; `None` = deleted.
    pub after: Option<BlobRef>,
    /// The pre-turn state can be restored (its content is stored, or the file
    /// did not exist).
    pub revertible: bool,
    /// Either side is not UTF-8 text: whole-file decisions only.
    #[serde(default)]
    pub binary: bool,
    /// Turn ids whose window overlapped this turn and changed the same path.
    #[serde(default)]
    pub overlap_with: Vec<String>,
    /// Concurrent agent writers whose activity may explain this unclaimed change (row flag ⚠shared).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub maybe_from: Vec<String>,
    /// Who else changed the file during the turn (other agents, the editor),
    /// proven by the write traces. Such a file is never restored whole.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared_with: Vec<String>,
    /// The versions of a shared file from `before` to `after`, one per run of
    /// the same author, and one more where a file from before the turn got
    /// this name; empty when they are not all known.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<AuthorStep>,
    /// Where the file really was, whatever links led the walk there: set when
    /// it is not there anymore. It is deleted, or its folder has become a link
    /// to another one, and `after` is the file of that name there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<PathBuf>,
    /// The name (as in `rel`) that the file now here had before the turn, or can
    /// have had, when a reject could not bring its text back there. Then this
    /// change is not revertible: that could delete the only copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only_copy_of: Option<String>,
}

/// `author` turned a file's last version into `after`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorStep {
    pub author: Author,
    /// `None` = the file is gone.
    pub after: Option<BlobRef>,
    /// The file got this name, with what it had held under another one before
    /// the turn: these lines are not new.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub moved_here: bool,
}

impl FileChange {
    pub fn before_hash(&self) -> Option<&str> {
        self.before.as_ref().and_then(|b| b.sha256.as_deref())
    }

    pub fn after_hash(&self) -> Option<&str> {
        self.after.as_ref().and_then(|b| b.sha256.as_deref())
    }

    /// What is now where the file was before the turn.
    pub(super) fn hash_in_place(&self) -> Option<&str> {
        self.after_hash().filter(|_| self.place.is_none())
    }

    /// Key used for review decisions (absolute path, `/`-separated).
    pub fn key(&self) -> String {
        self.path.to_string_lossy().replace('\\', "/")
    }
}

/// Everything one turn changed inside the capture scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnChangeSet {
    pub turn_id: String,
    pub conv_id: Option<String>,
    pub started_at_ms: i64,
    pub ended_at_ms: i64,
    pub outcome: TurnOutcome,
    pub files: Vec<FileChange>,
    /// Human-readable notes (baseline capped, sensitive paths reverted, …).
    #[serde(default)]
    pub warnings: Vec<String>,
    /// Sensitive paths restored automatically at turn end (root-relative).
    #[serde(default)]
    pub auto_reverted: Vec<String>,
    /// Changes other writers provably made, left out of `files`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left_out: Vec<LeftOut>,
}

/// A change another writer provably made, left out of this turn's review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeftOut {
    /// Root-relative path, `/`-separated.
    pub rel: String,
    pub root: PathBuf,
    /// The writer's label.
    pub writer: String,
}

impl TurnChangeSet {
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

/// A reviewer's decision on one file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "decision", content = "hunks")]
pub enum FileDecision {
    Keep,
    Revert,
    /// Revert only these hunk indices (from [`super::revert::file_hunks`]).
    RevertHunks(Vec<usize>),
}

/// A change set awaiting review, persisted so it survives restarts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingReview {
    pub set: TurnChangeSet,
    /// Decisions so far, keyed by [`FileChange::key`].
    #[serde(default)]
    pub decisions: BTreeMap<String, FileDecision>,
    /// How the check after the turn ended (`turnReview.checkCommand`).
    /// `None`: no check is set, or it has not ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<crate::turn_check::CheckResult>,
}

impl PendingReview {
    pub fn new(set: TurnChangeSet) -> Self {
        Self {
            set,
            decisions: BTreeMap::new(),
            check: None,
        }
    }
}

/// Outcome of applying one file's decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "result", content = "detail")]
pub enum ResolvedDecision {
    Kept,
    Reverted,
    RevertedHunks(usize),
    Failed(String),
}

/// The archived form of a reviewed turn (`sets/<turn_id>.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewedTurn {
    pub set: TurnChangeSet,
    #[serde(default)]
    pub resolved: BTreeMap<String, ResolvedDecision>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn_check::CheckResult;

    /// The JSON is what a pending review's file on disk holds.
    #[test]
    fn a_saved_review_keeps_its_check_and_an_older_file_still_loads() {
        let mut review = PendingReview::new(TurnChangeSet {
            turn_id: "t1".into(),
            conv_id: Some("c1".into()),
            started_at_ms: 1,
            ended_at_ms: 2,
            outcome: TurnOutcome::Completed,
            files: vec![],
            warnings: vec![],
            auto_reverted: vec![],
            left_out: vec![],
        });
        // Without a check the file is what older builds write.
        let older = serde_json::to_string(&review).unwrap();
        assert!(!older.contains("\"check\""), "{older}");
        assert_eq!(serde_json::from_str::<PendingReview>(&older).unwrap(), review);

        review.check = Some(CheckResult {
            command: "cargo test".into(),
            passed: false,
            status: "exit status: 101".into(),
            output: "1 failed\n".into(),
            duration_ms: 12,
        });
        let saved = serde_json::to_string_pretty(&review).unwrap();
        assert_eq!(serde_json::from_str::<PendingReview>(&saved).unwrap(), review);
    }
}
