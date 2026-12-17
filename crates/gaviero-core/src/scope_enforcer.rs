//! File-scope enforcement and sensitive-path blocking.
//!
//! Two independent rails, deliberately not nested:
//!
//! 1. **The sensitive-path block-list** — a hard rule. It does not consult the
//!    declared scope, because `owned_paths` is a restriction list an agent may
//!    legitimately widen to `.`, and a rail reachable only through an optional
//!    check is not a rail. The single escape is
//!    `agent.permissions.sensitivePaths.allow` in `.gaviero/settings.json`
//!    ([`SensitivePolicy`]), which the *user* authors, not the agent.
//! 2. **The declared [`FileScope`]** — a coordination boundary between swarm
//!    work units, not a security boundary.
//!
//! Both rails are enforced at the Write Gate's `propose_write` /
//! `propose_delete` entry points (`acp::client`, `swarm::backend::runner`) and
//! in the in-process tool agent (`agent_session::tool_agent::tools`).
//!
//! Violations are returned as `ScopeViolation` errors rather than panics so
//! the caller can log them and stop the write without crashing the agent.

use std::path::Path;
use std::path::PathBuf;

use crate::types::FileScope;

/// Path *components* that are always blocked, regardless of declared scope.
///
/// Matching is per-component and ASCII-case-insensitive, never substring:
/// `src/credentials_test.rs` is a source file, `.aws/credentials` is a
/// credential, and Windows resolves `ID_RSA` and `id_rsa` to the same inode.
/// Directory names (`.ssh`, `.aws`) are listed bare — a match on any component
/// blocks the whole subtree.
pub(crate) const BLOCKED: &[&str] = &[
    ".env",
    "id_rsa",
    "id_ed25519",
    "id_dsa",
    ".ssh",
    "credentials",
    ".aws",
    ".netrc",
    "secrets.toml",
    "secrets.yaml",
    "secrets.json",
];

/// `.env.<suffix>` files that are conventionally committed templates rather
/// than secrets. Everything else in the `.env.*` family is blocked.
pub(crate) const ENV_TEMPLATE_SUFFIXES: &[&str] = &[".example", ".sample", ".template", ".dist"];

/// Settings key holding the user's block-list exemptions.
const ALLOW_SETTINGS_KEY: &str = "agent.permissions.sensitivePaths.allow";

/// Settings key holding extra globs agents may never read.
const READ_DENY_SETTINGS_KEY: &str = "agent.permissions.read.deny";

// ── Read-only additions ─────────────────────────────────────────────────
//
// Everything below widens what agents may *read*; `check_write` and the
// turn-capture auto-revert keep using `BLOCKED` alone, so an agent can still
// generate a test certificate without its write being reverted.

/// Credential files (whole components) refused for reads only.
pub(crate) const READ_ONLY_EXTRA_NAMES: &[&str] =
    &[".npmrc", ".pypirc", ".git-credentials", ".pgpass", "id_ecdsa"];

/// Key/certificate extensions refused for reads only, matched
/// case-insensitively on the final component. `.pub` is never listed.
pub(crate) const READ_ONLY_EXTRA_EXTENSIONS: &[&str] =
    &["pem", "key", "p12", "pfx", "keystore", "jks"];

/// Trailing component sequences refused for reads only.
pub(crate) const READ_ONLY_EXTRA_SUFFIX_PATHS: &[&[&str]] =
    &[&[".docker", "config.json"], &[".kube", "config"]];

/// Hard floor under the home directory: agent and gaviero credentials. Never
/// exemptable. The label is what refusal messages show.
pub(crate) const HOME_FLOOR: &[(&[&str], &str)] = &[
    (&[".claude", ".credentials.json"], "~/.claude/.credentials.json"),
    (&[".codex", "auth.json"], "~/.codex/auth.json"),
    (&[".gaviero", "remote"], "~/.gaviero/remote"),
    (&[".gaviero", "secrets.toml"], "~/.gaviero/secrets.toml"),
];

/// Hard floor for gaviero's own state: a `.gaviero` component followed by one
/// of these. Never exemptable. `settings.json`, `skills/`, `tmp/` (spilled
/// prompts the agent is told to read) and `MEMORY.md` stay readable.
pub(crate) const GAVIERO_STATE_FLOOR: &[(&str, &str)] = &[
    ("mcp-http-token", ".gaviero/mcp-http-token"),
    ("secrets.toml", ".gaviero/secrets.toml"),
    ("history", ".gaviero/history"),
    ("turns", ".gaviero/turns"),
    ("remote", ".gaviero/remote"),
    ("egress", ".gaviero/egress"),
    ("mcp_calls.ndjson", ".gaviero/mcp_calls.ndjson"),
];

/// Same floor, matched by prefix (`memory.db-wal`, `memory.db.bak-…`).
pub(crate) const GAVIERO_STATE_FLOOR_PREFIXES: &[(&str, &str)] = &[
    ("memory.db", ".gaviero/memory.db*"),
    ("code_graph.db", ".gaviero/code_graph.db*"),
];

/// A scope or sensitivity violation detected before a write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeViolation {
    pub path: PathBuf,
    pub reason: String,
}

impl std::fmt::Display for ScopeViolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "scope violation for {}: {}",
            self.path.display(),
            self.reason
        )
    }
}

/// Normalize a path for component comparison: `\` → `/`, drop empty and `.`
/// segments. Returns the segments in order.
fn components(path: &Path) -> Vec<String> {
    path.to_string_lossy()
        .replace('\\', "/")
        .split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .map(|c| c.to_string())
        .collect()
}

