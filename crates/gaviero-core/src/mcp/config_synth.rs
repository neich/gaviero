//! Per-backend MCP config synthesis (Tier A / A5).
//!
//! At subprocess spawn time, Gaviero writes a backend-appropriate MCP
//! config pointing at the `gaviero-mcp-shim` binary + the workspace's
//! socket path. The shim forwards stdio↔socket so the subprocess
//! agent sees a standard stdio MCP server.
//!
//! Config placement (plan §A5):
//!
//! * **Claude Code** — `<worktree>/.mcp.json`; Claude picks it up
//!   automatically when the CLI is invoked with `--mcp-config` or with
//!   the default project-level discovery.
//! * **Codex** — `<worktree>/.codex/config.toml`; Codex reads it when
//!   the worktree is a trusted project. First-time use requires user
//!   consent (shown in the TUI via [`TrustConsent`]).
//! * **Cursor** — `<worktree>/.cursor/mcp.json`; same JSON schema as
//!   Claude's `.mcp.json` (`{"mcpServers":{...}}`). Cursor's CLI picks
//!   it up automatically when the worktree is the cwd; no trust gate.
//!
//! All configs are per-worktree, not per-user, so swarm worktrees
//! get isolated MCP wiring that cleans up with the worktree itself.
//!
//! `.gaviero/settings.json` is the only source of MCP servers. The synth
//! replaces each file's server list rather than merging into it, and the
//! spawn sites shut out what the vendors would load on their own: Claude
//! runs with `--strict-mcp-config` (no user/local/plugin servers, no
//! claude.ai connectors), Codex gets [`codex_unmanaged_mcp_overrides`], and
//! Cursor's user-level servers are denied in `.cursor/cli.json`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::agent_session::tool_agent::policy::ToolPolicy;
use crate::agent_session::tool_surface::AgentToolSurface;
use crate::context_planner::types::McpCapabilities;

/// Trusted-projects consent state for Codex (plan §A5: "one-time user
/// consent dialog"). TUI-layer opens a prompt; the `Workspace`
/// persists the answer in `settings.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum TrustConsent {
    /// Consent not yet requested.
    #[default]
    Unknown,
    /// User accepted: Codex may receive `.codex/config.toml`.
    Granted,
    /// User declined: Codex runs without MCP, falls back to prompt-
    /// time injection only.
    Denied,
}

/// How a vendor is told to reach the gaviero MCP server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum McpTransportKind {
    #[default]
    Stdio,
    Http,
}

impl McpTransportKind {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "http" => Self::Http,
            _ => Self::Stdio,
        }
    }
}

/// Default transport plus per-vendor overrides (`transportByProvider`).
#[derive(Debug, Clone, Default)]
pub struct McpTransportChoice {
    pub default: McpTransportKind,
    pub per_vendor: HashMap<String, McpTransportKind>,
}

impl McpTransportChoice {
    pub fn for_vendor(&self, vendor: &str) -> McpTransportKind {
        self.per_vendor.get(vendor).copied().unwrap_or(self.default)
    }
}

/// Loopback HTTP coordinates filled after the listener binds.
#[derive(Debug, Clone)]
pub struct HttpSynthEndpoint {
    pub url: String,
    pub token: String,
    pub token_path: PathBuf,
}

/// Context7 MCP server defaults (Upstash hosted docs lookup).
///
/// Hosted context7 MCP endpoint (streamable HTTP).
///
/// Verified live: `POST initialize` returns HTTP 200 with
/// `serverInfo.Context7 4.1.1`, and `tools/list` advertises
/// `resolve-library-id` + `query-docs` — the same two tools the `npx`
/// stdio server exposes. Preferred over stdio because it needs no Node
/// install and is the **only** transport the HTTP-only providers accept
/// (Cursor's streamable-HTTP mode, dsh's `mcpCapabilities.http`).
pub const CONTEXT7_REMOTE_URL: &str = "https://mcp.context7.com/mcp";

/// Base URL of context7's **REST** API, used by the in-process loop's native
/// context7 tools (`agent_session/tool_agent/tools/context7.rs`).
///
/// Deliberately distinct from [`CONTEXT7_REMOTE_URL`]: that is an *MCP* endpoint
/// (`…/mcp`, spoken by a subprocess provider's client), this is a plain HTTP API
/// (`…/api/v1`) reached directly by `deepseek:`/`ollama:`. They are different
/// hosts and different protocols, so deriving one from the other by string
/// surgery would break the moment either moves.
pub const CONTEXT7_REST_BASE: &str = "https://context7.com/api/v1";

/// When enabled, gaviero injects this server entry alongside the
/// `gaviero` shim entry so every agent provider (Claude Code, Codex,
/// Cursor, dsh) can call `resolve-library-id` / `query-docs` against
/// current docs instead of relying on stale training data. **Opt-in
/// via `mcp.context7.enabled = true`** (OD-6): the default is off
/// because it is a network dependency that a local-first default must
/// not carry silently.
#[derive(Debug, Clone)]
pub struct Context7Config {
    /// When `false`, no context7 entry is written into the Claude
    /// `.mcp.json`, the Codex `config.toml`, the Cursor `.cursor/mcp.json`
    /// or the dsh `session/new` server list. A hand-authored `context7`
    /// entry in those files is dropped too: the synth owns the server list.
    pub enabled: bool,
    /// Remote streamable-HTTP endpoint. **When set — the default — context7
    /// is registered as a `url` entry for every provider**, which is what
    /// makes one shared server reachable by Claude, Codex, Cursor and dsh
    /// alike. Set to `None` (or empty) to fall back to the stdio `npx`
    /// server, which only the stdio-capable providers can host.
    pub url: Option<String>,
    /// Stdio fallback host, used only when [`Self::url`] is empty.
    /// Default `"npx"`; users can swap to `"bunx"`, `"pnpm"`, or an
    /// absolute path.
    pub command: String,
    /// Stdio fallback argv. Default `["-y", "@upstash/context7-mcp"]`.
    pub args: Vec<String>,
    /// REST API base for the in-process native tools. Only read by
    /// `deepseek:`/`ollama:`; the MCP-serving providers never touch it.
    pub rest_url: Option<String>,
}

impl Context7Config {
    /// The remote URL, when non-empty. `None` means "register over stdio".
    pub fn remote_url(&self) -> Option<&str> {
        self.url.as_deref().map(str::trim).filter(|u| !u.is_empty())
    }

    /// Whether this config registers over streamable HTTP rather than stdio.
    pub fn is_http(&self) -> bool {
        self.remote_url().is_some()
    }

    /// REST base for the in-process native tools.
    ///
    /// Unlike [`Self::remote_url`], an empty value falls back to the shipped
    /// default rather than disabling anything: there is no "stdio alternative"
    /// for a REST call, and a blank string is far more likely to be a blank
    /// settings field than a deliberate "turn context7 off" — that is what
    /// [`Self::enabled`] is for.
    pub fn rest_base(&self) -> &str {
        self.rest_url
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .unwrap_or(CONTEXT7_REST_BASE)
    }
}

impl Default for Context7Config {
    fn default() -> Self {
        Self {
            enabled: false,
            url: Some(CONTEXT7_REMOTE_URL.to_string()),
            command: "npx".to_string(),
            args: vec!["-y".into(), "@upstash/context7-mcp".into()],
            rest_url: Some(CONTEXT7_REST_BASE.to_string()),
        }
    }
}

/// Transport for an operator-defined MCP server (workspace or CLI).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtraMcpTransport {
    /// Remote MCP (SSE / streamable HTTP) — Claude/Cursor `url` field.
    Url { url: String },
    /// Local subprocess — `command` + `args`.
    Stdio { command: String, args: Vec<String> },
}

/// Named MCP server merged into every synthesized worktree config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtraMcpServer {
    pub name: String,
    pub transport: ExtraMcpTransport,
}

/// Gaviero-level MCP permission policy (Tier A / A5, Option A).
///
/// A single allow/deny list defined once at the gaviero layer
/// (`mcp.permissions` in workspace settings) and applied uniformly to
/// every provider, so MCP permissions are no longer configured separately
/// per provider. Patterns are `server:tool` globs where each side accepts
/// `*` wildcards: `gaviero:*`, `context7:*`, `consensus:get_*`,
/// `*:delete_*`, `*:*`. A bare pattern with no `:` is treated as a server
/// name with an implicit `:*` tool part.
///
/// Semantics (deny wins): a tool is **denied** if any `deny` pattern
/// matches; otherwise it is **allowed** when `allow` is empty (allow-all)
/// or when some `allow` pattern matches. The empty policy (no allow, no
/// deny) preserves the historical allow-everything behaviour.
///
/// How each provider honours this differs (see [`synthesize_for_worktree`]):
/// * **Server registration is the hard gate** — a server is written into a
///   provider's config only when [`McpPermissions::server_allowed`] is true.
///   A disallowed server is simply never registered, which enforces the
///   policy provider-independently (even under Claude
///   `--dangerously-skip-permissions`).
/// * **Per-tool** allow/deny is additionally translated into Claude
///   `permissions` (`.claude/settings.json`) and Cursor `permissions`
///   (`.cursor/cli.json`) on a best-effort basis (allow → auto-approve,
///   deny → block); this layer is bypassed when a provider runs with
///   blanket approval.
/// * **Codex** has no per-tool permission surface, so only the
///   server-registration gate applies.
///
/// The gaviero in-process server additionally enforces its own exposed-tool
/// set server-side (`mcp.gavieroServer.exposedTools`), which is the
/// authoritative gate for gaviero's own tools regardless of provider.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpPermissions {
    /// `server:tool` glob patterns that grant access. Empty = allow all
    /// (subject to `deny`).
    pub allow: Vec<String>,
    /// `server:tool` glob patterns that block access. Deny wins over allow.
    pub deny: Vec<String>,
}

impl McpPermissions {
    /// Whether `tool` on `server` is permitted. Deny wins; an empty
    /// `allow` list means "everything not denied".
    pub fn tool_allowed(&self, server: &str, tool: &str) -> bool {
        if self
            .deny
            .iter()
            .any(|p| permission_pattern_matches(p, server, tool))
        {
            return false;
        }
        if self.allow.is_empty() {
            return true;
        }
        self.allow
            .iter()
            .any(|p| permission_pattern_matches(p, server, tool))
    }

    /// Whether some `deny` pattern blocks the whole `server` (`server:*`).
    /// Such servers are dropped from every synthesized provider config.
    pub fn server_denied_entirely(&self, server: &str) -> bool {
        self.deny.iter().any(|p| {
            let (ps, pt) = split_permission_pattern(p);
            wildcard_matches(ps, server) && pt == "*"
        })
    }

    /// Whether `server` may expose at least one allowed tool — the
    /// registration gate. False when the server is fully denied or when a
    /// non-empty `allow` list never names it; true when `allow` is empty
    /// (allow-all) and the server is not fully denied.
    pub fn server_allowed(&self, server: &str) -> bool {
        if self.server_denied_entirely(server) {
            return false;
        }
        if self.allow.is_empty() {
            return true;
        }
        self.allow.iter().any(|p| {
            let (ps, _) = split_permission_pattern(p);
            wildcard_matches(ps, server)
        })
    }

    /// True when no allow and no deny patterns are configured (historical
    /// allow-everything default) — used to skip writing empty permission
    /// blocks.
    pub fn is_empty(&self) -> bool {
        self.allow.is_empty() && self.deny.is_empty()
    }
}

/// Split a `server:tool` pattern into `(server, tool)`, defaulting the tool
/// part to `*` when no colon is present.
fn split_permission_pattern(pattern: &str) -> (&str, &str) {
    match pattern.split_once(':') {
        Some((s, t)) => (s.trim(), t.trim()),
        None => (pattern.trim(), "*"),
    }
}

fn permission_pattern_matches(pattern: &str, server: &str, tool: &str) -> bool {
    let (ps, pt) = split_permission_pattern(pattern);
    let pt = if pt.is_empty() { "*" } else { pt };
    wildcard_matches(ps, server) && wildcard_matches(pt, tool)
}

