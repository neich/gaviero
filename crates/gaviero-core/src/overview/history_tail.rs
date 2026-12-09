//! Incremental tail reader for one `turns.ndjson`.
//!
//! The first read seeks to the last [`TAIL_BYTES`] and drops the partial
//! line it lands in; later reads parse only the bytes appended since, and
//! keep an unterminated last line for the next read. A file that shrank or
//! (Unix) was replaced is read again from its tail — that is a rotation.
//! Only compact per-turn [`TurnDigest`]s are kept, never raw records.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::history::{HistoryKind, HistoryRecord, TurnStatus};

/// Bytes read from the end of a file the first time.
pub const TAIL_BYTES: u64 = 4 * 1024 * 1024;
/// Turns kept per file; the oldest go first.
const MAX_TURNS: usize = 2000;
const PREVIEW_CHARS: usize = 80;

/// What the Overview needs from one turn.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnDigest {
    pub turn_id: String,
    pub conv_id: Option<String>,
    pub conv_title: Option<String>,
    pub started_ms: i64,
    pub ended_ms: Option<i64>,
    pub status: TurnStatus,
    pub prompt_preview: String,
    /// A `<turn_annotations>` block parsed from the response.
    pub annotated: bool,
    pub thread: Option<String>,
    pub open_questions: Vec<String>,
    /// Pinned follow-up ids the agent claims it finished.
    pub follow_ups_done: Vec<String>,
    pub files: usize,
    pub kept: usize,
    pub reverted: usize,
}

impl TurnDigest {
    fn new(turn_id: String, conv_id: Option<String>, ts_ms: i64) -> Self {
        Self {
            turn_id,
            conv_id,
            conv_title: None,
            started_ms: ts_ms,
            ended_ms: None,
            status: TurnStatus::Incomplete,
            prompt_preview: String::new(),
            annotated: false,
            thread: None,
            open_questions: Vec::new(),
            follow_ups_done: Vec::new(),
            files: 0,
            kept: 0,
            reverted: 0,
        }
    }

    /// When the turn last did something.
    pub fn at_ms(&self) -> i64 {
        self.ended_ms.unwrap_or(self.started_ms)
    }
}

#[derive(Debug)]
pub struct HistoryTail {
    path: PathBuf,
    started: bool,
    offset: u64,
    /// Drop bytes up to the first newline before parsing (a mid-line seek).
    skip_partial: bool,
    identity: Option<(u64, u64)>,
    partial: Vec<u8>,
    turns: HashMap<String, TurnDigest>,
    order: Vec<String>,
    /// Bytes read by the last [`Self::refresh`].
    pub last_read: u64,
}

impl HistoryTail {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            started: false,
            offset: 0,
            skip_partial: false,
            identity: None,
            partial: Vec::new(),
            turns: HashMap::new(),
            order: Vec::new(),
            last_read: 0,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Read whatever was appended since the last call. A missing file reads
    /// as empty.
    pub fn refresh(&mut self) {
        self.last_read = 0;
        let Ok(meta) = std::fs::metadata(&self.path) else {
            self.reset();
            return;
        };
        let len = meta.len();
        let identity = file_identity(&meta);
        if !self.started || len < self.offset || identity != self.identity {
            self.reset();
            self.started = true;
            self.identity = identity;
            self.offset = len.saturating_sub(TAIL_BYTES);
            self.skip_partial = self.offset > 0;
        }
        if len == self.offset {
            return;
        }
        let Ok(mut file) = std::fs::File::open(&self.path) else {
            return;
        };
        if file.seek(SeekFrom::Start(self.offset)).is_err() {
            return;
        }
        let mut buf = Vec::with_capacity((len - self.offset) as usize);
        let Ok(read) = file.take(len - self.offset).read_to_end(&mut buf) else {
            return;
        };
        self.offset += read as u64;
        self.last_read = read as u64;
        if self.skip_partial {
            match buf.iter().position(|b| *b == b'\n') {
                Some(nl) => {
                    buf.drain(..=nl);
                    self.skip_partial = false;
                }
                None => return,
            }
        }
        let mut bytes = std::mem::take(&mut self.partial);
        bytes.extend_from_slice(&buf);
        let complete = match bytes.iter().rposition(|b| *b == b'\n') {
            Some(nl) => {
                self.partial = bytes[nl + 1..].to_vec();
                &bytes[..nl]
            }
            None => {
                self.partial = bytes;
                return;
            }
        };
        for line in complete.split(|b| *b == b'\n') {
            let Ok(text) = std::str::from_utf8(line) else {
                continue;
            };
            let text = text.trim();
            if text.is_empty() {
                continue;
            }
            if let Ok(record) = serde_json::from_str::<HistoryRecord>(text) {
                self.apply(record);
            }
        }
    }

