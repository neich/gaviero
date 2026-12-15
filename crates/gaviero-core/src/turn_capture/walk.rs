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

use std::collections::{BTreeMap, HashSet};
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

/// `folder` resolved under `root`, if it is a root-relative path to an
/// existing directory. Absolute paths and `..` are refused so an entry can
/// never widen the capture past the workspace folder.
fn included_dir(root: &Path, folder: &str) -> Option<PathBuf> {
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
    let dir = root.join(rel);
    dir.is_dir().then_some(dir)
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
    })
}

pub(crate) fn mtime_ns(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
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
}
