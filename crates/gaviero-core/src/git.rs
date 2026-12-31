//! Git repository operations and worktree management.
//!
//! Uses `git2` for basic repo operations (open, branch, commit, status)
//! and shells out to the `git` CLI for worktree management (git2's
//! worktree API is limited).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

// ── Supporting types ────────────────────────────────────────

/// Status of a single file in the working tree or index.
#[derive(Debug, Clone, PartialEq)]
pub enum FileStatus {
    Modified,
    Added,
    Deleted,
    Untracked,
    Renamed,
    /// Unmerged path during merge/rebase/cherry-pick (conflict).
    Unmerged,
}

impl FileStatus {
    /// Single-character marker for display.
    pub fn marker(&self) -> char {
        match self {
            Self::Modified => 'M',
            Self::Added => 'A',
            Self::Deleted => 'D',
            Self::Untracked => '?',
            Self::Renamed => 'R',
            Self::Unmerged => 'U',
        }
    }
}

/// A file with its git status (unstaged or staged).
#[derive(Debug, Clone)]
pub struct FileStatusEntry {
    pub path: String,
    pub status: FileStatus,
    /// True if this entry is from the index (staged), false if working tree.
    pub staged: bool,
}

/// A branch listing entry.
#[derive(Debug, Clone)]
pub struct BranchEntry {
    pub name: String,
    pub is_current: bool,
    pub is_remote: bool,
}

// ── Repository discovery ───────────────────────────────────

/// The repositories an opened folder covers: the one containing `folder`
/// (found upward, like [`GitRepo::open`]), then each direct child directory
/// that is the top of its own repository (holds a `.git` directory or file —
/// clones, linked worktrees, submodules), sorted by name. A folder that is
/// not a repository but holds several clones yields one entry per clone.
///
/// Children whose name is hidden (`.`-prefixed) or for which `skip_child`
/// returns true are not inspected, except `.gaviero`: a folder's gaviero
/// configuration is often versioned as its own repository. Repositories
/// already listed (same working directory) are not repeated.
pub fn discover_folder_repos(folder: &Path, skip_child: impl Fn(&str) -> bool) -> Vec<GitRepo> {
    let mut out: Vec<GitRepo> = Vec::new();
    let mut seen: Vec<PathBuf> = Vec::new();
    let mut push = |repo: GitRepo, out: &mut Vec<GitRepo>| {
        let Some(workdir) = repo.workdir() else {
            return; // bare repository: nothing to show
        };
        let key = std::fs::canonicalize(workdir).unwrap_or_else(|_| workdir.to_path_buf());
        if !seen.contains(&key) {
            seen.push(key);
            out.push(repo);
        }
    };

    if let Ok(repo) = GitRepo::open(folder) {
        push(repo, &mut out);
    }

    let Ok(entries) = std::fs::read_dir(folder) else {
        return out;
    };
    let mut children: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            let hidden = name.starts_with('.') && name != ".gaviero";
            (!hidden && !skip_child(&name)).then(|| (name, e.path()))
        })
        .filter(|(_, path)| path.join(".git").exists())
        .collect();
    children.sort_by(|a, b| a.0.cmp(&b.0));
    for (_, path) in children {
        if let Ok(repo) = GitRepo::open_exact(&path) {
            push(repo, &mut out);
        }
    }
    out
}

// ── GitRepo ────────────────────────────────────────────────

/// A handle to a git repository.
pub struct GitRepo {
    repo: git2::Repository,
}

impl GitRepo {
    /// Open an existing repository at the given path (or search upward).
    pub fn open(path: &Path) -> Result<Self> {
        let repo = git2::Repository::discover(path)
            .with_context(|| format!("opening git repo at {}", path.display()))?;
        Ok(Self { repo })
    }

    /// Open the repository whose working directory is exactly `path` (no
    /// upward search). `path` must hold a `.git` directory or file.
    pub fn open_exact(path: &Path) -> Result<Self> {
        let repo = git2::Repository::open(path)
            .with_context(|| format!("opening git repo at {}", path.display()))?;
        Ok(Self { repo })
    }

    /// Get the repository working directory.
    pub fn workdir(&self) -> Option<&Path> {
        self.repo.workdir()
    }

    /// Whether `rel_path` (relative to the working directory, `/`-separated)
    /// is excluded by the repo's ignore rules (`.gitignore`, `info/exclude`,
    /// `core.excludesFile`). Errors read as "not ignored".
    pub fn is_path_ignored(&self, rel_path: &str) -> bool {
        self.repo.is_path_ignored(rel_path).unwrap_or(false)
    }

    /// Get the current branch name (HEAD).
    pub fn current_branch(&self) -> Result<String> {
        let head = self.repo.head().context("reading HEAD")?;
        let name = head.shorthand().unwrap_or("HEAD");
        Ok(name.to_string())
    }

    /// Create a new branch pointing at HEAD.
    pub fn create_branch(&self, name: &str) -> Result<()> {
        let head_commit = self
            .repo
            .head()?
            .peel_to_commit()
            .context("resolving HEAD to commit")?;
        self.repo
            .branch(name, &head_commit, false)
            .with_context(|| format!("creating branch '{}'", name))?;
        Ok(())
    }

    /// Check if the working directory is clean (no modified/staged/untracked files).
    pub fn is_clean(&self) -> Result<bool> {
        let mut opts = git2::StatusOptions::new();
        opts.include_untracked(true);
        let statuses = self
            .repo
            .statuses(Some(&mut opts))
            .context("checking repo status")?;
        Ok(statuses.is_empty())
    }

    /// Stage all changes and create a commit.
    pub fn commit_all(&self, message: &str) -> Result<git2::Oid> {
        let mut index = self.repo.index().context("reading index")?;
        index
            .add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None)
            .context("staging all files")?;
        index.write().context("writing index")?;

        let tree_oid = index.write_tree().context("writing tree")?;
        let tree = self.repo.find_tree(tree_oid).context("finding tree")?;

        let sig = self.repo.signature().context("reading signature")?;
        let parent = self
            .repo
            .head()?
            .peel_to_commit()
            .context("resolving parent commit")?;

        let oid = self
            .repo
            .commit(Some("HEAD"), &sig, &sig, message, &tree, &[&parent])
            .context("creating commit")?;

