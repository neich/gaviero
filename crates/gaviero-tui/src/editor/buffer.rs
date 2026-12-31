use std::cell::RefCell;
use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use gaviero_core::turn_capture::authors::{Author, Row, RowChange};
use gaviero_core::{InputEdit, Language, Parser, Point, Tree};
use ropey::Rope;
use unicode_width::UnicodeWidthChar;

use super::diff::DiffKind;
use super::fold::{FoldMap, FoldMarker, HiddenLines};
use super::markdown::MarkdownPreviewMode;
use super::preview_fold::HeadingKey;
use super::wrap::{VisualSegment, char_display_width};

#[derive(Clone, Debug, Default)]
pub struct Cursor {
    pub line: usize,                    // 0-indexed line in rope
    pub col: usize,                     // 0-indexed grapheme offset within line
    pub anchor: Option<(usize, usize)>, // Selection start (line, col), None if no selection
}

#[derive(Clone, Debug, Default)]
pub struct Scroll {
    pub top_line: usize,
    pub left_col: usize,
}

/// Sticky horizontal target for vertical cursor movement.
///
/// `visual` is a display column measured from the left edge of the cursor's
/// *visual row* (the wrapped segment when word wrap is on, the logical line
/// otherwise). `line`/`col` records where the cursor stood when the goal was
/// set: the goal is only reused while the cursor is still exactly there, so any
/// horizontal move, click, jump or edit invalidates it without needing an
/// explicit reset at each of those call sites.
#[derive(Clone, Copy, Debug)]
struct GoalCol {
    line: usize,
    col: usize,
    visual: usize,
}

/// All positions are **char indices** into the Rope (not byte offsets).
#[derive(Clone, Debug)]
pub enum Change {
    Insert {
        pos: usize,
        text: String,
    },
    Delete {
        pos: usize,
        len: usize,
        deleted: String,
    },
}

#[derive(Clone, Debug)]
pub struct Transaction {
    pub changes: Vec<Change>,
    pub cursor_before: Cursor,
}

/// Format compactness level — controls how aggressively F5 reformats.
/// Cycled with F6. Think of it as a density dial: 0 = densest, 2 = most expanded.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum FormatLevel {
    /// Fix indent only, never add or remove lines. Maximum density.
    /// Single-line lists, compact objects, manual alignment — all preserved.
    #[default]
    Compact,
    /// Fix indent + normalize spacing. Keeps single-line constructs that fit
    /// within a reasonable width, but may break overly long lines.
    Normal,
    /// Full reformat via external tools (rustfmt, etc.) or built-in
    /// pretty-printers. One element per line, everything expanded.
    Expanded,
}

impl FormatLevel {
    pub fn next(self) -> Self {
        match self {
            Self::Compact => Self::Normal,
            Self::Normal => Self::Expanded,
            Self::Expanded => Self::Compact,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Normal => "normal",
            Self::Expanded => "expanded",
        }
    }
}

/// Rows [`Buffer::ensure_cursor_visible`] keeps between the cursor and the
/// top / bottom edge of the viewport (halved on very short viewports).
const VERTICAL_SCROLL_MARGIN: usize = 3;

/// "Draw `line` at the top of the source pane", resolved once the pane's
/// geometry is known. See [`Buffer::request_top_line`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TopLineRequest {
    /// File (logical) line.
    pub line: usize,
    /// Move a cursor left off screen into the view (leaving preview-only,
    /// where the cursor was not on screen at all).
    pub bring_cursor: bool,
}

/// Per-line diff classification for a buffer opened in diff-view mode.
/// Indices into this vec are 1:1 with rope lines.
pub struct DiffView {
    pub kinds: Vec<DiffKind>,
    /// Who changed each line, one entry per line like `kinds`; empty when the
    /// tab does not say.
    pub authors: Vec<Option<Author>>,
    /// Set when the changes come from several authors.
    pub labelled: Option<LabelledDiff>,
    /// HEAD content snapshot (for reference / re-diff if needed).
    #[allow(dead_code)]
    pub original_text: String,
}

/// The changes a turn's agent and others made to one file.
pub struct LabelledDiff {
    pub rows: Vec<Row>,
    /// The tab shows only what the turn's agent changed.
    pub own_only: bool,
}

/// What a changed line looks like.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiffMark {
    pub kind: DiffKind,
    /// Somebody else than the turn's agent changed it.
    pub by_other: bool,
}

impl DiffView {
    /// `None` for a line that is not changed.
    pub fn mark(&self, line: usize) -> Option<DiffMark> {
        let kind = *self.kinds.get(line)?;
        let by_other = matches!(self.author(line), Some(Author::Other(_)));
        (kind != DiffKind::Context).then_some(DiffMark { kind, by_other })
    }

    pub fn author(&self, line: usize) -> Option<&Author> {
        self.authors.get(line)?.as_ref()
    }
}

impl LabelledDiff {
    /// Where line `line` is when `own_only` is switched; the line after it
    /// when it is not shown then.
    pub fn line_when_switched(&self, line: usize) -> usize {
        if !self.own_only {
            return self.rows.iter().take(line).filter(|row| !removed_by_other(row)).count();
        }
        let mut shown = self.rows.iter().enumerate().filter(|(_, row)| !removed_by_other(row));
        shown.nth(line).map_or(self.rows.len(), |(i, _)| i)
    }

    /// The text of the tab, and what each of its lines is. With `own_only`,
    /// what others added is there like any other line, and what they removed
    /// is not.
    fn view(self) -> (String, DiffView) {
        let mut text = String::new();
        let mut original_text = String::new();
        let mut kinds = Vec::new();
        let mut authors = Vec::new();
        for row in self.rows.iter().filter(|row| !self.own_only || !removed_by_other(row)) {
            let by_other = matches!(row.author, Some(Author::Other(_)));
            let kind = match row.change {
                RowChange::Added if self.own_only && by_other => DiffKind::Context,
                RowChange::Added => DiffKind::Added,
                RowChange::Removed => DiffKind::Removed,
                RowChange::Context => DiffKind::Context,
            };
            text.push_str(&row.text);
            text.push('\n');
            kinds.push(kind);
            if !self.own_only {
                authors.push(row.author.clone());
            }
            if row.change != RowChange::Added {
                original_text.push_str(&row.text);
                original_text.push('\n');
            }
        }
        (text, DiffView { kinds, authors, labelled: Some(self), original_text })
    }
}

fn removed_by_other(row: &Row) -> bool {
    row.change == RowChange::Removed && matches!(row.author, Some(Author::Other(_)))
}

/// A file opened to be looked at, in the kitty terminal (see `pictures`).
#[derive(Clone, Debug, PartialEq)]
pub enum Document {
    Image,
    /// `pages`: the size of every page in points, once the file was read, or
    /// why it cannot be.
    Pdf {
        pages: Option<Result<Vec<(f32, f32)>, String>>,
    },
}

/// The settings layer a buffer holds and its key highlights, computed by
/// `app::settings_overlay` against the other layers' files on disk.
#[derive(Clone, Debug, Default)]
pub struct SettingsOverlay {
    /// The `$GAVIERO_ROOT/.gaviero/settings.json` shared by every instance.
    pub global: bool,
    /// Highlights for the text as of `text_hash`.
    pub marks: Vec<gaviero_core::settings_overrides::KeyMark>,
    /// Hash of the text the marks were computed for; `None` forces a
    /// recompute (another layer changed).
    pub text_hash: Option<u64>,
}

impl SettingsOverlay {
    /// The marks on `line`, in column order.
    pub fn marks_on(&self, line: usize) -> impl Iterator<Item = &gaviero_core::settings_overrides::KeyMark> {
        self.marks.iter().filter(move |m| m.line == line)
    }
}

pub struct Buffer {
    pub text: Rope,
    pub path: Option<PathBuf>,
    pub language: Option<Language>,
    pub lang_name: Option<String>,
    pub tree: Option<Tree>,
    pub modified: bool,
    pub cursor: Cursor,
    pub scroll: Scroll,
    /// Set when a restored wrapped tab's `scroll.top_line` came from the
    /// session. That offset counts visual rows, which cannot be bounded until
    /// the first render knows the content width; the render path consumes this
    /// once via [`Buffer::take_scroll_clamp_request`].
    restored_scroll_pending: bool,
    /// File line Alt+P asked to show at the top of the source pane. The pane's
    /// width (so its wrapped rows) is only known at the next render, which
    /// consumes it via [`Buffer::take_top_line_request`].
    top_line_request: Option<TopLineRequest>,
    /// Horizontal position vertical movement tries to keep. See [`GoalCol`].
    goal_col: Option<GoalCol>,
    pub undo_stack: Vec<Transaction>,
    pub redo_stack: Vec<Transaction>,
    parser: Option<Parser>,
    /// When true, long lines wrap to the viewport width instead of horizontal scroll.
    pub word_wrap: bool,
    /// Markdown preview layout for *this* buffer (Alt+P). Per-buffer so
    /// previewing one markdown file does not flip every other open one.
    /// Always `Off` on non-markdown buffers.
    pub preview_mode: MarkdownPreviewMode,
    /// Scroll offset of this buffer's rendered preview pane, in preview lines.
    pub preview_scroll: usize,
    /// File line Alt+P asked to show at the top of the rendered preview; the
    /// next preview render resolves it against its own layout and clears it.
    pub preview_top_request: Option<usize>,
    /// Sections collapsed in this buffer's preview (`#` – `###`).
    pub preview_folds: HashSet<HeadingKey>,
    /// Outline depth last applied with Shift+F10 in the preview; `None` once
    /// folds are expanded or toggled one at a time.
    pub preview_outline: Option<u8>,
    /// Tab display width (from settings, default 4).
    pub tab_width: u8,
    /// String used for one indent level (from settings, default "    ").
    pub indent_unit: String,
    /// Compiled indent query for this buffer's language (None = bracket fallback).
    pub indent_query: Option<Arc<gaviero_core::Query>>,
    /// Current format strictness level (cycled with F5).
    pub format_level: FormatLevel,
    /// Active search query to highlight in the editor (None = no highlights).
    pub search_highlight: Option<String>,
    /// Pre-computed search match ranges: Vec<(line, start_col, end_col)>.
    /// Recomputed when search_highlight changes.
    pub search_matches: Vec<(usize, usize, usize)>,
    /// When true, all mutating operations are no-ops. Set on diff-view buffers.
    pub read_only: bool,
    /// When set, the buffer is rendered as a unified diff: each rope line is
    /// tinted by `diff_view.kinds[i]` (Added=green / Removed=red / Context=plain).
    pub diff_view: Option<DiffView>,
    /// Set on a tab that shows its file as pictures instead of as text: the
    /// text is empty, and the preview is all there is to see.
    pub document: Option<Document>,
    /// Git reports this path as unmerged (merge/rebase in progress).
    pub git_unmerged: bool,
    /// Tab label overriding the file name (`global:settings.json`).
    pub tab_label: Option<String>,
    /// Set on a `.gaviero/settings.json` layer: its key highlights against
    /// the other layers ([`SettingsOverlay`]).
    pub settings: Option<SettingsOverlay>,
    /// Parsed `<<<<<<<` / `=======` / `>>>>>>>` regions in the buffer text.
    pub conflict_regions: Vec<gaviero_core::git_conflict::ConflictRegion>,
    /// Index into `conflict_regions` for F8 / F9 navigation.
    pub conflict_index: usize,
    /// Header lines of the currently collapsed fold regions.
    ///
    /// Kept as plain line numbers so an edit only has to shift them (see
    /// [`Buffer::shift_folds_for_change`]); a header that no longer starts a
    /// region is inert rather than wrong.
    folded: BTreeSet<usize>,
    /// Foldable regions for the current text, recomputed on first use after
    /// each edit. `RefCell` because every consumer — the wrap layout, the
    /// gutter, the scroll bounds — reaches it through `&self` on the render
    /// path, and the TUI is single-threaded by construction.
    fold_cache: RefCell<Option<FoldMap>>,
    /// The disk version this buffer is based on: what it last loaded or saved,
    /// or a version the user chose to keep their unsaved edits over. A disk
    /// report of these bytes is nothing new (`app/agent_writes.rs`).
    disk_snapshot: Option<String>,
}

impl Buffer {
    /// Create an empty buffer with no file.
    pub fn empty() -> Self {
        Self {
            text: Rope::new(),
            path: None,
            language: None,
            lang_name: None,
            tree: None,
            modified: false,
            cursor: Cursor::default(),
            scroll: Scroll::default(),
            restored_scroll_pending: false,
            top_line_request: None,
            goal_col: None,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            parser: None,
            word_wrap: false,
            preview_mode: MarkdownPreviewMode::Off,
            preview_scroll: 0,
            preview_top_request: None,
            preview_folds: HashSet::new(),
            preview_outline: None,
            tab_width: 4,
            indent_unit: "    ".to_string(),
            indent_query: None,
            format_level: FormatLevel::default(),
            search_highlight: None,
            search_matches: Vec::new(),
            read_only: false,
            diff_view: None,
            git_unmerged: false,
            document: None,
            tab_label: None,
            settings: None,
            conflict_regions: Vec::new(),
            conflict_index: 0,
            folded: BTreeSet::new(),
            fold_cache: RefCell::new(None),
            disk_snapshot: None,
        }
    }

