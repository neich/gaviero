//! Tool registry + executors for the in-process agent loop
//! (DeepSeek plan Units 6–7).
//!
//! Tools mirror Claude Code's schema (names + argument keys) so the chat
//! "Using X…" summaries and the system prompt reuse with zero new code. PR-3
//! ships read-only fs tools; PR-4: `Write`/`Edit`/`MultiEdit`; PR-5: `Bash` +
//! [`crate::agent_session::tool_agent::policy::ToolPolicy`]; PR-7: the gaviero
//! MCP retrieval tools via [`mcp`].

pub mod agent;
pub mod ask;
pub mod background;
pub mod bash;
pub mod context7;
pub mod glob;
pub mod grep;
pub mod mcp;
pub mod read;
pub mod remote_mcp;
pub mod web_fetch;
pub mod web_search;
pub mod write;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::sync::Mutex;

use anyhow::{Result, anyhow};
use serde_json::Value;

use self::background::BackgroundCommands;
use crate::agent_session::tool_agent::policy::ToolPolicy;
use crate::agent_session::tool_agent::snapshot::TurnSnapshot;
use crate::mcp::server::GavieroMcpServer;
use crate::observer::AcpObserver;
use crate::scope_enforcer::{ScopeEnforcer, SensitivePolicy};
use crate::types::FileScope;
use crate::write_claims::ClaimWriter;

/// Result of running a tool. `content` is fed back to the model as the `tool`
/// message; `is_error` is advisory (logging / future telemetry).
pub struct ToolOutcome {
    pub content: String,
    pub is_error: bool,
    /// What the call itself cost; the loop adds it to the turn's.
    pub cost_usd: f64,
}

impl ToolOutcome {
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
            cost_usd: 0.0,
        }
    }

    pub fn error(msg: impl Into<String>) -> Self {
        Self {
            content: format!("Error: {}", msg.into()),
            is_error: true,
            cost_usd: 0.0,
        }
    }
}

/// Execution context shared by all tools for one turn.
#[derive(Clone)]
pub struct ToolCtx {
    pub workspace_root: PathBuf,
    pub additional_roots: Vec<PathBuf>,
    /// Active file scope. Default (empty) = no restriction (chat). Swarm passes
    /// the work unit's `owned_paths` in Phase 6.
    pub scope: FileScope,
    /// Per-turn snapshot for Option-B writes. `None` for read-only tool sets.
    pub snapshot: Option<Arc<Mutex<TurnSnapshot>>>,
    /// Bash permission policy (allowlist / denylist / timeout).
    pub policy: ToolPolicy,
    /// Per-turn `/autoapprove` — bypasses Bash permission prompts (not denylist).
    pub auto_approve: bool,
    /// Observer for the questions of `Bash` and `AskUserQuestion`. `None` when
    /// nobody can answer (swarm): `Bash` then refuses what it would ask about.
    pub observer: Option<Arc<dyn AcpObserver>>,
    /// The workspace's `agent.permissions.sensitivePaths.allow` exemptions
    /// ([`SensitivePolicy::resolve`]); the default exempts nothing.
    pub sensitive: SensitivePolicy,
    /// The writer this agent's file changes belong to. It traces the commands
    /// the tools start, and keeps what was in a file before a tool writes it.
    pub claims: Option<Arc<ClaimWriter>>,
    /// What `Bash` started with `run_in_background`. Whoever makes the context
    /// calls [`BackgroundCommands::stop_all`] when the turn is over.
    pub background: Arc<BackgroundCommands>,
}

impl ToolCtx {
    /// Resolve + confine a path argument to the writable roots: the
    /// workspace roots plus `agent.permissions.scratchFolders`.
    pub fn confine(&self, arg: &str) -> Result<PathBuf> {
        let mut roots = self.additional_roots.clone();
        roots.extend(self.scratch_folders());
        confine(arg, &self.workspace_root, &roots)
    }

    /// [`Self::confine`] for the read-only tools: the writable roots plus
    /// `agent.permissions.read.extraFolders`. Writes keep using `confine`.
    pub fn confine_read(&self, arg: &str) -> Result<PathBuf> {
        let mut roots = self.additional_roots.clone();
        roots.extend(self.scratch_folders());
        roots.extend(crate::agent_guard::read_only_folders(
            &self.sensitive,
            &self.workspace_root,
            &self.additional_roots,
        ));
        confine(arg, &self.workspace_root, &roots)
    }

