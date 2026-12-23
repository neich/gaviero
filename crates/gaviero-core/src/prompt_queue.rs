//! The project's prompt queue: prompts the TUI runs one after another in the
//! chat tab the queue owns. Each item that reaches the agent runs as one chat
//! turn, and that turn is the item's *block* of work: HISTORY tags it with the
//! item id (`TurnStart::queue_item`) and turn capture keeps its contents while
//! the item is listed (`TurnCapture::pin_turn`), so a pull request can later be
//! built per prompt.
//!
//! Data and persistence only — the TUI decides when an item runs. One file per
//! project, `<root>/.gaviero/queue.json`, written through a temp file and a
//! rename on every change. A queue read back from disk is always paused, and an
//! item that was running when the writing process went away is marked
//! [`ItemState::Failed`] ("interrupted"): its turn never reached its end, so
//! nothing captured its changes.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// File name under `<root>/.gaviero/`.
pub const QUEUE_FILE: &str = "queue.json";

/// The item text that resets the queue tab's agent session instead of
/// prompting it (compared after trimming).
pub const RESET_ITEM: &str = "/reset";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemState {
    /// Not started; can be edited or deleted.
    Waiting,
    /// Its turn is running in the queue tab.
    Running,
    /// Its turn ended normally (or the `/reset` was applied).
    Done,
    /// The provider failed, the dispatch was refused, or the process ended
    /// while it ran.
    Failed,
    /// The user stopped its turn.
    Cancelled,
}

impl ItemState {
    /// Finished one way or another: kept in the list as a record.
    pub fn is_finished(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Cancelled)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueItem {
    /// `q<n>`, never reused within a project.
    pub id: String,
    /// The prompt exactly as typed (`@file` and `$skill` resolve at dispatch,
    /// as in the chat), or [`RESET_ITEM`].
    pub text: String,
    pub state: ItemState,
    pub added_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_ms: Option<i64>,
    /// The chat turn that ran it: the block's identity in HISTORY and turn
    /// capture. `None` for a `/reset` item and before it starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    /// Why it failed or stopped, or what to know about its block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl QueueItem {
    /// A `/reset` item rather than a prompt.
    pub fn is_reset(&self) -> bool {
        is_reset_text(&self.text)
    }
}

/// Whether `text` is the `/reset` item.
pub fn is_reset_text(text: &str) -> bool {
    text.trim() == RESET_ITEM
}

/// Why an edit or a removal was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueError {
    NoSuchItem(String),
    Started(String),
    Running(String),
    Empty,
}

impl std::fmt::Display for QueueError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoSuchItem(id) => write!(f, "no queue item {id}"),
            Self::Started(id) => write!(f, "item {id} has already started"),
            Self::Running(id) => write!(f, "item {id} is running"),
            Self::Empty => write!(f, "a queue item cannot be empty"),
        }
    }
}

impl std::error::Error for QueueError {}

/// The whole queue as stored.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptQueue {
    /// Dispatching items while the window is idle. Always `false` right after
    /// [`Self::load`].
    #[serde(default)]
    pub running: bool,
    /// The chat tab the queue runs its items in; a new one is opened when
    /// this conversation no longer exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conv_id: Option<String>,
    /// The number in the next item id.
    #[serde(default = "first_id")]
    pub next_id: u64,
    /// In run order: finished items first, as they ran, then the rest.
    #[serde(default)]
    pub items: Vec<QueueItem>,
}

fn first_id() -> u64 {
    1
}

impl PromptQueue {
    pub fn new() -> Self {
        Self {
            next_id: first_id(),
            ..Self::default()
        }
    }

    /// `<root>/.gaviero/queue.json`.
    pub fn path(root: &Path) -> PathBuf {
        root.join(".gaviero").join(QUEUE_FILE)
    }

    /// Read the queue of `root`. A missing file is an empty queue; a file that
    /// cannot be read or parsed is an error, so the caller never overwrites
    /// it. The result is paused, and an item left running is marked failed.
    pub fn load(root: &Path) -> Result<Self> {
        let path = Self::path(root);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::new()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let mut queue: Self = serde_json::from_slice(&bytes)
            .with_context(|| format!("parsing {}", path.display()))?;
        queue.running = false;
        for item in &mut queue.items {
            if item.state == ItemState::Running {
                item.state = ItemState::Failed;
                item.note = Some("interrupted: gaviero ended while it ran".into());
            }
        }
        // A hand-edited file must not make ids repeat.
        let highest = queue
            .items
            .iter()
            .filter_map(|i| i.id.strip_prefix('q')?.parse::<u64>().ok())
            .max()
            .unwrap_or(0);
        queue.next_id = queue.next_id.max(highest + 1).max(first_id());
        Ok(queue)
    }