    /// Whether two paths refer to the same on-disk file.
    pub fn paths_refer_to_same_file(a: &Path, b: &Path) -> bool {
        if a == b {
            return true;
        }
        match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
            (Ok(x), Ok(y)) => x == y,
            _ => false,
        }
    }

    /// Resolve a buffer path to a stable absolute form when possible.
    pub fn resolve_editor_path(path: &Path) -> PathBuf {
        // Simplified form so the buffer path shares the workspace root's
        // prefix components — a bare canonicalize returns verbatim `\\?\`
        // paths on Windows, which fail every strip_prefix-relativization
        // against the simplified root (git status, path labels).
        gaviero_core::util::fs::canonicalize_simplified(path).unwrap_or_else(|_| path.to_path_buf())
    }

    /// Record `content` as the disk version this buffer is based on: the
    /// buffer holds it, or the user chose to keep their unsaved edits over it.
    pub fn note_disk_sync(&mut self, content: impl Into<String>) {
        self.disk_snapshot = Some(content.into());
    }

    /// Whether `disk_content` is the disk version this buffer is based on —
    /// the file has not changed since, whatever the watcher says.
    pub fn disk_matches_snapshot(&self, disk_content: &str) -> bool {
        self.disk_snapshot
            .as_deref()
            .is_some_and(|snap| snap == disk_content)
    }

    /// Open a file from disk.
    pub fn open(path: &Path) -> Result<Self> {
        let path = Self::resolve_editor_path(path);
        let content = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        let text = Rope::from_str(&content);

        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        let language = gaviero_core::tree_sitter::language_for_extension(ext);
        let lang_name =
            gaviero_core::tree_sitter::language_name_for_extension(ext).map(|s| s.to_string());

        let (tree, parser) = if let Some(ref lang) = language {
            let mut parser = Parser::new();
            parser
                .set_language(lang)
                .context("setting tree-sitter language")?;

            let tree = parser.parse(&content, None);
            (tree, Some(parser))
        } else {
            (None, None)
        };

        Ok(Self {
            text,
            path: Some(path.to_path_buf()),
            language,
            lang_name,
            tree,
            modified: false,
            cursor: Cursor::default(),
            scroll: Scroll::default(),
            restored_scroll_pending: false,
            top_line_request: None,
            goal_col: None,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            parser,
            word_wrap: false,
            preview_mode: MarkdownPreviewMode::Off,
            preview_scroll: 0,
            preview_top_request: None,
            preview_folds: HashSet::new(),
            preview_outline: None,
            tab_width: 4,
            indent_unit: "    ".to_string(),
            indent_query: None,
            format_level: FormatLevel::default(),
            search_highlight: None,
            search_matches: Vec::new(),
            read_only: false,
            diff_view: None,
            git_unmerged: false,
            document: None,
            tab_label: None,
            settings: None,
            conflict_regions: Vec::new(),
            conflict_index: 0,
            folded: BTreeSet::new(),
            fold_cache: RefCell::new(None),
            disk_snapshot: Some(content.clone()),
        })
    }

    /// A tab that shows the file at `path` as pictures. Reads nothing.
    pub fn open_document(path: &Path, document: Document) -> Self {
        Self {
            path: Some(Self::resolve_editor_path(path)),
            read_only: true,
            preview_mode: MarkdownPreviewMode::PreviewOnly,
            document: Some(document),
            ..Self::empty()
        }
    }

    /// Open a buffer in read-only diff-view mode. The rope is built so that
    /// each line is one of (context | added | removed) — tree-sitter still
    /// parses it as source code (the per-line classification lives separately
    /// in `diff_view.kinds`, no `+`/`-` prefix is mixed into the text), so
    /// syntax highlighting works on context/added lines naturally.
    pub fn open_diff_view(path: &Path, original: String, current: String) -> Result<Self> {
        use crate::editor::diff::build_simple_diff;

        let old_lines: Vec<&str> = original.lines().collect();
        let new_lines: Vec<&str> = current.lines().collect();
        let diff = build_simple_diff(&old_lines, &new_lines);

        let mut text = String::new();
        let mut kinds = Vec::with_capacity(diff.len());
        for (kind, line) in &diff {
            text.push_str(line);
            text.push('\n');
            kinds.push(*kind);
        }
        let view =
            DiffView { kinds, authors: Vec::new(), labelled: None, original_text: original };
        Self::with_diff_view(path, text, view)
    }

    /// Like [`Buffer::open_diff_view`], for changes by several authors: every
    /// changed line says whose it is, or only this agent's changes are shown.
    pub fn open_labelled_diff(path: &Path, rows: Vec<Row>, own_only: bool) -> Result<Self> {
        let (text, view) = LabelledDiff { rows, own_only }.view();
        Self::with_diff_view(path, text, view)
    }

    /// Switch a labelled diff between this agent's changes and everybody's.
    /// The cursor stays on its line. Returns whether only this agent's are
    /// shown now; `None` when the tab is no labelled diff.
    pub fn switch_own_only(&mut self) -> Option<bool> {
        let mut labelled = self.diff_view.as_mut()?.labelled.take()?;
        self.cursor.line = labelled.line_when_switched(self.cursor.line);
        labelled.own_only = !labelled.own_only;
        let own_only = labelled.own_only;
        let (text, view) = labelled.view();
        self.replace_text(&text);
        self.diff_view = Some(view);
        let query = self.search_highlight.take();
        self.set_search_highlight(query);
        Some(own_only)
    }

    /// A read-only tab with `text`, whose lines are what `view` says.
    fn with_diff_view(path: &Path, text_buf: String, view: DiffView) -> Result<Self> {
        let text = Rope::from_str(&text_buf);

        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        let language = gaviero_core::tree_sitter::language_for_extension(ext);
        let lang_name =
            gaviero_core::tree_sitter::language_name_for_extension(ext).map(|s| s.to_string());

        let (tree, parser) = if let Some(ref lang) = language {
            let mut parser = Parser::new();
            parser
                .set_language(lang)
                .context("setting tree-sitter language")?;
            let tree = parser.parse(&text_buf, None);
            (tree, Some(parser))
        } else {
            (None, None)
        };

        Ok(Self {
            text,
            path: Some(path.to_path_buf()),
            language,
            lang_name,
            tree,
            modified: false,
            cursor: Cursor::default(),
            scroll: Scroll::default(),
            restored_scroll_pending: false,
            top_line_request: None,
            goal_col: None,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            parser,
            word_wrap: false,
            preview_mode: MarkdownPreviewMode::Off,
            preview_scroll: 0,
            preview_top_request: None,
            preview_folds: HashSet::new(),
            preview_outline: None,
            tab_width: 4,
            indent_unit: "    ".to_string(),
            indent_query: None,
            format_level: FormatLevel::default(),
            search_highlight: None,
            search_matches: Vec::new(),
            read_only: true,
            diff_view: Some(view),
            git_unmerged: false,
            document: None,
            tab_label: None,
            settings: None,
            conflict_regions: Vec::new(),
            conflict_index: 0,
            folded: BTreeSet::new(),
            fold_cache: RefCell::new(None),
            disk_snapshot: None,
        })
    }

    /// Re-scan buffer text for conflict markers; `git_unmerged` is OR'd in.
    pub fn refresh_conflict_metadata(&mut self, git_unmerged: bool) {
        let content = self.text.to_string();
        self.conflict_regions = gaviero_core::git_conflict::find_conflict_regions(&content);
        self.git_unmerged =
            git_unmerged || gaviero_core::git_conflict::file_has_conflict_markers(&content);
        if self.conflict_index >= self.conflict_regions.len() {
            self.conflict_index = 0;
        }
    }

    pub fn is_line_in_conflict(&self, line: usize) -> bool {
        self.conflict_regions
            .iter()
            .any(|r| line >= r.start_line && line <= r.end_line)
    }

    /// Jump to the next (`forward`) or previous conflict region; moves cursor.
    pub fn jump_to_conflict(&mut self, forward: bool) -> bool {
        if self.conflict_regions.is_empty() {
            return false;
        }
        let n = self.conflict_regions.len();
        if forward {
            self.conflict_index = (self.conflict_index + 1) % n;
        } else {
            self.conflict_index = (self.conflict_index + n - 1) % n;
        }
        let region = &self.conflict_regions[self.conflict_index];
        self.cursor.line = region.start_line;
        self.cursor.col = 0;
        self.cursor.anchor = None;
        true
    }

    /// Display name for the tab bar: [`Self::tab_label`] when set, else
    /// the file name.
    pub fn display_name(&self) -> &str {
        if let Some(label) = &self.tab_label {
            return label;
        }
        self.path
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("[untitled]")
    }

    /// Apply a transaction: modify rope, update tree, push undo.
    pub fn apply(&mut self, transaction: Transaction) {
        if self.read_only {
            return;
        }
        for change in &transaction.changes {
            self.notify_tree_edit(change);
            self.shift_folds_for_change(change);
            match change {
                Change::Insert { pos, text } => {
                    self.text.insert(*pos, text);
                }
                Change::Delete { pos, len, .. } => {
                    self.text.remove(*pos..*pos + *len);
                }
            }
        }

        self.modified = true;
        self.redo_stack.clear();
        self.undo_stack.push(transaction);
        self.search_highlight = None; // Clear search highlight on any edit
        self.reparse();
        self.invalidate_folds();
        let content = self.text.to_string();
        self.conflict_regions = gaviero_core::git_conflict::find_conflict_regions(&content);
        if self.conflict_index >= self.conflict_regions.len() {
            self.conflict_index = 0;
        }
    }

    /// Undo the last transaction.
    pub fn undo(&mut self) -> bool {
        if self.read_only {
            return false;
        }
        let Some(transaction) = self.undo_stack.pop() else {
            return false;
        };

        // Apply inverse changes in reverse order
        for change in transaction.changes.iter().rev() {
            // Build the inverse change to notify tree-sitter
            let inverse = match change {
                Change::Insert { pos, text } => {
                    let char_len = text.chars().count();
                    Change::Delete {
                        pos: *pos,
                        len: char_len,
                        deleted: text.clone(),
                    }
                }
                Change::Delete { pos, deleted, .. } => Change::Insert {
                    pos: *pos,
                    text: deleted.clone(),
                },
            };
            self.notify_tree_edit(&inverse);
            self.shift_folds_for_change(&inverse);
            match change {
                Change::Insert { pos, text } => {
                    let char_len = text.chars().count();
                    self.text.remove(*pos..*pos + char_len);
                }
                Change::Delete { pos, deleted, .. } => {
                    self.text.insert(*pos, deleted);
                }
            }
        }

        let cursor_before = self.cursor.clone();
        self.cursor = transaction.cursor_before.clone();
        self.redo_stack.push(Transaction {
            changes: transaction.changes,
            cursor_before,
        });
        self.reparse();
        self.invalidate_folds();
        true
    }

    /// Redo the last undone transaction.
    pub fn redo(&mut self) -> bool {
        if self.read_only {
            return false;
        }
        let Some(transaction) = self.redo_stack.pop() else {
            return false;
        };

        for change in &transaction.changes {
            self.notify_tree_edit(change);
            self.shift_folds_for_change(change);
            match change {
                Change::Insert { pos, text } => {
                    self.text.insert(*pos, text);
                }
                Change::Delete { pos, len, .. } => {
                    self.text.remove(*pos..*pos + *len);
                }
            }
        }

        let cursor_before = self.cursor.clone();
        self.cursor = transaction.cursor_before.clone();
        self.undo_stack.push(Transaction {
            changes: transaction.changes,
            cursor_before,
        });
        self.reparse();
        self.invalidate_folds();
        true
    }

    /// Insert a character at the current cursor position.
    /// If there is a selection, replace it.
    pub fn insert_char(&mut self, ch: char) {
        // Never insert carriage returns
        if ch == '\r' {
            return;
        }
        // Replace selection if any
        if self.cursor.anchor.is_some() {
            self.delete_selection();
        }

        let pos = self.cursor_char_pos();
        let text = ch.to_string();
        let transaction = Transaction {
            changes: vec![Change::Insert {
                pos,
                text: text.clone(),
            }],
            cursor_before: self.cursor.clone(),
        };
        self.apply(transaction);

        // Advance cursor
        if ch == '\n' {
            self.cursor.line += 1;
            self.cursor.col = 0;
        } else {
            self.cursor.col += 1;
        }
        self.cursor.anchor = None;
    }

    /// Insert a newline with syntax-aware indentation.
    ///
    /// Uses `gaviero_core::indent::compute_indent` to determine the correct
    /// indentation for the new line based on the buffer's tree-sitter parse
    /// tree (when available) or bracket counting as fallback.
    pub fn insert_newline(&mut self) {
        if self.cursor.anchor.is_some() {
            self.delete_selection();
        }

        let cursor_byte = self.text.char_to_byte(self.cursor_char_pos());
        let result = gaviero_core::indent::compute_indent(
            &self.text,
            self.tree.as_ref(),
            self.indent_query.as_deref(),
            cursor_byte,
            true, // new_line_below
            self.tab_width,
            &self.indent_unit,
            gaviero_core::indent::IndentHeuristic::Hybrid,
        );

        let pos = self.cursor_char_pos();
        let text = format!("\n{}", result.whitespace);
        let indent_len = result.whitespace.len();

        let transaction = Transaction {
            changes: vec![Change::Insert { pos, text }],
            cursor_before: self.cursor.clone(),
        };
        self.apply(transaction);

        self.cursor.line += 1;
        self.cursor.col = indent_len;
        self.cursor.anchor = None;
    }

    /// Insert a tab using the buffer's indent unit.
    pub fn insert_tab(&mut self) {
        if self.cursor.anchor.is_some() {
            self.delete_selection();
        }

        let unit = self.indent_unit.clone();
        let unit_len = unit.len();
        let pos = self.cursor_char_pos();
        let transaction = Transaction {
            changes: vec![Change::Insert { pos, text: unit }],
            cursor_before: self.cursor.clone(),
        };
        self.apply(transaction);
        self.cursor.col += unit_len;
        self.cursor.anchor = None;
    }

    /// Convert a visual column to a char-index column for a given line.
    /// Accounts for tab expansion.
    pub fn visual_to_char_col(&self, line: usize, visual_col: usize) -> usize {
        let tab_width = self.tab_width as usize;
        let rope_line = self.text.line(line);
        let mut visual = 0;
        let mut char_idx = 0;
        for ch in rope_line.chars() {
            if ch == '\n' || ch == '\r' {
                break;
            }
            if visual >= visual_col {
                return char_idx;
            }
            if ch == '\t' {
                visual = (visual / tab_width + 1) * tab_width;
            } else {
                visual += UnicodeWidthChar::width(ch).unwrap_or(1);
            }
            char_idx += 1;
        }
        char_idx
    }

    /// Convert a char-index column to a visual column (expanding tabs).
    pub fn char_col_to_visual(&self, line: usize, char_col: usize) -> usize {
        let tab_width = self.tab_width as usize;
        let rope_line = self.text.line(line);
        let mut visual = 0;
        for (i, ch) in rope_line.chars().enumerate() {
            if i >= char_col || ch == '\n' || ch == '\r' {
                break;
            }
            if ch == '\t' {
                visual = (visual / tab_width + 1) * tab_width;
            } else {
                visual += UnicodeWidthChar::width(ch).unwrap_or(1);
            }
        }
        visual
    }

    /// Display column of `col` measured from the left edge of `seg`.
    ///
    /// A wrapped row restarts tab stops at its own left edge — that is how
    /// `wrap_line_segments` measures rows and how the renderer draws them — so
    /// this is *not* `char_col_to_visual(col) - char_col_to_visual(start_col)`.
    pub fn segment_char_col_to_visual(&self, seg: &VisualSegment, col: usize) -> usize {
        let tab_width = self.tab_width as usize;
        let line = self.text.line(seg.logical_line);
        let stop = col.min(seg.end_col);
        let mut visual = 0;
        for (i, ch) in line.chars().enumerate().skip(seg.start_col) {
            if i >= stop || ch == '\n' || ch == '\r' {
                break;
            }
            visual += char_display_width(ch, visual, tab_width);
        }
        visual
    }

    /// Char column inside `seg` that sits at display column `visual_col`.
    ///
    /// A column past the row's text clamps to its end, which is what "keep the
    /// horizontal position, or the line end when the row is shorter" means.
    /// Only the final row of a logical line may hold the one-past-the-last-char
    /// position; on an earlier row `end_col` is drawn on the row below, so the
    /// clamp stops one char short to keep the cursor on the row it moved to.
    pub fn segment_visual_to_char_col(
        &self,
        seg: &VisualSegment,
        visual_col: usize,
        is_last_of_line: bool,
    ) -> usize {
        let tab_width = self.tab_width as usize;
        let line = self.text.line(seg.logical_line);
        let mut visual = 0;
        for (i, ch) in line.chars().enumerate().skip(seg.start_col) {
            if i >= seg.end_col || ch == '\n' || ch == '\r' {
                break;
            }
            if visual >= visual_col {
                return i;
            }
            visual += char_display_width(ch, visual, tab_width);
        }
        if is_last_of_line {
            seg.end_col
        } else {
            seg.end_col.saturating_sub(1)
        }
    }

    pub fn wrap_layout(&self, content_width: usize) -> super::wrap::WrapLayout {
        super::wrap::WrapLayout::build(self, content_width)
    }

    // ── Code folding ────────────────────────────────────────────────────────

    /// Run `f` against this buffer's fold regions, computing them if the text
    /// changed since the last call.
    ///
    /// Folding is disabled on diff-view buffers: their rope concatenates the
    /// old and new sides, so the tree is a field of ERROR nodes and every
    /// "region" it yields would be an artifact of the splice.
    fn with_fold_map<R>(&self, f: impl FnOnce(&FoldMap) -> R) -> R {
        if self.diff_view.is_some() {
            return f(&FoldMap::default());
        }
        {
            let mut slot = self.fold_cache.borrow_mut();
            if slot.is_none() {
                *slot = Some(FoldMap::compute(
                    &self.text,
                    self.tree.as_ref(),
                    self.lang_name.as_deref(),
                ));
            }
        }
        let slot = self.fold_cache.borrow();
        f(slot.as_ref().expect("fold map populated above"))
    }

    /// Lines hidden by the currently collapsed regions.
    ///
    /// Empty whenever nothing is collapsed, which is the fast path every
    /// layout, scroll and cursor computation takes.
    pub fn hidden_lines(&self) -> HiddenLines {
        if self.folded.is_empty() {
            return HiddenLines::default();
        }
        self.with_fold_map(|map| map.hidden_lines(&self.folded))
    }

    /// What the gutter should draw in the fold column of `line`.
    pub fn fold_marker(&self, line: usize) -> FoldMarker {
        let has_region = self.with_fold_map(|map| map.region_at(line).is_some());
        if !has_region {
            FoldMarker::None
        } else if self.folded.contains(&line) {
            FoldMarker::Collapsed
        } else {
            FoldMarker::Expanded
        }
    }

    /// Whether any region is collapsed right now.
    pub fn has_collapsed_folds(&self) -> bool {
        !self.folded.is_empty()
    }

    /// Collapse or expand the region at `line`, or the innermost region that
    /// contains it. Returns the header line that changed.
    pub fn toggle_fold(&mut self, line: usize) -> Option<usize> {
        let region = self.with_fold_map(|map| map.enclosing_region(line))?;
        if !self.folded.insert(region.header) {
            self.folded.remove(&region.header);
        }
        self.prune_stale_folds();
        self.pull_cursor_out_of_folds();
        Some(region.header)
    }

    /// Collapse every region (`collapse`) or expand all of them.
    /// Returns the number of regions affected.
    pub fn set_all_folds(&mut self, collapse: bool) -> usize {
        if !collapse {
            let n = self.folded.len();
            self.folded.clear();
            return n;
        }
        let headers: BTreeSet<usize> = self.with_fold_map(|map| map.headers().collect());
        let added = headers.difference(&self.folded).count();
        self.folded = headers;
        self.pull_cursor_out_of_folds();
        added
    }

    /// Drop collapsed headers that no longer start a region, so an edit that
    /// reshapes a block cannot leave a permanently inert arrow behind.
    fn prune_stale_folds(&mut self) {
        let live: BTreeSet<usize> = self.with_fold_map(|map| {
            self.folded
                .iter()
                .copied()
                .filter(|line| map.region_at(*line).is_some())
                .collect()
        });
        self.folded = live;
    }

    /// Move the cursor to the nearest visible line when a collapse hid it.
    fn pull_cursor_out_of_folds(&mut self) {
        let hidden = self.hidden_lines();
        if !hidden.contains(self.cursor.line) {
            return;
        }
        let header = self
            .with_fold_map(|map| map.enclosing_region(self.cursor.line))
            .map(|r| r.header)
            .unwrap_or(0);
        self.cursor.line = header;
        self.cursor.col = self.cursor.col.min(self.line_len(header));
        self.cursor.anchor = None;
        self.reset_goal_col();
    }

    /// Forget the cached regions; the next reader recomputes them.
    fn invalidate_folds(&mut self) {
        *self.fold_cache.borrow_mut() = None;
    }

    /// Keep collapsed headers pointing at their block across an edit.
    ///
    /// Called *before* the rope is mutated, like [`Buffer::notify_tree_edit`],
    /// so `pos` still resolves against the pre-edit text.
    ///
    /// Folds track *content*, not line indices, which is why the column of the
    /// edit matters: text inserted at column 0 pushes that line's own content
    /// down, whereas text inserted mid-line leaves the line where it was. An
    /// agent prepending to a file hits the first case every time.
    fn shift_folds_for_change(&mut self, change: &Change) {
        if self.folded.is_empty() {
            return;
        }
        match change {
            Change::Insert { pos, text } => {
                let added = text.matches('\n').count();
                if added == 0 {
                    return;
                }
                let at = self.text.char_to_line(*pos);
                let first_moved = if *pos == self.text.line_to_char(at) {
                    at
                } else {
                    at + 1
                };
                self.folded = self
                    .folded
                    .iter()
                    .map(|&line| {
                        if line >= first_moved {
                            line + added
                        } else {
                            line
                        }
                    })
                    .collect();
            }
            Change::Delete { pos, deleted, .. } => {
                let removed = deleted.matches('\n').count();
                if removed == 0 {
                    return;
                }
                let at = self.text.char_to_line(*pos);
                let end_line = at + removed;
                // Deleting from column 0 takes line `at` with it and slides
                // `end_line` up into its place; deleting mid-line leaves `at`
                // in place and merges `end_line`'s tail into it.
                let first_gone = if *pos == self.text.line_to_char(at) {
                    at
                } else {
                    at + 1
                };
                self.folded = self
                    .folded
                    .iter()
                    .filter_map(|&line| {
                        if line < first_gone {
                            Some(line)
                        } else if line < end_line || (line == end_line && first_gone > at) {
                            None // this header's content was deleted
                        } else {
                            Some(line - removed)
                        }
                    })
                    .collect();
            }
        }
    }

    /// Byte range covering logical source needed to highlight the visible viewport.
    ///
    /// `scroll.top_line` is a visual row index when [`word_wrap`](Self::word_wrap) is on,
    /// otherwise a logical line index.
    pub fn highlight_viewport_byte_range(
        &self,
        viewport_height: usize,
        content_width: usize,
    ) -> Option<(usize, usize)> {
        let top = self.scroll.top_line;
        let bottom = top + viewport_height;

        if self.word_wrap && content_width > 0 {
            let layout = self.wrap_layout(content_width);
            if top >= layout.len() {
                return None;
            }
            let end_visual = bottom.min(layout.len());
            let first = &layout.segments[top];
            let last = layout
                .segments
                .get(end_visual.saturating_sub(1))
                .unwrap_or(first);
            let start_byte = self.text.line_to_byte(first.logical_line);
            let end_byte = if last.logical_line + 1 >= self.line_count() {
                self.text.len_bytes()
            } else {
                self.text.line_to_byte(last.logical_line + 1)
            };
            return Some((start_byte, end_byte));
        }

        // Folds make the row space shorter than the line space, so the first
        // and last drawn rows have to be resolved back to file lines. The
        // resulting byte range spans any hidden lines in between, which costs
        // nothing: highlighting text that is not drawn is harmless.
        let hidden = self.hidden_lines();
        let visible_count = self.line_count() - hidden.total();
        if top >= visible_count {
            return None;
        }
        let first_line = hidden.line_at_row(top);
        let last_line = hidden.line_at_row(bottom.min(visible_count).saturating_sub(1));
        let start_byte = self.text.line_to_byte(first_line);
        let end_byte = if last_line + 1 >= self.line_count() {
            self.text.len_bytes()
        } else {
            self.text.line_to_byte(last_line + 1)
        };
        Some((start_byte, end_byte))
    }

    /// Lines used for vertical scroll (visual rows when wrap is on, else logical).
    pub fn scroll_line_count(&self, content_width: usize) -> usize {
        if self.word_wrap && content_width > 0 {
            self.wrap_layout(content_width).len()
        } else {
            self.line_count() - self.hidden_lines().total()
        }
    }

    pub fn toggle_word_wrap(&mut self) -> bool {
        self.word_wrap = !self.word_wrap;
        self.scroll.left_col = 0;
        self.word_wrap
    }

    /// Display column vertical movement aims for: the sticky goal while the
    /// cursor still sits where the goal was recorded, else `current`.
    fn goal_visual_col(&self, current: usize) -> usize {
        match self.goal_col {
            Some(goal) if goal.line == self.cursor.line && goal.col == self.cursor.col => {
                goal.visual
            }
            _ => current,
        }
    }

    /// Pin `visual` as the goal for the cursor's (new) position.
    fn remember_goal_col(&mut self, visual: usize) {
        self.goal_col = Some(GoalCol {
            line: self.cursor.line,
            col: self.cursor.col,
            visual,
        });
    }

    /// The cursor's display column within its own visual row, given a layout.
    fn cursor_visual_col(&self, layout: &super::wrap::WrapLayout, vline: usize) -> usize {
        match layout.segment_at(vline) {
            Some(seg) => self.segment_char_col_to_visual(seg, self.cursor.col),
            None => 0,
        }
    }

    /// Move one row up (`delta < 0`) or down, keeping the goal column.
    fn move_cursor_vertical(&mut self, delta: i32, content_width: usize, select: bool) {
        if self.word_wrap && content_width > 0 {
            self.move_cursor_vertical_wrapped(delta, content_width);
        } else {
            self.move_cursor_vertical_plain(delta);
        }
        if !select {
            self.cursor.anchor = None;
        }
    }

    /// Vertical movement across *visual* rows: a wrapped row of the same logical
    /// line counts as a row of its own, so the cursor keeps its on-screen column
    /// whether the row above belongs to the same file line or the previous one.
    fn move_cursor_vertical_wrapped(&mut self, delta: i32, content_width: usize) {
        let layout = self.wrap_layout(content_width);
        if layout.segments.is_empty() {
            return;
        }
        let vline = layout.cursor_segment(self.cursor.line, self.cursor.col);
        let goal = self.goal_visual_col(self.cursor_visual_col(&layout, vline));
        let target_vline = if delta < 0 {
            vline.saturating_sub(1)
        } else {
            (vline + 1).min(layout.len().saturating_sub(1))
        };
        if target_vline != vline {
            let seg = &layout.segments[target_vline];
            let col =
                self.segment_visual_to_char_col(seg, goal, layout.is_last_of_line(target_vline));
            self.cursor.line = seg.logical_line;
            self.cursor.col = col;
        }
        // Keep the goal even when the move was clamped at the first/last row so
        // a later move away from it still restores the horizontal position.
        self.remember_goal_col(goal);
    }

    /// Vertical movement across logical lines (word wrap off).
    ///
    /// One step moves one *drawn* row, so a collapsed block is stepped over in
    /// a single press instead of walking invisibly through its body.
    fn move_cursor_vertical_plain(&mut self, delta: i32) {
        let goal = self.goal_visual_col(self.char_col_to_visual(self.cursor.line, self.cursor.col));
        let hidden = self.hidden_lines();
        let row = hidden.visual_row_of(self.cursor.line);
        let max_row = (self.text.len_lines() - hidden.total()).saturating_sub(1);
        let target = if delta < 0 {
            hidden.line_at_row(row.saturating_sub(1))
        } else {
            hidden.line_at_row((row + 1).min(max_row))
        };
        if target != self.cursor.line {
            let col = self
                .visual_to_char_col(target, goal)
                .min(self.line_len(target));
            self.cursor.line = target;
            self.cursor.col = col;
        }
        self.remember_goal_col(goal);
    }

    /// Get the leading whitespace of the current line.
    fn current_line_indent(&self) -> String {
        let line = self.text.line(self.cursor.line);
        let mut indent = String::new();
        for ch in line.chars() {
            if ch == ' ' || ch == '\t' {
                indent.push(ch);
            } else {
                break;
            }
        }
        indent
    }

    /// Delete the character before the cursor (Backspace).
    /// If there is a selection, deletes the selection instead.
    pub fn backspace(&mut self) -> bool {
        // Delete selection if any
        if self.cursor.anchor.is_some() {
            let deleted = self.delete_selection();
            return !deleted.is_empty();
        }

        if self.cursor.line == 0 && self.cursor.col == 0 {
            return false;
        }

        let pos = self.cursor_char_pos();
        if pos == 0 {
            return false;
        }

        let prev_char = self.text.char(pos - 1);

        // For CRLF: delete both \r and \n together
        let (del_pos, del_len, del_text) =
            if prev_char == '\n' && pos >= 2 && self.text.char(pos - 2) == '\r' {
                (pos - 2, 2, "\r\n".to_string())
            } else {
                (pos - 1, 1, prev_char.to_string())
            };

        let transaction = Transaction {
            changes: vec![Change::Delete {
                pos: del_pos,
                len: del_len,
                deleted: del_text,
            }],
            cursor_before: self.cursor.clone(),
        };
        self.apply(transaction);

        // Move cursor back
        if prev_char == '\n' {
            self.cursor.line -= 1;
            self.cursor.col = self.line_len(self.cursor.line);
        } else {
            self.cursor.col -= 1;
        }
        self.cursor.anchor = None;
        true
    }

    /// Delete the character at the cursor (Delete key).
    /// If there is a selection, deletes the selection instead.
    pub fn delete(&mut self) -> bool {
        // Delete selection if any
        if self.cursor.anchor.is_some() {
            let deleted = self.delete_selection();
            return !deleted.is_empty();
        }

        let pos = self.cursor_char_pos();
        if pos >= self.text.len_chars() {
            return false;
        }

        let ch = self.text.char(pos);

        // Don't delete line endings — prevents unexpected line joining with Delete key
        if ch == '\n' || ch == '\r' {
            return false;
        }

        let transaction = Transaction {
            changes: vec![Change::Delete {
                pos,
                len: 1,
                deleted: ch.to_string(),
            }],
            cursor_before: self.cursor.clone(),
        };
        self.apply(transaction);
        self.cursor.anchor = None;
        true
    }

    /// Move cursor in a direction.
    pub fn move_cursor_up(&mut self, content_width: usize) {
        self.move_cursor_vertical(-1, content_width, false);
    }

    pub fn move_cursor_down(&mut self, content_width: usize) {
        self.move_cursor_vertical(1, content_width, false);
    }

    pub fn move_cursor_left(&mut self) {
        if self.cursor.col > 0 {
            self.cursor.col -= 1;
        } else if self.cursor.line > 0 {
            self.cursor.line -= 1;
            self.cursor.col = self.line_len(self.cursor.line);
        }
        self.cursor.anchor = None;
    }

    pub fn move_cursor_right(&mut self) {
        let line_len = self.line_len(self.cursor.line);
        if self.cursor.col < line_len {
            self.cursor.col += 1;
        } else if self.cursor.line < self.text.len_lines().saturating_sub(1) {
            self.cursor.line += 1;
            self.cursor.col = 0;
        }
        self.cursor.anchor = None;
    }

    pub fn move_cursor_home(&mut self) {
        self.cursor.col = 0;
        self.cursor.anchor = None;
        self.reset_goal_col();
    }

    pub fn move_cursor_end(&mut self) {
        self.cursor.col = self.line_len(self.cursor.line);
        self.cursor.anchor = None;
        self.reset_goal_col();
    }

    /// Forget the sticky column so the next vertical move re-aims at the cursor.
    ///
    /// Only needed where an explicit horizontal action can leave the cursor
    /// exactly where the goal was recorded (Home on an already-column-0 line, a
    /// click on the cursor cell); every other motion invalidates it by moving.
    pub fn reset_goal_col(&mut self) {
        self.goal_col = None;
    }

    /// Select (shift+arrow) variants — set anchor then move.
    pub fn select_up(&mut self, content_width: usize) {
        self.ensure_anchor();
        self.move_cursor_vertical(-1, content_width, true);
    }

    pub fn select_down(&mut self, content_width: usize) {
        self.ensure_anchor();
        self.move_cursor_vertical(1, content_width, true);
    }

    pub fn select_left(&mut self) {
        self.ensure_anchor();
        if self.cursor.col > 0 {
            self.cursor.col -= 1;
        } else if self.cursor.line > 0 {
            self.cursor.line -= 1;
            self.cursor.col = self.line_len(self.cursor.line);
        }
    }

    pub fn select_right(&mut self) {
        self.ensure_anchor();
        let line_len = self.line_len(self.cursor.line);
        if self.cursor.col < line_len {
            self.cursor.col += 1;
        } else if self.cursor.line < self.text.len_lines().saturating_sub(1) {
            self.cursor.line += 1;
            self.cursor.col = 0;
        }
    }

    // ── Word movement ─────────────────────────────────────────

    /// Move cursor left by one word (skip whitespace, then word chars).
    pub fn move_word_left(&mut self) {
        let pos = self.cursor_char_pos();
        if pos == 0 {
            return;
        }
        let mut start = pos;
        // Skip whitespace/non-word chars
        while start > 0 && !is_word_char(self.text.char(start - 1)) {
            start -= 1;
        }
        // Skip word chars
        while start > 0 && is_word_char(self.text.char(start - 1)) {
            start -= 1;
        }
        self.cursor.line = self.text.char_to_line(start);
        let line_start = self.text.line_to_char(self.cursor.line);
        self.cursor.col = start - line_start;
        self.cursor.anchor = None;
    }

    /// Move cursor right by one word (skip word chars, then non-word chars).
    pub fn move_word_right(&mut self) {
        let pos = self.cursor_char_pos();
        let total = self.text.len_chars();
        let mut end = pos;
        // Skip word chars
        while end < total && is_word_char(self.text.char(end)) {
            end += 1;
        }
        // Skip non-word chars
        while end < total && !is_word_char(self.text.char(end)) {
            end += 1;
        }
        self.cursor.line = self.text.char_to_line(end);
        let line_start = self.text.line_to_char(self.cursor.line);
        self.cursor.col = end - line_start;
        self.cursor.anchor = None;
    }

    /// Select (extend selection) left by one word.
    pub fn select_word_left(&mut self) {
        self.ensure_anchor();
        let pos = self.cursor_char_pos();
        if pos == 0 {
            return;
        }
        let mut start = pos;
        while start > 0 && !is_word_char(self.text.char(start - 1)) {
            start -= 1;
        }
        while start > 0 && is_word_char(self.text.char(start - 1)) {
            start -= 1;
        }
        self.cursor.line = self.text.char_to_line(start);
        let line_start = self.text.line_to_char(self.cursor.line);
        self.cursor.col = start - line_start;
    }

    /// Select (extend selection) right by one word.
    pub fn select_word_right(&mut self) {
        self.ensure_anchor();
        let pos = self.cursor_char_pos();
        let total = self.text.len_chars();
        let mut end = pos;
        while end < total && is_word_char(self.text.char(end)) {
            end += 1;
        }
        while end < total && !is_word_char(self.text.char(end)) {
            end += 1;
        }
        self.cursor.line = self.text.char_to_line(end);
        let line_start = self.text.line_to_char(self.cursor.line);
        self.cursor.col = end - line_start;
    }

    /// Page up/down — move cursor and viewport by viewport_height lines.
    pub fn page_up(&mut self, viewport_height: usize, content_width: usize) {
        if self.word_wrap && content_width > 0 {
            let layout = self.wrap_layout(content_width);
            let vline = layout.cursor_segment(self.cursor.line, self.cursor.col);
            let goal = self.goal_visual_col(self.cursor_visual_col(&layout, vline));
            let target = vline.saturating_sub(viewport_height);
            if let Some(seg) = layout.segment_at(target) {
                let col =
                    self.segment_visual_to_char_col(seg, goal, layout.is_last_of_line(target));
                self.cursor.line = seg.logical_line;
                self.cursor.col = col;
            }
            self.cursor.anchor = None;
            self.remember_goal_col(goal);
            self.scroll.top_line = self.scroll.top_line.saturating_sub(viewport_height);
            return;
        }
        let goal = self.goal_visual_col(self.char_col_to_visual(self.cursor.line, self.cursor.col));
        let hidden = self.hidden_lines();
        let row = hidden.visual_row_of(self.cursor.line);
        self.cursor.line = hidden.line_at_row(row.saturating_sub(viewport_height));
        self.cursor.col = self
            .visual_to_char_col(self.cursor.line, goal)
            .min(self.line_len(self.cursor.line));
        self.cursor.anchor = None;
        self.remember_goal_col(goal);
        self.scroll.top_line = self.scroll.top_line.saturating_sub(viewport_height);
    }

    pub fn page_down(&mut self, viewport_height: usize, content_width: usize) {
        if self.word_wrap && content_width > 0 {
            let layout = self.wrap_layout(content_width);
            let vline = layout.cursor_segment(self.cursor.line, self.cursor.col);
            let goal = self.goal_visual_col(self.cursor_visual_col(&layout, vline));
            let max_v = layout.len().saturating_sub(1);
            let target = (vline + viewport_height).min(max_v);
            if let Some(seg) = layout.segment_at(target) {
                let col =
                    self.segment_visual_to_char_col(seg, goal, layout.is_last_of_line(target));
                self.cursor.line = seg.logical_line;
                self.cursor.col = col;
            }
            self.cursor.anchor = None;
            self.remember_goal_col(goal);
            let max_scroll = layout.len().saturating_sub(viewport_height);
            self.scroll.top_line = (self.scroll.top_line + viewport_height).min(max_scroll);
            return;
        }
        let goal = self.goal_visual_col(self.char_col_to_visual(self.cursor.line, self.cursor.col));
        let hidden = self.hidden_lines();
        let max_row = (self.text.len_lines() - hidden.total()).saturating_sub(1);
        let row = hidden.visual_row_of(self.cursor.line);
        self.cursor.line = hidden.line_at_row((row + viewport_height).min(max_row));
        self.cursor.col = self
            .visual_to_char_col(self.cursor.line, goal)
            .min(self.line_len(self.cursor.line));
        self.cursor.anchor = None;
        self.remember_goal_col(goal);
        self.scroll.top_line = (self.scroll.top_line + viewport_height).min(max_row);
    }

    /// Ensure the cursor is visible in the viewport.
    pub fn ensure_cursor_visible(&mut self, viewport_height: usize, content_width: usize) {
        let margin = VERTICAL_SCROLL_MARGIN.min(viewport_height / 2);

        if self.word_wrap && content_width > 0 {
            self.scroll.left_col = 0;
            let layout = self.wrap_layout(content_width);
            let vline = layout.cursor_segment(self.cursor.line, self.cursor.col);
            if vline < self.scroll.top_line + margin {
                self.scroll.top_line = vline.saturating_sub(margin);
            }
            if vline + margin >= self.scroll.top_line + viewport_height {
                self.scroll.top_line = (vline + margin + 1).saturating_sub(viewport_height);
            }
            let max_scroll = layout.len().saturating_sub(viewport_height);
            self.scroll.top_line = self.scroll.top_line.min(max_scroll);
            return;
        }

        // `top_line` counts drawn rows, which folds make shorter than the file.
        let cursor_row = self.hidden_lines().visual_row_of(self.cursor.line);
        if cursor_row < self.scroll.top_line + margin {
            self.scroll.top_line = cursor_row.saturating_sub(margin);
        }
        if cursor_row + margin >= self.scroll.top_line + viewport_height {
            self.scroll.top_line = (cursor_row + margin + 1).saturating_sub(viewport_height);
        }

        const HORIZONTAL_SCROLL_MARGIN: usize = 8;
        let h_margin = HORIZONTAL_SCROLL_MARGIN;
        let visual_col = self.char_col_to_visual(self.cursor.line, self.cursor.col);
        if visual_col < self.scroll.left_col {
            self.scroll.left_col = visual_col;
        }
        if visual_col >= self.scroll.left_col + content_width.saturating_sub(h_margin) {
            self.scroll.left_col =
                visual_col.saturating_sub(content_width.saturating_sub(h_margin + 1));
        }
    }

    /// Clamp the scroll offset to the rows that still exist.
    ///
    /// Collapsing a block shortens the row space under a viewport that may
    /// already be scrolled past the new end. Unlike `ensure_cursor_visible`
    /// this keeps the view where it is, which is what a click on a fold arrow
    /// far from the cursor should do.
    pub fn clamp_scroll_top(&mut self, viewport_height: usize, content_width: usize) {
        let total = self.scroll_line_count(content_width);
        let max_scroll = total.saturating_sub(viewport_height.max(1));
        self.scroll.top_line = self.scroll.top_line.min(max_scroll);
    }

    /// Mark a restored wrapped scroll offset for a one-shot clamp. A restored
    /// `scroll.top_line` counts *visual* rows, so it can only be bounded once
    /// the first render supplies the content width.
    pub fn request_scroll_clamp(&mut self) {
        self.restored_scroll_pending = true;
    }

    /// Consume the one-shot clamp request. `true` means the caller should call
    /// [`clamp_scroll_top`](Self::clamp_scroll_top) with the current viewport.
    pub fn take_scroll_clamp_request(&mut self) -> bool {
        std::mem::take(&mut self.restored_scroll_pending)
    }

    /// Ask the next render to draw file line `line` at the top of the source
    /// pane. Used when the pane's width is about to change (Alt+P), so the
    /// wrapped row of that line is not known yet.
    pub fn request_top_line(&mut self, line: usize, bring_cursor: bool) {
        self.top_line_request = Some(TopLineRequest { line, bring_cursor });
    }

    /// Consume the request set by [`request_top_line`](Self::request_top_line).
    pub fn take_top_line_request(&mut self) -> Option<TopLineRequest> {
        self.top_line_request.take()
    }

    /// Scroll so file line `line` is the top row, or as close as the end of
    /// the file allows. A line hidden in a collapsed fold resolves to the fold
    /// header's row.
    pub fn scroll_line_to_top(&mut self, line: usize, viewport_height: usize, content_width: usize) {
        let layout = self.wrap_layout(content_width);
        let line = line.min(self.line_count().saturating_sub(1));
        let row = layout.cursor_segment(line, 0);
        let max_scroll = layout.len().saturating_sub(viewport_height.max(1));
        self.scroll.top_line = row.min(max_scroll);
    }

    /// Move a cursor that is off screen into the view, without scrolling.
    ///
    /// It lands just inside the scroll margin on the side it was on, so the
    /// next keystroke's [`ensure_cursor_visible`](Self::ensure_cursor_visible)
    /// keeps the view instead of jumping back to where the cursor was.
    pub fn bring_cursor_into_view(&mut self, viewport_height: usize, content_width: usize) {
        let layout = self.wrap_layout(content_width);
        let rows = layout.len();
        if rows == 0 || viewport_height == 0 {
            return;
        }
        let top = self.scroll.top_line.min(rows - 1);
        let bottom = (top + viewport_height).min(rows) - 1;
        let row = layout.cursor_segment(self.cursor.line, self.cursor.col);
        if (top..=bottom).contains(&row) {
            return;
        }
        let margin = VERTICAL_SCROLL_MARGIN.min(viewport_height / 2);
        let target = if row < top {
            if top == 0 { 0 } else { top + margin }
        } else if bottom == rows - 1 {
            bottom
        } else {
            bottom.saturating_sub(margin)
        };
        let Some(seg) = layout.segment_at(target.clamp(top, bottom)) else {
            return;
        };
        self.cursor.line = seg.logical_line;
        self.cursor.col = seg.start_col;
        self.cursor.anchor = None;
        self.reset_goal_col();
    }

    /// Clamp cursor and scroll positions to be within the current content bounds.
    /// Must be called after any operation that may shrink the buffer (reload, external edit).
    fn clamp_cursor(&mut self) {
        let max_line = self.text.len_lines().saturating_sub(1);
        self.cursor.line = self.cursor.line.min(max_line);
        self.cursor.col = self.cursor.col.min(self.line_len(self.cursor.line));
        self.cursor.anchor = None;
        self.scroll.top_line = self.scroll.top_line.min(max_line);
    }

    /// Reload content from disk (for auto-reload).
    pub fn reload(&mut self) -> Result<()> {
        if self.document.is_some() {
            return Ok(());
        }
        let path = self
            .path
            .as_ref()
            .context("cannot reload buffer without path")?;
        let content = std::fs::read_to_string(path)?;
        self.modified = false;
        self.note_disk_sync(&content);
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.replace_text(&content);
        Ok(())
    }

    /// Put a wholly different `content` into the buffer.
    fn replace_text(&mut self, content: &str) {
        self.text = Rope::from_str(content);
        // Full reparse from scratch (not incremental) since the content was replaced entirely
        if let Some(parser) = &mut self.parser {
            self.tree = parser.parse(content, None);
        }
        // Line numbers mean nothing across a wholesale replacement, so the
        // collapsed set is dropped rather than shifted.
        self.folded.clear();
        self.invalidate_folds();
        // Clamp cursor/scroll to new content bounds (file may have shrunk)
        self.clamp_cursor();
    }

    /// Save buffer to its file path.
    pub fn save(&mut self) -> Result<()> {
        if self.read_only {
            anyhow::bail!("cannot save read-only buffer");
        }
        let path = self
            .path
            .as_ref()
            .context("cannot save buffer without path")?;
        let content = self.text.to_string();
        atomic_write_to_path(path, content.as_bytes())
            .with_context(|| format!("writing {}", path.display()))?;
        let on_disk = std::fs::read_to_string(path)
            .with_context(|| format!("verifying save of {}", path.display()))?;
        if on_disk != content {
            anyhow::bail!(
                "save verification failed for {}: bytes on disk do not match buffer",
                path.display()
            );
        }
        self.modified = false;
        self.note_disk_sync(on_disk);
        Ok(())
    }

    /// Format the buffer content at the current format level.
    ///
    /// F5 applies the current level. F6 cycles to the next level.
    /// - **Soft**: Only fix wrong indent depth. Preserves formatting choices.
    /// - **Standard**: Fix indent + use built-in formatters (JSON/TOML pretty-print).
    /// - **Strict**: Full reformat via external tools (rustfmt, clang-format, etc.).
    pub fn format(&mut self) -> String {
        let level = self.format_level;
        let lang = self.lang_name.clone().unwrap_or_default();
        let lang = lang.as_str();
        let content = self.text.to_string();

        let result = match level {
            FormatLevel::Compact => self.format_compact(lang, &content),
            FormatLevel::Normal => self.format_normal(lang, &content),
            FormatLevel::Expanded => self.format_expanded(lang, &content),
        };

        format!("{} [{}]", result, level.label())
    }

    /// Cycle to the next format level. Returns a label for the status bar.
    pub fn cycle_format_level(&mut self) -> String {
        self.format_level = self.format_level.next();
        format!("Format level: {}", self.format_level.label())
    }

    /// Compact (0): Maximum density. Blocks stay multi-line but short lists
    /// are collapsed to single lines. JSON: inline everything possible.
    fn format_compact(&mut self, lang: &str, content: &str) -> String {
        match lang {
            "json" => {
                if let Some(formatted) =
                    format_json_smart(content, &self.indent_unit, JsonCompactness::Compact)
                {
                    return self.apply_formatted(content, &formatted, "compact");
                }
            }
            "toml" => {
                if let Some(formatted) = format_toml(content) {
                    return self.apply_formatted(content, &formatted, "compact");
                }
            }
            _ => {}
        }
        let expanded = expand_single_line_constructs(content, ExpandMode::BracesOnly);
        let split = self.split_fields_in_blocks(&expanded);
        let split = if lang == "gaviero" {
            insert_declaration_separators(&split)
        } else {
            split
        };
        let collapsed = collapse_multiline_constructs(&split);
        self.reindent_and_apply(content, &collapsed, "compact")
    }

    /// Normal (1): One field per line, short lists inline, everything else expanded.
    fn format_normal(&mut self, lang: &str, content: &str) -> String {
        if lang == "json"
            && let Some(formatted) =
                format_json_smart(content, &self.indent_unit, JsonCompactness::Normal)
        {
            return self.apply_formatted(content, &formatted, "normal");
        }
        let expanded = expand_single_line_constructs(content, ExpandMode::All);
        let split = self.split_fields_in_blocks(&expanded);
        let split = if lang == "gaviero" {
            insert_declaration_separators(&split)
        } else {
            split
        };
        let collapsed = collapse_multiline_constructs(&split);
        self.reindent_and_apply(content, &collapsed, "normal")
    }

    /// Expanded (2): One element per line, everything expanded — no collapsing.
    fn format_expanded(&mut self, lang: &str, content: &str) -> String {
        // Try external tools first
        let external_result = match lang {
            "rust" => {
                self.try_external_format("rustfmt", &["--edition".into(), "2024".into()], content)
            }
            "python" => self.try_external_format("black", &["-q".into(), "-".into()], content),
            "c" | "cpp" => self.try_external_format("clang-format", &[], content),
            "java" => self.try_external_format("clang-format", &["--style=Google".into()], content),
            _ => None,
        };
        if let Some(result) = external_result {
            return result;
        }
        // JSON/TOML: standard pretty-print (one element per line)
        match lang {
            "json" => {
                if let Some(formatted) =
                    format_json_smart(content, &self.indent_unit, JsonCompactness::Expanded)
                {
                    return self.apply_formatted(content, &formatted, "expanded");
                }
            }
            "toml" => {
                if let Some(formatted) = format_toml(content) {
                    return self.apply_formatted(content, &formatted, "expanded");
                }
            }
            _ => {}
        }
        let expanded = expand_single_line_constructs(content, ExpandMode::All);
        let split = self.split_fields_in_blocks(&expanded);
        let split = if lang == "gaviero" {
            insert_declaration_separators(&split)
        } else {
            split
        };
        self.reindent_and_apply(content, &split, "expanded")
    }

    /// Parse content with tree-sitter and insert newlines between sibling
    /// fields within block nodes that share a line.
    fn split_fields_in_blocks(&mut self, content: &str) -> String {
        if let Some(parser) = &mut self.parser
            && let Some(tree) = parser.parse(content, None)
        {
            return split_block_fields(content, &tree);
        }
        content.to_string()
    }

    /// Parse the text with tree-sitter and reindent, falling back to bracket counting.
    fn reindent_and_apply(&mut self, original: &str, text: &str, method: &str) -> String {
        if let Some(parser) = &mut self.parser
            && let Some(new_tree) = parser.parse(text, None)
            && let Some(query) = &self.indent_query
        {
            let reindented = treesitter_reindent(text, &new_tree, query, &self.indent_unit);
            return self.apply_formatted(original, &reindented, method);
        }
        let reindented = gaviero_core::indent::bracket::reindent_document(text, &self.indent_unit);
        self.apply_formatted(original, &reindented, method)
    }

    /// Try formatting with an external tool. Returns None if tool not found.
    fn try_external_format(&mut self, cmd: &str, args: &[String], content: &str) -> Option<String> {
        // Check if tool exists
        if std::process::Command::new(cmd)
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_err()
        {
            return None; // Not found — let caller try fallback
        }

        let mut child = match std::process::Command::new(cmd)
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
        {
            Ok(c) => c,
            Err(_) => return None,
        };

        if let Some(mut stdin) = child.stdin.take() {
            use std::io::Write;
            let _ = stdin.write_all(content.as_bytes());
        }

        let output = match child.wait_with_output() {
            Ok(o) => o,
            Err(e) => return Some(format!("{} failed: {}", cmd, e)),
        };

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let first_line = stderr.lines().next().unwrap_or("unknown error");
            return Some(format!("{} error: {}", cmd, first_line));
        }

        let formatted = match String::from_utf8(output.stdout) {
            Ok(s) => s,
            Err(_) => return Some(format!("{} produced invalid UTF-8", cmd)),
        };

        Some(self.apply_formatted(content, &formatted, cmd))
    }

    /// Apply formatted content to the buffer. Returns a status message.
    fn apply_formatted(&mut self, original: &str, formatted: &str, method: &str) -> String {
        if formatted == original {
            return "Already formatted".to_string();
        }

        let old_len = self.text.len_chars();
        let transaction = Transaction {
            changes: vec![
                Change::Delete {
                    pos: 0,
                    len: old_len,
                    deleted: original.to_string(),
                },
                Change::Insert {
                    pos: 0,
                    text: formatted.to_string(),
                },
            ],
            cursor_before: self.cursor.clone(),
        };

        // Use apply_full_replace for complete content replacement
        self.apply_full_replace(transaction);

        format!("Formatted ({})", method)
    }

    /// Reindent only the selected lines (expanded to whole lines).
    ///
    /// If the selection partially covers a line, the entire line is included.
    /// Only lines with wrong bracket-depth indentation are changed.
    pub fn format_selection(&mut self) -> String {
        let Some((sel_start, sel_end)) = self.selection_range() else {
            return "No selection".to_string();
        };

        if sel_start == sel_end {
            return "Empty selection".to_string();
        }

        // Expand to whole lines
        let start_line = self.text.char_to_line(sel_start);
        let end_line = self
            .text
            .char_to_line(sel_end.saturating_sub(1).max(sel_start));

        let content = self.text.to_string();
        let reindented = gaviero_core::indent::bracket::reindent_line_range(
            &content,
            start_line,
            end_line,
            &self.indent_unit,
        );

        if reindented == content {
            return "Already formatted".to_string();
        }

        self.cursor.anchor = None;
        self.apply_formatted(
            &content,
            &reindented,
            &format!("re-indent lines {}-{}", start_line + 1, end_line + 1),
        )
    }

    // --- Internal helpers ---

    /// Get the char-index position of the cursor in the rope.
    fn cursor_char_pos(&self) -> usize {
        let line_start = self.text.line_to_char(self.cursor.line);
        let line_chars = self.text.line(self.cursor.line).len_chars();
        line_start + self.cursor.col.min(line_chars)
    }

    /// Length of a line in characters (excluding trailing line endings).
    pub fn line_len(&self, line: usize) -> usize {
        if line >= self.text.len_lines() {
            return 0;
        }
        let line_text = self.text.line(line);
        let mut len = line_text.len_chars();
        // Exclude trailing \n and \r\n
        if len > 0 && line_text.char(len - 1) == '\n' {
            len -= 1;
        }
        if len > 0 && line_text.char(len - 1) == '\r' {
            len -= 1;
        }
        len
    }

    /// The line's text without its trailing newline.
    pub fn line_text(&self, line: usize) -> String {
        if line >= self.text.len_lines() {
            return String::new();
        }
        let mut text: String = self.text.line(line).into();
        if text.ends_with('\n') {
            text.pop();
        }
        if text.ends_with('\r') {
            text.pop();
        }
        text
    }

    /// The identifier under the cursor. Uses the buffer's tree-sitter node
    /// when it is an identifier-kind node, otherwise a word scan of the
    /// cursor line.
    ///
    /// Never panics: an empty buffer, a cursor past the line, and a missing
    /// tree all fall back to the word scan.
    pub fn identifier_at_cursor(&self) -> Option<String> {
        let line = self.cursor.line;
        if line >= self.text.len_lines() {
            return None;
        }
        let col = self.cursor.col.min(self.line_len(line));
        let char_pos = self.text.line_to_char(line) + col;
        if char_pos > self.text.len_chars() {
            return None;
        }
        let byte = self.text.char_to_byte(char_pos);
        // Retry one byte left: the cursor is often just past the identifier.
        let node = self.identifier_node_at(byte).or_else(|| {
            byte.checked_sub(1).and_then(|b| self.identifier_node_at(b))
        });
        if let Some(node) = node {
            return Some(
                self.text
                    .byte_slice(node.start_byte()..node.end_byte())
                    .to_string(),
            );
        }
        let text = self.line_text(line);
        let (start, end) = gaviero_core::repo_map::word_span_at(&text, col)?;
        Some(text.chars().skip(start).take(end - start).collect())
    }

    fn identifier_node_at(&self, byte: usize) -> Option<gaviero_core::Node<'_>> {
        let tree = self.tree.as_ref()?;
        let node = tree.root_node().descendant_for_byte_range(byte, byte)?;
        if node.kind().contains("identifier") {
            Some(node)
        } else {
            None
        }
    }

    /// Set anchor at current cursor position if not already set.
    fn ensure_anchor(&mut self) {
        if self.cursor.anchor.is_none() {
            self.cursor.anchor = Some((self.cursor.line, self.cursor.col));
        }
    }

    /// Select all text in the buffer.
    /// Select the word (identifier) at the cursor position.
    /// A word is a contiguous sequence of alphanumeric chars or underscores.
    /// Returns the selected word text, or empty string if cursor is not on a word.
    pub fn select_word_at_cursor(&mut self) -> String {
        let line = self.text.line(self.cursor.line);
        let line_str: String = line.into();
        let col = self.cursor.col;

        if col >= line_str.len() || line_str.is_empty() {
            return String::new();
        }

        let chars: Vec<char> = line_str.chars().collect();
        if !is_word_char(chars[col]) {
            return String::new();
        }

        // Find word start
        let mut start = col;
        while start > 0 && is_word_char(chars[start - 1]) {
            start -= 1;
        }

        // Find word end
        let mut end = col;
        while end < chars.len() && is_word_char(chars[end]) {
            end += 1;
        }

        self.cursor.anchor = Some((self.cursor.line, start));
        self.cursor.col = end;

        chars[start..end].iter().collect()
    }

    pub fn select_all(&mut self) {
        self.cursor.anchor = Some((0, 0));
        let last_line = self.text.len_lines().saturating_sub(1);
        self.cursor.line = last_line;
        self.cursor.col = self.line_len(last_line);
    }

    /// Get the selection range as (start_char_pos, end_char_pos), ordered.
    /// Returns None if no selection.
    pub fn selection_range(&self) -> Option<(usize, usize)> {
        let (anchor_line, anchor_col) = self.cursor.anchor?;
        let a_pos = {
            let line_start = self.text.line_to_char(anchor_line);
            let line_chars = self.text.line(anchor_line).len_chars();
            line_start + anchor_col.min(line_chars)
        };
        let b_pos = self.cursor_char_pos();
        if a_pos <= b_pos {
            Some((a_pos, b_pos))
        } else {
            Some((b_pos, a_pos))
        }
    }

    /// Get the selected text. Returns empty string if no selection.
    pub fn selected_text(&self) -> String {
        match self.selection_range() {
            Some((start, end)) if start < end => self.text.slice(start..end).to_string(),
            _ => String::new(),
        }
    }

    /// Delete the selected text. Returns the deleted text (for cut).
    /// Moves cursor to start of selection. Returns empty string if no selection.
    pub fn delete_selection(&mut self) -> String {
        let Some((start, end)) = self.selection_range() else {
            return String::new();
        };
        if start == end {
            self.cursor.anchor = None;
            return String::new();
        }

        let deleted = self.text.slice(start..end).to_string();

        let transaction = Transaction {
            changes: vec![Change::Delete {
                pos: start,
                len: end - start,
                deleted: deleted.clone(),
            }],
            cursor_before: self.cursor.clone(),
        };
        self.apply(transaction);

        // Position cursor at selection start
        self.cursor.line = self.text.char_to_line(start);
        let line_start = self.text.line_to_char(self.cursor.line);
        self.cursor.col = start - line_start;
        self.cursor.anchor = None;

        deleted
    }

    /// Insert text at the cursor position, replacing any selection.
    /// Used for paste operations.
    pub fn insert_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }

        // Normalize line endings (\r → \n, not stripped — see helper doc).
        let text = &crate::editor::normalize_paste_newlines(text);
        if text.is_empty() {
            return;
        }

        // Delete selection first if any
        self.delete_selection();

        let pos = self.cursor_char_pos();
        let transaction = Transaction {
            changes: vec![Change::Insert {
                pos,
                text: text.to_string(),
            }],
            cursor_before: self.cursor.clone(),
        };
        self.apply(transaction);

        // Advance cursor past inserted text
        let char_count = text.chars().count();
        let new_pos = pos + char_count;
        self.cursor.line = self.text.char_to_line(new_pos);
        let line_start = self.text.line_to_char(self.cursor.line);
        self.cursor.col = new_pos - line_start;
        self.cursor.anchor = None;
    }

    /// Paste text with indentation adjustment.
    ///
    /// The first line is inserted at the cursor. Subsequent lines are
    /// re-indented: the pasted text's base indent is replaced with
    /// the current line's indentation.
    pub fn paste_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }

        let text = &crate::editor::normalize_paste_newlines(text);

        self.delete_selection();

        // Remember where the paste starts so we can place the cursor there after inserting.
        // This makes the beginning of the pasted content immediately visible to the user.
        let paste_start = self.cursor_char_pos();

        let lines: Vec<&str> = text.lines().collect();
        let trailing_newline = text.ends_with('\n');

        if lines.len() <= 1 {
            // Single line — insert as-is (trimming trailing newline)
            self.insert_text(lines.first().copied().unwrap_or(""));
        } else {
            // Determine the base indent of the pasted text (from first non-empty line)
            let paste_base_indent = lines
                .iter()
                .find(|l| !l.trim().is_empty())
                .map(|l| {
                    let trimmed = l.trim_start();
                    &l[..l.len() - trimmed.len()]
                })
                .unwrap_or("");

            // The indent context at the cursor
            let target_indent = self.current_line_indent();

            // Build the adjusted text
            let mut result = String::new();

            // First line: insert at cursor position (no indent adjustment)
            result.push_str(lines[0]);

            // Subsequent lines: replace base indent with target indent
            for line in &lines[1..] {
                result.push('\n');
                if line.trim().is_empty() {
                    // Blank line — just add newline
                } else if let Some(rest) = line.strip_prefix(paste_base_indent) {
                    // Replace the pasted base indent with target indent
                    result.push_str(&target_indent);
                    result.push_str(rest);
                } else {
                    // Line has less indent than base — insert as-is
                    result.push_str(line);
                }
            }

            if trailing_newline {
                result.push('\n');
            }

            self.insert_text(&result);
        }

        // `insert_text` already left the cursor at the end of the insertion.
        // Do **not** move it back to `paste_start`: on Windows a single gesture
        // can arrive as multiple `Event::Paste` chunks (bracketed-paste
        // coalescer timeout mid-burst). Returning to the start would prepend
        // later chunks and reverse the file (e.g. a trailing `\` lands on
        // line 1, the header comment sinks to the bottom).
        self.cursor.anchor = None;

        // Keep the beginning of the paste on-screen when it scrolled above the
        // viewport, without undoing the end-cursor position.
        let paste_line = self
            .text
            .char_to_line(paste_start.min(self.text.len_chars()));
        if paste_line < self.scroll.top_line {
            self.scroll.top_line = paste_line;
        }
    }

    /// Delete the entire current line (Ctrl+K).
    pub fn delete_line(&mut self) {
        self.cursor.anchor = None;
        let line = self.cursor.line;
        let total = self.text.len_lines();
        if total == 0 {
            return;
        }

        let start = self.text.line_to_char(line);
        let end = if line + 1 < total {
            self.text.line_to_char(line + 1)
        } else {
            self.text.len_chars()
        };

        if start == end {
            return;
        }

        let deleted: String = self.text.slice(start..end).into();
        let transaction = Transaction {
            changes: vec![Change::Delete {
                pos: start,
                len: end - start,
                deleted,
            }],
            cursor_before: self.cursor.clone(),
        };
        self.apply(transaction);

        // Adjust cursor
        let new_total = self.text.len_lines();
        if self.cursor.line >= new_total {
            self.cursor.line = new_total.saturating_sub(1);
        }
        let max_col = self.line_len(self.cursor.line);
        if self.cursor.col > max_col {
            self.cursor.col = max_col;
        }
    }

    /// Duplicate the current line below (Ctrl+D).
    pub fn duplicate_line(&mut self) {
        self.cursor.anchor = None;
        let line = self.cursor.line;
        let line_text: String = self.text.line(line).into();
        // Ensure we insert a full line (with newline)
        let insert_text = if line_text.ends_with('\n') {
            line_text
        } else {
            format!("\n{}", line_text)
        };

        let end_of_line = if line + 1 < self.text.len_lines() {
            self.text.line_to_char(line + 1)
        } else {
            self.text.len_chars()
        };

        let transaction = Transaction {
            changes: vec![Change::Insert {
                pos: end_of_line,
                text: insert_text,
            }],
            cursor_before: self.cursor.clone(),
        };
        self.apply(transaction);
        self.cursor.line += 1;
    }

    /// Move the current line up (Alt+Up).
    pub fn move_line_up(&mut self) {
        if self.cursor.line == 0 {
            return;
        }
        self.cursor.anchor = None;
        let line = self.cursor.line;

        // Get current line text and previous line text
        let cur_start = self.text.line_to_char(line);
        let cur_end = if line + 1 < self.text.len_lines() {
            self.text.line_to_char(line + 1)
        } else {
            self.text.len_chars()
        };
        let prev_start = self.text.line_to_char(line - 1);

        let prev_text: String = self.text.slice(prev_start..cur_start).into();
        let cur_text: String = self.text.slice(cur_start..cur_end).into();

        // Swap: delete both lines, insert cur then prev
        let deleted: String = self.text.slice(prev_start..cur_end).into();
        let mut replacement = cur_text;
        if !replacement.ends_with('\n') {
            replacement.push('\n');
        }
        replacement.push_str(&prev_text);
        // Trim trailing newline if original didn't have one
        if cur_end == self.text.len_chars()
            && replacement.ends_with('\n')
            && !deleted.ends_with('\n')
        {
            replacement.pop();
        }

        let transaction = Transaction {
            changes: vec![
                Change::Delete {
                    pos: prev_start,
                    len: cur_end - prev_start,
                    deleted,
                },
                Change::Insert {
                    pos: prev_start,
                    text: replacement,
                },
            ],
            cursor_before: self.cursor.clone(),
        };
        self.apply(transaction);
        self.cursor.line -= 1;
    }

    /// Move the current line down (Alt+Down).
    pub fn move_line_down(&mut self) {
        let line = self.cursor.line;
        if line + 1 >= self.text.len_lines() {
            return;
        }
        self.cursor.anchor = None;

        let cur_start = self.text.line_to_char(line);
        let next_start = self.text.line_to_char(line + 1);
        let next_end = if line + 2 < self.text.len_lines() {
            self.text.line_to_char(line + 2)
        } else {
            self.text.len_chars()
        };

        let cur_text: String = self.text.slice(cur_start..next_start).into();
        let next_text: String = self.text.slice(next_start..next_end).into();

        let deleted: String = self.text.slice(cur_start..next_end).into();
        let mut replacement = next_text;
        if !replacement.ends_with('\n') {
            replacement.push('\n');
        }
        replacement.push_str(&cur_text);
        if next_end == self.text.len_chars()
            && replacement.ends_with('\n')
            && !deleted.ends_with('\n')
        {
            replacement.pop();
        }

        let transaction = Transaction {
            changes: vec![
                Change::Delete {
                    pos: cur_start,
                    len: next_end - cur_start,
                    deleted,
                },
                Change::Insert {
                    pos: cur_start,
                    text: replacement,
                },
            ],
            cursor_before: self.cursor.clone(),
        };
        self.apply(transaction);
        self.cursor.line += 1;
    }

    /// Delete from cursor to end of line (Ctrl+Delete).
    pub fn delete_to_line_end(&mut self) {
        self.cursor.anchor = None;
        let pos = self.cursor_char_pos();
        let line = self.cursor.line;
        let line_start = self.text.line_to_char(line);
        let line_chars = self.text.line(line).len_chars();
        // End position is end of line content (before newline)
        let end = line_start
            + if line_chars > 0
                && self
                    .text
                    .line(line)
                    .as_str()
                    .is_some_and(|s| s.ends_with('\n'))
            {
                line_chars - 1
            } else {
                line_chars
            };

        if pos >= end {
            return;
        }

        let deleted: String = self.text.slice(pos..end).into();
        let transaction = Transaction {
            changes: vec![Change::Delete {
                pos,
                len: end - pos,
                deleted,
            }],
            cursor_before: self.cursor.clone(),
        };
        self.apply(transaction);
    }

    /// Delete the word before the cursor (Ctrl+Backspace / Ctrl+H).
    pub fn delete_word_back(&mut self) {
        if self.cursor.anchor.is_some() {
            self.delete_selection();
            return;
        }

        let pos = self.cursor_char_pos();
        if pos == 0 {
            return;
        }

        // Walk backwards: skip whitespace, then skip word chars
        let mut start = pos;
        while start > 0 && self.text.char(start - 1) == ' ' {
            start -= 1;
        }
        while start > 0 {
            let ch = self.text.char(start - 1);
            if ch.is_alphanumeric() || ch == '_' {
                start -= 1;
            } else {
                break;
            }
        }
        // If we didn't move at all (cursor after a symbol), delete one char
        if start == pos {
            start = pos - 1;
        }

        let deleted: String = self.text.slice(start..pos).into();
        let transaction = Transaction {
            changes: vec![Change::Delete {
                pos: start,
                len: pos - start,
                deleted,
            }],
            cursor_before: self.cursor.clone(),
        };
        self.apply(transaction);

        // Recompute cursor position from char offset
        self.cursor.line = self.text.char_to_line(start);
        let line_start = self.text.line_to_char(self.cursor.line);
        self.cursor.col = start - line_start;
    }

    /// Apply a transaction that replaces the entire buffer content.
    /// Uses a full reparse (not incremental) since the old tree is invalid.
    fn apply_full_replace(&mut self, transaction: Transaction) {
        for change in &transaction.changes {
            match change {
                Change::Insert { pos, text } => self.text.insert(*pos, text),
                Change::Delete { pos, len, .. } => self.text.remove(*pos..*pos + *len),
            }
        }
        self.modified = true;
        self.redo_stack.clear();
        self.undo_stack.push(transaction);
        self.search_highlight = None;

        // Full reparse from scratch
        if let Some(parser) = &mut self.parser {
            let source = self.text.to_string();
            self.tree = parser.parse(&source, None);
        }
        // A reformat rewrites the whole file; old header lines no longer mean
        // anything, so start from everything expanded.
        self.folded.clear();
        self.invalidate_folds();

        // Clamp cursor
        let max_line = self.text.len_lines().saturating_sub(1);
        if self.cursor.line > max_line {
            self.cursor.line = max_line;
        }
        let max_col = self.line_len(self.cursor.line);
        if self.cursor.col > max_col {
            self.cursor.col = max_col;
        }
    }

    /// Set the search highlight query and pre-compute all match positions.
    ///
    /// Matches are `(line, start_col, end_col)` in **char** columns — the
    /// unit of `Cursor::col` and of the renderer — never byte offsets: a
    /// byte offset drifts right by every multi-byte char before the match.
    pub fn set_search_highlight(&mut self, query: Option<String>) {
        self.search_highlight = query;
        self.search_matches.clear();

        let Some(ref q) = self.search_highlight else {
            return;
        };
        if q.is_empty() {
            return;
        }

        let query = fold_case(q);
        let query_chars = query.chars().count();
        for line_idx in 0..self.text.len_lines() {
            let line = fold_case(&std::borrow::Cow::<str>::from(self.text.line(line_idx)));
            // `from` is a byte offset into the folded line, `from_col` the
            // char column it corresponds to.
            let (mut from, mut from_col) = (0, 0);
            while let Some(pos) = line[from..].find(&query) {
                let start_byte = from + pos;
                let start = from_col + line[from..start_byte].chars().count();
                self.search_matches.push((line_idx, start, start + query_chars));
                // Step one char (not one byte) so overlapping matches are
                // found and the slice stays on a char boundary.
                let step = line[start_byte..].chars().next().map_or(1, char::len_utf8);
                from = start_byte + step;
                from_col = start + 1;
            }
        }
    }

    /// Jump the cursor to the next search match after the current position.
    /// Wraps around to the first match if past the last one.
    /// Returns true if the cursor moved.
    pub fn find_next_match(&mut self) -> bool {
        if self.search_matches.is_empty() {
            return false;
        }
        let (cl, cc) = (self.cursor.line, self.cursor.col);
        // Find the first match strictly after the cursor position
        let next = self
            .search_matches
            .iter()
            .find(|&&(l, c, _)| l > cl || (l == cl && c > cc));
        let (line, col) = match next {
            Some(&(l, c, _)) => (l, c),
            None => {
                // Wrap to first match
                let (l, c, _) = self.search_matches[0];
                (l, c)
            }
        };
        self.cursor.line = line;
        self.cursor.col = col;
        self.cursor.anchor = None;
        // Scroll adjustment happens in the main loop via ensure_cursor_visible()
        true
    }

    /// Jump the cursor to the previous search match before the current position.
    /// Wraps around to the last match if before the first one.
    /// Returns true if the cursor moved.
    pub fn find_prev_match(&mut self) -> bool {
        if self.search_matches.is_empty() {
            return false;
        }
        let (cl, cc) = (self.cursor.line, self.cursor.col);
        // Find the last match strictly before the cursor position
        let prev = self
            .search_matches
            .iter()
            .rev()
            .find(|&&(l, c, _)| l < cl || (l == cl && c < cc));
        let (line, col) = match prev {
            Some(&(l, c, _)) => (l, c),
            None => {
                // Wrap to last match
                let (l, c, _) = *self.search_matches.last().unwrap();
                (l, c)
            }
        };
        self.cursor.line = line;
        self.cursor.col = col;
        self.cursor.anchor = None;
        true
    }

    /// Count total search matches (for "N of M" display).
    pub fn search_match_count(&self) -> usize {
        self.search_matches.len()
    }

    /// Return the 1-based index of the current match (the one at or just before
    /// the cursor), or 0 if no matches.
    pub fn current_match_index(&self) -> usize {
        if self.search_matches.is_empty() {
            return 0;
        }
        let (cl, cc) = (self.cursor.line, self.cursor.col);
        for (i, &(l, c, _)) in self.search_matches.iter().enumerate() {
            if l > cl || (l == cl && c >= cc) {
                // If cursor is exactly on this match, return it (1-based)
                if l == cl && c == cc {
                    return i + 1;
                }
                // Otherwise the current match is the previous one (or wrap)
                return if i == 0 { self.search_matches.len() } else { i };
            }
        }
        self.search_matches.len()
    }

    /// Notify the tree-sitter tree about an edit so incremental parsing
    /// produces correct byte offsets. Must be called *before* modifying the rope.
    fn notify_tree_edit(&mut self, change: &Change) {
        let tree = match &mut self.tree {
            Some(t) => t,
            None => return,
        };

        let edit = match change {
            Change::Insert { pos, text } => {
                let start_byte = self.text.char_to_byte(*pos);
                let start_line = self.text.char_to_line(*pos);
                let line_start_byte = self.text.line_to_byte(start_line);
                let start_col = start_byte - line_start_byte;
                let start_position = Point::new(start_line, start_col);

                let new_end_byte = start_byte + text.len();
                let newline_count = text.matches('\n').count();
                let new_end_position = if newline_count == 0 {
                    Point::new(start_line, start_col + text.len())
                } else {
                    let after_last_newline = text.len() - text.rfind('\n').unwrap() - 1;
                    Point::new(start_line + newline_count, after_last_newline)
                };

                InputEdit {
                    start_byte,
                    old_end_byte: start_byte,
                    new_end_byte,
                    start_position,
                    old_end_position: start_position,
                    new_end_position,
                }
            }
            Change::Delete { pos, len, deleted } => {
                let start_byte = self.text.char_to_byte(*pos);
                let old_end_byte = self.text.char_to_byte(*pos + *len);
                let start_line = self.text.char_to_line(*pos);
                let line_start_byte = self.text.line_to_byte(start_line);
                let start_col = start_byte - line_start_byte;
                let start_position = Point::new(start_line, start_col);

                let newline_count = deleted.matches('\n').count();
                let old_end_position = if newline_count == 0 {
                    Point::new(start_line, start_col + (old_end_byte - start_byte))
                } else {
                    let after_last_newline = deleted.len() - deleted.rfind('\n').unwrap() - 1;
                    Point::new(start_line + newline_count, after_last_newline)
                };

                InputEdit {
                    start_byte,
                    old_end_byte,
                    new_end_byte: start_byte,
                    start_position,
                    old_end_position,
                    new_end_position: start_position,
                }
            }
        };

        tree.edit(&edit);
    }

    /// Re-parse the tree-sitter tree after an edit.
    fn reparse(&mut self) {
        if let Some(parser) = &mut self.parser {
            let source = self.text.to_string();
            self.tree = parser.parse(&source, self.tree.as_ref());
        }
    }

    /// Total line count.
    pub fn line_count(&self) -> usize {
        self.text.len_lines()
    }

    /// What Alt+P previews for this buffer, `None` when it has no preview.
    ///
    /// LaTeX only for `.tex`: `.sty`, `.cls` and `.bib` share the grammar but
    /// are macro packages and bibliographies, not documents.
    pub fn preview_format(&self) -> Option<super::markdown::PreviewFormat> {
        use super::markdown::PreviewFormat;
        match self.document {
            Some(Document::Image) => return Some(PreviewFormat::Image),
            Some(Document::Pdf { .. }) => return Some(PreviewFormat::Pdf),
            None => {}
        }
        match self.lang_name.as_deref() {
            Some("markdown") => Some(PreviewFormat::Markdown),
            Some("latex")
                if self
                    .path
                    .as_deref()
                    .and_then(|p| p.extension())
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("tex")) =>
            {
                Some(PreviewFormat::Latex)
            }
            _ => None,
        }
    }

    /// The markdown Alt+P renders for this buffer: its own text, or a LaTeX
    /// document converted line by line (see `editor::latex_preview`). `rich`:
    /// for a terminal that shows pictures.
    pub fn preview_source(&self, rich: bool) -> super::markdown::PreviewSource {
        use super::latex_preview::{to_markdown, to_rich_markdown};
        use super::markdown::{PreviewFormat, PreviewSource};
        match self.preview_format() {
            Some(PreviewFormat::Latex) => {
                let convert = if rich { to_rich_markdown } else { to_markdown };
                convert(&self.text.to_string(), self.tree.as_ref())
            }
            _ => PreviewSource::markdown(self.text.to_string()),
        }
    }
}

