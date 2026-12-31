//! Stat-only walk of the capture scope.
//!
//! Honours `.gitignore` / `.ignore` files as plain pattern files
//! (`require_git(false)` — no repository needed) plus the host's
//! `files.exclude` globs, and always skips `.git/` and `.gaviero/`. Five
//! carve-outs are added back because an agent changing them is exactly what a
//! reviewer must see:
//!
//! * `<root>/.gaviero/settings.json` — tool permissions live there;
//! * `<root>/.gaviero/dsl/` — workflow scripts, which launch agents;
//! * `<root>/.gaviero/skills/` — skills, injected into agent prompts;
//! * sensitive paths (`.env`, keys, credentials — [`sensitive_match`]), which
//!   are usually gitignored. Every walked directory is swept for direct
//!   children with a sensitive name, and a sensitive directory is listed whole;
//! * the folders in [`CaptureScope::include_ignored`] (the user's
//!   `turnReview.includeIgnored`), walked whole whether or not an ignore file
//!   hides them — `files.exclude` still applies inside them.
//!
//! What stays out of the listing is remembered too ([`Hidden`]): once a rule
//! is gone, a later walk lists files that were there all along.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use ignore::WalkBuilder;
use ignore::gitignore::{Gitignore, GitignoreBuilder};

use crate::scope_enforcer::sensitive_match;

/// What a turn's capture covers.
#[derive(Debug, Clone, Default)]
pub struct CaptureScope {
    /// Workspace folder roots (absolute).
    pub roots: Vec<PathBuf>,
    /// `files.exclude` patterns (gitignore syntax), applied to every root.
    pub excludes: Vec<String>,
    /// Gitignored folders to capture anyway, root-relative (`plans`,
    /// `docs/private`). Each is looked up under every root; a folder missing
    /// from a root is skipped.
    pub include_ignored: Vec<String>,
}

/// One file seen by the walk.
#[derive(Debug, Clone)]
pub struct Observed {
    pub path: PathBuf,
    pub root: PathBuf,
    /// Root-relative path with `/` separators.
    pub rel: String,
    pub size: u64,
    pub mtime_ns: i64,
    /// Unix permission bits; `None` elsewhere.
    pub mode: Option<u32>,
    /// See [`changed_ns`].
    pub changed_ns: Option<i64>,
    pub id: Option<FileId>,
}

/// When the file or its metadata last changed. On Unix this is the ctime,
/// which, unlike the mtime, no program can set back, and which a new name
/// changes too.
pub(super) fn changed_ns(meta: &std::fs::Metadata) -> Option<i64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.ctime().checked_mul(1_000_000_000)?.checked_add(meta.ctime_nsec())
    }
    #[cfg(not(unix))]
    {
        let latest = meta.modified().ok()?.max(meta.created().ok()?);
        i64::try_from(latest.duration_since(UNIX_EPOCH).ok()?.as_nanos()).ok()
    }
}

/// Which file it is, under whatever name. The number of a file that is gone
/// can be used again, for one that is born later.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileId {
    device: u64,
    number: u64,
    pub born_ns: i64,
}

impl FileId {
    /// `None` where the system does not say. Windows can give a new file the
    /// time of an earlier one with its name, so it does not count.
    pub fn of(meta: &std::fs::Metadata) -> Option<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let born = meta.created().ok()?.duration_since(UNIX_EPOCH).ok()?;
            let born_ns = i64::try_from(born.as_nanos()).ok()?;
            Some(Self { device: meta.dev(), number: meta.ino(), born_ns })
        }
        #[cfg(not(unix))]
        {
            let _ = meta;
            None
        }
    }

    /// [`Self::of`] a file that has no other name.
    pub fn of_only_name(meta: &std::fs::Metadata) -> Option<Self> {
        #[cfg(unix)]
        if std::os::unix::fs::MetadataExt::nlink(meta) != 1 {
            return None;
        }
        Self::of(meta)
    }
}

/// Where the walk enters a folder, and where that folder really is: it can be
/// a link, the only ones that the walk follows. A review names a file by the
/// first, the traces, claims and [`super::HostWriteLedger`] by the second.
pub(super) struct Places {
    /// `(entered, real)`, the innermost first.
    folders: Vec<(PathBuf, PathBuf)>,
}