/// Path rendered with `/` separators, for glob matching against the
/// user's exemption patterns.
fn slash_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// The block-list entry `component` matches, if any.
fn blocked_component(component: &str) -> Option<&'static str> {
    if let Some(entry) = BLOCKED
        .iter()
        .copied()
        .find(|blocked| component.eq_ignore_ascii_case(blocked))
    {
        return Some(entry);
    }

    // `.env.local`, `.env.production`, `.env.whatever-the-user-invented` —
    // the whole family, minus the checked-in templates.
    let lower = component.to_ascii_lowercase();
    if lower.starts_with(".env.")
        && !ENV_TEMPLATE_SUFFIXES
            .iter()
            .any(|suffix| lower.ends_with(suffix))
    {
        return Some(".env.*");
    }

    None
}

/// The block-list entry `path` matches, if any. Named so callers can put the
/// specific entry in the refusal message instead of "sensitive file".
pub fn sensitive_match(path: &Path) -> Option<&'static str> {
    components(path)
        .iter()
        .find_map(|component| blocked_component(component))
}

/// [`components`] with `..` resolved lexically (no filesystem access).
fn lexical_components(path: &Path) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for c in components(path) {
        if c == ".." {
            out.pop();
        } else {
            out.push(c);
        }
    }
    out
}

fn component_eq(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// The hard-floor entry `path` matches, if any: agent credential files under
/// the home directory and gaviero's secret-bearing state. No exemption
/// applies to these.
pub fn read_floor_match(path: &Path) -> Option<&'static str> {
    let comps = lexical_components(path);
    for pair in comps.windows(2) {
        if !pair[0].eq_ignore_ascii_case(".gaviero") {
            continue;
        }
        let next = &pair[1];
        if let Some((_, label)) = GAVIERO_STATE_FLOOR
            .iter()
            .find(|(entry, _)| next.eq_ignore_ascii_case(entry))
        {
            return Some(label);
        }
        let lower = next.to_ascii_lowercase();
        if let Some((_, label)) = GAVIERO_STATE_FLOOR_PREFIXES
            .iter()
            .find(|(prefix, _)| lower.starts_with(prefix))
        {
            return Some(label);
        }
    }
    let home = lexical_components(&dirs::home_dir()?);
    if home.is_empty() {
        return None;
    }
    HOME_FLOOR.iter().find_map(|(seq, label)| {
        let full: Vec<&str> = home
            .iter()
            .map(|s| s.as_str())
            .chain(seq.iter().copied())
            .collect();
        let hit = comps.len() >= full.len()
            && comps
                .iter()
                .zip(full.iter())
                .all(|(a, b)| component_eq(a, b));
        hit.then_some(*label)
    })
}

/// Every read-sensitive entry `path` matches: the hard floor (prefixed
/// `floor:`), the write block-list, then the read-only additions.
pub fn read_sensitive_match(path: &Path) -> Option<String> {
    if let Some(label) = read_floor_match(path) {
        return Some(format!("floor:{label}"));
    }
    if let Some(entry) = sensitive_match(path) {
        return Some(entry.to_string());
    }
    let comps = components(path);
    if let Some(name) = comps.iter().find_map(|c| {
        READ_ONLY_EXTRA_NAMES
            .iter()
            .find(|n| c.eq_ignore_ascii_case(n))
    }) {
        return Some((*name).to_string());
    }
    if let Some(last) = comps.last()
        && let Some((_, ext)) = last.rsplit_once('.')
        && READ_ONLY_EXTRA_EXTENSIONS
            .iter()
            .any(|e| ext.eq_ignore_ascii_case(e))
    {
        return Some(format!("*.{}", ext.to_ascii_lowercase()));
    }
    READ_ONLY_EXTRA_SUFFIX_PATHS.iter().find_map(|seq| {
        let hit = comps.len() >= seq.len()
            && comps[comps.len() - seq.len()..]
                .iter()
                .zip(seq.iter())
                .all(|(a, b)| a.eq_ignore_ascii_case(b));
        hit.then(|| seq.join("/"))
    })
}

/// `path` relative to `root` with `/` separators, or the whole path when it
/// is not under `root`.
fn relative_slash(path: &Path, root: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    slash_path(rel)
}

/// Workspace-level exemptions from the sensitive block-list.
///
/// Read from `agent.permissions.sensitivePaths.allow` in the layered
/// settings ([`crate::workspace::LayeredSettings`]: `$GAVIERO_ROOT`, then the
/// workspace, then the repo `.gaviero/settings.json`, the most specific
/// winning) — a list of [`crate::path_pattern`] globs. Empty (the default)
/// makes the block-list absolute.
///
/// The escape exists because a repo may legitimately own a `secrets.*` or
/// `credentials` fixture; without it, the first CI run touching a test corpus
/// fails opaquely. It is a *settings* key rather than a DSL `scope {}` clause
/// on purpose: the agent authoring the plan must not be able to widen its own
/// access to secrets.
///
/// The same settings supply `agent.permissions.read.deny`: extra globs agents
/// may never read, on top of the block-list and the hard floor
/// ([`read_floor_match`]), and `agent.permissions.read.extraFolders`:
/// folders outside the workspace agents may read but never write
/// ([`crate::agent_guard::read_only_folders`]), and
/// `agent.permissions.scratchFolders`: folders outside the workspace agents
/// may read and write without review ([`crate::agent_guard::scratch_folders`]).
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct SensitivePolicy {
    allow: Vec<String>,
    read_deny: Vec<String>,
    /// `agent.permissions.read.extraFolders`, resolved to absolute paths.
    read_folders: Vec<PathBuf>,
    /// `agent.permissions.scratchFolders`, resolved to absolute paths.
    scratch_folders: Vec<PathBuf>,
    /// Workspace root the policy was resolved for; anchors `read_deny` globs.
    root: Option<PathBuf>,
    /// The workspace-level `.gaviero` directory, when it holds a
    /// `settings.json` ([`crate::workspace::settings_root_for`]).
    settings_dir: Option<PathBuf>,
    /// The user-wide skills folder
    /// ([`crate::skills::SkillCatalog::global_skills_dir`]), set by
    /// [`Self::resolve`]. With it, [`crate::agent_guard::read_only_folders`]
    /// adds every skill folder outside the workspace, so the files a skill
    /// ships beside its `SKILL.md` can be read. `None` adds none.
    skills_global_dir: Option<PathBuf>,
    /// `skills.extraRoots` count among those skill folders. False when a
    /// settings layer does not parse, like the other widening keys.
    skill_extra_roots: bool,
    /// The skill folders found by [`Self::freeze_skill_folders`]. `None`
    /// looks them up, which reads `skills.extraRoots` from the settings.
    frozen_skill_folders: Option<Vec<PathBuf>>,
}