    /// Turns oldest first (by start).
    pub fn turns(&self) -> Vec<&TurnDigest> {
        let mut out: Vec<&TurnDigest> = self.order.iter().filter_map(|id| self.turns.get(id)).collect();
        out.sort_by_key(|t| t.started_ms);
        out
    }

    fn reset(&mut self) {
        self.started = false;
        self.offset = 0;
        self.skip_partial = false;
        self.identity = None;
        self.partial.clear();
        self.turns.clear();
        self.order.clear();
    }

    fn apply(&mut self, record: HistoryRecord) {
        let Some(turn_id) = record.turn_id.clone() else {
            return;
        };
        let ts = ts_ms(&record.ts);
        if !self.turns.contains_key(&turn_id) {
            self.order.push(turn_id.clone());
            self.turns.insert(
                turn_id.clone(),
                TurnDigest::new(turn_id.clone(), record.conv_id.clone(), ts),
            );
            if self.order.len() > MAX_TURNS {
                let old = self.order.remove(0);
                self.turns.remove(&old);
            }
        }
        let Some(turn) = self.turns.get_mut(&turn_id) else {
            return;
        };
        if turn.conv_id.is_none() {
            turn.conv_id = record.conv_id.clone();
        }
        match record.payload {
            HistoryKind::TurnStart(start) => {
                turn.started_ms = ts;
                turn.conv_title = start.conv_title;
                turn.prompt_preview = preview(&start.prompt);
            }
            HistoryKind::TurnEnd(end) => {
                turn.ended_ms = Some(ts);
                turn.status = if end.cancelled {
                    TurnStatus::Cancelled
                } else if end.error.is_some() {
                    TurnStatus::Failed
                } else {
                    TurnStatus::Complete
                };
                if let Some(text) = end.assistant_excerpt.as_deref()
                    && let Some(ann) = crate::memory::annotations::parse_and_strip(text).annotations
                {
                    turn.annotated = true;
                    turn.thread = ann
                        .session_thread
                        .map(|t| t.trim().to_string())
                        .filter(|t| !t.is_empty());
                    turn.open_questions = ann
                        .open_questions
                        .into_iter()
                        .map(|q| q.trim().to_string())
                        .filter(|q| !q.is_empty())
                        .collect();
                    turn.follow_ups_done = ann
                        .follow_ups_done
                        .into_iter()
                        .map(|id| id.trim().to_string())
                        .filter(|id| !id.is_empty())
                        .collect();
                }
            }
            HistoryKind::FilesChanged(files) => turn.files = files.files.len(),
            HistoryKind::TurnReview(review) => {
                turn.kept = review.decisions.iter().filter(|d| d.result == "kept").count();
                turn.reverted = review
                    .decisions
                    .iter()
                    .filter(|d| d.result.starts_with("reverted"))
                    .count();
            }
            _ => {}
        }
    }
}

/// RFC 3339 → Unix ms; 0 when unreadable.
pub(crate) fn ts_ms(ts: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(ts)
        .map(|d| d.timestamp_millis())
        .unwrap_or(0)
}

fn preview(prompt: &str) -> String {
    let collapsed = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= PREVIEW_CHARS {
        return collapsed;
    }
    let mut out: String = collapsed.chars().take(PREVIEW_CHARS).collect();
    out.push('…');
    out
}

#[cfg(unix)]
fn file_identity(meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn file_identity(_meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    None
}