    /// `agent.permissions.scratchFolders` ([`crate::agent_guard::scratch_folders`]).
    fn scratch_folders(&self) -> Vec<PathBuf> {
        crate::agent_guard::scratch_folders(
            &self.sensitive,
            &self.workspace_root,
            &self.additional_roots,
        )
    }

    /// The scope + sensitive-path enforcer every fs tool checks against.
    pub fn enforcer(&self) -> ScopeEnforcer {
        ScopeEnforcer::with_policy(self.scope.clone(), self.sensitive.clone())
    }

    /// Sensitive-file read check (reuses [`ScopeEnforcer::check_read`]).
    pub fn check_read(&self, path: &Path) -> Result<()> {
        self.enforcer()
            .check_read(path)
            .map_err(|v| anyhow!(v.to_string()))
    }

    /// Write-scope check (reuses [`ScopeEnforcer::check_write`]).
    pub fn check_write(&self, path: &Path) -> Result<()> {
        self.enforcer()
            .check_write(path)
            .map_err(|v| anyhow!(v.to_string()))
    }
}

/// A model-callable tool.
#[async_trait::async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    /// OpenAI function-tool schema: `{ "type": "function", "function": { … } }`.
    fn schema(&self) -> Value;
    /// [`Self::schema`] for a turn, where it names what the settings say.
    fn schema_in(&self, _ctx: &ToolCtx) -> Value {
        self.schema()
    }
    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOutcome;
}

/// The `agent.availableTools` names [`ToolRegistry::from_names`] turns into
/// in-process tools.
pub const REGISTRY_TOOLS: [&str; 8] =
    ["Read", "Glob", "Grep", "Write", "Edit", "MultiEdit", "Bash", "WebFetch"];

/// `agent.availableTools` entries the in-process loop serves through some
/// other channel than the registry, if at all: the ask tool rides the prompt
/// channel, `WebSearch` needs an address ([`ToolRegistry::extend_web_search`]),
/// `Agent` is built for each turn ([`agent::AgentTool`]), `BashOutput` and
/// `KillShell` come with `Bash` whether they are named or not, and
/// `mcp__<server>` names belong to the MCP adapters.
pub(crate) fn served_outside_registry(name: &str) -> bool {
    matches!(name, "WebSearch" | "Agent" | "BashOutput" | "KillShell")
        || name == ask::AskQuestionTool.name()
        || name.starts_with("mcp__")
}

/// Holds the active tool set and emits the `tools` array sent to the API.
/// A clone shares the tools.
#[derive(Default, Clone)]
pub struct ToolRegistry {
    tools: Vec<Arc<dyn Tool>>,
}

impl ToolRegistry {
    pub fn new(tools: Vec<Box<dyn Tool>>) -> Self {
        Self {
            tools: tools.into_iter().map(Arc::from).collect(),
        }
    }

    /// The default read-only filesystem tool set (PR-3).
    pub fn read_only_fs() -> Self {
        Self::new(vec![
            Box::new(read::ReadTool),
            Box::new(grep::GrepTool),
            Box::new(glob::GlobTool),
        ])
    }

    /// Full chat tool set: filesystem read/write + `Bash` (PR-5).
    pub fn full_chat() -> Self {
        Self::new(vec![
            Box::new(read::ReadTool),
            Box::new(grep::GrepTool),
            Box::new(glob::GlobTool),
            Box::new(write::WriteTool),
            Box::new(write::EditTool),
            Box::new(write::MultiEditTool),
            Box::new(bash::BashTool),
            Box::new(background::BashOutputTool),
            Box::new(background::KillShellTool),
        ])
    }