fn non_blank(list: Vec<String>) -> Vec<String> {
    list.into_iter().filter(|p| !p.trim().is_empty()).collect()
}

/// One `agent.permissions.read.extraFolders` entry as an absolute path:
/// `~` / `~/x` is the home directory, a relative entry is taken from
/// `base` (the folder holding the `.gaviero/settings.json` that set it), and `.` / `..` are
/// resolved without touching the disk.
pub(crate) fn resolve_read_folder(raw: &str, base: &Path) -> Option<PathBuf> {
    let raw = raw.trim();
    let path = if raw == "~" {
        dirs::home_dir()?
    } else if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        dirs::home_dir()?.join(rest)
    } else if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        base.join(raw)
    };
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    Some(out)
}

/// The folder that `folder`, in a linked git worktree, stands for in the main
/// checkout; `None` outside one. A normal checkout costs a few `stat`s.
fn checkout_of_worktree(folder: &Path) -> Option<PathBuf> {
    let root = folder.ancestors().find(|dir| dir.join(".git").exists())?;
    if !root.join(".git").is_file() {
        return None;
    }
    let repo = git2::Repository::open(root).ok()?;
    let state = crate::util::fs::simplify_path(repo.path());
    // `<checkout>/.git/worktrees/<name>`. A submodule also has a `.git` file;
    // a bare repository has no checkout.
    let git_dir = state.ancestors().nth(2)?;
    if !repo.is_worktree() || git_dir.file_name()? != ".git" {
        return None;
    }
    Some(git_dir.parent()?.join(folder.strip_prefix(root).ok()?))
}

impl SensitivePolicy {
    /// A policy exempting nothing — the block-list is absolute.
    pub fn strict() -> Self {
        Self::default()
    }

    pub fn new(allow: Vec<String>) -> Self {
        Self {
            allow: non_blank(allow),
            ..Self::default()
        }
    }

    /// Add `agent.permissions.read.deny` globs (workspace-relative).
    pub fn with_read_deny(mut self, read_deny: Vec<String>) -> Self {
        self.read_deny = non_blank(read_deny);
        self
    }

