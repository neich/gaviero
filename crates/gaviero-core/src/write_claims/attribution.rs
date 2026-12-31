//! The decision rule: whose change is this?

use std::path::{Path, PathBuf};

use super::journal::{Before, Claim, WriterInfo, WriterKind, claim_key};
use super::liveness::pid_alive;
use crate::turn_capture::authors::Author;
use crate::write_trace::TraceLine;

/// Every writer relevant to a window, read once.
#[derive(Debug, Clone, Default)]
pub struct JournalSnapshot {
    pub writers: Vec<WriterRecord>,
    /// Those that ended before the window. A later one may name them as its
    /// parent.
    pub earlier: Vec<WriterInfo>,
}

#[derive(Debug, Clone)]
pub struct WriterRecord {
    pub info: WriterInfo,
    /// `None` while the writer runs.
    pub effective_end_ns: Option<i64>,
    pub claims: Vec<Claim>,
    /// Its traced writes, in the order they were noted.
    pub trace: Vec<TraceLine>,
    /// The old contents the trace names, each under its SHA-256.
    pub objects_dir: PathBuf,
}

/// How a changed file relates to one writer's window. Label lists are
/// sorted and deduplicated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Only this writer claimed it.
    Own,
    /// This writer and these others claimed it.
    Shared(Vec<String>),
    /// Another writer provably made the change.
    Foreign(String),
    /// Nobody proved it; these agent writers were active over the path.
    Unclaimed(Vec<String>),
}

/// A claim shows the write changed the file: its before-state is known and
/// differs from the after-state.
pub fn proves_change(before: &Before, after: Option<&str>) -> bool {
    match before {
        Before::Unknown => false,
        Before::Absent => after.is_some(),
        Before::Hash(h) => after != Some(h.as_str()),
    }
}

/// `w` is another turn of the conversation of `own`. The same conversation can
/// be open in a second gaviero, where it goes its own way: turns that two
/// processes run at the same time are two agents.
fn same_conversation(own: &WriterInfo, w: &WriterInfo) -> bool {
    let elsewhere = || {
        w.pid != own.pid
            && w.ended_ns.is_none_or(|end| end > own.started_ns)
            && pid_alive(w.pid)
    };
    w.conv.is_some() && w.conv == own.conv && !elsewhere()
}

fn sorted_labels<'a>(labels: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut out: Vec<String> = labels.map(str::to_string).collect();
    out.sort();
    out.dedup();
    out
}

impl JournalSnapshot {
    /// Who `w` writes for, seen from the turn `own`: the turn itself for its
    /// own writer, for another turn of its conversation (whose processes may
    /// go on) and for a gaviero run that one of these started; else the agent
    /// at the start of the chain.
    pub fn owner(&self, own: &WriterInfo, w: &WriterInfo) -> Author {
        match self.other_starter(own, w) {
            None => Author::Own,
            Some(top) => Author::Other(top.label.clone()),
        }
    }

    /// The topmost known writer that `w` was started by, itself when there is
    /// none; `None` when `w` belongs to `own`.
    pub(crate) fn other_starter<'a>(
        &'a self,
        own: &WriterInfo,
        w: &'a WriterInfo,
    ) -> Option<&'a WriterInfo> {
        let mut top = w;
        // No chain is longer than this; one that is goes in circles.
        for _ in 0..=self.writers.len() + self.earlier.len() {
            if top.id == own.id || same_conversation(own, top) {
                return None;
            }
            let Some(parent) = top.parent.as_deref().and_then(|id| self.info(id)) else {
                break;
            };
            top = parent;
        }
        Some(top)
    }

    fn info(&self, id: &str) -> Option<&WriterInfo> {
        let mut known = self.writers.iter().map(|w| &w.info).chain(&self.earlier);
        known.find(|w| w.id == id)
    }

    /// Classify the change of `path` (now holding `current`, `None` =
    /// absent) for writer `own_id`, whose window is
    /// `window_start_ns..=until_ns`.
    pub fn classify(
        &self,
        own_id: &str,
        window_start_ns: i64,
        until_ns: i64,
        path: &Path,
        current: Option<&str>,
    ) -> Verdict {
        self.classify_key(own_id, window_start_ns, until_ns, &claim_key(path), current)
    }

    /// [`Self::classify`] for the file with the key `key`.
    pub(crate) fn classify_key(
        &self,
        own_id: &str,
        window_start_ns: i64,
        until_ns: i64,
        key: &str,
        current: Option<&str>,
    ) -> Verdict {
        let in_window =
            |c: &Claim| c.key == key && window_start_ns <= c.at_ns && c.at_ns <= until_ns;
        let claimed = |w: &WriterRecord| w.claims.iter().any(in_window);

        if self
            .writers
            .iter()
            .any(|w| w.info.id == own_id && claimed(w))
        {
            let others = sorted_labels(
                self.writers
                    .iter()
                    .filter(|w| w.info.id != own_id && claimed(w))
                    .map(|w| w.info.label.as_str()),
            );
            return if others.is_empty() {
                Verdict::Own
            } else {
                Verdict::Shared(others)
            };
        }

        let latest = self
            .writers
            .iter()
            .filter(|w| w.info.id != own_id)
            .flat_map(|w| w.claims.iter().filter(|c| in_window(c)).map(move |c| (w, c)))
            .max_by_key(|(_, c)| c.at_ns);
        if let Some((w, c)) = latest
            && c.after.as_deref() == current
            && (w.info.kind == WriterKind::Host
                || w.info.started_ns <= window_start_ns
                || proves_change(&c.before, c.after.as_deref()))
        {
            return Verdict::Foreign(w.info.label.clone());
        }

        let own = self.info(own_id);
        Verdict::Unclaimed(sorted_labels(
            self.writers
                .iter()
                .filter(|w| {
                    w.info.id != own_id
                        // A turn before this one, with a process still at work.
                        && !own.is_some_and(|own| same_conversation(own, &w.info))
                        && w.info.kind != WriterKind::Host
                        && w.info.started_ns <= until_ns
                        && w.effective_end_ns.is_none_or(|e| e >= window_start_ns)
                        && (w
                            .info
                            .roots
                            .iter()
                            .any(|r| key.starts_with(&format!("{}/", claim_key(r))))
                            || claimed(w))
                })
                .map(|w| w.info.label.as_str()),
        ))
    }
}
