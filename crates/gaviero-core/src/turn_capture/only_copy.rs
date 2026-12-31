//! Changes that a reject may not take back: the file holds what was somewhere
//! else before the turn, and the review cannot bring that back there. Somebody
//! else can have used the old name since, or put something in its way, or it was
//! in a place that no review covers.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use super::chain::count_lines;
use super::changeset::{BlobRef, FileChange};
use super::manifest::Manifest;
use super::store::BlobStore;
use super::versions::says_something;
use super::walk::{CaptureScope, FileId, Observed, Places, made_ns};

/// What a refusal calls a place that nothing is known of.
const ELSEWHERE: &str = "a place that no review covers";

/// The clock of a file system can be this much behind.
const LATE_NS: i64 = 100_000_000;

/// A file that was there before the turn.
pub(super) struct Old {
    /// Its name in a review.
    rel: String,
    held: BlobRef,
}

/// Those of `files` that were there before the turn.
pub(super) fn old_files(files: &[FileChange]) -> HashMap<PathBuf, Old> {
    let old = |c: &FileChange| Some(Old { rel: c.rel.clone(), held: c.before.clone()? });
    files.iter().filter_map(|c| Some((c.path.clone(), old(c)?))).collect()
}

/// The same files by what they held, without the empty ones.
pub(super) fn texts(files: &[FileChange]) -> HashMap<String, Vec<PathBuf>> {
    let mut texts: HashMap<String, Vec<PathBuf>> = HashMap::new();
    for c in files {
        if let Some(before) = c.before.as_ref().filter(|b| b.size > 0)
            && let Some(hash) = &before.sha256
        {
            texts.entry(hash.clone()).or_default().push(c.path.clone());
        }
    }
    texts
}

/// Where a file, or the one it is a copy of, was before the turn.
pub(super) enum Origin {
    /// It had this name in the baseline.
    Listed(PathBuf),
    /// Not in the baseline: what to call the place.
    Elsewhere(String),
}

/// Tells where a file was when the turn began.
pub(super) struct Origins<'a> {
    baseline: &'a Manifest,
    places: &'a Places,
    roots: &'a [PathBuf],
    started_ns: i64,
    /// The names in the baseline; `None` when a [`FileId`] tells nothing.
    names: Option<HashMap<FileId, &'a Path>>,
}

impl<'a> Origins<'a> {
    /// `baseline` and `places`: as they were at `started_ns`. `now`: the files
    /// that are there since.
    pub fn new(
        baseline: &'a Manifest,
        places: &'a Places,
        scope: &'a CaptureScope,
        started_ns: i64,
        now: &BTreeMap<PathBuf, Observed>,
    ) -> Self {
        // Not every file system gives a file the same number for good. Then it
        // tells nothing.
        let has_new_number = |(path, now): (&PathBuf, &Observed)| {
            let Some(was) = baseline.entries.get(path) else { return false };
            // A new name would count as a change.
            was.id != now.id && was.changed_ns == now.changed_ns
        };
        let keeps_numbers = !now.iter().any(has_new_number);
        let names = baseline.in_scope(&scope.roots);
        let names = names.filter_map(|(path, e)| Some((e.id?, path.as_path()))).collect();
        let names = Some(names).filter(|_| keeps_numbers);
        Self { baseline, places, roots: &scope.roots, started_ns, names }
    }

    /// Whether the file `path` says itself that it was made in the turn, and not
    /// that it is a copy of an older one ([`made_ns`]).
    pub fn is_new(&self, path: &Path) -> bool {
        let made_ns = path.symlink_metadata().ok().and_then(|meta| made_ns(&meta));
        self.names.is_some() && made_ns.is_some_and(|made| made >= self.started_ns)
    }

    /// By the file itself: a new name changes neither its number nor when it was
    /// born. `None`: it was made since, or nothing says which one it is.
    pub fn of_file(&self, path: &Path) -> Option<Origin> {
        let names = self.names.as_ref()?;
        let id = FileId::of_only_name(&path.symlink_metadata().ok()?)?;
        if let Some(name) = names.get(&id) {
            return Some(Origin::Listed(name.to_path_buf()));
        }
        let is_old = id.born_ns < self.started_ns - LATE_NS;
        is_old.then(|| Origin::Elsewhere(ELSEWHERE.into()))
    }

    /// By the key that it had in the traces.
    pub fn of_key(&self, key: &str) -> Origin {
        let names: Vec<PathBuf> = self.places.listed(Path::new(key)).collect();
        if let Some(name) = names.iter().find(|name| self.baseline.entries.contains_key(*name)) {
            return Origin::Listed(name.clone());
        }
        let rel = |name: &PathBuf| self.roots.iter().find_map(|root| name.strip_prefix(root).ok().map(Path::to_path_buf));
        let shown = names.iter().find_map(rel).unwrap_or_else(|| key.into());
        Origin::Elsewhere(shown.to_string_lossy().into_owned())
    }
}

/// What a reject does to each file that others changed too. `None`: it is
/// refused.
pub(super) type Rests = HashMap<PathBuf, Option<Rest>>;