    /// Load exemptions and read denies from the settings governing
    /// `workspace_root` ([`crate::workspace::LayeredSettings::for_folder`]).
    /// No settings yields [`Self::strict`]. When any layer does not parse,
    /// the widening keys (`sensitivePaths.allow`, `read.extraFolders`) are
    /// dropped and the `read.deny` globs of the readable layers kept —
    /// failing closed is the whole point of the rail.
    pub fn resolve(workspace_root: &Path) -> Self {
        use crate::workspace::settings::{
            AGENT_PERMISSIONS_READ_DENY as READ_DENY,
            AGENT_PERMISSIONS_READ_EXTRA_FOLDERS as EXTRA_FOLDERS,
            AGENT_PERMISSIONS_SCRATCH_FOLDERS as SCRATCH_FOLDERS,
            AGENT_PERMISSIONS_SENSITIVE_ALLOW as ALLOW,
        };
        let settings = crate::workspace::LayeredSettings::for_folder(workspace_root);
        let list = |key| {
            non_blank(
                settings
                    .get(key)
                    .and_then(serde_json::Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|v| v.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default(),
            )
        };
        // Set even when the file does not parse, so agents can still read it
        // to find the mistake.
        let settings_dir = Some(crate::workspace::settings_root_for(workspace_root).join(".gaviero"))
            .filter(|dir| dir.join("settings.json").is_file());
        let mut policy = Self {
            read_deny: list(READ_DENY),
            root: Some(workspace_root.to_path_buf()),
            settings_dir,
            skills_global_dir: Some(crate::skills::SkillCatalog::global_skills_dir()),
            ..Self::strict()
        };
        if settings.broken().is_empty() {
            policy.allow = list(ALLOW);
            policy.skill_extra_roots = true;
            // Each entry resolves against the layer that wrote it, since
            // `extraFolders+` can collect entries from several layers.
            let folders = |key| -> Vec<PathBuf> {
                settings
                    .list_with_bases(key)
                    .into_iter()
                    .filter_map(|(base, raw)| Some((base, raw.as_str()?)))
                    .filter(|(_, raw)| !raw.trim().is_empty())
                    .filter_map(|(base, raw)| resolve_read_folder(raw, base))
                    .collect()
            };
            policy.read_folders = folders(EXTRA_FOLDERS);
            policy.scratch_folders = folders(SCRATCH_FOLDERS);
        }
        // A swarm agent's worktree lies in a cache folder, away from the
        // project's settings (and a relative entry in a committed settings
        // file means a folder beside the checkout), but the scratch folders
        // are the same for everyone who works on the project.
        if let Some(checkout) = checkout_of_worktree(workspace_root) {
            let mut scratch = Self::resolve(&checkout).scratch_folders;
            // What lies in the checkout is the user's, not the worktree's.
            scratch.retain(|dir| !dir.starts_with(&checkout) && !checkout.starts_with(dir));
            policy.scratch_folders = scratch;
        }
        policy
    }

    /// Append per-conversation `/add-dir` read grants (absolute paths) to the
    /// read-only folders. Applied after [`Self::resolve`] and kept even when a
    /// settings layer does not parse: the user typed them in this session.
    pub fn with_session_read_folders(mut self, folders: &[PathBuf]) -> Self {
        self.read_folders.extend(folders.iter().cloned());
        self
    }

    /// `agent.permissions.scratchFolders` as absolute paths, unfiltered.
    /// Sessions use [`crate::agent_guard::scratch_folders`], which keeps
    /// only existing folders outside the workspace.
    pub fn scratch_folders(&self) -> &[PathBuf] {
        &self.scratch_folders
    }

    /// The workspace-level `.gaviero` directory, when it holds a
    /// `settings.json`. In workspace mode it sits beside the
    /// `*.gaviero-workspace` file, usually outside every workspace folder.
    pub fn settings_dir(&self) -> Option<&Path> {
        self.settings_dir.as_deref()
    }

    /// Use `dir` as the user-wide skills folder instead of
    /// [`crate::skills::SkillCatalog::global_skills_dir`].
    pub fn with_skills_global_dir(mut self, dir: PathBuf) -> Self {
        self.skills_global_dir = Some(dir);
        self
    }

    /// Every existing folder `$name` skills are read from for a session over
    /// `workspace_root` ([`crate::skills::SkillCatalog::skill_roots`]), or
    /// nothing when this policy was not built by [`Self::resolve`]. After
    /// [`Self::freeze_skill_folders`], the folders found then.
    pub fn skill_folders(&self, workspace_root: &Path) -> Vec<PathBuf> {
        if let Some(folders) = &self.frozen_skill_folders {
            return folders.clone();
        }
        let Some(global) = self.skills_global_dir.as_deref() else {
            return Vec::new();
        };
        let workspace = crate::workspace::Workspace::single_folder(workspace_root.to_path_buf());
        crate::skills::SkillCatalog::skill_roots(&workspace, global, self.skill_extra_roots)
    }

    /// Look the skill folders up now and keep them, so a later change to the
    /// settings does not change what [`Self::skill_folders`] answers.
    pub(crate) fn freeze_skill_folders(mut self, workspace_root: &Path) -> Self {
        self.frozen_skill_folders = Some(self.skill_folders(workspace_root));
        self
    }

    /// `agent.permissions.read.deny` globs.
    pub fn read_deny(&self) -> &[String] {
        &self.read_deny
    }

    /// `agent.permissions.read.extraFolders` as absolute paths, unfiltered,
    /// followed by any `/add-dir` grants added with
    /// [`Self::with_session_read_folders`]. Sessions use
    /// [`crate::agent_guard::read_only_folders`], which keeps only existing
    /// folders outside the workspace.
    pub fn read_folders(&self) -> &[PathBuf] {
        &self.read_folders
    }

    /// `agent.permissions.sensitivePaths.allow` globs.
    pub fn allow_globs(&self) -> &[String] {
        &self.allow
    }

    /// Workspace root this policy was resolved for, when known.
    pub fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    /// `path` relative to [`Self::root`] (slash-separated) when it lies under
    /// it, else `path` itself. Scope entries (`scope { owned ["src/"] }`) and
    /// `sensitivePaths.allow` globs are workspace-relative, but some callers —
    /// the in-process tool agent — check the absolute path they confined.
    fn workspace_relative(&self, path: &Path) -> String {
        match self.root() {
            Some(root) => relative_slash(path, root),
            None => slash_path(path),
        }
    }

    /// Whether a workspace-relative `pattern` names `path`, given either
    /// relative or absolute — the same both-forms match [`Self::read_refusal`]
    /// applies to `sensitivePaths.allow`.
    fn matches_relative(&self, pattern: &str, path: &Path) -> bool {
        crate::path_pattern::matches(pattern, &path.to_string_lossy())
            || crate::path_pattern::matches(pattern, &self.workspace_relative(path))
    }

    /// `Some(reason)` when an agent must not read `path`.
    ///
    /// Order: the hard floor (never exemptable), then
    /// `agent.permissions.read.deny`, then the block-list plus the read-only
    /// additions (exemptable through `sensitivePaths.allow`).
    pub fn read_refusal(&self, path: &Path, workspace_root: &Path) -> Option<String> {
        if let Some(label) = read_floor_match(path) {
            return Some(format!(
                "{} is a protected credential/state file ({label}) and is never sent to agents",
                path.display()
            ));
        }
        let rel = relative_slash(path, workspace_root);
        if let Some(glob) = self
            .read_deny
            .iter()
            .find(|g| crate::path_pattern::matches(g, &rel))
        {
            return Some(format!(
                "{} matches {READ_DENY_SETTINGS_KEY} {glob:?}",
                path.display()
            ));
        }
        let entry = read_sensitive_match(path)?;
        if self.allows(path) || self.allows(Path::new(&rel)) {
            return None;
        }
        Some(format!(
            "{} is a sensitive file ({entry}); exempt it with {ALLOW_SETTINGS_KEY} in \
             .gaviero/settings.json",
            path.display()
        ))
    }

    /// Is `path` exempted by an explicit user pattern?
    pub fn allows(&self, path: &Path) -> bool {
        if self.allow.is_empty() {
            return false;
        }
        let normalized = slash_path(path);
        self.allow
            .iter()
            .any(|pattern| crate::path_pattern::matches(pattern, &normalized))
    }

    /// `Some(reason)` when `path` is on the block-list and not exempted.
    ///
    /// This is the whole decision — callers log the reason and drop the write.
    pub fn refusal(&self, path: &Path) -> Option<String> {
        let entry = sensitive_match(path)?;
        if self.allows(path) || self.allows(Path::new(&self.workspace_relative(path))) {
            return None;
        }
        Some(format!(
            "matches sensitive block-list entry '{entry}'; exempt it with \
             `{ALLOW_SETTINGS_KEY}` in .gaviero/settings.json if intended"
        ))
    }
}

/// Enforces read/write scope for a single agent.
pub struct ScopeEnforcer {
    scope: FileScope,
    sensitive: SensitivePolicy,
}

impl ScopeEnforcer {
    /// Enforcer with an absolute block-list (no workspace exemptions).
    pub fn new(scope: FileScope) -> Self {
        Self {
            scope,
            sensitive: SensitivePolicy::strict(),
        }
    }