    /// Write the queue of `root` (temp file + rename).
    pub fn save(&self, root: &Path) -> Result<()> {
        let path = Self::path(root);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        crate::turn_capture::store::atomic_write(&path, &serde_json::to_vec_pretty(self)?)
    }

    /// Append a waiting item; returns its id.
    pub fn add(&mut self, text: &str, now_ms: i64) -> Result<String, QueueError> {
        let text = clean_text(text)?;
        let id = format!("q{}", self.next_id);
        self.next_id += 1;
        self.items.push(QueueItem {
            id: id.clone(),
            text,
            state: ItemState::Waiting,
            added_ms: now_ms,
            started_ms: None,
            ended_ms: None,
            turn_id: None,
            note: None,
        });
        Ok(id)
    }

    /// Replace the text of an item that has not started.
    pub fn edit(&mut self, id: &str, text: &str) -> Result<(), QueueError> {
        let text = clean_text(text)?;
        let item = self
            .get_mut(id)
            .ok_or_else(|| QueueError::NoSuchItem(id.to_string()))?;
        if item.state != ItemState::Waiting {
            return Err(QueueError::Started(id.to_string()));
        }
        item.text = text;
        Ok(())
    }

    /// Remove an item that is not running; returns it.
    pub fn remove(&mut self, id: &str) -> Result<QueueItem, QueueError> {
        let pos = self
            .items
            .iter()
            .position(|i| i.id == id)
            .ok_or_else(|| QueueError::NoSuchItem(id.to_string()))?;
        if self.items[pos].state == ItemState::Running {
            return Err(QueueError::Running(id.to_string()));
        }
        Ok(self.items.remove(pos))
    }

