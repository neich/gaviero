//! Commits what an agent left in its worktree.
//!
//! A worktree is deleted when the run ends, so a commit that fails must never
//! pass for a finished unit: the unit becomes `Failed` and its work is saved
//! on a `gaviero-kept/…` branch or, when git cannot do that either, the folder
//! itself is moved out of the way of the teardown.
//!
//! Ignored files are committed only when the script's `owned` list names their
//! path. The rest stay behind and are reported in one line.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::models::{AgentManifest, AgentStatus, WorkUnit};
use crate::git::GitCoordinator;

/// How much of git's error output goes into a message.
const STDERR_TAIL_BYTES: usize = 600;
/// How many names the "left behind" line lists.
const LEFT_BEHIND_GROUPS: usize = 8;
/// Last number tried when a kept branch or folder name is taken.
const MAX_NAME_SUFFIX: u32 = 9;
/// Top-level entries gaviero writes into worktrees itself.
const GAVIERO_ENTRIES: [&str; 7] = [
    ".cargo",
    ".gaviero",
    ".mcp.json",
    ".cursor",
    ".codex",
    ".claude",
    ".agents",
];

/// The commit went through, or there was nothing to commit.
#[derive(Debug)]
pub(crate) struct Committed {
    pub files: Vec<PathBuf>,
    /// One line naming the ignored files that were not committed.
    pub left_behind: Option<String>,
}

/// Where the work of a failed commit is now.
#[derive(Debug)]
pub(crate) enum Kept {
    Branch(String),
    Folder(PathBuf),
    /// Neither worked; holds both errors.
    NotSaved(String),
}

#[derive(Debug)]
pub(crate) struct CommitFailed {
    pub reason: String,
    pub kept: Kept,
    pub left_behind: Option<String>,
}

impl std::fmt::Display for CommitFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "commit failed: {}. ", self.reason)?;
        match &self.kept {
            Kept::Branch(branch) => write!(
                f,
                "The agent's work is saved on branch {branch}; bring it in with: git merge {branch}"
            ),
            Kept::Folder(folder) => {
                write!(f, "The agent's work is kept in {}", folder.display())
            }
            Kept::NotSaved(why) => write!(f, "Saving the work failed too: {why}"),
        }
    }
}

/// Commit the unit's worktree and write the outcome into `manifest`.
/// Returns the `left_behind` line.
pub(crate) async fn commit_unit(
    git: &GitCoordinator,
    worktree: &Path,
    branch: String,
    unit: &WorkUnit,
    manifest: &mut AgentManifest,
) -> Option<String> {
    let summary = manifest.summary.as_deref().unwrap_or_default();
    let outcome = git
        .lock_git(|| commit_agent_changes(worktree, &unit.id, summary, &unit.scope.owned_paths))
        .await;
    match outcome {
        Ok(committed) => {
            manifest.modified_files = committed.files;
            manifest.branch = Some(branch);
            committed.left_behind
        }
        Err(failed) => {
            let text = failed.to_string();
            tracing::error!("Agent {}: {}", unit.id, text);
            manifest.status = AgentStatus::Failed(text.clone());
            manifest.summary = Some(text);
            manifest.modified_files = vec![];
            manifest.branch = None;
            failed.left_behind
        }
    }
}