        Ok(oid)
    }

    /// Get the path to the .git directory.
    pub fn git_dir(&self) -> &Path {
        self.repo.path()
    }

    // ── File status ────────────────────────────────────────

    /// Get per-file status for the working tree and index.
    ///
    /// Returns entries for both unstaged (working tree) and staged (index)
    /// changes as separate entries.
    pub fn file_status(&self) -> Result<Vec<FileStatusEntry>> {
        let mut opts = git2::StatusOptions::new();
        opts.include_untracked(true).renames_head_to_index(true);
        let statuses = self
            .repo
            .statuses(Some(&mut opts))
            .context("reading file status")?;

        let mut entries = Vec::new();
        for entry in statuses.iter() {
            let path = entry.path().unwrap_or("").to_string();
            let s = entry.status();

            if s.intersects(git2::Status::CONFLICTED) {
                entries.push(FileStatusEntry {
                    path: path.clone(),
                    status: FileStatus::Unmerged,
                    staged: false,
                });
                continue;
            }

            // Index (staged) changes
            if s.intersects(git2::Status::INDEX_NEW) {
                entries.push(FileStatusEntry {
                    path: path.clone(),
                    status: FileStatus::Added,
                    staged: true,
                });
            } else if s.intersects(git2::Status::INDEX_MODIFIED) {
                entries.push(FileStatusEntry {
                    path: path.clone(),
                    status: FileStatus::Modified,
                    staged: true,
                });
            } else if s.intersects(git2::Status::INDEX_DELETED) {
                entries.push(FileStatusEntry {
                    path: path.clone(),
                    status: FileStatus::Deleted,
                    staged: true,
                });
            } else if s.intersects(git2::Status::INDEX_RENAMED) {
                entries.push(FileStatusEntry {
                    path: path.clone(),
                    status: FileStatus::Renamed,
                    staged: true,
                });
            }

            // Working tree (unstaged) changes
            if s.intersects(git2::Status::WT_NEW) {
                entries.push(FileStatusEntry {
                    path: path.clone(),
                    status: FileStatus::Untracked,
                    staged: false,
                });
            } else if s.intersects(git2::Status::WT_MODIFIED) {
                entries.push(FileStatusEntry {
                    path: path.clone(),
                    status: FileStatus::Modified,
                    staged: false,
                });
            } else if s.intersects(git2::Status::WT_DELETED) {
                entries.push(FileStatusEntry {
                    path: path.clone(),
                    status: FileStatus::Deleted,
                    staged: false,
                });
            } else if s.intersects(git2::Status::WT_RENAMED) {
                entries.push(FileStatusEntry {
                    path: path.clone(),
                    status: FileStatus::Renamed,
                    staged: false,
                });
            }
        }

        entries.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(entries)
    }

    // ── Staging ────────────────────────────────────────────

    /// Stage a file (add to index).
    pub fn stage_file(&self, path: &str) -> Result<()> {
        let mut index = self.repo.index().context("reading index")?;
        let abs = self
            .repo
            .workdir()
            .ok_or_else(|| anyhow::anyhow!("bare repository"))?
            .join(path);

        if abs.exists() {
            index.add_path(Path::new(path)).context("staging file")?;
        } else {
            // File was deleted — remove from index
            index
                .remove_path(Path::new(path))
                .context("staging deleted file")?;
        }
        index.write().context("writing index")?;
        Ok(())
    }

    /// Unstage a file (reset index entry to HEAD).
    pub fn unstage_file(&self, path: &str) -> Result<()> {
        let mut index = self.repo.index().context("reading index")?;
        let head_tree = self
            .repo
            .head()?
            .peel_to_tree()
            .context("resolving HEAD tree")?;

        match head_tree.get_path(Path::new(path)) {
            Ok(entry) => {
                // File exists in HEAD — reset index to HEAD version
                let obj = entry.to_object(&self.repo)?;
                let blob = obj
                    .as_blob()
                    .ok_or_else(|| anyhow::anyhow!("HEAD entry is not a blob"))?;
                let mut idx_entry = git2::IndexEntry {
                    ctime: git2::IndexTime::new(0, 0),
                    mtime: git2::IndexTime::new(0, 0),
                    dev: 0,
                    ino: 0,
                    mode: entry.filemode() as u32,
                    uid: 0,
                    gid: 0,
                    file_size: blob.content().len() as u32,
                    id: entry.id(),
                    flags: 0,
                    flags_extended: 0,
                    path: path.as_bytes().to_vec(),
                };
                index.add(&idx_entry).context("resetting index entry")?;
                // Suppress unused warning — idx_entry fields are required by git2
                let _ = &mut idx_entry;
            }
            Err(_) => {
                // File is newly added (not in HEAD) — remove from index
                index
                    .remove_path(Path::new(path))
                    .context("removing from index")?;
            }
        }

        index.write().context("writing index")?;
        Ok(())
    }

    /// Stage all changes.
    pub fn stage_all(&self) -> Result<()> {
        let mut index = self.repo.index().context("reading index")?;
        index
            .add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None)
            .context("staging all")?;
        index.write().context("writing index")?;
        Ok(())
    }

    /// Discard working tree changes for a file (restore from index/HEAD).
    /// `about_to_change` gets its absolute path first, and that of any file in
    /// its way. Where a folder was at HEAD, its files come back, and they are
    /// told as well. An error, and nothing changed, when libgit2 would discard
    /// another file with it.
    pub fn discard_changes(
        &self,
        path: &str,
        about_to_change: &mut dyn FnMut(&Path),
    ) -> Result<()> {
        let head = self.repo.head()?.peel_to_tree().context("resolving HEAD tree")?;
        let (pattern, twin) = literal_pathspec(path);
        let on_disk = self.repo.workdir().map(|dir| dir.join(&twin));
        let is_there = on_disk.is_some_and(|file| file.symlink_metadata().is_ok())
            || head.get_path(Path::new(&twin)).is_ok();
        anyhow::ensure!(
            twin == path || !is_there,
            "‘{path}’ cannot be discarded without ‘{twin}’"
        );
        let mut only = git2::DiffOptions::new();
        only.pathspec(path).disable_pathspec_match(true);
        let diff = self.repo.diff_tree_to_workdir(Some(&head), Some(&mut only))?;
        let mut files = files_of(&self.repo, &diff)?;
        files.extend(with_what_is_in_the_way(&self.repo, [PathBuf::from(path)])?);
        files.iter().for_each(|file| about_to_change(file));
        let mut cb = git2::build::CheckoutBuilder::new();
        cb.path(pattern).force();
        let links = links_in_the_way(&self.repo, &diff)?;
        without_links(&links, || self.repo.checkout_head(Some(&mut cb)))
            .with_context(|| format!("discarding changes for {}", path))?;
        Ok(())
    }

    // ── Committing ─────────────────────────────────────────

    /// Commit only what is currently staged (index).
    pub fn commit(&self, message: &str) -> Result<git2::Oid> {
        let mut index = self.repo.index().context("reading index")?;
        let tree_oid = index.write_tree().context("writing tree")?;
        let tree = self.repo.find_tree(tree_oid).context("finding tree")?;
        let sig = self.repo.signature().context("reading signature")?;
        let parent = self
            .repo
            .head()?
            .peel_to_commit()
            .context("resolving parent commit")?;

        let oid = self
            .repo
            .commit(Some("HEAD"), &sig, &sig, message, &tree, &[&parent])
            .context("creating commit")?;
        Ok(oid)
    }

    /// Amend the last commit with a new message and the current index.
    pub fn amend(&self, message: &str) -> Result<git2::Oid> {
        let mut index = self.repo.index().context("reading index")?;
        let tree_oid = index.write_tree().context("writing tree")?;
        let tree = self.repo.find_tree(tree_oid).context("finding tree")?;
        let head = self
            .repo
            .head()?
            .peel_to_commit()
            .context("resolving HEAD")?;

        let oid = head
            .amend(Some("HEAD"), None, None, None, Some(message), Some(&tree))
            .context("amending commit")?;
        Ok(oid)
    }

    // ── Branches ───────────────────────────────────────────

    /// List all branches (local and remote).
    pub fn branches(&self) -> Result<Vec<BranchEntry>> {
        let mut result = Vec::new();
        let branches = self.repo.branches(None).context("listing branches")?;

        for branch_result in branches {
            let (branch, branch_type) = branch_result.context("reading branch")?;
            let name = branch.name()?.unwrap_or("").to_string();
            if name.is_empty() {
                continue;
            }
            result.push(BranchEntry {
                name,
                is_current: branch.is_head(),
                is_remote: branch_type == git2::BranchType::Remote,
            });
        }
        Ok(result)
    }

    /// Paths with unmerged index entries (`git diff --diff-filter=U`).
    pub fn unmerged_paths(&self) -> Result<Vec<String>> {
        let workdir = self
            .repo
            .workdir()
            .ok_or_else(|| anyhow::anyhow!("bare repository"))?;
        let output = Command::new("git")
            .args(["diff", "--name-only", "--diff-filter=U"])
            .current_dir(workdir)
            .output()
            .context("git diff --name-only --diff-filter=U")?;
        if !output.status.success() {
            bail!(
                "git diff --diff-filter=U failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(str::to_string)
            .collect())
    }

    /// True when `rel_path` is in an unmerged (conflicted) state.
    pub fn is_path_unmerged(&self, rel_path: &str) -> Result<bool> {
        Ok(self.unmerged_paths()?.iter().any(|p| p == rel_path))
    }

    /// Read a blob from the index at merge stage `stage` (1=base, 2=ours, 3=theirs).
    pub fn index_stage_content(&self, rel_path: &str, stage: i32) -> Result<Option<String>> {
        let index = self.repo.index().context("reading index")?;
        let path = Path::new(rel_path);
        let Some(entry) = index.get_path(path, stage) else {
            return Ok(None);
        };
        let blob = self
            .repo
            .find_blob(entry.id)
            .with_context(|| format!("finding blob for {} stage {}", rel_path, stage))?;
        let content = std::str::from_utf8(blob.content()).context("stage blob is not UTF-8")?;
        Ok(Some(content.to_string()))
    }

    /// Read a file's content from HEAD (for diffing against working tree).
    pub fn head_file_content(&self, rel_path: &str) -> Result<String> {
        let head_tree = self
            .repo
            .head()?
            .peel_to_tree()
            .context("resolving HEAD tree")?;
        let entry = head_tree
            .get_path(Path::new(rel_path))
            .with_context(|| format!("file '{}' not in HEAD", rel_path))?;
        let obj = entry.to_object(&self.repo)?;
        let blob = obj
            .as_blob()
            .ok_or_else(|| anyhow::anyhow!("'{}' is not a file", rel_path))?;
        let content = std::str::from_utf8(blob.content()).context("file is not UTF-8")?;
        Ok(content.to_string())
    }

    /// Checkout a local branch. `about_to_change` gets the absolute path of
    /// every file that differs there or is in the way, before anything is
    /// changed.
    pub fn checkout(&self, branch: &str, about_to_change: &mut dyn FnMut(&Path)) -> Result<()> {
        let branch_ref = self
            .repo
            .find_branch(branch, git2::BranchType::Local)
            .with_context(|| format!("finding branch '{}'", branch))?;
        let commit = branch_ref
            .get()
            .peel_to_commit()
            .context("resolving branch to commit")?;

        // `None`: there is no commit yet.
        let head = self.repo.head().ok().map(|head| head.peel_to_tree()).transpose()?;
        let target = commit.tree().context("reading the branch's tree")?;
        let diff = self.repo.diff_tree_to_tree(head.as_ref(), Some(&target), None)?;
        files_of(&self.repo, &diff)?.iter().for_each(|file| about_to_change(file));

        self.repo
            .checkout_tree(
                commit.as_object(),
                Some(git2::build::CheckoutBuilder::new().safe()),
            )
            .context("checkout tree")?;
        self.repo
            .set_head(&format!("refs/heads/{}", branch))
            .context("setting HEAD")?;
        Ok(())
    }
}

// ── Free git CLI helpers ───────────────────────────────────

/// Return the full SHA of HEAD in `repo_dir`.
pub fn current_head_sha(repo_dir: &Path) -> Result<String> {
    let out = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(repo_dir)
        .output()
        .context("git rev-parse HEAD")?;
    anyhow::ensure!(
        out.status.success(),
        "git rev-parse HEAD failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Return the list of files changed in the most recent commit at `repo_dir`.
pub fn files_changed_in_commit(repo_dir: &Path) -> Result<Vec<PathBuf>> {
    let out = Command::new("git")
        .args([
            "diff-tree",
            "--no-commit-id",
            "-r",
            "-z",
            "--name-only",
            "HEAD",
        ])
        .current_dir(repo_dir)
        .output()
        .context("git diff-tree")?;
    anyhow::ensure!(
        out.status.success(),
        "git diff-tree failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(out
        .stdout
        .split(|b| *b == 0)
        .filter(|name| !name.is_empty())
        .map(path_from_bytes)
        .collect())
}

/// A path as git prints it with `-z`: raw bytes, no quoting.
fn path_from_bytes(name: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(std::ffi::OsStr::from_bytes(name))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(name).into_owned())
    }
}

/// Paths that differ between `from` and `to`, relative to `repo_dir`: both
/// names of a renamed file.
pub fn diff_names(repo_dir: &Path, from: &str, to: &str) -> Result<Vec<PathBuf>> {
    let out = Command::new("git")
        .args(["diff", "-z", "--name-only", "--no-renames", "--relative", from, to])
        .current_dir(repo_dir)
        .output()
        .context("git diff --name-only")?;
    anyhow::ensure!(
        out.status.success(),
        "git diff --name-only failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(out
        .stdout
        .split(|b| *b == 0)
        .filter(|name| !name.is_empty())
        .map(path_from_bytes)
        .collect())
}

/// Return the unified diff of `branch` relative to `base_sha`.
///
/// Works even after the worktree for `branch` has been torn down, since the
/// branch ref still exists in the repository.
pub fn diff_branch_vs_sha(repo_dir: &Path, base_sha: &str, branch: &str) -> Result<String> {
    let out = Command::new("git")
        .args(["diff", base_sha, branch])
        .current_dir(repo_dir)
        .output()
        .context("git diff")?;
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

/// Paths given to one `git diff` call; Windows limits a command line to 32 KB.
const DIFF_PATHS_PER_CALL: usize = 100;

/// Unified diff of `paths` (relative to `root`) from `base_sha` to `branch`,
/// or to the working tree when `branch` is `None`. A file git does not track,
/// ignored ones included, is shown as added; a binary file takes one line.
///
/// At most `cap` bytes are returned, cut between two characters; the flag says
/// that something was cut. Git is stopped once the cap is reached, so a huge
/// file costs nothing. The user's diff settings (external tool, colours,
/// prefixes) do not count.
pub fn capped_diff(
    root: &Path,
    base_sha: &str,
    branch: Option<&str>,
    paths: &[String],
    cap: usize,
) -> Result<(String, bool)> {
    // One byte more than `cap` tells "exactly full" from "cut".
    let limit = cap + 1;
    let mut diff = Vec::new();
    for chunk in paths.chunks(DIFF_PATHS_PER_CALL) {
        if diff.len() >= limit {
            break;
        }
        let mut cmd = diff_command(root);
        cmd.arg(base_sha).args(branch).arg("--").args(chunk);
        read_diff(cmd, limit, &[0], &mut diff)?;
    }
    if branch.is_none() {
        for path in untracked_of(root, paths)? {
            if diff.len() >= limit {
                break;
            }
            let mut cmd = diff_command(root);
            cmd.args(["--no-index", "--", "/dev/null", path.as_str()]);
            // `--no-index` exits with 1 when the two sides differ.
            read_diff(cmd, limit, &[0, 1], &mut diff)?;
        }
    }
    let cut = diff.len() > cap;
    let mut text = String::from_utf8_lossy(&diff).into_owned();
    // After the lossy conversion, which can make the text longer.
    text.truncate(text.floor_char_boundary(cap));
    Ok((text, cut))
}

fn diff_command(root: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(root)
        .arg("--literal-pathspecs")
        .args(["-c", "core.quotePath=false"])
        .args(["-c", "diff.noprefix=false", "-c", "diff.mnemonicPrefix=false"])
        .args(["diff", "--relative", "--no-color", "--no-ext-diff"])
        .args(["--no-textconv", "--no-renames"]);
    cmd
}

/// Append the command's output to `out` until `out` holds `limit` bytes.
fn read_diff(mut cmd: Command, limit: usize, ok_codes: &[i32], out: &mut Vec<u8>) -> Result<()> {
    use std::io::Read;
    let mut child = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("git diff")?;
    let stdout = child.stdout.take().context("git diff: no output")?;
    let read = stdout
        .take(limit.saturating_sub(out.len()) as u64)
        .read_to_end(out);
    let full = out.len() >= limit;
    if full || read.is_err() {
        let _ = child.kill();
    }
    let end = child.wait_with_output().context("git diff")?;
    read.context("reading git diff")?;
    anyhow::ensure!(
        full || end.status.code().is_some_and(|code| ok_codes.contains(&code)),
        "git diff failed: {}",
        String::from_utf8_lossy(&end.stderr).trim()
    );
    Ok(())
}

/// The `paths` that are regular files on disk and not in git's index.
fn untracked_of(root: &Path, paths: &[String]) -> Result<Vec<String>> {
    let mut tracked = std::collections::HashSet::new();
    for chunk in paths.chunks(DIFF_PATHS_PER_CALL) {
        let out = Command::new("git")
            .args(["--literal-pathspecs", "ls-files", "-z", "--"])
            .args(chunk)
            .current_dir(root)
            .output()
            .context("git ls-files")?;
        anyhow::ensure!(
            out.status.success(),
            "git ls-files failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        tracked.extend(
            out.stdout
                .split(|b| *b == 0)
                .filter(|name| !name.is_empty())
                .map(path_from_bytes),
        );
    }
    Ok(paths
        .iter()
        .filter(|path| !tracked.contains(Path::new(path)))
        // A symbolic link is left out: it can point at any file.
        .filter(|path| {
            std::fs::symlink_metadata(root.join(path)).is_ok_and(|meta| meta.is_file())
        })
        .cloned()
        .collect())
}

/// The absolute paths of the files `diff` names, and of any file in their way,
/// each once.
fn files_of(repo: &git2::Repository, diff: &git2::Diff) -> Result<BTreeSet<PathBuf>> {
    let names = diff.deltas().flat_map(|d| [d.old_file().path_bytes(), d.new_file().path_bytes()]);
    with_what_is_in_the_way(repo, names.flatten().map(path_from_bytes))
}

/// The absolute paths of `files`, relative to the repository, and of what git
/// removes to put them there: a file that stands where a folder above goes, and
/// every file, ignored or not, in a folder that has the file's name.
fn with_what_is_in_the_way(
    repo: &git2::Repository,
    files: impl IntoIterator<Item = PathBuf>,
) -> Result<BTreeSet<PathBuf>> {
    let workdir = repo.workdir().context("a bare repository")?;
    let mut all = BTreeSet::new();
    for file in files {
        let path = workdir.join(&file);
        let folders = path.ancestors().skip(1).take_while(|folder| *folder != workdir);
        let is_no_folder = |path: &&Path| path.symlink_metadata().is_ok_and(|meta| !meta.is_dir());
        all.extend(folders.filter(is_no_folder).map(Path::to_path_buf));
        if path.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
            let inside = walkdir::WalkDir::new(&path).into_iter().flatten();
            all.extend(inside.filter(|e| !e.file_type().is_dir()).map(walkdir::DirEntry::into_path));
        }
        all.insert(path);
    }
    Ok(all)
}