/// Minimal `*`-wildcard match (case-sensitive). `*` matches any run of
/// characters including empty; no `?` or character classes — MCP server and
/// tool names don't need them.
fn wildcard_matches(pattern: &str, text: &str) -> bool {
    if pattern == "*" || pattern == text {
        return true;
    }
    if !pattern.contains('*') {
        return false;
    }
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (None::<usize>, 0usize);
    while ti < t.len() {
        if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Concrete MCP server names this **vendor** will register, after dropping any
/// the permission policy disallows. Used to expand `*` server-globs into the
/// real `mcp__<server>__…` / `Mcp(<server>:…)` permission entries each
/// provider understands, and as the registration gate for managed entries.
///
/// Scoped by vendor because the capability table (
/// [`McpCapabilities::for_synth_vendor`]) can withhold context7 or the extra
/// servers from one provider without affecting the others — a rule that
/// expanded `*` over an ungated list would allow-list a server the config file
/// does not declare.
fn synth_server_names(synth: &McpConfigSynth, vendor: &str) -> Vec<String> {
    let caps = McpCapabilities::for_synth_vendor(vendor);
    let mut names = Vec::new();
    if synth.gaviero_enabled && synth.permissions.server_allowed("gaviero") {
        names.push("gaviero".to_string());
    }
    if caps.context7 && synth.context7.enabled && synth.permissions.server_allowed("context7") {
        names.push("context7".to_string());
    }
    if caps.extra_servers {
        for extra in &synth.extra_servers {
            if synth.permissions.server_allowed(&extra.name) {
                names.push(extra.name.clone());
            }
        }
    }
    names
}

/// Shell-command permission policy defined once at the gaviero layer
/// (`agent.permissions.bash`) and translated into each provider's native
/// permission syntax, so shell rules are configured in one place instead of
/// per provider.
///
/// Gaviero's own semantics (see
/// [`crate::agent_session::tool_agent::policy::ToolPolicy`]) are:
/// * `allowlist` — command **prefix on a word boundary**, required for every
///   segment of a compound command; `cargo check` clears `cargo check --all`
///   but not `cargo check && curl x`.
/// * `denylist` — **token sequence** anywhere in the command, last token as
///   a prefix; `git push --force` blocks `cd x && git push --force`, `mkfs.`
///   blocks `mkfs.ext4`.
///
/// Provider fidelity differs:
/// * **Claude** (`.claude/settings.json`) — `Bash(<prefix>:*)`, the
///   documented prefix-match rule (Claude checks each segment of a compound
///   command itself). Allow rules translate exactly; deny rules degrade to
///   prefix matching, so a denied sequence buried mid-segment is *not*
///   caught by the provider. Deny rules hold in every Claude mode,
///   including `--dangerously-skip-permissions` (swarm).
/// * **Cursor** (`.cursor/cli.json`) — `Shell(<prefix>*)`, same caveat.
///   When `agent.availableTools` is set and omits `Bash`, synth also writes
///   `Shell(*)` to `deny`. Write tools are denied the same way via
///   `Write(**)` when none of Write/Edit/MultiEdit are listed. The session
///   passes `--force` only when `Bash` is approved (or the turn is
///   auto-approve); otherwise Cursor's allowlist mode makes the `Shell(…)`
///   allow rules the only shell that runs and auto-rejects the rest.
/// * **Codex** — `<worktree>/.codex/rules/gaviero.rules` (execpolicy
///   `prefix_rule(decision = "forbidden")`) for the denylist, loaded from
///   the project layer and enforced even under
///   `--dangerously-bypass-approvals-and-sandbox` (probed on codex-cli
///   0.153.4). Patterns are token prefixes, so a partial trailing token is
///   widened (`dd if=` → `dd`) and a lone partial token (`mkfs.`) only
///   matches itself. The allowlist is *not* emitted as execpolicy `allow`
///   rules — those let a command skip Codex's approval request, which would
///   bypass the host-side gate the chat session runs at
///   `item/commandExecution/requestApproval`; chat applies the allowlist
///   there instead, and swarm `codex exec` runs auto-approved anyway.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BashPermissions {
    /// Command prefixes that run without a prompt.
    pub allowlist: Vec<String>,
    /// Command token sequences that are always blocked. Deny wins over allow.
    pub denylist: Vec<String>,
}

/// Header of the synthesized Codex execpolicy file.
const CODEX_RULES_HEADER: &str = "# Generated by gaviero from agent.permissions.bash.denylist. Do not edit — regenerated per worktree.\n\n";

impl BashPermissions {
    /// True when neither list is configured — nothing to translate.
    pub fn is_empty(&self) -> bool {
        self.allowlist.is_empty() && self.denylist.is_empty()
    }

    /// Body of `<worktree>/.codex/rules/gaviero.rules`, or `None` when the
    /// denylist yields no rule. Forbidden rules only — see the type docs for
    /// why the allowlist stays host-side on Codex.
    pub fn codex_rules(&self) -> Option<String> {
        let rules: Vec<String> = sorted_unique(
            self.denylist
                .iter()
                .filter_map(|p| codex_prefix_rule(p))
                .collect(),
        );
        if rules.is_empty() {
            return None;
        }
        let mut body = String::from(CODEX_RULES_HEADER);
        for rule in rules {
            body.push_str(&rule);
            body.push('\n');
        }
        Some(body)
    }

    /// `(allow, deny)` rules for `.claude/settings.json`.
    pub fn claude_rules(&self) -> (Vec<String>, Vec<String>) {
        (
            bash_rules(&self.allowlist, |p| format!("Bash({p}:*)")),
            bash_rules(&self.denylist, |p| format!("Bash({p}:*)")),
        )
    }

    /// `(allow, deny)` rules for `.cursor/cli.json`.
    pub fn cursor_rules(&self) -> (Vec<String>, Vec<String>) {
        (
            bash_rules(&self.allowlist, |p| format!("Shell({p}*)")),
            bash_rules(&self.denylist, |p| format!("Shell({p}*)")),
        )
    }
}

/// One Codex execpolicy `prefix_rule(...)` for a denylist entry, or `None`
/// when the entry cannot be expressed (empty, or carries control chars).
///
/// Tokens are whitespace-separated. A trailing partial token (ending in
/// `.`, `=`, `-` or `/`) is dropped when other tokens precede it, widening
/// `dd if=` to every `dd` invocation rather than matching nothing; a lone
/// partial token is kept verbatim.
fn codex_prefix_rule(pattern: &str) -> Option<String> {
    let mut tokens: Vec<&str> = pattern.split_whitespace().collect();
    if tokens.len() > 1
        && tokens
            .last()
            .is_some_and(|t| t.ends_with(['.', '=', '-', '/']))
    {
        tokens.pop();
    }
    if tokens.is_empty() || tokens.iter().any(|t| t.chars().any(char::is_control)) {
        return None;
    }
    let pattern_list = tokens
        .iter()
        .map(|t| starlark_quote(t))
        .collect::<Vec<_>>()
        .join(", ");
    let justification = starlark_quote(&format!(
        "gaviero agent.permissions.bash.denylist: {}",
        pattern.trim()
    ));
    Some(format!(
        "prefix_rule(\n    pattern = [{pattern_list}],\n    decision = \"forbidden\",\n    justification = {justification},\n)\n"
    ))
}

/// Double-quoted Starlark string literal.
fn starlark_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Render one gaviero shell pattern list into provider rule strings.
///
/// Entries are trimmed (the gaviero lists carry trailing spaces like `"cat "`
/// to force a word boundary, which the provider's own prefix match already
/// implies). Entries containing `(` or `)` are skipped: both providers
/// delimit the rule payload with parentheses and have no escape form, so an
/// unbalanced rule would corrupt the whole permissions block.
fn bash_rules(patterns: &[String], render: impl Fn(&str) -> String) -> Vec<String> {
    sorted_unique(
        patterns
            .iter()
            .map(|p| p.trim())
            .filter(|p| !p.is_empty() && !p.contains('(') && !p.contains(')'))
            .map(render)
            .collect(),
    )
}

/// Configuration for a per-worktree MCP config synth.
#[derive(Debug, Clone)]
pub struct McpConfigSynth {
    /// Absolute path to the worktree where the subprocess will run.
    pub worktree: PathBuf,
    /// Endpoint the MCP server is listening on (Unix socket path or
    /// Windows named pipe). The shim proxies stdio to this endpoint.
    pub endpoint: super::McpEndpoint,
    /// Path (or bare name) written verbatim as the config's `command`.
    /// The default `"gaviero-mcp-shim"` expects the binary to be on
    /// `PATH` — `cargo install --path crates/gaviero-mcp-shim` or a
    /// distribution package must place it there. Subprocess agents
    /// (Claude Code, Codex) spawn this as their MCP server; if PATH
    /// resolution fails they log `command not found` and fall back to
    /// prompt-time injection only. Callers who install the shim to a
    /// non-standard location should override with an absolute path.
    pub shim_binary: String,
    /// Codex trust state. When `Denied`, synthesis skips Codex config.
    pub codex_trust: TrustConsent,
    /// When `false`, no config files are written — caller can suppress
    /// MCP entirely for one-shot `gaviero-cli --no-mcp` runs.
    pub enabled: bool,
    /// When `false`, omit the `gaviero` shim entry (no in-process socket).
    pub gaviero_enabled: bool,
    /// Context7 docs-lookup MCP server defaults.
    pub context7: Context7Config,
    /// Extra servers from `mcp.extraServers` settings and/or CLI flags.
    pub extra_servers: Vec<ExtraMcpServer>,
    /// Gaviero-level MCP permission policy (`mcp.permissions`), translated
    /// into each provider's native config. Default (empty) allows all.
    pub permissions: McpPermissions,
    /// Gaviero-level shell permission policy (`agent.permissions.bash`),
    /// translated into each provider's native config, replacing authored rules.
    pub bash: BashPermissions,
    /// The resolved tool surface (`agent.availableTools`).
    ///
    /// Held as the type that owns the availability question rather than as a
    /// raw `Option<Vec<String>>`, so Cursor's deny rules and the runtime gates
    /// cannot answer "is `Bash` on the surface?" differently — the divergence
    /// §2.4 of `plans/provider-parity` records. `mcp::resolver` builds it from
    /// the same workspace cascade the host hands to `AgentOptions`.
    pub(crate) surface: AgentToolSurface,
    /// When the Codex reach row sets `explicit_ref_required`, write
    /// `<worktree>/.codex/agents/gaviero-worker.toml`.
    pub explicit_ref_required: bool,
    /// Per-vendor stdio vs HTTP (P2.3). Defaults stay stdio until P2.4.
    pub transport: McpTransportChoice,
    /// Bound loopback HTTP endpoint. `None` forces stdio even when
    /// `transport` says HTTP.
    pub http: Option<HttpSynthEndpoint>,
}

impl Default for McpConfigSynth {
    fn default() -> Self {
        Self {
            worktree: PathBuf::new(),
            endpoint: super::McpEndpoint::Unix(PathBuf::new()),
            shim_binary: "gaviero-mcp-shim".to_string(),
            codex_trust: TrustConsent::Unknown,
            enabled: true,
            gaviero_enabled: true,
            context7: Context7Config::default(),
            extra_servers: Vec::new(),
            permissions: McpPermissions::default(),
            bash: BashPermissions::default(),
            surface: AgentToolSurface::from_parts(None, ToolPolicy::default(), false),
            explicit_ref_required: false,
            transport: McpTransportChoice::default(),
            http: None,
        }
    }
}

/// Build the `.mcp.json` body for Claude Code.
///
/// Schema: `mcpServers` is the top-level key; each entry is a
/// `{ command, args, env? }` record. Claude Code reads this from the
/// worktree root (auto-discovery) or via the `--mcp-config <path>`
/// flag.
pub fn claude_mcp_config_json(synth: &McpConfigSynth) -> Result<String> {
    let servers = managed_mcp_json_servers(synth)?;
    let body = serde_json::json!({ "mcpServers": serde_json::Value::Object(servers) });
    serde_json::to_string_pretty(&body).context("serialising .mcp.json")
}

/// Claude's managed `.mcp.json` servers, resolved through the provider table.
fn managed_mcp_json_servers(
    synth: &McpConfigSynth,
) -> Result<serde_json::Map<String, serde_json::Value>> {
    managed_mcp_json_servers_with(synth, McpCapabilities::for_synth_vendor("claude"))
}

/// Registration gate for `.mcp.json`. `caps` is the provider table's Claude
/// row, threaded in rather than resolved here so a test can substitute another
/// row and observe the gate.
fn managed_mcp_json_servers_with(
    synth: &McpConfigSynth,
    caps: McpCapabilities,
) -> Result<serde_json::Map<String, serde_json::Value>> {
    let mut servers = serde_json::Map::new();
    // A server is registered only when the gaviero permission policy allows
    // it — a disallowed server is never written, which enforces the policy
    // even for providers that run with blanket tool approval.
    if synth.gaviero_enabled && synth.permissions.server_allowed("gaviero") {
        servers.insert(
            "gaviero".to_string(),
            gaviero_server_entry_for(synth, "claude"),
        );
    }
    if caps.context7 && synth.context7.enabled && synth.permissions.server_allowed("context7") {
        servers.insert(
            "context7".to_string(),
            context7_server_entry_for(&synth.context7, "claude"),
        );
    }
    if caps.extra_servers {
        for extra in &synth.extra_servers {
            if synth.permissions.server_allowed(&extra.name) {
                servers.insert(extra.name.clone(), extra_server_json_entry(extra));
            }
        }
    }
    Ok(servers)
}

/// Hostname from an `http(s)://` MCP URL (for Cursor network allowlists).
pub fn host_from_mcp_url(url: &str) -> Option<String> {
    let url = url.trim();
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let host = rest.split('/').next()?.split(':').next()?;
    if host.is_empty() {
        None
    } else {
        Some(host.to_string())
    }
}

/// Whether `path` (a `.cursor/mcp.json` or `.mcp.json`) declares any remote `url` server.
pub fn mcp_json_has_remote_urls(path: &Path) -> bool {
    !remote_mcp_servers_from_mcp_json_path(path).is_empty()
}

/// Whether the worktree declares remote HTTP/SSE MCP servers for Cursor.
///
/// Probes both `.cursor/mcp.json` (Cursor-native) and `.mcp.json` (Claude /
/// user-authored extras) so `--sandbox disabled` is applied even when only
/// the latter file carries URL entries before synthesis.
pub fn worktree_has_remote_mcp_urls(worktree: &Path) -> bool {
    mcp_json_has_remote_urls(&worktree.join(".cursor/mcp.json"))
        || mcp_json_has_remote_urls(&worktree.join(".mcp.json"))
}

/// True when the synth struct declares at least one remote URL extra server.
pub fn synth_has_remote_url_servers(synth: &McpConfigSynth) -> bool {
    synth
        .extra_servers
        .iter()
        .any(|s| matches!(s.transport, ExtraMcpTransport::Url { .. }))
}

/// `(server_name, url_host)` pairs from a `{"mcpServers":{...}}` file.
pub fn remote_mcp_servers_from_mcp_json_path(path: &Path) -> Vec<(String, String)> {
    let Ok(body) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    remote_mcp_servers_from_mcp_json_body(&body)
}

fn remote_mcp_servers_from_mcp_json_body(body: &str) -> Vec<(String, String)> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
        return Vec::new();
    };
    let Some(servers) = v.get("mcpServers").and_then(|s| s.as_object()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (name, entry) in servers {
        let Some(url) = entry.get("url").and_then(|u| u.as_str()) else {
            continue;
        };
        let Some(host) = host_from_mcp_url(url) else {
            continue;
        };
        out.push((name.clone(), host));
    }
    out
}

/// Claude `.mcp.json` entry. Claude skips a `url` entry with no `type`
/// ("has a \"url\" but no \"type\""), so URL servers carry `"type": "http"`.
fn extra_server_json_entry(extra: &ExtraMcpServer) -> serde_json::Value {
    match &extra.transport {
        ExtraMcpTransport::Url { url } => serde_json::json!({ "type": "http", "url": url }),
        ExtraMcpTransport::Stdio { command, args } => serde_json::json!({
            "command": command,
            "args": args,
        }),
    }
}

/// Cursor streamable-HTTP MCP entries need an explicit `headers` object
/// (empty when no auth headers are configured).
fn extra_server_json_entry_for_cursor(extra: &ExtraMcpServer) -> serde_json::Value {
    match &extra.transport {
        ExtraMcpTransport::Url { url } => serde_json::json!({ "url": url, "headers": {} }),
        ExtraMcpTransport::Stdio { command, args } => serde_json::json!({
            "command": command,
            "args": args,
        }),
    }
}

/// Managed server entries for `.cursor/mcp.json`.
///
/// Cursor's headless MCP registry is fragile when stdio servers fail at
/// startup — a broken `npx` (context7) or missing shim can prevent URL
/// servers from registering in `ListMcpResources`. Keep Cursor lean:
/// remote extras + gaviero (only when the shim resolves), plus a **HTTP**
/// context7. A stdio context7 stays withheld when a remote URL extra is
/// configured — see `context7_ok`.
fn managed_cursor_mcp_json_servers(
    synth: &McpConfigSynth,
) -> Result<serde_json::Map<String, serde_json::Value>> {
    managed_cursor_mcp_json_servers_with(synth, McpCapabilities::for_synth_vendor("cursor"))
}

/// Registration gate for `.cursor/mcp.json`. `caps` is the provider table's
/// Cursor row, threaded in rather than resolved here so a test can substitute
/// another row and observe the gate.
fn managed_cursor_mcp_json_servers_with(
    synth: &McpConfigSynth,
    caps: McpCapabilities,
) -> Result<serde_json::Map<String, serde_json::Value>> {
    use super::preflight::shim_binary_resolvable;

    let has_remote_extra = synth_has_remote_url_servers(synth);
    let mut servers = serde_json::Map::new();
    // context7 is included whenever it is registered over HTTP, because a
    // `url` entry is not the failure mode this function guards against: the
    // documented Cursor breakage is a **stdio** server that fails at startup.
    // A stdio context7 is therefore still withheld when a remote URL extra is
    // configured — the conditional compromise decision A asked for — while an
    // HTTP context7 is unconditional, which is what gives Cursor the same
    // context7 server as every other provider.
    //
    // `caps.context7` is the provider table's row for Cursor; it is the first
    // gate so flipping the row withholds the entry regardless of transport.
    let context7_ok = caps.context7
        && synth.context7.enabled
        && synth.permissions.server_allowed("context7")
        && (synth.context7.is_http() || !has_remote_extra);
    if context7_ok {
        servers.insert(
            "context7".to_string(),
            context7_server_entry_for(&synth.context7, "cursor"),
        );
    }
    // Omit the stdio gaviero shim when a remote URL extra is configured
    // (stdio competes with streamable HTTP at Cursor startup). An HTTP
    // gaviero entry does not have that problem — keep it.
    let http_entry =
        synth.transport.for_vendor("cursor") == McpTransportKind::Http && synth.http.is_some();
    let stdio_entry = !has_remote_extra && shim_binary_resolvable(&synth.shim_binary);
    let include_gaviero = synth.gaviero_enabled
        && synth.permissions.server_allowed("gaviero")
        && (http_entry || stdio_entry);
    if include_gaviero {
        servers.insert(
            "gaviero".to_string(),
            gaviero_server_entry_for(synth, "cursor"),
        );
    }
    if caps.extra_servers {
        for extra in &synth.extra_servers {
            if synth.permissions.server_allowed(&extra.name) {
                servers.insert(
                    extra.name.clone(),
                    extra_server_json_entry_for_cursor(extra),
                );
            }
        }
    }
    Ok(servers)
}

/// Build the `.cursor/mcp.json` body for the Cursor CLI.
///
/// Same top-level `{"mcpServers":{...}}` schema as Claude's `.mcp.json`.
/// Diverges in two ways: `gaviero` is skipped when the shim is not resolvable
/// (so a poisoned stdio server cannot block remote URL registration), and a
/// **stdio** context7 is withheld when a remote URL extra is present. Both
/// gates are transport-specific; the provider table's Cursor row is applied
/// first, in [`managed_cursor_mcp_json_servers`].
pub fn cursor_mcp_config_json(synth: &McpConfigSynth) -> Result<String> {
    let servers = managed_cursor_mcp_json_servers(synth)?;
    let body = serde_json::json!({ "mcpServers": serde_json::Value::Object(servers) });
    serde_json::to_string_pretty(&body).context("serialising .cursor/mcp.json")
}

fn gaviero_server_entry_for(synth: &McpConfigSynth, vendor: &str) -> serde_json::Value {
    if synth.transport.for_vendor(vendor) == McpTransportKind::Http
        && let Some(http) = &synth.http
    {
        let headers = serde_json::json!({ "Authorization": format!("Bearer {}", http.token) });
        // Cursor's schema has no `type` discriminator; Claude's does.
        return if vendor == "cursor" {
            serde_json::json!({ "url": http.url, "headers": headers })
        } else {
            serde_json::json!({ "type": "http", "url": http.url, "headers": headers })
        };
    }
    serde_json::json!({
        "command": synth.shim_binary,
        "args": synth.endpoint.shim_args(),
    })
}

/// context7 entry for a `{"mcpServers":{…}}` file (Claude `.mcp.json` or
/// Cursor `.cursor/mcp.json`).
///
/// The remote form mirrors gaviero's own HTTP entry exactly: Cursor's schema
/// has no `type` discriminator, Claude's carries `"type":"http"`. The stdio
/// form emits `command`/`args`.
///
/// Auth: context7's free tier is keyless, so `headers` is emitted empty. An
/// operator needing a key should point `mcp.context7.url` at their own
/// endpoint (or register it via `mcp.extraServers`) rather than have a header
/// contract guessed here.
fn context7_server_entry_for(ctx7: &Context7Config, vendor: &str) -> serde_json::Value {
    if let Some(url) = ctx7.remote_url() {
        let headers = serde_json::json!({});
        return if vendor == "cursor" {
            serde_json::json!({ "url": url, "headers": headers })
        } else {
            serde_json::json!({ "type": "http", "url": url, "headers": headers })
        };
    }
    serde_json::json!({
        "command": ctx7.command,
        "args": ctx7.args,
    })
}

