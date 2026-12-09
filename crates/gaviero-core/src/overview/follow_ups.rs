//! Pinned follow-ups: open items the user keeps for one project
//! (`<card dir>/.gaviero/follow-ups.json`).
//!
//! The user pins an agent's open question (or closes, dismisses, reopens
//! one) from the session host's Overview; up to [`MAX_PINNED`] pins go into
//! every new chat of the project as a `<follow_ups>` block. An agent can
//! only *claim* one is done (`follow_ups_done` in its turn annotations) —
//! the user confirms by closing it.
//!
//! **Only the session host writes this file**; a chat only reads it. Turn
//! capture never scans `.gaviero/` (beyond settings, scripts and skills), so
//! these host writes need no ledger entry.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use super::WINDOW_MS;

/// Most items pinned at once for one project.
pub const MAX_PINNED: usize = 5;

/// Longest pinned text, in characters, put into a chat.
const MAX_BLOCK_TEXT_CHARS: usize = 200;

/// The file's content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FollowUpsFile {
    pub v: u32,
    /// Number of the next id (`f<next_id>`); ids are never reused.
    pub next_id: u64,
    /// In pinned order.
    pub pinned: Vec<PinnedFollowUp>,
    /// Questions the user dismissed or closed, kept for [`WINDOW_MS`] so
    /// the card stops listing them.
    pub dismissed: Vec<DismissedQuestion>,
}

impl Default for FollowUpsFile {
    fn default() -> Self {
        Self {
            v: 1,
            next_id: 1,
            pinned: Vec::new(),
            dismissed: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedFollowUp {
    pub id: String,
    pub text: String,
    #[serde(default)]
    pub pinned_ms: i64,
    /// When the user last said an agent's "done" claim was wrong; 0 never.
    #[serde(default)]
    pub not_done_ms: i64,
}

impl PinnedFollowUp {
    /// A done claim counts only from a turn newer than this.
    pub fn claim_floor_ms(&self) -> i64 {
        self.pinned_ms.max(self.not_done_ms)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DismissedQuestion {
    pub text: String,
    #[serde(default)]
    pub at_ms: i64,
}

/// One change the user makes from the Overview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FollowUpEdit {
    /// Pin an open question.
    Pin { text: String },
    /// Remove a pin; the question may show again.
    Unpin { id: String },
    /// The item is finished: remove the pin and keep the question off the
    /// card.
    Close { id: String },
    /// An agent's done claim is wrong.
    NotDone { id: String },
    /// Keep an open question off the card.
    Dismiss { text: String },
}

/// `<card dir>/.gaviero/follow-ups.json`.
pub fn follow_ups_path(card_dir: &Path) -> PathBuf {
    card_dir.join(".gaviero").join("follow-ups.json")
}

/// The project's follow-ups. A missing file is empty; one that cannot be
/// read or parsed is an error.
pub fn read_follow_ups(card_dir: &Path) -> Result<FollowUpsFile> {
    let path = follow_ups_path(card_dir);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(FollowUpsFile::default()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

/// Apply one edit and save (temporary file + rename). A file that cannot be
/// read is never overwritten: the read error is returned. Dismissed entries
/// older than [`WINDOW_MS`] are dropped on the way.
pub fn edit_follow_ups(card_dir: &Path, edit: &FollowUpEdit, now_ms: i64) -> Result<()> {
    let mut file = read_follow_ups(card_dir)?;
    let before = file.dismissed.len();
    file.dismissed.retain(|d| now_ms - d.at_ms <= WINDOW_MS);
    let mut changed = file.dismissed.len() != before;

    match edit {
        FollowUpEdit::Pin { text } => {
            let text = text.trim();
            if !text.is_empty() && !file.pinned.iter().any(|p| p.text == text) {
                if file.pinned.len() >= MAX_PINNED {
                    bail!("{MAX_PINNED} follow-ups are already pinned; close or unpin one first");
                }
                file.pinned.push(PinnedFollowUp {
                    id: format!("f{}", file.next_id),
                    text: text.to_string(),
                    pinned_ms: now_ms,
                    not_done_ms: 0,
                });
                file.next_id += 1;
                changed = true;
            }
        }
        FollowUpEdit::Unpin { id } => {
            if let Some(i) = file.pinned.iter().position(|p| &p.id == id) {
                file.pinned.remove(i);
                changed = true;
            }
        }
        FollowUpEdit::Close { id } => {
            if let Some(i) = file.pinned.iter().position(|p| &p.id == id) {
                let pin = file.pinned.remove(i);
                dismiss(&mut file, &pin.text, now_ms);
                changed = true;
            }
        }
        FollowUpEdit::NotDone { id } => {
            if let Some(pin) = file.pinned.iter_mut().find(|p| &p.id == id) {
                pin.not_done_ms = now_ms;
                changed = true;
            }
        }
        FollowUpEdit::Dismiss { text } => {
            let text = text.trim();
            if !text.is_empty() {
                dismiss(&mut file, text, now_ms);
                changed = true;
            }
        }
    }

    if !changed {
        return Ok(());
    }
    let path = follow_ups_path(card_dir);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let mut bytes = serde_json::to_vec_pretty(&file).context("serializing follow-ups")?;
    bytes.push(b'\n');
    crate::turn_capture::store::atomic_write(&path, &bytes)
}

fn dismiss(file: &mut FollowUpsFile, text: &str, now_ms: i64) {
    match file.dismissed.iter_mut().find(|d| d.text == text) {
        Some(d) => d.at_ms = now_ms,
        None => file.dismissed.push(DismissedQuestion {
            text: text.to_string(),
            at_ms: now_ms,
        }),
    }
}

/// The `<follow_ups>` block for a new chat; `None` with nothing pinned.
pub fn render_follow_ups_block(pinned: &[PinnedFollowUp]) -> Option<String> {
    if pinned.is_empty() {
        return None;
    }
    let mut out = String::from(
        "<follow_ups>\nOpen items the user pinned for this project. They are background: \
         work on one only when the user's request is about it.\n",
    );
    for p in pinned {
        out.push_str(&format!("- {}: {}\n", p.id, block_text(&p.text)));
    }
    out.push_str(
        "When one is finished, add \"follow_ups_done\": [\"<id>\"] to your turn_annotations \
         block; the user confirms it.\n</follow_ups>",
    );
    Some(out)
}

/// Whitespace collapsed, secrets redacted, at most
/// [`MAX_BLOCK_TEXT_CHARS`] characters.
fn block_text(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let (redacted, _) = crate::secret_scan::redact(&collapsed);
    if redacted.chars().count() <= MAX_BLOCK_TEXT_CHARS {
        return redacted;
    }
    let mut cut: String = redacted.chars().take(MAX_BLOCK_TEXT_CHARS - 1).collect();
    cut.push('…');
    cut
}