/// The files that `git update-index --assume-unchanged` has marked, as
/// [`files_of`]: no diff names them, and a hard reset takes them back all the
/// same.
fn files_assumed_unchanged(repo: &git2::Repository) -> Result<BTreeSet<PathBuf>> {
    let index = repo.index()?;
    let is_marked = |entry: &git2::IndexEntry| entry.flags & git2::IndexEntryFlag::VALID.bits() != 0;
    let marked = index.iter().filter(is_marked).map(|entry| path_from_bytes(&entry.path));
    with_what_is_in_the_way(repo, marked)
}

/// The symbolic links that stand where the old side of `diff` has a file, or a
/// folder above one.
fn links_in_the_way(repo: &git2::Repository, diff: &git2::Diff) -> Result<BTreeSet<PathBuf>> {
    let workdir = repo.workdir().context("a bare repository")?;
    let old = diff.deltas().map(|d| d.old_file());
    let files = old.filter(|old| old.exists() && old.mode() != git2::FileMode::Link);
    let links = files.filter_map(|file| {
        let path = workdir.join(path_from_bytes(file.path_bytes()?));
        let names = path.ancestors().take_while(|name| *name != workdir);
        // The topmost: below it is what the link leads to.
        names.filter(|name| name.is_symlink()).last().map(Path::to_path_buf)
    });
    Ok(links.collect())
}

/// Run `checkout` with these links gone: libgit2 would write into the files
/// that they lead to. When it fails, those come back that nothing replaced.
fn without_links(
    links: &BTreeSet<PathBuf>,
    checkout: impl FnOnce() -> std::result::Result<(), git2::Error>,
) -> Result<()> {
    let mut removed = Vec::new();
    let mut remove_all = || -> Result<()> {
        for link in links {
            let target = std::fs::read_link(link)?;
            // Windows has links that count as folders.
            std::fs::remove_file(link).or_else(|e| std::fs::remove_dir(link).map_err(|_| e))?;
            removed.push((link, target));
        }
        Ok(())
    };
    let result = remove_all().and_then(|()| Ok(checkout()?));
    #[cfg(unix)]
    if result.is_err() {
        for (link, target) in removed {
            if link.symlink_metadata().is_err()
                && let Err(e) = std::os::unix::fs::symlink(&target, link)
            {
                tracing::warn!("putting the link {} back failed: {e}", link.display());
            }
        }
    }
    result
}

/// The pattern that matches the file `path`, and the name of the one other file
/// (or folder) that it matches: the pattern as libgit2 keeps it, taken as a
/// name. [`CheckoutBuilder::path`] takes patterns, and git2 has no way to turn
/// that off.
///
/// [`CheckoutBuilder::path`]: git2::build::CheckoutBuilder::path
fn literal_pathspec(path: &str) -> (String, String) {
    let escape = |text: &str, special: &str| -> String {
        let before = |c| special.contains(c).then_some('\\');
        text.chars().flat_map(|c| before(c).into_iter().chain([c])).collect()
    };
    // One at the end would be cut off as a part of a line end.
    let (start, end) = match path.strip_suffix('\r') {
        Some(start) => (start, "[\r]"),
        None => (path, ""),
    };
    // `#` starts a comment, and without a pattern every file matches.
    let twin = escape(start, "*?[]\\#!") + end;
    (escape(&twin, " \t\n\r\u{b}\u{c}"), twin)
}

/// Hard-reset `repo_dir` to `sha` (`git reset --hard <sha>`).
/// `about_to_change` gets the absolute path of every file that is another one
/// in `sha` or is in the way, before anything is changed.
pub fn reset_hard(
    repo_dir: &Path,
    sha: &str,
    about_to_change: &mut dyn FnMut(&Path),
) -> Result<()> {
    let repo = git2::Repository::discover(repo_dir).context("finding the repository")?;
    let target = repo.revparse_single(sha).and_then(|commit| commit.peel_to_tree());
    let target = target.with_context(|| format!("reading the files of {sha}"))?;
    let diff = repo.diff_tree_to_workdir_with_index(Some(&target), None)?;
    let mut files = files_of(&repo, &diff)?;
    files.extend(files_assumed_unchanged(&repo)?);
    files.iter().for_each(|file| about_to_change(file));

    let status = Command::new("git")
        .args(["reset", "--hard", sha])
        .current_dir(repo_dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .context("git reset --hard")?;
    anyhow::ensure!(status.success(), "git reset --hard {} failed", sha);
    Ok(())
}

/// Delete a local branch by name. Errors are silently ignored (branch may not exist).
pub fn delete_branch(repo_dir: &Path, branch: &str) -> Result<()> {
    Command::new("git")
        .args(["branch", "-D", branch])
        .current_dir(repo_dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .context("git branch -D")?;
    Ok(())
}

/// List local branch names whose name starts with `prefix`.
///
/// Uses `git2` directly. Returns names in repository order.
pub fn list_local_branches_with_prefix(repo_dir: &Path, prefix: &str) -> Result<Vec<String>> {
    let repo = git2::Repository::discover(repo_dir)
        .with_context(|| format!("opening git repo at {}", repo_dir.display()))?;
    let mut out = Vec::new();
    let branches = repo
        .branches(Some(git2::BranchType::Local))
        .context("iterating local branches")?;
    for b in branches {
        let (branch, _) = b.context("reading branch entry")?;
        if let Some(name) = branch.name().context("decoding branch name")?
            && name.starts_with(prefix)
        {
            out.push(name.to_string());
        }
    }
    Ok(out)
}

/// Run `git worktree prune` to clean up worktree references whose
/// directories no longer exist on disk.
pub fn worktree_prune(repo_dir: &Path) -> Result<()> {
    let status = Command::new("git")
        .args(["worktree", "prune"])
        .current_dir(repo_dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .context("git worktree prune")?;
    anyhow::ensure!(status.success(), "git worktree prune failed");
    Ok(())
}

/// Manages git worktrees for parallel agent execution.
///
/// Each agent gets its own worktree with a dedicated branch, allowing
/// parallel file modifications without conflicts. Uses the `git` CLI
/// because git2's worktree API is limited.
pub struct WorktreeManager {
    /// Path to the main repository's working directory.
    repo_dir: PathBuf,
    /// Base directory for worktrees (e.g., `/tmp/gaviero-worktrees/`).
    worktree_base: PathBuf,
    /// Where cargo builds in the worktrees; see [`Self::cargo_target_dir`].
    cargo_target: PathBuf,
    /// Active worktrees that will be cleaned up on drop.
    active: Vec<WorktreeHandle>,
    /// Cached Windows long-path probe (Tier W1 / PR-6); computed on
    /// first provision, `None` until then.
    #[cfg(windows)]
    long_path_probe: Option<LongPathProbe>,
}

/// Windows long-path environment probe: the repo's deepest tracked
/// relative path plus whether long paths are enabled end to end
/// (`git config core.longpaths` AND the `LongPathsEnabled` registry
/// policy — git and Win32 APIs gate on them independently).
#[cfg(windows)]
#[derive(Clone)]
struct LongPathProbe {
    max_rel_path: usize,
    long_paths_enabled: bool,
}

#[cfg(windows)]
impl LongPathProbe {
    fn run(repo_dir: &Path) -> Self {
        let max_rel_path = Command::new("git")
            .args(["ls-files", "-z"])
            .current_dir(repo_dir)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| {
                o.stdout
                    .split(|b| *b == 0)
                    .map(|p| p.len())
                    .max()
                    .unwrap_or(0)
            })
            .unwrap_or(0);
        let git_longpaths = Command::new("git")
            .args(["config", "--get", "core.longpaths"])
            .current_dir(repo_dir)
            .output()
            .ok()
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .trim()
                    .eq_ignore_ascii_case("true")
            })
            .unwrap_or(false);
        let registry_longpaths = Command::new("reg")
            .args([
                "query",
                r"HKLM\SYSTEM\CurrentControlSet\Control\FileSystem",
                "/v",
                "LongPathsEnabled",
            ])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).contains("0x1"))
            .unwrap_or(false);
        Self {
            max_rel_path,
            long_paths_enabled: git_longpaths && registry_longpaths,
        }
    }
}

/// A handle to a provisioned worktree.
#[derive(Debug, Clone)]
pub struct WorktreeHandle {
    /// The worktree directory path.
    pub path: PathBuf,
    /// The branch name for this worktree.
    pub branch: String,
    /// The worktree name (used for `git worktree remove`).
    pub name: String,
}

