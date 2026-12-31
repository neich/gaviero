//! Turn review — the mandatory post-turn review of every file a chat turn
//! changed on disk (`gaviero_core::turn_capture`).
//!
//! The agent's edits are already on disk when this opens. There are four
//! decisions, each applied immediately: accept (`a`) or reject (`r`) the
//! selected file, accept (`A`) or reject (`R`) everything not decided yet.
//! Reject means going back to the pre-prompt version; in a file that another
//! agent or the user changed too, it takes back this agent's lines and leaves
//! theirs. The review ends when every file has a decision. A conversation with
//! a pending review cannot send its next prompt; other conversations are
//! unaffected, so the panel is a left-panel mode rather than a modal lock.
//!
//! Every core call (drift checks, reverts) runs from a handler, never from the
//! render path: render reads the panel's list state only.
//!
//! The panel is a *list*; the *reading* is the editor's. `Enter` opens the
//! selected file in the shared read-only diff tab
//! ([`super::editing::open_change_diff`]) — the whole file with its changed
//! lines highlighted, syntax highlighting and real scrolling.
//!
//! That one viewer serves every "what changed?" panel — the git panel, the
//! HISTORY panel ([`open_history_file_diff`]) and this one. None of them paints
//! a diff of its own, so there is a single diff mechanism to keep working.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Widget};

use gaviero_core::history::ChangedFile;
use gaviero_core::turn_capture::{
    BlobRef, ChangeKind, FileChange, FileDecision, PendingReview, ResolvedDecision, RevertOutcome,
    ReviewedTurn, TurnOutcome, revert_file, undo_own_lines,
};

use super::*;

/// Cursor state for the review on screen (`App::pending_turn_reviews[active]`).
#[derive(Default)]
pub(crate) struct TurnReviewView {
    pub active: usize,
    pub selected: usize,
    pub scroll_offset: usize,
    /// A reject was refused because the file changed after the turn ended;
    /// repeating the same key (`r:<file key>` or `R`) confirms overwriting.
    pub confirm_force: Option<String>,
    /// Rows above the file list as last drawn, for mouse clicks. The check's
    /// lines come and go, so they are not worked out a second time.
    pub header_rows: Option<usize>,
}

// ── Entry points ─────────────────────────────────────────────────────

pub(super) fn conv_has_pending_review(app: &App, conv_id: &str) -> bool {
    app.pending_turn_reviews
        .iter()
        .any(|r| r.set.conv_id.as_deref() == Some(conv_id))
}

/// A turn ended with changes: register its review and show it.
pub(super) fn on_turn_review_pending(
    app: &mut App,
    review: PendingReview,
    overlapped: Vec<String>,
) {
    let turn_id = review.set.turn_id.clone();
    let conv_id = review.set.conv_id.clone();
    let n = review.set.files.len();
    let outcome = review.set.outcome;
    match app
        .pending_turn_reviews
        .iter_mut()
        .find(|r| r.set.turn_id == turn_id)
    {
        Some(slot) => *slot = review,
        None => app.pending_turn_reviews.push(review),
    }
    // Overlap marks were written to the other turns' pending files; reload them.
    if !overlapped.is_empty() {
        let fresh = app.turn_capture.load_pending();
        for r in app.pending_turn_reviews.iter_mut() {
            if overlapped.contains(&r.set.turn_id)
                && let Some(updated) = fresh.iter().find(|f| f.set.turn_id == r.set.turn_id)
            {
                r.set = updated.set.clone();
            }
        }
    }

    // A prompt-queue block: its review is deferred while the queue goes on.
    let queue_pos = super::queue_run::block_position(app, &turn_id);
    if let Some(conv_id) = conv_id.as_deref()
        && let Some(idx) = app.chat_state.find_conv_idx(conv_id)
    {
        let tag = match outcome {
            TurnOutcome::Completed => "",
            TurnOutcome::Cancelled => " (turn cancelled)",
            TurnOutcome::Failed => " (turn failed)",
        };
        let s = if n == 1 { "" } else { "s" };
        let line = match queue_pos {
            Some(pos) => format!(
                "Queue item #{pos} changed {n} file{s}{tag}. Its review can wait — the queue goes \
                 on. Review the queue's blocks newest first; rejects wait until no queue item runs."
            ),
            None => format!(
                "This turn changed {n} file{s}{tag}. Review the changes (keep or revert) before \
                 sending the next prompt."
            ),
        };
        app.chat_state.add_system_message_at(idx, &line);
    }
    let index = app
        .pending_turn_reviews
        .iter()
        .position(|r| r.set.turn_id == turn_id)
        .unwrap_or(0);
    if queue_pos.is_some() {
        show_passive(app, index);
    } else {
        show(app, index);
    }
    push_review_frame(app, &turn_id, true);
    for other in &overlapped {
        push_review_frame(app, other, false);
    }
}

/// Show the pending review of `conv_id` (or the first one) in the left panel.
pub(super) fn open_for_conv(app: &mut App, conv_id: Option<&str>) {
    let index = conv_id
        .and_then(|c| {
            app.pending_turn_reviews
                .iter()
                .position(|r| r.set.conv_id.as_deref() == Some(c))
        })
        .unwrap_or(0);
    if index < app.pending_turn_reviews.len() {
        show(app, index);
    }
}

/// Show the pending review at `index` and focus it; out of range does nothing.
pub(super) fn open_at(app: &mut App, index: usize) {
    if index < app.pending_turn_reviews.len() {
        show(app, index);
    }
}

fn show(app: &mut App, index: usize) {
    if app.turn_review_view.active != index || app.left_panel != LeftPanelMode::TurnReview {
        app.turn_review_view = TurnReviewView {
            active: index,
            ..TurnReviewView::default()
        };
    }
    app.left_panel = LeftPanelMode::TurnReview;
    app.panel_visible.file_tree = true;
    app.focus = Focus::FileTree;
}

/// Put a queue block's review in the left panel without taking the keyboard:
/// the user may be typing the next queue item. A review already on screen
/// stays there; `Tab` reaches this one.
fn show_passive(app: &mut App, index: usize) {
    if app.left_panel == LeftPanelMode::TurnReview && active_review(app).is_some() {
        return;
    }
    app.turn_review_view = TurnReviewView {
        active: index,
        ..TurnReviewView::default()
    };
    app.left_panel = LeftPanelMode::TurnReview;
    app.panel_visible.file_tree = true;
}

/// Reopen reviews persisted by a previous session (crash or quit).
pub(super) fn restore_on_startup(app: &mut App) {
    app.pending_turn_reviews = app.turn_capture.load_pending();
    if !app.pending_turn_reviews.is_empty() {
        let n = app.pending_turn_reviews.len();
        app.status_message = Some((
            format!(
                "{n} turn review{} pending from a previous session",
                if n == 1 { "" } else { "s" }
            ),
            std::time::Instant::now(),
        ));
        show(app, 0);
    }
    app.turn_capture.gc_later();
}

/// Record a write the user made through the editor (save, new file) so a
/// running turn's end scan does not attribute it to the agent. Reads the
/// bytes back: `Buffer::save` may normalize line endings.
pub(super) fn note_host_write(app: &App, path: &std::path::Path) {
    let bytes = std::fs::read(path).ok();
    app.turn_capture.record_host_write(path, bytes.as_deref());
}

/// The user is about to write `path` through the editor: keep what is in it
/// now, so that a review of a turn that changed the same file can tell the two
/// apart. [`note_host_write`] follows.
pub(super) fn host_write_begins(app: &App, path: &std::path::Path) {
    app.turn_capture.host_write_begins(path);
}

/// Write the files in `folders` in which Cursor and agy read gaviero's rules
/// (`.cursor/hooks.json`, `.agents/*.json`), where they are not up to date, and
/// record what changed as gaviero's own. Returns the changed files.
pub(crate) fn write_hook_files(
    turns: &gaviero_core::turn_capture::TurnCapture,
    folders: &[std::path::PathBuf],
    (cursor, agy): (bool, bool),
) -> Vec<std::path::PathBuf> {
    use gaviero_core::agent_guard::{agy::ensure_agy_files, cursor::ensure_cursor_hooks};
    let cli = gaviero_core::mcp::resolver::resolve_cli_binary();
    let mut changed = Vec::new();
    for folder in folders {
        if cursor {
            match ensure_cursor_hooks(folder, &cli) {
                Ok(path) => changed.extend(path),
                Err(e) => tracing::warn!(error = %e, "could not write .cursor/hooks.json"),
            }
        }
        if agy {
            match ensure_agy_files(folder, &cli) {
                Ok(paths) => changed.extend(paths),
                Err(e) => tracing::warn!(error = %e, "could not write .agents/hooks.json"),
            }
        }
    }
    changed.iter().for_each(|path| turns.record_host_state(path));
    changed
}

// ── Helpers ──────────────────────────────────────────────────────────

fn active_review(app: &App) -> Option<&PendingReview> {
    app.pending_turn_reviews.get(app.turn_review_view.active)
}

fn selected_change(app: &App) -> Option<&FileChange> {
    active_review(app).and_then(|r| r.set.files.get(app.turn_review_view.selected))
}

/// One row of the review list. Files are always grouped under a header per
/// workspace folder (`FileChange::root`), so a multi-folder workspace never
/// shows two folders' `src/main.rs` as indistinguishable rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListRow {
    /// A folder header: the first file of the group and the group's size.
    Folder { first: usize, count: usize },
    /// A file, as its index into `set.files`.
    File(usize),
}

/// The list as drawn: folders in order of first appearance, each file under
/// its folder in the change set's own order. Selection, `j`/`k`, the
/// next-undecided jump and mouse clicks all follow this order.
fn list_rows(review: &PendingReview) -> Vec<ListRow> {
    let mut groups: Vec<(&std::path::Path, Vec<usize>)> = Vec::new();
    for (i, c) in review.set.files.iter().enumerate() {
        match groups.iter_mut().find(|(root, _)| *root == c.root.as_path()) {
            Some((_, files)) => files.push(i),
            None => groups.push((c.root.as_path(), vec![i])),
        }
    }
    let mut rows = Vec::with_capacity(review.set.files.len() + groups.len());
    for (_, files) in groups {
        rows.push(ListRow::Folder {
            first: files[0],
            count: files.len(),
        });
        rows.extend(files.into_iter().map(ListRow::File));
    }
    rows
}

/// File indices in list order.
fn file_order(review: &PendingReview) -> Vec<usize> {
    list_rows(review)
        .into_iter()
        .filter_map(|row| match row {
            ListRow::File(i) => Some(i),
            ListRow::Folder { .. } => None,
        })
        .collect()
}

/// A folder header's label: the workspace folder's display name, else the
/// root's directory name.
fn folder_label(app: &App, root: &std::path::Path) -> String {
    app.workspace
        .folders()
        .iter()
        .find(|f| f.path == root)
        .map(|f| f.display_name().to_string())
        .filter(|name| !name.is_empty())
        .or_else(|| root.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| root.display().to_string())
}

/// Every folder of `review` with a label unique within it: the folder's
/// [`folder_label`], or its full path when two folders share that label. The
/// TUI headers and the phone's `TurnReviewFile.folder` both use it, and a
/// phone action names its file by `(folder, path)`.
fn folder_labels(app: &App, review: &PendingReview) -> Vec<(std::path::PathBuf, String)> {
    let mut labels: Vec<(std::path::PathBuf, String)> = Vec::new();
    for c in &review.set.files {
        if !labels.iter().any(|(root, _)| *root == c.root) {
            labels.push((c.root.clone(), folder_label(app, &c.root)));
        }
    }
    let shared: Vec<String> = labels
        .iter()
        .filter(|(_, l)| labels.iter().filter(|(_, o)| o == l).count() > 1)
        .map(|(_, l)| l.clone())
        .collect();
    for (root, label) in &mut labels {
        if shared.contains(label) {
            *label = root.display().to_string();
        }
    }
    labels
}

fn label_of<'a>(labels: &'a [(std::path::PathBuf, String)], root: &std::path::Path) -> &'a str {
    labels
        .iter()
        .find(|(r, _)| r == root)
        .map(|(_, l)| l.as_str())
        .unwrap_or_default()
}

/// Move the selection one file along the list order, stopping at the ends.
fn move_selection(app: &mut App, forward: bool) {
    let Some(review) = active_review(app) else {
        return;
    };
    let order = file_order(review);
    let Some(pos) = order.iter().position(|&i| i == app.turn_review_view.selected) else {
        if let Some(&first) = order.first() {
            app.turn_review_view.selected = first;
        }
        return;
    };
    let next = if forward {
        order.get(pos + 1)
    } else {
        pos.checked_sub(1).and_then(|p| order.get(p))
    };
    if let Some(&i) = next {
        app.turn_review_view.selected = i;
    }
}

/// The decision taken on a file, or `None` while it is still undecided.
/// `Keep` = accepted; `Revert` = rejected (already applied on disk).
fn decided<'a>(review: &'a PendingReview, change: &FileChange) -> Option<&'a FileDecision> {
    review.decisions.get(&change.key())
}

