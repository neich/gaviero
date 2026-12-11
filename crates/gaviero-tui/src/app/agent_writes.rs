//! Keep open buffers in line with their files on disk.
//!
//! A file can change on disk for any reason — an agent's tools, a turn review
//! revert, git, a formatter, another editor — and the editor applies one rule
//! whatever the cause:
//!
//! | buffer state    | action                                                   |
//! |-----------------|----------------------------------------------------------|
//! | open + clean    | reload from disk                                         |
//! | open + modified | ask: load the disk version (discarding the unsaved edits)|
//! |                 | or keep the edits                                        |
//! | not open        | nothing (already on disk)                                |
//!
//! A file that is deleted or cannot be read as text is left alone: the buffer
//! keeps its text, and saving writes it back.
//!
//! A report counts as a change only when the disk bytes differ from the
//! buffer's text — and, for a modified buffer, from the disk version its edits
//! are based on (`Buffer::disk_matches_snapshot`). The echo of the editor's own
//! save, a metadata-only event and a repeat of a change already answered are
//! therefore no-ops, with no time windows involved.
//!
//! The question is the DISK CONFLICT dialog ([`DiskConflictDialog`]): one file
//! at a time, in arrival order. Nobody asked for it, so it can land while the
//! user types: it ignores keys for [`SETTLE`] after it appears (or after the
//! file it shows changes) so that a keystroke meant for the buffer can never
//! discard it. Esc keeps the edits.
//!
//! **This module never writes to disk.** Keeping the edits only records the
//! disk version as seen; the next save overwrites it, like any save.
//!
//! Every report funnels through [`reconcile_agent_writes`]: in-process API
//! providers report the set of files they wrote (`ToolAgentEditsPending`), the
//! turn review syncs every file it decides, and the file watcher reports every
//! other change — written in place (`Event::FileChanged`) or replaced by a
//! rename or a delete + create (`Event::FileTreeChanged`).

use super::*;

/// How long the DISK CONFLICT dialog ignores keys after it appears.
pub(super) const SETTLE: std::time::Duration = std::time::Duration::from_secs(1);

/// Where a set of on-disk writes came from, as far as the host can tell.
///
/// Wording only — this never changes what happens to a buffer.
#[derive(Debug, Clone, Copy)]
pub(super) enum WriteOrigin<'a> {
    /// A finished agent turn that reported the set of files it wrote, so the
    /// host knows the edits belong together.
    AgentTurn { source: &'a str },
    /// Files of a finished turn the user just accepted in the turn review.
    /// The agent wrote them and the review lists them, so only open buffers
    /// are worth a word.
    AcceptedTurn,
    /// A single path changed on disk with no attribution (file watcher).
    Unattributed,
}

/// What reconciliation did to one path's buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathSync {
    /// Buffer was clean; it now matches disk.
    Reloaded,
    /// Buffer has unsaved edits and the file changed under them: ask.
    Conflict,
    /// Nothing changed for this buffer: it holds the disk's bytes, or its
    /// edits sit on top of the very version on disk.
    InSync,
    /// The file cannot be read as text (deleted, unreadable, binary).
    Unreadable,
}

/// Bring every open buffer touched by `paths` back in line with disk, then
/// report what happened on the status line. A buffer with unsaved edits whose
/// file changed is queued on the DISK CONFLICT dialog instead.
///
/// Buffers are matched with [`Buffer::paths_refer_to_same_file`] so a path the
/// caller spelled differently (absolute vs. relative, a different workspace
/// root) still finds its buffer.
pub(super) fn reconcile_agent_writes<'a>(
    app: &mut App,
    paths: impl IntoIterator<Item = &'a Path>,
    origin: WriteOrigin<'_>,
) {
    let mut reloaded: Vec<std::path::PathBuf> = Vec::new();
    let mut asked = false;
    let mut total = 0_usize;

    for path in paths {
        total += 1;
        // No buffer: the file was never opened, and disk is already correct.
        let Some(idx) = buffer_index_for(app, path) else {
            continue;
        };
        let buf_path = app.buffers[idx]
            .path
            .clone()
            .unwrap_or_else(|| path.to_path_buf());
        match sync_buffer(app, idx, path) {
            PathSync::Reloaded => reloaded.push(path.to_path_buf()),
            PathSync::Conflict => {
                queue_conflict(app, buf_path);
                asked = true;
            }
            // Whatever was asked about this file has been overtaken (the disk
            // went back to the buffer's base, or to its text).
            PathSync::InSync => drop_conflict(app, &buf_path),
            PathSync::Unreadable => {}
        }
    }

    if let Some(msg) = summarize(&origin, &reloaded, asked, total) {
        app.status_message = Some((msg, std::time::Instant::now()));
    }
}