// ── Built-in formatters ─────────────────────────────────────────

/// Pretty-print JSON using serde_json.
/// Reindent a document using tree-sitter indent queries.
///
/// Computes the expected indent for each line using tree-sitter indent
/// queries and replaces wrong indentation.
/// Lines with correct indentation are left unchanged.
fn treesitter_reindent(
    content: &str,
    tree: &gaviero_core::Tree,
    query: &gaviero_core::Query,
    indent_unit: &str,
) -> String {
    let rope = ropey::Rope::from_str(content);
    if indent_unit.is_empty() {
        return content.to_string();
    }

    // Build capture map ONCE for the whole document instead of per-line.
    let capture_map = gaviero_core::indent::treesitter::build_document_capture_map(
        tree,
        query,
        content.as_bytes(),
    );

    let mut result = String::with_capacity(content.len());

    for (i, line) in content.lines().enumerate() {
        let trimmed = line.trim();

        if trimmed.is_empty() {
            result.push('\n');
            continue;
        }

        // Compute expected indent for this line by placing cursor at end of previous line
        let raw_level = if i > 0 {
            let prev_line_text: String = rope.line(i - 1).into();
            let prev_trimmed_len = prev_line_text.trim_end_matches('\n').len();
            let cursor_byte = rope.line_to_byte(i - 1) + prev_trimmed_len;
            let r = gaviero_core::indent::treesitter::indent_for_cursor(
                &rope,
                tree,
                &capture_map,
                cursor_byte,
                4,
                indent_unit,
            );
            r.level.max(0) as usize
        } else {
            0
        };

        // Closing delimiters belong one level up relative to block content.
        // The cursor-on-previous-line heuristic doesn't see the `@outdent` on
        // the closing token itself, so we subtract one level manually.
        let first_char = trimmed.chars().next().unwrap_or(' ');
        let expected_level = if matches!(first_char, '}' | ']') {
            raw_level.saturating_sub(1)
        } else {
            raw_level
        };

        // Compare actual whitespace against expected
        let expected_ws = indent_unit.repeat(expected_level);
        let actual_ws: String = line
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect();

        if actual_ws == expected_ws {
            // Correct — keep the original line exactly as-is
            result.push_str(line);
        } else {
            // Wrong — reindent
            result.push_str(&expected_ws);
            result.push_str(trimmed);
        }
        result.push('\n');
    }

    if !content.ends_with('\n') && result.ends_with('\n') {
        result.pop();
    }

    result
}