/// Record a decision in memory only. Every action ends in
/// [`advance_or_finish`] (or an explicit [`persist`]), which saves once — a
/// bulk `A` / `R` over hundreds of files must not save per file.
fn record_decision(app: &mut App, key: String, decision: FileDecision) {
    let view_active = app.turn_review_view.active;
    if let Some(review) = app.pending_turn_reviews.get_mut(view_active) {
        review.decisions.insert(key, decision);
    }
}

/// Save decisions so a crash keeps them (off the event loop, ordered with
/// the archive), and mirror them to the phone.
fn persist(app: &mut App) {
    let Some(review) = active_review(app).cloned() else {
        return;
    };
    push_review_frame(app, &review.set.turn_id, false);
    app.turn_capture.save_pending_later(review);
}

// ── Actions ──────────────────────────────────────────────────────────

/// Keys while the TURN REVIEW list has focus. Returns true when consumed.
pub(super) fn handle_turn_review_action(app: &mut App, action: &Action) -> bool {
    if active_review(app).is_none() {
        app.left_panel = LeftPanelMode::FileTree;
        return false;
    }
    // The "changed since the turn" confirmation survives only a repeat of
    // the key that raised it.
    let armed_before = app.turn_review_view.confirm_force.clone();
    let consumed = match action {
        Action::CursorDown | Action::InsertChar('j') => {
            move_selection(app, true);
            true
        }
        Action::CursorUp | Action::InsertChar('k') => {
            move_selection(app, false);
            true
        }
        // The whole file with its changes highlighted, in the editor's diff tab
        // — the same viewer the git panel and the history panel open. Reading a
        // file is therefore the editor's job, and the panel has no diff keys of
        // its own: `j`/`k`/`↑`/`↓` move the list, `PgUp`/`PgDn`/`J`/`K` are
        // free, and the diff tab scrolls with the editor's own keys.
        Action::Enter => {
            open_selected_change(app);
            true
        }
        // The four decisions. Each takes effect immediately.
        Action::InsertChar('a') => {
            accept_selected(app);
            true
        }
        Action::InsertChar('r') => {
            reject_selected(app);
            true
        }
        Action::InsertChar('A') => {
            let _ = decide_rest(app, false, true);
            true
        }
        Action::InsertChar('R') => {
            let _ = decide_rest(app, true, true);
            true
        }
        // The failed check's output goes into the chat box, unsent.
        Action::InsertChar('f') if super::turn_check::in_active_review(app) => {
            let said = match super::turn_check::put_failure_in_chat(app) {
                Ok(()) => "The check's output is in the chat box — finish this review, then \
                           Enter there sends it"
                    .to_string(),
                Err(why) => why,
            };
            status(app, said);
            true
        }
        Action::CycleTabForward | Action::Tab => {
            let n = app.pending_turn_reviews.len();
            if n > 1 {
                let next = (app.turn_review_view.active + 1) % n;
                show(app, next);
            }
            true
        }
        _ => false,
    };
    if consumed && app.turn_review_view.confirm_force == armed_before {
        // Nothing (re-)armed it this time: any other key cancels.
        app.turn_review_view.confirm_force = None;
    }
    consumed
}

/// Why a reject did not happen.
enum RejectError {
    /// The file changed after the turn ended; reverting would overwrite it.
    Drifted,
    /// The pre-turn content was not stored (or the revert failed).
    Refused(String),
    /// Not now ([`reject_blocked`]): the file stays undecided and the reason
    /// says when it can be rejected.
    Blocked(String),
}

/// Why rejecting `change` of the active review has to wait, if it does.
///
/// Reviews of prompt-queue blocks are deferred, so several reviews of the
/// same conversation can be open at once, each turn stacked on the one
/// before. Two rules keep a reject from destroying other work:
/// - **Not while a queue item runs.** A reject writes the file, possibly
///   under the agent that is working; keeping writes nothing and is allowed.
/// - **Newest first.** When a later open review of the same conversation
///   changed the same file and has not decided it, that one goes first:
///   rejecting it there restores this turn's version, after which this
///   reject restores the file exactly. (If the later review kept it, this
///   reject leaves the later turn's lines, or asks before it overwrites them.)
fn reject_blocked(app: &App, change: &FileChange) -> Option<String> {
    let review = active_review(app)?;
    if super::queue_run::is_queue_turn(app, &review.set.turn_id)
        && super::queue_run::item_running(app)
    {
        return Some(
            "a queue item is running — reject when the queue is idle (keeping works now)".into(),
        );
    }
    let conv = review.set.conv_id.as_deref()?;
    let key = change.key();
    let own = app.turn_review_view.active;
    // Later = ended later; the list is oldest first, so it breaks a tie.
    let later = app
        .pending_turn_reviews
        .iter()
        .enumerate()
        .find(|(i, r)| {
            r.set.turn_id != review.set.turn_id
                && r.set.conv_id.as_deref() == Some(conv)
                && (r.set.ended_at_ms, *i) > (review.set.ended_at_ms, own)
                && r.set.files.iter().any(|c| c.key() == key)
                && !r.decisions.contains_key(&key)
        })
        .map(|(_, r)| r)?;
    let place = match super::queue_run::block_position(app, &later.set.turn_id) {
        Some(pos) => format!("queue item #{pos}'s review"),
        None => "its later review".to_string(),
    };
    Some(format!(
        "a later turn changed it too — decide it in {place} first (Tab)"
    ))
}

fn status(app: &mut App, msg: impl Into<String>) {
    app.status_message = Some((msg.into(), std::time::Instant::now()));
}

/// A reject that was done.
struct Rejected {
    path: std::path::PathBuf,
    /// Set when the file still has changes that were not this turn's.
    kept_others: bool,
}

/// What the status line says of rejects that left changes by others in `files`.
fn kept_others_note(files: &str) -> String {
    format!("{files}: this agent's changes undone, the other changes kept")
}

/// Go back to the pre-prompt version of file `idx` of the active review, now.
fn reject_file(app: &mut App, idx: usize, force: bool) -> Result<Rejected, RejectError> {
    let rejected = revert_one(app, idx, force)?;
    sync_editor(app, std::iter::once(rejected.path.as_path()));
    Ok(rejected)
}

/// Revert file `idx` and record the decision; the caller syncs the editor
/// (once, for a bulk reject). Changes that others made to the file stay. Only
/// `force` gives up the ones made after the turn.
fn revert_one(app: &mut App, idx: usize, force: bool) -> Result<Rejected, RejectError> {
    let Some(change) = active_review(app)
        .and_then(|r| r.set.files.get(idx))
        .cloned()
    else {
        return Err(RejectError::Refused("no such file".into()));
    };
    if let Some(why) = reject_blocked(app, &change) {
        return Err(RejectError::Blocked(why));
    }
    let mut kept_others = !change.shared_with.is_empty();
    let mut outcome = revert_file(&app.turn_capture, &change, force);
    if matches!(outcome, Ok(RevertOutcome::Drifted)) {
        kept_others = true;
        outcome = match undo_own_lines(&app.turn_capture, &change) {
            Ok(RevertOutcome::Entangled(_)) => Ok(RevertOutcome::Drifted),
            outcome => outcome,
        };
    }
    match outcome {
        Ok(RevertOutcome::Reverted | RevertOutcome::AlreadyAtBefore) => {
            record_decision(app, change.key(), FileDecision::Revert);
            Ok(Rejected { path: change.path, kept_others })
        }
        Ok(RevertOutcome::Drifted) => Err(RejectError::Drifted),
        Ok(RevertOutcome::NotRevertible(why)) => Err(RejectError::Refused(why)),
        Ok(RevertOutcome::Entangled(e)) => Err(RejectError::Refused(format!(
            "{e}. Accept it, or change the file by hand and then accept it"
        ))),
        Err(e) => Err(RejectError::Refused(format!("{e:#}"))),
    }
}

fn sync_editor<'a>(app: &mut App, paths: impl IntoIterator<Item = &'a std::path::Path>) {
    super::agent_writes::reconcile_agent_writes(
        app,
        paths,
        super::agent_writes::WriteOrigin::AgentTurn {
            source: "turn review",
        },
    );
}

/// Keep file `idx` and bring an open buffer of it up to the agent's version.
fn accept_file(app: &mut App, idx: usize) {
    if let Some(path) = keep_one(app, idx) {
        sync_accepted(app, std::iter::once(path.as_path()));
    }
}

/// Record a keep for file `idx`. Returns its path; the caller syncs the
/// editor (once, for a bulk accept).
fn keep_one(app: &mut App, idx: usize) -> Option<std::path::PathBuf> {
    let (key, path) = active_review(app)
        .and_then(|r| r.set.files.get(idx))
        .map(|c| (c.key(), c.path.clone()))?;
    record_decision(app, key, FileDecision::Keep);
    Some(path)
}

/// An accepted file is already on disk, and the file watcher has usually put
/// an open buffer in step with it. The review does not count on that: it knows
/// exactly which files the turn changed, so accepting syncs them itself (a
/// buffer with unsaved edits gets the DISK CONFLICT question).
fn sync_accepted<'a>(app: &mut App, paths: impl IntoIterator<Item = &'a std::path::Path>) {
    super::agent_writes::reconcile_agent_writes(
        app,
        paths,
        super::agent_writes::WriteOrigin::AcceptedTurn,
    );
}

/// A decision is final once taken: a reject is already on disk, so flipping
/// it to accept would only relabel it. Returns the label when decided.
fn already_decided(app: &App, idx: usize) -> Option<&'static str> {
    let review = active_review(app)?;
    match decided(review, review.set.files.get(idx)?)? {
        FileDecision::Keep => Some("accepted"),
        _ => Some("rejected"),
    }
}

/// `a`: keep the agent's version of the selected file.
fn accept_selected(app: &mut App) {
    let idx = app.turn_review_view.selected;
    if let Some(label) = already_decided(app, idx) {
        status(app, format!("Already {label}"));
        return;
    }
    accept_file(app, idx);
    advance_or_finish(app);
}

/// `r`: go back to the selected file's pre-prompt version. When it changed
/// after the turn and those changes cannot stay, a second `r` overwrites them.
fn reject_selected(app: &mut App) {
    let idx = app.turn_review_view.selected;
    if let Some(label) = already_decided(app, idx) {
        status(app, format!("Already {label}"));
        return;
    }
    let Some((key, rel)) = selected_change(app).map(|c| (c.key(), c.rel.clone())) else {
        return;
    };
    let token = format!("r:{key}");
    let force = app.turn_review_view.confirm_force.as_deref() == Some(token.as_str());
    app.turn_review_view.confirm_force = None;
    match reject_file(app, idx, force) {
        Ok(rejected) => {
            advance_or_finish(app);
            if rejected.kept_others {
                status(app, kept_others_note(&rel));
            }
        }
        Err(RejectError::Drifted) => {
            app.turn_review_view.confirm_force = Some(token);
            status(
                app,
                format!(
                    "⚠ {rel} changed after the turn ended — press r again to reject anyway \
                     (overwrites those changes)"
                ),
            );
        }
        Err(RejectError::Refused(why)) => status(app, format!("{rel}: cannot reject — {why}")),
        Err(RejectError::Blocked(why)) => status(app, format!("{rel}: not rejected — {why}")),
    }
}

/// `A` / `R`: accept or reject every file not decided yet, and end the
/// review. Files that cannot be rejected are reported and stay undecided, so
/// the review stays open on them. A file changed after the turn needs a
/// second `R` on the desktop (`interactive`); remotely it is an error.
fn decide_rest(app: &mut App, reject: bool, interactive: bool) -> Result<(), String> {
    let Some(review) = active_review(app) else {
        return Ok(());
    };
    let undecided: Vec<usize> = review
        .set
        .files
        .iter()
        .enumerate()
        .filter(|(_, c)| decided(review, c).is_none())
        .map(|(i, _)| i)
        .collect();
    if !reject {
        let kept: Vec<std::path::PathBuf> = undecided
            .into_iter()
            .filter_map(|idx| keep_one(app, idx))
            .collect();
        sync_accepted(app, kept.iter().map(std::path::PathBuf::as_path));
        advance_or_finish(app);
        return Ok(());
    }

    let force = interactive && app.turn_review_view.confirm_force.as_deref() == Some("R");
    app.turn_review_view.confirm_force = None;
    let mut reverted = Vec::new();
    let mut kept_others = Vec::new();
    let mut drifted = Vec::new();
    let mut refused = Vec::new();
    let mut blocked: Vec<(String, String)> = Vec::new();
    for idx in undecided {
        let rel = active_review(app)
            .map(|r| r.set.files[idx].rel.clone())
            .unwrap_or_default();
        match revert_one(app, idx, force) {
            Ok(rejected) => {
                reverted.push(rejected.path);
                if rejected.kept_others {
                    kept_others.push(rel);
                }
            }
            Err(RejectError::Drifted) => drifted.push(rel),
            Err(RejectError::Refused(why)) => refused.push(format!("{rel} ({why})")),
            Err(RejectError::Blocked(why)) => blocked.push((rel, why)),
        }
    }
    sync_editor(app, reverted.iter().map(std::path::PathBuf::as_path));
    if let Some((_, why)) = blocked.first() {
        // The files that could be rejected are; the blocked ones stay
        // undecided, so the review stays open on them.
        let names: Vec<&str> = blocked.iter().map(|(rel, _)| rel.as_str()).collect();
        let msg = format!("Not rejected: {} — {why}", names.join(", "));
        advance_or_finish(app);
        if !interactive {
            return Err(msg);
        }
        status(app, msg);
        return Ok(());
    }
    if !drifted.is_empty() {
        // The other rejects are already on disk; keep their decisions.
        persist(app);
        let names = drifted.join(", ");
        if !interactive {
            return Err(format!(
                "{names} changed after the turn ended; reject on the desktop"
            ));
        }
        app.turn_review_view.confirm_force = Some("R".into());
        status(
            app,
            format!(
                "⚠ {names} changed after the turn ended — press R again to reject anyway \
                 (overwrites those changes)"
            ),
        );
        return Ok(());
    }
    let refused_msg = (!refused.is_empty()).then(|| {
        format!(
            "Cannot reject {} — accept them to finish",
            refused.join(", ")
        )
    });
    if let Some(msg) = &refused_msg {
        status(app, msg.clone());
    }
    advance_or_finish(app);
    match refused_msg {
        Some(msg) if !interactive => return Err(msg),
        None if !kept_others.is_empty() => {
            status(app, kept_others_note(&kept_others.join(", ")));
        }
        _ => {}
    }
    Ok(())
}