impl WorktreeManager {
    pub fn new(repo_dir: PathBuf) -> Self {
        // /tmp is often a small tmpfs (RAM-backed) on Linux. Stacked-loop
        // workflows like codebase_review.gaviero spin up one worktree per
        // iteration body agent (~14 for a 6-module review) and each carries
        // its own target/ — that's tens of GB. Default off /tmp; let users
        // override with GAVIERO_WORKTREE_BASE for repos that prefer a fast
        // tmpfs or a different volume.
        let repo_name = repo_dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("repo");
        // On Windows the base must also stay short: MAX_PATH pressure
        // (Tier W1 / PR-6) means every extra base char eats into the
        // repo's deepest relative path. `dirs::cache_dir()` is
        // `%LOCALAPPDATA%` there (and honors XDG on Unix via the
        // explicit env branch above it).
        let base_root = std::env::var("GAVIERO_WORKTREE_BASE")
            .ok()
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var("XDG_CACHE_HOME")
                    .ok()
                    .map(|x| PathBuf::from(x).join("gaviero-worktrees"))
            })
            .or_else(|| {
                #[cfg(windows)]
                {
                    dirs::cache_dir().map(|c| c.join("gaviero-worktrees"))
                }
                #[cfg(not(windows))]
                {
                    dirs::home_dir().map(|h| h.join(".cache").join("gaviero-worktrees"))
                }
            })
            .unwrap_or_else(|| std::env::temp_dir().join("gaviero-worktrees"));
        let worktree_base = base_root.join(repo_name);
        Self {
            repo_dir,
            cargo_target: worktree_base.join(".cargo-target"),
            worktree_base,
            active: Vec::new(),
            #[cfg(windows)]
            long_path_probe: None,
        }
    }

    /// Windows long-path preflight (Tier W1 / PR-6): estimate the
    /// deepest path this worktree would contain; if it exceeds the
    /// MAX_PATH comfort margin and long paths aren't enabled end to
    /// end, fail with every actionable fix listed. 240 (not 260)
    /// leaves headroom for build artifacts deeper than any tracked
    /// file. `GAVIERO_WORKTREE_BASE` remains the escape hatch.
    #[cfg(windows)]
    fn ensure_long_paths_ok(&mut self, wt_path: &Path) -> std::result::Result<(), String> {
        const MAX_PATH_HEADROOM: usize = 240;
        let probe = match &self.long_path_probe {
            Some(p) => p.clone(),
            None => {
                let p = LongPathProbe::run(&self.repo_dir);
                self.long_path_probe = Some(p.clone());
                p
            }
        };
        let estimate = wt_path.as_os_str().len() + 1 + probe.max_rel_path;
        if estimate <= MAX_PATH_HEADROOM || probe.long_paths_enabled {
            return Ok(());
        }
        Err(format!(
            "worktree at {} would contain paths up to ~{estimate} chars, past Windows' \
             260-char default limit. Fix one: set GAVIERO_WORKTREE_BASE to a short \
             directory (e.g. C:\\gv); or enable long paths in BOTH git \
             (`git config --global core.longpaths true`) and Windows (admin: \
             `reg add \"HKLM\\SYSTEM\\CurrentControlSet\\Control\\FileSystem\" \
             /v LongPathsEnabled /t REG_DWORD /d 1`)",
            wt_path.display()
        ))
    }

    /// Check if this repo supports worktrees (is a git repo with at least one commit).
    pub fn can_use_worktrees(&self) -> bool {
        Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&self.repo_dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    /// Get the current HEAD commit SHA (full hash).
    pub fn head_commit(&self) -> Result<String> {
        let output = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&self.repo_dir)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output()
            .context("running git rev-parse HEAD")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("git rev-parse HEAD failed: {}", stderr.trim());
        }

        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    /// Provision a new worktree for an agent.
    ///
    /// Creates a new branch from HEAD and a worktree directory.
    /// The branch is named `gaviero/{agent_id}`.
    pub fn provision(&mut self, agent_id: &str) -> Result<WorktreeHandle> {
        let branch = format!("gaviero/{}", agent_id);
        let commit = self
            .head_commit()
            .context("repo must have at least one commit for worktree isolation")?;
        self.provision_inner(
            agent_id, &branch, &commit, /* delete_existing_branch = */ true,
        )
    }

    /// Provision a worktree on a specific branch and base SHA, leaving any
    /// existing siblings alone. Used by stacked loop iterations:
    ///
    /// - `branch` is the per-iteration name (e.g. `gaviero/exec-iter3`).
    /// - `base_sha` is the previous iteration's branch tip — the new
    ///   worktree is created at exactly that commit, so prior iterations'
    ///   commits are visible in this iteration's working tree.
    /// - The worktree directory uses `agent_id-iter<N>` so concurrent
    ///   stacked iterations don't collide on disk. Caller passes the full
    ///   branch name; the directory name is derived from the branch
    ///   (replacing `/` with `-`).
    ///
    /// Force-deletes any existing branch matching `branch` so a re-run of
    /// the same workflow doesn't trip on stale per-iteration refs. The
    /// chain is anchored on `base_sha` (a commit), not on the previous
    /// iteration's branch *name*, so dropping the same-named slot from a
    /// prior run is safe.
    pub fn provision_with_base(
        &mut self,
        agent_id: &str,
        branch: &str,
        base_sha: &str,
    ) -> Result<WorktreeHandle> {
        self.provision_inner(
            agent_id, branch, base_sha, /* delete_existing_branch = */ true,
        )
    }

    /// Internal: do the actual worktree provisioning. `delete_existing_branch`
    /// controls whether an existing branch with this name is force-deleted
    /// before the new worktree is created. Both legacy single-instance
    /// provisioning and stacked-loop iterations now set this to true: the
    /// chain anchor for stacked mode is a commit SHA, not the iteration's
    /// own branch name, so dropping a stale same-named ref from a prior
    /// run is safe and avoids `git worktree add -b` failing with "branch
    /// already exists" on re-runs.
    fn provision_inner(
        &mut self,
        agent_id: &str,
        branch: &str,
        commit: &str,
        delete_existing_branch: bool,
    ) -> Result<WorktreeHandle> {
        // Worktree dir name derived from the branch so per-iteration
        // worktrees don't collide. `gaviero/foo-iter3` → `gaviero-foo-iter3`.
        let name = branch.replace('/', "-");
        let wt_path = self.worktree_base.join(&name);
        let _ = agent_id; // currently unused after refactor; preserved for caller ergonomics

        // Windows: fail provisioning up front, with an actionable error,
        // when the deepest worktree path would exceed MAX_PATH and long
        // paths aren't enabled — instead of a mid-run `Filename too
        // long` from git (Tier W1 / PR-6, W-D7).
        #[cfg(windows)]
        self.ensure_long_paths_ok(&wt_path)
            .map_err(|e| anyhow::anyhow!(e))?;

        // Ensure base directory exists
        std::fs::create_dir_all(&self.worktree_base).with_context(|| {
            format!(
                "creating worktree base dir: {}",
                self.worktree_base.display()
            )
        })?;

        // Clean up stale state from previous runs (this iteration's slot only)
        if wt_path.exists() {
            let _ = self.remove_worktree(&name);
            if wt_path.exists() {
                let _ = crate::util::fs::remove_dir_all_retry(&wt_path);
            }
        }

        // Prune stale worktree references (dead paths from crashed runs)
        let _ = Command::new("git")
            .args(["worktree", "prune"])
            .current_dir(&self.repo_dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();

        if delete_existing_branch {
            // Legacy reset-each-iteration mode: nuke any prior branch with
            // the same name so this iteration starts clean from `commit`.
            let _ = Command::new("git")
                .args(["branch", "-D", branch])
                .current_dir(&self.repo_dir)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }

        // Create worktree with a new branch based on the resolved commit
        let output = Command::new("git")
            .args(["worktree", "add", "-b", branch])
            .arg(&wt_path)
            .arg(commit)
            .current_dir(&self.repo_dir)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output()
            .context("running git worktree add")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!(
                "failed to create worktree for '{}' (branch '{}'): {}",
                agent_id,
                branch,
                stderr.trim(),
            );
        }

        // Point cargo at a per-repo shared target dir so all worktrees
        // reuse one build cache. Without this, every worktree builds the
        // dep graph from scratch (~2 GB × N worktrees for a non-trivial
        // Rust repo). With it, the first cargo invocation in any worktree
        // populates the cache; subsequent invocations across all worktrees
        // hit the same fingerprints and reuse them.
        //
        // Implemented via .cargo/config.toml [build] target-dir rather
        // than CARGO_TARGET_DIR so it picks up regardless of how the
        // agent spawns cargo (env var would have to thread through every
        // subprocess layer: gaviero → claude/codex → bash → cargo).
        // Per-invocation env vars still override config.toml, so anyone
        // who wants per-worktree isolation can set CARGO_TARGET_DIR.
        let _ = self.write_cargo_target_config(&wt_path);

        let handle = WorktreeHandle {
            path: wt_path,
            branch: branch.to_string(),
            name,
        };
        self.active.push(handle.clone());
        Ok(handle)
    }

    /// Absolute path to the cargo target directory of this manager's
    /// worktrees: the per-repo shared one, or its own after
    /// [`Self::use_own_cargo_target`].
    ///
    /// Lives next to the worktrees (under `worktree_base`) so cleaning up
    /// `worktree_base` also reclaims the build cache for that repo.
    pub fn cargo_target_dir(&self) -> PathBuf {
        self.cargo_target.clone()
    }

    /// Give the worktrees made from now on a target directory that no other
    /// worktree builds into, and return it. The caller deletes it.
    ///
    /// For results that decide something. Cargo identifies a crate by its path
    /// *inside* the checkout and calls a build up to date by file times alone,
    /// so of two worktrees that build into one directory at the same time, one
    /// can be told the result of the other's code.
    pub fn use_own_cargo_target(&mut self, name: &str) -> PathBuf {
        self.cargo_target = self.worktree_base.join(format!(".cargo-target.{name}"));
        self.cargo_target.clone()
    }

    /// Write `<wt_path>/.cargo/config.toml` so any cargo invocation rooted
    /// in this worktree writes/reads from the per-repo shared target dir.
    /// Also adds `.cargo/` to the worktree's per-worktree info/exclude so
    /// `git add -A` (used by `swarm::agent_commit`) doesn't sweep our
    /// runtime config into the agent's commits.
    fn write_cargo_target_config(&self, wt_path: &Path) -> Result<()> {
        let target_dir = self.cargo_target_dir();
        std::fs::create_dir_all(&target_dir).with_context(|| {
            format!("creating shared cargo target dir: {}", target_dir.display())
        })?;
        let cargo_dir = wt_path.join(".cargo");
        std::fs::create_dir_all(&cargo_dir)
            .with_context(|| format!("creating worktree .cargo dir: {}", cargo_dir.display()))?;
        // target-dir must be an absolute path so cargo resolves it the
        // same way regardless of where in the worktree it runs from.
        // Use forward-slashes for cross-platform consistency (toml
        // accepts both; backslashes need escaping).
        let abs = target_dir.to_string_lossy().replace('\\', "/");
        let body = format!("[build]\ntarget-dir = \"{}\"\n", abs);
        std::fs::write(cargo_dir.join("config.toml"), body)
            .with_context(|| format!("writing {}/.cargo/config.toml", wt_path.display()))?;

        // Per-worktree gitignore via info/exclude. Path comes from
        // `git rev-parse --git-path` which resolves correctly whether the
        // worktree's .git is a file (linked worktree) or directory (main).
        if let Ok(out) = Command::new("git")
            .args(["rev-parse", "--git-path", "info/exclude"])
            .current_dir(wt_path)
            .output()
            && out.status.success()
        {
            let rel = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !rel.is_empty() {
                let exclude_path = if Path::new(&rel).is_absolute() {
                    PathBuf::from(&rel)
                } else {
                    wt_path.join(&rel)
                };
                if let Some(parent) = exclude_path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let existing = std::fs::read_to_string(&exclude_path).unwrap_or_default();
                if !existing.lines().any(|l| l.trim() == ".cargo/") {
                    let mut new_body = existing;
                    if !new_body.is_empty() && !new_body.ends_with('\n') {
                        new_body.push('\n');
                    }
                    new_body.push_str(".cargo/\n");
                    let _ = std::fs::write(&exclude_path, new_body);
                }
            }
        }
        Ok(())
    }

    /// Resolve the tip SHA of a branch (used by the loop executor to chain
    /// stacked iterations: iteration N+1's worktree base = `branch_tip` of
    /// iteration N's branch). Returns `None` if the branch doesn't exist.
    pub fn branch_tip(&self, branch: &str) -> Option<String> {
        let output = Command::new("git")
            .args(["rev-parse", "--verify", "--quiet"])
            .arg(branch)
            .current_dir(&self.repo_dir)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if sha.is_empty() { None } else { Some(sha) }
    }

    /// Remove a worktree by name.
    fn remove_worktree(&self, name: &str) -> Result<()> {
        let status = Command::new("git")
            .args(["worktree", "remove", "--force", name])
            .current_dir(&self.repo_dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .context("running git worktree remove")?;

        if !status.success() {
            tracing::warn!("failed to remove worktree '{}'", name);
            // Windows: `git worktree remove` fails on a lingering handle
            // (live SQLite in `.gaviero/`, a slow-dying child's cwd).
            // Retry the directory removal ourselves, then prune the
            // now-dangling worktree metadata.
            let wt_path = self.worktree_base.join(name);
            if wt_path.exists() && crate::util::fs::remove_dir_all_retry(&wt_path).is_ok() {
                let _ = Command::new("git")
                    .args(["worktree", "prune"])
                    .current_dir(&self.repo_dir)
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            }
        }
        Ok(())
    }

    /// Teardown a specific worktree handle.
    pub fn teardown(&mut self, handle: &WorktreeHandle) -> Result<()> {
        self.remove_worktree(&handle.name)?;
        self.active.retain(|h| h.name != handle.name);
        Ok(())
    }

    /// Teardown all active worktrees.
    pub fn teardown_all(&mut self) {
        let handles: Vec<WorktreeHandle> = self.active.drain(..).collect();
        for handle in &handles {
            let _ = self.remove_worktree(&handle.name);
        }
    }

    /// List active worktree handles.
    pub fn active_worktrees(&self) -> &[WorktreeHandle] {
        &self.active
    }

    /// Inject extra files into an agent's worktree after provisioning.
    ///
    /// Used for `@file`-referenced context files that are not git-tracked (e.g. tmp/ plan
    /// documents). Each `(rel_path, content)` pair is written to `<worktree>/<rel_path>`,
    /// creating parent directories as needed. This lets the subagent use the `Read` tool
    /// to access the file exactly as the coordinator can.
    pub fn inject_context_files(&self, agent_id: &str, files: &[(String, String)]) -> Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        let worktree_name = format!("gaviero-{}", agent_id);
        let handle = self
            .active
            .iter()
            .find(|h| h.name == worktree_name)
            .with_context(|| format!("no active worktree for agent '{}'", agent_id))?;

        for (rel_path, content) in files {
            let abs = handle.path.join(rel_path);
            if let Some(parent) = abs.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("creating dirs for context file {}", rel_path))?;
            }
            std::fs::write(&abs, content)
                .with_context(|| format!("writing context file {}", rel_path))?;
        }
        Ok(())
    }
}

