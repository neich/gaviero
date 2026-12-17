//! `.gaviero/settings.json` → per-provider read policy.
//!
//! Gaviero owns the decision of which files an agent may read; each provider
//! only receives a compiled form of it:
//!
//! * [`hook`] — the decision logic behind `gaviero-cli --hook`, the command
//!   Claude (`PostToolUse` Bash output redaction) and Cursor
//!   (`beforeReadFile` / `beforeShellExecution`) call per tool use.
//! * [`hook_policy`] — the rules those hooks apply, read from the settings
//!   once when the agent is started, so an agent that edits the settings
//!   during its turn does not change its own access.
//! * [`claude`] — the `--settings` layer (Read denies, outside-read block,
//!   the Bash hook) every Claude spawn carries.
//! * [`cursor`] — `.cursor/hooks.json`, written before every Cursor spawn.
//! * [`codex`] — the `thread/start` config (deny-read permission profile,
//!   MXC sandbox on Windows) for the Codex app-server.
//! * [`agy`] — gaviero's `"gaviero"` entry in `<folder>/.agents/hooks.json`
//!   (`gaviero-cli --hook agy:pre-tool-use`: reads, writes, shell, tool
//!   surface, foreign MCP servers) and the `.gaviero/skills` entry in
//!   `.agents/skills.json`, merged on every TUI start and agy spawn.
//!
//! `agent.permissions.read.extraFolders` ([`read_only_folders`]) widens the
//! readable set with folders that are not workspace folders: no turn
//! capture, indexing, memory scope or `GAVIERO.md` discovery, and no writes.
//! The same list carries the `.gaviero` directory of the settings file
//! itself when it lies outside every workspace folder (workspace mode), so
//! an agent can read the policy that governs it without a permission prompt,
//! and the skill folders outside the workspace (the user-wide
//! `$GAVIERO_ROOT/.gaviero/skills` among them), so a skill's own files —
//! scripts, references — can be read.
//! TUI chat's `/add-dir` adds per-conversation entries to the same read-only
//! set ([`SensitivePolicy::with_session_read_folders`], checked by
//! [`check_session_read_folder`]); `/reset`, `/clear` and `/handoff` drop them.
//!
//! `agent.permissions.scratchFolders` ([`scratch_folders`]) is the one place
//! outside the workspace for an agent's files — downloads, clones, worktrees,
//! experiments, test output — and every agent reads and writes there without
//! prompts. Same exclusions as the read-only folders (no turn capture,
//! indexing, memory scope or `GAVIERO.md`); the sensitive-file denies still
//! apply inside them. What is in them may be deleted at any time. Three
//! things keep agents to it: the system prompt says so
//! ([`scratch_folders_block`]), temporary files of every program an agent
//! starts go there (`TMPDIR`, [`write_rail::WriteRail::temp_env`]), and a
//! write anywhere else asks the user or is refused ([`write_rail`]).

pub mod agy;
pub mod claude;
pub mod codex;
pub mod cursor;
pub mod hook;
pub mod hook_policy;
pub mod write_rail;

use std::path::{Path, PathBuf};

use crate::scope_enforcer::SensitivePolicy;

/// Comparison key: `/` separators, no trailing slash, case-folded on Windows.
pub(crate) fn path_key(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    let s = s.trim_end_matches('/').to_string();
    if cfg!(windows) { s.to_ascii_lowercase() } else { s }
}

/// `a` is `b` or lies under it.
pub(crate) fn within(a: &str, b: &str) -> bool {
    a == b || a.strip_prefix(b).is_some_and(|rest| rest.starts_with('/'))
}

/// [`path_key`] of every workspace folder.
fn root_keys(workspace_root: &Path, additional_roots: &[impl AsRef<Path>]) -> Vec<String> {
    std::iter::once(workspace_root)
        .chain(additional_roots.iter().map(AsRef::as_ref))
        .filter(|r| !r.as_os_str().is_empty())
        .map(path_key)
        .collect()
}