/// Use the tree-sitter parse tree to insert newlines between sibling
/// named children of block nodes that share a line. This ensures each
/// field in a declaration block gets its own line.
fn split_block_fields(content: &str, tree: &gaviero_core::Tree) -> String {
    let mut splits: Vec<usize> = Vec::new();
    collect_field_boundaries(tree.root_node(), &mut splits);

    if splits.is_empty() {
        return content.to_string();
    }

    splits.sort_unstable();
    splits.dedup();

    let bytes = content.as_bytes();
    let mut result = String::with_capacity(content.len() + splits.len() * 2);
    let mut last = 0;

    for &pos in &splits {
        // Trim trailing spaces before the split point
        let mut trim_end = pos;
        while trim_end > last && (bytes[trim_end - 1] == b' ' || bytes[trim_end - 1] == b'\t') {
            trim_end -= 1;
        }
        result.push_str(&content[last..trim_end]);
        result.push('\n');
        last = pos;
    }
    result.push_str(&content[last..]);

    result
}

/// Recursively walk the tree, collecting byte positions where a newline
/// should be inserted before a named child that shares a line with its
/// previous sibling inside a block node.
fn collect_field_boundaries(node: gaviero_core::Node, splits: &mut Vec<usize>) {
    // Block-like parents whose named children should each be on their own line.
    let is_block = matches!(
        node.kind(),
        "client_declaration"
            | "agent_declaration"
            | "workflow_declaration"
            | "scope_block"
            | "memory_block"
            | "verify_block"
            | "context_block"
            | "loop_block"
            | "until_verify"
    );

    if is_block {
        let count = node.named_child_count();
        let mut prev_end_row = None;
        for i in 0..count {
            if let Some(child) = node.named_child(i) {
                let start_row = child.start_position().row;
                if let Some(prev_row) = prev_end_row
                    && start_row == prev_row
                {
                    splits.push(child.start_byte());
                }
                prev_end_row = Some(child.end_position().row);
            }
        }
    }

    // Recurse into all named children
    for i in 0..node.named_child_count() {
        if let Some(child) = node.named_child(i) {
            collect_field_boundaries(child, splits);
        }
    }
}

