//! On-demand recap of a project's latest chat work, for the Overview's
//! summary view: the project's recent **segments** — a segment is one
//! conversation's turns from a `/reset` (HISTORY `turn_start.after_reset`),
//! or from its first turn read, up to its next reset — with what each turn
//! asked and did, the decisions and notes the agents flagged, the open
//! questions, and what the newest response says is still to do.
//!
//! **Which segments** ([`select_segments`]): the most recently active one
//! (it holds the latest reset), plus up to four more, from any conversation,
//! that were active within [`SEGMENT_LOOKBACK_MS`] before that segment
//! started. The model-written summaries ([`super::summary`]) cover the same
//! segments under the same ids.
//!
//! Built from the HISTORY tail only when asked ([`build_recap`]), so it reads
//! the responses themselves — the board's [`super::HistoryTail`] keeps only
//! compact digests. Deterministic: no model is called. "Next steps",
//! commands and status lines come from the response's markdown
//! ([`response_digest`]); a response that describes none has none.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use super::WINDOW_MS;
use super::history_tail::ts_ms;
use crate::history::{
    HISTORY_DIR, HISTORY_FILENAME, HistoryKind, HistoryRecord, TurnStatus, rotated_path,
};
use crate::memory::annotations::{TurnAnnotations, parse_and_strip};

/// HISTORY bytes one recap reads: the tail of `turns.ndjson`, topped up from
/// the rotated generation when the current file is shorter.
pub const RECAP_TAIL_BYTES: u64 = 8 * 1024 * 1024;
/// Segments per recap: the latest and up to four earlier ones.
pub const RECAP_MAX_SEGMENTS: usize = 5;
/// How far before the latest segment's start an earlier segment may have
/// been active and still count (48 h).
pub const SEGMENT_LOOKBACK_MS: i64 = 48 * 60 * 60 * 1000;
/// Turns listed per segment (its newest).
pub const RECAP_MAX_TURNS: usize = 12;
/// Decisions, notes, questions, next steps and status lines kept per list.
pub const RECAP_MAX_ITEMS: usize = 8;
const MAX_COMMANDS: usize = 4;
const MAX_CLOSING: usize = 3;
const ITEM_CHARS: usize = 200;
const PROMPT_CHARS: usize = 160;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Recap {
    pub card_key: PathBuf,
    pub name: String,
    pub built_ms: i64,
    /// Most recently active first, at most [`RECAP_MAX_SEGMENTS`].
    pub segments: Vec<SegmentRecap>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SegmentRecap {
    /// `<conv id>/<first turn id>` — the id its summary is stored under.
    pub id: String,
    pub conv_id: String,
    /// The conversation's newest title.
    pub title: String,
    /// The segment's newest turn's model spec.
    pub model: String,
    /// When the segment starts at a recorded `/reset`: that turn's start.
    /// `None` for a conversation's first segment without one (it then goes
    /// back as far as HISTORY was read).
    pub reset_at_ms: Option<i64>,
    /// Start of the segment's first turn.
    pub start_ms: i64,
    /// Turns of the segment that are not listed (older than the newest
    /// [`RECAP_MAX_TURNS`]).
    pub omitted: usize,
    /// Oldest first.
    pub turns: Vec<TurnRecap>,
    /// `decision` flags since the reset, newest first.
    pub decisions: Vec<String>,
    /// Every other flag since the reset: (type, text), newest first.
    pub notes: Vec<(String, String)>,
    /// The newest annotated turn's open questions.
    pub open_questions: Vec<String>,
    /// What the newest response says is left.
    pub latest: Option<ResponseDigest>,
    /// Why more work looks expected; empty when nothing says so.
    pub follow_up: Vec<String>,
    pub last_ms: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TurnRecap {
    pub at_ms: i64,
    pub status: TurnStatus,
    /// The prompt, whitespace collapsed, at most 160 chars.
    pub prompt: String,
    /// The agent's `session_thread` for the turn.
    pub thread: Option<String>,
    pub files: usize,
    pub kept: usize,
    pub reverted: usize,
}

/// What one response says is still to do.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResponseDigest {
    /// Items under a "Next steps" / "TODO" / "Remaining" / "Not run" /
    /// "Follow-up" / "Actions" heading, and `Next:` / `TODO:` lead-ins.
    pub next: Vec<String>,
    /// Lines of fenced shell blocks.
    pub commands: Vec<String>,
    /// Lines naming a state: blocked, in progress, not run, incomplete, …
    pub status: Vec<String>,
    /// The response's last prose lines.
    pub closing: Vec<String>,
}

impl ResponseDigest {
    pub fn is_empty(&self) -> bool {
        self.next.is_empty() && self.commands.is_empty() && self.status.is_empty()
    }
}

/// One turn as read from HISTORY.
pub(crate) struct RawTurn {
    pub(crate) turn_id: String,
    pub(crate) conv_id: String,
    pub(crate) title: Option<String>,
    pub(crate) model: String,
    pub(crate) started_ms: i64,
    pub(crate) ended_ms: Option<i64>,
    pub(crate) status: TurnStatus,
    pub(crate) prompt: String,
    pub(crate) after_reset: bool,
    pub(crate) response: Option<String>,
    pub(crate) files: usize,
    pub(crate) kept: usize,
    pub(crate) reverted: usize,
    pub(crate) reviewed: bool,
}

impl RawTurn {
    pub(crate) fn at_ms(&self) -> i64 {
        self.ended_ms.unwrap_or(self.started_ms)
    }
}

/// One conversation's turns, oldest first, with its newest title.
pub(crate) struct Conversation {
    pub(crate) conv_id: String,
    pub(crate) title: String,
    pub(crate) turns: Vec<RawTurn>,
}

/// One stretch of a conversation: from a reset, or the first turn read, up
/// to the next reset.
pub(crate) struct Segment<'a> {
    /// `<conv id>/<first turn id>`.
    pub(crate) id: String,
    pub(crate) conv_id: &'a str,
    pub(crate) title: &'a str,
    /// Starts at a recorded `/reset`.
    pub(crate) reset: bool,
    /// Oldest first; never empty.
    pub(crate) turns: &'a [RawTurn],
}