/// Commit everything in `worktree`: tracked and untracked files, plus the
/// ignored ones `owned` names. No files in the result means there was nothing
/// to commit, which is also the case when the agent committed by itself.
pub(crate) fn commit_agent_changes(
    worktree: &Path,
    agent_id: &str,
    summary: &str,
    owned: &[String],
) -> Result<Committed, CommitFailed> {
    let message = commit_message(agent_id, summary);
    let ignored = match ignored_files(worktree) {
        Ok(ignored) => ignored,
        Err(reason) => {
            return Err(CommitFailed {
                reason,
                kept: keep_work(worktree, agent_id, &message, None),
                left_behind: None,
            });
        }
    };
    let (owned_ignored, rest): (Vec<_>, Vec<_>) = ignored
        .into_iter()
        .partition(|file| is_owned(owned, &String::from_utf8_lossy(file)));
    let left_behind = left_behind_line(&rest);

    match stage_and_commit(worktree, &message, &owned_ignored) {
        Ok(false) => Ok(Committed {
            files: vec![],
            left_behind,
        }),
        Ok(true) => {
            // The commit exists, so a missing file list is not a failure.
            let files = crate::git::files_changed_in_commit(worktree).unwrap_or_else(|e| {
                tracing::warn!("Agent {agent_id}: cannot list the committed files: {e:#}");
                vec![]
            });
            Ok(Committed { files, left_behind })
        }
        Err(reason) => Err(CommitFailed {
            reason,
            kept: keep_work(worktree, agent_id, &message, Some(&owned_ignored)),
            left_behind,
        }),
    }
}

fn commit_message(agent_id: &str, summary: &str) -> String {
    let summary = if summary.trim().is_empty() {
        "task complete"
    } else {
        summary
    };
    format!("gaviero: agent {agent_id} — {summary}").replace('\0', "")
}

/// Returns whether a commit was made.
fn stage_and_commit(
    worktree: &Path,
    message: &str,
    owned_ignored: &[Vec<u8>],
) -> Result<bool, String> {
    stage(worktree, owned_ignored, &[])?;
    // Exit code 1 is an answer: something is staged.
    let staged = git(
        worktree,
        &["diff", "--cached", "--quiet"],
        Call {
            answers: &[1],
            ..Default::default()
        },
    )?;
    if staged.code == 0 {
        return Ok(false);
    }
    git(
        worktree,
        &["commit", "-q", "-F", "-"],
        Call {
            stdin: Some(message.as_bytes()),
            ..Default::default()
        },
    )?;
    Ok(true)
}

/// `git add -A`, then the ignored files in `owned_ignored` by name.
fn stage(
    worktree: &Path,
    owned_ignored: &[Vec<u8>],
    env: &[(&str, &OsStr)],
) -> Result<(), String> {
    git(
        worktree,
        &["add", "-A"],
        Call {
            env,
            ..Default::default()
        },
    )?;
    if owned_ignored.is_empty() {
        return Ok(());
    }
    // Names go through stdin: no limit on their number, and no meaning for a
    // leading `-`, a `*` or a quote in them.
    git(
        worktree,
        &[
            "--literal-pathspecs",
            "add",
            "-f",
            "--pathspec-from-file=-",
            "--pathspec-file-nul",
        ],
        Call {
            stdin: Some(&owned_ignored.join(&0u8)),
            env,
            ..Default::default()
        },
    )?;
    Ok(())
}

/// Every ignored file of the worktree, as git names it.
fn ignored_files(worktree: &Path) -> Result<Vec<Vec<u8>>, String> {
    let status = git(
        worktree,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignored=traditional",
        ],
        Call::default(),
    )?;
    let mut ignored = Vec::new();
    let mut fields = status.stdout.split(|b| *b == 0);
    while let Some(field) = fields.next() {
        if let Some(path) = field.strip_prefix(b"!! ") {
            ignored.push(path.to_vec());
        } else if field.iter().take(2).any(|b| matches!(b, b'R' | b'C')) {
            // A rename or copy: the next field is the old name.
            fields.next();
        }
    }
    Ok(ignored)
}

/// Whether the script's `owned` list names this ignored file. A protected file
/// counts only when an entry is exactly its path.
fn is_owned(owned: &[String], file: &str) -> bool {
    let file = file.trim_end_matches('/');
    let path = Path::new(file);
    let protected = crate::scope_enforcer::sensitive_match(path)
        .or_else(|| crate::scope_enforcer::read_floor_match(path))
        .is_some();
    owned.iter().any(|entry| {
        if protected {
            owned_path(entry) == file
        } else {
            owned_covers(entry, file)
        }
    })
}