    /// Enforcer honouring the workspace's `sensitivePaths.allow` exemptions.
    pub fn with_policy(scope: FileScope, sensitive: SensitivePolicy) -> Self {
        Self { scope, sensitive }
    }

    /// Check whether `path` may be written by this agent.
    ///
    /// Blocks if:
    /// - The path is on the sensitive block-list and not exempted by the
    ///   workspace policy — checked first, and independently of the scope.
    /// - The path is outside a *declared* `scope.owned_paths`.
    ///
    /// An empty `owned_paths` declares **no write restriction**, matching
    /// [`crate::write_gate::WriteGatePipeline::is_scope_allowed`]. See
    /// [`FileScope::is_owned`] for why membership and authorization read the
    /// empty list differently.
    pub fn check_write(&self, path: &Path) -> Result<(), ScopeViolation> {
        if let Some(reason) = self.sensitive.refusal(path) {
            return Err(ScopeViolation {
                path: path.to_path_buf(),
                reason,
            });
        }

        // Owned entries are workspace-relative; `path` may be absolute.
        if self.scope.owned_paths.is_empty()
            || self
                .scope
                .owned_paths
                .iter()
                .any(|owned| self.sensitive.matches_relative(owned, path))
        {
            return Ok(());
        }

        Err(ScopeViolation {
            path: path.to_path_buf(),
            reason: format!(
                "path is outside agent's owned scope {:?}",
                self.scope.owned_paths
            ),
        })
    }

    /// Check whether `path` may be read by this agent.
    ///
    /// Blocks hard-floor paths ([`read_floor_match`]) unconditionally. Any
    /// other refusal from [`SensitivePolicy::read_refusal`] (read denies, the
    /// block-list, the read-only additions) is lifted when the path is named
    /// in the agent's declared readable paths.
    pub fn check_read(&self, path: &Path) -> Result<(), ScopeViolation> {
        if let Some(label) = read_floor_match(path) {
            return Err(ScopeViolation {
                path: path.to_path_buf(),
                reason: format!("protected credential/state file ('{label}')"),
            });
        }
        let root = self.sensitive.root().unwrap_or(Path::new(""));
        let Some(entry) = self.sensitive.read_refusal(path, root) else {
            return Ok(());
        };

        // Allow if explicitly listed in owned_paths or read_only_paths
        // (workspace-relative entries; `path` may be absolute).
        let explicitly_allowed = self
            .scope
            .owned_paths
            .iter()
            .chain(self.scope.read_only_paths.iter())
            .any(|p| self.sensitive.matches_relative(p, path));

        if explicitly_allowed {
            return Ok(());
        }

        Err(ScopeViolation {
            path: path.to_path_buf(),
            reason: format!("not in declared scope: {entry}"),
        })
    }

    /// Returns `true` if `path` matches any entry on the block-list, ignoring
    /// workspace exemptions. Use [`SensitivePolicy::refusal`] for the decision.
    pub fn is_sensitive(path: &Path) -> bool {
        sensitive_match(path).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn make_enforcer(owned: &[&str]) -> ScopeEnforcer {
        ScopeEnforcer::new(scope_with(owned))
    }

    fn scope_with(owned: &[&str]) -> FileScope {
        FileScope {
            owned_paths: owned.iter().map(|s| s.to_string()).collect(),
            read_only_paths: vec![],
            interface_contracts: HashMap::new(),
        }
    }

    #[test]
    fn a_worktree_uses_the_scratch_folders_of_its_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let checkout = base.join("repo");
        std::fs::create_dir_all(checkout.join("app/.gaviero")).unwrap();
        let repo = git2::Repository::init(&checkout).unwrap();
        let who = git2::Signature::now("Test", "test@test.com").unwrap();
        let tree = repo.find_tree(repo.index().unwrap().write_tree().unwrap()).unwrap();
        repo.commit(Some("HEAD"), &who, &who, "first", &tree, &[]).unwrap();
        std::fs::create_dir(base.join("cache")).unwrap();
        let worktree = base.join("cache/agent");
        repo.worktree("agent", &worktree, None).unwrap();
        std::fs::create_dir(worktree.join("app")).unwrap();

        // `inside` is the user's own checkout, which the agent must not touch.
        let settings = serde_json::json!({"agent": {"permissions": {
            "scratchFolders": ["../../scratch", "inside"],
            "read": {"extraFolders": ["../../docs"]},
        }}});
        let path = checkout.join("app/.gaviero/settings.json");
        std::fs::write(path, settings.to_string()).unwrap();

        let policy = SensitivePolicy::resolve(&worktree.join("app"));
        assert_eq!(policy.scratch_folders(), [base.join("scratch")]);
        assert!(!policy.read_folders().contains(&base.join("docs")));
        assert_eq!(checkout_of_worktree(&checkout.join("app")), None);
        assert_eq!(checkout_of_worktree(&base), None);
    }