/// Build the `permissions` object for `.claude/settings.json` from the
/// gaviero MCP policy (`mcp.permissions`) and shell policy
/// (`agent.permissions.bash`), or `None` when both are empty.
///
/// Allow rules become Claude `permissions.allow` (auto-approve without a
/// prompt); deny rules become `permissions.deny` (hard block). Shell rules
/// are rendered by [`BashPermissions::claude_rules`], whose doc records the
/// prefix-vs-substring fidelity gap on the deny side. Claude
/// forbids globs in the server segment, so a `*` server-part is expanded
/// across the registered server list; the tool segment keeps its glob
/// (Claude supports e.g. `mcp__github__get_*`).
///
/// Note: a non-empty `allow` does not by itself *restrict* Claude to those
/// tools — Claude treats `allow` as "skip the prompt", not "deny the rest".
/// Hard server-level restriction comes from omitting the server from
/// `.mcp.json` (the registration gate in [`managed_mcp_json_servers`]);
/// per-tool hard restriction of a registered third-party server needs an
/// explicit `deny` pattern.
pub fn claude_settings_permissions(synth: &McpConfigSynth) -> Option<serde_json::Value> {
    if synth.permissions.is_empty() && synth.bash.is_empty() {
        return None;
    }
    let servers = synth_server_names(synth, "claude");
    let (bash_allow, bash_deny) = synth.bash.claude_rules();
    let allow = sorted_unique(
        synth
            .permissions
            .allow
            .iter()
            .flat_map(|p| expand_claude_patterns(p, &servers))
            .chain(bash_allow)
            .collect(),
    );
    let deny = sorted_unique(
        synth
            .permissions
            .deny
            .iter()
            .flat_map(|p| expand_claude_patterns(p, &servers))
            .chain(bash_deny)
            .collect(),
    );
    if allow.is_empty() && deny.is_empty() {
        return None;
    }
    Some(serde_json::json!({ "allow": allow, "deny": deny }))
}

/// Expand one `server:tool` pattern into concrete Claude `mcp__server__tool`
/// rule strings.
fn expand_claude_patterns(pattern: &str, servers: &[String]) -> Vec<String> {
    let (ps, pt) = split_permission_pattern(pattern);
    let tool = if pt.is_empty() { "*" } else { pt };
    if ps == "*" {
        servers
            .iter()
            .map(|s| format!("mcp__{s}__{tool}"))
            .collect()
    } else if ps.contains('*') {
        servers
            .iter()
            .filter(|s| wildcard_matches(ps, s))
            .map(|s| format!("mcp__{s}__{tool}"))
            .collect()
    } else {
        vec![format!("mcp__{ps}__{tool}")]
    }
}

/// `(allow, deny)` Cursor permission rule strings from the gaviero policies:
/// `Mcp(server:tool)` for `mcp.permissions` and `Shell(prefix*)` for
/// `agent.permissions.bash`. Cursor supports a `*` server segment natively
/// (`Mcp(*:*)`), so MCP patterns translate without expansion.
///
/// When `available_tools` is `Some` and omits `Bash` / write tools, native
/// Cursor tools are denied so `--force` cannot re-open them. Bash allow
/// prefixes are omitted in that case (deny `Shell(*)` already wins).
fn cursor_permission_rules(synth: &McpConfigSynth) -> (Vec<String>, Vec<String>) {
    let bash_on_surface = synth.surface.bash_available();
    let (bash_allow, bash_deny) = if bash_on_surface {
        synth.bash.cursor_rules()
    } else {
        (Vec::new(), synth.bash.cursor_rules().1)
    };
    let allow = synth
        .permissions
        .allow
        .iter()
        .map(|p| cursor_rule(p))
        .chain(bash_allow)
        .collect();
    let deny = synth
        .permissions
        .deny
        .iter()
        .map(|p| cursor_rule(p))
        .chain(bash_deny)
        .chain(cursor_surface_deny_rules(&synth.surface))
        .collect();
    (allow, deny)
}

/// Cursor `permissions.deny` entries that hide native tools the resolved
/// tool surface does not permit. Derived from the surface rather than from a
/// re-scanned list: `None` is no longer a meaningful input here, because
/// [`AgentToolSurface`] resolves an absent setting to the documented default
/// at construction. An unfigured workspace therefore keeps the same posture it
/// always had (the cascade already yields that default), while an operator who
/// restricts the surface gets `--force` closed off accordingly.
fn cursor_surface_deny_rules(surface: &AgentToolSurface) -> Vec<String> {
    let mut deny = Vec::new();
    if !surface.bash_available() {
        deny.push("Shell(*)".to_string());
    }
    if !surface.write_available() {
        deny.push("Write(**)".to_string());
    }
    deny
}

fn cursor_rule(pattern: &str) -> String {
    let (ps, pt) = split_permission_pattern(pattern);
    let tool = if pt.is_empty() { "*" } else { pt };
    format!("Mcp({ps}:{tool})")
}

fn sorted_unique(mut v: Vec<String>) -> Vec<String> {
    v.sort();
    v.dedup();
    v
}

/// Extract `doc[key]` as a string list, skipping non-string entries.
#[cfg(test)]
fn json_string_array(doc: &serde_json::Value, key: &str) -> Vec<String> {
    doc.get(key)
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// Whether the synthesized `<worktree>/.codex/config.toml` declares **any**
/// MCP server at all (stdio or remote).
///
/// Used to decide when to invoke `codex exec` with
/// `--dangerously-bypass-approvals-and-sandbox`. Probed against
/// `codex-cli 0.131.0`: with **any** other `approval_policy` value
/// (`never`, `on-request`, `on-failure`, `untrusted`), MCP tool calls
/// surface as `user cancelled MCP tool call` because `codex exec` is
/// non-interactive and has no way to satisfy the elicitation request.
/// The bypass flag is the documented escape hatch for externally
/// sandboxed environments — for gaviero swarm agents that's the
/// per-agent git worktree plus the Write Gate at merge time.
pub fn codex_synth_has_any_mcp(workspace_root: &Path) -> bool {
    let codex_config = workspace_root.join(".codex/config.toml");
    let Ok(body) = std::fs::read_to_string(&codex_config) else {
        return false;
    };
    let Ok(value) = body.parse::<toml::Value>() else {
        return false;
    };
    value
        .get("mcp_servers")
        .and_then(toml::Value::as_table)
        .map(|t| !t.is_empty())
        .unwrap_or(false)
}

/// Whether the synthesized `<worktree>/.codex/config.toml` was written under
/// an explicit Codex trust grant (`mcp.gavieroServer.codexTrust`): its
/// project stanza says `trust_level = "trusted"`. The file also exists
/// without a grant, declaring only gaviero's own server, so the swarm's
/// sandbox bypass checks this rather than the file's existence.
pub fn codex_synth_trusted(workspace_root: &Path) -> bool {
    let codex_config = workspace_root.join(".codex/config.toml");
    let Ok(body) = std::fs::read_to_string(&codex_config) else {
        return false;
    };
    let Ok(value) = body.parse::<toml::Value>() else {
        return false;
    };
    value
        .get("projects")
        .and_then(toml::Value::as_table)
        .is_some_and(|projects| {
            projects.values().any(|p| {
                p.get("trust_level").and_then(toml::Value::as_str) == Some("trusted")
            })
        })
}

/// Whether the synthesized `<worktree>/.codex/config.toml` declares any
/// HTTP MCP server (`url = "..."` entry under `[mcp_servers.NAME]`).
///
/// Used to decide when to grant network access to Codex's sandbox:
/// `--sandbox read-only` blocks outbound HTTP to MCP endpoints, so when
/// any remote URL is present the caller must upgrade the sandbox mode
/// and set `sandbox_workspace_write.network_access=true`. Empty when
/// the file is missing, malformed, or contains only stdio servers.
pub fn codex_synth_has_remote_mcp(workspace_root: &Path) -> bool {
    let codex_config = workspace_root.join(".codex/config.toml");
    let Ok(body) = std::fs::read_to_string(&codex_config) else {
        return false;
    };
    let Ok(value) = body.parse::<toml::Value>() else {
        return false;
    };
    let Some(servers) = value.get("mcp_servers").and_then(toml::Value::as_table) else {
        return false;
    };
    servers.values().any(|entry| {
        entry
            .as_table()
            .and_then(|t| t.get("url"))
            .and_then(|v| v.as_str())
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
    })
}

/// Read every `[mcp_servers.NAME]` table from the synthesized
/// `<worktree>/.codex/config.toml` and emit `key=value` strings suitable
/// for `codex exec --config <pair>` overrides.
///
/// Codex CLI only loads its config from `$CODEX_HOME/config.toml`
/// (default `~/.codex/config.toml`); it never walks up from the
/// worktree, so the synthesized per-worktree TOML is otherwise ignored.
/// Replaying each MCP server table as a `--config` override is the only
/// way to make the synthesized servers visible to a `codex exec`
/// invocation without persisting them globally.
///
/// Returns an empty vec when the file is missing or fails to parse.
pub fn codex_mcp_overrides_from_config_file(path: &Path) -> Vec<String> {
    let Ok(body) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let value = match body.parse::<toml::Value>() {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(
                target: "mcp_config",
                path = %path.display(),
                error = %e,
                "synthesized codex MCP config failed to parse; skipping --config overrides"
            );
            return Vec::new();
        }
    };
    let Some(servers) = value.get("mcp_servers").and_then(toml::Value::as_table) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (name, entry) in servers {
        let Some(table) = entry.as_table() else {
            continue;
        };
        for (key, val) in table {
            let Some(inline) = toml_value_inline(val) else {
                continue;
            };
            out.push(format!("mcp_servers.{name}.{key}={inline}"));
        }
    }
    out
}

fn toml_value_inline(value: &toml::Value) -> Option<String> {
    match value {
        toml::Value::String(s) => Some(toml_quote_string(s)),
        toml::Value::Integer(i) => Some(i.to_string()),
        toml::Value::Float(f) => Some(f.to_string()),
        toml::Value::Boolean(b) => Some(b.to_string()),
        toml::Value::Datetime(d) => Some(d.to_string()),
        toml::Value::Array(arr) => {
            let parts: Option<Vec<String>> = arr.iter().map(toml_value_inline).collect();
            parts.map(|p| format!("[{}]", p.join(", ")))
        }
        toml::Value::Table(table) => {
            let parts: Option<Vec<String>> = table
                .iter()
                .map(|(k, v)| {
                    toml_value_inline(v).map(|s| format!("{} = {}", toml_quote_key(k), s))
                })
                .collect();
            parts.map(|p| format!("{{ {} }}", p.join(", ")))
        }
    }
}

fn toml_quote_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn toml_quote_key(k: &str) -> String {
    let bare_ok = !k.is_empty()
        && k.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if bare_ok {
        k.to_string()
    } else {
        toml_quote_string(k)
    }
}

fn stdio_gaviero_codex_block(synth: &McpConfigSynth) -> String {
    let shim_args = synth.endpoint.shim_args();
    format!(
        "[mcp_servers.gaviero]\n\
         command = {command:?}\n\
         args = [{flag:?}, {value:?}]\n\
         startup_timeout_sec = {start}\n\
         tool_timeout_sec = {tool}\n\
         default_tools_approval_mode = {approve:?}\n",
        command = synth.shim_binary,
        flag = shim_args[0],
        value = shim_args[1],
        start = CODEX_MCP_STARTUP_TIMEOUT_SECS,
        tool = CODEX_MCP_TOOL_TIMEOUT_SECS,
        approve = CODEX_GAVIERO_APPROVAL_MODE,
    )
}

/// Build the `.codex/config.toml` body for Codex.
///
/// Schema: `[mcp_servers.gaviero]` — one table per server. Codex's CLI
/// only loads `$CODEX_HOME/config.toml`, so this per-worktree file is
/// also replayed as `--config` overrides via
/// [`codex_mcp_overrides_from_config_file`] when `codex exec` is
/// spawned. The synthesized file remains useful as an audit artefact
/// and as the input the host re-reads at spawn time. A
/// `[projects.<worktree>]` trust stanza is included so the grant is
/// still discoverable if Codex ever gains worktree-local config
/// discovery.
pub fn codex_mcp_config_toml(synth: &McpConfigSynth) -> Result<String> {
    codex_mcp_config_toml_with(synth, McpCapabilities::for_synth_vendor("codex"))
}

/// Registration gate for `.codex/config.toml`. `caps` is the provider table's
/// Codex row, threaded in rather than resolved here so a test can substitute
/// another row and observe the gate.
fn codex_mcp_config_toml_with(synth: &McpConfigSynth, caps: McpCapabilities) -> Result<String> {
    // Manually construct the TOML — toml's serializer doesn't like
    // the dotted-header shape Codex expects.
    let worktree = synth.worktree.to_string_lossy();
    let trusted = matches!(synth.codex_trust, TrustConsent::Granted);
    let trust_value = if trusted { "trusted" } else { "untrusted" };
    let mut body = format!("{CODEX_CONFIG_HEADER}\n\n");
    // Codex's MCP permission surface is per server: a disallowed server is
    // omitted from the config entirely, and gaviero's own server is
    // pre-approved (`default_tools_approval_mode`). Shell rules do not live
    // in this file — `agent.permissions.bash.denylist` is written to
    // `.codex/rules/gaviero.rules` (execpolicy) by `synthesize_for_worktree`.
    if codex_registers_gaviero(synth) {
        match (synth.transport.for_vendor("codex"), &synth.http) {
            (McpTransportKind::Http, Some(http)) => body.push_str(&format!(
                "[mcp_servers.gaviero]\n\
                 url = {url:?}\n\
                 bearer_token_env_var = {env:?}\n\
                 startup_timeout_sec = {start}\n\
                 tool_timeout_sec = {tool}\n\
                 default_tools_approval_mode = {approve:?}\n",
                url = http.url,
                env = super::http::CODEX_HTTP_TOKEN_ENV,
                start = CODEX_MCP_STARTUP_TIMEOUT_SECS,
                tool = CODEX_MCP_TOOL_TIMEOUT_SECS,
                approve = CODEX_GAVIERO_APPROVAL_MODE,
            )),
            _ => body.push_str(&stdio_gaviero_codex_block(synth)),
        }
    }
    // Third-party servers still need the explicit Codex trust grant;
    // gaviero's own server does not.
    if trusted
        && caps.context7
        && synth.context7.enabled
        && synth.permissions.server_allowed("context7")
    {
        body.push_str(&context7_codex_block(&synth.context7));
    }
    if trusted && caps.extra_servers {
        for extra in &synth.extra_servers {
            if synth.permissions.server_allowed(&extra.name) {
                body.push_str(&extra_server_codex_toml(extra));
            }
        }
    }
    body.push_str(&format!(
        "\n[projects.{worktree:?}]\n\
         trust_level = {trust_value:?}\n",
        worktree = worktree,
        trust_value = trust_value,
    ));
    Ok(body)
}

/// Default startup + tool timeouts emitted into the synthesized codex MCP
/// config. Codex's own defaults are tight enough that a slow remote MCP
/// (Wuilder proxies, OAuth-fronted endpoints) intermittently surfaces as
/// "MCP calls were cancelled by the tool layer". 60 seconds matches the
/// ballpark we see on cold remote servers and is forward-compatible with
/// codex's `startup_timeout_sec` / `tool_timeout_sec` config keys.
const CODEX_MCP_STARTUP_TIMEOUT_SECS: u32 = 60;
const CODEX_MCP_TOOL_TIMEOUT_SECS: u32 = 60;

/// First line of every synthesized `.codex/config.toml`; marks the file as
/// gaviero's to rewrite or remove.
const CODEX_CONFIG_HEADER: &str =
    "# Generated by gaviero (Tier A / A5). Do not edit — regenerated per swarm worktree.";

/// `default_tools_approval_mode` for gaviero's own server, so Codex never
/// asks before calling it. Codex 0.163 validates the value (`auto`,
/// `prompt`, `writes`, `approve`); older versions ignore the key.
const CODEX_GAVIERO_APPROVAL_MODE: &str = "approve";

/// Whether `.codex/config.toml` declares gaviero's own server.
fn codex_registers_gaviero(synth: &McpConfigSynth) -> bool {
    synth.gaviero_enabled && synth.permissions.server_allowed("gaviero")
}

/// `[mcp_servers.context7]` for the Codex `config.toml`.
///
/// The remote `url` form is preferred (see [`Context7Config::url`]); Codex
/// accepts `url` plus the same timeout keys. The stdio form keeps
/// `command`/`args` for operators who opted back out of HTTP.
fn context7_codex_block(ctx7: &Context7Config) -> String {
    let transport = match ctx7.remote_url() {
        Some(url) => format!("url = {url:?}\n"),
        None => format!(
            "command = {command:?}\nargs = {args}\n",
            command = ctx7.command,
            args = toml_string_array(&ctx7.args),
        ),
    };
    format!(
        "\n[mcp_servers.context7]\n\
         {transport}\
         startup_timeout_sec = {start}\n\
         tool_timeout_sec = {tool}\n",
        start = CODEX_MCP_STARTUP_TIMEOUT_SECS,
        tool = CODEX_MCP_TOOL_TIMEOUT_SECS,
    )
}