/// The `agent.permissions.read.extraFolders` a session over `workspace_root`
/// plus `additional_roots` may read: existing directories, deduplicated,
/// that neither lie inside nor contain a workspace folder. An entry inside
/// one is already readable; an entry containing one would make that folder
/// read-only for providers that compile the list into edit denies (Claude),
/// so both are skipped with a warning.
///
/// Last comes the policy's own `.gaviero` directory
/// ([`SensitivePolicy::settings_dir`]) when it is outside every workspace
/// folder. The state floor inside it (`history`, `turns`, `memory.db*`, …)
/// stays denied: Claude anchors those rules at its parent
/// ([`claude::claude_read_rules`]), Codex denies the existing entries by
/// path, and `deepseek:` matches the floor by path component.
///
/// Then the skill folders `$name` resolves against
/// ([`SensitivePolicy::skill_folders`]: the user-wide
/// `$GAVIERO_ROOT/.gaviero/skills`, the workspace layer's, and
/// `skills.extraRoots`) that are not readable already, so the files a skill
/// keeps beside its `SKILL.md` can be opened. Read-only like the rest:
/// agents do not edit skills outside the workspace.
pub fn read_only_folders(
    policy: &SensitivePolicy,
    workspace_root: &Path,
    additional_roots: &[impl AsRef<Path>],
) -> Vec<PathBuf> {
    let roots = root_keys(workspace_root, additional_roots);
    let mut seen: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for folder in policy.read_folders() {
        let key = path_key(folder);
        if seen.contains(&key) {
            continue;
        }
        seen.push(key.clone());
        if !folder.is_dir() {
            tracing::warn!(
                target: "agent_guard",
                folder = %folder.display(),
                "agent.permissions.read.extraFolders entry is not a directory; skipped"
            );
            continue;
        }
        if roots.iter().any(|r| within(&key, r) || within(r, &key)) {
            tracing::warn!(
                target: "agent_guard",
                folder = %folder.display(),
                "agent.permissions.read.extraFolders entry overlaps a workspace folder; skipped"
            );
            continue;
        }
        out.push(folder.clone());
    }
    if let Some(dir) = settings_dir_outside(policy, &roots)
        && !seen.contains(&path_key(&dir))
    {
        out.push(dir);
    }
    // The skill folders, so an agent can open what a skill ships beside its
    // `SKILL.md` (scripts, references). One already readable — inside a
    // workspace folder, a scratch folder or a folder listed above, like the
    // workspace layer's inside the settings `.gaviero` — is left out.
    let scratch: Vec<String> = policy.scratch_folders().iter().map(|f| path_key(f)).collect();
    for dir in policy.skill_folders(workspace_root) {
        let key = path_key(&dir);
        let listed = out.iter().any(|f| within(&key, &path_key(f)));
        if !dir.is_absolute()
            || listed
            || roots.iter().any(|r| within(&key, r))
            || scratch.iter().any(|s| within(&key, s))
        {
            continue;
        }
        if roots.iter().any(|r| within(r, &key)) {
            tracing::warn!(
                target: "agent_guard",
                folder = %dir.display(),
                "skill folder contains a workspace folder; not made readable"
            );
            continue;
        }
        out.push(dir);
    }
    out
}

/// The `agent.permissions.scratchFolders` a session over `workspace_root`
/// plus `additional_roots` may read and write: directories, deduplicated,
/// that neither lie inside nor contain a workspace folder. An entry inside
/// one is already writable (and its writes reviewed); an entry containing one
/// would let writes to that folder escape turn review. An entry inside a
/// `read.extraFolders` folder is skipped too: the read-only rule wins there.
/// Each skip logs a warning.
///
/// A missing folder is created: everything in a scratch folder may be
/// deleted, so the folder itself may be gone too, and without it agents would
/// have no place left but `/tmp`.
///
/// Unlike workspace folders, scratch folders get no turn capture, indexing,
/// memory scope or `GAVIERO.md` discovery — they hold downloaded packages,
/// clones and worktrees, which must not steer the agent or flood the review.
pub fn scratch_folders(
    policy: &SensitivePolicy,
    workspace_root: &Path,
    additional_roots: &[impl AsRef<Path>],
) -> Vec<PathBuf> {
    let roots = root_keys(workspace_root, additional_roots);
    let read_only: Vec<String> = policy.read_folders().iter().map(|f| path_key(f)).collect();
    let mut seen: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for folder in policy.scratch_folders() {
        let key = path_key(folder);
        if seen.contains(&key) {
            continue;
        }
        seen.push(key.clone());
        let skip = if roots.iter().any(|r| within(&key, r) || within(r, &key)) {
            Some("overlaps a workspace folder")
        } else if read_only.iter().any(|r| within(&key, r)) {
            Some("lies inside an agent.permissions.read.extraFolders entry")
        } else if !folder.is_dir() && std::fs::create_dir_all(folder).is_err() {
            Some("is not a directory and cannot be created")
        } else {
            None
        };
        if let Some(reason) = skip {
            tracing::warn!(
                target: "agent_guard",
                folder = %folder.display(),
                "agent.permissions.scratchFolders entry {reason}; skipped"
            );
            continue;
        }
        out.push(folder.clone());
    }
    out
}