    #[test]
    fn write_within_scope_allowed() {
        let e = make_enforcer(&["src/"]);
        assert!(e.check_write(Path::new("src/main.rs")).is_ok());
    }

    #[test]
    fn write_outside_scope_blocked() {
        let e = make_enforcer(&["src/"]);
        assert!(e.check_write(Path::new("tests/foo.rs")).is_err());
    }

    #[test]
    fn write_to_env_blocked() {
        let e = make_enforcer(&["."]);
        assert!(e.check_write(Path::new(".env")).is_err());
    }

    #[test]
    fn write_to_nested_env_blocked() {
        let e = make_enforcer(&["."]);
        assert!(e.check_write(Path::new("config/.env.local")).is_err());
    }

    #[test]
    fn read_sensitive_not_in_scope_blocked() {
        let e = make_enforcer(&["src/"]);
        assert!(e.check_read(Path::new("id_rsa")).is_err());
    }

    #[test]
    fn empty_owned_scope_allows_all_non_sensitive() {
        let e = make_enforcer(&[]);
        assert!(e.check_write(Path::new("src/main.rs")).is_ok());
        assert!(e.check_write(Path::new(".env")).is_err());
    }

    // ── Block-list matching is per-component, not substring ─────────────

    #[test]
    fn source_file_named_after_a_blocked_entry_is_not_sensitive() {
        // `path_str.contains("credentials")` used to block all of these.
        assert!(!ScopeEnforcer::is_sensitive(Path::new(
            "src/credentials_test.rs"
        )));
        assert!(!ScopeEnforcer::is_sensitive(Path::new(
            "docs/credentials.md"
        )));
        assert!(!ScopeEnforcer::is_sensitive(Path::new(
            "src/env_loader/mod.rs"
        )));
        assert!(!ScopeEnforcer::is_sensitive(Path::new("src/secrets_ui.rs")));
    }

    #[test]
    fn credential_files_are_still_sensitive() {
        assert!(ScopeEnforcer::is_sensitive(Path::new(".aws/credentials")));
        assert!(ScopeEnforcer::is_sensitive(Path::new("credentials")));
        assert!(ScopeEnforcer::is_sensitive(Path::new("home/.netrc")));
        assert!(ScopeEnforcer::is_sensitive(Path::new("cfg/secrets.toml")));
    }

    #[test]
    fn windows_separators_match_directory_entries() {
        // `.ssh/` and `.aws/` never matched a `\`-separated path before.
        assert!(ScopeEnforcer::is_sensitive(Path::new(r".ssh\id_rsa")));
        assert!(ScopeEnforcer::is_sensitive(Path::new(
            r"C:\Users\dev\.aws\config"
        )));
        assert!(ScopeEnforcer::is_sensitive(Path::new(r"home\.ssh")));
    }

    #[test]
    fn block_list_is_case_insensitive() {
        assert!(ScopeEnforcer::is_sensitive(Path::new("ID_RSA")));
        assert!(ScopeEnforcer::is_sensitive(Path::new(".SSH/known_hosts")));
    }

    #[test]
    fn env_family_is_blocked_but_templates_are_not() {
        assert!(ScopeEnforcer::is_sensitive(Path::new(".env")));
        assert!(ScopeEnforcer::is_sensitive(Path::new(".env.production")));
        assert!(ScopeEnforcer::is_sensitive(Path::new(".env.staging")));
        assert!(ScopeEnforcer::is_sensitive(Path::new("app/.env.ci")));

        assert!(!ScopeEnforcer::is_sensitive(Path::new(".env.example")));
        assert!(!ScopeEnforcer::is_sensitive(Path::new(".env.sample")));
        assert!(!ScopeEnforcer::is_sensitive(Path::new(".env.template")));
    }

    // ── Workspace exemptions ────────────────────────────────────────────

    #[test]
    fn policy_exempts_matching_fixture_paths() {
        let policy = SensitivePolicy::new(vec!["tests/fixtures/**".into()]);
        assert!(
            policy
                .refusal(Path::new("tests/fixtures/secrets.toml"))
                .is_none()
        );
        assert!(policy.refusal(Path::new("config/secrets.toml")).is_some());
    }

    #[test]
    fn strict_policy_exempts_nothing() {
        let policy = SensitivePolicy::strict();
        assert!(
            policy
                .refusal(Path::new("tests/fixtures/secrets.toml"))
                .is_some()
        );
        assert!(policy.refusal(Path::new("src/main.rs")).is_none());
    }

    #[test]
    fn refusal_names_the_matched_entry_and_the_escape_hatch() {
        let reason = SensitivePolicy::strict()
            .refusal(Path::new("config/.env.local"))
            .unwrap();
        assert!(reason.contains(".env.*"), "reason was: {reason}");
        assert!(reason.contains(ALLOW_SETTINGS_KEY), "reason was: {reason}");
    }

    #[test]
    fn enforcer_with_policy_allows_exempted_write_and_read() {
        let policy = SensitivePolicy::new(vec!["tests/fixtures/**".into()]);
        let e = ScopeEnforcer::with_policy(scope_with(&["."]), policy);
        assert!(
            e.check_write(Path::new("tests/fixtures/secrets.json"))
                .is_ok()
        );
        assert!(
            e.check_read(Path::new("tests/fixtures/secrets.json"))
                .is_ok()
        );
        assert!(e.check_write(Path::new(".env")).is_err());
    }

