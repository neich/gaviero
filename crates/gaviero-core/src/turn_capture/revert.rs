//! Going back: restore a file (or some of its hunks) to its pre-turn state.
//!
//! Restores are byte-exact — the stored pre-turn blob is written back as is —
//! and every write is tmp-file + rename and recorded in the
//! [`HostWriteLedger`](super::HostWriteLedger), so a concurrent turn's end
//! scan does not attribute the revert to its agent.
//!
//! A revert refuses to overwrite a file that changed after the turn ended
//! ([`RevertOutcome::Drifted`]) unless the caller passes `force` — the user's
//! confirmation that later edits may be lost.
//!
//! A file that somebody else changed during the turn too
//! ([`FileChange::shared_with`]) is never restored: only the turn's own lines
//! are taken back ([`undo_own_lines`]), or nothing at all when they cannot be
//! told apart ([`RevertOutcome::Entangled`]), and `force` changes nothing
//! about that. Nor is a file restored through a link that has taken the place
//! of its folder: that would overwrite another file. And a new file that holds
//! what was under another name before the turn is not deleted when nothing can
//! bring that back there ([`FileChange::only_copy_of`]).

use std::path::Path;

use anyhow::{Context, Result};

use crate::diff_engine::{compute_hunks, push_lines, split_lines};
use crate::types::DiffHunk;
use crate::write_claims::{real_path, resolve_folder};

use super::authors::{Author, Entangled, Row, Weave};
use super::chain;
use super::changeset::{AuthorStep, FileChange};
use super::store::{hash_bytes, hash_file, restore_write};
use super::{MAX_BLOB_BYTES, TurnCapture};

/// Who made what a file holds beyond the end of the turn.
const LATER: &str = "a later change";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RevertOutcome {
    Reverted,
    /// The file already holds its pre-turn state.
    AlreadyAtBefore,
    /// The file changed after the turn ended; not reverted (pass `force`).
    Drifted,
    NotRevertible(String),
    /// The turn's changes do not come off without somebody else's.
    Entangled(Entangled),
}

impl std::fmt::Display for Entangled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.lines.is_empty() {
            return write!(f, "{} changed it too, and the changes cannot be told apart", self.with);
        }
        let lines: Vec<String> = self.lines.iter().map(|l| format!("\"{l}\"")).collect();
        write!(f, "{} changed the same lines: {}", self.with, lines.join(", "))
    }
}

fn current_hash(path: &Path) -> Result<Option<String>> {
    match std::fs::metadata(path) {
        Ok(m) if m.is_file() => hash_file(path).map(Some),
        Ok(_) => Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("stat of {}", path.display())),
    }
}

/// The file no longer holds what the turn left (edited since, or reverted).
/// Unknown hashes (stat-only tracking) count as not drifted.
pub fn has_drifted(change: &FileChange) -> bool {
    let Ok(current) = current_hash(&change.path) else {
        return true;
    };
    match &change.after {
        None => current.is_some(),
        Some(after) => match &after.sha256 {
            Some(h) => current.as_deref() != Some(h.as_str()),
            None => false,
        },
    }
}

/// Take back what the turn did to a file: the whole file goes back to its
/// pre-turn state (an added one is deleted), a shared one loses the turn's own
/// lines.
pub fn revert_file(cap: &TurnCapture, change: &FileChange, force: bool) -> Result<RevertOutcome> {
    if !change.shared_with.is_empty() {
        return undo_own_lines(cap, change);
    }
    restore_whole(cap, change, force)
}