impl Places {
    pub fn new(scope: &CaptureScope) -> Self {
        let mut entered = Vec::new();
        for root in &scope.roots {
            let state = root.join(".gaviero");
            let included = scope.include_ignored.iter();
            entered.extend(included.filter_map(|folder| included_path(root, folder)));
            entered.extend(GAVIERO_CONTENT_DIRS.iter().map(|sub| state.join(sub)));
            entered.extend([state, root.clone()]);
        }
        entered.sort_by_key(|folder| std::cmp::Reverse(folder.components().count()));
        let real = |folder: PathBuf| {
            let real = crate::write_claims::resolve_folder(&folder);
            (folder, real)
        };
        Self { folders: entered.into_iter().map(real).collect() }
    }

    /// Where the file `path` of a review really is, or was.
    pub fn real(&self, path: &Path) -> PathBuf {
        let mut below = self.folders.iter().filter_map(|(entered, real)| {
            Some(real.join(path.strip_prefix(entered).ok()?))
        });
        below.next().unwrap_or_else(|| path.to_path_buf())
    }

    /// The names a review can have for the file that is really at `path`.
    pub fn listed(&self, path: &Path) -> impl Iterator<Item = PathBuf> {
        self.folders.iter().filter_map(move |(entered, real)| {
            Some(entered.join(path.strip_prefix(real).ok()?))
        })
    }
}

/// Directory names never descended into.
const ALWAYS_SKIPPED: &[&str] = &[".git", ".gaviero"];

/// What the walk did not list, so a later walk can tell "new" from
/// "was there, hidden by an ignore rule".
#[derive(Debug, Clone, Default)]
pub struct Hidden {
    /// Directories some walk entered.
    walked: HashSet<PathBuf>,
    /// Entries of those directories that no walk listed.
    skipped: HashSet<PathBuf>,
}

impl Hidden {
    /// Whether `path`, or a folder above it, was there and not listed.
    pub fn contains(&self, path: &Path) -> bool {
        for p in path.ancestors() {
            if self.skipped.contains(p) {
                return true;
            }
            if self.walked.contains(p) {
                return false;
            }
        }
        false
    }
}

/// What the walks have come across so far.
#[derive(Default)]
struct Seen {
    observed: BTreeMap<PathBuf, Observed>,
    walked: HashSet<PathBuf>,
    /// Entries a walk yielded that are neither a folder nor in `observed`:
    /// symlinks, sockets, files that vanished.
    other: HashSet<PathBuf>,
    /// Every entry of the folders yielded in [`walk_root`], listed or not.
    children: Vec<PathBuf>,
}

/// Walk every root. Output is keyed by absolute path, so overlapping roots,
/// included folders and the sensitive sweep cannot produce duplicates.
pub fn walk(scope: &CaptureScope) -> BTreeMap<PathBuf, Observed> {
    walk_with_hidden(scope).0
}

/// [`walk`], plus what it left out. The second part is settled after all
/// roots are walked: one root's ignored folder can be another root, or an
/// included folder.
pub fn walk_with_hidden(scope: &CaptureScope) -> (BTreeMap<PathBuf, Observed>, Hidden) {
    let mut seen = Seen::default();
    for root in &scope.roots {
        walk_root(root, scope, &mut seen);
    }
    let Seen {
        observed,
        walked,
        other,
        mut children,
    } = seen;
    children.retain(|p| !observed.contains_key(p) && !walked.contains(p) && !other.contains(p));
    let hidden = Hidden {
        walked,
        skipped: children.into_iter().collect(),
    };
    (observed, hidden)
}

fn walk_root(root: &Path, scope: &CaptureScope, seen: &mut Seen) {
    let excluder = build_excluder(root, &scope.excludes);
    let filter_root = root.to_path_buf();
    let filter_excluder = excluder.clone();
    let walker = WalkBuilder::new(root)
        .hidden(false)
        .parents(true)
        .ignore(true)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(false)
        .require_git(false)
        .follow_links(false)
        .filter_entry(move |entry| {
            let is_dir = entry.file_type().is_some_and(|t| t.is_dir());
            if is_dir && always_skipped(entry.file_name()) {
                return false;
            }
            !is_excluded(&filter_excluder, &filter_root, entry.path(), is_dir)
        })
        .build();

    for entry in walker.flatten() {
        let Some(file_type) = entry.file_type() else {
            continue;
        };
        // The walk starts at a folder, also when that is a link to one.
        if file_type.is_dir() || entry.depth() == 0 {
            seen.walked.insert(entry.path().to_path_buf());
            sweep_dir(seen, root, entry.path());
        } else if !file_type.is_file() || !push(&mut seen.observed, root, entry.path()) {
            seen.other.insert(entry.path().to_path_buf());
        }
    }

    for folder in &scope.include_ignored {
        if let Some(dir) = included_dir(root, folder) {
            walk_included(root, &dir, &excluder, seen);
        }
    }

    let settings = root.join(".gaviero").join("settings.json");
    if settings.is_file() {
        push(&mut seen.observed, root, &settings);
    }

    for sub in GAVIERO_CONTENT_DIRS {
        let dir = root.join(".gaviero").join(sub);
        if dir.is_dir() {
            walk_included(root, &dir, &excluder, seen);
        }
    }
}