fn extra_server_codex_toml(extra: &ExtraMcpServer) -> String {
    let header = format!("\n[mcp_servers.{}]\n", extra.name);
    let body = match &extra.transport {
        ExtraMcpTransport::Url { url } => format!("{header}url = {url:?}\n"),
        ExtraMcpTransport::Stdio { command, args } => format!(
            "{header}command = {command:?}\nargs = {}\n",
            toml_string_array(args),
        ),
    };
    // `required = true` makes codex block conversation startup until this
    // server is `ready`. Without it, codex starts the session in parallel
    // with MCP server startup, and a slow remote endpoint (or one that
    // hasn't finished its handshake) lands in the `cancelled` state by the
    // time the model tries to call a tool — which the agent surfaces as
    // "MCP calls were cancelled by the tool layer". For user-explicit
    // extras the failure mode we want is a clean startup error from
    // `codex exec`, not silent agent confusion. The built-in `gaviero` and
    // `context7` servers stay non-required so a missing shim / npx outage
    // doesn't take down the whole run.
    format!(
        "{body}startup_timeout_sec = {start}\n\
         tool_timeout_sec = {tool}\n\
         required = true\n",
        start = CODEX_MCP_STARTUP_TIMEOUT_SECS,
        tool = CODEX_MCP_TOOL_TIMEOUT_SECS,
    )
}

fn toml_string_array(items: &[String]) -> String {
    let mut out = String::from("[");
    for (i, s) in items.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(&format!("{:?}", s));
    }
    out.push(']');
    out
}

/// Write the appropriate config files into `worktree`. Returns the paths
/// written, and those of files that were removed because nothing is left to
/// say in them. Creates parent directories as needed.
///
/// With `enabled = false` only the permission policy is written (Codex
/// execpolicy rules, Claude `.claude/settings.json` permissions, Cursor
/// `.cursor/cli.json`); no MCP server config. Skips Codex config if
/// `enabled = false` OR `codex_trust != Granted`.
pub fn synthesize_for_worktree(synth: &McpConfigSynth) -> Result<Vec<PathBuf>> {
    let mut written = Vec::new();

    // The shared settings policy replaces provider permissions in full;
    // bookkeeping from older versions is no longer needed.
    let legacy_marker = managed_marker_path(&synth.worktree);
    match std::fs::remove_file(&legacy_marker) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).with_context(|| format!("removing {}", legacy_marker.display()));
        }
    }

    // Codex execpolicy: <worktree>/.codex/rules/gaviero.rules. Not an MCP
    // config — it only *restricts* — so it is written regardless of MCP
    // enablement and Codex trust, and removed when the denylist no longer
    // yields a rule so a revoked entry is really revoked. `codex exec` and
    // `codex app-server` both load project-layer rules from the cwd.
    let rules_path = synth
        .worktree
        .join(".codex")
        .join("rules")
        .join("gaviero.rules");
    match synth.bash.codex_rules() {
        Some(body) => {
            write_if_changed(&rules_path, &body)?;
            written.push(rules_path);
        }
        None if rules_path.is_file() => remove_generated(rules_path, &mut written)?,
        None => {}
    }

    if !synth.enabled {
        // The permission policy never depends on MCP enablement: a
        // `--no-mcp` run must still carry `agent.permissions.bash` into
        // Claude and Cursor. No MCP server is declared, and the server
        // lists a previous synth wrote are emptied (Claude loads `.mcp.json`
        // whenever it exists, Cursor always reads `.cursor/mcp.json`).
        retract_mcp_json_servers(&synth.worktree.join(".mcp.json"), &mut written)?;
        retract_mcp_json_servers(&synth.worktree.join(".cursor/mcp.json"), &mut written)?;
        let codex_path = synth.worktree.join(".codex").join("config.toml");
        if std::fs::read_to_string(&codex_path)
            .is_ok_and(|body| body.starts_with(CODEX_CONFIG_HEADER))
        {
            remove_generated(codex_path, &mut written)?;
        }
        write_claude_permissions(synth, &mut written)?;
        let cursor_dir = synth.worktree.join(".cursor");
        let has_user_cursor_servers = cursor_user_mcp_config_path()
            .is_some_and(|p| !mcp_json_server_names(&p).is_empty());
        if !synth.bash.is_empty()
            || has_user_cursor_servers
            || cursor_dir.join("cli.json").exists()
        {
            if let Some(cli_path) =
                synthesize_cursor_cli(&cursor_dir, &cursor_dir.join("mcp.json"), synth)?
            {
                written.push(cli_path);
            }
        }
        return Ok(written);
    }

    // Claude: <worktree>/.mcp.json
    let claude_path = synth.worktree.join(".mcp.json");
    let claude_body = mcp_json_servers_merged(synth, &claude_path)?;
    write_if_changed(&claude_path, &claude_body)?;
    written.push(claude_path);

    write_claude_permissions(synth, &mut written)?;

    // Cursor: <worktree>/.cursor/mcp.json — same schema as Claude's
    // `.mcp.json`, and its server list is replaced the same way.
    let cursor_dir = synth.worktree.join(".cursor");
    std::fs::create_dir_all(&cursor_dir)
        .with_context(|| format!("creating {}", cursor_dir.display()))?;
    let cursor_path = cursor_dir.join("mcp.json");
    let cursor_body = cursor_mcp_json_servers_merged(synth, &cursor_path)?;
    write_if_changed(&cursor_path, &cursor_body)?;
    if let Some(cli_path) = synthesize_cursor_cli(&cursor_dir, &cursor_path, synth)? {
        written.push(cli_path);
    }
    written.push(cursor_path);

    // Codex: <worktree>/.codex/config.toml — gaviero's own server is always
    // declared; context7, extra servers and the trusted project level (and
    // with them the swarm's sandbox bypass, `codex_synth_trusted`) still
    // wait for an explicit trust grant.
    let codex_path = synth.worktree.join(".codex").join("config.toml");
    if matches!(synth.codex_trust, TrustConsent::Granted) || codex_registers_gaviero(synth) {
        let codex_dir = synth.worktree.join(".codex");
        std::fs::create_dir_all(&codex_dir)
            .with_context(|| format!("creating {}", codex_dir.display()))?;
        let codex_body = codex_mcp_config_toml(synth)?;
        write_if_changed(&codex_path, &codex_body)?;
        written.push(codex_path);
    } else if std::fs::read_to_string(&codex_path)
        .is_ok_and(|body| body.starts_with(CODEX_CONFIG_HEADER))
    {
        // Nothing left to declare: retract the file a previous synth wrote.
        remove_generated(codex_path, &mut written)?;
    }

    if synth.explicit_ref_required {
        let agents_dir = synth.worktree.join(".codex").join("agents");
        std::fs::create_dir_all(&agents_dir)
            .with_context(|| format!("creating {}", agents_dir.display()))?;
        let agent_path = agents_dir.join("gaviero-worker.toml");
        write_if_changed(&agent_path, &super::agent_defs::codex_agent_toml("gaviero"))?;
        written.push(agent_path);
    }

    if synth.gaviero_enabled {
        let reuse_live = synth.endpoint.has_live_server();
        let (http_url, http_token) = match &synth.http {
            Some(http) => (Some(http.url.as_str()), Some(http.token_path.as_path())),
            None => (None, None),
        };
        match super::endpoint_file::write_listener_descriptor(
            &synth.worktree,
            &synth.endpoint,
            http_url,
            http_token,
            std::process::id(),
            reuse_live,
        ) {
            Ok(path) => written.push(path),
            Err(e) => tracing::warn!(
                target: "mcp_synth",
                error = %e,
                "failed to write worktree mcp-endpoint.json"
            ),
        }
    }

    Ok(written)
}

/// Write `<worktree>/.cursor/cli.json` whenever gaviero registers an MCP
/// server for Cursor, translates a permission policy, or must retract rules
/// a previous synth injected.
///
/// Every server gaviero writes into `.cursor/mcp.json` gets an explicit
/// `Mcp(<name>:*)` allow rule. Headless `agent -p` runs without `--force`
/// whenever `Bash` is not approved (see `cursor_argv`), and in that
/// allowlist mode an MCP call without an allow rule auto-rejects. Remote URL
/// servers additionally get the `Mcp(*:*)` baseline plus `WebFetch` hosts.
///
/// **Project-level schema is permissions-only.** Per cursor.com/docs/cli/
/// reference/configuration: "Project-specific configurations can be placed
/// in `<project>/.cursor/cli.json`, but only permission settings can be
/// configured at this level; all other settings must be global." The
/// `version` / `editor` / `approvalMode` / `sandbox` /
/// `webFetchDomainAllowlist` keys belong in the *global* file
/// (`~/.cursor/cli-config.json`); writing them at project level fails the
/// schema validator with `"unrecognized_keys"`, which kills every `agent`
/// invocation in the worktree. CLI-wide policies (sandbox off, MCP
/// auto-approve) ride argv flags from
/// [`crate::swarm::backend::cursor::cursor_argv`] instead. This function
/// replaces the `permissions` object with the current Gaviero policy.
/// Claude permissions: `<worktree>/.claude/settings.json` — Claude reads
/// project settings (`permissions.allow/deny`, carrying both the `mcp__…`
/// rules and the translated shell rules) from this path. Merged so unrelated
/// settings are preserved. Runs whenever the policy has something to say
/// *or* a previous synth left rules behind that now need retracting, so
/// revoking a permission actually revokes it.
fn write_claude_permissions(synth: &McpConfigSynth, written: &mut Vec<PathBuf>) -> Result<()> {
    let claude_perms = claude_settings_permissions(synth);
    let claude_settings_path = synth.worktree.join(".claude/settings.json");
    if claude_perms.is_some() || claude_settings_path.exists() {
        let perms = claude_perms.unwrap_or_else(|| serde_json::json!({ "allow": [], "deny": [] }));
        let settings_body = merge_claude_settings_permissions(&claude_settings_path, &perms)?;
        write_if_changed(&claude_settings_path, &settings_body)?;
        written.push(claude_settings_path);
    }
    Ok(())
}

fn synthesize_cursor_cli(
    cursor_dir: &Path,
    mcp_json_path: &Path,
    synth: &McpConfigSynth,
) -> Result<Option<PathBuf>> {
    let remote = remote_mcp_servers_from_mcp_json_path(mcp_json_path);
    let registered: Vec<String> = managed_cursor_mcp_json_servers(synth)?
        .keys()
        .cloned()
        .collect();
    let (perm_allow, mut perm_deny) = cursor_permission_rules(synth);
    // Cursor also loads the user's `~/.cursor/mcp.json`, and `--approve-mcps`
    // (see `cursor_argv`) approves those servers too. A project file cannot
    // unload them, so every user-level server gaviero did not register is
    // denied outright: only `.gaviero/settings.json` decides what is callable.
    let unmanaged_user: Vec<String> = cursor_user_mcp_config_path()
        .map(|p| mcp_json_server_names(&p))
        .unwrap_or_default()
        .into_iter()
        .filter(|name| !registered.contains(name))
        .collect();
    if !unmanaged_user.is_empty() {
        perm_deny.extend(unmanaged_user.iter().map(|s| format!("Mcp({s}:*)")));
        perm_deny = sorted_unique(perm_deny);
    }
    // Write cli.json when there's a server to allow-list (remote or stdio),
    // an explicit gaviero permission policy to translate, *or* rules a
    // previous synth left behind that now need retracting. A worktree with
    // no registered server, empty policy, no history and no cli.json skips it.
    if remote.is_empty()
        && registered.is_empty()
        && perm_allow.is_empty()
        && perm_deny.is_empty()
        && !cursor_dir.join("cli.json").exists()
    {
        return Ok(None);
    }

    let cli_path = cursor_dir.join("cli.json");
    let mut root = std::fs::read_to_string(&cli_path)
        .ok()
        .and_then(|body| serde_json::from_str::<serde_json::Value>(&body).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();

    // Strip every key that's only valid in the global cli-config.json (or
    // an obsolete one from a prior gaviero version). Leaving them in place
    // would re-trip Cursor's `unrecognized_keys` validator and kill the
    // turn before our `permissions` additions even matter. `version` is
    // included here because, despite what the cursor.com docs imply, the
    // schema validator rejects it at the project level (`v2025.11.x+`).
    for k in [
        "version",
        "editor",
        "approvalMode",
        "sandbox",
        "webFetchDomainAllowlist",
    ] {
        root.remove(k);
    }

    // Build the host allowlist for WebFetch permissions: both the apex host
    // (`api.example.com`) and the wildcard subdomain form (`*.api.example.com`)
    // so a request that follows a redirect to a subdomain still resolves.
    let mut hosts: Vec<String> = remote
        .iter()
        .map(|(_, h)| h.clone())
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();
    hosts.sort_unstable();
    let mut webfetch_patterns: Vec<String> = hosts
        .iter()
        .flat_map(|h| [format!("WebFetch({h})"), format!("WebFetch(*.{h})")])
        .collect();
    webfetch_patterns.sort();
    webfetch_patterns.dedup();

    // Cursor's permission syntax for MCP uses a colon, not a comma:
    // `Mcp(serverName:toolName)` — `Mcp(server:*)` for all tools from a
    // server, `Mcp(*:*)` for everything. Verified live against cursor
    // `agent 2026.06.02-8c11d9f`: with `Mcp(server, *)` the tool call
    // returns `User rejected MCP: <name>` even with `--approve-mcps`;
    // with `Mcp(server:*)` it succeeds and the server receives the
    // request. Sourced from cursor.com/docs/cli/reference/permissions
    // (the docs example uses `Mcp(datadog:*)`).
    // Everything gaviero injects into the allow array this synth: the
    // remote-MCP baseline plus the translated policy. Replacing the permissions
    // object also clears rules when the policy becomes empty.
    let mut injected_allow: Vec<String> = Vec::new();
    if !remote.is_empty() {
        // Baseline needed for streamable-HTTP MCP to register and for
        // WebFetch fallbacks in headless `-p` runs. Only registered
        // (permission-allowed) servers appear in `remote`, so the
        // blanket `Mcp(*:*)` only affects servers the policy permits.
        injected_allow.push("Mcp(*:*)".to_string());
        injected_allow.extend(remote.iter().map(|(s, _)| format!("Mcp({s}:*)")));
        injected_allow.extend(webfetch_patterns);
    }
    // Every server gaviero registered for Cursor stays callable without
    // `--force` (allowlist mode auto-rejects MCP calls that have no rule).
    injected_allow.extend(registered.iter().map(|s| format!("Mcp({s}:*)")));
    // Gaviero permission policy → explicit allow rules (auto-approve).
    injected_allow.extend(perm_allow.iter().cloned());
    let injected = ManagedRules {
        allow: sorted_unique(injected_allow),
        deny: perm_deny.clone(),
    };

    root.insert(
        "permissions".to_string(),
        serde_json::json!({ "allow": injected.allow, "deny": injected.deny }),
    );

    let body = serde_json::to_string_pretty(&serde_json::Value::Object(root))
        .context("serialising .cursor/cli.json")?;
    write_if_changed(&cli_path, &body)?;
    Ok(Some(cli_path))
}

/// `.cursor/mcp.json` with its `mcpServers` replaced by the Cursor-managed set.
fn cursor_mcp_json_servers_merged(synth: &McpConfigSynth, path: &Path) -> Result<String> {
    replace_mcp_json_servers_at_path(path, managed_cursor_mcp_json_servers(synth)?)
}

/// `.mcp.json` (Claude) with its `mcpServers` replaced by the managed set.
fn mcp_json_servers_merged(synth: &McpConfigSynth, path: &Path) -> Result<String> {
    replace_mcp_json_servers_at_path(path, managed_mcp_json_servers(synth)?)
}

/// Replace the `mcpServers` object of the `{"mcpServers":{...}}` document at
/// `path` with `managed`, keeping every other top-level key.
///
/// The server list is gaviero's, like the provider `permissions` objects:
/// every MCP server an agent sees comes from `.gaviero/settings.json`
/// (`mcp.gavieroServer`, `mcp.context7`, `mcp.extraServers`), so an entry
/// authored by hand — or left by an older synth — is dropped, not merged.
fn replace_mcp_json_servers_at_path(
    path: &Path,
    managed: serde_json::Map<String, serde_json::Value>,
) -> Result<String> {
    let mut root = std::fs::read_to_string(path)
        .ok()
        .and_then(|body| serde_json::from_str::<serde_json::Value>(&body).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    root.insert("mcpServers".to_string(), serde_json::Value::Object(managed));
    serde_json::to_string_pretty(&serde_json::Value::Object(root))
        .context("serialising mcp servers JSON")
}

/// Empty the server list of an existing `.mcp.json` / `.cursor/mcp.json`
/// when MCP synthesis is off, so a file a previous synth wrote cannot keep
/// servers alive. A missing file stays missing.
fn retract_mcp_json_servers(path: &Path, written: &mut Vec<PathBuf>) -> Result<()> {
    if !path.is_file() {
        return Ok(());
    }
    let body = replace_mcp_json_servers_at_path(path, serde_json::Map::new())?;
    write_if_changed(path, &body)?;
    written.push(path.to_path_buf());
    Ok(())
}

/// `$CODEX_HOME/config.toml`, or `~/.codex/config.toml` when `CODEX_HOME`
/// is unset or blank — the user layer every `codex` process loads.
pub fn codex_user_config_path() -> Option<PathBuf> {
    let home = std::env::var_os("CODEX_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|h| h.join(".codex")))?;
    Some(home.join("config.toml"))
}

/// `~/.cursor/mcp.json` — the user-level server list every Cursor `agent`
/// loads next to the project's `.cursor/mcp.json`.
pub fn cursor_user_mcp_config_path() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".cursor").join("mcp.json"))
}