/// Move the selection to the next undecided file (saving the decisions so
/// far), or end the review when every file has a decision.
fn advance_or_finish(app: &mut App) {
    let Some(review) = active_review(app) else {
        return;
    };
    // In list order, so the jump stays within the folder group on screen.
    let order = file_order(review);
    let n = order.len();
    let start = order
        .iter()
        .position(|&i| i == app.turn_review_view.selected)
        .unwrap_or(0);
    let next = (1..=n)
        .map(|step| order[(start + step) % n])
        .find(|&i| decided(review, &review.set.files[i]).is_none());
    match next {
        Some(i) => {
            app.turn_review_view.selected = i;
            persist(app);
        }
        None => finish(app),
    }
}

/// Every file is decided (and rejections are already on disk): archive the
/// review, record it, and unblock the conversation.
fn finish(app: &mut App) {
    let active = app.turn_review_view.active;
    let Some(review) = app.pending_turn_reviews.get(active).cloned() else {
        return;
    };
    let resolved = review
        .set
        .files
        .iter()
        .map(|c| {
            let result = match decided(&review, c) {
                Some(FileDecision::Revert) => ResolvedDecision::Reverted,
                _ => ResolvedDecision::Kept,
            };
            (c.key(), result)
        })
        .collect();
    let reviewed = ReviewedTurn {
        set: review.set,
        resolved,
    };
    app.pending_turn_reviews.remove(active);
    app.turn_review_view = TurnReviewView::default();

    record_history(app, &reviewed);
    record_outcome(app, &reviewed);
    let resolved = report(app, &reviewed);
    // Writing the archive and collecting unreferenced blobs walks the whole
    // store: never on the event loop.
    app.turn_capture.archive_later(reviewed);
    app.remote
        .push_frame(gaviero_remote::envelope::ServerFrame::TurnReviewResolved(
            resolved,
        ));
    app.remote.bump_global();

    if app.pending_turn_reviews.is_empty() {
        app.left_panel = LeftPanelMode::FileTree;
    } else {
        show(app, 0);
    }
}

fn record_history(app: &App, reviewed: &ReviewedTurn) {
    use gaviero_core::history::{HistoryKind, ReviewDecision, TurnReview};
    let decisions = reviewed
        .set
        .files
        .iter()
        .map(|c| {
            let (result, detail) = match reviewed.resolved.get(&c.key()) {
                Some(ResolvedDecision::Kept) | None => ("kept", None),
                Some(ResolvedDecision::Reverted) => ("reverted", None),
                Some(ResolvedDecision::RevertedHunks(n)) => {
                    ("reverted_hunks", Some(format!("{n} hunk(s)")))
                }
                Some(ResolvedDecision::Failed(why)) => ("failed", Some(why.clone())),
            };
            ReviewDecision {
                path: c.rel.clone(),
                result: result.to_string(),
                detail,
            }
        })
        .collect();
    app.history.push_after_turn(
        reviewed.set.conv_id.as_deref(),
        &reviewed.set.turn_id,
        HistoryKind::TurnReview(TurnReview { decisions }),
    );
}

/// `(kept, reverted)` file counts for the turn's outcome label. Counts the
/// user's intent: `Failed` is a revert that could not be applied and
/// `RevertedHunks` a partial revert; both mean the user rejected the
/// change. `finish` itself only produces `Kept` / `Reverted` today.
fn review_counts(resolved: &std::collections::BTreeMap<String, ResolvedDecision>) -> (u32, u32) {
    let mut kept = 0;
    let mut reverted = 0;
    for decision in resolved.values() {
        match decision {
            ResolvedDecision::Kept => kept += 1,
            ResolvedDecision::Reverted
            | ResolvedDecision::RevertedHunks(_)
            | ResolvedDecision::Failed(_) => reverted += 1,
        }
    }
    (kept, reverted)
}

/// Label the turn's outcome in memory (`turn_outcomes`) from its review.
fn record_outcome(app: &App, reviewed: &ReviewedTurn) {
    use gaviero_core::memory::{OutcomeLabel, OutcomeOrigin, OutcomeReview};
    let (Some(writer), Some(conv)) = (&app.memory_writer, reviewed.set.conv_id.as_deref()) else {
        return;
    };
    let (kept, reverted) = review_counts(&reviewed.resolved);
    let _ = writer.outcome_label(OutcomeLabel::review(
        OutcomeOrigin::Chat,
        conv,
        &reviewed.set.turn_id,
        OutcomeReview::from_counts(kept, reverted),
        Some(kept),
        Some(reverted),
    ));
}

fn report(app: &mut App, reviewed: &ReviewedTurn) -> gaviero_remote::envelope::TurnReviewResolved {
    let mut kept = 0;
    let mut reverted = 0;
    let mut failed: Vec<String> = Vec::new();
    let mut touched: Vec<std::path::PathBuf> = Vec::new();
    for c in &reviewed.set.files {
        match reviewed.resolved.get(&c.key()) {
            Some(ResolvedDecision::Reverted | ResolvedDecision::RevertedHunks(_)) => {
                reverted += 1;
                touched.push(c.path.clone());
            }
            Some(ResolvedDecision::Failed(why)) => failed.push(format!("{}: {why}", c.rel)),
            _ => kept += 1,
        }
    }
    if !touched.is_empty() {
        super::agent_writes::reconcile_agent_writes(
            app,
            touched.iter().map(std::path::PathBuf::as_path),
            super::agent_writes::WriteOrigin::AgentTurn {
                source: "turn review",
            },
        );
    }
    let mut msg = format!("Turn review finalized — {kept} kept, {reverted} reverted");
    if !failed.is_empty() {
        msg.push_str(&format!(
            ", {} failed:\n{}",
            failed.len(),
            failed.join("\n")
        ));
    }
    if let Some(conv_id) = reviewed.set.conv_id.as_deref()
        && let Some(idx) = app.chat_state.find_conv_idx(conv_id)
    {
        app.chat_state.add_system_message_at(idx, &msg);
    }
    app.status_message = Some((
        msg.lines().next().unwrap_or_default().to_string(),
        std::time::Instant::now(),
    ));
    gaviero_remote::envelope::TurnReviewResolved {
        turn_id: reviewed.set.turn_id.clone(),
        conv_id: reviewed.set.conv_id.clone(),
        kept,
        reverted,
        failed,
    }
}

// ── Quick recovery (HISTORY → FILES, `u`) ────────────────────────────

/// Take a *reviewed* turn back to its pre-prompt state. Only the last
/// [`RETAINED_TURNS`](gaviero_core::turn_capture::RETAINED_TURNS) turns, plus
/// the blocks of listed prompt-queue items, keep their contents. The first
/// call arms, a second within 5 s runs; a file changed since (a later turn,
/// the user) is skipped, never overwritten.
pub(super) fn undo_reviewed_turn(app: &mut App, turn_id: &str) -> String {
    use gaviero_core::turn_capture::{RETAINED_TURNS, RevertOutcome, revert_file};

    if app
        .pending_turn_reviews
        .iter()
        .any(|r| r.set.turn_id == turn_id)
    {
        return "This turn's review is still pending — decide there (TURN REVIEW panel)".into();
    }
    // The archive of a just-finished review may still be queued.
    app.turn_capture.flush();
    let Some(mut reviewed) = app
        .turn_capture
        .recent_reviewed()
        .into_iter()
        .find(|r| r.set.turn_id == turn_id)
    else {
        return format!(
            "No stored contents for this turn — only the last {RETAINED_TURNS} reviewed turns \
             can be undone"
        );
    };
    let armed = app
        .history_undo_armed
        .take()
        .is_some_and(|(id, at)| id == turn_id && at.elapsed().as_secs() < 5);
    if !armed {
        app.history_undo_armed = Some((turn_id.to_string(), std::time::Instant::now()));
        return format!(
            "Press u again to restore {} file(s) of this turn to their pre-prompt versions",
            reviewed.set.files.len()
        );
    }

    let mut restored = Vec::new();
    let mut skipped = Vec::new();
    for c in &reviewed.set.files {
        match revert_file(&app.turn_capture, c, false) {
            Ok(RevertOutcome::Reverted) => {
                restored.push(c.path.clone());
                reviewed.resolved.insert(c.key(), ResolvedDecision::Reverted);
            }
            Ok(RevertOutcome::AlreadyAtBefore) => {}
            Ok(RevertOutcome::Drifted) => skipped.push(format!("{} (changed since)", c.rel)),
            Ok(RevertOutcome::NotRevertible(why)) => skipped.push(format!("{} ({why})", c.rel)),
            Ok(RevertOutcome::Entangled(e)) => skipped.push(format!("{} ({e})", c.rel)),
            Err(e) => skipped.push(format!("{} ({e:#})", c.rel)),
        }
    }
    if !restored.is_empty() {
        super::agent_writes::reconcile_agent_writes(
            app,
            restored.iter().map(std::path::PathBuf::as_path),
            super::agent_writes::WriteOrigin::AgentTurn {
                source: "turn undo",
            },
        );
        // A second review record: readers take the last decision per file.
        record_history(app, &reviewed);
        if let (Some(writer), Some(conv)) = (&app.memory_writer, reviewed.set.conv_id.as_deref()) {
            use gaviero_core::memory::{OutcomeLabel, OutcomeOrigin, OutcomeReview};
            let _ = writer.outcome_label(OutcomeLabel::review(
                OutcomeOrigin::Chat,
                conv,
                &reviewed.set.turn_id,
                OutcomeReview::Undone,
                None,
                None,
            ));
        }
    }
    let mut msg = format!("Undid turn: {} file(s) restored", restored.len());
    if !skipped.is_empty() {
        msg.push_str(&format!(", skipped: {}", skipped.join("; ")));
    }
    msg
}

// ── History panel: whole-file diff ───────────────────────────────────

/// `Enter` on a file in the HISTORY panel's FILES section: read both sides back
/// from the turn-capture blob store and open them as a read-only **diff tab**.
///
/// The viewer is [`crate::app::editing::open_diff_view`] — the one the git panel
/// already uses: a regular editor buffer holding the file with its hunks, with
/// tree-sitter syntax highlighting, line-number gutter, `+`/`-` row tints,
/// wrapping, fold suppression and the editor's own scrolling. The history panel
/// contributes no rendering of its own, so the app keeps one whole-file diff
/// viewer rather than two that would drift apart.
///
/// Handler-only, so the panel's render stays pure. The workspace's current copy
/// is never read: the log keeps hashes only, and content the store has already
/// reclaimed is reported as such rather than approximated from what is on disk
/// now. Which sides have text at all is core's rule
/// ([`gaviero_core::turn_capture::file_texts`]), shared with the turn-review
/// preview, so both callers agree on what "no diff" means.
pub(super) fn open_history_file_diff(app: &mut App) {
    let Some(file) = app.history_panel.selected_file().cloned() else {
        return;
    };
    match super::editing::open_change_diff(app, &recorded_change(app, &file)) {
        Ok(()) => status(
            app,
            format!(
                "{} — {} · diff of the turn's version",
                file.path, file.change
            ),
        ),
        // Same message the turn review shows for the same file.
        Err(why) => status(app, why),
    }
}