/// `.gaviero/` subfolders that hold user content steering agents (workflow
/// scripts, skills), walked whole. The rest of `.gaviero/` is runtime state.
const GAVIERO_CONTENT_DIRS: &[&str] = &[crate::scripts::SCRIPTS_SUBDIR, "skills"];

/// `path` is in the part of a `.gaviero/` folder that gaviero itself writes
/// all the time: databases, history, records of turns and runs.
pub(crate) fn is_runtime_state(path: &Path) -> bool {
    let mut names = path.components().map(|c| c.as_os_str().to_str().unwrap_or_default());
    names.any(|name| name == ".gaviero")
        && names.next().is_some_and(|name| {
            name != "settings.json" && !GAVIERO_CONTENT_DIRS.contains(&name)
        })
}

/// At most `limit` files in `folder`, without `.git/` and the runtime state of
/// `.gaviero/`: first those that no ignore rule names, then the others. A
/// review can list any of these ([`CaptureScope::include_ignored`], sensitive
/// names), and which ones is not known here.
pub(super) fn files_in(folder: &Path, limit: usize) -> Vec<PathBuf> {
    let files = |ignore_rules: bool| {
        let top = folder.to_path_buf();
        WalkBuilder::new(folder)
            .standard_filters(false)
            .parents(ignore_rules)
            .ignore(ignore_rules)
            .git_ignore(ignore_rules)
            .require_git(false)
            .filter_entry(move |entry| {
                let below = entry.path().strip_prefix(&top).unwrap_or(entry.path());
                entry.file_name() != ".git" && !is_runtime_state(below)
            })
            .build()
            .flatten()
            .filter(|entry| entry.file_type().is_some_and(|t| t.is_file()))
            .map(|entry| entry.into_path())
    };
    let mut found: Vec<PathBuf> = files(true).take(limit).collect();
    let listed: HashSet<PathBuf> = found.iter().cloned().collect();
    let left = limit - found.len();
    found.extend(files(false).filter(|file| !listed.contains(file)).take(left));
    found
}

/// `folder` resolved under `root`, if it is a root-relative path to an
/// existing directory.
fn included_dir(root: &Path, folder: &str) -> Option<PathBuf> {
    included_path(root, folder).filter(|dir| dir.is_dir())
}

/// `folder` resolved under `root`, whether or not it exists. Absolute paths
/// and `..` are refused so an entry can never widen the capture past the
/// workspace folder.
fn included_path(root: &Path, folder: &str) -> Option<PathBuf> {
    let folder = folder.trim().trim_end_matches(['/', '\\']);
    if folder.is_empty() {
        return None;
    }
    let rel = Path::new(folder);
    if !rel.components().all(|c| matches!(c, Component::Normal(_) | Component::CurDir)) {
        tracing::warn!(
            "turn capture: ignoring turnReview.includeIgnored entry {folder:?} \
             (must be a path relative to the workspace folder)"
        );
        return None;
    }
    Some(root.join(rel))
}