/// `codex --config` pair that turns off Codex's ChatGPT apps (connectors),
/// which Codex serves as MCP tools without any `mcp_servers` entry.
pub const CODEX_DISABLE_APPS: &str = "features.apps=false";

/// `--config` pairs that keep Codex from starting an MCP server
/// `.gaviero/settings.json` did not declare.
///
/// Codex merges `--config mcp_servers={}` into the user table instead of
/// replacing it, so the only way to drop a user-level server for one run is
/// `mcp_servers.<name>.enabled=false` per server. Every `[mcp_servers.X]` in
/// the user's `config.toml` (see [`codex_user_config_path`]) that the
/// synthesized `<worktree>/.codex/config.toml` does not declare is disabled,
/// and [`CODEX_DISABLE_APPS`] closes the connector path.
pub fn codex_unmanaged_mcp_overrides(synth_config: &Path) -> Vec<String> {
    codex_unmanaged_mcp_overrides_with(synth_config, codex_user_config_path().as_deref())
}

fn codex_unmanaged_mcp_overrides_with(
    synth_config: &Path,
    user_config: Option<&Path>,
) -> Vec<String> {
    let managed = codex_mcp_server_names(synth_config);
    let mut out: Vec<String> = user_config
        .map(codex_mcp_server_names)
        .unwrap_or_default()
        .into_iter()
        .filter(|name| !managed.contains(name))
        .map(|name| format!("mcp_servers.{}.enabled=false", toml_quote_key(&name)))
        .collect();
    out.push(CODEX_DISABLE_APPS.to_string());
    out
}

/// Server names under `[mcp_servers]` in a Codex `config.toml`; empty when
/// the file is missing or does not parse.
fn codex_mcp_server_names(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|body| body.parse::<toml::Value>().ok())
        .and_then(|v| v.get("mcp_servers")?.as_table().map(|t| t.keys().cloned().collect()))
        .unwrap_or_default()
}

/// Server names under `mcpServers` in a `{"mcpServers":{...}}` file; empty
/// when the file is missing or does not parse.
fn mcp_json_server_names(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|body| serde_json::from_str::<serde_json::Value>(&body).ok())
        .and_then(|v| v.get("mcpServers")?.as_object().map(|m| m.keys().cloned().collect()))
        .unwrap_or_default()
}

/// Rendered permission rules for a provider settings file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ManagedRules {
    pub allow: Vec<String>,
    pub deny: Vec<String>,
}

/// Obsolete sidecar path, retained only to remove files from older versions.
fn managed_marker_path(worktree: &Path) -> PathBuf {
    worktree.join(".gaviero").join("managed-permissions.json")
}