/// [`scratch_folders`] for the policy governing `workspace_root`
/// ([`SensitivePolicy::resolve`]).
pub fn scratch_folders_for(
    workspace_root: &Path,
    additional_roots: &[impl AsRef<Path>],
) -> Vec<PathBuf> {
    scratch_folders(
        &SensitivePolicy::resolve(workspace_root),
        workspace_root,
        additional_roots,
    )
}

/// The system-prompt block naming the scratch folders, or `None` when there
/// are none.
pub fn scratch_folders_block(folders: &[PathBuf]) -> Option<String> {
    if folders.is_empty() {
        return None;
    }
    let mut out = String::from(
        "<scratch_folders>\n\
         These folders are outside the workspace and yours to use without asking: \
         read, create, edit and delete files there, and run commands in them. \
         They are the only place outside the workspace where you may write: put \
         temporary files, test runs, build output, downloaded packages, cloned \
         repositories, git worktrees, throwaway scripts and experiments here, and \
         never in /tmp, the home folder or a folder beside the workspace. `TMPDIR` \
         already points into the first one.\n\
         Anything here may be deleted at any time. A result worth keeping, and the \
         only copy of anything, belongs in the workspace, together with the script \
         or the steps that produce it, so that what is here can always be made \
         again. Changes here are not part of the user's review, so never use them \
         to change the workspace itself.\n",
    );
    for folder in folders {
        out.push_str(&format!("- {}\n", folder.display()));
    }
    out.push_str("</scratch_folders>");
    Some(out)
}

/// The `<read_only_folders>` and `<scratch_folders>` blocks for a session
/// over `workspace_root` plus `additional_roots`, joined, or `None` when
/// neither applies.
pub fn outside_folders_prompt(
    workspace_root: &Path,
    additional_roots: &[impl AsRef<Path>],
) -> Option<String> {
    outside_folders_prompt_with_grants(workspace_root, additional_roots, &[])
}

/// [`outside_folders_prompt`] with the conversation's `/add-dir` grants
/// ([`SensitivePolicy::with_session_read_folders`]) listed among the
/// read-only folders.
pub fn outside_folders_prompt_with_grants(
    workspace_root: &Path,
    additional_roots: &[impl AsRef<Path>],
    session_read_folders: &[PathBuf],
) -> Option<String> {
    let policy =
        SensitivePolicy::resolve(workspace_root).with_session_read_folders(session_read_folders);
    let blocks: Vec<String> = [
        read_only_folders_block(&read_only_folders(&policy, workspace_root, additional_roots)),
        scratch_folders_block(&scratch_folders(&policy, workspace_root, additional_roots)),
    ]
    .into_iter()
    .flatten()
    .collect();
    (!blocks.is_empty()).then(|| blocks.join("\n\n"))
}

/// Outcome of checking one `/add-dir` argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionReadFolderCheck {
    /// Not readable yet; store this absolute path as a grant.
    Grant(PathBuf),
    /// Already readable; nothing to store. `.1` says why, for the user.
    AlreadyReadable(PathBuf, String),
}