/// A history record's [`ChangedFile`] as the `FileChange` core's diff path
/// takes, so the history panel reaches the shared viewer through exactly the
/// type the turn review already holds.
///
/// A record keeps hashes only, so the two sides are named from them; the
/// absolute path comes from the workspace root the record was written relative
/// to. A record stores no binary flag, and core decides that from the bytes.
fn recorded_change(app: &App, file: &ChangedFile) -> FileChange {
    FileChange {
        path: workspace_path(app, &file.path),
        root: app.graph_workspace_root.clone().unwrap_or_default(),
        rel: file.path.clone(),
        kind: match file.change.as_str() {
            "added" => ChangeKind::Added,
            "deleted" => ChangeKind::Deleted,
            _ => ChangeKind::Modified,
        },
        before: file.before_sha256.as_deref().map(recorded_blob),
        after: file.after_sha256.as_deref().map(recorded_blob),
        revertible: file.revertible,
        binary: false,
        overlap_with: file.overlap_with.clone(),
        maybe_from: file.maybe_from.clone(),
        shared_with: Vec::new(),
        steps: Vec::new(),
        place: None,
        only_copy_of: None,
    }
}

/// Open the file selected in the active review in the editor's diff tab — the
/// same viewer `Enter` opens from the history panel's FILES list.
pub(super) fn open_selected_change(app: &mut App) {
    let Some(change) = selected_change(app).cloned() else {
        return;
    };
    match super::editing::open_change_diff(app, &change) {
        Ok(()) if super::editing::active_labelled_diff(app) => status(
            app,
            format!(
                "{} — also changed by {} · m: only this agent's changes",
                change.rel,
                change.shared_with.join(", ")
            ),
        ),
        Ok(()) => status(app, format!("{} — diff of the turn's version", change.rel)),
        Err(why) => status(app, why),
    }
}

/// A history record's root-relative, `/`-separated `path` as an absolute one.
///
/// The tab title, the language lookup (by extension) and the tab-reuse identity
/// all key off the path, so it has to be the real file's path and not the
/// record's spelling. Falls back to the record's own path when the workspace has
/// no root, which is what a bare `App::default()`-style test sees.
fn workspace_path(app: &App, rel: &str) -> std::path::PathBuf {
    let Some(root) = app.graph_workspace_root.as_deref() else {
        return std::path::PathBuf::from(rel);
    };
    // `Path::join` accepts `/` on every platform, but a record written on
    // Windows can carry a drive-relative prefix; rebuilding segment by segment
    // keeps the result under `root` either way.
    rel.split('/')
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .fold(root.to_path_buf(), |p, seg| p.join(seg))
}

/// A hash the history record kept, as the blob reference core's diff path wants.
fn recorded_blob(sha256: &str) -> BlobRef {
    BlobRef {
        sha256: Some(sha256.to_string()),
        size: 0,
        stored: true,
        mode: None,
    }
}

// ── Remote projection ────────────────────────────────────────────────

pub(crate) fn review_dto(app: &App, review: &PendingReview) -> gaviero_remote::dto::TurnReview {
    use gaviero_remote::dto as rdto;
    let labels = folder_labels(app, review);
    rdto::TurnReview {
        turn_id: review.set.turn_id.clone(),
        conv_id: review.set.conv_id.clone(),
        outcome: match review.set.outcome {
            TurnOutcome::Completed => rdto::TurnOutcome::Completed,
            TurnOutcome::Cancelled => rdto::TurnOutcome::Cancelled,
            TurnOutcome::Failed => rdto::TurnOutcome::Failed,
        },
        files: review
            .set
            .files
            .iter()
            .map(|c| rdto::TurnReviewFile {
                path: c.rel.clone(),
                // Always sent, so the phone groups like the desktop list.
                folder: Some(label_of(&labels, &c.root).to_string()),
                change: match c.kind {
                    ChangeKind::Added => rdto::TurnFileChange::Added,
                    ChangeKind::Modified => rdto::TurnFileChange::Modified,
                    ChangeKind::Deleted => rdto::TurnFileChange::Deleted,
                },
                decision: match decided(review, c) {
                    None => rdto::TurnFileDecision::Pending,
                    Some(FileDecision::Keep) => rdto::TurnFileDecision::Keep,
                    Some(FileDecision::Revert) => rdto::TurnFileDecision::Revert,
                    Some(FileDecision::RevertHunks(_)) => rdto::TurnFileDecision::RevertHunks,
                },
                revertible: c.revertible,
                binary: c.binary,
                overlap_with: c.overlap_with.clone(),
            })
            .collect(),
        warnings: review.set.warnings.clone(),
    }
}

/// Every pending review, for `snapshot.open_turn_reviews`.
pub(crate) fn open_reviews_dto(app: &App) -> Vec<gaviero_remote::dto::TurnReview> {
    app.pending_turn_reviews
        .iter()
        .map(|r| review_dto(app, r))
        .collect()
}

fn push_review_frame(app: &mut App, turn_id: &str, created: bool) {
    use gaviero_remote::envelope::{ServerFrame, TurnReviewEvent};
    let Some(review) = app
        .pending_turn_reviews
        .iter()
        .find(|r| r.set.turn_id == turn_id)
    else {
        return;
    };
    let event = TurnReviewEvent {
        review: review_dto(app, review),
    };
    app.remote.push_frame(if created {
        ServerFrame::TurnReviewPending(event)
    } else {
        ServerFrame::TurnReviewUpdated(event)
    });
    app.remote.bump_global();
}

// ── Remote (phone) actions ───────────────────────────────────────────

/// Apply a decision sent by the remote client: the same four decisions as
/// the desktop (`keep_file` = accept, `revert_file` = reject, `keep_all` /
/// `revert_all` = accept / reject the rest). `finalize` (kept for 1.2
/// clients) accepts the rest. The phone never overwrites a file changed
/// after the turn — that confirmation is desktop-only.
pub(crate) fn apply_remote_action(
    app: &mut App,
    turn_id: &str,
    action: &str,
    path: Option<&str>,
    folder: Option<&str>,
) -> Result<(), String> {
    let Some(index) = app
        .pending_turn_reviews
        .iter()
        .position(|r| r.set.turn_id == turn_id)
    else {
        return Err("unknown turn review".to_string());
    };
    if app.turn_review_view.active != index {
        app.turn_review_view = TurnReviewView {
            active: index,
            ..TurnReviewView::default()
        };
    }
    // `(folder, path)` names one file when two folders change the same path;
    // a client that sent no folder (before 1.5) gets the first match.
    let file_idx = |app: &App, rel: &str| -> Result<usize, String> {
        let review = &app.pending_turn_reviews[index];
        let labels = folder_labels(app, review);
        review
            .set
            .files
            .iter()
            .position(|c| {
                (c.rel == rel || c.key() == rel)
                    && folder.is_none_or(|f| label_of(&labels, &c.root) == f)
            })
            .ok_or_else(|| match folder {
                Some(f) => format!("{f}/{rel} is not part of this turn"),
                None => format!("{rel} is not part of this turn"),
            })
    };
    match action {
        "keep_file" | "revert_file" => {
            let idx = file_idx(app, path.ok_or("path required")?)?;
            if let Some(label) = already_decided(app, idx) {
                // Absolute actions: repeating the same decision is a no-op.
                let same = (action == "keep_file") == (label == "accepted");
                return if same {
                    Ok(())
                } else {
                    Err(format!("already {label}"))
                };
            }
        }
        _ => {}
    }
    match action {
        "keep_file" => {
            let idx = file_idx(app, path.ok_or("path required")?)?;
            app.turn_review_view.selected = idx;
            accept_file(app, idx);
            advance_or_finish(app);
        }
        "revert_file" => {
            let idx = file_idx(app, path.ok_or("path required")?)?;
            app.turn_review_view.selected = idx;
            match reject_file(app, idx, false) {
                Ok(_) => advance_or_finish(app),
                Err(RejectError::Drifted) => {
                    return Err(
                        "the file changed after the turn ended; reject it on the desktop".into(),
                    );
                }
                Err(RejectError::Refused(why) | RejectError::Blocked(why)) => return Err(why),
            }
        }
        "keep_all" | "finalize" => decide_rest(app, false, false)?,
        "revert_all" => decide_rest(app, true, false)?,
        other => return Err(format!("unknown action {other}")),
    }
    Ok(())
}

// ── Rendering (reads state only) ─────────────────────────────────────

