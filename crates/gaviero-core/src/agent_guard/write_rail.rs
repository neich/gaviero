//! Where an agent may write: the workspace and the scratch folders.
//!
//! `agent.permissions.scratchFolders` is the only place outside the workspace
//! for an agent's files, whatever the provider. This module is the one check
//! behind that rule; each provider calls it where it can stop a write:
//!
//! * Claude: the `claude:pre-tool-use` hook (edits and shell commands).
//! * Cursor: the `preToolUse` and `beforeShellExecution` hooks.
//! * agy: the `agy:pre-tool-use` hook.
//! * Codex app-server and `dsh:`: the approval request of a shell command.
//! * `deepseek:` / `llamacpp:`: the in-process Bash tool.
//!
//! Where someone can answer ([`WriteRail::ask`], TUI chat) the user decides;
//! elsewhere the write is refused and the agent is told where to put it.
//!
//! The check is off when no scratch folder is set: there is then no place to
//! send the agent to. For a shell command it goes by the command's text
//! ([`shell_writes`]), so a program that picks a path by itself is not seen;
//! such programs mostly follow `TMPDIR`, which points into the first scratch
//! folder ([`WriteRail::temp_env`]).
//!
//! [`shell_writes`]: crate::agent_session::tool_agent::shell_writes

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::agent_session::tool_agent::shell_writes::command_writes;
use crate::observer::AcpObserver;
use crate::scope_enforcer::{SensitivePolicy, resolve_read_folder};

use super::{path_key, scratch_folders, within};

/// The tool name the user is asked under when an agent wants to write
/// outside the workspace and the scratch folders. A name of its own, so that
/// "allow everything for this prompt", given for a shell command, does not
/// cover it.
pub const OUTSIDE_WRITE_TOOL_NAME: &str = "Write outside the workspace";

/// The folder for temporary files inside the first scratch folder.
const TEMP_SUBFOLDER: &str = "tmp";

/// Named in every reason, so the user knows what to change.
const SETTING: &str = crate::workspace::settings::AGENT_PERMISSIONS_SCRATCH_FOLDERS;

/// The folders one agent may write in. Part of the
/// [`HookPolicy`](super::hook_policy::HookPolicy) its hooks get.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteRail {
    /// The workspace folders.
    workspace: Vec<PathBuf>,
    /// The scratch folders, never empty.
    scratch: Vec<PathBuf>,
    /// Claude's `projects` folder: the `<project>/memory` folders in it are
    /// the notes Claude keeps for the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    claude_projects: Option<PathBuf>,
    /// Someone can answer a question about a write elsewhere. If not, it is
    /// refused.
    pub ask: bool,
}

impl WriteRail {
    /// The rail for an agent over `workspace_root` plus `additional_roots`.
    /// `None` when no scratch folder is set. `additional_roots` must hold
    /// workspace folders only: every one of them is writable.
    pub fn resolve(
        workspace_root: &Path,
        additional_roots: &[impl AsRef<Path>],
        ask: bool,
    ) -> Option<Self> {
        let policy = SensitivePolicy::resolve(workspace_root);
        Self::from_policy(&policy, workspace_root, additional_roots, ask)
    }

    /// [`Self::resolve`] for settings that are already read.
    pub fn from_policy(
        policy: &SensitivePolicy,
        workspace_root: &Path,
        additional_roots: &[impl AsRef<Path>],
        ask: bool,
    ) -> Option<Self> {
        let scratch = scratch_folders(policy, workspace_root, additional_roots);
        let workspace = std::iter::once(workspace_root)
            .chain(additional_roots.iter().map(AsRef::as_ref))
            .filter(|root| !root.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .collect();
        (!scratch.is_empty()).then_some(Self {
            workspace,
            scratch,
            claude_projects: None,
            ask,
        })
    }

    /// Let Claude keep its own memory files.
    pub fn with_claude_memory(mut self) -> Self {
        let config = std::env::var_os("CLAUDE_CONFIG_DIR")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .or_else(|| dirs::home_dir().map(|home| home.join(".claude")));
        self.claude_projects = config.map(|config| config.join("projects"));
        self
    }

    /// The scratch folders, never empty.
    pub fn scratch(&self) -> &[PathBuf] {
        &self.scratch
    }

    /// The environment that sends the temporary files of every program the
    /// agent starts to `tmp` in the first scratch folder, which is created
    /// here. Set on each agent process, so `mktemp`, compilers and test
    /// runners stay out of `/tmp` without being told. `TMP` and `TEMP` are
    /// what Windows and some build tools read.
    pub fn temp_env(&self) -> Vec<(&'static str, PathBuf)> {
        let Some(folder) = self.scratch.first().map(|first| first.join(TEMP_SUBFOLDER)) else {
            return Vec::new();
        };
        if let Err(error) = create_private_dir(&folder) {
            tracing::warn!(
                target: "agent_guard",
                folder = %folder.display(),
                %error,
                "cannot create the folder for agents' temporary files; they go to the system's"
            );
            return Vec::new();
        }
        ["TMPDIR", "TMP", "TEMP"]
            .into_iter()
            .map(|name| (name, folder.clone()))
            .collect()
    }

    /// Why an edit tool may not write `path` (taken from `cwd` when
    /// relative), or `None` when it may.
    pub fn path_refusal(&self, path: &Path, cwd: &Path) -> Option<String> {
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            cwd.join(path)
        };
        let path = resolve_read_folder(&path.to_string_lossy(), Path::new("/"))?;
        (!self.allows(&path)).then(|| self.reason("this", &path))
    }