fn owned_path(entry: &str) -> String {
    crate::types::normalize_path(entry)
        .trim_end_matches('/')
        .to_string()
}

/// Whether one `owned` entry names this path: the file itself, a folder above
/// it, or a pattern below a named folder. An entry that covers the whole tree
/// names nothing.
fn owned_covers(entry: &str, file: &str) -> bool {
    let is_pattern = |s: &str| s.contains(['*', '?']);
    let path = owned_path(entry);
    let first = path.split('/').next().unwrap_or_default();
    if path.is_empty() || path == "." || is_pattern(first) {
        return false;
    }
    if is_pattern(&path) {
        // The entry as written: its trailing `/` means "everything below".
        return crate::path_pattern::matches(entry, file);
    }
    file.strip_prefix(path.as_str())
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// `left 121 ignored files out of the commit: node_modules/ (120), debug.log. …`
fn left_behind_line(files: &[Vec<u8>]) -> Option<String> {
    // Top-level entry -> number of files, 0 for a file that sits at the top.
    let mut groups: BTreeMap<String, usize> = BTreeMap::new();
    let mut total = 0usize;
    for file in files {
        let file = String::from_utf8_lossy(file);
        let (first, in_folder) = match file.split_once('/') {
            Some((first, _)) => (first, true),
            None => (file.as_ref(), false),
        };
        if GAVIERO_ENTRIES.contains(&first) {
            continue;
        }
        total += 1;
        let count = groups.entry(first.to_string()).or_default();
        if in_folder {
            *count += 1;
        }
    }
    if total == 0 {
        return None;
    }
    let mut groups: Vec<(String, usize)> = groups.into_iter().collect();
    groups.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let hidden = groups.len().saturating_sub(LEFT_BEHIND_GROUPS);
    let mut names = groups
        .iter()
        .take(LEFT_BEHIND_GROUPS)
        .map(|(name, count)| match count {
            0 => name.clone(),
            n => format!("{name}/ ({n})"),
        })
        .collect::<Vec<_>>()
        .join(", ");
    if hidden > 0 {
        names.push_str(&format!(" and {hidden} more"));
    }
    let noun = if total == 1 { "file" } else { "files" };
    Some(format!(
        "left {total} ignored {noun} out of the commit: {names}. \
         Name their path in the script's owned list to keep them"
    ))
}

/// Save the work of a commit that failed: on a branch when git still can,
/// otherwise by moving the folder out of reach of the teardown.
/// `owned_ignored` is `None` when the ignored files could not be listed; then
/// a branch might miss some of them, so the folder is kept.
fn keep_work(
    worktree: &Path,
    agent_id: &str,
    message: &str,
    owned_ignored: Option<&[Vec<u8>]>,
) -> Kept {
    let stamp = chrono::Utc::now().format("%Y%m%d-%H%M%S").to_string();
    let branch_error = match owned_ignored {
        Some(files) => match keep_on_branch(worktree, agent_id, message, files, &stamp) {
            Ok(branch) => return Kept::Branch(branch),
            Err(e) => Some(e),
        },
        None => None,
    };
    match keep_folder(worktree, &stamp) {
        Ok(folder) => Kept::Folder(folder),
        Err(folder_error) => Kept::NotSaved(match branch_error {
            Some(branch_error) => format!("{branch_error}; {folder_error}"),
            None => folder_error,
        }),
    }
}

/// Build the commit by hand, from an index of its own. This runs no commit
/// hooks, signs nothing, needs no configured identity, and leaves the
/// worktree's own index and a stale lock on it alone.
fn keep_on_branch(
    worktree: &Path,
    agent_id: &str,
    message: &str,
    owned_ignored: &[Vec<u8>],
    stamp: &str,
) -> Result<String, String> {
    let scratch =
        tempfile::tempdir().map_err(|e| format!("cannot create a temporary folder: {e}"))?;
    let index = scratch.path().join("index");
    let env = [("GIT_INDEX_FILE", index.as_os_str())];
    let with_index = || Call {
        env: &env,
        ..Default::default()
    };

    git(worktree, &["read-tree", "HEAD"], with_index())?;
    stage(worktree, owned_ignored, &env)?;
    let tree = git(worktree, &["write-tree"], with_index())?.line();

    let name = OsStr::new("gaviero");
    let email = OsStr::new("gaviero@localhost");
    let commit = git(
        worktree,
        &["commit-tree", &tree, "-p", "HEAD", "-F", "-"],
        Call {
            stdin: Some(message.as_bytes()),
            env: &[
                ("GIT_AUTHOR_NAME", name),
                ("GIT_AUTHOR_EMAIL", email),
                ("GIT_COMMITTER_NAME", name),
                ("GIT_COMMITTER_EMAIL", email),
            ],
            ..Default::default()
        },
    )?
    .line();

    let branch = free_name(&format!("gaviero-kept/{agent_id}-{stamp}"), |name| {
        // Exit code 1 is an answer: there is no such branch.
        let found = git(
            worktree,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{name}"),
            ],
            Call {
                answers: &[1],
                ..Default::default()
            },
        )?;
        Ok(found.code == 0)
    })?;
    // The empty old value makes git refuse when the branch exists after all.
    git(
        worktree,
        &["update-ref", &format!("refs/heads/{branch}"), &commit, ""],
        Call::default(),
    )?;
    Ok(branch)
}