/// Every file under `dir`, ignore files disregarded; `.git/`, `.gaviero/` and
/// `files.exclude` still prune.
fn walk_included(
    root: &Path,
    dir: &Path,
    excluder: &Option<Gitignore>,
    seen: &mut Seen,
) {
    let filter_root = root.to_path_buf();
    let filter_excluder = excluder.clone();
    let walker = WalkBuilder::new(dir)
        .standard_filters(false)
        .follow_links(false)
        .filter_entry(move |entry| {
            let is_dir = entry.file_type().is_some_and(|t| t.is_dir());
            if is_dir && always_skipped(entry.file_name()) {
                return false;
            }
            !is_excluded(&filter_excluder, &filter_root, entry.path(), is_dir)
        })
        .build();
    for entry in walker.flatten() {
        let Some(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_file() {
            push(&mut seen.observed, root, entry.path());
        } else if file_type.is_dir() || entry.depth() == 0 {
            seen.walked.insert(entry.path().to_path_buf());
        }
    }
}

fn always_skipped(name: &std::ffi::OsStr) -> bool {
    name.to_str().is_some_and(|n| ALWAYS_SKIPPED.contains(&n))
}

fn build_excluder(root: &Path, excludes: &[String]) -> Option<Gitignore> {
    if excludes.is_empty() {
        return None;
    }
    let mut builder = GitignoreBuilder::new(root);
    for pattern in excludes {
        if let Err(e) = builder.add_line(None, pattern) {
            tracing::warn!("turn capture: ignoring invalid files.exclude pattern {pattern:?}: {e}");
        }
    }
    builder.build().ok()
}

fn is_excluded(excluder: &Option<Gitignore>, root: &Path, path: &Path, is_dir: bool) -> bool {
    let Some(gi) = excluder else {
        return false;
    };
    match path.strip_prefix(root) {
        Ok(rel) if !rel.as_os_str().is_empty() => {
            gi.matched_path_or_any_parents(rel, is_dir).is_ignore()
        }
        _ => false,
    }
}

/// Read one walked folder: note all its entries, and add those whose name is
/// on the sensitive block-list, whether or not an ignore rule hid them. A
/// sensitive *directory* (`.ssh`, `.aws`) is listed recursively.
fn sweep_dir(seen: &mut Seen, root: &Path, dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let path = entry.path();
        if !always_skipped(&name) {
            seen.children.push(path.clone());
        }
        if sensitive_match(Path::new(&name)).is_none() {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_file() {
            push(&mut seen.observed, root, &path);
        } else if ft.is_dir() {
            for sub in walkdir::WalkDir::new(&path)
                .follow_links(false)
                .into_iter()
                .flatten()
            {
                if sub.file_type().is_file() {
                    push(&mut seen.observed, root, sub.path());
                } else if sub.file_type().is_dir() {
                    seen.walked.insert(sub.into_path());
                }
            }
        }
    }
}

/// List `path` unless it already is. `false` when it is not a readable file.
fn push(out: &mut BTreeMap<PathBuf, Observed>, root: &Path, path: &Path) -> bool {
    if out.contains_key(path) {
        return true;
    }
    let Some(observed) = observe(root, path) else {
        return false;
    };
    out.insert(path.to_path_buf(), observed);
    true
}

/// `path` as the walk would list it; `None` when there is no regular file.
pub(crate) fn observe(root: &Path, path: &Path) -> Option<Observed> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let rel = path
        .strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/");
    Some(Observed {
        path: path.to_path_buf(),
        root: root.to_path_buf(),
        rel,
        size: meta.len(),
        mtime_ns: mtime_ns(&meta),
        mode: crate::util::fs::file_mode(&meta),
        changed_ns: changed_ns(&meta),
        id: FileId::of(&meta),
    })
}

pub(crate) fn mtime_ns(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

/// When the file was made, as far as it says that itself: when it was born, or
/// when it was written last if that is earlier. A copy made by `mv` or `cp -p`
/// is born when it is made, but keeps the other time. `None` where the system
/// does not say.
pub(crate) fn made_ns(meta: &std::fs::Metadata) -> Option<i64> {
    Some(FileId::of(meta)?.born_ns.min(mtime_ns(meta)))
}

/// Where one path stands in the capture ([`PathFilter::place_as`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Place {
    /// Under no root.
    Outside,
    /// In `.git/`, or in the part of `.gaviero/` that is runtime state.
    Skipped,
    /// Hidden by an ignore file or `files.exclude`: the topmost hidden
    /// folder, or the file itself.
    Ignored(PathBuf),
    /// The walk lists a file there.
    Listed,
}

/// Answers for one path what [`walk`] answers for a whole folder, by the same
/// rules. Paths are canonical and absolute. The ignore files read so far are
/// kept until [`Self::forget`].
pub(crate) struct PathFilter {
    roots: Vec<FilterRoot>,
    rules: Rules,
}

struct FilterRoot {
    root: PathBuf,
    excluder: Option<Gitignore>,
    settings: PathBuf,
    /// Folders walked whole: where each one really is (it can be a link), and
    /// its path under `root`, which `files.exclude` is matched against.
    whole: Vec<(PathBuf, PathBuf)>,
    dirs: HashMap<PathBuf, Entered>,
}

/// What the walk does with an entry of a folder it lists.
#[derive(Debug, Clone)]
enum Entered {
    Walked,
    /// A sensitive name: listed, with everything in it.
    Whole,
    Skipped,
    Ignored(PathBuf),
}