/// Take back only what the turn's agent changed, and keep what others changed,
/// during the turn and since. For a file nobody shares, [`RevertOutcome::Drifted`]
/// says that this works only with text whose versions are all known.
pub fn undo_own_lines(cap: &TurnCapture, change: &FileChange) -> Result<RevertOutcome> {
    if !change.revertible {
        return Ok(why_not_revertible(change));
    }
    if leads_elsewhere(change) {
        return Ok(RevertOutcome::NotRevertible(LINKED.into()));
    }
    let unclear = || match as_a_whole(change) {
        Some(entangled) => RevertOutcome::Entangled(entangled),
        None => RevertOutcome::Drifted,
    };
    let own_only;
    let steps = if change.shared_with.is_empty() {
        let after = change.after.clone();
        own_only = [AuthorStep { author: Author::Own, after, moved_here: false }];
        &own_only[..]
    } else {
        &change.steps[..]
    };
    let Some(mut weave) = weave(cap, change, steps) else {
        return Ok(unclear());
    };

    let on_disk = match std::fs::metadata(&change.path) {
        Ok(m) if m.is_file() && m.len() <= MAX_BLOB_BYTES => {
            let bytes = std::fs::read(&change.path)
                .with_context(|| format!("reading {}", change.path.display()))?;
            match String::from_utf8(bytes) {
                Ok(text) => Some(text),
                Err(_) => return Ok(unclear()),
            }
        }
        // A folder that has taken the name of a file: that is gone.
        Ok(m) if m.is_dir() => None,
        Ok(_) => return Ok(unclear()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(e).with_context(|| format!("stat of {}", change.path.display()));
        }
    };
    let hash = on_disk.as_ref().map(|text| hash_bytes(text.as_bytes()));
    if hash.as_deref() != change.after_hash() {
        // Taken back before: that is no change by somebody else.
        if weave.without_own().is_ok_and(|text| text == on_disk) {
            return Ok(RevertOutcome::AlreadyAtBefore);
        }
        let brought = weave.brought_old();
        weave.step(Author::Other(LATER.into()), on_disk.as_deref());
        if weave.brought_old() > brought {
            // The turn had moved another file here, somebody took that away,
            // and it is back: this can be the only place that has it.
            return Ok(RevertOutcome::Entangled(Entangled { with: LATER.into(), lines: Vec::new() }));
        }
    }

    match weave.without_own() {
        Err(entangled) => Ok(RevertOutcome::Entangled(entangled)),
        Ok(text) if text == on_disk => Ok(RevertOutcome::AlreadyAtBefore),
        Ok(text) => Ok(match replace(cap, change, on_disk.as_deref(), text.as_deref())? {
            true => RevertOutcome::Reverted,
            false => unclear(),
        }),
    }
}

/// Give the file `text` in place of `found` (`None` = no file). False, and
/// nothing done, when it holds something else: somebody is writing it right now.
pub(super) fn replace(
    cap: &TurnCapture,
    change: &FileChange,
    found: Option<&str>,
    text: Option<&str>,
) -> Result<bool> {
    if current_hash(&change.path)? != found.map(|text| hash_bytes(text.as_bytes())) {
        return Ok(false);
    }
    match text {
        None => remove(cap, &change.path)?,
        Some(text) => {
            // A file that comes back has the mode it had.
            let mode = match found {
                None => change.before.as_ref().and_then(|b| b.mode),
                Some(_) => None,
            };
            write_back(cap, &change.path, text.as_bytes(), mode)?;
        }
    }
    Ok(true)
}

/// Every line of a shared file, changed ones with who changed them; `None`
/// when nobody shares it or its versions are not all known.
pub fn labelled_rows(cap: &TurnCapture, change: &FileChange) -> Option<Vec<Row>> {
    Some(weave(cap, change, &change.steps)?.rows())
}

/// `None` when a version is missing: there are no steps, or no text for one.
fn weave(cap: &TurnCapture, change: &FileChange, steps: &[AuthorStep]) -> Option<Weave> {
    if change.binary || steps.is_empty() {
        return None;
    }
    chain::weave(cap.store(), change.before.as_ref(), steps)
}

/// What to say of a shared file that cannot be taken apart.
fn as_a_whole(change: &FileChange) -> Option<Entangled> {
    let with = change.shared_with.first()?.clone();
    Some(Entangled { with, lines: Vec::new() })
}

const NO_COPY: &str = "pre-turn content was not stored (file over 8 MiB, past the baseline cap, \
                       or ignored when the turn started)";

const LINKED: &str = "a folder above it is a symbolic link now, and the file that its name opens \
                      is another one";

/// The file is gone, and what its name opens is somewhere else: a link has
/// taken the place of a folder above it.
fn leads_elsewhere(change: &FileChange) -> bool {
    let place = match (&change.place, &change.after) {
        (Some(place), _) => place.clone(),
        // From a review saved by an older gaviero. Not `rel`: that is text, and
        // a name need not be valid UTF-8.
        (None, None) => {
            let rel = change.path.strip_prefix(&change.root).unwrap_or(&change.path);
            resolve_folder(&change.root).join(rel)
        }
        (None, Some(_)) => return false,
    };
    change.path.is_file() && real_path(&change.path) != place
}