/// Check a `/add-dir` argument for a conversation over `workspace_root`
/// plus `additional_roots`, with `existing` grants already stored. `~`,
/// `~/x`, relative (to `workspace_root`) and `..` forms are resolved
/// lexically. `Err` carries a user-facing reason.
///
/// A folder that is or contains a workspace folder or a scratch folder is
/// refused: granting it would make that folder read-only. One inside a
/// workspace folder, a scratch folder, a read-only folder from the settings
/// or an existing grant is already readable.
pub fn check_session_read_folder(
    raw: &str,
    workspace_root: &Path,
    additional_roots: &[PathBuf],
    existing: &[PathBuf],
) -> Result<SessionReadFolderCheck, String> {
    let mut raw = raw.trim();
    for quote in ['"', '\''] {
        if raw.len() >= 2 && raw.starts_with(quote) && raw.ends_with(quote) {
            raw = raw[1..raw.len() - 1].trim();
            break;
        }
    }
    if raw.is_empty() {
        return Err("usage: /add-dir <path>".to_string());
    }
    let path = crate::scope_enforcer::resolve_read_folder(raw, workspace_root)
        .ok_or_else(|| format!("cannot resolve {raw}"))?;
    if !path.is_dir() {
        return Err(format!("{} is not an existing directory", path.display()));
    }
    let key = path_key(&path);
    let roots: Vec<&Path> = std::iter::once(workspace_root)
        .chain(additional_roots.iter().map(PathBuf::as_path))
        .filter(|r| !r.as_os_str().is_empty())
        .collect();
    for root in &roots {
        let r = path_key(root);
        if within(&key, &r) {
            return Ok(SessionReadFolderCheck::AlreadyReadable(
                path,
                format!("it is inside workspace folder {}", root.display()),
            ));
        }
        if within(&r, &key) {
            return Err(format!(
                "{} contains workspace folder {}; granting it would make that folder read-only",
                path.display(),
                root.display()
            ));
        }
    }
    let policy = SensitivePolicy::resolve(workspace_root);
    for scratch in scratch_folders(&policy, workspace_root, additional_roots) {
        let s = path_key(&scratch);
        if within(&key, &s) {
            return Ok(SessionReadFolderCheck::AlreadyReadable(
                path,
                format!("it is inside scratch folder {}", scratch.display()),
            ));
        }
        if within(&s, &key) {
            return Err(format!(
                "{} contains scratch folder {}; granting it would make that folder read-only",
                path.display(),
                scratch.display()
            ));
        }
    }
    for folder in read_only_folders(&policy, workspace_root, additional_roots) {
        if within(&key, &path_key(&folder)) {
            return Ok(SessionReadFolderCheck::AlreadyReadable(
                path,
                format!(
                    "it is inside read-only folder {} from .gaviero/settings.json",
                    folder.display()
                ),
            ));
        }
    }
    for grant in existing {
        if within(&key, &path_key(grant)) {
            return Ok(SessionReadFolderCheck::AlreadyReadable(
                path,
                format!(
                    "it is inside {}, already granted to this conversation",
                    grant.display()
                ),
            ));
        }
    }
    Ok(SessionReadFolderCheck::Grant(path))
}

/// The policy's `.gaviero` directory, when it exists and neither lies
/// inside nor contains one of `roots` (comparison keys).
fn settings_dir_outside(policy: &SensitivePolicy, roots: &[String]) -> Option<PathBuf> {
    let dir = policy.settings_dir()?;
    let key = path_key(dir);
    (dir.is_dir() && !roots.iter().any(|r| within(&key, r) || within(r, &key)))
        .then(|| dir.to_path_buf())
}

/// [`read_only_folders`] for the policy governing `workspace_root`
/// ([`SensitivePolicy::resolve`]).
pub fn read_only_folders_for(
    workspace_root: &Path,
    additional_roots: &[impl AsRef<Path>],
) -> Vec<PathBuf> {
    read_only_folders(
        &SensitivePolicy::resolve(workspace_root),
        workspace_root,
        additional_roots,
    )
}