impl PathFilter {
    pub(crate) fn new(scope: &CaptureScope) -> Self {
        let real = |p: PathBuf| std::fs::canonicalize(&p).unwrap_or(p);
        let roots = scope
            .roots
            .iter()
            .map(|root| {
                let root = real(root.clone());
                let state = root.join(".gaviero");
                // Existing or not: the turn may create them.
                let whole = scope
                    .include_ignored
                    .iter()
                    .filter_map(|folder| included_path(&root, folder))
                    .chain(GAVIERO_CONTENT_DIRS.iter().map(|sub| state.join(sub)))
                    .map(|named| (real(named.clone()), named))
                    .collect();
                FilterRoot {
                    excluder: build_excluder(&root, &scope.excludes),
                    settings: real(state).join("settings.json"),
                    whole,
                    dirs: HashMap::new(),
                    root,
                }
            })
            .collect();
        Self {
            roots,
            rules: Rules::default(),
        }
    }

    /// Where `path` stands now.
    #[cfg(test)]
    pub(crate) fn place(&mut self, path: &Path) -> Place {
        let is_dir = std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir());
        self.place_as(path, is_dir)
    }

    /// Where `path` stands, or would stand if it was there: `is_dir` says
    /// what it is.
    pub(crate) fn place_as(&mut self, path: &Path, is_dir: bool) -> Place {
        let mut best = Place::Outside;
        for root in &mut self.roots {
            match root.place(&mut self.rules, path, is_dir) {
                Place::Listed => return Place::Listed,
                found @ Place::Ignored(_) if !matches!(best, Place::Ignored(_)) => best = found,
                Place::Skipped if best == Place::Outside => best = Place::Skipped,
                _ => {}
            }
        }
        best
    }

    /// Read the ignore files again: one of them changed.
    pub(crate) fn forget(&mut self) {
        self.rules = Rules::default();
        for root in &mut self.roots {
            root.dirs.clear();
        }
    }
}

impl FilterRoot {
    fn place(&mut self, rules: &mut Rules, path: &Path, is_dir: bool) -> Place {
        if path == self.settings || path == self.root || self.in_whole_folder(path, is_dir) {
            return Place::Listed;
        }
        if !path.starts_with(&self.root) {
            return Place::Outside;
        }
        let Some(parent) = path.parent() else {
            return Place::Outside;
        };
        let entered = match self.dir(rules, parent) {
            Entered::Walked => self.entry(rules, path, is_dir),
            other => other,
        };
        match entered {
            Entered::Walked | Entered::Whole => Place::Listed,
            Entered::Skipped => Place::Skipped,
            Entered::Ignored(top) => Place::Ignored(top),
        }
    }

    /// The rule of [`walk_included`].
    fn in_whole_folder(&self, path: &Path, is_dir: bool) -> bool {
        self.whole.iter().any(|(real, named)| {
            let Ok(rel) = path.strip_prefix(real) else {
                return false;
            };
            let mut at = named.clone();
            let mut parts = rel.components().peekable();
            if parts.peek().is_none() {
                return false;
            }
            while let Some(part) = parts.next() {
                at.push(part);
                let dir = is_dir || parts.peek().is_some();
                if (dir && always_skipped(part.as_os_str()))
                    || is_excluded(&self.excluder, &self.root, &at, dir)
                {
                    return false;
                }
            }
            true
        })
    }

    /// What the walk does with the folder `dir`, which is `root` or below it.
    fn dir(&mut self, rules: &mut Rules, dir: &Path) -> Entered {
        if dir == self.root {
            return Entered::Walked;
        }
        if let Some(known) = self.dirs.get(dir) {
            return known.clone();
        }
        let entered = match dir.parent() {
            Some(parent) => match self.dir(rules, parent) {
                Entered::Walked => self.entry(rules, dir, true),
                other => other,
            },
            None => Entered::Skipped,
        };
        self.dirs.insert(dir.to_path_buf(), entered.clone());
        entered
    }

    /// What the walk does with an entry of a folder it lists: the rules of
    /// [`walk_root`] and [`sweep_dir`].
    fn entry(&self, rules: &mut Rules, path: &Path, is_dir: bool) -> Entered {
        let name = path.file_name().unwrap_or_default();
        if is_dir && always_skipped(name) {
            Entered::Skipped
        } else if sensitive_match(Path::new(name)).is_some() {
            Entered::Whole
        } else if is_excluded(&self.excluder, &self.root, path, is_dir)
            || rules.hide(path, is_dir)
        {
            Entered::Ignored(path.to_path_buf())
        } else {
            Entered::Walked
        }
    }
}