fn why_not_revertible(change: &FileChange) -> RevertOutcome {
    RevertOutcome::NotRevertible(match &change.only_copy_of {
        Some(old) => format!(
            "it can hold what was in {old} before the turn, and this review cannot bring that back \
             there: a reject could delete the only copy"
        ),
        None => NO_COPY.into(),
    })
}

/// Put back what was there before the turn, whoever changed the file.
pub(crate) fn restore_whole(
    cap: &TurnCapture,
    change: &FileChange,
    force: bool,
) -> Result<RevertOutcome> {
    let current = current_hash(&change.path)?;
    let at_before = match &change.before {
        None => current.is_none(),
        Some(b) => b.sha256.is_some() && current.as_deref() == b.sha256.as_deref(),
    };
    if at_before {
        return Ok(RevertOutcome::AlreadyAtBefore);
    }
    if !change.revertible {
        return Ok(why_not_revertible(change));
    }
    if leads_elsewhere(change) {
        return Ok(RevertOutcome::NotRevertible(LINKED.into()));
    }
    if !force && has_drifted(change) {
        return Ok(RevertOutcome::Drifted);
    }
    match &change.before {
        None => remove(cap, &change.path)?,
        Some(b) => {
            let hash = b.sha256.as_deref().expect("revertible implies a hash");
            let bytes = cap.store().get(hash)?;
            // The pre-turn mode too: a deleted script comes back executable.
            write_back(cap, &change.path, &bytes, b.mode)?;
        }
    }
    Ok(RevertOutcome::Reverted)
}

fn remove(cap: &TurnCapture, path: &Path) -> Result<()> {
    cap.host_write_begins(path);
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("removing {}", path.display())),
    }
    cap.record_host_write(path, None);
    Ok(())
}

/// `mode`: the permission bits to give the file, `None` to keep the current
/// file's (see [`restore_write`]).
fn write_back(cap: &TurnCapture, path: &Path, bytes: &[u8], mode: Option<u32>) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    remove_empty_folders(path);
    cap.host_write_begins(path);
    restore_write(path, bytes, mode)?;
    cap.record_host_write(path, Some(bytes));
    Ok(())
}

/// A folder took the name of a file, and nothing is in it anymore but other
/// empty folders: remove them.
fn remove_empty_folders(path: &Path) {
    let all: Vec<_> = walkdir::WalkDir::new(path).contents_first(true).into_iter().collect();
    let is_folder = |entry: &walkdir::Result<walkdir::DirEntry>| {
        entry.as_ref().is_ok_and(|entry| entry.file_type().is_dir())
    };
    if !path.is_symlink() && all.iter().all(is_folder) {
        for folder in all.iter().flatten() {
            let _ = std::fs::remove_dir(folder.path());
        }
    }
}

fn stored_text(cap: &TurnCapture, side: Option<&super::BlobRef>) -> Option<String> {
    match side {
        None => Some(String::new()),
        Some(b) if b.stored => {
            let bytes = cap.store().get(b.sha256.as_deref()?).ok()?;
            String::from_utf8(bytes).ok()
        }
        Some(_) => None,
    }
}

/// Hunks from pre-turn to post-turn content, or `None` when the change only
/// supports whole-file decisions (binary, deleted, or content not stored).
pub fn file_hunks(cap: &TurnCapture, change: &FileChange) -> Option<Vec<DiffHunk>> {
    // A deleted file has no post-turn text to hunk against: whole-file only.
    change.after.as_ref()?;
    let (before, after) = file_texts(cap, change)?;
    Some(compute_hunks(&before, &after))
}

/// Both sides of a change as text, for callers that render the diff themselves
/// (a side with no content reads as empty: an added file has no pre-turn text,
/// a deleted one no post-turn text).
///
/// `None` as a whole means there is no text to compare: a binary file, or a side
/// whose content the blob store does not hold (over [`super::MAX_BLOB_BYTES`],
/// or reclaimed by GC past [`super::RETAINED_TURNS`]).
pub fn file_texts(cap: &TurnCapture, change: &FileChange) -> Option<(String, String)> {
    if change.binary {
        return None;
    }
    Some((
        stored_text(cap, change.before.as_ref())?,
        stored_text(cap, change.after.as_ref())?,
    ))
}