/// Index of the buffer editing `path`, if the editor has it open.
///
/// A read-only diff tab carries the real file's path too (the turn review and
/// the git panel open one per file), but it holds a diff, not the file: it is
/// never the buffer to reload, and matching it first would leave the editable
/// tab stale. Nor is a tab that shows its file as pictures: it holds no text.
fn buffer_index_for(app: &App, path: &Path) -> Option<usize> {
    app.buffers.iter().position(|b| {
        b.diff_view.is_none()
            && b.document.is_none()
            && b.path
                .as_deref()
                .is_some_and(|buf_path| Buffer::paths_refer_to_same_file(buf_path, path))
    })
}

/// Apply the rule to one buffer.
fn sync_buffer(app: &mut App, idx: usize, path: &Path) -> PathSync {
    let Ok(disk_content) = std::fs::read_to_string(Buffer::resolve_editor_path(path)) else {
        return PathSync::Unreadable;
    };
    let buf = &mut app.buffers[idx];

    if buf.text == disk_content.as_str() {
        buf.note_disk_sync(disk_content);
        return PathSync::InSync;
    }
    if !buf.modified {
        return match buf.reload() {
            Ok(()) => PathSync::Reloaded,
            Err(_) => PathSync::Unreadable,
        };
    }
    // The text differs because of the user's own unsaved edits, on top of the
    // version still on disk: nothing new.
    if buf.disk_matches_snapshot(&disk_content) {
        return PathSync::InSync;
    }
    // `Buffer::reload` replaces the text wholesale and clears the undo stack:
    // only the user may decide to drop their edits.
    PathSync::Conflict
}

fn queue_conflict(app: &mut App, path: std::path::PathBuf) {
    match &mut app.disk_conflict {
        Some(dialog) => {
            if !dialog.paths.contains(&path) {
                dialog.paths.push(path);
            }
        }
        None => {
            app.disk_conflict = Some(DiskConflictDialog {
                paths: vec![path],
                opened_at: std::time::Instant::now(),
            });
        }
    }
}

/// Take `path` off the dialog. When it was the file on screen and another
/// takes its place, the settle window starts again: a key aimed at the first
/// question must not answer the next one.
fn drop_conflict(app: &mut App, path: &Path) {
    let Some(dialog) = &mut app.disk_conflict else {
        return;
    };
    let was_shown = dialog.paths.first().is_some_and(|p| p == path);
    dialog.paths.retain(|p| p != path);
    if dialog.paths.is_empty() {
        app.disk_conflict = None;
    } else if was_shown {
        dialog.opened_at = std::time::Instant::now();
    }
}

// ── DISK CONFLICT dialog ─────────────────────────────────────────────

/// The version a conflicted buffer keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Choice {
    /// Load the disk version; the unsaved edits are discarded.
    Disk,
    /// Keep the unsaved edits; the next save overwrites the disk version.
    Edits,
}