/// The ignore files, per folder: `.ignore` wins over `.gitignore`.
#[derive(Default)]
struct Rules(HashMap<PathBuf, (Option<Gitignore>, Option<Gitignore>)>);

impl Rules {
    fn of(&mut self, dir: &Path) -> &(Option<Gitignore>, Option<Gitignore>) {
        self.0.entry(dir.to_path_buf()).or_insert_with(|| {
            let load = |name: &str| {
                let file = dir.join(name);
                if !file.is_file() {
                    return None;
                }
                let mut builder = GitignoreBuilder::new(dir);
                builder.add(&file);
                builder.build().ok()
            };
            (load(".ignore"), load(".gitignore"))
        })
    }

    /// Whether a rule hides `path` itself (not: a folder above it).
    fn hide(&mut self, path: &Path, is_dir: bool) -> bool {
        let mut git = None;
        for dir in path.ancestors().skip(1) {
            let (ignore, gitignore) = self.of(dir);
            if let Some(m) = ignore.as_ref().map(|r| r.matched(path, is_dir))
                && !m.is_none()
            {
                return m.is_ignore();
            }
            if git.is_none()
                && let Some(m) = gitignore.as_ref().map(|r| r.matched(path, is_dir))
                && !m.is_none()
            {
                git = Some(m.is_ignore());
            }
        }
        git.unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rels(scope: &CaptureScope) -> Vec<String> {
        walk(scope).into_values().map(|o| o.rel).collect()
    }

    fn write(root: &Path, rel: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, "x").unwrap();
    }

    fn scope(root: &Path) -> CaptureScope {
        CaptureScope {
            roots: vec![root.to_path_buf()],
            ..CaptureScope::default()
        }
    }