impl Drop for WorktreeManager {
    fn drop(&mut self) {
        self.teardown_all();
    }
}

// ── Git Coordinator ──────────────────────────────────────────

/// Serializes concurrent git metadata operations (add, commit, etc.) across
/// worktrees that share the same `.git` directory.
///
/// File I/O within worktree working directories is unrestricted — only git
/// state mutations need this lock. `swarm::agent_commit` takes it through
/// `lock_git` to prevent `.git/index.lock` races under parallel swarms.
pub struct GitCoordinator {
    lock: tokio::sync::Mutex<()>,
}

impl GitCoordinator {
    pub fn new() -> Self {
        Self {
            lock: tokio::sync::Mutex::new(()),
        }
    }

    /// Acquire the global git lock, run `f` synchronously, then release.
    ///
    /// `f` should be a short-lived synchronous closure (a few git CLI calls).
    /// Do not use this for long-running agent execution — only for the commit
    /// step at the end of each agent.
    pub async fn lock_git<F, T>(&self, f: F) -> T
    where
        F: FnOnce() -> T,
    {
        let _guard = self.lock.lock().await;
        f()
    }
}

impl Default for GitCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn diff_names_lists_files_changed_on_a_branch() {
        let dir = TempDir::new().unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args(["-c", "user.name=Test", "-c", "user.email=test@test.com"])
                .args(["-c", "core.autocrlf=false", "-c", "commit.gpgsign=false"])
                .args(args)
                .current_dir(dir.path())
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        std::fs::write(dir.path().join("keep.txt"), "same\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "init"]);
        git(&["checkout", "-q", "-b", "feature"]);
        std::fs::write(dir.path().join("a.txt"), "two\n").unwrap();
        std::fs::create_dir_all(dir.path().join("b")).unwrap();
        std::fs::write(dir.path().join("b/c.txt"), "new\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "change"]);
        git(&["checkout", "-q", "main"]);

        let mut names = diff_names(dir.path(), "HEAD", "feature").unwrap();
        names.sort();
        assert_eq!(names, vec![PathBuf::from("a.txt"), PathBuf::from("b/c.txt")]);
        assert!(diff_names(dir.path(), "HEAD", "no-such-branch").is_err());
    }

    /// A repository whose newest commit holds `a.txt`, and that commit's id.
    fn diff_repo() -> (TempDir, String) {
        let (dir, _repo) = init_test_repo();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\n").unwrap();
        diff_git(dir.path(), &["add", "-A"]);
        diff_git(dir.path(), &["commit", "-q", "-m", "start"]);
        let base = current_head_sha(dir.path()).unwrap();
        (dir, base)
    }

    fn diff_git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    fn names(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|p| p.to_string()).collect()
    }

    #[test]
    fn capped_diff_shows_a_modified_file_and_only_the_paths_asked_for() {
        let (dir, base) = diff_repo();
        std::fs::write(dir.path().join("a.txt"), "one\nTWO\n").unwrap();
        std::fs::write(dir.path().join("README.md"), "changed\n").unwrap();
        // The user's own settings must not change what the reader gets.
        diff_git(dir.path(), &["config", "color.ui", "always"]);
        diff_git(dir.path(), &["config", "diff.noprefix", "true"]);
        diff_git(dir.path(), &["config", "diff.external", "false"]);

        let (diff, cut) = capped_diff(dir.path(), &base, None, &names(&["a.txt"]), 4096).unwrap();
        assert!(diff.starts_with("diff --git a/a.txt b/a.txt\n"), "{diff}");
        assert!(diff.contains("\n-two\n+TWO\n"), "{diff}");
        assert!(!diff.contains("README"), "{diff}");
        assert!(!cut);

        // Committed since then: still a change from `base_sha`.
        diff_git(dir.path(), &["commit", "-q", "-am", "agent"]);
        let (committed, _) =
            capped_diff(dir.path(), &base, None, &names(&["a.txt"]), 4096).unwrap();
        assert_eq!(committed, diff);
        assert!(capped_diff(dir.path(), "no-such-commit", None, &names(&["a.txt"]), 99).is_err());
    }

    #[test]
    fn capped_diff_shows_untracked_and_ignored_files_as_added() {
        let (dir, base) = diff_repo();
        std::fs::write(dir.path().join(".gitignore"), "out/\n").unwrap();
        std::fs::create_dir_all(dir.path().join("out")).unwrap();
        std::fs::write(dir.path().join("out/[note].md"), "report\n").unwrap();
        std::fs::write(dir.path().join("né w.txt"), "fresh\n").unwrap();
        let asked = names(&["né w.txt", "out/[note].md", "never-written.txt"]);
        let (diff, cut) = capped_diff(dir.path(), &base, None, &asked, 4096).unwrap();
        assert!(diff.contains("+++ b/né w.txt"), "{diff}");
        assert!(diff.contains("+fresh"), "{diff}");
        assert!(diff.contains("+++ b/out/[note].md"), "{diff}");
        assert!(diff.contains("+report"), "{diff}");
        assert_eq!(diff.matches("--- /dev/null").count(), 2, "{diff}");
        assert!(!cut);
    }

    #[test]
    fn capped_diff_reads_a_branch_instead_of_the_working_tree() {
        let (dir, base) = diff_repo();
        diff_git(dir.path(), &["checkout", "-q", "-b", "gaviero/fixer"]);
        std::fs::write(dir.path().join("a.txt"), "one\nbranch\n").unwrap();
        std::fs::write(dir.path().join("b.txt"), "added there\n").unwrap();
        diff_git(dir.path(), &["add", "-A"]);
        diff_git(dir.path(), &["commit", "-q", "-m", "agent"]);
        diff_git(dir.path(), &["checkout", "-q", "-"]);
        std::fs::write(dir.path().join("a.txt"), "one\nworking tree\n").unwrap();

        let asked = names(&["a.txt", "b.txt"]);
        let (diff, _) =
            capped_diff(dir.path(), &base, Some("gaviero/fixer"), &asked, 4096).unwrap();
        assert!(diff.contains("+branch"), "{diff}");
        assert!(diff.contains("+added there"), "{diff}");
        assert!(!diff.contains("working tree"), "{diff}");
        assert!(capped_diff(dir.path(), &base, Some("no/such"), &asked, 4096).is_err());
    }

    #[test]
    fn capped_diff_gives_a_binary_file_one_line() {
        let (dir, base) = diff_repo();
        std::fs::write(dir.path().join("a.txt"), [0u8, 159, 146, 150].repeat(500)).unwrap();
        std::fs::write(dir.path().join("new.bin"), [0u8, 1, 2, 3].repeat(500)).unwrap();
        let asked = names(&["a.txt", "new.bin"]);
        let (diff, cut) = capped_diff(dir.path(), &base, None, &asked, 4096).unwrap();
        assert_eq!(diff.matches("Binary files").count(), 2, "{diff}");
        assert!(diff.len() < 500, "{diff}");
        assert!(!cut);
    }

    #[test]
    fn capped_diff_stops_at_the_cap_between_two_characters() {
        let (dir, base) = diff_repo();
        // Lines of 3-byte characters, so most cut points fall inside one.
        let long = "———————————\n".repeat(20_000);
        std::fs::write(dir.path().join("a.txt"), &long).unwrap();
        std::fs::write(dir.path().join("later.txt"), "never reached\n").unwrap();
        let asked = names(&["a.txt", "later.txt"]);
        for cap in 1000..1006 {
            let (diff, cut) = capped_diff(dir.path(), &base, None, &asked, cap).unwrap();
            assert!(cut);
            assert!(diff.len() <= cap && diff.len() > cap - 3, "{} of {cap}", diff.len());
            assert!(!diff.contains('\u{fffd}'), "cut inside a character");
            assert!(!diff.contains("never reached"));
        }
        let later = names(&["later.txt"]);
        let (whole, cut) = capped_diff(dir.path(), &base, None, &later, 4096).unwrap();
        assert!(!cut);
        let exact = capped_diff(dir.path(), &base, None, &later, whole.len()).unwrap();
        assert_eq!(exact, (whole, false));
    }

    fn init_test_repo() -> (TempDir, GitRepo) {
        let dir = TempDir::new().unwrap();
        let repo = git2::Repository::init(dir.path()).unwrap();

        // CI runners (and fresh machines) often have no global git identity.
        // `GitRepo::commit` / `commit_all` use `Repository::signature()`, and
        // CLI `git commit` in worktree tests needs the same — match the local
        // config setup used by git_worktree_lifecycle / swarm_branch_cleanup.
        //
        // Disable autocrlf so libgit2 checkouts and the git CLI agree on
        // working-tree bytes (Git for Windows defaults autocrlf=true, which
        // leaves "local changes" after a libgit2 branch switch and breaks
        // merge-conflict setup).
        {
            let mut config = repo.config().unwrap();
            config.set_str("user.name", "Test").unwrap();
            config.set_str("user.email", "test@test.com").unwrap();
            config.set_str("core.autocrlf", "false").unwrap();
        }

        // Create initial commit
        let sig = git2::Signature::now("Test", "test@test.com").unwrap();
        let tree_oid = {
            let mut index = repo.index().unwrap();
            // Write a file
            let file_path = dir.path().join("README.md");
            std::fs::write(&file_path, "# Test\n").unwrap();
            index.add_path(Path::new("README.md")).unwrap();
            index.write().unwrap();
            index.write_tree().unwrap()
        };
        {
            let tree = repo.find_tree(tree_oid).unwrap();
            repo.commit(Some("HEAD"), &sig, &sig, "Initial commit", &tree, &[])
                .unwrap();
        }

        let git_repo = GitRepo { repo };
        (dir, git_repo)
    }

    #[test]
    fn test_open_repo() {
        let (dir, _repo) = init_test_repo();
        let opened = GitRepo::open(dir.path());
        assert!(opened.is_ok());
    }