/// Move the worktree to `<worktree base>/kept/`, which no teardown touches.
fn keep_folder(worktree: &Path, stamp: &str) -> Result<PathBuf, String> {
    let (Some(base), Some(name)) = (worktree.parent(), worktree.file_name()) else {
        return Err(format!("{} has no parent folder", worktree.display()));
    };
    let kept = base.join("kept");
    std::fs::create_dir_all(&kept).map_err(|e| format!("cannot create {}: {e}", kept.display()))?;
    let target = free_name(&format!("{}-{stamp}", name.to_string_lossy()), |name| {
        let path = kept.join(name);
        match std::fs::symlink_metadata(&path) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => Err(format!("cannot look at {}: {e}", path.display())),
        }
    })?;
    let target = kept.join(target);
    std::fs::rename(worktree, &target).map_err(|e| {
        format!(
            "cannot move {} to {}: {e}",
            worktree.display(),
            target.display()
        )
    })?;
    Ok(target)
}

/// `name`, or `name-2` … `name-9` when it is taken.
fn free_name(
    name: &str,
    taken: impl Fn(&str) -> Result<bool, String>,
) -> Result<String, String> {
    let numbered = (2..=MAX_NAME_SUFFIX).map(|n| format!("{name}-{n}"));
    for candidate in std::iter::once(name.to_string()).chain(numbered) {
        if !taken(&candidate)? {
            return Ok(candidate);
        }
    }
    Err(format!("every name from {name} to {name}-{MAX_NAME_SUFFIX} is taken"))
}

/// What one git command gets besides its arguments.
#[derive(Default)]
struct Call<'a> {
    /// Sent to stdin, which is closed when this is `None`.
    stdin: Option<&'a [u8]>,
    env: &'a [(&'a str, &'a OsStr)],
    /// Exit codes other than 0 that are an answer, not a failure.
    answers: &'a [i32],
}

struct Answer {
    code: i32,
    stdout: Vec<u8>,
}

impl Answer {
    fn line(&self) -> String {
        String::from_utf8_lossy(&self.stdout).trim().to_string()
    }
}