    /// Scope entries and `sensitivePaths.allow` globs are workspace-relative;
    /// a caller passing the absolute path (the in-process tool agent, after
    /// `confine`) must get the same answers as one passing the relative path.
    #[test]
    fn workspace_relative_entries_match_absolute_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let policy = SensitivePolicy::resolve(root);
        let scope = FileScope {
            owned_paths: vec!["calc.py".into(), "src/".into()],
            read_only_paths: vec!["config/.env.local".into()],
            ..FileScope::default()
        };
        let e = ScopeEnforcer::with_policy(scope, policy);
        for rel in ["calc.py", "src/a/b.rs"] {
            assert!(e.check_write(Path::new(rel)).is_ok(), "{rel}");
            assert!(e.check_write(&root.join(rel)).is_ok(), "absolute {rel}");
        }
        for rel in ["other.py", "srcx/a.rs", "lib/calc.py"] {
            assert!(e.check_write(Path::new(rel)).is_err(), "{rel}");
            assert!(e.check_write(&root.join(rel)).is_err(), "absolute {rel}");
        }
        // A sensitive file named in the read-only scope is readable either way.
        assert!(e.check_read(Path::new("config/.env.local")).is_ok());
        assert!(e.check_read(&root.join("config/.env.local")).is_ok());
        assert!(e.check_read(&root.join(".env.local")).is_err());
        // Outside the root, nothing is relativized, so nothing is widened.
        let outside = root.parent().unwrap().join("calc.py");
        assert!(e.check_write(&outside).is_err());
    }

    #[test]
    fn resolve_reads_allow_list_from_settings_json() {
        let dir = tempfile::tempdir().unwrap();
        let gaviero = dir.path().join(".gaviero");
        std::fs::create_dir_all(&gaviero).unwrap();
        std::fs::write(
            gaviero.join("settings.json"),
            r#"{
              "agent": {
                "permissions": {
                  "sensitivePaths": { "allow": ["tests/fixtures/**", "  "] }
                }
              }
            }"#,
        )
        .unwrap();