/// Ensure a blank line appears before each top-level declaration keyword
/// (`client`, `agent`, `workflow`) that follows other content.
///
/// Operates purely on text — must be called after block splitting so each
/// declaration already starts on its own line.
fn insert_declaration_separators(content: &str) -> String {
    const DECL_KEYWORDS: &[&str] = &["client ", "agent ", "workflow "];
    let mut result = String::with_capacity(content.len() + 64);
    let mut first_content = true;
    let mut prev_was_blank = false;

    for line in content.lines() {
        let trimmed = line.trim();
        let is_decl = DECL_KEYWORDS.iter().any(|kw| trimmed.starts_with(kw));

        if is_decl && !first_content && !prev_was_blank {
            result.push('\n');
        }

        result.push_str(line);
        result.push('\n');

        prev_was_blank = trimmed.is_empty();
        if !trimmed.is_empty() {
            first_content = false;
        }
    }

    if !content.ends_with('\n') && result.ends_with('\n') {
        result.pop();
    }

    result
}

/// Controls which delimiters `expand_single_line_constructs` splits on.
#[derive(Clone, Copy)]
enum ExpandMode {
    /// Expand only `{` / `}` — blocks become multi-line, lists stay inline.
    BracesOnly,
    /// Expand both `{` / `}` and `[` / `]` — everything becomes multi-line.
    All,
}