/// Run one git command in `worktree`. The only place in this module that
/// starts git, so no exit status and no error text gets lost.
fn git(worktree: &Path, args: &[&str], call: Call<'_>) -> Result<Answer, String> {
    let subcommand = args
        .iter()
        .find(|arg| !arg.starts_with('-'))
        .copied()
        .unwrap_or_default();
    let failed = |status: &str, detail: &str| match detail {
        "" => format!("git {subcommand} failed ({status})"),
        _ => format!("git {subcommand} failed ({status}): {detail}"),
    };
    let mut child = Command::new("git")
        .args(args)
        .current_dir(worktree)
        .envs(call.env.iter().copied())
        .stdin(match call.stdin {
            Some(_) => Stdio::piped(),
            None => Stdio::null(),
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| failed("cannot start", &e.to_string()))?;

    // Written from its own thread: a hook can fill stdout or stderr before
    // git reads its input.
    let stdin = child.stdin.take();
    let (written, output) = std::thread::scope(|scope| {
        let writer = stdin
            .zip(call.stdin)
            .map(|(mut pipe, bytes)| scope.spawn(move || pipe.write_all(bytes)));
        let output = child.wait_with_output();
        let written = writer.map_or(Ok(()), |writer| {
            writer
                .join()
                .unwrap_or_else(|_| Err(std::io::Error::other("the writer thread panicked")))
        });
        (written, output)
    });
    let output = output.map_err(|e| failed("cannot read its output", &e.to_string()))?;

    let code = output.status.code();
    let answered = code.is_some_and(|code| code == 0 || call.answers.contains(&code));
    if !answered {
        // Some messages ("nothing to commit") go to stdout.
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let detail = match stderr.trim() {
            "" => stdout.trim(),
            text => text,
        };
        return Err(failed(&output.status.to_string(), tail(detail)));
    }
    // git took less than it was given and still reported success.
    written.map_err(|e| failed("cannot write its input", &e.to_string()))?;
    Ok(Answer {
        code: code.unwrap_or_default(),
        stdout: output.stdout,
    })
}

/// The last [`STDERR_TAIL_BYTES`] of `text`, cut at a character boundary.
fn tail(text: &str) -> &str {
    let start = text.len().saturating_sub(STDERR_TAIL_BYTES);
    &text[text.ceil_char_boundary(start)..]
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn git_out(repo: &Path, args: &[&str]) -> std::process::Output {
        Command::new("git")
            .args(args)
            .current_dir(repo)
            .output()
            .unwrap_or_else(|e| panic!("spawn git {args:?}: {e}"))
    }

    fn git_ok(repo: &Path, args: &[&str]) -> String {
        let out = git_out(repo, args);
        assert!(
            out.status.success(),
            "git {args:?} failed: {}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        String::from_utf8_lossy(&out.stdout).to_string()
    }

    fn write(repo: &Path, name: &str, content: &str) {
        let path = repo.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    /// A repository with one commit that holds `.gitignore` and `seed.txt`.
    fn repo(gitignore: &str) -> TempDir {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path();
        git_ok(repo, &["init", "-q", "--initial-branch=initial"]);
        git_ok(repo, &["config", "user.email", "test@example.com"]);
        git_ok(repo, &["config", "user.name", "Test User"]);
        git_ok(repo, &["config", "commit.gpgsign", "false"]);
        write(repo, ".gitignore", gitignore);
        write(repo, "seed.txt", "seed\n");
        git_ok(repo, &["add", "-A"]);
        git_ok(repo, &["commit", "-q", "-m", "seed"]);
        tmp
    }

    fn owned(entries: &[&str]) -> Vec<String> {
        entries.iter().map(|e| e.to_string()).collect()
    }

    fn names(files: &[PathBuf]) -> Vec<String> {
        let mut names: Vec<String> = files
            .iter()
            .map(|f| f.to_string_lossy().replace('\\', "/"))
            .collect();
        names.sort();
        names
    }

    fn head(repo: &Path) -> String {
        git_ok(repo, &["rev-parse", "HEAD"])
    }

    /// The branch a failed commit was saved on.
    fn kept_branch(failed: &CommitFailed) -> String {
        match &failed.kept {
            Kept::Branch(branch) => branch.clone(),
            other => panic!("expected a branch, got {other:?} ({})", failed.reason),
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_failing_pre_commit_hook_keeps_the_work_on_a_branch() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = repo("plans/\n");
        let repo = tmp.path();
        let hook = repo.join(".git/hooks/pre-commit");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(&hook, "#!/bin/sh\necho hook says no\nexit 1\n").unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        write(repo, "new.txt", "new work\n");
        write(repo, "plans/a.md", "ignored but owned\n");
        let before = head(repo);

        let failed = commit_agent_changes(repo, "fixer", "did it", &owned(&["plans/"])).unwrap_err();

        let branch = kept_branch(&failed);
        assert!(branch.starts_with("gaviero-kept/fixer-"), "{branch}");
        let text = failed.to_string();
        assert!(text.contains("git commit failed"), "{text}");
        assert!(text.contains("hook says no"), "{text}");
        assert!(text.contains(&format!("git merge {branch}")), "{text}");
        assert_eq!(
            git_ok(repo, &["show", &format!("{branch}:new.txt")]),
            "new work\n"
        );
        assert_eq!(
            git_ok(repo, &["show", &format!("{branch}:plans/a.md")]),
            "ignored but owned\n"
        );
        assert_eq!(head(repo), before, "the worktree's own branch moved");
        assert_eq!(
            git_ok(repo, &["rev-parse", &format!("{branch}^")]),
            before,
            "the kept commit builds on the agent's branch"
        );
    }

    #[test]
    fn a_failing_signature_keeps_the_work() {
        let tmp = repo("");
        let repo = tmp.path();
        git_ok(repo, &["config", "commit.gpgsign", "true"]);
        git_ok(repo, &["config", "gpg.program", "false"]);
        write(repo, "new.txt", "new work\n");

        let failed = commit_agent_changes(repo, "a", "", &[]).unwrap_err();

        let branch = kept_branch(&failed);
        assert_eq!(
            git_ok(repo, &["show", &format!("{branch}:new.txt")]),
            "new work\n"
        );
        assert!(
            git_ok(repo, &["log", "-1", "--format=%an <%ae> %s", &branch])
                .starts_with("gaviero <gaviero@localhost> gaviero: agent a — task complete")
        );
    }

    #[test]
    fn a_stale_index_lock_keeps_the_work() {
        let tmp = repo("");
        let repo = tmp.path();
        let lock = git_ok(repo, &["rev-parse", "--git-path", "index.lock"]);
        let lock = repo.join(lock.trim());
        std::fs::write(&lock, "").unwrap();
        write(repo, "new.txt", "new work\n");

        let failed = commit_agent_changes(repo, "a", "s", &[]).unwrap_err();

        assert!(failed.reason.contains("index.lock"), "{}", failed.reason);
        let branch = kept_branch(&failed);
        assert_eq!(
            git_ok(repo, &["show", &format!("{branch}:new.txt")]),
            "new work\n"
        );
        assert!(lock.exists(), "another process may own the lock");
    }

    #[test]
    fn a_broken_repository_keeps_the_folder() {
        let tmp = repo("");
        let base = tempfile::tempdir().unwrap();
        let worktree = base.path().join("gaviero-a");
        git_ok(
            tmp.path(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "gaviero/a",
                worktree.to_str().unwrap(),
            ],
        );
        write(&worktree, "new.txt", "new work\n");
        std::fs::write(worktree.join(".git"), "garbage").unwrap();

        let failed = commit_agent_changes(&worktree, "a", "s", &[]).unwrap_err();

        assert!(
            failed.reason.starts_with("git status failed"),
            "{}",
            failed.reason
        );
        let Kept::Folder(folder) = &failed.kept else {
            panic!("expected a folder, got {:?}", failed.kept);
        };
        assert_eq!(folder.parent().unwrap(), base.path().join("kept"));
        assert_eq!(
            std::fs::read_to_string(folder.join("new.txt")).unwrap(),
            "new work\n"
        );
        assert!(!worktree.exists());
        assert!(
            failed.to_string().contains(&folder.display().to_string()),
            "{failed}"
        );
    }

    #[test]
    fn a_folder_that_cannot_be_moved_is_reported() {
        let base = tempfile::tempdir().unwrap();
        // `kept` is a file, so nothing can be moved into it.
        std::fs::write(base.path().join("kept"), "").unwrap();
        let worktree = base.path().join("gaviero-a");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(worktree.join(".git"), "garbage").unwrap();

        let failed = commit_agent_changes(&worktree, "a", "s", &[]).unwrap_err();

        assert!(matches!(failed.kept, Kept::NotSaved(_)), "{failed:?}");
        let text = failed.to_string();
        assert!(text.contains("Saving the work failed too"), "{text}");
        assert!(worktree.exists());
    }

    #[test]
    fn untracked_files_are_seen_whatever_the_git_config_says() {
        let tmp = repo("*.log\n");
        let repo = tmp.path();
        git_ok(repo, &["config", "status.showUntrackedFiles", "no"]);
        write(repo, "src/new.txt", "x");
        write(repo, "debug.log", "x");

        let done = commit_agent_changes(repo, "a", "s", &[]).unwrap();

        assert_eq!(names(&done.files), ["src/new.txt"]);
        assert!(done.left_behind.unwrap().contains("debug.log"));
    }

    #[cfg(unix)]
    #[test]
    fn odd_names_are_committed() {
        let tmp = repo("out/\n");
        let repo = tmp.path();
        for name in [
            "out/niño y.md",
            "out/a*.md",
            "out/abc.md",
            "out/-dash.md",
            "out/\"q\".md",
        ] {
            write(repo, name, name);
        }

        // `out/a?.md` covers the file called `a*.md`. Handed to git as a
        // pattern instead of a name, that file would pull in `abc.md`.
        let done = commit_agent_changes(
            repo,
            "a",
            "s",
            &owned(&["out/niño y.md", "out/a?.md", "out/-dash.md", "out/\"q\".md"]),
        )
        .unwrap();

        let mut expected = vec!["out/niño y.md", "out/a*.md", "out/-dash.md", "out/\"q\".md"];
        expected.sort_unstable();
        assert_eq!(names(&done.files), expected);
        assert!(done.left_behind.unwrap().contains("out/ (1)"));
    }

    #[test]
    fn the_root_scope_leaves_ignored_files_behind() {
        for scope in [&["."][..], &[], &["**"], &["./"], &["*.log"]] {
            let tmp = repo("node_modules/\n*.log\n.env\n.cargo/\n");
            let repo = tmp.path();
            write(repo, "src/new.rs", "x");
            write(repo, "node_modules/x.js", "x");
            write(repo, "debug.log", "x");
            write(repo, ".env", "SECRET=1");
            write(repo, ".cargo/config.toml", "x");

            let done = commit_agent_changes(repo, "a", "s", &owned(scope)).unwrap();

            assert_eq!(names(&done.files), ["src/new.rs"], "{scope:?}");
            let line = done.left_behind.unwrap();
            assert!(line.starts_with("left 3 ignored files"), "{line}");
            assert!(line.contains("node_modules/ (1)"), "{line}");
            assert!(line.contains("debug.log"), "{line}");
            assert!(!line.contains(".cargo"), "{line}");
        }
    }

    #[test]
    fn a_named_folder_below_an_ignored_one_is_committed() {
        let tmp = repo("plans/\n");
        let repo = tmp.path();
        write(repo, "plans/sub/a.md", "x");
        write(repo, "plans/subway.md", "x");
        write(repo, "plans/other.md", "x");

        let done = commit_agent_changes(repo, "a", "s", &owned(&["plans/sub/"])).unwrap();

        assert_eq!(names(&done.files), ["plans/sub/a.md"]);
        assert!(done.left_behind.unwrap().contains("plans/ (2)"));
    }

    #[test]
    fn a_protected_file_needs_its_exact_name() {
        for (scope, expected) in [
            (&["config/"][..], &["config/app.toml"][..]),
            (&["config/**"], &["config/app.toml"]),
            (&["config/.env"], &["config/.env"]),
            (&["./config/.env"], &["config/.env"]),
        ] {
            let tmp = repo("config/\n");
            let repo = tmp.path();
            write(repo, "config/.env", "SECRET=1");
            write(repo, "config/app.toml", "x");

            let done = commit_agent_changes(repo, "a", "s", &owned(scope)).unwrap();

            assert_eq!(names(&done.files), expected, "{scope:?}");
        }
    }

    #[test]
    fn nothing_to_commit_is_not_an_error() {
        let tmp = repo("");
        let before = head(tmp.path());

        let done = commit_agent_changes(tmp.path(), "a", "s", &owned(&["src/"])).unwrap();

        assert!(done.files.is_empty());
        assert_eq!(done.left_behind, None);
        assert_eq!(head(tmp.path()), before);
    }

    #[test]
    fn an_agent_that_committed_itself_is_not_an_error() {
        let tmp = repo("");
        let repo = tmp.path();
        write(repo, "new.txt", "x");
        git_ok(repo, &["add", "-A"]);
        git_ok(repo, &["commit", "-q", "-m", "by the agent"]);
        let before = head(repo);

        let done = commit_agent_changes(repo, "a", "s", &[]).unwrap();

        assert!(done.files.is_empty());
        assert_eq!(head(repo), before);
    }

    #[test]
    fn a_staged_rename_is_read_correctly() {
        let tmp = repo("*.log\n");
        let repo = tmp.path();
        // The old name must not be read as an entry of its own: `!! x` would
        // then pass for an ignored file.
        write(repo, "!! x", "some content that git can recognise\n");
        git_ok(repo, &["add", "-A"]);
        git_ok(repo, &["commit", "-q", "-m", "more"]);
        git_ok(repo, &["mv", "!! x", "moved.txt"]);
        write(repo, "debug.log", "x");

        assert_eq!(ignored_files(repo).unwrap(), [b"debug.log".to_vec()]);
        let done = commit_agent_changes(repo, "a", "s", &[]).unwrap();

        assert_eq!(names(&done.files), ["!! x", "moved.txt"]);
        assert!(git_ok(repo, &["status", "--porcelain"]).is_empty());
    }

    #[test]
    fn a_message_that_looks_like_comments_or_options_survives() {
        let tmp = repo("");
        let repo = tmp.path();
        write(repo, "new.txt", "x");

        commit_agent_changes(repo, "a", "--amend\0\n\n# heading\nañ", &[]).unwrap();

        assert_eq!(
            git_ok(repo, &["log", "-1", "--format=%B"]).trim(),
            "gaviero: agent a — --amend\n\n# heading\nañ"
        );
    }

    #[test]
    fn the_left_behind_line_lists_at_most_eight_names() {
        let files: Vec<Vec<u8>> = (0..10)
            .map(|n| format!("f{n}.log").into_bytes())
            .chain([b"big/a".to_vec(), b"big/b".to_vec()])
            .collect();
        let line = left_behind_line(&files).unwrap();
        assert!(
            line.starts_with("left 12 ignored files out of the commit: big/ (2), f0.log, "),
            "{line}"
        );
        assert!(line.contains("f6.log and 3 more."), "{line}");
        assert_eq!(left_behind_line(&[b".cargo/config.toml".to_vec()]), None);
    }

    #[test]
    fn the_error_tail_is_cut_at_a_character() {
        let text = format!("x{}", "é".repeat(400));
        let cut = tail(&text);
        assert!(cut.len() <= STDERR_TAIL_BYTES);
        assert!(text.ends_with(cut));
        assert_eq!(tail("short"), "short");
    }

    #[test]
    fn a_taken_name_gets_a_number() {
        let taken = |name: &str| Ok(!name.ends_with("-3"));
        assert_eq!(free_name("n", taken).unwrap(), "n-3");
        assert!(free_name("n", |_| Ok(true)).is_err());
    }
}