    /// Build a registry from an allow-list of tool names (swarm `allowed_tools`).
    ///
    /// Names in [`REGISTRY_TOOLS`] become tools. `AskUserQuestion` and
    /// `mcp__*` entries are skipped quietly: the loop reaches them through the
    /// prompt channel and the MCP adapters, never through this list. Anything
    /// else has no in-process implementation; it is warned here and disclosed
    /// to the user by [`super::tool_agent_disclosure`].
    pub fn from_names(names: &[String]) -> Self {
        let mut tools: Vec<Box<dyn Tool>> = Vec::new();
        for name in names {
            match name.as_str() {
                "Read" => tools.push(Box::new(read::ReadTool)),
                "Glob" => tools.push(Box::new(glob::GlobTool)),
                "Grep" => tools.push(Box::new(grep::GrepTool)),
                "Write" => tools.push(Box::new(write::WriteTool)),
                "Edit" => tools.push(Box::new(write::EditTool)),
                "MultiEdit" => tools.push(Box::new(write::MultiEditTool)),
                "Bash" => {
                    tools.push(Box::new(bash::BashTool));
                    tools.push(Box::new(background::BashOutputTool));
                    tools.push(Box::new(background::KillShellTool));
                }
                "WebFetch" => tools.push(Box::new(web_fetch::WebFetchTool::default())),
                other if served_outside_registry(other) => {
                    tracing::debug!("tool '{other}' is not a registry tool; served elsewhere");
                }
                other => tracing::warn!("no in-process tool named '{other}', skipping"),
            }
        }
        Self::new(tools)
    }

    /// Append `WebSearch` when the tool list `names` has it and the user set
    /// the address of a search server.
    pub fn extend_web_search(&mut self, names: &[String], policy: &ToolPolicy) {
        if let Some(base) = &policy.searxng_url
            && names.iter().any(|name| name == "WebSearch")
        {
            self.tools.push(Arc::new(web_search::WebSearchTool::new(base)));
        }
    }

    /// Append the gaviero MCP retrieval tools held by `server`, returning the
    /// names actually added.
    ///
    /// Visibility is the *server's* to decide, not the caller's. The server the
    /// host builds has already had `with_permissions` and `with_exposed_tools`
    /// applied, and [`GavieroMcpServer::in_process_tool_specs`] returns only what
    /// survives both.
    ///
    /// This used to take an extra `allow: Option<&[String]>` allow-list, and the
    /// chat path passed `agent.availableTools` for it — a list of Claude-shaped
    /// *filesystem* tool names (`Read`, `Glob`, `Grep`, …). No MCP tool is named
    /// `Read`, so every retrieval tool failed that filter and the in-process
    /// providers reached the filesystem but never memory. The list was removed
    /// rather than corrected: any caller-side filter built from
    /// `agent.availableTools` subtracts the whole retrieval set by construction.
    /// To hide a retrieval tool, use `mcp.gavieroServer.exposedTools` or
    /// `mcp.permissions` — those apply to every provider alike.
    ///
    /// Returning the added names (rather than having the caller re-derive them
    /// from the server) is what keeps the system prompt's pull stanza honest: the
    /// prompt can only ever name tools this session really holds.
    pub fn extend_mcp(&mut self, server: &Arc<GavieroMcpServer>) -> Vec<String> {
        let mut added = Vec::new();
        for spec in server.in_process_tool_specs() {
            added.push(spec.name.clone());
            self.tools
                .push(Arc::new(mcp::McpTool::new(Arc::clone(server), spec)));
        }
        added
    }

    /// Append the context7 documentation tools, returning the names added.
    ///
    /// context7 is a *foreign* server, so unlike [`Self::extend_mcp`] there is no
    /// in-tree `GavieroMcpServer` to advertise it — the native tools in
    /// [`context7`] speak its REST API directly. Visibility is decided by the
    /// caller (provider row + `mcp.context7.enabled` + `mcp.permissions`), and
    /// this method is only reached when all three allow it.
    pub fn extend_context7(&mut self, base_url: &str) -> Vec<String> {
        self.extend_remote(context7::tools(base_url));
        context7::tool_names()
    }

    /// Append the `AskUserQuestion` tool, returning the names added.
    ///
    /// Mirrors Claude's `ensure_ask_user_question` injection rather than
    /// [`Self::from_names`]: the name is not a member of
    /// `agent.availableTools`, it is what a provider *gains* by having a
    /// multi-choice prompt channel. The caller gates on
    /// [`PromptKind::MultiChoice`](crate::context_planner::types::PromptKind),
    /// so a provider whose row declares no such channel never holds the tool —
    /// registering it off anything else would let the tool outlive the
    /// capability it depends on.
    pub fn extend_ask(&mut self) -> Vec<String> {
        self.tools.push(Arc::new(ask::AskQuestionTool));
        vec![ask::AskQuestionTool.name().to_string()]
    }