/// Revert only the hunks at `revert` (indices into [`file_hunks`]).
pub fn revert_hunks(
    cap: &TurnCapture,
    change: &FileChange,
    revert: &[usize],
    force: bool,
) -> Result<RevertOutcome> {
    if let Some(entangled) = as_a_whole(change) {
        return Ok(RevertOutcome::Entangled(entangled));
    }
    let Some(hunks) = file_hunks(cap, change) else {
        return Ok(RevertOutcome::NotRevertible(
            "per-hunk revert needs stored text on both sides".into(),
        ));
    };
    if hunks.is_empty() || (0..hunks.len()).all(|i| revert.contains(&i)) {
        return revert_file(cap, change, force);
    }
    if leads_elsewhere(change) {
        return Ok(RevertOutcome::NotRevertible(LINKED.into()));
    }
    if !force && has_drifted(change) {
        return Ok(RevertOutcome::Drifted);
    }
    let after = stored_text(cap, change.after.as_ref()).expect("file_hunks checked");
    let content = splice(&after, &hunks, revert);
    // Partly reverted: the file stays the one the turn left, mode included.
    write_back(cap, &change.path, content.as_bytes(), None)?;
    Ok(RevertOutcome::Reverted)
}

/// Rebuild `after` with the hunks at `revert` replaced by their pre-turn text.
/// Bytes outside the reverted hunks are exact.
fn splice(after: &str, hunks: &[DiffHunk], revert: &[usize]) -> String {
    let lines = split_lines(after);
    let left = |from: usize, to: usize| lines.get(from..to).unwrap_or_default().iter();
    let mut out = String::with_capacity(after.len());
    let mut at = 0;
    for (i, h) in hunks.iter().enumerate() {
        let (start, end) = h.proposed_range;
        left(at, start).for_each(|line| push_lines(&mut out, line));
        push_lines(&mut out, if revert.contains(&i) { &h.original_text } else { &h.proposed_text });
        at = end;
    }
    left(at, lines.len()).for_each(|line| push_lines(&mut out, line));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splice_reverts_selected_hunks_exactly() {
        let before = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk\nl\n";
        let after = "a\nB\nc\nd\ne\nf\ng\nh\ni\nj\nK\nl";
        let hunks = compute_hunks(before, after);
        assert_eq!(hunks.len(), 2, "{hunks:?}");
        assert_eq!(splice(after, &hunks, &[]), after);
        assert_eq!(
            splice(after, &hunks, &[0]),
            "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\nK\nl"
        );
        assert_eq!(
            splice(after, &hunks, &[1]),
            "a\nB\nc\nd\ne\nf\ng\nh\ni\nj\nk\nl\n"
        );
        assert_eq!(splice(after, &hunks, &[0, 1]), before);
    }

    #[test]
    fn splice_and_the_write_gate_agree() {
        use crate::types::HunkStatus;
        use crate::write_gate::{WriteGatePipeline, assemble_final_content};
        for (n, (before, after)) in crate::diff_engine::random_pairs().enumerate() {
            let hunks = compute_hunks(&before, &after);
            let all: Vec<usize> = (0..hunks.len()).collect();
            let told = || format!("{before:?} to {after:?}");
            assert_eq!(splice(&after, &hunks, &[]), after, "{}", told());
            assert_eq!(splice(&after, &hunks, &all), before, "{}", told());
            let some: Vec<usize> = all.into_iter().filter(|i| (n >> i) & 1 == 1).collect();
            let path = Path::new("f.txt");
            let mut p = WriteGatePipeline::build_proposal(1, "a", None, path, &before, &after);
            for (i, h) in p.structural_hunks.iter_mut().enumerate() {
                let taken_back = some.contains(&i);
                h.status = if taken_back { HunkStatus::Rejected } else { HunkStatus::Accepted };
            }
            let written = assemble_final_content(&p);
            assert_eq!(splice(&after, &hunks, &some), written, "without {some:?}: {}", told());
        }
    }
}