    #[test]
    fn honours_gitignore_without_a_repo_and_keeps_carve_outs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join(".gitignore"), "target/\n.env\n*.log\n").unwrap();
        for rel in [
            "src/lib.rs",
            "target/debug/out",
            "a.log",
            ".env",
            ".gaviero/settings.json",
            ".gaviero/memory.db",
            ".gaviero/dsl/audit/audit.gaviero",
            ".gaviero/dsl/profiles/claude.gaviero",
            ".gaviero/skills/plan/SKILL.md",
            ".gaviero/turns/baseline.json",
            ".git/HEAD",
        ] {
            write(root, rel);
        }

        let got = rels(&scope(root));
        assert!(
            got.contains(&".gaviero/skills/plan/SKILL.md".to_string()),
            "skills are injected into agent prompts, so edits to them are reviewed: {got:?}"
        );
        assert!(!got.iter().any(|r| r.starts_with(".gaviero/turns/")), "{got:?}");
        assert!(
            got.contains(&".gaviero/dsl/audit/audit.gaviero".to_string()),
            "scripts launch agents, so edits to them are reviewed: {got:?}"
        );
        assert!(
            got.contains(&".gaviero/dsl/profiles/claude.gaviero".to_string()),
            "profiles pick the models scripts run on: {got:?}"
        );
        assert!(got.contains(&"src/lib.rs".to_string()));
        assert!(got.contains(&".gitignore".to_string()));
        assert!(
            got.contains(&".env".to_string()),
            "sensitive carve-out: {got:?}"
        );
        assert!(got.contains(&".gaviero/settings.json".to_string()));
        assert!(!got.iter().any(|r| r.starts_with("target/")), "{got:?}");
        assert!(!got.contains(&"a.log".to_string()));
        assert!(!got.contains(&".gaviero/memory.db".to_string()));
        assert!(!got.iter().any(|r| r.starts_with(".git/")));
    }

    #[test]
    fn included_ignored_folders_are_walked_whole() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join(".gitignore"), "plans/\ndata/\n*.log\n").unwrap();
        for rel in [
            "plans/next.md",
            "plans/deep/run.log",
            "docs/private/notes.md",
            "data/huge.bin",
        ] {
            write(root, rel);
        }
        std::fs::write(root.join("docs/.gitignore"), "private/\n").unwrap();

        let got = rels(&CaptureScope {
            include_ignored: vec![
                "plans".into(),
                "docs/private/".into(),
                "missing".into(),
                "../outside".into(),
            ],
            ..scope(root)
        });
        assert!(got.contains(&"plans/next.md".to_string()), "{got:?}");
        assert!(got.contains(&"plans/deep/run.log".to_string()), "{got:?}");
        assert!(got.contains(&"docs/private/notes.md".to_string()), "{got:?}");
        assert!(!got.iter().any(|r| r.starts_with("data/")), "{got:?}");
    }

    /// `.gaviero/` is skipped wholesale, but a folder in it named in
    /// `turnReview.includeIgnored` is captured — even when `.gaviero/` is a
    /// git repository of its own with an ignore-everything `.gitignore`.
    #[test]
    fn included_ignored_folders_reach_inside_dot_gaviero() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, ".gaviero/.git/HEAD");
        std::fs::write(root.join(".gaviero/.gitignore"), "/*\n!/skills/\n").unwrap();
        write(root, ".gaviero/plans/next/plan.md");
        write(root, ".gaviero/history/turns.ndjson");

        let got = rels(&CaptureScope {
            include_ignored: vec![".gaviero/plans".into()],
            ..scope(root)
        });
        assert!(got.contains(&".gaviero/plans/next/plan.md".to_string()), "{got:?}");
        assert!(!got.iter().any(|r| r.starts_with(".gaviero/history/")), "{got:?}");
        assert!(!got.iter().any(|r| r.starts_with(".gaviero/.git/")), "{got:?}");
    }

    #[test]
    fn files_exclude_applies_inside_included_folders() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join(".gitignore"), "plans/\n").unwrap();
        write(root, "plans/keep.md");
        write(root, "plans/tmp/x");
        let got = rels(&CaptureScope {
            excludes: vec!["tmp/".into()],
            include_ignored: vec!["plans".into()],
            ..scope(root)
        });
        assert!(got.contains(&"plans/keep.md".to_string()), "{got:?}");
        assert!(!got.iter().any(|r| r.starts_with("plans/tmp/")), "{got:?}");
    }

    #[test]
    fn files_exclude_patterns_prune() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "tmp/deep/x");
        write(root, "keep.txt");
        let got = rels(&CaptureScope {
            excludes: vec!["tmp/".into()],
            ..scope(root)
        });
        assert_eq!(got, vec!["keep.txt".to_string()]);
    }

    #[test]
    fn hidden_holds_what_an_ignore_rule_kept_out() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join(".gitignore"), "data/\n*.log\n.ssh/\nplans/\n").unwrap();
        for rel in [
            "src/lib.rs",
            "data/a.csv",
            "data/deep/b",
            "a.log",
            "src/b.log",
            "plans/next.md",
            ".ssh/id_rsa",
            ".git/HEAD",
            ".gaviero/memory.db",
        ] {
            write(root, rel);
        }
        let (observed, hidden) = walk_with_hidden(&CaptureScope {
            include_ignored: vec!["plans".into()],
            ..scope(root)
        });

        for rel in ["data/a.csv", "data/deep/b", "data/not-there-yet", "a.log", "src/b.log"] {
            assert!(hidden.contains(&root.join(rel)), "{rel} was hidden");
            assert!(!observed.contains_key(&root.join(rel)), "{rel}");
        }
        for rel in [
            "new.log",
            "plans/new.md",
            "plans/deep/new.md",
            ".ssh/new",
            "brand/new/file.rs",
            "src/new.rs",
            "src/lib.rs",
            // Never captured, so never "hidden by an ignore rule".
            ".git/HEAD",
            ".gaviero/memory.db",
        ] {
            assert!(!hidden.contains(&root.join(rel)), "{rel} was not hidden");
        }
        assert!(!hidden.contains(Path::new("/somewhere/else")));
    }

    /// A folder ignored by one root but walked as a root, or as an included
    /// folder, of its own is not hidden.
    #[test]
    fn a_folder_some_other_walk_entered_is_not_hidden() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join(".gitignore"), "member/\ndocs/\n").unwrap();
        for rel in ["member/a.rs", "docs/private/notes.md", "docs/other.md"] {
            write(root, rel);
        }
        let hidden = walk_with_hidden(&CaptureScope {
            roots: vec![root.to_path_buf(), root.join("member")],
            include_ignored: vec!["docs/private".into()],
            ..CaptureScope::default()
        })
        .1;
        assert!(!hidden.contains(&root.join("member/new.rs")));
        assert!(!hidden.contains(&root.join("docs/private/new.md")));
        assert!(hidden.contains(&root.join("docs/other.md")));
    }

    /// Every file and folder below `dir`, links not followed.
    fn on_disk(dir: &Path) -> Vec<PathBuf> {
        walkdir::WalkDir::new(dir)
            .into_iter()
            .flatten()
            .filter(|e| e.file_type().is_file())
            .map(|e| e.into_path())
            .collect()
    }

    #[test]
    fn path_filter_agrees_with_the_walk() {
        let dir = tempfile::tempdir().unwrap();
        let top = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::write(top.join(".gitignore"), "from-above/\n").unwrap();
        let root = top.join("root");
        for rel in [
            "src/lib.rs",
            "src/a.log",
            "src/keep.log",
            "src/gen/x.rs",
            "src/gen/keep.rs",
            "from-above/x",
            "target/debug/x",
            "target/.env",
            ".env",
            ".ssh/config",
            ".ssh/deep/key",
            "excluded/x",
            "docs/private/notes.md",
            "docs/private/tmp/x",
            "docs/other/notes.md",
            "docs/both.txt",
            ".gaviero/settings.json",
            ".gaviero/dsl/x.gaviero",
            ".gaviero/skills/a/SKILL.md",
            ".gaviero/turns/x",
            ".gaviero/plans/next.md",
            ".git/HEAD",
            "sub/.git/HEAD",
        ] {
            write(&root, rel);
        }
        std::fs::write(root.join(".gitignore"), "target/\n*.log\n.env\n.ssh/\n").unwrap();
        std::fs::write(root.join("src/.gitignore"), "!keep.log\n/gen/*\n!/gen/keep.rs\n").unwrap();
        std::fs::write(root.join("docs/.gitignore"), "private/\n!both.txt\n").unwrap();
        std::fs::write(root.join("docs/.ignore"), "other/\nboth.txt\n").unwrap();

        let member = root.join("docs/other");
        for roots in [vec![root.clone()], vec![root.clone(), member]] {
            let scope = CaptureScope {
                roots,
                excludes: vec!["excluded/".into(), "tmp/".into()],
                include_ignored: vec!["docs/private/".into(), ".gaviero/plans".into()],
            };
            let listed = walk(&scope);
            let mut filter = PathFilter::new(&scope);
            let mut seen = [0, 0];
            for file in on_disk(&top) {
                let is_listed = filter.place(&file) == Place::Listed;
                assert_eq!(is_listed, listed.contains_key(&file), "{}", file.display());
                seen[usize::from(is_listed)] += 1;
            }
            assert!(seen[0] >= 9 && seen[1] >= 13, "the fixture lost its point: {seen:?}");
        }
    }

    #[test]
    fn path_filter_names_the_top_ignored_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        for rel in ["target/debug/x", ".git/HEAD", ".gaviero/turns/x", "late/x"] {
            write(&root, rel);
        }
        std::fs::write(root.join(".gitignore"), "target/\n").unwrap();
        let mut filter = PathFilter::new(&scope(&root));
        assert_eq!(filter.place(&root.join("target/debug/x")), Place::Ignored(root.join("target")));
        assert_eq!(filter.place(&root.join("target")), Place::Ignored(root.join("target")));
        assert_eq!(filter.place(&root.join(".git/HEAD")), Place::Skipped);
        assert_eq!(filter.place(&root.join(".gaviero/turns/x")), Place::Skipped);
        assert_eq!(filter.place(Path::new("/somewhere/else")), Place::Outside);
        // Not there yet: `target/` hides a folder of that name, not a file.
        std::fs::remove_dir_all(root.join("target")).unwrap();
        assert_eq!(filter.place_as(&root.join("target"), true), Place::Ignored(root.join("target")));
        assert_eq!(filter.place(&root.join("target")), Place::Listed);

        assert_eq!(filter.place(&root.join("late/x")), Place::Listed);
        std::fs::write(root.join(".gitignore"), "late/\n").unwrap();
        filter.forget();
        assert_eq!(filter.place(&root.join("late/x")), Place::Ignored(root.join("late")));
    }

    /// The walk enters an included folder that is a link, and the writes made
    /// there are known by where the files really are.
    #[cfg(unix)]
    #[test]
    fn path_filter_knows_an_included_folder_behind_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let top = std::fs::canonicalize(dir.path()).unwrap();
        write(&top, "root/a.rs");
        write(&top, "elsewhere/plan.md");
        write(&top, "elsewhere/tmp/x");
        std::os::unix::fs::symlink(top.join("elsewhere"), top.join("root/plans")).unwrap();
        let scope = CaptureScope {
            excludes: vec!["tmp/".into()],
            include_ignored: vec!["plans".into()],
            ..scope(&top.join("root"))
        };
        assert!(walk(&scope).contains_key(&top.join("root/plans/plan.md")));
        let mut filter = PathFilter::new(&scope);
        assert_eq!(filter.place(&top.join("elsewhere/plan.md")), Place::Listed);
        assert_eq!(filter.place(&top.join("elsewhere/tmp/x")), Place::Outside);
    }
}