    /// Append the tools of the session's connected `mcp.extraServers`
    /// ([`remote_mcp::tools_for`]), returning the names added. Called once,
    /// after every other tool, so the earlier entries of the `tools` array —
    /// and with them DeepSeek's prefix cache — stay byte-stable.
    pub fn extend_remote(&mut self, tools: Vec<Box<dyn Tool>>) -> Vec<String> {
        let names = tools.iter().map(|t| t.name().to_string()).collect();
        self.tools.extend(tools.into_iter().map(Arc::from));
        names
    }

    /// Append one tool.
    pub fn push(&mut self, tool: impl Tool + 'static) {
        self.tools.push(Arc::new(tool));
    }

    /// The same tools without those whose name is `hidden`.
    pub fn without(&self, hidden: impl Fn(&str) -> bool) -> Self {
        let mut tools = self.tools.clone();
        tools.retain(|tool| !hidden(tool.name()));
        Self { tools }
    }

    pub fn schemas(&self, ctx: &ToolCtx) -> Vec<Value> {
        self.tools.iter().map(|t| t.schema_in(ctx)).collect()
    }

    pub fn get(&self, name: &str) -> Option<&dyn Tool> {
        self.tools
            .iter()
            .find(|t| t.name() == name)
            .map(|b| b.as_ref())
    }

    /// Every tool name in the set, in `tools`-array order.
    pub fn names(&self) -> Vec<&str> {
        self.tools.iter().map(|t| t.name()).collect()
    }
}

/// Lexically normalize + confine `arg` to the given roots. Rejects paths that
/// escape every root (absolute paths outside, `..` traversal). Filesystem is
/// not touched, so this works for not-yet-existing paths (Glob/Write).
pub fn confine(arg: &str, workspace_root: &Path, additional_roots: &[PathBuf]) -> Result<PathBuf> {
    let raw = Path::new(arg);
    let abs = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        workspace_root.join(raw)
    };
    let norm = normalize_lexically(&abs);

    let mut roots = vec![normalize_lexically(workspace_root)];
    roots.extend(additional_roots.iter().map(|r| normalize_lexically(r)));

    if roots.iter().any(|r| norm.starts_with(r)) {
        Ok(norm)
    } else {
        Err(anyhow!("path '{}' escapes the workspace", arg))
    }
}