pub(super) fn render_turn_review_list(app: &mut App, frame: &mut Frame, area: Rect, focused: bool) {
    let border_style = if focused {
        Style::default().fg(theme::FOCUS_BORDER)
    } else {
        Style::default().fg(theme::TEXT_DIM)
    };
    let block = Block::default()
        .borders(Borders::RIGHT)
        .border_style(border_style);
    let inner = block.inner(area);
    block.render(area, frame.buffer_mut());

    let Some(review) = app.pending_turn_reviews.get(app.turn_review_view.active) else {
        Line::from(Span::styled(
            " No turn review pending",
            Style::default().fg(theme::TEXT_DIM),
        ))
        .render(inner, frame.buffer_mut());
        return;
    };

    let mut header: Vec<Line> = Vec::new();
    let title = review
        .set
        .conv_id
        .as_deref()
        .and_then(|c| app.chat_state.find_conv_idx(c))
        .map(|i| app.chat_state.conversations[i].title.clone())
        .unwrap_or_else(|| "conversation".to_string());
    let outcome = match review.set.outcome {
        TurnOutcome::Completed => ("", theme::TEXT_DIM),
        TurnOutcome::Cancelled => (
            "  CANCELLED — consider R (revert whole turn)",
            theme::WARNING,
        ),
        TurnOutcome::Failed => ("  FAILED — consider R (revert whole turn)", theme::ERROR),
    };
    header.push(Line::from(vec![
        Span::styled(
            format!(" {title}"),
            Style::default()
                .fg(theme::TEXT_FG)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(outcome.0, Style::default().fg(outcome.1)),
    ]));
    let pending_others = app.pending_turn_reviews.len().saturating_sub(1);
    header.push(Line::from(Span::styled(
        format!(
            " {} file(s){}",
            review.set.files.len(),
            if pending_others > 0 {
                format!("  · {pending_others} more review(s) — Tab")
            } else {
                String::new()
            }
        ),
        Style::default().fg(theme::TEXT_DIM),
    )));
    for w in &review.set.warnings {
        header.push(Line::from(Span::styled(
            format!(" ⚠ {w}"),
            Style::default().fg(theme::WARNING),
        )));
    }
    // A failure's output leaves the list at least half of the panel.
    let room = (inner.height as usize / 2).saturating_sub(header.len() + 1);
    header.extend(super::turn_check::header_lines(app, review, room));
    let header_h = (header.len() as u16).min(inner.height);
    for (i, line) in header.into_iter().take(header_h as usize).enumerate() {
        line.render(
            Rect {
                y: inner.y + i as u16,
                height: 1,
                ..inner
            },
            frame.buffer_mut(),
        );
    }

    let list = Rect {
        y: inner.y + header_h,
        height: inner.height.saturating_sub(header_h),
        ..inner
    };
    let visible = list.height as usize;
    let rows = list_rows(review);
    // `scroll_offset` counts list rows, folder headers included.
    let selected_row = rows
        .iter()
        .position(|r| *r == ListRow::File(app.turn_review_view.selected))
        .unwrap_or(0);
    // Scrolling up to a group's first file also brings its header into view.
    let top_row = match selected_row.checked_sub(1).map(|r| rows[r]) {
        Some(ListRow::Folder { .. }) => selected_row - 1,
        _ => selected_row,
    };
    let view = &mut app.turn_review_view;
    view.header_rows = Some(header_h as usize);
    if visible > 0 {
        if top_row < view.scroll_offset {
            view.scroll_offset = top_row;
        } else if selected_row >= view.scroll_offset + visible {
            view.scroll_offset = selected_row + 1 - visible;
        }
    }
    let review = &app.pending_turn_reviews[app.turn_review_view.active];
    let view = &app.turn_review_view;
    let labels = folder_labels(app, review);
    for (row, list_row) in rows
        .iter()
        .skip(view.scroll_offset)
        .take(visible)
        .enumerate()
    {
        let y = list.y + row as u16;
        let i = match *list_row {
            ListRow::File(i) => i,
            ListRow::Folder { first, count } => {
                let root = &review.set.files[first].root;
                let undecided = review
                    .set
                    .files
                    .iter()
                    .filter(|c| c.root == *root && decided(review, c).is_none())
                    .count();
                let counts = if undecided == 0 {
                    format!("  {count} file(s), all decided")
                } else {
                    format!("  {undecided} of {count} file(s) left")
                };
                Line::from(vec![
                    Span::styled(
                        format!(" ▾ {}", label_of(&labels, root)),
                        Style::default()
                            .fg(theme::ACCENT)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(counts, Style::default().fg(theme::TEXT_DIM)),
                ])
                .render(
                    Rect {
                        y,
                        height: 1,
                        ..list
                    },
                    frame.buffer_mut(),
                );
                continue;
            }
        };
        let c = &review.set.files[i];
        let selected = i == view.selected;
        let (decision, decision_color) = match decided(review, c) {
            None => ("        ", theme::TEXT_DIM),
            Some(FileDecision::Keep) => ("accepted", theme::SUCCESS),
            Some(FileDecision::Revert) => ("rejected", theme::ERROR),
            Some(FileDecision::RevertHunks(_)) => ("partial ", theme::WARNING),
        };
        let (kind, kind_color) = match c.kind {
            ChangeKind::Added => ('A', theme::SUCCESS),
            ChangeKind::Modified => ('M', theme::WARNING),
            ChangeKind::Deleted => ('D', theme::ERROR),
        };
        let mut flags = String::new();
        if !c.shared_with.is_empty() {
            flags.push_str(" with ");
            flags.push_str(&c.shared_with.join(", "));
        } else {
            if !c.overlap_with.is_empty() {
                flags.push_str(" ⚠overlap");
            }
            if !c.maybe_from.is_empty() {
                flags.push_str(" ⚠shared");
            }
        }
        if !c.revertible {
            flags.push_str(" ⊘no-revert");
        }
        if c.binary {
            flags.push_str(" bin");
        }
        let name_style = if selected {
            Style::default()
                .fg(Color::White)
                .bg(theme::SELECTION_BG)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme::TEXT_FG)
        };
        let line = Line::from(vec![
            // Indented under its folder header.
            Span::styled(format!("   {decision} "), Style::default().fg(decision_color)),
            Span::styled(format!("{kind} "), Style::default().fg(kind_color)),
            Span::styled(c.rel.clone(), name_style),
            Span::styled(flags, Style::default().fg(theme::WARNING)),
        ]);
        if selected {
            for x in list.x..list.right() {
                frame.buffer_mut()[(x, y)].set_bg(theme::SELECTION_BG);
            }
        }
        line.render(
            Rect {
                y,
                height: 1,
                ..list
            },
            frame.buffer_mut(),
        );
    }
}

/// Bottom status-bar hint while the TURN REVIEW list has focus.
pub(super) fn status_hint(app: &App) -> String {
    let (n, left) = active_review(app)
        .map(|r| {
            let left = r
                .set
                .files
                .iter()
                .filter(|c| decided(r, c).is_none())
                .count();
            (r.set.files.len(), left)
        })
        .unwrap_or((0, 0));
    let check = match active_review(app).and_then(super::turn_check::failed) {
        Some(_) => "f: failed check into the chat box  ",
        None => "",
    };
    format!(
        "TURN REVIEW ({left} of {n} left)  a / r: accept / reject file  \
         A / R: accept / reject whole turn  {check}Enter (or click the row again): \
         read the whole file's diff"
    )
}

/// Select a row by mouse.
///
/// Returns the row's file index and whether the click landed on the row that
/// was *already* selected. A single click only moves the selection, because the
/// list is also how a file gets accepted or rejected (`a` / `r` on the focused
/// row); clicking the selected row again opens its diff, which is the same
/// "click to view" contract the git and history panels offer.
pub(super) fn click_row(app: &mut App, relative_row: usize) -> Option<(usize, bool)> {
    let header = app.turn_review_view.header_rows.unwrap_or_else(|| {
        2 + active_review(app)
            .map(|r| r.set.warnings.len())
            .unwrap_or(0)
    });
    let row = relative_row.checked_sub(header)?;
    // A folder header is not selectable.
    let ListRow::File(idx) = *list_rows(active_review(app)?)
        .get(app.turn_review_view.scroll_offset + row)?
    else {
        return None;
    };
    let was_selected = app.turn_review_view.selected == idx;
    app.turn_review_view.selected = idx;
    Some((idx, was_selected))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gaviero_core::turn_capture::CaptureScope;

    #[test]
    fn review_counts_classifies_decisions() {
        let mut resolved = std::collections::BTreeMap::new();
        resolved.insert("a".to_string(), ResolvedDecision::Kept);
        resolved.insert("b".to_string(), ResolvedDecision::Reverted);
        resolved.insert("c".to_string(), ResolvedDecision::RevertedHunks(2));
        resolved.insert("d".to_string(), ResolvedDecision::Failed("x".into()));
        assert_eq!(review_counts(&resolved), (1, 3));
    }

    /// So no review takes them for an agent's or an outside program's.
    #[test]
    fn hook_files_are_recorded_when_they_change() {
        use gaviero_core::write_claims::{ClaimJournal, WriterKind};

        let (dir, claims) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join(".gaviero/skills")).unwrap();
        let turns = gaviero_core::turn_capture::TurnCapture::for_workspace(&root);
        let journal = ClaimJournal::at(claims.path().join("claims"));
        let editor = journal.register("editor", WriterKind::Host, "editor", vec![root.clone()]);
        turns.set_host_writer(editor.unwrap());
        let recorded = || -> Vec<String> {
            let claims = &journal.snapshot(0).writers[0].claims;
            claims.iter().map(|c| c.key.rsplit_once("/.").unwrap().1.to_string()).collect()
        };

        let folders = [root.clone()];
        assert!(write_hook_files(&turns, &folders, (false, false)).is_empty());
        let changed = write_hook_files(&turns, &folders, (true, false));
        assert_eq!(changed, [root.join(".cursor/hooks.json")]);
        write_hook_files(&turns, &folders, (true, true));
        let all = ["cursor/hooks.json", "agents/hooks.json", "agents/skills.json"];
        assert_eq!(recorded(), all);
        let now = std::fs::read(root.join(".agents/hooks.json")).unwrap();
        let hash = gaviero_core::turn_capture::store::hash_bytes(&now);
        assert!(turns.ledger().attributes(&root.join(".agents/hooks.json"), Some(&hash), 0));

        assert!(write_hook_files(&turns, &folders, (true, true)).is_empty());
        assert_eq!(recorded(), all);
    }

    struct Fixture {
        dir: tempfile::TempDir,
        app: App,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join(".gaviero")).unwrap();
            std::fs::write(dir.path().join(".gaviero/settings.json"), "{}").unwrap();
            let app = Self::open(dir.path());
            Self { dir, app }
        }

        fn open(root: &std::path::Path) -> App {
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            App::new(Workspace::single_folder(root.to_path_buf()), tx)
        }

        fn root(&self) -> &std::path::Path {
            self.dir.path()
        }

        fn write(&self, rel: &str, body: &str) {
            std::fs::write(self.root().join(rel), body).unwrap();
        }

        fn read(&self, rel: &str) -> Option<String> {
            std::fs::read_to_string(self.root().join(rel)).ok()
        }

        fn conv(&self) -> String {
            self.app.chat_state.active_conversation_id().to_string()
        }

        /// Run a "turn" whose agent does `edit`, then hand the result to the
        /// UI exactly as the dispatch task does.
        fn turn(&mut self, id: &str, edit: impl FnOnce(&Self)) {
            let scope = CaptureScope {
                roots: vec![self.root().to_path_buf()],
                ..CaptureScope::default()
            };
            let conv = self.conv();
            let handle = self.app.turn_capture.begin(id, Some(&conv), scope).unwrap();
            edit(self);
            let end = self
                .app
                .turn_capture
                .end(handle, TurnOutcome::Completed)
                .unwrap();
            let review = PendingReview::new(end.set);
            self.app.turn_capture.save_pending(&review).unwrap();
            on_turn_review_pending(&mut self.app, review, end.overlapped_reviews);
        }

        fn key(&mut self, c: char) {
            handle_turn_review_action(&mut self.app, &Action::InsertChar(c));
        }

        fn select(&mut self, rel: &str) {
            let idx = self.app.pending_turn_reviews[self.app.turn_review_view.active]
                .set
                .files
                .iter()
                .position(|c| c.rel == rel)
                .unwrap();
            self.app.turn_review_view.selected = idx;
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            if let Some(state) = session_state::state_dir_for(self.dir.path()) {
                let _ = std::fs::remove_dir_all(state);
            }
        }
    }

    #[test]
    fn a_turn_with_changes_blocks_its_conversation_until_finalized() {
        let mut f = Fixture::new();
        f.write("a.txt", "before\n");
        f.turn("t1", |f| f.write("a.txt", "after\n"));

        let conv = f.conv();
        assert!(conv_has_pending_review(&f.app, &conv));
        assert_eq!(f.app.left_panel, LeftPanelMode::TurnReview);
        let err = super::super::side_panel::dispatch_prompt_core(
            &mut f.app,
            &conv,
            "next".into(),
            vec![],
            false,
        )
        .unwrap_err();
        assert!(err.contains("awaiting review"), "{err}");

        f.key('A');
        assert!(!conv_has_pending_review(&f.app, &conv));
        assert_eq!(f.read("a.txt").as_deref(), Some("after\n"), "accepted");
        f.app.turn_capture.flush();
        assert!(f.app.turn_capture.load_pending().is_empty());
    }

    #[test]
    fn accepting_a_large_turn_archives_it_and_never_leaves_it_pending() {
        let mut f = Fixture::new();
        let names: Vec<String> = (0..150).map(|i| format!("f{i:03}.txt")).collect();
        for name in &names {
            f.write(name, "before\n");
        }
        f.turn("t1", |f| {
            for name in &names {
                f.write(name, "after\n");
            }
        });
        // One single decision first (queues a save), then the rest at once.
        f.select("f000.txt");
        f.key('a');
        f.key('A');
        assert!(!conv_has_pending_review(&f.app, &f.conv()));

        f.app.turn_capture.flush();
        assert!(
            f.app.turn_capture.load_pending().is_empty(),
            "a queued save must not land after the archive"
        );
        let archived = f.app.turn_capture.recent_reviewed();
        assert_eq!(archived[0].resolved.len(), names.len());
    }

    #[test]
    fn a_conversation_with_a_pending_review_cannot_be_closed() {
        let mut f = Fixture::new();
        f.write("a.txt", "v1\n");
        f.turn("t1", |f| f.write("a.txt", "v2\n"));
        let conv = f.conv();
        f.app.focus = Focus::SidePanel;
        f.app.side_panel = SidePanelMode::AgentChat;
        super::super::controller::handle_action(&mut f.app, Action::CloseTab);
        assert!(f.app.chat_state.find_conv_idx(&conv).is_some(), "tab kept");
        assert_eq!(f.app.left_panel, LeftPanelMode::TurnReview);

        f.key('A');
        f.app.focus = Focus::SidePanel;
        super::super::controller::handle_action(&mut f.app, Action::CloseTab);
        assert!(
            f.app.chat_state.find_conv_idx(&conv).is_some(),
            "closing asks first"
        );
        let yes = crossterm::event::KeyEvent::from(crossterm::event::KeyCode::Char('y'));
        f.app.handle_event(Event::Key(yes));
        assert!(
            f.app.chat_state.find_conv_idx(&conv).is_none(),
            "closable once the review is finalized"
        );
    }

    #[test]
    fn desktop_send_keeps_the_typed_prompt_while_blocked() {
        let mut f = Fixture::new();
        f.write("a.txt", "before\n");
        f.turn("t1", |f| f.write("a.txt", "after\n"));
        f.app.chat_state.insert_str("my next prompt");
        super::super::side_panel::send_chat_message(&mut f.app);
        assert_eq!(f.app.chat_state.take_input(), "my next prompt");
    }

    #[test]
    fn revert_file_and_revert_all_restore_pre_prompt_content() {
        let mut f = Fixture::new();
        f.write("a.txt", "a0\n");
        f.write("b.txt", "b0\n");
        f.turn("t1", |f| {
            f.write("a.txt", "a1\n");
            f.write("b.txt", "b1\n");
            f.write("new.txt", "n\n");
        });
        // Reject one file: it goes back now, the review stays open on the rest.
        f.select("a.txt");
        f.key('r');
        assert_eq!(
            f.read("a.txt").as_deref(),
            Some("a0\n"),
            "applied immediately"
        );
        assert!(conv_has_pending_review(&f.app, &f.conv()));
        // Accept the whole turn: the remaining files stay, the review ends.
        f.key('A');
        assert_eq!(f.read("b.txt").as_deref(), Some("b1\n"));
        assert_eq!(f.read("new.txt").as_deref(), Some("n\n"));
        assert!(!conv_has_pending_review(&f.app, &f.conv()));

        // Reject the whole turn.
        f.turn("t2", |f| {
            f.write("b.txt", "b2\n");
            f.write("c.txt", "c\n");
        });
        f.key('R');
        assert_eq!(f.read("b.txt").as_deref(), Some("b1\n"));
        assert_eq!(f.read("c.txt"), None, "a created file is removed");
        assert!(!conv_has_pending_review(&f.app, &f.conv()));
    }

    #[test]
    fn the_review_ends_when_every_file_has_a_decision() {
        let mut f = Fixture::new();
        f.write("a.txt", "a0\n");
        f.write("b.txt", "b0\n");
        f.turn("t1", |f| {
            f.write("a.txt", "a1\n");
            f.write("b.txt", "b1\n");
        });
        f.select("a.txt");
        f.key('a');
        assert!(conv_has_pending_review(&f.app, &f.conv()));
        assert_eq!(
            selected_change(&f.app).map(|c| c.rel.clone()).as_deref(),
            Some("b.txt"),
            "the selection moves to the next undecided file"
        );
        // Decisions are final: going back to a.txt and rejecting does nothing.
        f.select("a.txt");
        f.key('r');
        assert_eq!(f.read("a.txt").as_deref(), Some("a1\n"));
        f.select("b.txt");
        f.key('r');
        assert!(!conv_has_pending_review(&f.app, &f.conv()));
        assert_eq!(f.read("a.txt").as_deref(), Some("a1\n"));
        assert_eq!(f.read("b.txt").as_deref(), Some("b0\n"));
        f.app.turn_capture.flush();
        let archived = f.app.turn_capture.recent_reviewed();
        assert_eq!(archived[0].resolved.len(), 2);
    }

    /// The text of the editable (non-diff) tab of `path`.
    fn buffer_text(app: &App, path: &std::path::Path) -> Option<String> {
        app.buffers
            .iter()
            .find(|b| {
                b.diff_view.is_none()
                    && b.path
                        .as_deref()
                        .is_some_and(|p| Buffer::paths_refer_to_same_file(p, path))
            })
            .map(|b| b.text.to_string())
    }

    /// Accepting brings an open buffer up to the agent's version. No watcher
    /// runs here, so only the review can do it: for `a`, for `A`, and for the
    /// file's editable tab even when the file's diff tab comes first in the
    /// tab list.
    #[test]
    fn accepting_reloads_open_buffers_with_the_agents_version() {
        let mut f = Fixture::new();
        for name in ["a.txt", "b.txt", "c.txt"] {
            f.write(name, &format!("{name} before\n"));
        }
        let [a, b, c] = ["a.txt", "b.txt", "c.txt"].map(|n| f.root().join(n));
        for path in [&a, &b, &c] {
            f.app.open_file(path);
        }
        f.turn("t1", |f| {
            for name in ["a.txt", "b.txt", "c.txt"] {
                f.write(name, &format!("{name} after\n"));
            }
        });
        assert_eq!(
            buffer_text(&f.app, &a).as_deref(),
            Some("a.txt before\n"),
            "nothing synced the buffer during the turn"
        );
        // b.txt's diff tab, moved ahead of its editable tab (as when the diff
        // was opened before the file).
        f.select("b.txt");
        handle_turn_review_action(&mut f.app, &Action::Enter);
        let diff = f.app.buffers.pop().expect("diff tab");
        assert!(diff.diff_view.is_some());
        let diff_text = diff.text.to_string();
        f.app.buffers.insert(0, diff);

        f.select("a.txt");
        f.key('a');
        assert_eq!(buffer_text(&f.app, &a).as_deref(), Some("a.txt after\n"));
        assert!(conv_has_pending_review(&f.app, &f.conv()));

        f.key('A');
        assert!(!conv_has_pending_review(&f.app, &f.conv()));
        assert_eq!(buffer_text(&f.app, &b).as_deref(), Some("b.txt after\n"));
        assert_eq!(buffer_text(&f.app, &c).as_deref(), Some("c.txt after\n"));
        assert!(
            f.app.buffers.iter().all(|buf| !buf.modified),
            "a reload leaves the buffer clean"
        );
        assert!(f.app.buffers[0].diff_view.is_some());
        assert_eq!(
            f.app.buffers[0].text.to_string(),
            diff_text,
            "the diff tab keeps its diff"
        );
    }

    #[test]
    fn only_the_four_decisions_and_navigation_are_bound() {
        let mut f = Fixture::new();
        f.write("a.txt", "v1\n");
        f.turn("t1", |f| f.write("a.txt", "v2\n"));
        // `J`/`K` are in the list: the panel used to spend them scrolling a diff
        // preview of its own. The editor's diff tab scrolls itself now.
        for key in ['f', 'q', 'n', 'p', ' ', 'h', 'J', 'K'] {
            assert!(
                !handle_turn_review_action(&mut f.app, &Action::InsertChar(key)),
                "{key:?} is not a turn review action"
            );
        }
        for action in [Action::PageDown, Action::PageUp] {
            assert!(
                !handle_turn_review_action(&mut f.app, &action),
                "PageUp/PageDown are not turn review actions"
            );
        }
        // `Enter` reads rather than decides — it opens the file in the editor's
        // diff tab — so it is bound like the navigation keys.
        assert!(handle_turn_review_action(&mut f.app, &Action::Enter));
        assert!(conv_has_pending_review(&f.app, &f.conv()));
    }

    /// Draw the whole app and return the terminal contents.
    fn render_to_text(app: &mut App) -> String {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let mut terminal = Terminal::new(TestBackend::new(140, 30)).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        let buf = terminal.backend().buffer();
        let area = buf.area;
        let mut out = String::new();
        for y in 0..area.height {
            for x in 0..area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    /// The review is a *list* panel. If it painted the editor area — as it used
    /// to, with a hunk preview of its own — the diff tab `Enter` opens would be
    /// drawn underneath it and the user would never see it. That was the bug.
    #[test]
    fn the_editor_area_shows_the_diff_tab_and_not_a_panel_preview() {
        let mut f = Fixture::new();
        f.write("a.txt", "v1\n");
        f.turn("t1", |f| f.write("a.txt", "keep\nold\n"));
        f.app.turn_capture.flush();
        assert!(handle_turn_review_action(&mut f.app, &Action::Enter));

        let text = render_to_text(&mut f.app);
        assert!(text.contains("v1"), "the pre-turn line is drawn: {text}");
        assert!(text.contains("keep"), "the post-turn line is drawn: {text}");
        assert!(
            !text.contains("@@ "),
            "no hunk header from a panel-painted diff: {text}"
        );
    }

    /// `Enter` hands the selected file to the shared read-only diff tab — the
    /// same viewer the git panel and the HISTORY panel open — instead of the
    /// review panel rendering a diff of its own.
    #[test]
    fn enter_opens_the_selected_file_in_the_editors_diff_tab() {
        let mut f = Fixture::new();
        f.write("a.txt", "v1\n");
        f.turn("t1", |f| f.write("a.txt", "v2\n"));
        f.app.turn_capture.flush();
        assert!(handle_turn_review_action(&mut f.app, &Action::Enter));
        let buf = f
            .app
            .buffers
            .iter()
            .find(|b| b.diff_view.is_some())
            .expect("Enter opens a diff-view tab");
        assert_eq!(buf.path.as_deref(), Some(f.root().join("a.txt").as_path()));
        assert_eq!(f.app.focus, Focus::Editor);
    }

    #[test]
    fn keys_reach_the_review_through_the_real_dispatch() {
        let mut f = Fixture::new();
        f.write("a.txt", "v1\n");
        f.turn("t1", |f| f.write("a.txt", "v2\n"));
        assert_eq!(f.app.focus, Focus::FileTree);
        super::super::controller::handle_action(&mut f.app, Action::InsertChar('R'));
        assert_eq!(f.read("a.txt").as_deref(), Some("v1\n"));

        f.turn("t2", |f| f.write("a.txt", "v3\n"));
        super::super::controller::handle_action(&mut f.app, Action::InsertChar('a'));
        assert!(!conv_has_pending_review(&f.app, &f.conv()));
        assert_eq!(f.read("a.txt").as_deref(), Some("v3\n"));
    }

    /// A multi-folder workspace: two folders each change a `main.rs`. The
    /// list groups them under a header per folder, whatever order the change
    /// set holds them in, and the cursor walks the list as drawn.
    #[test]
    fn files_are_grouped_under_their_workspace_folder() {
        let mut f = Fixture::new();
        let app_root = f.root().join("app");
        let lib_root = f.root().join("lib");
        for root in [&app_root, &lib_root] {
            std::fs::create_dir_all(root).unwrap();
            std::fs::write(root.join("main.rs"), "v1\n").unwrap();
        }
        f.app
            .workspace
            .add_root(lib_root.clone(), Some("library".into()));

        let scope = CaptureScope {
            roots: vec![app_root.clone(), lib_root.clone()],
            ..CaptureScope::default()
        };
        let conv = f.conv();
        let handle = f.app.turn_capture.begin("t1", Some(&conv), scope).unwrap();
        std::fs::write(app_root.join("main.rs"), "v2\n").unwrap();
        std::fs::write(app_root.join("z.rs"), "new\n").unwrap();
        std::fs::write(lib_root.join("main.rs"), "v2\n").unwrap();
        let end = f
            .app
            .turn_capture
            .end(handle, TurnOutcome::Completed)
            .unwrap();
        let mut review = PendingReview::new(end.set);
        // Interleave the folders: grouping must not rely on the set's order.
        let pos = |r: &PendingReview, root: &std::path::Path, rel: &str| {
            r.set
                .files
                .iter()
                .position(|c| c.root == root && c.rel == rel)
                .unwrap()
        };
        let order = [
            pos(&review, &app_root, "main.rs"),
            pos(&review, &lib_root, "main.rs"),
            pos(&review, &app_root, "z.rs"),
        ];
        review.set.files = order.iter().map(|&i| review.set.files[i].clone()).collect();
        on_turn_review_pending(&mut f.app, review, end.overlapped_reviews);

        let review = active_review(&f.app).unwrap();
        assert_eq!(
            list_rows(review),
            vec![
                ListRow::Folder { first: 0, count: 2 },
                ListRow::File(0),
                ListRow::File(2),
                ListRow::Folder { first: 1, count: 1 },
                ListRow::File(1),
            ]
        );

        let text = render_to_text(&mut f.app);
        assert!(text.contains("▾ app"), "{text}");
        assert!(text.contains("▾ library"), "workspace display name: {text}");

        // `j` follows the drawn order: app/main.rs → app/z.rs → lib/main.rs.
        let selected = |f: &Fixture| {
            let c = selected_change(&f.app).unwrap();
            (c.root.clone(), c.rel.clone())
        };
        assert_eq!(selected(&f), (app_root.clone(), "main.rs".into()));
        f.key('j');
        assert_eq!(selected(&f), (app_root.clone(), "z.rs".into()));
        f.key('j');
        assert_eq!(selected(&f), (lib_root.clone(), "main.rs".into()));
        f.key('k');
        assert_eq!(selected(&f), (app_root.clone(), "z.rs".into()));

        // A header row is not selectable; the row below it is the first file.
        // Rows: title, file count, then the list.
        assert_eq!(click_row(&mut f.app, 2), None);
        assert_eq!(click_row(&mut f.app, 3), Some((0, false)));

        // Accepting moves to the next undecided file in list order.
        f.key('a');
        assert_eq!(selected(&f), (app_root.clone(), "z.rs".into()));
        f.key('a');
        assert_eq!(selected(&f), (lib_root.clone(), "main.rs".into()));
        f.key('r');
        assert!(!conv_has_pending_review(&f.app, &conv));
        assert_eq!(
            std::fs::read_to_string(lib_root.join("main.rs")).unwrap(),
            "v1\n"
        );
        assert_eq!(
            std::fs::read_to_string(app_root.join("main.rs")).unwrap(),
            "v2\n"
        );
    }

    /// A turn attributed against `journal` (its own `ChatTurn` writer), whose
    /// agent does `edit`, handed to the UI as the dispatch task does.
    fn attributed_turn(
        f: &mut Fixture,
        journal: &gaviero_core::write_claims::ClaimJournal,
        id: &str,
        edit: impl FnOnce(&Fixture),
    ) {
        let scope = CaptureScope {
            roots: vec![f.root().to_path_buf()],
            ..CaptureScope::default()
        };
        let conv = f.conv();
        let handle = f.app.turn_capture.begin(id, Some(&conv), scope).unwrap();
        let writer = journal
            .register(
                &format!("chat-test-{id}"),
                gaviero_core::write_claims::WriterKind::ChatTurn,
                "chat 'test'",
                vec![f.root().to_path_buf()],
            )
            .unwrap();
        let (roots, entries) = handle.claim_baseline();
        writer.set_baseline(roots, entries);
        let handle = handle.attribute(journal.clone(), writer);
        edit(f);
        let end = f
            .app
            .turn_capture
            .end(handle, TurnOutcome::Completed)
            .unwrap();
        on_turn_review_pending(&mut f.app, PendingReview::new(end.set), end.overlapped_reviews);
    }

    #[test]
    fn a_shared_file_shows_the_shared_flag_and_header_warning() {
        let mut f = Fixture::new();
        // The journal lives outside the captured folder.
        let claims = tempfile::tempdir().unwrap();
        let journal = gaviero_core::write_claims::ClaimJournal::at(claims.path().join("claims"));
        let _cli = journal
            .register(
                "cli-u1",
                gaviero_core::write_claims::WriterKind::SwarmAgent,
                "cli · u1",
                vec![f.root().to_path_buf()],
            )
            .unwrap();
        f.write("a.txt", "before\n");
        attributed_turn(&mut f, &journal, "t1", |f| f.write("a.txt", "after\n"));

        let review = &f.app.pending_turn_reviews[0];
        assert_eq!(review.set.files[0].maybe_from, vec!["cli · u1".to_string()]);
        // Header lines are cut at the panel's edge (the conversation gets the
        // full warning as a system line): widen the panel to read it whole.
        f.app.file_tree_width = 110;
        let text = render_to_text(&mut f.app);
        assert!(text.contains("⚠shared"), "{text}");
        assert!(text.contains("may not come from this agent"), "{text}");
    }

    #[test]
    fn a_foreign_claimed_file_never_enters_the_review() {
        let mut f = Fixture::new();
        let claims = tempfile::tempdir().unwrap();
        let journal = gaviero_core::write_claims::ClaimJournal::at(claims.path().join("claims"));
        // Registered before the turn: its claims prove what it wrote.
        let cli = journal
            .register(
                "cli-u1",
                gaviero_core::write_claims::WriterKind::SwarmAgent,
                "gaviero-cli 'x' · u1",
                vec![f.root().to_path_buf()],
            )
            .unwrap();
        f.write("a.txt", "before\n");
        f.write("b.txt", "before\n");
        attributed_turn(&mut f, &journal, "t1", |f| {
            f.write("a.txt", "mine\n");
            f.write("b.txt", "theirs\n");
            cli.record(&gaviero_core::write_claims::FileWrite::unknown(
                f.root().join("b.txt"),
            ));
        });

        let review = &f.app.pending_turn_reviews[0];
        let rels: Vec<&str> = review.set.files.iter().map(|c| c.rel.as_str()).collect();
        assert_eq!(rels, vec!["a.txt"]);
        assert_eq!(review.set.left_out.len(), 1);
        assert_eq!(review.set.left_out[0].rel, "b.txt");
        assert_eq!(review.set.left_out[0].writer, "gaviero-cli 'x' · u1");
        let text = render_to_text(&mut f.app);
        assert!(!text.contains("b.txt"), "{text}");
    }

    /// The user answers the question about Codex in one conversation while the
    /// agent of another one is at work.
    #[test]
    fn the_answer_on_codex_trust_is_not_the_agents() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut f = Fixture::new();
        // A review that waits keeps the pending prompt from being sent.
        f.write("a.txt", "before\n");
        f.turn("t0", |f| f.write("a.txt", "after\n"));
        let scope = CaptureScope { roots: vec![f.root().to_path_buf()], ..CaptureScope::default() };
        let handle = f.app.turn_capture.begin("t1", Some("another"), scope).unwrap();
        f.write("b.txt", "of the agent\n");
        f.app.codex_trust_dialog = Some(crate::app::state::CodexTrustDialog {
            pending: crate::app::state::PendingAfterTrust::ChatSend,
        });
        let no = KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE);
        crate::app::session::handle_codex_trust_key(&mut f.app, &no);
        assert!(f.read(".gaviero/settings.json").unwrap().contains("denied"));

        let end = f.app.turn_capture.end(handle, TurnOutcome::Completed).unwrap();
        let rels: Vec<&str> = end.set.files.iter().map(|c| c.rel.as_str()).collect();
        assert_eq!(rels, ["b.txt"]);
    }

    /// A turn over two workspace folders, `app` and `lib` (named "library"),
    /// that changes `main.rs` in both. Returns the two roots.
    fn two_folder_turn(f: &mut Fixture) -> (std::path::PathBuf, std::path::PathBuf) {
        let app_root = f.root().join("app");
        let lib_root = f.root().join("lib");
        for root in [&app_root, &lib_root] {
            std::fs::create_dir_all(root).unwrap();
            std::fs::write(root.join("main.rs"), "v1\n").unwrap();
        }
        f.app
            .workspace
            .add_root(lib_root.clone(), Some("library".into()));
        let scope = CaptureScope {
            roots: vec![app_root.clone(), lib_root.clone()],
            ..CaptureScope::default()
        };
        let conv = f.conv();
        let handle = f.app.turn_capture.begin("t1", Some(&conv), scope).unwrap();
        std::fs::write(app_root.join("main.rs"), "v2\n").unwrap();
        std::fs::write(lib_root.join("main.rs"), "v2\n").unwrap();
        let end = f
            .app
            .turn_capture
            .end(handle, TurnOutcome::Completed)
            .unwrap();
        on_turn_review_pending(&mut f.app, PendingReview::new(end.set), end.overlapped_reviews);
        (app_root, lib_root)
    }

    /// The phone gets each file's folder, and names a file by `(folder, path)`
    /// — `main.rs` alone would be ambiguous.
    #[test]
    fn the_phone_groups_by_folder_and_names_files_by_folder_and_path() {
        use gaviero_remote::dto::TurnReviewActionKind as K;
        use gaviero_remote::envelope::TurnReviewAction;

        let mut f = Fixture::new();
        let (app_root, lib_root) = two_folder_turn(&mut f);

        let snap = super::super::projection::build_snapshot(&f.app);
        let mut folders: Vec<(String, String)> = snap.open_turn_reviews[0]
            .files
            .iter()
            .map(|file| (file.folder.clone().unwrap(), file.path.clone()))
            .collect();
        folders.sort();
        assert_eq!(
            folders,
            vec![
                ("app".to_string(), "main.rs".to_string()),
                ("library".to_string(), "main.rs".to_string()),
            ]
        );

        let reject = |folder: &str| TurnReviewAction {
            turn_id: "t1".into(),
            action: K::RevertFile,
            path: Some("main.rs".into()),
            folder: Some(folder.into()),
        };
        assert!(
            super::super::remote::apply_turn_review_action(&mut f.app, &reject("nope")).is_err(),
            "an unknown folder names no file"
        );
        super::super::remote::apply_turn_review_action(&mut f.app, &reject("library")).unwrap();
        assert_eq!(
            std::fs::read_to_string(lib_root.join("main.rs")).unwrap(),
            "v1\n"
        );
        assert_eq!(
            std::fs::read_to_string(app_root.join("main.rs")).unwrap(),
            "v2\n",
            "the other folder's main.rs is untouched"
        );
        assert!(conv_has_pending_review(&f.app, &f.conv()));
    }

    /// Two folders with the same name are told apart by their full paths.
    #[test]
    fn folders_sharing_a_name_are_labelled_by_path() {
        let mut f = Fixture::new();
        let a = f.root().join("a").join("src");
        let b = f.root().join("b").join("src");
        let scope = CaptureScope {
            roots: vec![a.clone(), b.clone()],
            ..CaptureScope::default()
        };
        for root in [&a, &b] {
            std::fs::create_dir_all(root).unwrap();
        }
        let conv = f.conv();
        let handle = f.app.turn_capture.begin("t1", Some(&conv), scope).unwrap();
        std::fs::write(a.join("x.rs"), "x\n").unwrap();
        std::fs::write(b.join("x.rs"), "x\n").unwrap();
        let end = f
            .app
            .turn_capture
            .end(handle, TurnOutcome::Completed)
            .unwrap();
        let review = PendingReview::new(end.set);
        let labels = folder_labels(&f.app, &review);
        assert_eq!(label_of(&labels, &a), a.display().to_string());
        assert_eq!(label_of(&labels, &b), b.display().to_string());
    }

    #[test]
    fn rejecting_a_file_edited_after_the_turn_needs_a_second_press() {
        let mut f = Fixture::new();
        f.write("a.txt", "v1\n");
        f.turn("t1", |f| f.write("a.txt", "v2\n"));
        f.write("a.txt", "v3 user\n");
        f.key('r');
        assert_eq!(
            f.read("a.txt").as_deref(),
            Some("v3 user\n"),
            "first r only warns"
        );
        assert!(conv_has_pending_review(&f.app, &f.conv()));
        f.key('j'); // any other key cancels
        f.key('r');
        assert_eq!(f.read("a.txt").as_deref(), Some("v3 user\n"), "asks again");
        f.key('r');
        assert_eq!(f.read("a.txt").as_deref(), Some("v1\n"));
        assert!(!conv_has_pending_review(&f.app, &f.conv()));
    }

    /// A turn that changed `rel` together with others: `steps` are its
    /// versions, each with who made it (`None` = this agent).
    fn shared_turn(f: &mut Fixture, id: &str, rel: &str, steps: &[(Option<&str>, &str)]) {
        use gaviero_core::turn_capture::AuthorStep;
        use gaviero_core::turn_capture::authors::Author;

        let path = f.root().join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        f.write(rel, "1\n2\n3\n4\n5\n");
        let scope = CaptureScope {
            roots: vec![f.root().to_path_buf()],
            ..CaptureScope::default()
        };
        let conv = f.conv();
        let handle = f.app.turn_capture.begin(id, Some(&conv), scope).unwrap();
        f.write(rel, steps.last().unwrap().1);
        let end = f.app.turn_capture.end(handle, TurnOutcome::Completed).unwrap();
        let mut review = PendingReview::new(end.set);
        let change = &mut review.set.files[0];
        for (who, text) in steps {
            let author = match who {
                None => Author::Own,
                Some(who) => {
                    change.shared_with.push(who.to_string());
                    Author::Other(who.to_string())
                }
            };
            let hash = f.app.turn_capture.store().put(text.as_bytes()).unwrap();
            let after = Some(recorded_blob(&hash));
            change.steps.push(AuthorStep { author, after, moved_here: false });
        }
        change.steps.last_mut().unwrap().after = change.after.clone();
        change.overlap_with = change.shared_with.clone();
        f.app.turn_capture.save_pending(&review).unwrap();
        on_turn_review_pending(&mut f.app, review, end.overlapped_reviews);
    }

    const BOTH: [(Option<&str>, &str); 2] = [
        (None, "1 mine\n2\n3\n4\n5\n"),
        (Some("chat 'opus-2'"), "1 mine\n2\n3\n4\n5 theirs\n"),
    ];

    fn status_text(f: &Fixture) -> &str {
        f.app.status_message.as_ref().map_or("", |(msg, _)| msg)
    }

    #[test]
    fn a_shared_file_names_the_other_agent() {
        let mut f = Fixture::new();
        let mut steps = BOTH.to_vec();
        steps.push((Some("editor"), "1 mine\n2\n3 me\n4\n5 theirs\n"));
        shared_turn(&mut f, "t1", "a.txt", &steps);
        f.app.file_tree_width = 60;
        let text = render_to_text(&mut f.app);
        assert!(text.contains("M a.txt with chat 'opus-2', editor"), "{text}");
        assert!(!text.contains("⚠overlap") && !text.contains("⚠shared"), "{text}");
    }

    #[test]
    fn enter_on_a_shared_file_opens_a_labelled_diff() {
        let mut f = Fixture::new();
        shared_turn(&mut f, "t1", "a.txt", &BOTH);
        assert!(handle_turn_review_action(&mut f.app, &Action::Enter));
        assert_eq!(
            status_text(&f),
            "a.txt — also changed by chat 'opus-2' · m: only this agent's changes"
        );
        let text = render_to_text(&mut f.app);
        assert!(text.contains("1 mine  ← this agent"), "{text}");
        assert!(text.contains("5 theirs  ← chat 'opus-2'"), "{text}");
    }

    #[test]
    fn r_on_a_shared_file_keeps_the_other_agents_lines() {
        for key in ['r', 'R'] {
            let mut f = Fixture::new();
            shared_turn(&mut f, "t1", "src/a.rs", &BOTH);
            f.key(key);
            assert_eq!(f.read("src/a.rs").as_deref(), Some("1\n2\n3\n4\n5 theirs\n"));
            assert_eq!(
                status_text(&f),
                "src/a.rs: this agent's changes undone, the other changes kept"
            );
            assert!(!conv_has_pending_review(&f.app, &f.conv()));
        }
    }

    #[test]
    fn r_is_refused_when_both_changed_the_same_line() {
        let mut f = Fixture::new();
        let mine = "1\n2\n3 mine\n4\n5\n";
        let theirs = "1\n2\n3 theirs\n4\n5\n";
        shared_turn(&mut f, "t1", "a.txt", &[(None, mine), (Some("chat 'opus-2'"), theirs)]);
        for _ in 0..2 {
            f.key('r');
            assert_eq!(
                status_text(&f),
                "a.txt: cannot reject — chat 'opus-2' changed the same lines: \"3 mine\". \
                 Accept it, or change the file by hand and then accept it"
            );
            assert_eq!(f.read("a.txt").as_deref(), Some(theirs));
            assert!(conv_has_pending_review(&f.app, &f.conv()));
        }
        f.key('a');
        assert!(!conv_has_pending_review(&f.app, &f.conv()));
    }

    #[test]
    fn r_keeps_what_was_written_after_the_turn() {
        let mut f = Fixture::new();
        f.write("a.txt", "1\n2\n3\n4\n5\n");
        f.turn("t1", |f| f.write("a.txt", "1 mine\n2\n3\n4\n5\n"));
        f.write("a.txt", "1 mine\n2\n3\n4\n5 user\n");
        f.key('r');
        assert_eq!(f.read("a.txt").as_deref(), Some("1\n2\n3\n4\n5 user\n"));
        assert_eq!(status_text(&f), "a.txt: this agent's changes undone, the other changes kept");
        assert!(!conv_has_pending_review(&f.app, &f.conv()));
    }

    #[test]
    fn the_phone_reject_keeps_the_other_agents_lines() {
        let mut f = Fixture::new();
        shared_turn(&mut f, "t1", "a.txt", &BOTH);
        apply_remote_action(&mut f.app, "t1", "revert_file", Some("a.txt"), None).unwrap();
        assert_eq!(f.read("a.txt").as_deref(), Some("1\n2\n3\n4\n5 theirs\n"));

        let entangled = [(None, "1 mine\n"), (Some("chat 'opus-2'"), "1 theirs\n")];
        shared_turn(&mut f, "t2", "b.txt", &entangled);
        let why = apply_remote_action(&mut f.app, "t2", "revert_all", None, None).unwrap_err();
        assert!(why.contains("b.txt (chat 'opus-2' changed the same lines"), "{why}");
        assert_eq!(f.read("b.txt").as_deref(), Some("1 theirs\n"));
    }

    /// Mark turn `turn_id` as the block of a finished queue item.
    fn queue_block(f: &mut Fixture, turn_id: &str) -> String {
        let q = &mut f.app.queue_panel.queue;
        let id = q.add(&format!("prompt of {turn_id}"), 1).unwrap();
        q.start_item(&id, Some(turn_id.to_string()), 2);
        q.finish_item(&id, gaviero_core::prompt_queue::ItemState::Done, None, 3);
        id
    }

    #[test]
    fn v_in_the_queue_panel_opens_the_newest_queue_review() {
        let mut f = Fixture::new();
        f.write("a.txt", "v0\n");
        queue_block(&mut f, "t1");
        queue_block(&mut f, "t2");
        f.turn("t1", |f| f.write("a.txt", "v1\n"));
        f.turn("t2", |f| f.write("a.txt", "v2\n"));
        assert_eq!(f.app.turn_review_view.active, 0);
        f.app.focus = Focus::SidePanel;
        f.app.queue_panel.focus = crate::panels::queue_panel::QueueFocus::List;
        super::super::queue_run::handle_action(&mut f.app, Action::InsertChar('v'));
        assert_eq!(f.app.turn_review_view.active, 1, "rejects go newest first, so v starts there");
        assert_eq!(f.app.left_panel, LeftPanelMode::TurnReview);
        assert_eq!(f.app.focus, Focus::FileTree);
    }

    #[test]
    fn stacked_reviews_of_one_conversation_reject_newest_first() {
        let mut f = Fixture::new();
        f.write("a.txt", "v0\n");
        f.write("b.txt", "b0\n");
        queue_block(&mut f, "t1");
        queue_block(&mut f, "t2");
        // Two deferred reviews of the same conversation, t2 stacked on t1.
        f.turn("t1", |f| {
            f.write("a.txt", "v1\n");
            f.write("b.txt", "b1\n");
        });
        f.turn("t2", |f| f.write("a.txt", "v2\n"));
        assert_eq!(f.app.pending_turn_reviews.len(), 2);
        assert_eq!(f.app.turn_review_view.active, 0, "a queue review never takes over");

        // t1's a.txt waits for t2's decision; its own b.txt does not.
        f.select("a.txt");
        f.key('r');
        assert_eq!(f.read("a.txt").as_deref(), Some("v2\n"), "nothing written");
        let (msg, _) = f.app.status_message.clone().unwrap();
        assert!(msg.contains("decide it in queue item #2's review first"), "{msg}");
        f.select("b.txt");
        f.key('r');
        assert_eq!(f.read("b.txt").as_deref(), Some("b0\n"));

        // Reject in t2 first: back to t1's version, exactly.
        handle_turn_review_action(&mut f.app, &Action::Tab);
        assert_eq!(f.app.pending_turn_reviews[f.app.turn_review_view.active].set.turn_id, "t2");
        f.select("a.txt");
        f.key('r');
        assert_eq!(f.read("a.txt").as_deref(), Some("v1\n"));

        // Now t1's reject restores the file with no "changed since" question.
        assert_eq!(f.app.pending_turn_reviews[f.app.turn_review_view.active].set.turn_id, "t1");
        f.select("a.txt");
        f.key('r');
        assert_eq!(f.read("a.txt").as_deref(), Some("v0\n"));
        assert!(f.app.pending_turn_reviews.is_empty());
    }

    #[test]
    fn bulk_reject_leaves_blocked_files_undecided() {
        let mut f = Fixture::new();
        f.write("a.txt", "v0\n");
        f.write("b.txt", "b0\n");
        queue_block(&mut f, "t1");
        queue_block(&mut f, "t2");
        f.turn("t1", |f| {
            f.write("a.txt", "v1\n");
            f.write("b.txt", "b1\n");
        });
        f.turn("t2", |f| f.write("a.txt", "v2\n"));
        f.key('R');
        assert_eq!(f.read("b.txt").as_deref(), Some("b0\n"), "b.txt rejected");
        assert_eq!(f.read("a.txt").as_deref(), Some("v2\n"), "a.txt waits");
        let t1 = &f.app.pending_turn_reviews[0];
        assert_eq!(t1.set.turn_id, "t1", "t1 stays open on a.txt");
        assert_eq!(t1.decisions.len(), 1);
    }

    #[test]
    fn a_queue_block_can_be_kept_but_not_rejected_while_a_queue_item_runs() {
        let mut f = Fixture::new();
        f.write("a.txt", "v0\n");
        f.write("b.txt", "b0\n");
        queue_block(&mut f, "t1");
        f.turn("t1", |f| {
            f.write("a.txt", "v1\n");
            f.write("b.txt", "b1\n");
        });
        let next = f.app.queue_panel.queue.add("next prompt", 4).unwrap();
        f.app
            .queue_panel
            .queue
            .start_item(&next, Some("t9".into()), 5);

        f.select("a.txt");
        f.key('r');
        assert_eq!(f.read("a.txt").as_deref(), Some("v1\n"), "reject refused");
        let (msg, _) = f.app.status_message.clone().unwrap();
        assert!(msg.contains("a queue item is running"), "{msg}");
        f.select("b.txt");
        f.key('a');
        assert_eq!(f.app.pending_turn_reviews[0].decisions.len(), 1, "keep works");

        // The phone gets the same answer.
        let reject_all = gaviero_remote::envelope::TurnReviewAction {
            turn_id: "t1".into(),
            action: gaviero_remote::dto::TurnReviewActionKind::RevertAll,
            path: None,
            folder: None,
        };
        let err = super::super::remote::apply_turn_review_action(&mut f.app, &reject_all)
            .unwrap_err();
        assert!(err.message.contains("a queue item is running"), "{}", err.message);
        assert_eq!(f.read("a.txt").as_deref(), Some("v1\n"));

        f.app.queue_panel.queue.finish_item(
            &next,
            gaviero_core::prompt_queue::ItemState::Done,
            None,
            6,
        );
        f.select("a.txt");
        f.key('r');
        assert_eq!(f.read("a.txt").as_deref(), Some("v0\n"));
        assert!(f.app.pending_turn_reviews.is_empty());
    }

    #[test]
    fn an_ordinary_turn_still_takes_the_keyboard_for_its_review() {
        let mut f = Fixture::new();
        f.write("a.txt", "v0\n");
        f.app.focus = Focus::SidePanel;
        f.turn("t1", |f| f.write("a.txt", "v1\n"));
        assert_eq!(f.app.focus, Focus::FileTree);
        let last = f.app.chat_state.conversations[0].messages.last().unwrap();
        assert!(last.content.contains("before sending the next prompt"));
    }

    #[test]
    fn a_queue_block_review_appears_without_taking_the_keyboard() {
        let mut f = Fixture::new();
        f.write("a.txt", "v0\n");
        f.app.focus = Focus::SidePanel;
        queue_block(&mut f, "t1");
        f.turn("t1", |f| f.write("a.txt", "v1\n"));
        assert_eq!(f.app.left_panel, LeftPanelMode::TurnReview);
        assert_eq!(f.app.focus, Focus::SidePanel, "still typing in the side panel");
        let last = f.app.chat_state.conversations[0].messages.last().unwrap();
        assert!(last.content.contains("Queue item #1 changed 1 file"), "{}", last.content);
    }

    #[test]
    fn a_reviewed_turn_can_be_undone_from_history_with_confirmation() {
        let mut f = Fixture::new();
        f.write("a.txt", "v1\n");
        f.turn("t1", |f| f.write("a.txt", "v2\n"));
        f.key('a');
        assert_eq!(f.read("a.txt").as_deref(), Some("v2\n"));

        let first = undo_reviewed_turn(&mut f.app, "t1");
        assert!(first.contains("Press u again"), "{first}");
        assert_eq!(
            f.read("a.txt").as_deref(),
            Some("v2\n"),
            "first press only arms"
        );
        let second = undo_reviewed_turn(&mut f.app, "t1");
        assert!(second.contains("1 file(s) restored"), "{second}");
        assert_eq!(f.read("a.txt").as_deref(), Some("v1\n"));

        // HISTORY counts the file as reverted from now on.
        let log = f.app.history.path().to_path_buf();
        let turn = gaviero_core::history::read_turn(&log, "t1", false).expect("the turn's records");
        assert_eq!((turn.summary.files_kept, turn.summary.files_reverted), (0, 1));
    }

    #[test]
    fn the_phone_can_decide_and_finalize_but_not_prompt_while_pending() {
        use gaviero_remote::dto::{ErrorCode, TurnReviewActionKind as K};
        use gaviero_remote::envelope::TurnReviewAction;

        let mut f = Fixture::new();
        f.write("a.txt", "v1\n");
        f.turn("t1", |f| f.write("a.txt", "v2\n"));
        let conv = f.conv();

        let err = super::super::remote::apply_remote_prompt(&mut f.app, &conv, "next", 1 << 20)
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::TurnReviewPending);
        let snap = super::super::projection::build_snapshot(&f.app);
        assert_eq!(snap.open_turn_reviews.len(), 1);
        assert_eq!(snap.open_turn_reviews[0].files[0].path, "a.txt");

        let act = |action, path: Option<&str>| TurnReviewAction {
            turn_id: "t1".into(),
            action,
            path: path.map(str::to_string),
            folder: None,
        };
        assert_eq!(
            snap.open_turn_reviews[0].files[0].decision,
            gaviero_remote::dto::TurnFileDecision::Pending
        );

        // Rejecting the only file decides the turn: the review ends.
        super::super::remote::apply_turn_review_action(
            &mut f.app,
            &act(K::RevertFile, Some("a.txt")),
        )
        .unwrap();
        assert_eq!(f.read("a.txt").as_deref(), Some("v1\n"));
        assert!(!conv_has_pending_review(&f.app, &conv));
        assert!(
            super::super::projection::build_snapshot(&f.app)
                .open_turn_reviews
                .is_empty()
        );

        let err =
            super::super::remote::apply_turn_review_action(&mut f.app, &act(K::KeepAll, None))
                .unwrap_err();
        assert_eq!(err.code, ErrorCode::UnknownTurnReview);
    }

    #[test]
    fn the_phone_never_overwrites_a_file_changed_after_the_turn() {
        use gaviero_remote::dto::TurnReviewActionKind as K;
        use gaviero_remote::envelope::TurnReviewAction;

        let mut f = Fixture::new();
        f.write("a.txt", "v1\n");
        f.turn("t1", |f| f.write("a.txt", "v2\n"));
        f.write("a.txt", "v3 user\n");
        let reject_all = TurnReviewAction {
            turn_id: "t1".into(),
            action: K::RevertAll,
            path: None,
            folder: None,
        };
        assert!(super::super::remote::apply_turn_review_action(&mut f.app, &reject_all).is_err());
        assert!(super::super::remote::apply_turn_review_action(&mut f.app, &reject_all).is_err());
        assert_eq!(f.read("a.txt").as_deref(), Some("v3 user\n"));
        assert!(conv_has_pending_review(&f.app, &f.conv()));
    }

    #[test]
    fn pending_review_and_decisions_survive_a_restart() {
        let mut f = Fixture::new();
        f.write("a.txt", "a1\n");
        f.write("b.txt", "b1\n");
        f.turn("t1", |f| {
            f.write("a.txt", "a2\n");
            f.write("b.txt", "b2\n");
        });
        f.select("a.txt");
        f.key('r');
        f.app.turn_capture.flush();

        let reopened = Fixture::open(f.root());
        assert_eq!(reopened.pending_turn_reviews.len(), 1);
        let review = &reopened.pending_turn_reviews[0];
        assert_eq!(review.set.turn_id, "t1");
        assert_eq!(review.decisions.len(), 1, "b.txt is still undecided");
        assert_eq!(
            review.decisions.values().next(),
            Some(&FileDecision::Revert),
            "decisions persist with the review"
        );
        assert_eq!(
            f.read("a.txt").as_deref(),
            Some("a1\n"),
            "the reject already applied"
        );
        assert_eq!(reopened.left_panel, LeftPanelMode::TurnReview);
    }
}