/// Expand single-line bracket constructs into multi-line form.
///
/// Inserts newlines after opening delimiters and before closing delimiters
/// when non-trivial content follows/precedes them on the same line.
/// The `mode` parameter controls whether only braces or also brackets are expanded.
fn expand_single_line_constructs(content: &str, mode: ExpandMode) -> String {
    let mut result = String::with_capacity(content.len() * 2);
    let mut in_string = false;
    let mut in_raw_string = false;
    let mut in_line_comment = false;

    let chars: Vec<char> = content.chars().collect();
    let len = chars.len();
    let mut i = 0;

    while i < len {
        let ch = chars[i];

        // Track raw strings: #"..."#
        if !in_string && !in_line_comment && ch == '#' && i + 1 < len && chars[i + 1] == '"' {
            in_raw_string = true;
            result.push(ch);
            i += 1;
            result.push(chars[i]);
            i += 1;
            continue;
        }
        if in_raw_string && ch == '"' && i + 1 < len && chars[i + 1] == '#' {
            in_raw_string = false;
            result.push(ch);
            i += 1;
            result.push(chars[i]);
            i += 1;
            continue;
        }

        // Track regular strings
        if !in_raw_string && !in_line_comment && ch == '"' {
            in_string = !in_string;
            result.push(ch);
            i += 1;
            continue;
        }

        // Track line comments
        if !in_string && !in_raw_string && ch == '/' && i + 1 < len && chars[i + 1] == '/' {
            in_line_comment = true;
        }
        if in_line_comment {
            if ch == '\n' {
                in_line_comment = false;
            }
            result.push(ch);
            i += 1;
            continue;
        }

        // Inside strings — pass through
        if in_string || in_raw_string {
            result.push(ch);
            i += 1;
            continue;
        }

        let is_expandable = match ch {
            '{' | '}' => true,
            '[' | ']' => matches!(mode, ExpandMode::All),
            _ => false,
        };

        if !is_expandable {
            result.push(ch);
        } else if ch == '{' || ch == '[' {
            result.push(ch);
            if has_content_before_eol(&chars, i + 1) {
                result.push('\n');
            }
        } else {
            // '}' or ']'
            if has_content_after_last_newline(&result) {
                result.push('\n');
            }
            result.push(ch);
            // If there is non-whitespace content after this closing delimiter on
            // the same line, start a new line so the next token isn't glued to '}'.
            if has_content_before_eol(&chars, i + 1) {
                result.push('\n');
            }
        }

        i += 1;
    }

    result
}

/// Check if there is non-whitespace content between position `start` and the next newline.
fn has_content_before_eol(chars: &[char], start: usize) -> bool {
    for &c in chars.iter().skip(start) {
        match c {
            '\n' => return false,
            c if c.is_whitespace() => continue,
            _ => return true,
        }
    }
    false
}

/// Check if there is non-whitespace content on the current line (after the last newline in result).
fn has_content_after_last_newline(result: &str) -> bool {
    for ch in result.chars().rev() {
        match ch {
            '\n' => return false,
            c if c.is_whitespace() => continue,
            _ => return true,
        }
    }
    // No newline found — check if there's any content at all
    result.chars().any(|c| !c.is_whitespace())
}

/// Collapse multi-line bracket constructs back to single lines.
///
/// Scans for `[...]\n...\n]`, `(...)\n...\n)`, `{...}\n...\n}` patterns
/// where the content is "simple" (no nested multi-line blocks) and collapses
/// them to a single line. Leaves complex/nested constructs alone.
fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn collapse_multiline_constructs(content: &str) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let mut result = String::with_capacity(content.len());
    let mut i = 0;

    while i < lines.len() {
        let trimmed = lines[i].trim();
        let trailing = trimmed.chars().last();

        // Check if this line ends with an opening bracket
        let opener = match trailing {
            Some(c @ '[') | Some(c @ '(') => Some(c),
            // Only collapse { for data formats (when content looks like key-value pairs)
            // Skip for code blocks (functions, if-statements, etc.)
            _ => None,
        };

        if let Some(open_char) = opener {
            let close_char = match open_char {
                '[' => ']',
                '(' => ')',
                '{' => '}',
                _ => unreachable!(),
            };

            // Look ahead for the matching close bracket
            if let Some((close_line, inner)) = find_collapsible_block(&lines, i, close_char) {
                // Collapse: opening line content + inner items + close
                let opening = lines[i].trim_end();
                // Remove trailing open bracket from opening line
                let base = &opening[..opening.len() - 1];
                let collapsed = format!("{}{}{}{}", base, open_char, inner, close_char);

                // Only collapse if the result is reasonably short (< 100 chars)
                if collapsed.trim().len() <= 100 {
                    let indent: String = lines[i]
                        .chars()
                        .take_while(|c| *c == ' ' || *c == '\t')
                        .collect();
                    result.push_str(&indent);
                    result.push_str(collapsed.trim());
                    result.push('\n');
                    i = close_line + 1;
                    continue;
                }
            }
        }

        result.push_str(lines[i]);
        result.push('\n');
        i += 1;
    }

    // Match trailing newline of original
    if !content.ends_with('\n') && result.ends_with('\n') {
        result.pop();
    }

    result
}

/// Find a collapsible block starting at `start_line`.
/// Returns `(close_line_index, inner_content_as_single_line)` or None.
///
/// A block is collapsible if:
/// - All inner lines are simple (no nested multi-line blocks)
/// - The close bracket is on its own line
/// - No line comments in the inner content
fn find_collapsible_block(
    lines: &[&str],
    start_line: usize,
    close_char: char,
) -> Option<(usize, String)> {
    let mut depth = 1i32;
    let mut inner_parts: Vec<String> = Vec::new();

    for (j, line) in lines.iter().enumerate().skip(start_line + 1) {
        let trimmed = line.trim();

        if trimmed.is_empty() {
            continue;
        }

        // Count brackets on this line
        for ch in trimmed.chars() {
            match ch {
                '[' | '(' | '{' => depth += 1,
                ']' | ')' | '}' => depth -= 1,
                _ => {}
            }
        }

        // Check if this is the closing line
        if depth == 0 {
            // The close bracket should be alone or the start of the trimmed line
            if trimmed.starts_with(close_char) && trimmed.len() <= 2 {
                // Anything after the close char (like a comma)
                let suffix = &trimmed[1..];
                let inner = if inner_parts.is_empty() {
                    String::new()
                } else {
                    format!(" {} ", inner_parts.join(", "))
                };
                // Re-add suffix (comma, semicolon) if present
                return Some((j, format!("{}{}", inner.trim_end(), suffix)));
            }
            return None; // Close bracket is part of a more complex line
        }

        // If depth went above 1, this is a nested block — don't collapse
        if depth > 1 {
            return None;
        }

        // Skip lines with comments
        if trimmed.starts_with("//") || trimmed.starts_with('#') {
            return None;
        }

        // Collect the inner content (strip trailing comma for joining)
        let part = trimmed.trim_end_matches(',').to_string();
        if !part.is_empty() {
            inner_parts.push(part);
        }
    }

    None // No matching close found
}

/// JSON compactness mode for the smart formatter.
enum JsonCompactness {
    /// Everything on as few lines as possible.
    Compact,
    /// Objects expanded (one key per line), but short arrays stay inline.
    Normal,
    /// Everything expanded (one element per line) — standard pretty-print.
    Expanded,
}

/// Format JSON with configurable compactness.
fn format_json_smart(
    content: &str,
    indent_unit: &str,
    compactness: JsonCompactness,
) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(content).ok()?;
    let mut result = String::new();
    json_write_value(&value, &mut result, 0, indent_unit, &compactness);
    if !result.ends_with('\n') {
        result.push('\n');
    }
    Some(result)
}

/// Recursively serialize a JSON value with compactness control.
fn json_write_value(
    value: &serde_json::Value,
    out: &mut String,
    depth: usize,
    indent_unit: &str,
    compactness: &JsonCompactness,
) {
    match value {
        serde_json::Value::Null => out.push_str("null"),
        serde_json::Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        serde_json::Value::Number(n) => out.push_str(&n.to_string()),
        serde_json::Value::String(s) => {
            out.push('"');
            // Escape the string properly
            for ch in s.chars() {
                match ch {
                    '"' => out.push_str("\\\""),
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c => out.push(c),
                }
            }
            out.push('"');
        }
        serde_json::Value::Array(arr) => {
            if arr.is_empty() {
                out.push_str("[]");
                return;
            }

            let inline = match compactness {
                JsonCompactness::Compact => true,
                JsonCompactness::Normal => {
                    // Inline if all elements are simple (not objects/arrays)
                    // and the result would be short
                    let all_simple = arr.iter().all(|v| !v.is_object() && !v.is_array());
                    let est_len: usize =
                        arr.iter().map(estimate_json_len).sum::<usize>() + arr.len() * 2 + 2;
                    all_simple && est_len <= 80
                }
                JsonCompactness::Expanded => false,
            };

            if inline {
                out.push('[');
                for (i, v) in arr.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    json_write_value(v, out, depth + 1, indent_unit, compactness);
                }
                out.push(']');
            } else {
                out.push_str("[\n");
                for (i, v) in arr.iter().enumerate() {
                    push_indent(out, depth + 1, indent_unit);
                    json_write_value(v, out, depth + 1, indent_unit, compactness);
                    if i + 1 < arr.len() {
                        out.push(',');
                    }
                    out.push('\n');
                }
                push_indent(out, depth, indent_unit);
                out.push(']');
            }
        }
        serde_json::Value::Object(obj) => {
            if obj.is_empty() {
                out.push_str("{}");
                return;
            }

            let inline = match compactness {
                JsonCompactness::Compact => {
                    // Inline if all values are simple and result is short
                    let all_simple = obj.values().all(|v| !v.is_object() && !v.is_array());
                    let est_len: usize = obj
                        .iter()
                        .map(|(k, v)| k.len() + 4 + estimate_json_len(v))
                        .sum::<usize>()
                        + 2;
                    all_simple && est_len <= 80
                }
                JsonCompactness::Normal | JsonCompactness::Expanded => false,
            };

            if inline {
                out.push('{');
                for (i, (k, v)) in obj.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    out.push('"');
                    out.push_str(k);
                    out.push_str("\": ");
                    json_write_value(v, out, depth + 1, indent_unit, compactness);
                }
                out.push('}');
            } else {
                out.push_str("{\n");
                let len = obj.len();
                for (i, (k, v)) in obj.iter().enumerate() {
                    push_indent(out, depth + 1, indent_unit);
                    out.push('"');
                    out.push_str(k);
                    out.push_str("\": ");
                    json_write_value(v, out, depth + 1, indent_unit, compactness);
                    if i + 1 < len {
                        out.push(',');
                    }
                    out.push('\n');
                }
                push_indent(out, depth, indent_unit);
                out.push('}');
            }
        }
    }
}