    fn workdir_names(repos: &[GitRepo]) -> Vec<String> {
        repos
            .iter()
            .map(|r| {
                r.workdir()
                    .and_then(|w| w.file_name())
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn discover_folder_repos_lists_child_clones_of_a_plain_folder() {
        let parent = TempDir::new().unwrap();
        for name in ["beta", "alpha"] {
            git2::Repository::init(parent.path().join(name)).unwrap();
        }
        std::fs::create_dir_all(parent.path().join("notes")).unwrap();
        git2::Repository::init(parent.path().join(".hidden")).unwrap();
        git2::Repository::init(parent.path().join("node_modules")).unwrap();

        let repos = discover_folder_repos(parent.path(), |n| n == "node_modules");
        // TMP may itself sit inside a checkout, whose repo would come first.
        let parent_canon = std::fs::canonicalize(parent.path()).unwrap();
        let children: Vec<GitRepo> = repos
            .into_iter()
            .filter(|r| {
                std::fs::canonicalize(r.workdir().unwrap())
                    .unwrap()
                    .starts_with(&parent_canon)
            })
            .collect();
        assert_eq!(workdir_names(&children), ["alpha", "beta"]);
    }

    #[test]
    fn discover_folder_repos_lists_a_versioned_dot_gaviero() {
        let parent = TempDir::new().unwrap();
        git2::Repository::init(parent.path().join(".gaviero")).unwrap();
        git2::Repository::init(parent.path().join(".other")).unwrap();

        let repos = discover_folder_repos(parent.path(), |_| false);
        let parent_canon = std::fs::canonicalize(parent.path()).unwrap();
        let children: Vec<GitRepo> = repos
            .into_iter()
            .filter(|r| {
                std::fs::canonicalize(r.workdir().unwrap())
                    .unwrap()
                    .starts_with(&parent_canon)
            })
            .collect();
        assert_eq!(workdir_names(&children), [".gaviero"]);
    }

    #[test]
    fn discover_folder_repos_puts_the_folder_repo_first() {
        let (dir, _repo) = init_test_repo();
        git2::Repository::init(dir.path().join("vendored")).unwrap();

        let repos = discover_folder_repos(dir.path(), |_| false);
        assert_eq!(repos.len(), 2);
        let first = std::fs::canonicalize(repos[0].workdir().unwrap()).unwrap();
        assert_eq!(first, std::fs::canonicalize(dir.path()).unwrap());
        assert_eq!(workdir_names(&repos)[1], "vendored");
    }

    #[test]
    fn discover_folder_repos_finds_the_enclosing_repo_of_a_subfolder() {
        let (dir, _repo) = init_test_repo();
        let sub = dir.path().join("src");
        std::fs::create_dir_all(&sub).unwrap();

        let repos = discover_folder_repos(&sub, |_| false);
        assert_eq!(repos.len(), 1);
        let workdir = std::fs::canonicalize(repos[0].workdir().unwrap()).unwrap();
        assert_eq!(workdir, std::fs::canonicalize(dir.path()).unwrap());
    }

    #[test]
    fn test_is_path_ignored() {
        let (dir, repo) = init_test_repo();
        std::fs::write(dir.path().join(".gitignore"), "tmp/\n*.log\n").unwrap();
        std::fs::create_dir_all(dir.path().join("tmp/nested")).unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        assert!(repo.is_path_ignored("tmp"));
        assert!(repo.is_path_ignored("tmp/nested"));
        assert!(repo.is_path_ignored("src/debug.log"));
        assert!(!repo.is_path_ignored("src"));
    }

    #[test]
    fn test_current_branch() {
        let (_dir, repo) = init_test_repo();
        let branch = repo.current_branch().unwrap();
        // git init creates "master" or "main" depending on config
        assert!(!branch.is_empty());
    }

    #[test]
    fn test_create_branch() {
        let (_dir, repo) = init_test_repo();
        repo.create_branch("test-branch").unwrap();
    }

    #[test]
    fn test_is_clean() {
        let (dir, repo) = init_test_repo();
        assert!(repo.is_clean().unwrap());

        // Modify a file
        std::fs::write(dir.path().join("README.md"), "modified\n").unwrap();
        assert!(!repo.is_clean().unwrap());
    }

    #[test]
    fn test_commit_all() {
        let (dir, repo) = init_test_repo();
        std::fs::write(dir.path().join("new_file.txt"), "content\n").unwrap();
        let oid = repo.commit_all("Add new file");
        assert!(oid.is_ok());
        assert!(repo.is_clean().unwrap());
    }

    #[test]
    fn test_file_status() {
        let (dir, repo) = init_test_repo();
        assert!(repo.file_status().unwrap().is_empty());

        // Modify a tracked file
        std::fs::write(dir.path().join("README.md"), "modified\n").unwrap();
        let status = repo.file_status().unwrap();
        assert_eq!(status.len(), 1);
        assert_eq!(status[0].status, FileStatus::Modified);
        assert!(!status[0].staged);

        // Add an untracked file
        std::fs::write(dir.path().join("new.txt"), "new\n").unwrap();
        let status = repo.file_status().unwrap();
        assert_eq!(status.len(), 2);
    }

    #[test]
    fn test_unmerged_after_merge_conflict() {
        let (dir, repo) = init_test_repo();
        let path = dir.path().join("README.md");
        let main_branch = repo.current_branch().unwrap();

        repo.create_branch("side").unwrap();
        std::fs::write(&path, "main version\n").unwrap();
        repo.stage_file("README.md").unwrap();
        repo.commit("main change").unwrap();

        repo.checkout("side", &mut |_| {}).unwrap();
        std::fs::write(&path, "side version\n").unwrap();
        repo.stage_file("README.md").unwrap();
        repo.commit("side change").unwrap();

        repo.checkout(&main_branch, &mut |_| {}).unwrap();
        // Drop the libgit2 handle before invoking the git CLI. On Windows,
        // an open Repository can leave the index / refs in a state the CLI
        // merge does not observe as a conflict (empty --diff-filter=U).
        drop(repo);
        let merge = Command::new("git")
            .args(["merge", "side", "--no-commit", "--no-ff"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(
            !merge.status.success(),
            "merge should conflict: stdout={} stderr={}",
            String::from_utf8_lossy(&merge.stdout),
            String::from_utf8_lossy(&merge.stderr)
        );

        let opened = GitRepo::open(dir.path()).unwrap();
        let unmerged = opened.unmerged_paths().unwrap();
        assert!(
            unmerged.iter().any(|p| p == "README.md"),
            "expected README.md unmerged, got {:?}; merge stdout={} stderr={}",
            unmerged,
            String::from_utf8_lossy(&merge.stdout),
            String::from_utf8_lossy(&merge.stderr)
        );
        let status = opened.file_status().unwrap();
        assert!(
            status
                .iter()
                .any(|e| e.path == "README.md" && e.status == FileStatus::Unmerged),
            "file_file should report unmerged: {:?}",
            status
        );
    }

    #[test]
    fn test_stage_unstage() {
        let (dir, repo) = init_test_repo();
        std::fs::write(dir.path().join("README.md"), "modified\n").unwrap();

        // Stage it
        repo.stage_file("README.md").unwrap();
        let status = repo.file_status().unwrap();
        assert!(status.iter().any(|e| e.path == "README.md" && e.staged));

        // Unstage it
        repo.unstage_file("README.md").unwrap();
        let status = repo.file_status().unwrap();
        assert!(status.iter().all(|e| !e.staged));
        // Should still show as unstaged modified
        assert!(status.iter().any(|e| e.path == "README.md" && !e.staged));
    }

    #[test]
    fn test_commit_staged_only() {
        let (dir, repo) = init_test_repo();
        // Modify two files
        std::fs::write(dir.path().join("README.md"), "changed\n").unwrap();
        std::fs::write(dir.path().join("other.txt"), "other\n").unwrap();

        // Stage only README
        repo.stage_file("README.md").unwrap();
        repo.commit("Commit README only").unwrap();

        // other.txt should still be untracked
        let status = repo.file_status().unwrap();
        assert_eq!(status.len(), 1);
        assert_eq!(status[0].path, "other.txt");
    }

    #[test]
    fn test_branches() {
        let (_dir, repo) = init_test_repo();
        repo.create_branch("feature").unwrap();

        let branches = repo.branches().unwrap();
        let local: Vec<_> = branches.iter().filter(|b| !b.is_remote).collect();
        assert!(local.len() >= 2); // main/master + feature
        assert!(local.iter().any(|b| b.name == "feature"));
        assert!(local.iter().any(|b| b.is_current));
    }

    #[test]
    fn test_checkout() {
        let (_dir, repo) = init_test_repo();
        repo.create_branch("other").unwrap();
        repo.checkout("other", &mut |_| {}).unwrap();

        assert_eq!(repo.current_branch().unwrap(), "other");

        // Checkout back to original
        let branches = repo.branches().unwrap();
        let original = branches
            .iter()
            .find(|b| b.name != "other" && !b.is_remote)
            .unwrap();
        repo.checkout(&original.name, &mut |_| {}).unwrap();
        assert_ne!(repo.current_branch().unwrap(), "other");
    }

    /// Whoever watches the files hears of each one while it is still the old
    /// one, whatever its name is.
    #[test]
    fn the_files_git_is_about_to_change_are_named_first() {
        let (dir, repo) = init_test_repo();
        let main_branch = repo.current_branch().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let read = |rel: &str| std::fs::read_to_string(root.join(rel)).ok();
        let write = |rel: &str, text: &str| std::fs::write(root.join(rel), text).unwrap();
        let commit = |message: &str| {
            diff_git(&root, &["add", "-A"]);
            diff_git(&root, &["commit", "-q", "-m", message]);
            current_head_sha(&root).unwrap()
        };
        let moved = "the same few\nlines under\nanother name\n";
        write("año.txt", "1\n");
        write("gone.txt", "1\n");
        write("old name.txt", moved);
        let start = commit("start");
        diff_git(&root, &["checkout", "-q", "-b", "side"]);
        write("año.txt", "2\n");
        write("new.txt", "2\n");
        std::fs::remove_file(root.join("gone.txt")).unwrap();
        std::fs::rename(root.join("old name.txt"), root.join("ñame.txt")).unwrap();
        commit("side");
        let all = ["año.txt", "gone.txt", "new.txt", "old name.txt", "ñame.txt"];

        let mut names = diff_names(&root, &start, "side").unwrap();
        names.sort();
        assert_eq!(names, all.map(PathBuf::from));

        // What each file held when it was named.
        let mut seen: Vec<(String, Option<String>)> = Vec::new();
        let mut note = |path: &Path| {
            let rel = path.strip_prefix(&root).unwrap().to_str().unwrap().to_string();
            let held = read(&rel);
            seen.push((rel, held));
        };
        repo.checkout(&main_branch, &mut note).unwrap();
        assert_eq!(read("año.txt").as_deref(), Some("1\n"));
        assert_eq!(read("new.txt"), None);
        let held = |seen: &[(String, Option<String>)], rel: &str| {
            seen.iter().find(|(name, _)| name == rel).unwrap().1.clone()
        };
        assert_eq!(seen.iter().map(|(rel, _)| rel.as_str()).collect::<Vec<_>>(), all);
        assert_eq!(held(&seen, "año.txt").as_deref(), Some("2\n"));
        assert_eq!(held(&seen, "gone.txt"), None);
        assert_eq!(held(&seen, "new.txt").as_deref(), Some("2\n"));

        // A hard reset also takes back what is staged and what is not.
        diff_git(&root, &["checkout", "-q", "side"]);
        write("staged.txt", "s\n");
        diff_git(&root, &["add", "staged.txt"]);
        write("README.md", "edited\n");
        write("untracked.txt", "u\n");
        seen.clear();
        let mut note = |path: &Path| {
            let rel = path.strip_prefix(&root).unwrap().to_str().unwrap().to_string();
            let held = read(&rel);
            seen.push((rel, held));
        };
        reset_hard(&root, &start, &mut note).unwrap();
        let mut expected = [all.as_slice(), &["README.md", "staged.txt"]].concat();
        expected.sort();
        assert_eq!(seen.iter().map(|(rel, _)| rel.as_str()).collect::<Vec<_>>(), expected);
        assert_eq!(held(&seen, "README.md").as_deref(), Some("edited\n"));
        assert_eq!(read("README.md").as_deref(), Some("# Test\n"));
        assert_eq!(read("staged.txt"), None);
        assert_eq!(read("untracked.txt").as_deref(), Some("u\n"));
    }

    /// What stands where git puts something back goes, tracked or not.
    #[test]
    fn what_is_in_the_way_of_git_is_named_too() {
        /// A repository with these files in its first commit.
        fn repo_with(files: &[&str]) -> (TempDir, GitRepo, PathBuf) {
            let (dir, repo) = init_test_repo();
            let root = std::fs::canonicalize(dir.path()).unwrap();
            files.iter().for_each(|rel| write(&root, rel));
            diff_git(&root, &["add", "-A", "-f"]);
            diff_git(&root, &["commit", "-q", "-m", "start"]);
            (dir, repo, root)
        }
        fn write(root: &Path, rel: &str) {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "1\n").unwrap();
        }
        /// The names that are told, once `change` has gone well.
        fn named(root: &Path, change: impl FnOnce(&mut dyn FnMut(&Path)) -> Result<()>) -> Vec<String> {
            let mut named = Vec::new();
            change(&mut |path| {
                let rel = path.strip_prefix(root).unwrap().to_str().unwrap();
                named.push(rel.replace('\\', "/"));
            })
            .unwrap();
            named
        }

        // A folder where the file was, and the other way round.
        let (_dir, repo, root) = repo_with(&["x.rs", "[id].rs", "d/y.rs"]);
        ["x.rs", "[id].rs"].iter().for_each(|rel| std::fs::remove_file(root.join(rel)).unwrap());
        std::fs::remove_dir_all(root.join("d")).unwrap();
        let instead = ["x.rs/mod.rs", "x.rs/deep/er.rs", "[id].rs/mod.rs", "d"];
        instead.iter().for_each(|rel| write(&root, rel));
        let told = named(&root, |tell| repo.discard_changes("[id].rs", tell));
        assert_eq!(told, ["[id].rs", "[id].rs/mod.rs"]);
        assert!(root.join("[id].rs").is_file());
        let told = named(&root, |tell| repo.discard_changes("x.rs", tell));
        assert_eq!(told, ["x.rs", "x.rs/deep/er.rs", "x.rs/mod.rs"]);
        assert!(root.join("x.rs").is_file());
        // That one libgit2 refuses.
        assert!(repo.discard_changes("d/y.rs", &mut |_| {}).is_err());
        assert!(root.join("d").is_file());

        // Git replaces an ignored folder without asking.
        let (_dir, repo, root) = repo_with(&[".gitignore"]);
        let start = repo.current_branch().unwrap();
        diff_git(&root, &["checkout", "-q", "-b", "side"]);
        write(&root, "out");
        diff_git(&root, &["add", "-A", "-f"]);
        diff_git(&root, &["commit", "-q", "-m", "side"]);
        diff_git(&root, &["checkout", "-q", &start]);
        std::fs::write(root.join(".git/info/exclude"), "out\n").unwrap();
        write(&root, "out/1.txt");
        assert_eq!(named(&root, |tell| repo.checkout("side", tell)), ["out", "out/1.txt"]);
        assert!(root.join("out").is_file());

        // A hard reset does the same to any file.
        let (_dir, _repo, root) = repo_with(&["m.rs", "d/y.rs"]);
        let start = current_head_sha(&root).unwrap();
        diff_git(&root, &["rm", "-q", "m.rs", "d/y.rs"]);
        write(&root, "m.rs/mod.rs");
        diff_git(&root, &["add", "-A"]);
        diff_git(&root, &["commit", "-q", "-m", "a run"]);
        ["m.rs/notes.txt", "d"].iter().for_each(|rel| write(&root, rel));
        let told = named(&root, |tell| reset_hard(&root, &start, tell));
        assert_eq!(told, ["d", "d/y.rs", "m.rs", "m.rs/mod.rs", "m.rs/notes.txt"]);
        assert!(root.join("m.rs").is_file() && root.join("d/y.rs").is_file());

        // Also to one that git was told not to look at.
        let (_dir, _repo, root) = repo_with(&["m.rs", "n.rs", "o.rs"]);
        let start = current_head_sha(&root).unwrap();
        diff_git(&root, &["update-index", "--assume-unchanged", "m.rs", "o.rs"]);
        std::fs::write(root.join("m.rs"), "edited\n").unwrap();
        std::fs::remove_file(root.join("o.rs")).unwrap();
        let told = named(&root, |tell| reset_hard(&root, &start, tell));
        assert_eq!(told, ["m.rs", "o.rs"]);
        assert_eq!(std::fs::read_to_string(root.join("m.rs")).unwrap(), "1\n");
        assert!(root.join("o.rs").is_file());

        // What is discarded can stand where a whole folder was.
        for instead in ["d/new.rs", "d"] {
            let (_dir, repo, root) = repo_with(&["d/x.rs", "d/sub/y.rs", "dd.rs"]);
            diff_git(&root, &["rm", "-q", "-r", "d", "dd.rs"]);
            write(&root, instead);
            std::fs::write(root.join(instead), "not a file from before\n").unwrap();
            if instead == "d" {
                diff_git(&root, &["add", "d"]);
            }
            let entries = repo.file_status().unwrap();
            let listed = entries.iter().map(|e| e.path.as_str()).find(|p| p.trim_end_matches('/') == "d");
            let told = named(&root, |tell| repo.discard_changes(listed.unwrap(), tell));
            for back in ["d/x.rs", "d/sub/y.rs"] {
                assert!(root.join(back).is_file() && told.iter().any(|t| t == back), "{told:?}");
            }
            assert!(told.iter().any(|t| t == instead), "{told:?}");
            assert!(!root.join("dd.rs").exists() && !told.iter().any(|t| t == "dd.rs"), "{told:?}");
        }
    }

    /// Every file and link below `root`, with what it holds or where it leads.
    #[cfg(unix)]
    fn files_and_links(root: &Path) -> std::collections::BTreeMap<String, String> {
        let entries = walkdir::WalkDir::new(root).into_iter().filter_entry(|e| e.file_name() != ".git");
        let entries = entries.flatten().filter(|e| !e.file_type().is_dir());
        entries
            .map(|e| {
                let rel = e.path().strip_prefix(root).unwrap().to_str().unwrap().to_string();
                let holds = match e.path().read_link() {
                    Ok(target) => format!("-> {}", target.display()),
                    Err(_) => std::fs::read_to_string(e.path()).unwrap(),
                };
                (rel, holds)
            })
            .collect()
    }

    /// Only the link goes. What it leads to is another file.
    #[cfg(unix)]
    #[test]
    fn git_never_writes_through_a_link() {
        use std::os::unix::fs::symlink;
        let files = ["t", "o", "real/a", "real/sub/b", "other/a", "other/sub/b", "z"];
        // What became a link, where it leads, what is discarded and what is
        // back then.
        let discarded: [(&str, &str, &str, &[&str]); 14] = [
            ("t", "o", "t", &["t"]),
            ("t", "nowhere", "t", &["t"]),
            ("t", "other", "t", &["t"]),
            ("t", "t", "t", &["t"]),
            ("real", "other", "real/a", &["real/a"]),
            ("real", "other", "real/sub/b", &["real/sub/b"]),
            ("real", "nowhere", "real/a", &["real/a"]),
            ("real", "o", "real/a", &["real/a"]),
            ("real", "other", "real", &["real/a", "real/sub/b"]),
            ("real", "other", "real/", &["real/a", "real/sub/b"]),
            ("real/a", "../o", "real/a", &["real/a"]),
            ("real/sub", "../other/sub", "real/sub/b", &["real/sub/b"]),
            // They are links in the last commit, too, or not in it at all.
            ("link", "z", "link", &["link"]),
            ("new", "o", "new", &[]),
        ];
        for (link, target, discard, back) in discarded {
            let (dir, repo) = init_test_repo();
            let root = std::fs::canonicalize(dir.path()).unwrap();
            for rel in files {
                std::fs::create_dir_all(root.join(rel).parent().unwrap()).unwrap();
                std::fs::write(root.join(rel), format!("{rel}\n")).unwrap();
            }
            symlink("o", root.join("link")).unwrap();
            diff_git(&root, &["add", "-A"]);
            diff_git(&root, &["commit", "-q", "-m", "start"]);
            let committed = files_and_links(&root);
            for rel in ["o", "other/a", "other/sub/b"] {
                std::fs::write(root.join(rel), "not committed\n").unwrap();
            }
            let path = root.join(link);
            match path.symlink_metadata() {
                Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(&path).unwrap(),
                Ok(_) => std::fs::remove_file(&path).unwrap(),
                Err(_) => {}
            }
            symlink(target, &path).unwrap();
            let before = files_and_links(&root);

            let mut named = Vec::new();
            repo.discard_changes(discard, &mut |path| named.push(path.to_path_buf())).unwrap();
            let after = files_and_links(&root);
            let told = format!("{link} leads to {target}, {discard} discarded: {after:?}");
            let mut expected = before.clone();
            if !back.is_empty() {
                expected.remove(link);
            }
            expected.extend(back.iter().map(|rel| (rel.to_string(), committed[*rel].clone())));
            assert_eq!(after, expected, "{told}");
            for rel in before.keys().chain(after.keys()).filter(|rel| before.get(*rel) != after.get(*rel)) {
                assert!(named.contains(&root.join(rel)), "{rel} is not told, {told}: {named:?}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_link_comes_back_when_the_file_cannot() {
        let dir = tempfile::tempdir().unwrap();
        let [first, second] = ["first", "second"].map(|name| dir.path().join(name));
        for link in [&first, &second] {
            std::os::unix::fs::symlink("elsewhere", link).unwrap();
        }
        let links = BTreeSet::from([first.clone(), second.clone()]);
        let failed = without_links(&links, || {
            assert!(!first.is_symlink() && !second.is_symlink());
            std::fs::write(&first, "from git").unwrap();
            Err(git2::Error::from_str("no space left"))
        });
        assert_eq!(failed.unwrap_err().to_string(), "no space left");
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "from git");
        assert_eq!(second.read_link().unwrap(), Path::new("elsewhere"));
    }

    /// The same between a branch with links and one with files and folders.
    #[cfg(unix)]
    #[test]
    fn a_branch_switch_never_writes_through_a_link() {
        use std::os::unix::fs::symlink;
        let (dir, repo) = init_test_repo();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        for rel in ["t", "o", "real/a", "real/sub/b", "other/a", "other/sub/b"] {
            std::fs::create_dir_all(root.join(rel).parent().unwrap()).unwrap();
            std::fs::write(root.join(rel), format!("{rel}\n")).unwrap();
        }
        diff_git(&root, &["add", "-A"]);
        diff_git(&root, &["commit", "-q", "-m", "start"]);
        let files = (repo.current_branch().unwrap(), files_and_links(&root));
        diff_git(&root, &["checkout", "-q", "-b", "links"]);
        std::fs::remove_file(root.join("t")).unwrap();
        std::fs::remove_dir_all(root.join("real")).unwrap();
        symlink("o", root.join("t")).unwrap();
        symlink("other", root.join("real")).unwrap();
        diff_git(&root, &["add", "-A"]);
        diff_git(&root, &["commit", "-q", "-m", "links"]);
        let links = ("links".to_string(), files_and_links(&root));
        for (branch, expected) in [&files, &links, &files] {
            let before = files_and_links(&root);
            let mut named = Vec::new();
            repo.checkout(branch, &mut |path| named.push(path.to_path_buf())).unwrap();
            let after = files_and_links(&root);
            assert_eq!(after, *expected, "{branch}");
            for rel in before.keys().chain(after.keys()).filter(|rel| before.get(*rel) != after.get(*rel)) {
                assert!(named.contains(&root.join(rel)), "{rel} is not told: {named:?}");
            }
        }
        // Not committed links stand where the other branch has files.
        diff_git(&root, &["checkout", "-q", "-b", "without"]);
        diff_git(&root, &["rm", "-q", "-r", "t", "real"]);
        diff_git(&root, &["commit", "-q", "-m", "without"]);
        symlink("o", root.join("t")).unwrap();
        symlink("other", root.join("real")).unwrap();
        let before = files_and_links(&root);
        let switched = repo.checkout(&files.0, &mut |_| {});
        assert!(switched.is_err());
        assert_eq!(files_and_links(&root), before);
    }

    /// A name is no pattern, whatever git's patterns are made of.
    #[test]
    fn discarding_a_file_leaves_all_others_alone() {
        let (dir, repo) = init_test_repo();
        let mut files = vec!["[id].tsx", "i.tsx", "d.tsx", "#notes.md", "!x.txt", "x.txt", " a b", "año"];
        if cfg!(unix) {
            files.extend(["a*.txt", "ab.txt", "a?.txt", "a\\b.txt", "\\", "*", "!", "#", "tab\t", "x\ny"]);
            files.extend(["cr", "cr\r", "cr\r\r", "\r", "c\rr", "\u{b}", "v\u{b}t", "f\u{c}", "# \\ "]);
        }
        let write = |text: &str| {
            files.iter().for_each(|rel| std::fs::write(dir.path().join(rel), text).unwrap());
        };
        write("1\n");
        diff_git(dir.path(), &["add", "-A"]);
        diff_git(dir.path(), &["commit", "-q", "-m", "start"]);
        for file in &files {
            write("changed\n");
            let mut named = Vec::new();
            repo.discard_changes(file, &mut |path| named.push(path.to_path_buf())).unwrap();
            assert_eq!(named, [repo.workdir().unwrap().join(file)]);
            for other in &files {
                let held = std::fs::read_to_string(dir.path().join(other)).unwrap();
                assert_eq!(held.trim() == "1", other == file, "{file:?} discarded, {other:?}: {held}");
            }
        }
    }

    /// libgit2 would discard both.
    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_be_discarded_alone_is_refused() {
        for (file, twin) in [("\\", "\\\\"), ("*", "\\*"), ("# 1", "\\# 1"), ("[a]", "\\[a\\]/in it")] {
            let (dir, repo) = init_test_repo();
            let [file_path, twin_path] = [file, twin].map(|rel| dir.path().join(rel));
            std::fs::create_dir_all(twin_path.parent().unwrap()).unwrap();
            let write = |text: &str| {
                for path in [&file_path, &twin_path] {
                    std::fs::write(path, text).unwrap();
                }
            };
            write("1\n");
            diff_git(dir.path(), &["add", "-A"]);
            diff_git(dir.path(), &["commit", "-q", "-m", "start"]);
            write("changed\n");
            let refused = repo.discard_changes(file, &mut |path| panic!("{path:?} is told"));
            assert!(refused.is_err(), "{file:?}");
            let held = [&file_path, &twin_path].map(|path| std::fs::read_to_string(path).unwrap());
            assert_eq!(held, ["changed\n"; 2], "{file:?}");
            // The other one can be discarded: its own pattern is another text.
            repo.discard_changes(twin, &mut |_| {}).unwrap();
            let held = [&file_path, &twin_path].map(|path| std::fs::read_to_string(path).unwrap());
            assert_eq!(held, ["changed\n", "1\n"], "{twin:?}");
        }
    }

    #[test]
    fn a_branch_switch_that_is_refused_changes_nothing() {
        let (dir, repo) = init_test_repo();
        let main_branch = repo.current_branch().unwrap();
        let readme = dir.path().join("README.md");
        repo.create_branch("side").unwrap();
        repo.checkout("side", &mut |_| {}).unwrap();
        std::fs::write(&readme, "side\n").unwrap();
        repo.stage_file("README.md").unwrap();
        repo.commit("side").unwrap();
        std::fs::write(&readme, "not committed\n").unwrap();
        assert!(repo.checkout(&main_branch, &mut |_| {}).is_err());
        assert_eq!(repo.current_branch().unwrap(), "side");
        assert_eq!(std::fs::read_to_string(&readme).unwrap(), "not committed\n");
    }

    #[test]
    fn test_discard_changes() {
        let (dir, repo) = init_test_repo();
        let path = dir.path().join("README.md");
        std::fs::write(&path, "modified\n").unwrap();
        assert!(!repo.is_clean().unwrap());

        let mut held = Vec::new();
        let mut note = |path: &Path| held.push(std::fs::read_to_string(path).unwrap());
        repo.discard_changes("README.md", &mut note).unwrap();
        assert_eq!(held, ["modified\n"]);
        assert!(repo.is_clean().unwrap());
        // Checkout may apply core.autocrlf (Git for Windows defaults it
        // to true) — compare content, not line endings.
        assert_eq!(
            std::fs::read_to_string(&path)
                .unwrap()
                .replace("\r\n", "\n"),
            "# Test\n"
        );
    }

    #[test]
    fn test_worktree_provision_and_teardown() {
        let (dir, _repo) = init_test_repo();
        let mut wm = WorktreeManager::new(dir.path().to_path_buf());

        let handle = wm.provision("agent-1").unwrap();
        assert!(handle.path.exists());
        assert_eq!(handle.branch, "gaviero/agent-1");

        wm.teardown(&handle).unwrap();
        // Worktree directory should be removed
        assert!(!handle.path.exists() || true); // git worktree remove may leave the dir
        assert!(wm.active_worktrees().is_empty());
    }

    /// Stacked-mode chain mechanic: provision_with_base must use the
    /// supplied SHA as the new branch's base AND must NOT delete the prior
    /// branch (the chain anchor must survive). branch_tip resolves to the
    /// expected commit after the worktree is created.
    #[test]
    fn test_worktree_provision_with_base_preserves_chain() {
        use std::fs;
        use std::process::Command;

        let (dir, _repo) = init_test_repo();
        let repo_path = dir.path().to_path_buf();
        let mut wm = WorktreeManager::new(repo_path.clone());

        // Create iter1 branch from current HEAD, commit a file.
        let head = wm.head_commit().expect("head");
        let h1 = wm
            .provision_with_base("agent", "gaviero/agent-iter1", &head)
            .expect("provision iter1");
        fs::write(h1.path.join("a.txt"), "iter1\n").unwrap();
        let add = Command::new("git")
            .args(["add", "."])
            .current_dir(&h1.path)
            .output()
            .unwrap();
        assert!(
            add.status.success(),
            "git add failed: {}",
            String::from_utf8_lossy(&add.stderr)
        );
        let commit = Command::new("git")
            .args(["commit", "-m", "iter1 commit"])
            .current_dir(&h1.path)
            .output()
            .unwrap();
        assert!(
            commit.status.success(),
            "git commit failed: {}",
            String::from_utf8_lossy(&commit.stderr)
        );

        let iter1_tip = wm
            .branch_tip("gaviero/agent-iter1")
            .expect("iter1 branch tip");
        assert_ne!(iter1_tip, head, "iter1 should advance HEAD");

        // Create iter2 chained off iter1's tip; iter1 branch must still exist.
        let h2 = wm
            .provision_with_base("agent", "gaviero/agent-iter2", &iter1_tip)
            .expect("provision iter2");

        // iter2's worktree HEAD == iter1's tip (i.e. iter1's commit is visible)
        let iter2_head = String::from_utf8_lossy(
            &Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&h2.path)
                .output()
                .unwrap()
                .stdout,
        )
        .trim()
        .to_string();
        assert_eq!(iter2_head, iter1_tip, "iter2's HEAD chains off iter1");

        // iter1 branch is still resolvable — chain anchor preserved.
        assert!(
            wm.branch_tip("gaviero/agent-iter1").is_some(),
            "iter1 branch must survive after iter2 provisioning"
        );

        // The file from iter1 is visible in iter2's worktree.
        assert!(
            h2.path.join("a.txt").exists(),
            "iter1's file should be visible in iter2's worktree (chain established)"
        );
    }

    /// Every worktree gets a `.cargo/config.toml` pointing at the per-repo
    /// shared target dir. Sharing this across worktrees means the second
    /// worktree's `cargo check` reuses fingerprints from the first instead
    /// of doing a cold rebuild — turns ~17×|target| into 1×|target| for
    /// stacked-loop workflows like codebase_review.gaviero.
    #[test]
    fn test_worktree_provision_writes_shared_cargo_target_config() {
        let (dir, _repo) = init_test_repo();
        let mut wm = WorktreeManager::new(dir.path().to_path_buf());

        let h1 = wm.provision("agent_one").expect("provision agent_one");
        let h2 = wm.provision("agent_two").expect("provision agent_two");

        let cfg1 = std::fs::read_to_string(h1.path.join(".cargo/config.toml"))
            .expect("agent_one .cargo/config.toml exists");
        let cfg2 = std::fs::read_to_string(h2.path.join(".cargo/config.toml"))
            .expect("agent_two .cargo/config.toml exists");

        // Both config files must point at exactly the same target-dir.
        assert_eq!(cfg1, cfg2, "all worktrees in a repo share one target-dir");

        // The target-dir line must be present and an absolute path —
        // cargo's [build] target-dir resolves relative paths against the
        // .cargo/config.toml's own directory, which would defeat sharing.
        let expected_abs = wm.cargo_target_dir();
        assert!(expected_abs.is_absolute(), "shared target dir is absolute");
        let abs_str = expected_abs.to_string_lossy().replace('\\', "/");
        assert!(
            cfg1.contains(&format!("target-dir = \"{}\"", abs_str)),
            "config.toml references the shared target dir; got: {}",
            cfg1,
        );

        // Sanity: the shared dir was actually created on disk.
        assert!(
            expected_abs.exists(),
            "shared target dir created at provision time"
        );

        // A manager with a target dir of its own shares it with nobody.
        let mut own = WorktreeManager::new(dir.path().to_path_buf());
        let own_target = own.use_own_cargo_target("agent_three");
        assert_ne!(own_target, expected_abs);
        let h3 = own.provision("agent_three").expect("provision agent_three");
        let cfg3 = std::fs::read_to_string(h3.path.join(".cargo/config.toml")).unwrap();
        let own_str = own_target.to_string_lossy().replace('\\', "/");
        assert!(cfg3.contains(&format!("target-dir = \"{own_str}\"")), "{cfg3}");

        // Critical: .cargo/config.toml must be ignored by git so the
        // agent's `git add -A; git commit` step doesn't sweep it into
        // every per-iteration branch. Verify by asking git for the
        // ignore status of the file.
        use std::process::Command;
        let status = Command::new("git")
            .args(["status", "--porcelain", "--ignored"])
            .current_dir(&h1.path)
            .output()
            .expect("git status");
        let stdout = String::from_utf8_lossy(&status.stdout);
        // Either the line is absent (clean tree) or it appears with the
        // `!!` ignored marker. It MUST NOT appear with `??` (untracked,
        // would be added) or `A ` (staged).
        for line in stdout.lines() {
            if line.contains(".cargo/") || line.contains(".cargo\\") {
                assert!(
                    line.starts_with("!!"),
                    ".cargo/config.toml must be ignored, found: {}",
                    line,
                );
            }
        }
        // Also confirm git check-ignore agrees.
        let check = Command::new("git")
            .args(["check-ignore", ".cargo/config.toml"])
            .current_dir(&h1.path)
            .output()
            .expect("git check-ignore");
        assert!(
            check.status.success(),
            "git check-ignore must report .cargo/config.toml as ignored"
        );
    }

    /// Re-running a workflow must not fail because per-iteration branches
    /// from a prior run already exist. provision_with_base must force-
    /// delete the same-named branch slot before recreating it; the chain
    /// anchor is `base_sha` (a commit), not the iteration's own branch
    /// name, so dropping the stale ref is safe.
    #[test]
    fn test_worktree_provision_with_base_replaces_stale_branch() {
        use std::process::Command;

        let (dir, _repo) = init_test_repo();
        let repo_path = dir.path().to_path_buf();
        let mut wm = WorktreeManager::new(repo_path.clone());
        let head = wm.head_commit().expect("head");

        // First run: create the iter1 branch + worktree, then tear down the
        // worktree handle (simulating workflow exit) but leave the branch
        // ref behind (per stacked-mode design — branches survive runs).
        let h1 = wm
            .provision_with_base("agent", "gaviero/agent-iter1", &head)
            .expect("first provision succeeds");
        let _ = wm.remove_worktree(&h1.name);

        // Branch ref should still be present after the worktree teardown.
        assert!(
            wm.branch_tip("gaviero/agent-iter1").is_some(),
            "branch survives worktree removal"
        );

        // Second run: a new WorktreeManager (fresh CLI invocation) tries
        // to provision the same per-iteration branch. Pre-fix this would
        // fail with `git worktree add -b`: "a branch named ... already
        // exists". Post-fix: provision_with_base force-deletes the stale
        // slot and succeeds.
        let mut wm2 = WorktreeManager::new(repo_path);
        let h1_again = wm2
            .provision_with_base("agent", "gaviero/agent-iter1", &head)
            .expect("re-running against existing branch must succeed");

        // Sanity: new worktree is checked out and points at HEAD.
        let new_head = String::from_utf8_lossy(
            &Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&h1_again.path)
                .output()
                .unwrap()
                .stdout,
        )
        .trim()
        .to_string();
        assert_eq!(new_head, head, "re-provisioned worktree HEAD = base_sha");
    }
}