    pub fn get(&self, id: &str) -> Option<&QueueItem> {
        self.items.iter().find(|i| i.id == id)
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut QueueItem> {
        self.items.iter_mut().find(|i| i.id == id)
    }

    /// The first waiting item, in list order.
    pub fn next_waiting(&self) -> Option<&QueueItem> {
        self.items.iter().find(|i| i.state == ItemState::Waiting)
    }

    pub fn running_item(&self) -> Option<&QueueItem> {
        self.items.iter().find(|i| i.state == ItemState::Running)
    }

    pub fn waiting_count(&self) -> usize {
        self.items
            .iter()
            .filter(|i| i.state == ItemState::Waiting)
            .count()
    }

    /// The item whose block is turn `turn_id`.
    pub fn item_for_turn(&self, turn_id: &str) -> Option<&QueueItem> {
        self.items
            .iter()
            .find(|i| i.turn_id.as_deref() == Some(turn_id))
    }

    /// 1-based position of `id` in the list, for display (`#3`).
    pub fn position(&self, id: &str) -> Option<usize> {
        self.items.iter().position(|i| i.id == id).map(|p| p + 1)
    }

    /// Mark `id` running as turn `turn_id`.
    pub fn start_item(&mut self, id: &str, turn_id: Option<String>, now_ms: i64) {
        if let Some(item) = self.get_mut(id) {
            item.state = ItemState::Running;
            item.started_ms = Some(now_ms);
            item.turn_id = turn_id;
            item.note = None;
        }
    }

    /// End `id` in `state` (one of the finished states).
    pub fn finish_item(&mut self, id: &str, state: ItemState, note: Option<String>, now_ms: i64) {
        debug_assert!(state.is_finished());
        if let Some(item) = self.get_mut(id) {
            item.state = state;
            item.ended_ms = Some(now_ms);
            item.note = note;
        }
    }

    /// Turn ids of every listed item: blocks whose contents stay kept.
    pub fn pinned_turns(&self) -> Vec<String> {
        self.items.iter().filter_map(|i| i.turn_id.clone()).collect()
    }
}

/// Trailing whitespace off, `\r\n` as `\n`; an empty prompt is refused.
fn clean_text(text: &str) -> Result<String, QueueError> {
    let text = text.replace("\r\n", "\n").trim_end().to_string();
    if text.trim().is_empty() {
        return Err(QueueError::Empty);
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_never_reused() {
        let mut q = PromptQueue::new();
        let a = q.add("one", 1).unwrap();
        let b = q.add("two", 2).unwrap();
        q.remove(&b).unwrap();
        let c = q.add("three", 3).unwrap();
        assert_eq!((a.as_str(), c.as_str()), ("q1", "q3"));
    }

    #[test]
    fn empty_prompts_are_refused_and_text_is_trimmed_at_the_end() {
        let mut q = PromptQueue::new();
        assert_eq!(q.add("  \n ", 1), Err(QueueError::Empty));
        let id = q.add("  fix it\r\nplease \n", 1).unwrap();
        assert_eq!(q.get(&id).unwrap().text, "  fix it\nplease");
    }

    #[test]
    fn only_waiting_items_can_be_edited_and_running_ones_not_removed() {
        let mut q = PromptQueue::new();
        let id = q.add("one", 1).unwrap();
        q.edit(&id, "uno").unwrap();
        q.start_item(&id, Some("t1".into()), 2);
        assert_eq!(q.edit(&id, "x"), Err(QueueError::Started(id.clone())));
        assert_eq!(q.remove(&id), Err(QueueError::Running(id.clone())));
        q.finish_item(&id, ItemState::Done, None, 3);
        assert_eq!(q.remove(&id).unwrap().text, "uno");
    }

    #[test]
    fn next_waiting_follows_list_order_and_skips_finished_items() {
        let mut q = PromptQueue::new();
        let a = q.add("a", 1).unwrap();
        let b = q.add("b", 1).unwrap();
        q.start_item(&a, Some("t-a".into()), 2);
        q.finish_item(&a, ItemState::Done, None, 3);
        assert_eq!(q.next_waiting().map(|i| i.id.as_str()), Some(b.as_str()));
        assert_eq!(q.item_for_turn("t-a").map(|i| i.id.as_str()), Some(a.as_str()));
        assert_eq!(q.pinned_turns(), vec!["t-a".to_string()]);
    }

    #[test]
    fn load_of_a_missing_file_is_an_empty_queue() {
        let dir = tempfile::tempdir().unwrap();
        let q = PromptQueue::load(dir.path()).unwrap();
        assert!(q.items.is_empty());
        assert_eq!(q.next_id, 1);
    }

    #[test]
    fn reloaded_queue_is_paused_and_an_item_left_running_failed() {
        let dir = tempfile::tempdir().unwrap();
        let mut q = PromptQueue::new();
        q.running = true;
        q.conv_id = Some("c1".into());
        let a = q.add("a", 1).unwrap();
        let b = q.add("b", 1).unwrap();
        q.start_item(&a, Some("t-a".into()), 2);
        q.save(dir.path()).unwrap();

        let back = PromptQueue::load(dir.path()).unwrap();
        assert!(!back.running);
        assert_eq!(back.conv_id.as_deref(), Some("c1"));
        assert_eq!(back.get(&a).unwrap().state, ItemState::Failed);
        assert!(back.get(&a).unwrap().note.as_deref().unwrap().contains("interrupted"));
        assert_eq!(back.get(&a).unwrap().turn_id.as_deref(), Some("t-a"));
        assert_eq!(back.get(&b).unwrap().state, ItemState::Waiting);
        assert_eq!(back.next_id, 3);
    }

    #[test]
    fn an_unreadable_file_is_an_error_not_an_empty_queue() {
        let dir = tempfile::tempdir().unwrap();
        let path = PromptQueue::path(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"{ not json").unwrap();
        assert!(PromptQueue::load(dir.path()).is_err());
    }

    #[test]
    fn next_id_never_falls_below_an_existing_item_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = PromptQueue::path(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            br#"{"items":[{"id":"q7","text":"x","state":"waiting","added_ms":1}]}"#,
        )
        .unwrap();
        let mut q = PromptQueue::load(dir.path()).unwrap();
        assert_eq!(q.add("y", 2).unwrap(), "q8");
    }

    #[test]
    fn reset_items_are_recognised_after_trimming() {
        assert!(is_reset_text("  /reset \n"));
        assert!(!is_reset_text("/reset now"));
        assert!(!is_reset_text("/resets"));
    }
}