impl Segment<'_> {
    pub(crate) fn start_ms(&self) -> i64 {
        self.turns.first().map_or(0, |t| t.started_ms)
    }

    /// When it was last active: its newest turn's end (else start).
    pub(crate) fn end_ms(&self) -> i64 {
        self.turns.iter().map(RawTurn::at_ms).max().unwrap_or(0)
    }
}

/// Every conversation in the HISTORY tail under `state_root`.
pub(crate) fn read_conversations(state_root: &Path) -> Vec<Conversation> {
    let path = state_root.join(HISTORY_DIR).join(HISTORY_FILENAME);
    let mut by_conv: HashMap<String, Vec<RawTurn>> = HashMap::new();
    for turn in read_turns(&path) {
        by_conv.entry(turn.conv_id.clone()).or_default().push(turn);
    }
    by_conv
        .into_iter()
        .map(|(conv_id, mut turns)| {
            turns.sort_by(|a, b| {
                a.started_ms
                    .cmp(&b.started_ms)
                    .then_with(|| a.turn_id.cmp(&b.turn_id))
            });
            let title = turns
                .iter()
                .rev()
                .find_map(|t| t.title.clone().filter(|s| !s.trim().is_empty()))
                .unwrap_or_else(|| "chat".to_string());
            Conversation {
                conv_id,
                title,
                turns,
            }
        })
        .collect()
}