/// Estimate the inline length of a JSON value.
fn estimate_json_len(v: &serde_json::Value) -> usize {
    match v {
        serde_json::Value::Null => 4,
        serde_json::Value::Bool(b) => {
            if *b {
                4
            } else {
                5
            }
        }
        serde_json::Value::Number(n) => n.to_string().len(),
        serde_json::Value::String(s) => s.len() + 2,
        serde_json::Value::Array(a) => {
            a.iter().map(|v| estimate_json_len(v) + 2).sum::<usize>() + 2
        }
        serde_json::Value::Object(o) => {
            o.iter()
                .map(|(k, v)| k.len() + 4 + estimate_json_len(v))
                .sum::<usize>()
                + 2
        }
    }
}

fn push_indent(out: &mut String, depth: usize, indent_unit: &str) {
    for _ in 0..depth {
        out.push_str(indent_unit);
    }
}

/// Pretty-print TOML using the toml crate.
fn format_toml(content: &str) -> Option<String> {
    let value: toml::Value = content.parse().ok()?;
    let mut formatted = toml::to_string_pretty(&value).ok()?;
    if !formatted.ends_with('\n') {
        formatted.push('\n');
    }
    Some(formatted)
}

fn atomic_write_to_path(path: &Path, content: &[u8]) -> Result<()> {
    use std::io::Write;

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }

    let tmp = save_temp_sibling_path(path);
    {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(content)?;
        file.sync_all()?;
    }
    // The rename replaces the inode: keep the saved file's mode (e.g. `+x`).
    if let Err(e) = gaviero_core::util::fs::copy_permissions_from_target(path, &tmp)
        .and_then(|()| std::fs::rename(&tmp, path))
    {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

fn save_temp_sibling_path(target: &Path) -> PathBuf {
    use std::ffi::OsString;
    use std::time::{SystemTime, UNIX_EPOCH};

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    let stem = target
        .file_name()
        .map(|s| s.to_os_string())
        .unwrap_or_else(|| OsString::from("file"));
    let mut name = OsString::from(".gaviero-save-");
    name.push(&stem);
    name.push(format!("-{}-{}", pid, nanos));
    parent.join(name)
}

/// Case-fold for find: one char in, one char out, so char columns in the
/// folded text are char columns in the original. (`str::to_lowercase` can
/// change the char count — `İ` becomes `i̇` — and shift every later match.)
fn fold_case(s: &str) -> String {
    s.chars()
        .map(|c| c.to_lowercase().next().unwrap_or(c))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Search matches are char columns: multi-byte chars before a match
    /// (em-dash, accents) must not shift it.
    #[test]
    fn search_matches_are_char_columns_after_multibyte_text() {
        let mut buf = Buffer::empty();
        buf.text = ropey::Rope::from_str("a — é → Foo bar foo\nİx foo\n");
        buf.set_search_highlight(Some("foo".to_string()));
        assert_eq!(buf.search_matches, vec![(0, 8, 11), (0, 16, 19), (1, 3, 6)]);

        let line: Vec<char> = buf.text.line(0).chars().collect();
        let hit: String = line[8..11].iter().collect();
        assert_eq!(hit, "Foo");

        buf.find_next_match();
        assert_eq!((buf.cursor.line, buf.cursor.col), (0, 8));
    }

    /// Overlapping matches after a multi-byte char: stepping one byte used
    /// to slice inside a char and panic.
    #[test]
    fn search_overlapping_multibyte_query_steps_by_char() {
        let mut buf = Buffer::empty();
        buf.text = ropey::Rope::from_str("ééé\n");
        buf.set_search_highlight(Some("ÉÉ".to_string()));
        assert_eq!(buf.search_matches, vec![(0, 0, 2), (0, 1, 3)]);
    }

    fn collect_numbers(node: gaviero_core::Node, source: &[u8], out: &mut Vec<String>) {
        if node.kind() == "number"
            && let Ok(s) = std::str::from_utf8(&source[node.start_byte()..node.end_byte()])
        {
            out.push(s.to_string());
        }
        for i in 0..node.child_count() {
            if let Some(child) = node.child(i) {
                collect_numbers(child, source, out);
            }
        }
    }

    #[test]
    fn test_empty_buffer() {
        let buf = Buffer::empty();
        assert_eq!(buf.line_count(), 1);
        assert!(!buf.modified);
    }

    #[test]
    fn highlight_viewport_byte_range_maps_visual_scroll_when_wrapped() {
        let mut buf = Buffer::empty();
        buf.text = Rope::from_str("hello world foo");
        buf.word_wrap = true;
        let content_width = 11;
        let layout = buf.wrap_layout(content_width);
        assert!(
            layout.len() >= 2,
            "fixture should produce multiple visual rows"
        );
        // Visual row 1 is still logical line 0; old code treated top_line as logical
        // and returned None once top_line >= line_count().
        buf.scroll.top_line = 1;
        let (start, end) = buf
            .highlight_viewport_byte_range(10, content_width)
            .expect("wrapped viewport must resolve");
        assert_eq!(start, 0);
        assert_eq!(end, buf.text.len_bytes());
        assert!(buf.scroll.top_line >= buf.line_count());
    }

    #[test]
    fn test_insert_and_undo() {
        let mut buf = Buffer::empty();
        buf.insert_char('h');
        buf.insert_char('i');
        assert_eq!(buf.text.to_string(), "hi");
        assert!(buf.modified);

        buf.undo();
        assert_eq!(buf.text.to_string(), "h");

        buf.undo();
        assert_eq!(buf.text.to_string(), "");
    }

    #[test]
    fn test_redo() {
        let mut buf = Buffer::empty();
        buf.insert_char('a');
        buf.insert_char('b');
        buf.undo();
        assert_eq!(buf.text.to_string(), "a");
        buf.redo();
        assert_eq!(buf.text.to_string(), "ab");
    }

    #[test]
    fn test_backspace() {
        let mut buf = Buffer::empty();
        buf.insert_char('a');
        buf.insert_char('b');
        buf.backspace();
        assert_eq!(buf.text.to_string(), "a");
        assert_eq!(buf.cursor.col, 1);
    }

    #[test]
    fn test_newline_and_cursor() {
        let mut buf = Buffer::empty();
        buf.insert_char('a');
        buf.insert_newline();
        buf.insert_char('b');
        assert_eq!(buf.text.to_string(), "a\nb");
        assert_eq!(buf.cursor.line, 1);
        assert_eq!(buf.cursor.col, 1);
    }

    #[test]
    fn test_cursor_movement() {
        let mut buf = Buffer::empty();
        buf.text = Rope::from_str("hello\nworld\n");
        buf.move_cursor_right();
        assert_eq!(buf.cursor.col, 1);
        buf.move_cursor_down(80);
        assert_eq!(buf.cursor.line, 1);
        buf.move_cursor_end();
        assert_eq!(buf.cursor.col, 5);
        buf.move_cursor_home();
        assert_eq!(buf.cursor.col, 0);
    }

    #[test]
    fn wrapped_vertical_move_keeps_column_within_one_logical_line() {
        let mut buf = Buffer::empty();
        buf.text = Rope::from_str("aaaa bbbb cccc dddd");
        buf.word_wrap = true;
        let width = 10;
        assert_eq!(buf.wrap_layout(width).len(), 2, "fixture must wrap in two");

        // Row 1 ("cccc dddd"), display column 5.
        buf.cursor.col = 15;
        buf.move_cursor_up(width);
        assert_eq!((buf.cursor.line, buf.cursor.col), (0, 5));
        buf.move_cursor_down(width);
        assert_eq!((buf.cursor.line, buf.cursor.col), (0, 15));
    }

    #[test]
    fn wrapped_vertical_walk_keeps_column_across_rows_and_lines() {
        let mut buf = Buffer::empty();
        // Rows: "aaaa bbbb " | "cccc dddd" | "hi" | "0123456789"
        buf.text = Rope::from_str("aaaa bbbb cccc dddd\nhi\n0123456789");
        buf.word_wrap = true;
        let width = 10;
        assert_eq!(buf.wrap_layout(width).len(), 4);

        buf.cursor.col = 8; // row 0, display column 8
        buf.move_cursor_down(width);
        assert_eq!(
            (buf.cursor.line, buf.cursor.col),
            (0, 18),
            "same file line, next wrapped row: hold display column 8"
        );
        buf.move_cursor_down(width);
        assert_eq!(
            (buf.cursor.line, buf.cursor.col),
            (1, 2),
            "next file line is shorter: land on its end"
        );
        buf.move_cursor_down(width);
        assert_eq!(
            (buf.cursor.line, buf.cursor.col),
            (2, 8),
            "long enough again: column 8 comes back"
        );

        buf.move_cursor_up(width);
        assert_eq!((buf.cursor.line, buf.cursor.col), (1, 2));
        buf.move_cursor_up(width);
        assert_eq!((buf.cursor.line, buf.cursor.col), (0, 18));
        buf.move_cursor_up(width);
        assert_eq!((buf.cursor.line, buf.cursor.col), (0, 8));
    }

    #[test]
    fn wrapped_up_from_a_row_start_moves_exactly_one_row() {
        let mut buf = Buffer::empty();
        buf.text = Rope::from_str("aaaa bbbb cccc dddd eeee ffff");
        buf.word_wrap = true;
        let width = 10;
        assert_eq!(buf.wrap_layout(width).len(), 3);

        // Col 10 is a wrap boundary: it is drawn as the first cell of row 1, so
        // Up must reach row 0 instead of treating the cursor as row 0 already.
        buf.cursor.col = 10;
        buf.move_cursor_up(width);
        assert_eq!(buf.cursor.col, 0);
        buf.move_cursor_down(width);
        assert_eq!(buf.cursor.col, 10);
    }

    #[test]
    fn wrapped_vertical_move_restores_column_after_a_short_line() {
        let mut buf = Buffer::empty();
        buf.text = Rope::from_str("0123456789\nab\n0123456789");
        buf.word_wrap = true;
        let width = 40; // no line wraps: every row is a whole logical line

        buf.cursor.col = 8;
        buf.move_cursor_down(width);
        assert_eq!(
            (buf.cursor.line, buf.cursor.col),
            (1, 2),
            "shorter line clamps to its end"
        );
        buf.move_cursor_down(width);
        assert_eq!(
            (buf.cursor.line, buf.cursor.col),
            (2, 8),
            "column returns on the next long-enough line"
        );
        buf.move_cursor_up(width);
        buf.move_cursor_up(width);
        assert_eq!((buf.cursor.line, buf.cursor.col), (0, 8));
    }

    #[test]
    fn unwrapped_vertical_move_restores_column_after_a_short_line() {
        let mut buf = Buffer::empty();
        buf.text = Rope::from_str("0123456789\nab\n0123456789");

        buf.cursor.col = 8;
        buf.move_cursor_down(0);
        assert_eq!((buf.cursor.line, buf.cursor.col), (1, 2));
        buf.move_cursor_down(0);
        assert_eq!((buf.cursor.line, buf.cursor.col), (2, 8));
    }

    #[test]
    fn horizontal_move_drops_the_goal_column() {
        let mut buf = Buffer::empty();
        buf.text = Rope::from_str("0123456789\nab\n0123456789");

        buf.cursor.col = 8;
        buf.move_cursor_down(0); // clamped to (1, 2)
        buf.move_cursor_left(); // user re-aims horizontally
        buf.move_cursor_down(0);
        assert_eq!((buf.cursor.line, buf.cursor.col), (2, 1));
    }

    #[test]
    fn vertical_move_keeps_the_display_column_across_tabs() {
        let mut buf = Buffer::empty();
        buf.text = Rope::from_str("\tabc\nxxxxxxxx");
        buf.tab_width = 4;

        buf.cursor.col = 2; // after the tab and 'a' → display column 5
        buf.move_cursor_down(0);
        assert_eq!((buf.cursor.line, buf.cursor.col), (1, 5));
    }

    #[test]
    fn wrapped_vertical_move_uses_row_relative_tab_stops() {
        let mut buf = Buffer::empty();
        buf.text = Rope::from_str("abcdef\tij\nzzzzzz");
        buf.tab_width = 4;
        buf.word_wrap = true;
        let width = 6;
        // Rows: "abcdef" | "<tab>ij" | "zzzzzz"; the tab restarts at the row's
        // own left edge, so 'i' is drawn at display column 4.
        assert_eq!(buf.wrap_layout(width).len(), 3);

        buf.cursor.col = 7; // 'i'
        buf.move_cursor_down(width);
        assert_eq!((buf.cursor.line, buf.cursor.col), (1, 4));
    }

    #[test]
    fn select_down_keeps_anchor_and_goal_column() {
        let mut buf = Buffer::empty();
        buf.text = Rope::from_str("0123456789\nab\n0123456789");

        buf.cursor.col = 8;
        buf.select_down(0);
        assert_eq!(buf.cursor.anchor, Some((0, 8)));
        assert_eq!((buf.cursor.line, buf.cursor.col), (1, 2));
        buf.select_down(0);
        assert_eq!(buf.cursor.anchor, Some((0, 8)));
        assert_eq!((buf.cursor.line, buf.cursor.col), (2, 8));
    }

    #[test]
    fn test_selection() {
        let mut buf = Buffer::empty();
        buf.text = Rope::from_str("hello");
        buf.select_right();
        assert!(buf.cursor.anchor.is_some());
        assert_eq!(buf.cursor.anchor, Some((0, 0)));
        assert_eq!(buf.cursor.col, 1);
    }

    #[test]
    fn test_ensure_cursor_visible() {
        let mut buf = Buffer::empty();
        buf.text = Rope::from_str(&"line\n".repeat(100));
        buf.cursor.line = 50;
        buf.ensure_cursor_visible(20, 80);
        assert!(buf.scroll.top_line <= 50);
        assert!(buf.scroll.top_line + 20 > 50);
    }

    #[test]
    fn scroll_line_to_top_uses_the_wrapped_row_and_stops_at_the_end() {
        let mut buf = Buffer::empty();
        // Every line is 30 chars: two rows each at width 20.
        buf.text = Rope::from_str(&format!("{}\n", "x".repeat(30)).repeat(100));
        buf.word_wrap = true;
        buf.scroll_line_to_top(10, 20, 20);
        assert_eq!(buf.scroll.top_line, 20);
        let layout = buf.wrap_layout(20);
        assert_eq!(layout.segment_at(buf.scroll.top_line).unwrap().logical_line, 10);

        // Past the last full viewport: clamped, the end of the file stays put.
        buf.scroll_line_to_top(99, 20, 20);
        assert_eq!(buf.scroll.top_line, layout.len() - 20);

        buf.word_wrap = false;
        buf.scroll_line_to_top(10, 20, 20);
        assert_eq!(buf.scroll.top_line, 10);
    }

    #[test]
    fn bring_cursor_into_view_lands_inside_the_scroll_margin() {
        let mut buf = Buffer::empty();
        buf.text = Rope::from_str(&"line\n".repeat(100));
        buf.scroll.top_line = 50;

        // Above the view: just under the top margin, so the next keystroke
        // does not scroll.
        buf.cursor.line = 0;
        buf.cursor.col = 2;
        buf.bring_cursor_into_view(20, 80);
        assert_eq!((buf.cursor.line, buf.cursor.col), (53, 0));
        let top = buf.scroll.top_line;
        buf.ensure_cursor_visible(20, 80);
        assert_eq!(buf.scroll.top_line, top, "the view must not move");

        // Below the view: just above the bottom margin.
        buf.cursor.line = 99;
        buf.bring_cursor_into_view(20, 80);
        assert_eq!(buf.cursor.line, 66);
        buf.ensure_cursor_visible(20, 80);
        assert_eq!(buf.scroll.top_line, top, "the view must not move");

        // Already on screen: left alone.
        buf.cursor.line = 51;
        buf.cursor.col = 3;
        buf.bring_cursor_into_view(20, 80);
        assert_eq!((buf.cursor.line, buf.cursor.col), (51, 3));
    }

    #[test]
    fn test_backspace_then_insert_no_corruption() {
        // Regression: byte-vs-char confusion caused garbage after delete+insert
        let mut buf = Buffer::empty();
        buf.text = Rope::from_str("hello\n");
        buf.cursor.line = 0;
        buf.cursor.col = 5; // end of "hello"

        buf.backspace(); // delete 'o' → "hell\n"
        assert_eq!(buf.text.to_string(), "hell\n");
        assert_eq!(buf.cursor.col, 4);

        buf.backspace(); // delete 'l' → "hel\n"
        assert_eq!(buf.text.to_string(), "hel\n");
        assert_eq!(buf.cursor.col, 3);

        buf.insert_char(' '); // insert space → "hel \n"
        assert_eq!(buf.text.to_string(), "hel \n");
        assert_eq!(buf.cursor.col, 4);

        buf.insert_char('x'); // → "hel x\n"
        assert_eq!(buf.text.to_string(), "hel x\n");
    }

    #[test]
    fn test_utf8_editing() {
        // Ensure char-based positions work with multi-byte chars
        let mut buf = Buffer::empty();
        buf.text = Rope::from_str("café\n");
        buf.cursor.line = 0;
        buf.cursor.col = 4; // after 'é'

        buf.backspace(); // delete 'é' → "caf\n"
        assert_eq!(buf.text.to_string(), "caf\n");
        assert_eq!(buf.cursor.col, 3);

        buf.insert_char('!'); // → "caf!\n"
        assert_eq!(buf.text.to_string(), "caf!\n");
    }

    #[test]
    fn test_open_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.rs");
        std::fs::write(&path, "fn main() {}\n").unwrap();

        let buf = Buffer::open(&path).unwrap();
        assert_eq!(buf.display_name(), "test.rs");
        assert!(buf.language.is_some());
        assert!(buf.tree.is_some());
        assert!(!buf.modified);
    }

    #[test]
    fn test_selected_text() {
        let mut buf = Buffer::empty();
        buf.text = Rope::from_str("hello world\n");
        // Select "hello" (anchor at 0,0, cursor at 0,5)
        buf.cursor.anchor = Some((0, 0));
        buf.cursor.col = 5;
        assert_eq!(buf.selected_text(), "hello");
    }

    #[test]
    fn test_selected_text_multiline() {
        let mut buf = Buffer::empty();
        buf.text = Rope::from_str("line one\nline two\n");
        buf.cursor.anchor = Some((0, 5));
        buf.cursor.line = 1;
        buf.cursor.col = 4;
        assert_eq!(buf.selected_text(), "one\nline");
    }

    #[test]
    fn test_delete_selection() {
        let mut buf = Buffer::empty();
        buf.text = Rope::from_str("hello world\n");
        buf.cursor.anchor = Some((0, 0));
        buf.cursor.col = 5;
        let deleted = buf.delete_selection();
        assert_eq!(deleted, "hello");
        assert_eq!(buf.text.to_string(), " world\n");
        assert_eq!(buf.cursor.col, 0);
        assert!(buf.cursor.anchor.is_none());
    }

    #[test]
    fn test_insert_text_replaces_selection() {
        let mut buf = Buffer::empty();
        buf.text = Rope::from_str("hello world\n");
        buf.cursor.anchor = Some((0, 0));
        buf.cursor.col = 5;
        buf.insert_text("goodbye");
        assert_eq!(buf.text.to_string(), "goodbye world\n");
        assert_eq!(buf.cursor.col, 7);
    }

    #[test]
    fn test_select_all() {
        let mut buf = Buffer::empty();
        buf.text = Rope::from_str("abc\ndef\n");
        buf.select_all();
        assert_eq!(buf.cursor.anchor, Some((0, 0)));
        assert_eq!(buf.selected_text(), "abc\ndef\n");
    }

    #[test]
    fn test_backspace_deletes_selection() {
        let mut buf = Buffer::empty();
        buf.text = Rope::from_str("hello world\n");
        buf.cursor.anchor = Some((0, 6));
        buf.cursor.col = 11;
        buf.backspace();
        assert_eq!(buf.text.to_string(), "hello \n");
    }

    #[test]
    fn test_typing_replaces_selection() {
        let mut buf = Buffer::empty();
        buf.text = Rope::from_str("hello world\n");
        buf.cursor.anchor = Some((0, 0));
        buf.cursor.col = 11;
        buf.insert_char('X');
        assert_eq!(buf.text.to_string(), "X\n");
        assert_eq!(buf.cursor.col, 1);
    }

    /// A buffer with a real tree-sitter tree, the way `open` builds one.
    fn parsed_buffer(ext: &str, source: &str) -> Buffer {
        let lang = gaviero_core::tree_sitter::language_for_extension(ext).unwrap();
        let mut buf = Buffer::empty();
        buf.text = Rope::from_str(source);
        buf.lang_name =
            gaviero_core::tree_sitter::language_name_for_extension(ext).map(|s| s.to_string());
        buf.parser = Some({
            let mut p = Parser::new();
            p.set_language(&lang).unwrap();
            p
        });
        buf.language = Some(lang);
        buf.reparse();
        buf
    }

    fn markdown_buffer(source: &str) -> Buffer {
        let mut buf = Buffer::empty();
        buf.text = Rope::from_str(source);
        buf.lang_name = Some("markdown".to_string());
        buf
    }

    #[test]
    fn json_objects_fold_from_their_opening_line() {
        let src = "{\n  \"a\": {\n    \"b\": 1,\n    \"c\": 2\n  },\n  \"d\": 3\n}\n";
        let mut buf = parsed_buffer("json", src);

        assert_eq!(buf.fold_marker(0), FoldMarker::Expanded);
        assert_eq!(buf.fold_marker(1), FoldMarker::Expanded);
        // A leaf line has nothing to fold.
        assert_eq!(buf.fold_marker(5), FoldMarker::None);

        assert_eq!(buf.toggle_fold(1), Some(1));
        assert_eq!(buf.fold_marker(1), FoldMarker::Collapsed);

        // The body hides; the line closing the object stays on screen.
        let hidden = buf.hidden_lines();
        assert!(hidden.contains(2));
        assert!(hidden.contains(3));
        assert!(!hidden.contains(4));
        assert!(!hidden.contains(1));
    }

    #[test]
    fn rust_folds_items_but_never_the_whole_file_from_line_one() {
        let src = "use std::fmt;\n\nfn main() {\n    let x = 1;\n    println!(\"{x}\");\n}\n";
        let mut buf = parsed_buffer("rs", src);

        // The root node spans the file; an arrow there would just be "fold all".
        assert_eq!(buf.fold_marker(0), FoldMarker::None);
        assert_eq!(buf.fold_marker(1), FoldMarker::None);
        assert_eq!(buf.fold_marker(2), FoldMarker::Expanded);

        buf.toggle_fold(2);
        let hidden = buf.hidden_lines();
        assert!(hidden.contains(3));
        assert!(hidden.contains(4));
        // The closing brace stays on screen.
        assert!(!hidden.contains(5));
    }

    #[test]
    fn markdown_sections_fold_without_a_grammar() {
        // Markdown has a language name but no tree-sitter grammar, so this
        // exercises the line-scan provider rather than the tree walk.
        let mut buf = markdown_buffer("# One\nbody\nmore\n\n# Two\ntail\n");
        assert!(buf.tree.is_none());

        assert_eq!(buf.fold_marker(0), FoldMarker::Expanded);
        assert_eq!(buf.fold_marker(1), FoldMarker::None);

        buf.toggle_fold(0);
        let hidden = buf.hidden_lines();
        assert!(hidden.contains(1));
        assert!(hidden.contains(2));
        // The blank separator before `# Two` is not swallowed.
        assert!(!hidden.contains(3));
        assert!(!hidden.contains(4));
    }

    #[test]
    fn collapsing_hides_rows_from_the_layout_and_the_scroll_bounds() {
        // Seven content lines plus the empty line after the trailing newline.
        let mut buf = markdown_buffer("# One\na\nb\nc\n\n# Two\nd\n");
        assert_eq!(buf.scroll_line_count(0), 8);

        buf.toggle_fold(0);
        // Lines 1..=3 are gone from both the row count and the layout.
        assert_eq!(buf.scroll_line_count(0), 5);
        let rows: Vec<usize> = buf
            .wrap_layout(0)
            .segments
            .iter()
            .map(|s| s.logical_line)
            .collect();
        assert_eq!(rows, vec![0, 4, 5, 6, 7]);
    }

    #[test]
    fn cursor_steps_over_a_collapsed_block_in_one_press() {
        let mut buf = markdown_buffer("# One\na\nb\nc\n\n# Two\nd\n");
        buf.toggle_fold(0);
        buf.cursor.line = 0;
        buf.cursor.col = 0;

        buf.move_cursor_down(0);
        assert_eq!(buf.cursor.line, 4, "one step lands past the hidden body");
        buf.move_cursor_up(0);
        assert_eq!(buf.cursor.line, 0);
    }

    #[test]
    fn collapsing_the_block_under_the_cursor_moves_it_to_the_header() {
        let mut buf = markdown_buffer("# One\nbody\nmore\n\n# Two\n");
        buf.cursor.line = 2;
        buf.cursor.col = 1;

        // The cursor is inside the section, not on its heading.
        assert_eq!(buf.toggle_fold(2), Some(0));
        assert_eq!(buf.cursor.line, 0);
        assert!(!buf.hidden_lines().contains(buf.cursor.line));
    }

    #[test]
    fn an_edit_above_a_fold_keeps_it_on_the_same_block() {
        let mut buf = markdown_buffer("# One\nbody\nmore\n\n# Two\ntail\n");
        buf.toggle_fold(0);
        assert!(buf.hidden_lines().contains(1));

        // Insert two lines above everything.
        buf.cursor.line = 0;
        buf.cursor.col = 0;
        buf.insert_text("x\ny\n");

        // The heading moved to line 2 and its fold moved with it.
        assert_eq!(buf.text.line(2).to_string().trim_end(), "# One");
        assert_eq!(buf.fold_marker(2), FoldMarker::Collapsed);
        let hidden = buf.hidden_lines();
        assert!(hidden.contains(3));
        assert!(!hidden.contains(0));
        assert!(!hidden.contains(2));
    }

    #[test]
    fn unfolding_restores_every_row() {
        let mut buf = markdown_buffer("# One\na\nb\n\n# Two\nc\n");
        buf.toggle_fold(0);
        assert!(buf.has_collapsed_folds());

        buf.toggle_fold(0);
        assert!(!buf.has_collapsed_folds());
        assert_eq!(buf.hidden_lines().total(), 0);
        assert_eq!(buf.scroll_line_count(0), buf.line_count());
    }

    #[test]
    fn fold_all_then_expand_all_round_trips() {
        let mut buf = markdown_buffer("# One\na\n\n## Sub\nb\n\n# Two\nc\n");
        let collapsed = buf.set_all_folds(true);
        assert!(collapsed >= 2);
        assert!(buf.hidden_lines().total() > 0);

        buf.set_all_folds(false);
        assert!(!buf.has_collapsed_folds());
        assert_eq!(buf.hidden_lines().total(), 0);
    }

    #[test]
    fn diff_view_buffers_never_fold() {
        // Their rope splices the old and new sides together, so every region a
        // tree would report is an artifact of the splice.
        let mut buf = parsed_buffer("json", "{\n  \"a\": {\n    \"b\": 1\n  }\n}\n");
        assert_eq!(buf.fold_marker(0), FoldMarker::Expanded);

        buf.diff_view = Some(DiffView {
            kinds: vec![crate::editor::diff::DiffKind::Context; buf.line_count()],
            authors: Vec::new(),
            labelled: None,
            original_text: String::new(),
        });
        assert_eq!(buf.fold_marker(0), FoldMarker::None);
        assert_eq!(buf.toggle_fold(0), None);
    }

    #[test]
    fn test_incremental_parse_json_number_edit() {
        // Regression: editing a number in JSON (e.g. "50" → "5") corrupted
        // nearby highlights because tree.edit() was not called before reparse.
        let json = r#"{"a": [50, 100, 200]}"#;
        let lang = gaviero_core::tree_sitter::language_for_extension("json").unwrap();
        let mut buf = Buffer::empty();
        buf.text = Rope::from_str(json);
        buf.parser = Some({
            let mut p = Parser::new();
            p.set_language(&lang).unwrap();
            p
        });
        buf.language = Some(lang);
        buf.reparse();
        assert!(buf.tree.is_some());

        // Place cursor after '0' in "50" and delete it → "5"
        buf.cursor.line = 0;
        buf.cursor.col = 9; // after the '0' in "50"
        buf.backspace();
        assert_eq!(buf.text.to_string(), r#"{"a": [5, 100, 200]}"#);

        // The tree should still be valid — all number nodes must have
        // correct byte ranges matching actual digit positions.
        let tree = buf.tree.as_ref().unwrap();
        let root = tree.root_node();
        assert!(!root.has_error(), "tree should have no errors after edit");

        // Verify each number node's byte ranges point to correct text
        let source = buf.text.to_string();
        let source_bytes = source.as_bytes();
        let mut numbers = Vec::new();
        collect_numbers(root, source_bytes, &mut numbers);
        assert_eq!(numbers, vec!["5", "100", "200"]);
    }

    #[test]
    fn the_disk_snapshot_follows_open_save_and_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snap.txt");
        std::fs::write(&path, "v1\n").unwrap();

        let mut buf = Buffer::open(&path).unwrap();
        assert!(buf.disk_matches_snapshot("v1\n"), "open");
        assert!(!buf.disk_matches_snapshot("v2\n"));

        buf.text = Rope::from_str("v2\n");
        buf.modified = true;
        assert!(buf.disk_matches_snapshot("v1\n"), "unsaved edits do not move it");
        buf.save().unwrap();
        assert!(buf.disk_matches_snapshot("v2\n"), "save");

        std::fs::write(&path, "v3\n").unwrap();
        buf.reload().unwrap();
        assert!(buf.disk_matches_snapshot("v3\n"), "reload");
        assert!(!Buffer::empty().disk_matches_snapshot(""), "no file, no snapshot");
    }

    #[test]
    fn save_persists_and_reopen_reads_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.txt");
        std::fs::write(&path, "old\n").unwrap();

        let mut buf = Buffer::open(&path).unwrap();
        buf.text = Rope::from_str("new\n");
        buf.modified = true;
        buf.save().unwrap();

        let disk = std::fs::read_to_string(&path).unwrap();
        assert_eq!(disk, "new\n");

        let reopened = Buffer::open(&path).unwrap();
        assert_eq!(reopened.text.to_string(), "new\n");
        assert!(!reopened.modified);
    }

    #[cfg(unix)]
    #[test]
    fn save_keeps_the_executable_bit() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.sh");
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut buf = Buffer::open(&path).unwrap();
        buf.text = Rope::from_str("#!/bin/sh\necho hi\n");
        buf.modified = true;
        buf.save().unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o755);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "#!/bin/sh\necho hi\n");
    }

    #[test]
    fn paste_text_normalizes_crlf_and_leaves_cursor_at_end() {
        let mut buf = Buffer::empty();
        buf.paste_text("// Default\r\n// cont \\\r\n// tail\r\n");
        assert_eq!(buf.text.to_string(), "// Default\n// cont \\\n// tail\n");
        // Cursor must stay at the end so a follow-up paste chunk appends
        // instead of prepending (Windows multi-chunk paste regression).
        assert_eq!(buf.cursor.line, 3);
        assert_eq!(buf.cursor.col, 0);
    }

    #[test]
    fn paste_text_chunks_append_in_order_when_cursor_stays_at_end() {
        // Simulates a Windows bracketed-paste split mid-burst: first chunk
        // ends at the line-continuation backslash; second chunk is the rest.
        let mut buf = Buffer::empty();
        buf.paste_text("// header\n// body \\\n");
        buf.paste_text("// tail\n\ntier inventory fable\n");
        assert_eq!(
            buf.text.to_string(),
            "// header\n// body \\\n// tail\n\ntier inventory fable\n"
        );
        // Regression: the old cursor-to-start behavior produced
        // "\\\n// tail\n\ntier...\n// header\n// body ".
        assert!(!buf.text.to_string().starts_with('\\'));
    }

    #[test]
    fn paste_text_preserves_mid_file_line_continuation_backslash() {
        // Profiles use `\` as a shell line-continuation mid-comment; that must
        // stay in place (not migrate to EOF).
        let src = "// cmd \\\n//   --flag\n\ntier x y\n";
        let mut buf = Buffer::empty();
        buf.paste_text(src);
        assert_eq!(buf.text.to_string(), src);
        assert!(buf.text.to_string().contains("\\\n"));
        assert!(!buf.text.to_string().ends_with('\\'));
    }

    // ── Go-to-definition identifier lookup ───────────────────────

    fn rust_buffer(source: &str) -> (tempfile::TempDir, Buffer) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.rs");
        std::fs::write(&path, source).unwrap();
        let buf = Buffer::open(&path).unwrap();
        (dir, buf)
    }

    #[test]
    fn nav_identifier_tree_node() {
        let (_dir, mut buf) = rust_buffer("fn main() { helper(); }\n");
        buf.cursor.line = 0;
        buf.cursor.col = 13; // inside `helper`
        assert_eq!(buf.identifier_at_cursor().as_deref(), Some("helper"));
    }

    #[test]
    fn nav_identifier_falls_back_to_word_scan() {
        let mut buf = Buffer::empty();
        buf.text = Rope::from_str("let helper = 1;\n");
        assert!(buf.tree.is_none());
        buf.cursor.col = 4;
        assert_eq!(buf.identifier_at_cursor().as_deref(), Some("helper"));
    }

    #[test]
    fn nav_identifier_at_line_end() {
        let (_dir, mut buf) = rust_buffer("value\n");
        buf.cursor.col = 5;
        assert_eq!(buf.identifier_at_cursor().as_deref(), Some("value"));
    }

    #[test]
    fn nav_identifier_on_punctuation_is_none() {
        let (_dir, mut buf) = rust_buffer("fn main() {}\n");
        buf.cursor.col = 9; // on `(`
        assert_eq!(buf.identifier_at_cursor(), None);
        assert!(Buffer::empty().identifier_at_cursor().is_none());
    }

    #[test]
    fn nav_line_text_strips_the_newline() {
        let mut buf = Buffer::empty();
        buf.text = Rope::from_str("first\r\nsecond\r\n");
        assert_eq!(buf.line_text(0), "first");
        assert_eq!(buf.line_text(1), "second");
        assert_eq!(buf.line_text(9), "");
    }
}