pub(super) struct Rest {
    /// What it leaves; `None` = no file.
    pub text: Option<String>,
    /// It takes away lines that are older than the turn.
    pub takes_old: bool,
}

impl Rest {
    fn text(&self) -> &str {
        self.text.as_deref().unwrap_or_default()
    }
}

/// Lines, and how many there are of each.
type Lines = HashMap<Vec<u8>, usize>;

/// Mark these changes in `files` ([`FileChange::only_copy_of`]). `old`: the
/// [`old_files`] of every change, in the review or not.
pub(super) fn mark(
    store: &BlobStore,
    files: &mut [FileChange],
    old: &HashMap<PathBuf, Old>,
    rests: &Rests,
    came_from: impl Fn(&FileChange) -> Option<Origin>,
) {
    let (mut open, mut marked) = (Vec::new(), Vec::new());
    for (i, c) in files.iter().enumerate().filter(|(_, c)| c.after.is_some() && c.revertible) {
        match came_from(c) {
            Some(Origin::Listed(name)) if name != c.path => {
                let Some(first) = old.get(&name) else { continue };
                let taken = taken(store, first, c, rests);
                if taken.as_ref().is_none_or(|lines| !lines.is_empty()) {
                    open.push((i, name, taken));
                }
            }
            Some(Origin::Elsewhere(place)) => {
                let takes_old = |rest: &Rest| rest.takes_old || rest.text.is_none();
                if rests.get(&c.path).is_none_or(|rest| rest.as_ref().is_some_and(takes_old)) {
                    marked.push((i, place));
                }
            }
            _ => {}
        }
    }
    let by_path: HashMap<PathBuf, usize> =
        files.iter().enumerate().map(|(i, c)| (c.path.clone(), i)).collect();
    // A change that cannot be taken back can be the reason for another one.
    loop {
        for (i, place) in marked {
            files[i].only_copy_of = Some(place);
            files[i].revertible = false;
        }
        let change = |path: &Path| by_path.get(path).map(|i| &files[*i]);
        let comes_back = |name: &Path, taken: &Option<Lines>| {
            let first = change(name).filter(|c| c.revertible);
            first.is_some_and(|c| !is_blocked(c, &change) && has_back(rests.get(name), taken))
        };
        let (keep, lost): (Vec<_>, Vec<_>) =
            open.into_iter().partition(|(_, name, taken)| comes_back(name, taken));
        if lost.is_empty() {
            return;
        }
        marked = lost.into_iter().map(|(i, name, _)| (i, old[&name].rel.clone())).collect();
        open = keep;
    }
}

/// The lines of `first` that a reject of `c`, which is that file under another
/// name or a copy of it, takes away. `None`: not known.
fn taken(store: &BlobStore, first: &Old, c: &FileChange, rests: &Rests) -> Option<Lines> {
    let stays = match rests.get(&c.path) {
        Some(None) => return Some(Lines::new()),
        Some(Some(rest)) => rest.text(),
        None => "",
    };
    let text = |blob: &BlobRef| store.get(blob.sha256.as_deref()?).ok();
    let (first, held) = (text(&first.held)?, text(c.after.as_ref()?)?);
    let [first, held, stays] = [&first, &held, stays.as_bytes()].map(count_lines);
    let any = first.keys().any(|line| says_something(line));
    let lines = first.iter().filter(|(line, _)| !any || says_something(line));
    let taken = lines.map(|(line, had)| {
        let [held, stays] = [&held, &stays].map(|text| text.get(line).copied().unwrap_or(0));
        (line.to_vec(), held.saturating_sub(stays).min(*had))
    });
    Some(taken.filter(|(_, n)| *n > 0).collect())
}

/// Whether a reject of the file that had the lines `taken` brings them back.
/// `rest`: what it leaves, if others changed that file too.
fn has_back(rest: Option<&Option<Rest>>, taken: &Option<Lines>) -> bool {
    let (rest, taken) = match (rest, taken) {
        (None, _) => return true, // all of it comes back
        (Some(Some(rest)), Some(taken)) => (rest.text(), taken),
        _ => return false,
    };
    let rest = count_lines(rest.as_bytes());
    taken.iter().all(|(line, n)| rest.get(&**line).is_some_and(|there| there >= n))
}

/// Something has taken the place of the deleted file `c` or of a folder above
/// it, and stays there whatever is rejected. `change`: what the review has for
/// a path.
fn is_blocked<'a>(c: &FileChange, change: &impl Fn(&Path) -> Option<&'a FileChange>) -> bool {
    if c.after.is_some() {
        return false;
    }
    let goes_away = |path: &Path| {
        change(path).is_some_and(|c| c.before.is_none() && c.shared_with.is_empty() && c.revertible)
    };
    let stays = |path: &Path| {
        path.symlink_metadata().is_ok_and(|m| !m.is_dir()) && !goes_away(path)
    };
    let mut above = c.path.ancestors().skip(1).take_while(|folder| **folder != *c.root);
    let mut inside = walkdir::WalkDir::new(&c.path).min_depth(1).into_iter().flatten();
    above.any(stays) || (c.path.is_dir() && inside.any(|entry| stays(entry.path())))
}
