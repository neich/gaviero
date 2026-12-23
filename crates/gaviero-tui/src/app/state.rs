use std::path::PathBuf;

use ratatui::layout::Rect;

pub(super) use crate::editor::diff::{DiffKind, build_simple_diff};
use crate::editor::highlight::StyledSpan;

/// Tree-sitter highlight spans precomputed for a diff view, indexed by the
/// byte offset of each diff line in a synthetic concatenated source. Stored
/// alongside `cached_diff` so it's recomputed only when the selected file
/// changes, not on every render frame.
pub(super) struct DiffHighlightCache {
    /// `line_start_bytes[i]` is the byte offset where diff line `i` starts in
    /// the synthetic source that tree-sitter parsed.
    pub line_start_bytes: Vec<usize>,
    /// Highlight spans sorted by start_byte; the rendering loop applies them
    /// in order and the last matching span wins (matches `editor::view`).
    pub spans: Vec<StyledSpan>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Focus {
    Editor,
    FileTree,
    SidePanel,
    Terminal,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LeftPanelMode {
    FileTree,
    Search,
    Review,
    Changes,
    /// Mandatory post-turn review of files a chat turn changed on disk.
    TurnReview,
}

/// Re-exported so `app::*` keeps importing the preview layout from one place;
/// the definition lives next to the buffer field that owns it.
pub use crate::editor::markdown::MarkdownPreviewMode;

#[derive(Clone, Debug)]
pub struct ReviewProposal {
    /// Stable identifier copied from the source `WriteProposal` so the UI can
    /// detect conflict peers across the open batch even after re-sorting.
    pub id: u64,
    /// Agent/source name carried over from `WriteProposal.source`. Rendered
    /// as a short badge so the reviewer sees which provider produced the
    /// proposal in a mixed-batch inbox.
    pub source: String,
    /// Conversation that produced this proposal. Kept for future per-conv
    /// filtering and audit; the v1 filter cycles by `source` (agent name)
    /// because providers like `claude-chat` use a constant agent_id across
    /// conversations.
    #[allow(dead_code)]
    pub conv_id: Option<String>,
    /// IDs of other proposals in the same batch that target the same path.
    /// Non-empty means this proposal is half of a conflict pair.
    pub conflicts_with: Vec<u64>,
    /// Set to true after the conflicting peer was accepted. A superseded
    /// proposal is rendered with `⊘` and cannot be applied — Unit 7 enforces
    /// pick-one resolution.
    pub superseded: bool,
    pub path: PathBuf,
    pub old_content: Option<String>,
    pub new_content: String,
    pub additions: usize,
    pub deletions: usize,
    /// True when accepting the proposal removes the file from disk rather
    /// than writing `new_content`.
    pub is_deletion: bool,
}

pub struct BatchReviewState {
    pub proposals: Vec<ReviewProposal>,
    pub selected_index: usize,
    pub scroll_offset: usize,
    pub diff_scroll: usize,
    pub(super) cached_diff: Vec<(DiffKind, String)>,
    pub(super) cached_diff_index: usize,
    pub(super) cached_highlights: Option<DiffHighlightCache>,
    /// Active provider filter (matches `ReviewProposal.source`). `None` means
    /// "show everything". Cycled with `Alt+o` / `Alt+i`.
    pub filter_source: Option<String>,
    /// Esc asked "discard the whole review?": the next key answers (`y`
    /// discards, anything else keeps reviewing).
    pub confirm_discard: bool,
}

#[derive(Clone, Debug)]
pub struct ChangesEntry {
    /// Path relative to `repo_workdir` (the form libgit2 expects).
    pub rel_path: String,
    /// Canonical working directory of the repo the entry comes from — the
    /// CHANGES list spans every repo in `App::git_repos`.
    pub repo_workdir: PathBuf,
    /// Header label: `rel_path`, prefixed with the repo tab name when more
    /// than one repo is listed.
    pub label: String,
    pub abs_path: PathBuf,
    pub status_char: char,
    pub additions: usize,
    pub deletions: usize,
    /// Git unmerged path and/or `<<<<<<<` markers in the working tree.
    pub is_conflict: bool,
}

pub struct ChangesState {
    pub entries: Vec<ChangesEntry>,
    pub selected_index: usize,
    pub scroll_offset: usize,
    pub diff_scroll: usize,
    pub(super) cached_diff: Vec<(DiffKind, String)>,
    pub(super) cached_diff_index: usize,
    pub(super) cached_highlights: Option<DiffHighlightCache>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SidePanelMode {
    AgentChat,
    /// Per-turn history: prompt, tool calls, MCP calls, memory call, token
    /// totals. Activated via `Alt+h`.
    HistoryPanel,
    #[allow(dead_code)]
    GitPanel,
    /// Tier A / A4: memory inspection panel. Activated via `Alt+m`.
    MemoryPanel,
    /// Code graph document for the active file. Activated via `Alt+r`.
    CodeGraph,
    /// Run a DSL script and follow its agents. Activated via `Alt+w`.
    SwarmDashboard,
    /// The project's prompt queue (`app/queue_run.rs`). Activated via `Alt+u`.
    Queue,
}

impl SidePanelMode {
    /// The side-panel header arrow's cycle:
    /// CHAT → HISTORY → GIT → MEMORY → CODE GRAPH → SWARM → QUEUE → CHAT.
    pub fn next_in_header_cycle(self) -> Self {
        match self {
            SidePanelMode::AgentChat => SidePanelMode::HistoryPanel,
            SidePanelMode::HistoryPanel => SidePanelMode::GitPanel,
            SidePanelMode::GitPanel => SidePanelMode::MemoryPanel,
            SidePanelMode::MemoryPanel => SidePanelMode::CodeGraph,
            SidePanelMode::CodeGraph => SidePanelMode::SwarmDashboard,
            SidePanelMode::SwarmDashboard => SidePanelMode::Queue,
            SidePanelMode::Queue => SidePanelMode::AgentChat,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PanelVisibility {
    pub file_tree: bool,
    pub editor: bool,
    pub side_panel: bool,
    pub terminal: bool,
}

#[derive(Debug, Clone)]
pub struct LayoutPreset {
    pub file_tree_pct: u16,
    #[allow(dead_code)]
    pub editor_pct: u16,
    pub side_panel_pct: u16,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum ScrollbarTarget {
    Editor,
    /// Markdown rendered preview pane (split or preview-only).
    MarkdownPreview,
    Chat,
    LeftPanel,
    /// Diff pane while a review is active — single proposal (`diff_review`,
    /// scrolls `scroll_top`) or batch file-set (`batch_review`, scrolls
    /// `diff_scroll`). The active one is resolved at scroll time.
    ReviewDiff,
    /// CODE GRAPH side panel body.
    CodeGraph,
    /// The embedded terminal's history (the active tab's scrollback).
    Terminal,
}

#[derive(Default, Clone)]
pub(super) struct LayoutAreas {
    pub tab_area: Rect,
    pub file_tree_area: Option<Rect>,
    pub left_header_area: Option<Rect>,
    pub editor_area: Rect,
    pub preview_area: Option<Rect>,
    pub side_panel_area: Option<Rect>,
    pub side_header_area: Option<Rect>,
    pub terminal_area: Option<Rect>,
    pub status_area: Rect,
    /// The location picker's list, where it was last drawn.
    pub picker_rows: Rect,
}

#[derive(Debug, Clone)]
pub enum MoveState {
    SelectingSource,
    SelectingDest(PathBuf),
    Confirming(PathBuf, PathBuf),
}

/// Codex MCP trust prompt. Fires once before the first Codex chat turn
/// when `mcp.gavieroServer.codexTrust` is still "unknown". Answering
/// persists the choice to `.gaviero/settings.json` and resumes the
/// action that was pending.
#[derive(Debug, Clone)]
pub(crate) struct CodexTrustDialog {
    /// What to replay after the consent prompt resolves (grant or deny).
    pub pending: PendingAfterTrust,
}

/// The action the Codex trust dialog was opened on behalf of, replayed
/// once the user answers.
#[derive(Debug, Clone)]
pub(crate) enum PendingAfterTrust {
    /// A pending codex chat turn — the typed prompt is still in the chat
    /// input buffer (the dialog captures all keys); on grant we
    /// re-synthesize the codex MCP config and replay `send_chat_message`.
    ChatSend,
}

/// Startup prompt for settings files that failed to parse. Gaviero runs
/// without such a file, so the user either quits or continues and lands in
/// the file at the parser's error position.
#[derive(Debug, Clone)]
pub(crate) struct SettingsErrorDialog {
    pub errors: Vec<gaviero_core::workspace::SettingsParseError>,
}

/// Save-time syntax warning. The save has already completed (the user's
/// content is on disk); this dialog reports what the grammar rejected so the
/// problem is impossible to miss. Any key dismisses it.
#[derive(Debug, Clone)]
pub(crate) struct SyntaxErrorDialog {
    pub path: PathBuf,
    pub errors: Vec<gaviero_core::tree_sitter::SyntaxError>,
}

/// DISK CONFLICT: open buffers whose file changed on disk while they held
/// unsaved edits, each waiting for the user to pick the version the buffer
/// keeps (`app/agent_writes.rs`). Open while `paths` is non-empty.
#[derive(Debug, Clone)]
pub(crate) struct DiskConflictDialog {
    /// The buffers' own paths, in arrival order; the first is the one asked.
    pub paths: Vec<PathBuf>,
    /// When the dialog appeared. It is not asked for, so it can land while
    /// the user types: keys are ignored until `agent_writes::SETTLE` passes.
    pub opened_at: std::time::Instant,
}

#[derive(Debug, Clone)]
pub enum TreeDialogKind {
    NewFile,
    NewFolder,
    Rename,
    Delete,
}

#[derive(Debug, Clone)]
pub struct TreeDialog {
    pub kind: TreeDialogKind,
    pub input: String,
    pub cursor: usize,
    pub target_dir: PathBuf,
    pub original_path: Option<PathBuf>,
}

/// State for bulk operations on selected files in the EXPLORER panel.
#[derive(Debug, Clone)]
pub enum BulkOpState {
    /// Waiting for [y/n] to confirm deletion of the listed paths.
    ConfirmDelete { paths: Vec<PathBuf> },
    /// User is navigating the file tree to pick a destination directory.
    SelectingDest { paths: Vec<PathBuf> },
    /// Waiting for [y/n] to confirm moving the listed paths to `dest_dir`.
    ConfirmMove {
        paths: Vec<PathBuf>,
        dest_dir: PathBuf,
    },
    /// Waiting for [y/n] to confirm copying pasted files (from the OS file
    /// manager or a terminal drop) into `dest_dir` (`app::file_paste`).
    ConfirmCopy {
        paths: Vec<PathBuf>,
        dest_dir: PathBuf,
    },
}

impl TreeDialog {
    pub(super) fn new(kind: TreeDialogKind, target_dir: PathBuf) -> Self {
        Self {
            kind,
            input: String::new(),
            cursor: 0,
            target_dir,
            original_path: None,
        }
    }

    pub(super) fn prompt(&self) -> &str {
        match self.kind {
            TreeDialogKind::NewFile => "New file: ",
            TreeDialogKind::NewFolder => "New folder: ",
            TreeDialogKind::Rename => "Rename to: ",
            TreeDialogKind::Delete => "Delete (y/n)? ",
        }
    }

    pub(super) fn insert_char(&mut self, ch: char) {
        self.input.insert(self.cursor, ch);
        self.cursor += ch.len_utf8();
    }

    pub(super) fn backspace(&mut self) {
        if self.cursor > 0 {
            let prev = self.input[..self.cursor]
                .chars()
                .last()
                .map(|c| c.len_utf8())
                .unwrap_or(0);
            self.input.drain(self.cursor - prev..self.cursor);
            self.cursor -= prev;
        }
    }

    pub(super) fn delete(&mut self) {
        if self.cursor < self.input.len() {
            let next = self.input[self.cursor..]
                .chars()
                .next()
                .map(|c| c.len_utf8())
                .unwrap_or(0);
            self.input.drain(self.cursor..self.cursor + next);
        }
    }

    pub(super) fn move_left(&mut self) {
        if self.cursor > 0 {
            let prev = self.input[..self.cursor]
                .chars()
                .last()
                .map(|c| c.len_utf8())
                .unwrap_or(0);
            self.cursor -= prev;
        }
    }

    pub(super) fn move_right(&mut self) {
        if self.cursor < self.input.len() {
            let next = self.input[self.cursor..]
                .chars()
                .next()
                .map(|c| c.len_utf8())
                .unwrap_or(0);
            self.cursor += next;
        }
    }

    pub(super) fn move_home(&mut self) {
        self.cursor = 0;
    }

    pub(super) fn move_end(&mut self) {
        self.cursor = self.input.len();
    }
}

#[cfg(test)]
mod tests {
    use super::SidePanelMode;

    #[test]
    fn header_cycle_visits_history_between_chat_and_git() {
        let mut mode = SidePanelMode::AgentChat;
        let mut seen = Vec::new();
        for _ in 0..7 {
            mode = mode.next_in_header_cycle();
            seen.push(mode);
        }
        assert_eq!(
            seen,
            vec![
                SidePanelMode::HistoryPanel,
                SidePanelMode::GitPanel,
                SidePanelMode::MemoryPanel,
                SidePanelMode::CodeGraph,
                SidePanelMode::SwarmDashboard,
                SidePanelMode::Queue,
                SidePanelMode::AgentChat,
            ]
        );
    }
}