/// Resolve `.` and `..` components without touching the filesystem.
pub(crate) fn normalize_lexically(p: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Directories the read-only tools never descend into.
pub(crate) fn is_ignored_dir(entry: &walkdir::DirEntry) -> bool {
    entry.file_type().is_dir()
        && matches!(
            entry.file_name().to_str(),
            Some(".git" | "target" | "node_modules" | ".gaviero")
        )
}

/// Compile a glob (`*`, `**`, `?`) into an anchored regex over a forward-slash
/// path. `*` does not cross `/`; `**` does. Offline stand-in for the `globset`
/// crate (not in the lockfile); gitignore-aware matching via `ignore` is a
/// follow-up.
pub(crate) fn glob_to_regex(glob: &str) -> std::result::Result<regex::Regex, String> {
    let chars: Vec<char> = glob.chars().collect();
    let mut re = String::from("^");
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' => {
                if i + 1 < chars.len() && chars[i + 1] == '*' {
                    re.push_str(".*");
                    i += 1;
                    // Swallow a trailing slash so `**/x` also matches `x`.
                    if i + 1 < chars.len() && chars[i + 1] == '/' {
                        i += 1;
                    }
                } else {
                    re.push_str("[^/]*");
                }
            }
            '?' => re.push_str("[^/]"),
            c @ ('.' | '+' | '(' | ')' | '|' | '^' | '$' | '{' | '}' | '[' | ']' | '\\') => {
                re.push('\\');
                re.push(c);
            }
            c => re.push(c),
        }
        i += 1;
    }
    re.push('$');
    regex::Regex::new(&re).map_err(|e| format!("invalid glob '{glob}': {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confine_allows_within_root() {
        let root = Path::new("/ws");
        let p = confine("src/main.rs", root, &[]).unwrap();
        assert_eq!(p, Path::new("/ws/src/main.rs"));
    }

    #[test]
    fn confine_rejects_parent_escape() {
        let root = Path::new("/ws");
        assert!(confine("../etc/passwd", root, &[]).is_err());
        assert!(confine("/etc/passwd", root, &[]).is_err());
    }

    #[test]
    fn confine_allows_additional_root() {
        let root = Path::new("/ws");
        let extra = vec![PathBuf::from("/other")];
        let p = confine("/other/lib.rs", root, &extra).unwrap();
        assert_eq!(p, Path::new("/other/lib.rs"));
    }

    #[test]
    fn glob_double_star_crosses_slashes() {
        let re = glob_to_regex("**/*.rs").unwrap();
        assert!(re.is_match("src/a.rs"));
        assert!(re.is_match("a.rs"));
        assert!(!re.is_match("a.txt"));
    }

    #[test]
    fn glob_single_star_does_not_cross_slash() {
        let re = glob_to_regex("*.rs").unwrap();
        assert!(re.is_match("a.rs"));
        assert!(!re.is_match("src/a.rs"));
    }

    /// A server carrying `permissions`/`exposedTools` exactly as the host builds
    /// it — the same object the TUI chat path hands to `deepseek:` / `ollama:`.
    /// `exposed` of `None` means no `exposedTools` restriction.
    fn retrieval_server(exposed: Option<Vec<String>>) -> Arc<GavieroMcpServer> {
        use crate::memory::embedder::{Embedder, NullEmbedder};
        use crate::memory::stores::MemoryStores;
        let embedder = Arc::new(NullEmbedder::new(8)) as Arc<dyn Embedder>;
        let stores = MemoryStores::for_tests_in_memory(embedder).unwrap();
        let server = GavieroMcpServer::with_defaults(stores, PathBuf::from("/ws"));
        let server = match exposed {
            Some(tools) => server.with_exposed_tools(tools),
            None => server,
        };
        Arc::new(server)
    }

    /// The in-process session builds its registry in exactly two steps:
    /// `from_names(surface.available())` then `extend_mcp(server)`. The fs
    /// surface list is Claude-shaped and can never contain an MCP tool name, so
    /// deriving MCP visibility from it subtracts the whole retrieval set — which
    /// is what the removed `allow` parameter did. This pins the two-step shape
    /// against the real chat-path list, so the regression cannot return silently.
    #[test]
    fn session_registry_keeps_memory_alongside_the_fs_surface() {
        let server = retrieval_server(None);
        let surface: Vec<String> = crate::acp::session::DEFAULT_AVAILABLE_TOOLS
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert!(
            !surface.iter().any(|n| n == "memory_search"),
            "precondition: the fs surface names no MCP tool, got {surface:?}"
        );

        let mut reg = ToolRegistry::from_names(&surface);
        let added = reg.extend_mcp(&server);

        assert!(
            added.iter().any(|n| n == "memory_search"),
            "in-process provider was given no memory tools: added {added:?}"
        );
        assert!(
            reg.names().contains(&"memory_search"),
            "memory_search was returned as added but is not dispatchable"
        );
        assert!(
            reg.names().contains(&"Read"),
            "dropping the allow-list must not cost the fs surface"
        );
    }

    /// Without an address there is nothing to search with, so the model must
    /// not be offered the tool.
    #[test]
    fn web_search_needs_its_name_and_an_address() {
        let with_address = ToolPolicy {
            searxng_url: Some(Arc::new("http://127.0.0.1:8888".to_string())),
            ..ToolPolicy::default()
        };
        let named = ["Read".to_string(), "WebSearch".to_string()];
        for (names, policy, offered) in [
            (&named[..], &with_address, vec!["Read", "WebSearch"]),
            (&named[..], &ToolPolicy::default(), vec!["Read"]),
            (&named[..1], &with_address, vec!["Read"]),
        ] {
            let mut reg = ToolRegistry::from_names(names);
            reg.extend_web_search(names, policy);
            assert_eq!(reg.names(), offered);
        }
    }

    /// Removing the caller-side filter must not over-expose: the server's own
    /// `exposedTools` is now the only lever, and it still withholds.
    #[test]
    fn retrieval_visibility_is_still_decided_by_the_server() {
        let server = retrieval_server(Some(vec!["memory_search".to_string()]));
        let mut reg = ToolRegistry::new(Vec::new());
        let added = reg.extend_mcp(&server);

        assert!(
            added.iter().any(|n| n == "memory_search"),
            "the exposed tool was withheld: {added:?}"
        );
        assert!(
            !added.iter().any(|n| n == "repo_outline"),
            "a tool outside exposedTools leaked: {added:?}"
        );
    }
}