/// The system-prompt block naming the read-only folders, or `None` when
/// there are none.
pub fn read_only_folders_block(folders: &[PathBuf]) -> Option<String> {
    if folders.is_empty() {
        return None;
    }
    let mut out = String::from(
        "<read_only_folders>\n\
         These folders are outside the workspace and available for reading only. \
         Read and search them when they help; never create, edit, move or delete \
         files in them, and do not run commands that write there.\n",
    );
    for folder in folders {
        out.push_str(&format!("- {}\n", folder.display()));
    }
    out.push_str("</read_only_folders>");
    Some(out)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn write_settings(root: &Path, folders: &[&str]) {
        std::fs::create_dir_all(root.join(".gaviero")).unwrap();
        let doc = serde_json::json!({
            "agent": {"permissions": {"read": {"extraFolders": folders}}}
        });
        std::fs::write(root.join(".gaviero/settings.json"), doc.to_string()).unwrap();
    }

    #[test]
    fn read_only_folders_keeps_existing_outside_folders() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let docs = dir.path().join("docs");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&docs).unwrap();
        write_settings(
            &ws,
            &[
                docs.to_str().unwrap(),
                "../docs",
                "../missing",
                "",
            ],
        );
        let folders = read_only_folders_for(&ws, &[] as &[PathBuf]);
        assert_eq!(folders, vec![docs]);
    }

    #[test]
    fn read_only_folders_skips_overlaps_with_workspace_folders() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let sibling = dir.path().join("sibling");
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        std::fs::create_dir_all(sibling.join("inner")).unwrap();
        write_settings(
            &ws,
            &[
                dir.path().to_str().unwrap(), // contains every folder
                "sub",                        // inside the primary folder
                sibling.join("inner").to_str().unwrap(),
            ],
        );
        assert!(read_only_folders_for(&ws, &[sibling]).is_empty());
    }

    /// `<root>/ws.gaviero-workspace` listing `<root>/app` and `<root>/lib`,
    /// with the authoritative settings at `<root>/.gaviero/settings.json`.
    pub(crate) fn workspace_layout(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let root = crate::util::fs::simplify_path(&dir.canonicalize().unwrap());
        let app = root.join("app");
        let lib = root.join("lib");
        std::fs::create_dir_all(app.join(".gaviero")).unwrap();
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::write(
            root.join("ws.gaviero-workspace"),
            serde_json::json!({"folders": [{"path": app}, {"path": lib}]}).to_string(),
        )
        .unwrap();
        std::fs::write(app.join(".gaviero/settings.json"), "{}").unwrap();
        write_settings(&root, &[]);
        (root, app, lib)
    }

    #[test]
    fn read_only_folders_add_the_workspace_settings_dir_outside_the_folders() {
        let dir = tempfile::tempdir().unwrap();
        let (root, app, lib) = workspace_layout(dir.path());
        assert_eq!(
            read_only_folders_for(&app, std::slice::from_ref(&lib)),
            vec![root.join(".gaviero")]
        );
    }

    /// `<tmp>/global/<name>/SKILL.md` plus a `scripts/run.sh` beside it.
    fn write_global_skill(global: &Path, name: &str) {
        let skill = global.join(name);
        std::fs::create_dir_all(skill.join("scripts")).unwrap();
        std::fs::write(skill.join("SKILL.md"), "---\ndescription: d\n---\nbody\n").unwrap();
        std::fs::write(skill.join("scripts/run.sh"), "echo hi\n").unwrap();
    }

    #[test]
    fn read_only_folders_add_the_global_skills_folder() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let global = dir.path().join("root").join(".gaviero").join("skills");
        write_global_skill(&global, "explain");
        write_settings(&ws, &[]);
        let policy = SensitivePolicy::resolve(&ws).with_skills_global_dir(global.clone());
        let folders = read_only_folders(&policy, &ws, &[] as &[PathBuf]);
        assert_eq!(folders, vec![global.clone()]);
        // Every provider's read check now lets the skill's own files through.
        let script = global.join("explain/scripts/run.sh");
        assert!(folders.iter().any(|f| script.starts_with(f)));
        assert!(policy.read_refusal(&script, &ws).is_none());
        // Listed for the agent, like any read-only folder.
        let block = read_only_folders_block(&folders).unwrap();
        assert!(block.contains(&global.display().to_string()), "{block}");
    }

    #[test]
    fn read_only_folders_skip_a_missing_or_already_readable_skills_folder() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        write_settings(&ws, &[]);
        // Missing.
        let missing = dir.path().join("absent").join("skills");
        let policy = SensitivePolicy::resolve(&ws).with_skills_global_dir(missing);
        assert!(read_only_folders(&policy, &ws, &[] as &[PathBuf]).is_empty());
        // Inside the workspace folder.
        let inside = ws.join("vendor").join("skills");
        write_global_skill(&inside, "x");
        let policy = SensitivePolicy::resolve(&ws).with_skills_global_dir(inside);
        assert!(read_only_folders(&policy, &ws, &[] as &[PathBuf]).is_empty());
        // Inside a read.extraFolders entry: listed once, through the entry.
        let docs = dir.path().join("docs");
        let nested = docs.join("skills");
        write_global_skill(&nested, "y");
        write_settings(&ws, &["../docs"]);
        let policy = SensitivePolicy::resolve(&ws).with_skills_global_dir(nested);
        assert_eq!(read_only_folders(&policy, &ws, &[] as &[PathBuf]), vec![docs]);
    }

    #[test]
    fn read_only_folders_list_the_workspace_skills_once_through_the_settings_dir() {
        let dir = tempfile::tempdir().unwrap();
        let (root, app, lib) = workspace_layout(dir.path());
        write_global_skill(&root.join(".gaviero").join("skills"), "shared");
        let policy =
            SensitivePolicy::resolve(&app).with_skills_global_dir(dir.path().join("no-global"));
        assert_eq!(
            read_only_folders(&policy, &app, std::slice::from_ref(&lib)),
            vec![root.join(".gaviero")]
        );
    }

    #[test]
    fn read_only_folders_add_skills_extra_roots_unless_a_settings_layer_is_broken() {
        let dir = tempfile::tempdir().unwrap();
        let (root, app, lib) = workspace_layout(dir.path());
        let extra = root.join("outside").join("claude").join("skills");
        write_global_skill(&extra, "deploy");
        std::fs::write(
            app.join(".gaviero/settings.json"),
            serde_json::json!({"skills": {"extraRoots": [extra]}}).to_string(),
        )
        .unwrap();
        let no_global = dir.path().join("no-global");
        let policy = SensitivePolicy::resolve(&app).with_skills_global_dir(no_global.clone());
        assert_eq!(
            read_only_folders(&policy, &app, std::slice::from_ref(&lib)),
            vec![root.join(".gaviero"), extra]
        );

        // The workspace layer no longer parses: the repo layer's extraRoots
        // still load skills, but no longer widen what agents may read.
        std::fs::write(root.join(".gaviero/settings.json"), "{ not json").unwrap();
        let policy = SensitivePolicy::resolve(&app).with_skills_global_dir(no_global);
        assert_eq!(
            read_only_folders(&policy, &app, std::slice::from_ref(&lib)),
            vec![root.join(".gaviero")]
        );
    }

    #[test]
    fn read_only_folders_skip_a_settings_dir_inside_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        write_settings(&ws, &[]);
        assert!(read_only_folders_for(&ws, &[] as &[PathBuf]).is_empty());
    }

    fn write_scratch_settings(root: &Path, read: &[&str], scratch: &[&str]) {
        std::fs::create_dir_all(root.join(".gaviero")).unwrap();
        let doc = serde_json::json!({
            "agent": {"permissions": {
                "read": {"extraFolders": read},
                "scratchFolders": scratch,
            }}
        });
        std::fs::write(root.join(".gaviero/settings.json"), doc.to_string()).unwrap();
    }

    #[test]
    fn scratch_folders_keep_existing_outside_folders() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let scratch = dir.path().join("scratch");
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        std::fs::create_dir_all(&scratch).unwrap();
        write_scratch_settings(
            &ws,
            &[],
            &[
                scratch.to_str().unwrap(),
                "../scratch",         // duplicate
                "../a-file",          // not a directory
                "sub",                // inside the workspace folder
                dir.path().to_str().unwrap(), // contains the workspace folder
                "",
            ],
        );
        std::fs::write(dir.path().join("a-file"), "").unwrap();
        assert_eq!(scratch_folders_for(&ws, &[] as &[PathBuf]), vec![scratch.clone()]);
        // Scratch folders are not read-only folders.
        assert!(read_only_folders_for(&ws, &[] as &[PathBuf]).is_empty());
    }

    #[test]
    fn a_deleted_scratch_folder_is_created_again() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        write_scratch_settings(&ws, &[], &["../gone/scratch"]);
        let scratch = dir.path().join("gone/scratch");
        assert_eq!(scratch_folders_for(&ws, &[] as &[PathBuf]), vec![scratch.clone()]);
        assert!(scratch.is_dir());
    }

    #[test]
    fn scratch_folders_skip_entries_inside_read_only_folders() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let docs = dir.path().join("docs");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(docs.join("play")).unwrap();
        write_scratch_settings(&ws, &["../docs"], &["../docs/play"]);
        assert!(scratch_folders_for(&ws, &[] as &[PathBuf]).is_empty());
        assert_eq!(read_only_folders_for(&ws, &[] as &[PathBuf]), vec![docs]);
    }

    #[test]
    fn outside_folders_prompt_joins_both_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        assert!(outside_folders_prompt(&ws, &[] as &[PathBuf]).is_none());
        std::fs::create_dir_all(dir.path().join("docs")).unwrap();
        std::fs::create_dir_all(dir.path().join("scratch")).unwrap();
        write_scratch_settings(&ws, &["../docs"], &["../scratch"]);
        let prompt = outside_folders_prompt(&ws, &[] as &[PathBuf]).unwrap();
        assert!(prompt.starts_with("<read_only_folders>"));
        assert!(prompt.contains("<scratch_folders>"));
        assert!(prompt.ends_with("</scratch_folders>"));
    }

    /// `<tmp>/ws` (settings `{}`) and an outside `<tmp>/docs`.
    fn grant_layout(dir: &Path) -> (PathBuf, PathBuf) {
        let ws = dir.join("ws");
        let docs = dir.join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        write_scratch_settings(&ws, &[], &[]);
        (ws, docs)
    }

    #[test]
    fn check_session_read_folder_grants_an_outside_folder() {
        let dir = tempfile::tempdir().unwrap();
        let (ws, docs) = grant_layout(dir.path());
        assert_eq!(
            check_session_read_folder("../docs", &ws, &[], &[]),
            Ok(SessionReadFolderCheck::Grant(docs.clone()))
        );
        let quoted = format!("\"{}\"", docs.display());
        assert_eq!(
            check_session_read_folder(&quoted, &ws, &[], &[]),
            Ok(SessionReadFolderCheck::Grant(docs))
        );
    }

    #[test]
    fn check_session_read_folder_rejects_missing_dir() {
        let dir = tempfile::tempdir().unwrap();
        let (ws, _) = grant_layout(dir.path());
        let err = check_session_read_folder("../nope", &ws, &[], &[]).unwrap_err();
        assert!(err.contains("not an existing directory"), "{err}");
        assert!(check_session_read_folder("  ", &ws, &[], &[]).is_err());
    }

    #[test]
    fn check_session_read_folder_reports_inside_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let (ws, _) = grant_layout(dir.path());
        std::fs::create_dir_all(ws.join("src")).unwrap();
        assert!(matches!(
            check_session_read_folder("src", &ws, &[], &[]),
            Ok(SessionReadFolderCheck::AlreadyReadable(..))
        ));
    }

    #[test]
    fn check_session_read_folder_refuses_a_parent_of_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let (ws, _) = grant_layout(dir.path());
        let err = check_session_read_folder("..", &ws, &[], &[]).unwrap_err();
        assert!(err.contains("contains workspace folder"), "{err}");
    }

    #[test]
    fn check_session_read_folder_refuses_a_parent_of_a_scratch_folder() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(dir.path().join("outer").join("scratch")).unwrap();
        write_scratch_settings(&ws, &[], &["../outer/scratch"]);
        let err = check_session_read_folder("../outer", &ws, &[], &[]).unwrap_err();
        assert!(err.contains("contains scratch folder"), "{err}");
        assert!(matches!(
            check_session_read_folder("../outer/scratch", &ws, &[], &[]),
            Ok(SessionReadFolderCheck::AlreadyReadable(..))
        ));
    }

    #[test]
    fn check_session_read_folder_reports_existing_grant() {
        let dir = tempfile::tempdir().unwrap();
        let (ws, docs) = grant_layout(dir.path());
        std::fs::create_dir_all(docs.join("sub")).unwrap();
        assert!(matches!(
            check_session_read_folder("../docs/sub", &ws, &[], &[docs]),
            Ok(SessionReadFolderCheck::AlreadyReadable(..))
        ));
    }

    #[test]
    fn check_session_read_folder_reports_settings_extra_folder() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(dir.path().join("docs").join("sub")).unwrap();
        write_scratch_settings(&ws, &["../docs"], &[]);
        assert!(matches!(
            check_session_read_folder("../docs/sub", &ws, &[], &[]),
            Ok(SessionReadFolderCheck::AlreadyReadable(..))
        ));
    }

    #[test]
    fn outside_folders_prompt_with_grants_lists_the_grant() {
        let dir = tempfile::tempdir().unwrap();
        let (ws, docs) = grant_layout(dir.path());
        let block =
            outside_folders_prompt_with_grants(&ws, &[] as &[PathBuf], std::slice::from_ref(&docs))
                .unwrap();
        assert!(block.starts_with("<read_only_folders>"));
        assert!(block.contains(&docs.display().to_string()));
    }

    #[test]
    fn read_only_folders_block_lists_each_folder() {
        assert!(read_only_folders_block(&[]).is_none());
        let block = read_only_folders_block(&[PathBuf::from("/srv/docs")]).unwrap();
        assert!(block.starts_with("<read_only_folders>"));
        assert!(block.contains("- /srv/docs\n"));
        assert!(block.ends_with("</read_only_folders>"));
    }
}