    /// Why `command`, run in `cwd`, writes where it may not, or `None` when
    /// nothing in its text says so.
    pub fn command_refusal(&self, command: &str, cwd: &Path) -> Option<String> {
        command_writes(command, cwd)
            .into_iter()
            .find(|path| !self.allows(path))
            .map(|path| self.reason("the command", &path))
    }

    fn reason(&self, what: &str, path: &Path) -> String {
        let scratch: Vec<String> = self
            .scratch
            .iter()
            .map(|folder| folder.display().to_string())
            .collect();
        format!(
            "{what} writes to {}, outside the workspace. The only place outside the workspace \
             for an agent's files is {} ({SETTING}): put temporary files there and anything \
             worth keeping in the workspace.",
            path.display(),
            scratch.join(" or ")
        )
    }

    /// Whether the absolute `path` lies in a folder the agent may write in,
    /// as it is written or with its links followed.
    fn allows(&self, path: &Path) -> bool {
        let real = real_path(path);
        self.workspace.iter().chain(&self.scratch).any(|folder| {
            within(&path_key(path), &path_key(folder))
                || within(&path_key(&real), &path_key(&real_path(folder)))
        }) || self.is_claude_memory(path)
    }

    fn is_claude_memory(&self, path: &Path) -> bool {
        self.claude_projects
            .as_ref()
            .and_then(|projects| path.strip_prefix(projects).ok())
            .and_then(|rest| rest.components().nth(1))
            .is_some_and(|part| part.as_os_str() == "memory")
    }
}

/// Whether a message is a [`WriteRail`] reason: how gaviero knows its own
/// hook's question when Claude passes it on.
pub fn is_reason(message: &str) -> bool {
    message.contains(SETTING)
}

/// Ask the user about a write `reason` speaks of. `subject` is the command or
/// file, `input` the tool call. The error is the answer for the agent.
pub async fn ask_user(
    observer: &dyn AcpObserver,
    reason: &str,
    subject: &str,
    input: &serde_json::Value,
) -> Result<(), String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let question = format!("{reason}\n{subject}");
    observer.on_permission_request(OUTSIDE_WRITE_TOOL_NAME, &question, input, tx);
    match rx.await {
        Ok(decision) if decision.is_allow() => Ok(()),
        _ => Err(format!("The user did not allow this: {reason}")),
    }
}