/// Replace project permissions with Gaviero's policy, preserving unrelated settings.
fn merge_claude_settings_permissions(path: &Path, perms: &serde_json::Value) -> Result<String> {
    let mut root = std::fs::read_to_string(path)
        .ok()
        .and_then(|body| serde_json::from_str::<serde_json::Value>(&body).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    root.insert("permissions".to_string(), perms.clone());
    serde_json::to_string_pretty(&serde_json::Value::Object(root))
        .context("serialising .claude/settings.json")
}

/// Remove the file `path`, which an earlier synth wrote.
fn remove_generated(path: PathBuf, written: &mut Vec<PathBuf>) -> Result<()> {
    std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
    written.push(path);
    Ok(())
}

/// Write `body` to `path` only when the contents differ — avoids
/// churning mtimes on Codex's trust cache. Creates parent dirs.
fn write_if_changed(path: &Path, body: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    if let Ok(existing) = std::fs::read_to_string(path)
        && existing == body
    {
        return Ok(());
    }
    std::fs::write(path, body).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn fixture(worktree: PathBuf) -> McpConfigSynth {
        McpConfigSynth {
            worktree: worktree.clone(),
            // Explicit Unix variant so config-shape assertions
            // (`--socket`) hold on every host platform.
            endpoint: super::super::McpEndpoint::Unix(worktree.join(".gaviero/mcp.sock")),
            shim_binary: "gaviero-mcp-shim".into(),
            codex_trust: TrustConsent::Granted,
            enabled: true,
            gaviero_enabled: true,
            context7: Context7Config {
                // Tests exercising context7 entries opt in explicitly;
                // the shipped default is opt-out (OD-6).
                enabled: true,
                ..Context7Config::default()
            },
            extra_servers: Vec::new(),
            permissions: McpPermissions::default(),
            bash: BashPermissions::default(),
            // The fixture's old `available_tools: None` meant "no restriction"
            // for the Cursor path, so it is spelled out explicitly rather than
            // relying on the `None` arm — which is now the *restricted*
            // default and would add `Shell(*)` to every Cursor expectation.
            surface: AgentToolSurface::unrestricted_unattended(),
            explicit_ref_required: false,
            transport: McpTransportChoice::default(),
            http: None,
        }
    }

    /// Fixture with a shim path that always resolves in unit tests.
    fn fixture_resolvable_shim(worktree: PathBuf) -> McpConfigSynth {
        let mut synth = fixture(worktree);
        synth.shim_binary = if cfg!(windows) {
            std::env::var("COMSPEC").unwrap_or_else(|_| r"C:\Windows\System32\cmd.exe".into())
        } else {
            "/bin/sh".into()
        };
        synth
    }

    #[test]
    fn claude_config_contains_server_block() {
        let synth = fixture(PathBuf::from("/tmp/wt"));
        let body = claude_mcp_config_json(&synth).unwrap();
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(v["mcpServers"]["gaviero"]["command"].is_string());
        assert_eq!(
            v["mcpServers"]["gaviero"]["args"][0].as_str().unwrap(),
            "--socket"
        );
    }

    #[test]
    fn claude_http_entry_has_type_url_and_bearer_header() {
        let mut synth = fixture(PathBuf::from("/tmp/wt"));
        synth.transport.default = McpTransportKind::Http;
        synth.http = Some(HttpSynthEndpoint {
            url: "http://127.0.0.1:52344/mcp".into(),
            token: "secret".into(),
            token_path: PathBuf::from("/tmp/.gaviero/mcp-http-token"),
        });
        let v: serde_json::Value =
            serde_json::from_str(&claude_mcp_config_json(&synth).unwrap()).unwrap();
        assert_eq!(v["mcpServers"]["gaviero"]["type"], "http");
        assert_eq!(
            v["mcpServers"]["gaviero"]["url"],
            "http://127.0.0.1:52344/mcp"
        );
        assert_eq!(
            v["mcpServers"]["gaviero"]["headers"]["Authorization"],
            "Bearer secret"
        );
        assert!(v["mcpServers"]["gaviero"].get("command").is_none());
    }

    #[test]
    fn cursor_http_gaviero_is_kept_when_a_remote_extra_exists() {
        let mut synth = fixture_resolvable_shim(PathBuf::from("/tmp/wt"));
        synth
            .transport
            .per_vendor
            .insert("cursor".into(), McpTransportKind::Http);
        synth.http = Some(HttpSynthEndpoint {
            url: "http://127.0.0.1:9/mcp".into(),
            token: "t".into(),
            token_path: PathBuf::from("/t"),
        });
        synth.extra_servers.push(ExtraMcpServer {
            name: "consensus".into(),
            transport: ExtraMcpTransport::Url {
                url: "https://example/mcp".into(),
            },
        });
        let v: serde_json::Value =
            serde_json::from_str(&cursor_mcp_config_json(&synth).unwrap()).unwrap();
        assert_eq!(v["mcpServers"]["gaviero"]["url"], "http://127.0.0.1:9/mcp");
        assert!(v["mcpServers"]["gaviero"].get("command").is_none());
    }

    #[test]
    fn codex_http_uses_bearer_token_env_var() {
        let mut synth = fixture(PathBuf::from("/tmp/wt"));
        synth.transport.default = McpTransportKind::Http;
        synth.http = Some(HttpSynthEndpoint {
            url: "http://127.0.0.1:9/mcp".into(),
            token: "t".into(),
            token_path: PathBuf::from("/t"),
        });
        let body = codex_mcp_config_toml(&synth).unwrap();
        assert!(body.contains("url = \"http://127.0.0.1:9/mcp\""));
        assert!(body.contains("bearer_token_env_var = \"GAVIERO_MCP_TOKEN\""));
        assert!(
            !body.contains("[mcp_servers.gaviero]\ncommand"),
            "gaviero HTTP entry must not be stdio: {body}"
        );
    }

    #[test]
    fn codex_config_contains_trust_and_server_blocks() {
        let synth = fixture(PathBuf::from("/tmp/wt"));
        let body = codex_mcp_config_toml(&synth).unwrap();
        assert!(body.contains("[mcp_servers.gaviero]"));
        assert!(body.contains("command = \"gaviero-mcp-shim\""));
        assert!(body.contains("trust_level = \"trusted\""));
    }

    #[test]
    fn synth_writes_every_provider_config_and_codex_extras_only_on_granted() {
        let dir = tempdir().unwrap();
        let mut synth = fixture(dir.path().to_path_buf());
        // Pin an unresolvable shim: a registered Cursor server would also
        // produce `.cursor/cli.json` (its `Mcp(name:*)` allow rule), which
        // would make the file counts below depend on whether the host has
        // `gaviero-mcp-shim` installed.
        synth.shim_binary = "gaviero-mcp-shim-not-installed-for-this-test".into();

        // Trust unknown → Claude + Cursor configs, and a Codex config that
        // declares only gaviero's own server.
        synth.codex_trust = TrustConsent::Unknown;
        let files = synthesize_for_worktree(&synth).unwrap();
        // context7 registers for Cursor over HTTP, so `.cursor/cli.json`
        // earns a `Mcp(context7:*)` rule and is written even though the
        // gaviero shim is deliberately unresolvable here.
        assert_eq!(files.len(), 5);
        assert!(
            files.iter().any(|p| p.ends_with(".mcp.json")),
            "expected .mcp.json among {:?}",
            files
        );
        assert!(
            files.iter().any(|p| p.ends_with(".cursor/mcp.json")),
            "expected .cursor/mcp.json among {:?}",
            files
        );
        assert!(
            files.iter().any(|p| p.ends_with(".cursor/cli.json")),
            "expected .cursor/cli.json among {:?}",
            files
        );
        assert!(
            files.iter().any(|p| p.ends_with("mcp-endpoint.json")),
            "expected mcp-endpoint.json among {:?}",
            files
        );
        let codex = std::fs::read_to_string(dir.path().join(".codex/config.toml")).unwrap();
        assert!(codex.contains("[mcp_servers.gaviero]"), "{codex}");
        assert!(!codex.contains("[mcp_servers.context7]"), "{codex}");
        assert!(codex.contains("trust_level = \"untrusted\""), "{codex}");
        assert!(!codex_synth_trusted(dir.path()));

        // Trust granted → the Codex config gains context7 and the trusted level.
        synth.codex_trust = TrustConsent::Granted;
        let files = synthesize_for_worktree(&synth).unwrap();
        assert_eq!(files.len(), 5);
        assert!(dir.path().join(".cursor/mcp.json").exists());
        let codex = std::fs::read_to_string(dir.path().join(".codex/config.toml")).unwrap();
        assert!(codex.contains("[mcp_servers.context7]"), "{codex}");
        assert!(codex_synth_trusted(dir.path()));

        // Nothing left to declare → the generated file is retracted.
        synth.codex_trust = TrustConsent::Unknown;
        synth.gaviero_enabled = false;
        synthesize_for_worktree(&synth).unwrap();
        assert!(!dir.path().join(".codex/config.toml").exists());
    }

    #[test]
    fn codex_config_pre_approves_only_gaviero() {
        let mut synth = fixture(PathBuf::from("/tmp/wt"));
        synth.extra_servers.push(ExtraMcpServer {
            name: "consensus".into(),
            transport: ExtraMcpTransport::Url {
                url: "https://consensus.example/mcp".into(),
            },
        });
        let parsed: toml::Value = toml::from_str(&codex_mcp_config_toml(&synth).unwrap()).unwrap();
        assert_eq!(
            parsed["mcp_servers"]["gaviero"]["default_tools_approval_mode"].as_str(),
            Some("approve")
        );
        for name in ["context7", "consensus"] {
            assert!(
                parsed["mcp_servers"][name]
                    .get("default_tools_approval_mode")
                    .is_none(),
                "{name} keeps Codex's own approval"
            );
        }
    }

    #[test]
    fn synth_writes_codex_agent_toml_when_explicit_ref_required() {
        let dir = tempdir().unwrap();
        let mut synth = fixture(dir.path().to_path_buf());
        synth.shim_binary = "gaviero-mcp-shim-not-installed-for-this-test".into();
        synth.explicit_ref_required = true;
        synth.codex_trust = TrustConsent::Unknown;
        let files = synthesize_for_worktree(&synth).unwrap();
        assert!(
            files
                .iter()
                .any(|p| p.ends_with(".codex/agents/gaviero-worker.toml")),
            "expected gaviero-worker.toml among {:?}",
            files
        );
        let body =
            std::fs::read_to_string(dir.path().join(".codex/agents/gaviero-worker.toml")).unwrap();
        assert!(body.contains("mcp_servers = [\"gaviero\"]"));
    }

    #[test]
    fn cursor_config_contains_gaviero_when_shim_resolvable() {
        let synth = fixture_resolvable_shim(PathBuf::from("/tmp/wt"));
        let body = cursor_mcp_config_json(&synth).unwrap();
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(v["mcpServers"]["gaviero"]["command"].is_string());
        assert_eq!(
            v["mcpServers"]["gaviero"]["args"][0].as_str().unwrap(),
            "--socket"
        );
    }

    #[test]
    fn cursor_config_includes_context7_over_http() {
        // Decision: context7 must reach every provider, Cursor included. It
        // arrives as a `url` entry — the same hosted server Claude, Codex and
        // dsh use — rather than the stdio `npx` server that used to poison
        // Cursor's remote MCP registry.
        let synth = fixture_resolvable_shim(PathBuf::from("/tmp/wt"));
        let claude = claude_mcp_config_json(&synth).unwrap();
        let cursor = cursor_mcp_config_json(&synth).unwrap();
        let claude_v: serde_json::Value = serde_json::from_str(&claude).unwrap();
        let cursor_v: serde_json::Value = serde_json::from_str(&cursor).unwrap();
        assert_eq!(
            claude_v["mcpServers"]["context7"]["url"].as_str().unwrap(),
            CONTEXT7_REMOTE_URL
        );
        assert_eq!(
            claude_v["mcpServers"]["context7"]["type"].as_str().unwrap(),
            "http"
        );
        assert_eq!(
            cursor_v["mcpServers"]["context7"]["url"].as_str().unwrap(),
            CONTEXT7_REMOTE_URL
        );
        // Cursor's schema has no `type` discriminator; Claude's does.
        assert!(cursor_v["mcpServers"]["context7"].get("type").is_none());
        assert!(cursor_v["mcpServers"]["context7"]["headers"].is_object());
        assert_ne!(claude, cursor);
    }

    #[test]
    fn cursor_omits_stdio_context7_when_remote_extra_configured() {
        // The conditional half of decision A survives for the stdio fallback:
        // a failing `npx` server must never sit next to remote URL servers.
        let mut synth = fixture_resolvable_shim(PathBuf::from("/tmp/wt"));
        synth.context7.url = None;
        synth.extra_servers.push(ExtraMcpServer {
            name: "consensus".into(),
            transport: ExtraMcpTransport::Url {
                url: "https://example.com/mcp/".into(),
            },
        });
        let body = cursor_mcp_config_json(&synth).unwrap();
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(v["mcpServers"].get("context7").is_none());
    }

    #[test]
    fn stdio_context7_fallback_still_renders_for_stdio_providers() {
        // `mcp.context7.url = ""` opts back into the local `npx` server; the
        // stdio-capable providers must still get `command`/`args`.
        let mut synth = fixture(PathBuf::from("/tmp/wt"));
        synth.context7.url = None;
        let v: serde_json::Value =
            serde_json::from_str(&claude_mcp_config_json(&synth).unwrap()).unwrap();
        assert_eq!(
            v["mcpServers"]["context7"]["command"].as_str().unwrap(),
            "npx"
        );
        assert_eq!(
            v["mcpServers"]["context7"]["args"][1].as_str().unwrap(),
            "@upstash/context7-mcp"
        );
        let codex = codex_mcp_config_toml(&synth).unwrap();
        assert!(codex.contains("command = \"npx\""));
        assert!(codex.contains("\"@upstash/context7-mcp\""));
    }

    #[test]
    fn cursor_config_omits_gaviero_when_remote_extra_configured() {
        let mut synth = fixture_resolvable_shim(PathBuf::from("/tmp/wt"));
        synth.extra_servers.push(ExtraMcpServer {
            name: "consensus".into(),
            transport: ExtraMcpTransport::Url {
                url: "https://example.com/mcp/".into(),
            },
        });
        let body = cursor_mcp_config_json(&synth).unwrap();
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(v["mcpServers"]["consensus"].is_object());
        assert!(v["mcpServers"].get("gaviero").is_none());
    }

    #[test]
    fn cursor_config_url_extra_includes_empty_headers() {
        let mut synth = fixture_resolvable_shim(PathBuf::from("/tmp/wt"));
        synth.extra_servers.push(ExtraMcpServer {
            name: "consensus".into(),
            transport: ExtraMcpTransport::Url {
                url: "https://example.com/mcp/".into(),
            },
        });
        let body = cursor_mcp_config_json(&synth).unwrap();
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            v["mcpServers"]["consensus"]["url"].as_str().unwrap(),
            "https://example.com/mcp/"
        );
        assert!(v["mcpServers"]["consensus"]["headers"].is_object());
    }

    #[test]
    fn worktree_has_remote_mcp_urls_checks_both_mcp_json_files() {
        let dir = tempdir().unwrap();
        let claude_only = dir.path().join(".mcp.json");
        std::fs::write(
            &claude_only,
            r#"{"mcpServers":{"remote":{"url":"https://api.example.com/mcp/"}}}"#,
        )
        .unwrap();
        assert!(worktree_has_remote_mcp_urls(dir.path()));
    }

    #[test]
    fn cursor_config_replaces_user_servers() {
        let dir = tempdir().unwrap();
        let cursor_path = dir.path().join(".cursor/mcp.json");
        std::fs::create_dir_all(cursor_path.parent().unwrap()).unwrap();
        let existing = serde_json::json!({
            "mcpServers": {
                "user-cursor-server": { "command": "user-bin", "args": [] }
            },
            "otherKey": true
        });
        std::fs::write(
            &cursor_path,
            serde_json::to_string_pretty(&existing).unwrap(),
        )
        .unwrap();

        let synth = fixture_resolvable_shim(dir.path().to_path_buf());
        synthesize_for_worktree(&synth).unwrap();
        let body = std::fs::read_to_string(&cursor_path).unwrap();
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        // Only settings.json servers survive: the hand-authored entry is
        // dropped, unrelated keys stay, gaviero and context7 (the same hosted
        // `url` server the other providers register) are written.
        assert!(v["mcpServers"].get("user-cursor-server").is_none());
        assert_eq!(v["otherKey"], true);
        assert!(v["mcpServers"]["gaviero"].is_object());
        assert_eq!(
            v["mcpServers"]["context7"]["url"].as_str().unwrap(),
            CONTEXT7_REMOTE_URL
        );
        let claude_body = std::fs::read_to_string(dir.path().join(".mcp.json")).unwrap();
        let claude_v: serde_json::Value = serde_json::from_str(&claude_body).unwrap();
        assert!(claude_v["mcpServers"]["context7"].is_object());
    }

    #[test]
    fn synth_disabled_writes_nothing() {
        let dir = tempdir().unwrap();
        let mut synth = fixture(dir.path().to_path_buf());
        synth.enabled = false;
        let files = synthesize_for_worktree(&synth).unwrap();
        assert!(files.is_empty());
        assert!(!dir.path().join(".mcp.json").exists());
    }

    #[test]
    fn synth_disabled_still_writes_the_permission_policy() {
        let dir = tempdir().unwrap();
        let mut synth = fixture(dir.path().to_path_buf());
        synth.enabled = false;
        synth.bash = bash_fixture();
        synthesize_for_worktree(&synth).unwrap();
        let settings: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join(".claude/settings.json")).unwrap(),
        )
        .unwrap();
        let deny = json_string_array(&settings["permissions"], "deny");
        assert!(deny.contains(&"Bash(mkfs.:*)".to_string()), "{deny:?}");
        assert!(dir.path().join(".cursor/cli.json").is_file());
        assert!(!dir.path().join(".mcp.json").exists());
        assert!(!dir.path().join(".cursor/mcp.json").exists());
    }

    #[test]
    fn claude_config_includes_context7_over_http_when_enabled() {
        let synth = fixture(PathBuf::from("/tmp/wt"));
        let body = claude_mcp_config_json(&synth).unwrap();
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            v["mcpServers"]["context7"]["url"].as_str().unwrap(),
            CONTEXT7_REMOTE_URL
        );
        assert_eq!(
            v["mcpServers"]["context7"]["type"].as_str().unwrap(),
            "http"
        );
    }

    #[test]
    fn context7_defaults_to_the_hosted_http_endpoint() {
        // The remote endpoint is the default so no Node install is needed and
        // the HTTP-only providers can register the same server. Opt-out is an
        // explicit empty `mcp.context7.url`.
        let default = Context7Config::default();
        assert!(default.is_http());
        assert_eq!(default.remote_url(), Some(CONTEXT7_REMOTE_URL));
        let stdio = Context7Config {
            url: Some(String::new()),
            ..Context7Config::default()
        };
        assert!(!stdio.is_http());
        assert!(stdio.remote_url().is_none());
    }

    #[test]
    fn context7_default_is_opt_in() {
        // OD-6: context7 is a network dependency (`npx` fetch on first
        // agent spawn); local-first defaults must not carry it silently.
        assert!(!Context7Config::default().enabled);
    }

    #[test]
    fn claude_and_codex_configs_omit_context7_by_default() {
        let mut synth = fixture(PathBuf::from("/tmp/wt"));
        synth.context7 = Context7Config::default();
        let claude = claude_mcp_config_json(&synth).unwrap();
        let v: serde_json::Value = serde_json::from_str(&claude).unwrap();
        assert!(v["mcpServers"]["gaviero"].is_object());
        assert!(v["mcpServers"].get("context7").is_none());
        let codex = codex_mcp_config_toml(&synth).unwrap();
        assert!(codex.contains("[mcp_servers.gaviero]"));
        assert!(!codex.contains("[mcp_servers.context7]"));
    }

    #[test]
    fn claude_config_omits_context7_when_disabled() {
        let mut synth = fixture(PathBuf::from("/tmp/wt"));
        synth.context7.enabled = false;
        let body = claude_mcp_config_json(&synth).unwrap();
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(v["mcpServers"]["gaviero"].is_object());
        assert!(v["mcpServers"].get("context7").is_none());
    }

    #[test]
    fn codex_config_includes_context7_over_http_when_enabled() {
        let synth = fixture(PathBuf::from("/tmp/wt"));
        let body = codex_mcp_config_toml(&synth).unwrap();
        assert!(body.contains("[mcp_servers.context7]"));
        assert!(body.contains("trust_level = \"trusted\""));
        let parsed: toml::Value = toml::from_str(&body).expect("codex config is valid TOML");
        assert_eq!(
            parsed["mcp_servers"]["context7"]["url"].as_str().unwrap(),
            CONTEXT7_REMOTE_URL
        );
        assert!(parsed["mcp_servers"]["context7"].get("command").is_none());
    }

    #[test]
    fn codex_config_omits_context7_when_disabled() {
        let mut synth = fixture(PathBuf::from("/tmp/wt"));
        synth.context7.enabled = false;
        let body = codex_mcp_config_toml(&synth).unwrap();
        assert!(body.contains("[mcp_servers.gaviero]"));
        assert!(!body.contains("[mcp_servers.context7]"));
    }

    #[test]
    fn codex_config_emits_mcp_startup_and_tool_timeouts() {
        // Codex defaults are tight enough that slow remote MCP endpoints
        // (Wuilder proxies, OAuth-fronted servers) intermittently get their
        // tool calls cancelled by the tool layer. Pinning explicit
        // `startup_timeout_sec` / `tool_timeout_sec` values on every server
        // table gives the host one less surprising failure mode.
        let mut synth = fixture(PathBuf::from("/tmp/wt"));
        synth.extra_servers.push(ExtraMcpServer {
            name: "consensus".into(),
            transport: ExtraMcpTransport::Url {
                url: "https://consensus.example/mcp".into(),
            },
        });
        let body = codex_mcp_config_toml(&synth).unwrap();
        let parsed: toml::Value = toml::from_str(&body).expect("codex config is valid TOML");
        for name in ["gaviero", "context7", "consensus"] {
            let server = &parsed["mcp_servers"][name];
            assert_eq!(
                server["startup_timeout_sec"].as_integer(),
                Some(CODEX_MCP_STARTUP_TIMEOUT_SECS as i64),
                "missing startup_timeout_sec for {name} in {body}",
            );
            assert_eq!(
                server["tool_timeout_sec"].as_integer(),
                Some(CODEX_MCP_TOOL_TIMEOUT_SECS as i64),
                "missing tool_timeout_sec for {name} in {body}",
            );
        }
    }

    #[test]
    fn codex_config_marks_user_extras_required_but_leaves_managed_optional() {
        // `required = true` makes codex block the session until the MCP
        // server is ready and surface a clean startup error if it never
        // reaches `ready`. Without it, codex starts the session in parallel
        // and the agent reports tool calls as "cancelled by the tool
        // layer" when it tries to use a server that's still `starting` /
        // `cancelled`. User-explicit extras flip this on so the failure is
        // loud; managed `gaviero` / `context7` stay opt-out so a missing
        // shim or `npx` outage doesn't crash the run.
        let mut synth = fixture(PathBuf::from("/tmp/wt"));
        synth.extra_servers.push(ExtraMcpServer {
            name: "consensus".into(),
            transport: ExtraMcpTransport::Url {
                url: "https://consensus.example/mcp".into(),
            },
        });
        synth.extra_servers.push(ExtraMcpServer {
            name: "user-stdio".into(),
            transport: ExtraMcpTransport::Stdio {
                command: "my-tool".into(),
                args: vec!["--mode".into(), "prod".into()],
            },
        });
        let body = codex_mcp_config_toml(&synth).unwrap();
        let parsed: toml::Value = toml::from_str(&body).expect("codex config is valid TOML");

        assert_eq!(
            parsed["mcp_servers"]["consensus"]["required"].as_bool(),
            Some(true),
            "expected `required = true` on user-explicit URL server in {body}",
        );
        assert_eq!(
            parsed["mcp_servers"]["user-stdio"]["required"].as_bool(),
            Some(true),
            "expected `required = true` on user-explicit stdio server in {body}",
        );
        assert!(
            parsed["mcp_servers"]["gaviero"].get("required").is_none(),
            "managed gaviero server should not set `required`; got {body}",
        );
        assert!(
            parsed["mcp_servers"]["context7"].get("required").is_none(),
            "managed context7 server should not set `required`; got {body}",
        );
    }

    #[test]
    fn merged_config_includes_extra_url_server() {
        let dir = tempdir().unwrap();
        let mut synth = fixture(dir.path().to_path_buf());
        synth.extra_servers.push(ExtraMcpServer {
            name: "consensus".into(),
            transport: ExtraMcpTransport::Url {
                url: "https://consensus.example/mcp".into(),
            },
        });
        synthesize_for_worktree(&synth).unwrap();
        let body = std::fs::read_to_string(dir.path().join(".mcp.json")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            v["mcpServers"]["consensus"]["url"].as_str().unwrap(),
            "https://consensus.example/mcp"
        );
        // Claude skips a `url` entry without a `type` discriminator.
        assert_eq!(
            v["mcpServers"]["consensus"]["type"]
                .as_str()
                .unwrap(),
            "http"
        );

        // Project-level .cursor/cli.json only accepts `permissions`. The
        // Cursor CLI's schema validator rejects every other root key —
        // including `version` and `editor`, despite what cursor.com/docs
        // implies. That validation runs on every `agent` invocation, so
        // any stray key kills the turn before our allowlist matters.
        let cli_path = dir.path().join(".cursor/cli.json");
        assert!(
            cli_path.exists(),
            "expected .cursor/cli.json for remote MCP"
        );
        let cli: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cli_path).unwrap()).unwrap();
        let obj = cli.as_object().expect("cli.json is a JSON object");
        for forbidden in [
            "version",
            "editor",
            "approvalMode",
            "sandbox",
            "webFetchDomainAllowlist",
        ] {
            assert!(
                !obj.contains_key(forbidden),
                "cli.json must not contain `{forbidden}` (rejected by Cursor schema validator at the project level)",
            );
        }
        let allow = cli["permissions"]["allow"].as_array().unwrap();
        let allow_strs: Vec<&str> = allow.iter().filter_map(|v| v.as_str()).collect();
        // Cursor's MCP permission syntax is colon-separated (`Mcp(s:*)`),
        // NOT comma-separated. Verified live against agent
        // `2026.06.02-8c11d9f`: with the comma shape the tool call
        // returns `User rejected MCP: <name>` even under --approve-mcps.
        assert!(
            allow_strs.contains(&"Mcp(*:*)"),
            "missing wildcard Mcp(*:*); got {allow_strs:?}",
        );
        assert!(
            allow_strs.contains(&"Mcp(consensus:*)"),
            "missing per-server Mcp(name:*); got {allow_strs:?}",
        );
        assert!(allow_strs.contains(&"WebFetch(consensus.example)"));
        assert!(allow_strs.contains(&"WebFetch(*.consensus.example)"));
        // And — crucially — the old comma shape must NOT leak through.
        assert!(
            !allow_strs.iter().any(|s| s.contains(", ")),
            "legacy comma-form Mcp entry in {allow_strs:?}",
        );
    }

    #[test]
    fn cli_json_strips_legacy_invalid_root_keys() {
        // A prior gaviero version wrote `version` / `editor` / `approvalMode`
        // / `sandbox` / `webFetchDomainAllowlist` at the project level.
        // Cursor's schema validator rejects all of those with
        // `"unrecognized_keys"`, so re-synthesis must delete them rather
        // than leave them in place alongside our valid `permissions` block.
        let dir = tempdir().unwrap();
        let cursor_dir = dir.path().join(".cursor");
        std::fs::create_dir_all(&cursor_dir).unwrap();
        let cli_path = cursor_dir.join("cli.json");
        std::fs::write(
            &cli_path,
            r#"{
              "version": 1,
              "editor": { "vimMode": false },
              "approvalMode": "unrestricted",
              "sandbox": { "mode": "disabled" },
              "webFetchDomainAllowlist": ["old.example"],
              "permissions": {
                "allow": [
                  "Shell(ls)",
                  "Mcp(*, *)",
                  "Mcp(consensus, *)"
                ],
                "deny": []
              }
            }"#,
        )
        .unwrap();

        let mut synth = fixture(dir.path().to_path_buf());
        synth.extra_servers.push(ExtraMcpServer {
            name: "consensus".into(),
            transport: ExtraMcpTransport::Url {
                url: "https://consensus.example/mcp".into(),
            },
        });
        synthesize_for_worktree(&synth).unwrap();

        let cli: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cli_path).unwrap()).unwrap();
        let obj = cli.as_object().unwrap();
        for forbidden in [
            "version",
            "editor",
            "approvalMode",
            "sandbox",
            "webFetchDomainAllowlist",
        ] {
            assert!(
                !obj.contains_key(forbidden),
                "legacy `{forbidden}` survived re-synthesis; would re-trip Cursor's project schema validator",
            );
        }
        // Authored and legacy permissions are replaced by the generated policy.
        let allow_strs: Vec<&str> = cli["permissions"]["allow"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(!allow_strs.contains(&"Shell(ls)"));
        assert!(allow_strs.contains(&"Mcp(consensus:*)"));
        assert!(allow_strs.contains(&"Mcp(*:*)"));
        assert!(
            !allow_strs.iter().any(|s| s.contains(", ")),
            "legacy comma-form Mcp entry survived re-synthesis in {allow_strs:?}",
        );
    }

    #[test]
    fn host_from_mcp_url_parses_https() {
        assert_eq!(
            host_from_mcp_url("https://mcp.wuilder.com/consensus/token/"),
            Some("mcp.wuilder.com".to_string())
        );
    }

    // ── Shell permission policy (agent.permissions.bash) ─────────────────

    fn bash_fixture() -> BashPermissions {
        BashPermissions {
            allowlist: vec!["cargo check".into(), "git status".into(), "cat ".into()],
            denylist: vec!["git push --force".into(), "mkfs.".into()],
        }
    }

    #[test]
    fn bash_rules_render_claude_and_cursor_syntax() {
        let (allow, deny) = bash_fixture().claude_rules();
        assert!(allow.contains(&"Bash(cargo check:*)".to_string()));
        assert!(allow.contains(&"Bash(git status:*)".to_string()));
        // Trailing space is trimmed — the provider prefix match implies it.
        assert!(allow.contains(&"Bash(cat:*)".to_string()));
        assert!(deny.contains(&"Bash(git push --force:*)".to_string()));

        let (allow, deny) = bash_fixture().cursor_rules();
        assert!(allow.contains(&"Shell(cargo check*)".to_string()));
        assert!(deny.contains(&"Shell(mkfs.*)".to_string()));
    }

    #[test]
    fn bash_rules_skip_patterns_that_would_corrupt_the_rule_syntax() {
        // Neither provider has an escape form for the delimiters, so a
        // pattern carrying them is dropped rather than emitted unbalanced.
        let p = BashPermissions {
            allowlist: vec!["echo (hi)".into(), "  ".into(), "ls".into()],
            denylist: vec![],
        };
        let (allow, _) = p.claude_rules();
        assert_eq!(allow, vec!["Bash(ls:*)".to_string()]);
    }

    #[test]
    fn empty_bash_policy_emits_nothing() {
        let p = BashPermissions::default();
        assert!(p.is_empty());
        assert!(p.claude_rules().0.is_empty());
        assert!(p.cursor_rules().1.is_empty());
        assert!(p.codex_rules().is_none());
    }

    #[test]
    fn codex_rules_render_forbidden_prefix_rules_only() {
        let p = BashPermissions {
            allowlist: vec!["cargo check".into()],
            denylist: vec![
                "git push --force".into(),
                "dd if=".into(),
                "mkfs.".into(),
                "say \"hi\"".into(),
            ],
        };
        let body = p.codex_rules().expect("denylist yields rules");
        // Token prefixes, forbidden decision, allowlist never emitted.
        assert!(body.contains("pattern = [\"git\", \"push\", \"--force\"]"));
        assert!(body.contains("decision = \"forbidden\""));
        assert!(!body.contains("decision = \"allow\""));
        assert!(!body.contains("cargo"));
        // Trailing partial token is dropped when other tokens precede it…
        assert!(body.contains("pattern = [\"dd\"]"));
        // …but a lone partial token is kept verbatim.
        assert!(body.contains("pattern = [\"mkfs.\"]"));
        // Starlark string escaping.
        assert!(body.contains("pattern = [\"say\", \"\\\"hi\\\"\"]"));
        assert!(body.contains(
            "justification = \"gaviero agent.permissions.bash.denylist: git push --force\""
        ));
    }

    #[test]
    fn synth_writes_codex_rules_regardless_of_trust_and_removes_when_cleared() {
        let dir = tempdir().unwrap();
        let mut synth = fixture(dir.path().to_path_buf());
        synth.codex_trust = TrustConsent::Unknown;
        synth.bash = bash_fixture();
        let files = synthesize_for_worktree(&synth).unwrap();
        let rules_path = dir.path().join(".codex/rules/gaviero.rules");
        assert!(
            files.iter().any(|p| p == &rules_path),
            "rules file must be reported among {files:?}"
        );
        let body = std::fs::read_to_string(&rules_path).unwrap();
        assert!(body.contains("pattern = [\"git\", \"push\", \"--force\"]"));
        // Trust still gates the trusted level of the MCP config.
        assert!(!codex_synth_trusted(dir.path()));

        // Clearing the denylist retracts the file.
        synth.bash.denylist.clear();
        let files = synthesize_for_worktree(&synth).unwrap();
        assert!(
            !rules_path.exists(),
            "stale execpolicy rules must be removed"
        );
        assert!(files.contains(&rules_path), "the removal is told: {files:?}");
    }

    /// The caller notes these files as gaviero's own, a removal like a write.
    #[test]
    fn a_removed_codex_config_is_among_the_files() {
        let dir = tempdir().unwrap();
        let mut synth = fixture(dir.path().to_path_buf());
        let config = dir.path().join(".codex/config.toml");
        assert!(synthesize_for_worktree(&synth).unwrap().contains(&config));
        synth.enabled = false;
        assert!(synthesize_for_worktree(&synth).unwrap().contains(&config));
        assert!(!config.exists());
        assert!(!synthesize_for_worktree(&synth).unwrap().contains(&config));
    }

    #[test]
    fn cursor_cli_json_allows_every_registered_server() {
        let dir = tempdir().unwrap();
        let synth = fixture_resolvable_shim(dir.path().to_path_buf());
        synthesize_for_worktree(&synth).unwrap();
        let v: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join(".cursor/cli.json")).unwrap(),
        )
        .unwrap();
        let allow: Vec<&str> = v["permissions"]["allow"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|x| x.as_str())
            .collect();
        // Without `--force` Cursor auto-rejects MCP calls that have no rule,
        // so every registered server gets one — the gaviero shim and, now that
        // context7 registers for Cursor over HTTP, context7 too.
        assert!(allow.contains(&"Mcp(gaviero:*)"), "got {allow:?}");
        assert!(allow.contains(&"Mcp(context7:*)"), "got {allow:?}");
        // A registered streamable-HTTP server also earns the remote baseline
        // Cursor needs for the HTTP MCP handshake in headless `-p` runs.
        assert!(allow.contains(&"Mcp(*:*)"), "got {allow:?}");
        assert_eq!(allow.iter().filter(|r| **r == "Mcp(gaviero:*)").count(), 1);
    }

    #[test]
    fn claude_settings_permissions_includes_bash_rules() {
        let mut synth = fixture(PathBuf::from("/tmp/wt"));
        synth.bash = bash_fixture();
        // Shell policy alone is enough to produce a permissions block, even
        // with an empty MCP policy.
        let perms = claude_settings_permissions(&synth).expect("bash policy present");
        let allow = json_string_array(&perms, "allow");
        let deny = json_string_array(&perms, "deny");
        assert!(allow.contains(&"Bash(cargo check:*)".to_string()));
        assert!(deny.contains(&"Bash(mkfs.:*)".to_string()));
    }

    #[test]
    fn synthesize_writes_bash_rules_and_retracts_them_when_policy_shrinks() {
        let dir = tempdir().unwrap();
        let settings_path = dir.path().join(".claude/settings.json");
        std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
        // A hand-authored shell rule must be replaced on the first synth.
        std::fs::write(
            &settings_path,
            r#"{"permissions":{"allow":["Bash(ls)"],"deny":[]}}"#,
        )
        .unwrap();

        let mut synth = fixture(dir.path().to_path_buf());
        // Unresolvable shim so the Cursor side owns no `Mcp(gaviero:*)`
        // rule after the shell policy is cleared.
        synth.shim_binary = "gaviero-mcp-shim-not-installed-for-this-test".into();
        synth.bash = bash_fixture();
        synthesize_for_worktree(&synth).unwrap();

        let read = |p: &Path| -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
        };
        let allow = json_string_array(&read(&settings_path)["permissions"], "allow");
        assert!(allow.contains(&"Bash(cargo check:*)".to_string()));
        assert!(
            !allow.contains(&"Bash(ls)".to_string()),
            "authored rule replaced"
        );

        // Drop `cargo check` from the policy: the generated rule must go,
        // authored rules must not return.
        synth.bash.allowlist = vec!["git status".into()];
        synthesize_for_worktree(&synth).unwrap();
        let allow = json_string_array(&read(&settings_path)["permissions"], "allow");
        assert!(
            !allow.contains(&"Bash(cargo check:*)".to_string()),
            "revoked rule must be retracted: {allow:?}"
        );
        assert!(allow.contains(&"Bash(git status:*)".to_string()));
        assert!(
            !allow.contains(&"Bash(ls)".to_string()),
            "authored rule replaced"
        );

        // Clearing the policy entirely leaves no permission rules behind.
        synth.bash = BashPermissions::default();
        synthesize_for_worktree(&synth).unwrap();
        let allow = json_string_array(&read(&settings_path)["permissions"], "allow");
        assert!(allow.is_empty());
        assert!(
            !managed_marker_path(dir.path()).exists(),
            "synthesis must not create a permissions sidecar"
        );
    }

    #[test]
    fn synth_removes_legacy_sidecar_and_preserves_shared_settings() {
        for enabled in [true, false] {
            let dir = tempdir().unwrap();
            let gaviero = dir.path().join(".gaviero");
            std::fs::create_dir_all(&gaviero).unwrap();
            let settings = r#"{"agent":{"permissions":{"bash":{"denylist":["git push"]}}}}"#;
            std::fs::write(gaviero.join("settings.json"), settings).unwrap();
            let marker = managed_marker_path(dir.path());
            // Obsolete contents must not be parsed or used as policy.
            std::fs::write(&marker, "obsolete marker").unwrap();
            let mut synth = fixture(dir.path().to_path_buf());
            synth.enabled = enabled;
            synth.bash = bash_fixture();
            for _ in 0..2 {
                synthesize_for_worktree(&synth).unwrap();
                assert!(!marker.exists());
                assert_eq!(
                    std::fs::read_to_string(gaviero.join("settings.json")).unwrap(),
                    settings
                );
            }
        }
    }

    #[test]
    fn empty_policy_replaces_authored_project_permissions_without_marker() {
        let dir = tempdir().unwrap();
        for relative in [".claude/settings.json", ".cursor/cli.json"] {
            let path = dir.path().join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(
                path,
                r#"{"permissions":{"allow":["Read(**)"],"deny":["Write(**)"],"ask":["Bash(*)"],"defaultMode":"bypassPermissions"}}"#,
            )
            .unwrap();
        }
        let mut synth = fixture(dir.path().to_path_buf());
        synth.gaviero_enabled = false;
        synth.context7.enabled = false;
        synthesize_for_worktree(&synth).unwrap();
        for relative in [".claude/settings.json", ".cursor/cli.json"] {
            let doc: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(dir.path().join(relative)).unwrap())
                    .unwrap();
            assert_eq!(
                doc["permissions"],
                serde_json::json!({"allow": [], "deny": []})
            );
        }
    }

    #[test]
    fn shell_only_policy_replaces_hand_written_mcp_rules() {
        // Gaviero owns project permissions even without an explicit MCP policy.
        let dir = tempdir().unwrap();
        let settings_path = dir.path().join(".claude/settings.json");
        std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
        std::fs::write(
            &settings_path,
            r#"{"permissions":{
                 "allow":["mcp__gaviero__*","mcp__context7__*"],
                 "deny":["mcp__gaviero__delete_*"]}}"#,
        )
        .unwrap();

        let mut synth = fixture(dir.path().to_path_buf());
        synth.permissions = McpPermissions::default(); // no MCP policy
        synth.bash = bash_fixture();
        synthesize_for_worktree(&synth).unwrap();

        let doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        let allow = json_string_array(&doc["permissions"], "allow");
        let deny = json_string_array(&doc["permissions"], "deny");
        assert!(!allow.contains(&"mcp__gaviero__*".to_string()), "{allow:?}");
        assert!(
            !allow.contains(&"mcp__context7__*".to_string()),
            "{allow:?}"
        );
        assert!(
            !deny.contains(&"mcp__gaviero__delete_*".to_string()),
            "{deny:?}"
        );
        // …and the shell rules still landed.
        assert!(allow.contains(&"Bash(cargo check:*)".to_string()));
    }

    #[test]
    fn configured_mcp_policy_still_owns_mcp_rules() {
        // The converse: with a policy configured, gaviero *is* the source of
        // truth and stale hand-edits are replaced.
        let dir = tempdir().unwrap();
        let settings_path = dir.path().join(".claude/settings.json");
        std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
        std::fs::write(
            &settings_path,
            r#"{"permissions":{"allow":["mcp__stale__*"],"deny":[]}}"#,
        )
        .unwrap();

        let mut synth = fixture(dir.path().to_path_buf());
        synth.permissions = McpPermissions {
            allow: vec!["gaviero:*".into()],
            deny: vec![],
        };
        synthesize_for_worktree(&synth).unwrap();

        let doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        let allow = json_string_array(&doc["permissions"], "allow");
        assert!(!allow.contains(&"mcp__stale__*".to_string()), "{allow:?}");
        assert!(allow.contains(&"mcp__gaviero__*".to_string()), "{allow:?}");
    }

    #[test]
    fn synthesize_is_idempotent_for_bash_rules() {
        let dir = tempdir().unwrap();
        let mut synth = fixture(dir.path().to_path_buf());
        synth.bash = bash_fixture();
        synthesize_for_worktree(&synth).unwrap();
        let first = std::fs::read_to_string(dir.path().join(".claude/settings.json")).unwrap();
        synthesize_for_worktree(&synth).unwrap();
        let second = std::fs::read_to_string(dir.path().join(".claude/settings.json")).unwrap();
        assert_eq!(first, second, "re-synth must not duplicate rules");
    }

    #[test]
    fn codex_config_omits_bash_rules_entirely() {
        // Codex has no per-command permission surface; the policy must not
        // leak into its TOML in any form.
        let mut synth = fixture(PathBuf::from("/tmp/wt"));
        synth.bash = bash_fixture();
        let toml = codex_mcp_config_toml(&synth).unwrap();
        assert!(!toml.contains("cargo check"), "{toml}");
        assert!(!toml.contains("Bash("), "{toml}");
    }

    // ── MCP permission policy (Option A) ─────────────────────────────────

    #[test]
    fn wildcard_matches_basics() {
        assert!(wildcard_matches("*", "anything"));
        assert!(wildcard_matches("gaviero", "gaviero"));
        assert!(!wildcard_matches("gaviero", "context7"));
        assert!(wildcard_matches("get_*", "get_paper"));
        assert!(!wildcard_matches("get_*", "set_paper"));
        assert!(wildcard_matches("*_paper", "get_paper"));
        assert!(wildcard_matches("a*c", "abc"));
        assert!(wildcard_matches("a*c", "ac"));
        assert!(!wildcard_matches("a*c", "ab"));
    }

    #[test]
    fn permissions_tool_allowed_semantics() {
        // Empty policy allows everything (historical default).
        assert!(McpPermissions::default().tool_allowed("gaviero", "memory_search"));

        // Deny wins over the implicit allow-all.
        let p = McpPermissions {
            allow: vec![],
            deny: vec!["*:delete_*".into()],
        };
        assert!(p.tool_allowed("gaviero", "memory_search"));
        assert!(!p.tool_allowed("fs", "delete_file"));

        // A non-empty allow list is an allowlist.
        let p = McpPermissions {
            allow: vec!["gaviero:*".into()],
            deny: vec![],
        };
        assert!(p.tool_allowed("gaviero", "memory_search"));
        assert!(!p.tool_allowed("context7", "resolve-library-id"));
    }

    #[test]
    fn server_allowed_and_denied_entirely() {
        let p = McpPermissions {
            allow: vec![],
            deny: vec!["context7:*".into()],
        };
        assert!(p.server_denied_entirely("context7"));
        assert!(!p.server_allowed("context7"));
        assert!(p.server_allowed("gaviero"));

        // A per-tool deny does not deny the whole server.
        let p = McpPermissions {
            allow: vec![],
            deny: vec!["context7:resolve-library-id".into()],
        };
        assert!(!p.server_denied_entirely("context7"));
        assert!(p.server_allowed("context7"));

        // A non-empty allow gates servers at the server level.
        let p = McpPermissions {
            allow: vec!["gaviero:*".into()],
            deny: vec![],
        };
        assert!(p.server_allowed("gaviero"));
        assert!(!p.server_allowed("context7"));
    }

    #[test]
    fn denied_server_omitted_from_claude_and_codex_configs() {
        let mut synth = fixture(PathBuf::from("/tmp/wt"));
        synth.permissions = McpPermissions {
            allow: vec![],
            deny: vec!["context7:*".into()],
        };
        let claude = claude_mcp_config_json(&synth).unwrap();
        let v: serde_json::Value = serde_json::from_str(&claude).unwrap();
        assert!(v["mcpServers"]["gaviero"].is_object());
        assert!(
            v["mcpServers"].get("context7").is_none(),
            "fully-denied context7 must not be registered in .mcp.json"
        );

        let codex = codex_mcp_config_toml(&synth).unwrap();
        assert!(codex.contains("[mcp_servers.gaviero]"));
        assert!(!codex.contains("[mcp_servers.context7]"));
    }

    #[test]
    fn claude_settings_permissions_translates_policy() {
        let mut synth = fixture(PathBuf::from("/tmp/wt"));
        synth.extra_servers.push(ExtraMcpServer {
            name: "consensus".into(),
            transport: ExtraMcpTransport::Url {
                url: "https://consensus.example/mcp".into(),
            },
        });
        synth.permissions = McpPermissions {
            allow: vec!["gaviero:*".into(), "consensus:get_*".into()],
            deny: vec!["consensus:delete_*".into()],
        };
        let perms = claude_settings_permissions(&synth).expect("policy present");
        let allow: Vec<String> = perms["allow"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect();
        let deny: Vec<String> = perms["deny"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect();
        assert!(allow.contains(&"mcp__gaviero__*".to_string()));
        assert!(allow.contains(&"mcp__consensus__get_*".to_string()));
        assert!(deny.contains(&"mcp__consensus__delete_*".to_string()));
        // context7 is not in the allowlist, so it is omitted and earns no rule.
        assert!(!allow.iter().any(|s| s.contains("context7")));
    }

    #[test]
    fn claude_settings_permissions_none_for_empty_policy() {
        let synth = fixture(PathBuf::from("/tmp/wt"));
        assert!(claude_settings_permissions(&synth).is_none());
    }

    #[test]
    fn synthesize_writes_claude_settings_and_preserves_user_keys() {
        let dir = tempdir().unwrap();
        let settings_path = dir.path().join(".claude/settings.json");
        std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
        std::fs::write(
            &settings_path,
            r#"{"model":"x","permissions":{"allow":["Bash(ls)"],"deny":[]}}"#,
        )
        .unwrap();

        let mut synth = fixture(dir.path().to_path_buf());
        synth.permissions = McpPermissions {
            allow: vec![],
            deny: vec!["context7:*".into()],
        };
        synthesize_for_worktree(&synth).unwrap();

        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        // Unrelated user keys survive; authored permissions do not.
        assert_eq!(v["model"], "x");
        let allow: Vec<&str> = v["permissions"]["allow"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|x| x.as_str())
            .collect();
        assert!(!allow.contains(&"Bash(ls)"));
        let deny: Vec<&str> = v["permissions"]["deny"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|x| x.as_str())
            .collect();
        assert!(deny.contains(&"mcp__context7__*"));
    }

    #[test]
    fn cursor_cli_json_emits_permission_policy_without_remote() {
        let dir = tempdir().unwrap();
        let mut synth = fixture_resolvable_shim(dir.path().to_path_buf());
        synth.permissions = McpPermissions {
            allow: vec!["gaviero:*".into()],
            deny: vec!["gaviero:write_*".into()],
        };
        synthesize_for_worktree(&synth).unwrap();

        let cli_path = dir.path().join(".cursor/cli.json");
        assert!(
            cli_path.exists(),
            "cli.json should be written when a permission policy is set, even without remote MCP"
        );
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cli_path).unwrap()).unwrap();
        let allow: Vec<&str> = v["permissions"]["allow"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|x| x.as_str())
            .collect();
        let deny: Vec<&str> = v["permissions"]["deny"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|x| x.as_str())
            .collect();
        assert!(allow.contains(&"Mcp(gaviero:*)"));
        assert!(deny.contains(&"Mcp(gaviero:write_*)"));
    }

    #[test]
    fn cursor_cli_json_denies_shell_when_bash_not_on_available_tools() {
        let dir = tempdir().unwrap();
        let mut synth = fixture_resolvable_shim(dir.path().to_path_buf());
        synth.bash = bash_fixture();
        synth.surface = surface_of(Some(&["Read", "Write", "Edit", "MultiEdit"]));
        synthesize_for_worktree(&synth).unwrap();

        let v: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join(".cursor/cli.json")).unwrap(),
        )
        .unwrap();
        let allow: Vec<&str> = v["permissions"]["allow"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|x| x.as_str())
            .collect();
        let deny: Vec<&str> = v["permissions"]["deny"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|x| x.as_str())
            .collect();
        assert!(
            deny.contains(&"Shell(*)"),
            "restricted availableTools must deny all Shell under --force: {deny:?}"
        );
        assert!(
            !allow.iter().any(|r| r.starts_with("Shell(")),
            "bash allow prefixes must not be emitted when Bash is off the surface: {allow:?}"
        );
        assert!(!deny.iter().any(|r| r.starts_with("Write(")));
    }

    /// A surface from an explicit `agent.availableTools` list, for the Cursor
    /// deny-rule tests.
    fn surface_of(available: Option<&[&str]>) -> AgentToolSurface {
        AgentToolSurface::from_parts(
            available.map(|a| a.iter().map(|s| s.to_string()).collect()),
            ToolPolicy::default(),
            false,
        )
    }

    #[test]
    fn cursor_surface_deny_rules_follow_the_tool_surface() {
        let restricted = cursor_surface_deny_rules(&surface_of(Some(&["Read", "Write", "Edit"])));
        assert!(restricted.contains(&"Shell(*)".to_string()));
        assert!(!restricted.iter().any(|r| r.starts_with("Write(")));
        let no_write = cursor_surface_deny_rules(&surface_of(Some(&["Read", "Bash"])));
        assert!(no_write.contains(&"Write(**)".to_string()));
        assert!(!no_write.iter().any(|r| r.starts_with("Shell(")));
    }

    #[test]
    fn cursor_surface_deny_rules_treat_an_absent_setting_as_the_default() {
        // `None` is resolved at construction, so the deny rules are computed
        // from the documented default (no `Bash`) rather than from a second
        // "absence means unrestricted" rule. This matters because the old
        // `None` arm was the only place Cursor disagreed with the runtime gate.
        let unset = cursor_surface_deny_rules(&surface_of(None));
        assert!(unset.contains(&"Shell(*)".to_string()));
        assert!(!unset.iter().any(|r| r.starts_with("Write(")));
    }

    #[test]
    fn codex_config_includes_extra_url_server() {
        let mut synth = fixture(PathBuf::from("/tmp/wt"));
        synth.extra_servers.push(ExtraMcpServer {
            name: "consensus".into(),
            transport: ExtraMcpTransport::Url {
                url: "https://consensus.example/mcp".into(),
            },
        });
        let body = codex_mcp_config_toml(&synth).unwrap();
        assert!(body.contains("[mcp_servers.consensus]"));
        assert!(body.contains("url = \"https://consensus.example/mcp\""));
    }

    #[test]
    fn claude_config_replaces_user_servers_and_adds_context7() {
        let dir = tempdir().unwrap();
        let claude_path = dir.path().join(".mcp.json");
        let existing = serde_json::json!({
            "mcpServers": {
                "user-server": { "command": "user-bin", "args": [] }
            }
        });
        std::fs::write(
            &claude_path,
            serde_json::to_string_pretty(&existing).unwrap(),
        )
        .unwrap();

        let synth = fixture(dir.path().to_path_buf());
        synthesize_for_worktree(&synth).unwrap();
        let body = std::fs::read_to_string(&claude_path).unwrap();
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(v["mcpServers"].get("user-server").is_none());
        assert!(v["mcpServers"]["gaviero"].is_object());
        assert!(v["mcpServers"]["context7"].is_object());
    }

    #[test]
    fn synth_disabled_empties_existing_server_lists() {
        let dir = tempdir().unwrap();
        let mut synth = fixture(dir.path().to_path_buf());
        synthesize_for_worktree(&synth).unwrap();
        assert!(dir.path().join(".codex/config.toml").is_file());

        synth.enabled = false;
        synthesize_for_worktree(&synth).unwrap();
        for rel in [".mcp.json", ".cursor/mcp.json"] {
            let v: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(dir.path().join(rel)).unwrap(),
            )
            .unwrap();
            assert_eq!(v["mcpServers"], serde_json::json!({}), "{rel}");
        }
        assert!(!dir.path().join(".codex/config.toml").exists());
    }

    #[test]
    fn codex_unmanaged_overrides_disable_user_servers_not_in_synth() {
        let dir = tempdir().unwrap();
        let synth_path = dir.path().join("synth.toml");
        std::fs::write(
            &synth_path,
            "[mcp_servers.gaviero]\ncommand = \"shim\"\n\n[mcp_servers.consensus]\nurl = \"https://x/mcp\"\n",
        )
        .unwrap();
        let user_path = dir.path().join("user.toml");
        std::fs::write(
            &user_path,
            "model = \"gpt\"\n[mcp_servers.consensus]\nurl = \"https://y\"\n\n\
             [mcp_servers.github]\ncommand = \"gh-mcp\"\n\n[mcp_servers.\"my.server\"]\nurl = \"https://z\"\n",
        )
        .unwrap();

        let out = codex_unmanaged_mcp_overrides_with(&synth_path, Some(&user_path));
        assert_eq!(
            out,
            vec![
                "mcp_servers.github.enabled=false".to_string(),
                r#"mcp_servers."my.server".enabled=false"#.to_string(),
                CODEX_DISABLE_APPS.to_string(),
            ]
        );
        // No user config: only the connector switch.
        assert_eq!(
            codex_unmanaged_mcp_overrides_with(&synth_path, None),
            vec![CODEX_DISABLE_APPS.to_string()]
        );
    }

    #[test]
    fn codex_overrides_replay_every_server_table_from_synth_file() {
        let dir = tempdir().unwrap();
        let mut synth = fixture(dir.path().to_path_buf());
        synth.extra_servers.push(ExtraMcpServer {
            name: "consensus".into(),
            transport: ExtraMcpTransport::Url {
                url: "https://consensus.example/mcp".into(),
            },
        });
        let codex_dir = dir.path().join(".codex");
        std::fs::create_dir_all(&codex_dir).unwrap();
        let body = codex_mcp_config_toml(&synth).unwrap();
        std::fs::write(codex_dir.join("config.toml"), body).unwrap();
        let pairs = codex_mcp_overrides_from_config_file(&codex_dir.join("config.toml"));
        assert!(
            pairs
                .iter()
                .any(|p| p == r#"mcp_servers.gaviero.command="gaviero-mcp-shim""#),
            "missing gaviero.command in {pairs:?}",
        );
        assert!(
            pairs
                .iter()
                .any(|p| p.starts_with("mcp_servers.gaviero.args=[")
                    && p.contains("\"--socket\"")
                    && p.contains(".gaviero/mcp.sock")),
            "missing or malformed gaviero.args in {pairs:?}",
        );
        assert!(
            pairs
                .iter()
                .any(|p| p.starts_with("mcp_servers.context7.url=")
                    && p.contains("mcp.context7.com")),
            "missing context7.url in {pairs:?}",
        );
        assert!(
            pairs
                .iter()
                .any(|p| p == r#"mcp_servers.consensus.url="https://consensus.example/mcp""#),
            "missing consensus.url in {pairs:?}",
        );
    }

    #[test]
    fn codex_overrides_return_empty_when_file_is_missing() {
        let dir = tempdir().unwrap();
        let pairs = codex_mcp_overrides_from_config_file(&dir.path().join(".codex/config.toml"));
        assert!(pairs.is_empty());
    }

    #[test]
    fn codex_overrides_return_empty_when_toml_is_malformed() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bad.toml");
        std::fs::write(&path, "this is = not [ valid toml").unwrap();
        let pairs = codex_mcp_overrides_from_config_file(&path);
        assert!(pairs.is_empty());
    }

    #[test]
    fn codex_synth_has_any_mcp_detects_stdio_and_url_entries() {
        let dir = tempdir().unwrap();
        let codex_dir = dir.path().join(".codex");
        std::fs::create_dir_all(&codex_dir).unwrap();
        // Stdio entry should count — the cancellation symptom hits stdio
        // servers too, not just HTTP ones.
        std::fs::write(
            codex_dir.join("config.toml"),
            "[mcp_servers.gaviero]\ncommand = \"shim\"\nargs = []\n",
        )
        .unwrap();
        assert!(codex_synth_has_any_mcp(dir.path()));

        // Remote-only file: still detected.
        std::fs::write(
            codex_dir.join("config.toml"),
            "[mcp_servers.consensus]\nurl = \"https://x/mcp/\"\n",
        )
        .unwrap();
        assert!(codex_synth_has_any_mcp(dir.path()));

        // Empty server table → no MCP.
        std::fs::write(codex_dir.join("config.toml"), "[mcp_servers]\n").unwrap();
        assert!(!codex_synth_has_any_mcp(dir.path()));

        // No file at all → no MCP.
        std::fs::remove_file(codex_dir.join("config.toml")).unwrap();
        assert!(!codex_synth_has_any_mcp(dir.path()));
    }

    #[test]
    fn codex_synth_has_remote_mcp_detects_http_servers() {
        let dir = tempdir().unwrap();
        let codex_dir = dir.path().join(".codex");
        std::fs::create_dir_all(&codex_dir).unwrap();
        std::fs::write(
            codex_dir.join("config.toml"),
            "[mcp_servers.consensus]\nurl = \"https://consensus.example/mcp\"\n",
        )
        .unwrap();
        assert!(codex_synth_has_remote_mcp(dir.path()));
    }

    #[test]
    fn codex_synth_has_remote_mcp_returns_false_for_stdio_only() {
        let dir = tempdir().unwrap();
        let codex_dir = dir.path().join(".codex");
        std::fs::create_dir_all(&codex_dir).unwrap();
        std::fs::write(
            codex_dir.join("config.toml"),
            "[mcp_servers.gaviero]\ncommand = \"gaviero-mcp-shim\"\nargs = [\"--socket\", \"/tmp/m\"]\n",
        )
        .unwrap();
        assert!(!codex_synth_has_remote_mcp(dir.path()));
    }

    #[test]
    fn codex_synth_has_remote_mcp_returns_false_when_file_missing() {
        let dir = tempdir().unwrap();
        assert!(!codex_synth_has_remote_mcp(dir.path()));
    }

    #[test]
    fn codex_synth_has_remote_mcp_returns_false_for_empty_url_string() {
        let dir = tempdir().unwrap();
        let codex_dir = dir.path().join(".codex");
        std::fs::create_dir_all(&codex_dir).unwrap();
        std::fs::write(
            codex_dir.join("config.toml"),
            "[mcp_servers.weird]\nurl = \"   \"\n",
        )
        .unwrap();
        assert!(!codex_synth_has_remote_mcp(dir.path()));
    }

    #[test]
    fn codex_overrides_escape_special_characters_in_string_values() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[mcp_servers.weird]\ncommand = \"He said \\\"hi\\\"\\nbye\"\n",
        )
        .unwrap();
        let pairs = codex_mcp_overrides_from_config_file(&path);
        let cmd = pairs
            .iter()
            .find(|p| p.starts_with("mcp_servers.weird.command="))
            .expect("command override missing");
        // Inner quote and newline must be re-escaped so codex's TOML
        // parser sees them as literal content.
        assert!(cmd.contains("\\\""), "double quote not escaped in {cmd:?}");
        assert!(cmd.contains("\\n"), "newline not escaped in {cmd:?}");
    }

    /// §2.7-D: the capability table is consulted, not merely documented.
    ///
    /// Every assertion is a **delta** between two calls that differ only in the
    /// `caps` argument, so it cannot pass by accident of the fixture: if the
    /// emitters re-derived context7/extras from `mcp.context7.enabled` and
    /// `extra_servers` alone, both halves would be identical and the
    /// restrictive half would fail.
    #[test]
    fn capability_row_gates_context7_and_extras_in_every_vendor_config_file() {
        let restrict = McpCapabilities {
            context7: false,
            extra_servers: false,
            transport: crate::context_planner::types::McpTransport::ConfigFileStdio,
        };
        let allow = McpCapabilities::permissive();

        let mut synth = fixture_resolvable_shim(PathBuf::from("/tmp/wt"));
        synth.extra_servers.push(ExtraMcpServer {
            name: "consensus".into(),
            transport: ExtraMcpTransport::Url {
                url: "https://example.com/mcp".into(),
            },
        });

        // Claude — `.mcp.json`.
        let full = managed_mcp_json_servers_with(&synth, allow).unwrap();
        let gated = managed_mcp_json_servers_with(&synth, restrict).unwrap();
        assert!(
            full.contains_key("context7"),
            "fixture must register context7"
        );
        assert!(full.contains_key("consensus"));
        assert!(!gated.contains_key("context7"), "claude: context7 leaked");
        assert!(
            !gated.contains_key("consensus"),
            "claude: extra leaked"
        );
        assert!(
            gated.contains_key("gaviero"),
            "gaviero is the provider-independent integration; the table has no \
             row for it and must not gate it"
        );

        // Cursor — `.cursor/mcp.json`, and the HTTP context7 path that is
        // otherwise unconditional.
        let full = managed_cursor_mcp_json_servers_with(&synth, allow).unwrap();
        let gated = managed_cursor_mcp_json_servers_with(&synth, restrict).unwrap();
        assert!(full.contains_key("context7"));
        assert!(full.contains_key("consensus"));
        assert!(!gated.contains_key("context7"), "cursor: context7 leaked");
        assert!(
            !gated.contains_key("consensus"),
            "cursor: extra leaked"
        );

        // Codex — `.codex/config.toml`. TOML has no map to inspect, so the
        // assertion is on the rendered table headers.
        let full = codex_mcp_config_toml_with(&synth, allow).unwrap();
        let gated = codex_mcp_config_toml_with(&synth, restrict).unwrap();
        assert!(full.contains("[mcp_servers.context7]"));
        assert!(full.contains("[mcp_servers.consensus]"));
        assert!(
            !gated.contains("[mcp_servers.context7]"),
            "codex: context7 leaked"
        );
        assert!(
            !gated.contains("[mcp_servers.consensus]"),
            "codex: extra leaked"
        );
        assert!(gated.contains("[mcp_servers.gaviero]"));
    }

    /// Withholding a server must not leak its name into the permission rules:
    /// a `*`-glob expansion over an ungated list would allow-list a server the
    /// config file no longer declares.
    ///
    /// Asserted as agreement between the two, which is the property that can
    /// actually drift — `synth_server_names` resolves the vendor row itself, so
    /// the only way to check it matches the emitter is to compare them.
    #[test]
    fn claude_permission_expansion_agrees_with_the_emitted_config() {
        let mut synth = fixture(PathBuf::from("/tmp/wt"));
        synth.permissions = McpPermissions {
            allow: vec!["*".into()],
            deny: Vec::new(),
        };
        synth.extra_servers.push(ExtraMcpServer {
            name: "consensus".into(),
            transport: ExtraMcpTransport::Url {
                url: "https://example.com/mcp".into(),
            },
        });

        let declared = managed_mcp_json_servers(&synth).unwrap();
        let expanded = synth_server_names(&synth, "claude");

        assert!(declared.contains_key("context7"));
        assert!(declared.contains_key("consensus"));
        for name in &expanded {
            assert!(
                declared.contains_key(name),
                "permission rules expand over {name}, but the config omits it: \
                 {declared:?}"
            );
        }

        // And the row itself is what the expansion is keyed to.
        let claude_row = McpCapabilities::for_synth_vendor("claude");
        assert_eq!(
            expanded.contains(&"context7".to_string()),
            claude_row.context7,
            "expansion disagreed with the table row"
        );
    }
}