        let policy = SensitivePolicy::resolve(dir.path());
        assert!(policy.allows(Path::new("tests/fixtures/.env")));
        assert!(!policy.allows(Path::new(".env")));
    }

    // ── Read policy ─────────────────────────────────────────────────────

    fn permissive() -> SensitivePolicy {
        SensitivePolicy::new(vec!["**".into()])
    }

    #[test]
    fn home_floor_is_refused_even_when_everything_is_exempted() {
        let home = dirs::home_dir().expect("home dir");
        let root = Path::new("/w");
        for tail in [
            ".claude/.credentials.json",
            ".codex/auth.json",
            ".gaviero/remote/token",
            ".gaviero/secrets.toml",
        ] {
            let path = home.join(tail);
            assert!(read_floor_match(&path).is_some(), "{tail} not on the floor");
            assert!(permissive().read_refusal(&path, root).is_some(), "{tail} exempted");
        }
    }

    #[test]
    fn gaviero_state_floor_is_refused_even_when_everything_is_exempted() {
        let root = Path::new("/w");
        for tail in [
            ".gaviero/mcp-http-token",
            ".gaviero/history/turns.ndjson",
            ".gaviero/turns/blob",
            ".gaviero/remote/tls/key",
            ".gaviero/egress/claude-bodies/x.request.json",
            ".gaviero/mcp_calls.ndjson",
            ".gaviero/memory.db-wal",
            ".gaviero/memory.db.bak-v10",
            ".gaviero/code_graph.db",
        ] {
            let path = root.join(tail);
            assert!(read_floor_match(&path).is_some(), "{tail} not on the floor");
            assert!(permissive().read_refusal(&path, root).is_some(), "{tail} exempted");
            let e = ScopeEnforcer::with_policy(scope_with(&["."]), permissive());
            assert!(e.check_read(&path).is_err(), "{tail} readable via scope");
        }
    }

    #[test]
    fn gaviero_settings_skills_and_tmp_stay_readable() {
        let root = Path::new("/w");
        let strict = SensitivePolicy::strict();
        for tail in [
            ".gaviero/settings.json",
            ".gaviero/tmp/prompt-x.md",
            ".gaviero/skills/deep-research/SKILL.md",
            ".gaviero/MEMORY.md",
        ] {
            let path = root.join(tail);
            assert!(read_floor_match(&path).is_none(), "{tail} on the floor");
            assert!(strict.read_refusal(&path, root).is_none(), "{tail} refused");
        }
    }

    #[test]
    fn pem_and_key_files_are_refused_but_public_keys_are_not() {
        let root = Path::new("/w");
        let strict = SensitivePolicy::strict();
        assert!(strict.read_refusal(&root.join("certs/server.pem"), root).is_some());
        assert!(strict.read_refusal(&root.join("tls/Server.KEY"), root).is_some());
        assert!(strict.read_refusal(&root.join("home/.ssh2/id_ed25519.pub"), root).is_none());
        assert!(strict.read_refusal(&root.join(".npmrc"), root).is_some());
    }

    #[test]
    fn docker_and_kube_configs_are_refused_but_other_configs_are_not() {
        let root = Path::new("/w");
        let strict = SensitivePolicy::strict();
        assert!(strict.read_refusal(&root.join(".docker/config.json"), root).is_some());
        assert!(strict.read_refusal(&root.join(".kube/config"), root).is_some());
        assert!(strict.read_refusal(&root.join("src/config.json"), root).is_none());
    }

    #[test]
    fn read_deny_glob_refuses_matching_paths() {
        let root = Path::new("/w");
        let policy = SensitivePolicy::strict().with_read_deny(vec!["secrets/**".into()]);
        let reason = policy.read_refusal(&root.join("secrets/a.txt"), root).unwrap();
        assert!(reason.contains(READ_DENY_SETTINGS_KEY), "reason was: {reason}");
        assert!(policy.read_refusal(&root.join("src/a.txt"), root).is_none());
    }

    #[test]
    fn resolve_reads_read_deny_from_settings_json() {
        let dir = tempfile::tempdir().unwrap();
        let gaviero = dir.path().join(".gaviero");
        std::fs::create_dir_all(&gaviero).unwrap();
        std::fs::write(
            gaviero.join("settings.json"),
            r#"{"agent":{"permissions":{"read":{"deny":["private/**"]}}}}"#,
        )
        .unwrap();
        let policy = SensitivePolicy::resolve(dir.path());
        assert_eq!(policy.read_deny(), ["private/**".to_string()]);
        assert_eq!(policy.root(), Some(dir.path()));
        let e = ScopeEnforcer::with_policy(scope_with(&[]), policy);
        assert!(e.check_read(&dir.path().join("private/x.md")).is_err());
    }

    #[test]
    fn resolve_layers_the_repo_settings_over_the_workspace_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let root = crate::util::fs::simplify_path(&root);
        let member = root.join("app");
        std::fs::create_dir_all(member.join(".gaviero")).unwrap();
        std::fs::create_dir_all(root.join(".gaviero")).unwrap();
        std::fs::write(
            root.join("ws.gaviero-workspace"),
            serde_json::json!({"folders": [{"path": member}]}).to_string(),
        )
        .unwrap();
        std::fs::write(
            root.join(".gaviero/settings.json"),
            r#"{"agent":{"permissions":{"read":{"deny":["root-only/**"],
                "extraFolders":["docs"]}}}}"#,
        )
        .unwrap();
        std::fs::write(
            member.join(".gaviero/settings.json"),
            r#"{"agent":{"permissions":{"read":{"deny":["member-only/**"]}}}}"#,
        )
        .unwrap();
        let policy = SensitivePolicy::resolve(&member);
        // The repo layer overrides the workspace layer key by key.
        assert_eq!(policy.read_deny(), ["member-only/**".to_string()]);
        assert_eq!(policy.root(), Some(member.as_path()));
        assert_eq!(policy.settings_dir(), Some(root.join(".gaviero").as_path()));
        // extraFolders are relative to the folder holding the `.gaviero/`
        // that set them.
        assert_eq!(policy.read_folders(), [root.join("docs")]);
    }

    #[test]
    fn resolve_drops_widening_keys_when_a_layer_is_broken() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::util::fs::simplify_path(&dir.path().canonicalize().unwrap());
        let member = root.join("app");
        std::fs::create_dir_all(member.join(".gaviero")).unwrap();
        std::fs::create_dir_all(root.join(".gaviero")).unwrap();
        std::fs::write(
            root.join("ws.gaviero-workspace"),
            serde_json::json!({"folders": [{"path": member}]}).to_string(),
        )
        .unwrap();
        std::fs::write(
            root.join(".gaviero/settings.json"),
            r#"{"agent":{"permissions":{"read":{"deny":["private/**"]},
                "sensitivePaths":{"allow":["**"]}}}}"#,
        )
        .unwrap();
        std::fs::write(member.join(".gaviero/settings.json"), "{ broken").unwrap();
        let policy = SensitivePolicy::resolve(&member);
        assert_eq!(policy.read_deny(), ["private/**".to_string()]);
        assert!(policy.allow_globs().is_empty());
    }

    #[test]
    fn resolve_keeps_the_settings_dir_of_an_unparseable_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".gaviero")).unwrap();
        std::fs::write(dir.path().join(".gaviero/settings.json"), "{ broken").unwrap();
        let policy = SensitivePolicy::resolve(dir.path());
        assert!(policy.read_deny().is_empty());
        assert_eq!(
            policy.settings_dir(),
            Some(dir.path().join(".gaviero").as_path())
        );
        assert!(SensitivePolicy::resolve(&dir.path().join("none")).settings_dir().is_none());
    }

    #[test]
    fn session_read_folders_extend_read_folders() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".gaviero")).unwrap();
        std::fs::write(dir.path().join(".gaviero/settings.json"), "{}").unwrap();
        let grant = dir.path().join("..").join("docs");
        let policy = SensitivePolicy::resolve(dir.path())
            .with_session_read_folders(std::slice::from_ref(&grant));
        assert!(policy.read_folders().contains(&grant));
    }

    #[test]
    fn session_read_folders_survive_broken_settings() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".gaviero")).unwrap();
        std::fs::write(dir.path().join(".gaviero/settings.json"), "{ not json").unwrap();
        let grant = PathBuf::from("/srv/docs");
        assert!(SensitivePolicy::resolve(dir.path()).read_folders().is_empty());
        let policy = SensitivePolicy::resolve(dir.path())
            .with_session_read_folders(std::slice::from_ref(&grant));
        assert_eq!(policy.read_folders(), [grant]);
    }

    #[test]
    fn allow_exempts_env_family_but_never_the_floor() {
        let root = Path::new("/w");
        let policy = SensitivePolicy::new(vec![".env.local".into()]);
        assert!(policy.read_refusal(&root.join(".env.local"), root).is_none());
        let home = dirs::home_dir().expect("home dir");
        let policy = SensitivePolicy::new(vec!["**".into()]);
        assert!(policy.read_refusal(&home.join(".codex/auth.json"), root).is_some());
    }

    #[test]
    fn check_write_is_unchanged_for_read_only_additions() {
        let e = make_enforcer(&[]);
        assert!(e.check_write(Path::new("certs/server.pem")).is_ok());
        assert!(e.check_write(Path::new(".docker/config.json")).is_ok());
        assert!(e.check_write(Path::new(".env")).is_err());
    }

    #[test]
    fn resolve_without_settings_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let policy = SensitivePolicy::resolve(dir.path());
        assert!(policy.refusal(Path::new(".env")).is_some());
    }
}