/// The segments a recap and its summary cover, most recently active first:
/// the latest one always, then up to [`RECAP_MAX_SEGMENTS`] − 1 more that
/// were active no earlier than [`SEGMENT_LOOKBACK_MS`] before the latest
/// one started. Only segments active within the board's [`WINDOW_MS`].
pub(crate) fn select_segments(convs: &[Conversation], now_ms: i64) -> Vec<Segment<'_>> {
    let mut all: Vec<Segment<'_>> = Vec::new();
    for conv in convs {
        let mut starts: Vec<usize> = vec![0];
        starts.extend(
            conv.turns
                .iter()
                .enumerate()
                .skip(1)
                .filter(|(_, t)| t.after_reset)
                .map(|(i, _)| i),
        );
        for (k, &start) in starts.iter().enumerate() {
            let end = starts.get(k + 1).copied().unwrap_or(conv.turns.len());
            let turns = &conv.turns[start..end];
            let Some(first) = turns.first() else {
                continue;
            };
            all.push(Segment {
                id: format!("{}/{}", conv.conv_id, first.turn_id),
                conv_id: &conv.conv_id,
                title: &conv.title,
                reset: first.after_reset,
                turns,
            });
        }
    }
    all.retain(|s| s.end_ms() > 0 && now_ms - s.end_ms() <= WINDOW_MS);
    all.sort_by(|a, b| {
        b.end_ms()
            .cmp(&a.end_ms())
            .then_with(|| b.start_ms().cmp(&a.start_ms()))
            .then_with(|| a.id.cmp(&b.id))
    });
    let Some(cutoff) = all.first().map(|s| s.start_ms() - SEGMENT_LOOKBACK_MS) else {
        return Vec::new();
    };
    all.into_iter()
        .enumerate()
        .filter(|(i, s)| *i == 0 || s.end_ms() >= cutoff)
        .map(|(_, s)| s)
        .take(RECAP_MAX_SEGMENTS)
        .collect()
}

/// The recap of the project whose HISTORY lives under `state_root`.
pub fn build_recap(card_key: &Path, name: &str, state_root: &Path, now_ms: i64) -> Recap {
    let convs = read_conversations(state_root);
    let segments = select_segments(&convs, now_ms)
        .iter()
        .map(segment_recap)
        .collect();
    Recap {
        card_key: card_key.to_path_buf(),
        name: name.to_string(),
        built_ms: now_ms,
        segments,
    }
}

/// A turn's `<turn_annotations>`, when its response has one.
pub(crate) fn annotations_of(turn: &RawTurn) -> Option<TurnAnnotations> {
    turn.response
        .as_deref()
        .and_then(|r| parse_and_strip(r).annotations)
}