/// Create `folder` for this user only, as temporary folders are.
fn create_private_dir(folder: &Path) -> std::io::Result<()> {
    if folder.is_dir() {
        return Ok(());
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(folder)
}

/// `path` with the links in its existing part followed.
fn real_path(path: &Path) -> PathBuf {
    for existing in path.ancestors() {
        if let Ok(real) = existing.canonicalize() {
            let real = crate::util::fs::simplify_path(&real);
            return match path.strip_prefix(existing) {
                Ok(rest) if !rest.as_os_str().is_empty() => real.join(rest),
                _ => real,
            };
        }
    }
    path.to_path_buf()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// `<dir>/ws` with a sibling `<dir>/lib`, an outside `<dir>/other`, and
    /// `<dir>/scratch` set as its scratch folder.
    pub(crate) fn rail_layout(dir: &Path) -> (PathBuf, PathBuf) {
        let ws = dir.join("ws");
        let scratch = dir.join("scratch");
        for folder in [&ws.join(".gaviero"), &scratch, &dir.join("lib"), &dir.join("other")] {
            std::fs::create_dir_all(folder).unwrap();
        }
        let settings = serde_json::json!({
            "agent": {"permissions": {"scratchFolders": ["../scratch"]}}
        });
        std::fs::write(ws.join(".gaviero/settings.json"), settings.to_string()).unwrap();
        (ws, scratch)
    }

    #[test]
    fn writes_stay_in_the_workspace_and_the_scratch_folders() {
        let dir = tempfile::tempdir().unwrap();
        let (ws, scratch) = rail_layout(dir.path());
        let lib = dir.path().join("lib");
        let rail = WriteRail::resolve(&ws, std::slice::from_ref(&lib), true).unwrap();
        for allowed in [ws.join("new/a.rs"), lib.join("a"), scratch.join("a/b"), "a".into()] {
            assert_eq!(rail.path_refusal(&allowed, &ws), None, "{allowed:?}");
        }
        for outside in [dir.path().join("other/a"), "../a".into(), ws.join("../ws2/a")] {
            let reason = rail.path_refusal(&outside, &ws).unwrap();
            assert!(reason.contains("outside the workspace"), "{reason}");
            assert!(reason.contains(&scratch.display().to_string()), "{reason}");
        }
    }

    #[test]
    fn commands_are_checked_from_the_folder_they_run_in() {
        let dir = tempfile::tempdir().unwrap();
        let (ws, scratch) = rail_layout(dir.path());
        let rail = WriteRail::resolve(&ws, &[] as &[PathBuf], false).unwrap();
        let in_scratch = format!("cd {} && git clone https://x.test/a && make", scratch.display());
        for fine in ["cargo test > out.txt 2>&1", "ls / > /dev/null", "cat ../other/a", &in_scratch] {
            assert_eq!(rail.command_refusal(fine, &ws), None, "{fine}");
        }
        for outside in ["touch ../other/a", "cd ../other && cargo build", "echo a > /nowhere/a"] {
            assert!(rail.command_refusal(outside, &ws).is_some(), "{outside}");
        }
        assert!(rail.command_refusal("touch a", &dir.path().join("other")).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn links_count_as_written_and_as_followed() {
        let dir = tempfile::tempdir().unwrap();
        let (ws, scratch) = rail_layout(dir.path());
        std::os::unix::fs::symlink(&scratch, dir.path().join("to-scratch")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("other"), ws.join("linked")).unwrap();
        let rail = WriteRail::resolve(&ws, &[] as &[PathBuf], true).unwrap();
        assert_eq!(rail.path_refusal(&dir.path().join("to-scratch/new/a"), &ws), None);
        assert_eq!(rail.path_refusal(&ws.join("linked/a"), &ws), None);
    }

    #[test]
    fn temporary_files_go_to_the_first_scratch_folder() {
        let dir = tempfile::tempdir().unwrap();
        let (ws, scratch) = rail_layout(dir.path());
        let rail = WriteRail::resolve(&ws, &[] as &[PathBuf], true).unwrap();
        let temp = scratch.join("tmp");
        let expected: Vec<_> = ["TMPDIR", "TMP", "TEMP"].map(|name| (name, temp.clone())).into();
        assert_eq!(rail.temp_env(), expected);
        assert!(temp.is_dir());
    }

    #[test]
    fn there_is_no_rail_without_a_scratch_folder() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join(".gaviero")).unwrap();
        let settings = r#"{"agent": {"permissions": {"scratchFolders": []}}}"#;
        std::fs::write(ws.join(".gaviero/settings.json"), settings).unwrap();
        assert_eq!(WriteRail::resolve(&ws, &[] as &[PathBuf], true), None);
    }

    #[test]
    fn claude_may_keep_its_memory_and_nothing_else_in_its_folder() {
        let dir = tempfile::tempdir().unwrap();
        let (ws, _) = rail_layout(dir.path());
        let mut rail = WriteRail::resolve(&ws, &[] as &[PathBuf], true).unwrap();
        let projects = dir.path().join("claude/projects");
        let note = projects.join("-ws/memory/a.md");
        assert!(rail.path_refusal(&note, &ws).is_some());
        rail.claude_projects = Some(projects.clone());
        assert_eq!(rail.path_refusal(&note, &ws), None);
        assert!(rail.path_refusal(&projects.join("-ws/a.jsonl"), &ws).is_some());
        assert!(rail.path_refusal(&dir.path().join("claude/settings.json"), &ws).is_some());
    }
}