/// Keys while the DISK CONFLICT dialog is open: `d` the disk version, `k` /
/// Esc the edits, `D` / `K` the same for every file waiting. Anything else,
/// and every key during [`SETTLE`], is ignored.
pub(super) fn handle_disk_conflict_key(app: &mut App, key: &crossterm::event::KeyEvent) {
    use crossterm::event::KeyCode;
    let Some(dialog) = &app.disk_conflict else {
        return;
    };
    if dialog.opened_at.elapsed() < SETTLE {
        return;
    }
    let several = dialog.paths.len() > 1;
    let (choice, all) = match key.code {
        KeyCode::Char('d') => (Choice::Disk, false),
        KeyCode::Char('k') | KeyCode::Esc => (Choice::Edits, false),
        KeyCode::Char('D') if several => (Choice::Disk, true),
        KeyCode::Char('K') if several => (Choice::Edits, true),
        _ => return,
    };
    let paths: Vec<std::path::PathBuf> = if all {
        dialog.paths.clone()
    } else {
        dialog.paths.iter().take(1).cloned().collect()
    };
    let mut done = Vec::new();
    let mut failed = Vec::new();
    for path in &paths {
        match resolve(app, path, choice) {
            Ok(()) => done.push(path.clone()),
            Err(why) => failed.push(why),
        }
        drop_conflict(app, path);
    }
    let msg = if !failed.is_empty() {
        failed.join("; ")
    } else {
        match choice {
            Choice::Disk => format!(
                "Loaded {} from disk — unsaved edits discarded",
                list_names(&done)
            ),
            Choice::Edits => format!(
                "Kept your edits to {} — saving overwrites the disk version",
                list_names(&done)
            ),
        }
    };
    app.status_message = Some((msg, std::time::Instant::now()));
}

/// Apply `choice` to the buffer of `path`. A buffer that is gone needs nothing.
fn resolve(app: &mut App, path: &Path, choice: Choice) -> Result<(), String> {
    let Some(idx) = buffer_index_for(app, path) else {
        return Ok(());
    };
    let name = list_names(std::slice::from_ref(&path.to_path_buf()));
    match choice {
        Choice::Disk => app.buffers[idx]
            .reload()
            .map_err(|e| format!("Cannot load {name} from disk ({e}) — your edits were kept")),
        Choice::Edits => {
            // This disk version is now the one the edits are based on, so a
            // later report of it asks nothing; a newer change asks again.
            if let Ok(disk) = std::fs::read_to_string(Buffer::resolve_editor_path(path)) {
                app.buffers[idx].note_disk_sync(disk);
            }
            Ok(())
        }
    }
}

/// `path` as the dialog names it: relative to its workspace folder, else whole.
pub(super) fn conflict_display_path(app: &App, path: &Path) -> String {
    app.workspace
        .roots()
        .into_iter()
        .find_map(|root| path.strip_prefix(root).ok())
        .map(|rel| rel.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|| path.display().to_string())
}

// ── Status line ──────────────────────────────────────────────────────

/// One status line describing the whole reconciliation.
///
/// `None` means there is nothing the user needs to know: no buffer was
/// reloaded and either the DISK CONFLICT dialog is asking, or the caller is
/// the watcher reporting a change to a file the editor does not hold open
/// (which would otherwise spam the status bar on every build artefact, log
/// rotation, and `git` operation).
fn summarize(
    origin: &WriteOrigin<'_>,
    reloaded: &[std::path::PathBuf],
    asked: bool,
    total: usize,
) -> Option<String> {
    let actor = match origin {
        WriteOrigin::AgentTurn { source } => (*source).to_string(),
        WriteOrigin::AcceptedTurn => "the agent".to_string(),
        WriteOrigin::Unattributed => "an external writer".to_string(),
    };

    if !reloaded.is_empty() {
        return Some(format!(
            "{actor} changed {} — reloaded to match disk",
            list_names(reloaded)
        ));
    }
    if asked {
        return None;
    }
    // Only a known turn reports files the editor does not hold open; the
    // transcript already lists them, so keep this to a bare count.
    match origin {
        WriteOrigin::AgentTurn { .. } if total > 0 => Some(format!(
            "{actor} wrote {total} file{} — none open in the editor",
            if total == 1 { "" } else { "s" }
        )),
        _ => None,
    }
}

/// Join up to three file names for a status line, eliding the rest.
fn list_names(paths: &[std::path::PathBuf]) -> String {
    const MAX: usize = 3;
    let mut names: Vec<String> = paths
        .iter()
        .take(MAX)
        .map(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.display().to_string())
        })
        .collect();
    if paths.len() > MAX {
        names.push(format!("+{} more", paths.len() - MAX));
    }
    names.join(", ")
}