fn segment_recap(seg: &Segment<'_>) -> SegmentRecap {
    let segment = seg.turns;
    let annotations: Vec<Option<TurnAnnotations>> = segment.iter().map(annotations_of).collect();

    let omitted = segment.len().saturating_sub(RECAP_MAX_TURNS);
    let listed: Vec<TurnRecap> = segment
        .iter()
        .zip(&annotations)
        .skip(omitted)
        .map(|(t, ann)| TurnRecap {
            at_ms: t.at_ms(),
            status: t.status,
            prompt: cut(&collapse(&t.prompt), PROMPT_CHARS),
            thread: ann
                .as_ref()
                .and_then(|a| a.session_thread.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            files: t.files,
            kept: t.kept,
            reverted: t.reverted,
        })
        .collect();

    let mut decisions: Vec<String> = Vec::new();
    let mut notes: Vec<(String, String)> = Vec::new();
    for ann in annotations.iter().rev().flatten() {
        for flag in &ann.flags {
            let text = cut(&collapse(&flag.text), ITEM_CHARS);
            if text.is_empty() {
                continue;
            }
            let kind = flag.kind.trim().to_lowercase();
            if kind == "decision" {
                push_item(&mut decisions, text, RECAP_MAX_ITEMS);
            } else if !notes.iter().any(|(_, t)| *t == text) && notes.len() < RECAP_MAX_ITEMS {
                notes.push((kind, text));
            }
        }
    }
    let mut open_questions: Vec<String> = Vec::new();
    if let Some(ann) = annotations.iter().rev().flatten().next() {
        for q in &ann.open_questions {
            push_item(&mut open_questions, cut(&collapse(q), ITEM_CHARS), RECAP_MAX_ITEMS);
        }
    }
    let latest = segment
        .iter()
        .rev()
        .find_map(|t| t.response.as_deref())
        .map(response_digest);
    let follow_up = follow_up(&open_questions, latest.as_ref(), segment.last());
    let newest = segment.last();
    SegmentRecap {
        id: seg.id.clone(),
        conv_id: seg.conv_id.to_string(),
        title: seg.title.to_string(),
        model: newest.map(|t| t.model.clone()).unwrap_or_default(),
        reset_at_ms: seg.reset.then(|| seg.start_ms()),
        start_ms: seg.start_ms(),
        omitted,
        turns: listed,
        decisions,
        notes,
        open_questions,
        latest,
        follow_up,
        last_ms: seg.end_ms(),
    }
}

fn follow_up(questions: &[String], latest: Option<&ResponseDigest>, last: Option<&RawTurn>) -> Vec<String> {
    let mut out = Vec::new();
    let count = |n: usize, what: &str| format!("{n} {what}{}", if n == 1 { "" } else { "s" });
    if !questions.is_empty() {
        out.push(count(questions.len(), "open question"));
    }
    if let Some(d) = latest {
        if !d.next.is_empty() {
            out.push(count(d.next.len(), "next step"));
        }
        if !d.commands.is_empty() {
            out.push(count(d.commands.len(), "command"));
        }
        if !d.status.is_empty() {
            out.push(count(d.status.len(), "status note"));
        }
    }
    if let Some(last) = last {
        match last.status {
            TurnStatus::Failed => out.push("last turn failed".to_string()),
            TurnStatus::Cancelled => out.push("last turn cancelled".to_string()),
            TurnStatus::Incomplete => out.push("last turn not finished".to_string()),
            TurnStatus::Complete => {}
        }
        if last.files > 0 && !last.reviewed {
            out.push("changes not reviewed yet".to_string());
        }
    }
    out
}

/// The parts of one response that say what is left: next steps, commands to
/// run, status lines and its closing lines. Fenced code never counts as
/// prose; the `<turn_annotations>` block is stripped first.
pub fn response_digest(text: &str) -> ResponseDigest {
    let body = parse_and_strip(text).stripped;
    let mut d = ResponseDigest::default();
    // Inside a fence: its marker (only the same one closes it) and whether
    // it is a shell block.
    let mut fence: Option<(&str, bool)> = None;
    // Under a next-steps heading: whether its list has started.
    let mut next_section: Option<bool> = None;
    let mut prose: Vec<String> = Vec::new();
    for raw in body.lines() {
        let line = raw.trim();
        let marker = ["```", "~~~"]
            .into_iter()
            .find_map(|m| line.strip_prefix(m).map(|rest| (m, rest)));
        if let Some((marker, rest)) = marker {
            match fence {
                None => {
                    fence = Some((marker, is_shell_lang(rest)));
                    continue;
                }
                Some((open, _)) if open == marker && rest.trim().is_empty() => {
                    fence = None;
                    continue;
                }
                // The other marker inside a block is just a line of it.
                Some(_) => {}
            }
        }
        if let Some((_, shell)) = fence {
            if shell && !line.is_empty() && !line.starts_with('#') {
                let command = line.strip_prefix("$ ").unwrap_or(line).trim();
                push_item(&mut d.commands, cut(command, ITEM_CHARS), MAX_COMMANDS);
            }
            continue;
        }
        if line.is_empty() {
            continue;
        }
        if let Some(heading) = heading_text(line) {
            next_section = names_next(&heading).then_some(false);
            continue;
        }
        let (is_item, item) = strip_list_marker(line);
        let item = cut(&item.replace("**", ""), ITEM_CHARS);
        if item.is_empty() {
            continue;
        }
        if let Some(rest) = lead_in_next(&item) {
            push_item(&mut d.next, rest.to_string(), RECAP_MAX_ITEMS);
        } else if let Some(list_started) = next_section {
            if list_started && !is_item {
                // Prose after the section's list ends the section.
                next_section = None;
                if names_status(&item) {
                    push_item(&mut d.status, item.clone(), RECAP_MAX_ITEMS);
                }
            } else {
                next_section = Some(list_started || is_item);
                push_item(&mut d.next, item.clone(), RECAP_MAX_ITEMS);
            }
        } else if names_status(&item) {
            push_item(&mut d.status, item.clone(), RECAP_MAX_ITEMS);
        }
        prose.push(item);
    }
    let skip = prose.len().saturating_sub(MAX_CLOSING);
    d.closing = prose.into_iter().skip(skip).collect();
    d
}

fn is_shell_lang(info: &str) -> bool {
    let lang = info
        .trim()
        .split(|c: char| c.is_whitespace() || c == ',' || c == '{')
        .next()
        .unwrap_or("")
        .to_lowercase();
    matches!(
        lang.as_str(),
        "bash" | "sh" | "shell" | "console" | "zsh" | "fish" | "powershell" | "pwsh" | "ps1" | "cmd" | "bat"
    )
}

/// A markdown heading, a whole-line bold label, or a short line ending in
/// `:` — its text, lower-case.
fn heading_text(line: &str) -> Option<String> {
    if line.starts_with('#') {
        let rest = line.trim_start_matches('#');
        if rest.starts_with(' ') && !rest.trim().is_empty() {
            return Some(rest.trim().to_lowercase());
        }
        return None;
    }
    if let Some(inner) = line.strip_prefix("**") {
        let inner = inner
            .strip_suffix("**:")
            .or_else(|| inner.strip_suffix(":**"))
            .or_else(|| inner.strip_suffix("**"))?;
        if !inner.contains("**") && !inner.trim().is_empty() {
            return Some(inner.trim().trim_end_matches(':').to_lowercase());
        }
        return None;
    }
    if strip_list_marker(line).0 {
        return None;
    }
    let text = line.strip_suffix(':')?;
    (text.chars().count() <= 60 && !text.trim().is_empty()).then(|| text.trim().to_lowercase())
}

/// `(was a list item, text without its marker)`.
fn strip_list_marker(line: &str) -> (bool, String) {
    let mut rest = None;
    for marker in ["- ", "* ", "+ ", "• "] {
        if let Some(r) = line.strip_prefix(marker) {
            rest = Some(r);
            break;
        }
    }
    if rest.is_none() {
        let digits = line.chars().take_while(char::is_ascii_digit).count();
        if digits > 0 {
            let after = &line[digits..];
            rest = after.strip_prefix(". ").or_else(|| after.strip_prefix(") "));
        }
    }
    match rest {
        Some(r) => {
            let r = r.trim();
            let r = ["[ ] ", "[x] ", "[X] "]
                .iter()
                .find_map(|b| r.strip_prefix(b))
                .unwrap_or(r);
            (true, r.trim().to_string())
        }
        None => (false, line.to_string()),
    }
}

/// ` word word ` — lower-case words between single spaces, for phrase
/// matching on word boundaries.
fn words(text: &str) -> String {
    let mut out = String::from(" ");
    for word in text
        .to_lowercase()
        .split(|c: char| !(c.is_alphanumeric() || c == '\'' || c == '-'))
        .filter(|w| !w.is_empty())
    {
        out.push_str(word);
        out.push(' ');
    }
    out
}

fn has_phrase(text: &str, phrases: &[&str]) -> bool {
    let w = words(text);
    phrases.iter().any(|p| w.contains(&format!(" {p} ")))
}

fn names_next(heading: &str) -> bool {
    has_phrase(
        heading,
        &[
            "next", "todo", "to do", "to-do", "remaining", "follow-up", "follow up", "followup",
            "action", "actions", "what's left", "what is left", "left to do", "still to do",
            "manual", "manually", "to run", "pending", "not run", "not done", "open items",
            "you need", "you'll need", "for you",
        ],
    )
}

fn names_status(text: &str) -> bool {
    text.to_lowercase().starts_with("status:")
        || has_phrase(
            text,
            &[
                "blocked", "in progress", "not run", "not yet", "incomplete", "still failing",
                "still fails", "unverified", "not verified", "not tested", "untested",
            ],
        )
}

/// The rest of a `Next:` / `TODO:` / `Follow-up:` line.
fn lead_in_next(text: &str) -> Option<&str> {
    let (head, rest) = text.split_once(':')?;
    let head = head.trim().to_lowercase();
    let lead = matches!(
        head.as_str(),
        "next" | "next step" | "next steps" | "todo" | "to do" | "follow-up" | "follow up"
            | "action" | "action needed" | "remaining"
    );
    let rest = rest.trim();
    (lead && !rest.is_empty()).then_some(rest)
}

fn push_item(list: &mut Vec<String>, text: String, cap: usize) {
    if !text.is_empty() && list.len() < cap && !list.contains(&text) {
        list.push(text);
    }
}

pub(crate) fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

/// Every turn in the last [`RECAP_TAIL_BYTES`] of HISTORY.
fn read_turns(path: &Path) -> Vec<RawTurn> {
    let current = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let mut bytes = Vec::new();
    if current < RECAP_TAIL_BYTES {
        bytes = read_tail(&rotated_path(path), RECAP_TAIL_BYTES - current);
        if !bytes.is_empty() && !bytes.ends_with(b"\n") {
            bytes.push(b'\n');
        }
    }
    bytes.extend(read_tail(path, RECAP_TAIL_BYTES));

    let mut turns: HashMap<String, RawTurn> = HashMap::new();
    for line in bytes.split(|b| *b == b'\n') {
        let Ok(text) = std::str::from_utf8(line) else {
            continue;
        };
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<HistoryRecord>(text) else {
            continue;
        };
        apply(&mut turns, record);
    }
    turns.into_values().collect()
}

/// The last `budget` bytes of `path`, from the first whole line.
fn read_tail(path: &Path, budget: u64) -> Vec<u8> {
    let Ok(mut file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(budget);
    if budget == 0 || file.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut buf = Vec::new();
    if file.take(len - start).read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    if start > 0 {
        match buf.iter().position(|b| *b == b'\n') {
            Some(nl) => {
                buf.drain(..=nl);
            }
            None => buf.clear(),
        }
    }
    buf
}

fn apply(turns: &mut HashMap<String, RawTurn>, record: HistoryRecord) {
    let Some(turn_id) = record.turn_id.clone() else {
        return;
    };
    let ts = ts_ms(&record.ts);
    let turn = turns.entry(turn_id.clone()).or_insert_with(|| RawTurn {
        turn_id: turn_id.clone(),
        conv_id: record.conv_id.clone().unwrap_or_else(|| turn_id.clone()),
        title: None,
        model: String::new(),
        started_ms: ts,
        ended_ms: None,
        status: TurnStatus::Incomplete,
        prompt: String::new(),
        after_reset: false,
        response: None,
        files: 0,
        kept: 0,
        reverted: 0,
        reviewed: false,
    });
    match record.payload {
        HistoryKind::TurnStart(start) => {
            turn.started_ms = ts;
            turn.title = start.conv_title;
            turn.model = start.model;
            turn.prompt = start.prompt;
            turn.after_reset = start.after_reset;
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
            turn.response = end.assistant_excerpt;
        }
        HistoryKind::FilesChanged(files) => turn.files = files.files.len(),
        HistoryKind::TurnReview(review) => {
            turn.reviewed = true;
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
