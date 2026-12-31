//! In-process API tool-agent harness (DeepSeek V4 Pro plan).
//!
//! This is gaviero's first in-process agent loop: the host calls an
//! OpenAI-compatible chat API, executes the tools the model requests
//! *in-process*, feeds results back, and repeats. The Claude/Codex/Cursor CLIs
//! bring their own loop as subprocesses; here the host owns it. Built as a
//! reusable harness over the [`ApiClient`] trait so the next API provider only
//! implements the trait.
//!
//! **PR-7 (this milestone):** the gaviero MCP retrieval tools (`memory_search`,
//! `blast_radius`, `node_doc`, `repo_outline`, `symbol_search`, `symbol_doc`, …)
//! are callable from the in-process loop — see [`tools::mcp`]. They were
//! previously a follow-up for API providers, which left `deepseek:` and
//! `ollama:` reading the filesystem by hand while the system prompt instructed
//! them to call `blast_radius(path)` they could not reach.

mod agent_loop;
mod attachments;
pub mod client;
pub mod config;
mod conversation;
mod loading;
pub(crate) mod mcp_servers;
pub mod policy;
mod replay;
mod shell_words;
pub(crate) mod shell_writes;
mod snapshot;
pub mod swarm;
pub mod tools;
mod transcript;

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use tokio::sync::Mutex as TokioMutex;

use anyhow::Result;
use futures::Stream;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::context_planner::{ContinuityHandle, ContinuityMode, ProviderProfile};
use crate::observer::AcpObserver;
use crate::swarm::backend::shared::{
    build_enriched_prompt, default_editor_system_prompt, render_graph_block, render_memory_block,
    render_skill_block,
};
use crate::swarm::backend::{
    Capabilities, RetrievalToolset, StopReason, TokenUsage, UnifiedStreamEvent,
};
use crate::types::FileScope;
use crate::write_gate::WriteGatePipeline;

use super::registry::SessionConstruction;
use super::{AgentSession, Turn};

use self::client::DeepseekClient;
use self::config::{ApiClientConfig, ApiDialect};
use self::policy::ToolPolicy;
use self::conversation::Conversation;
use self::replay::build_messages;
use self::snapshot::TurnSnapshot;
use self::tools::agent::AgentTool;
use self::tools::{ToolCtx, ToolRegistry};
use self::transcript::Transcript;

/// Provider-agnostic request to an [`ApiClient`].
///
/// `messages` are raw OpenAI-compatible message objects — the loop builds
/// `assistant` tool-call turns and `tool` result messages directly — and
/// `tools` is the function-schema array from the [`tools::ToolRegistry`].
#[derive(Clone, Debug)]
pub struct ApiRequest {
    pub model: String,
    pub messages: Vec<serde_json::Value>,
    pub tools: Vec<serde_json::Value>,
    pub max_tokens: Option<u32>,
    /// Reasoning effort, already mapped onto the provider's vocabulary
    /// (`low | high | max` for DeepSeek's chat API). Thinking mode is always on
    /// for gaviero, so the harness resolves a level for every request and never
    /// sends `off`.
    pub reasoning_effort: Option<String>,
}

/// Normalized event from an [`ApiClient`]. Mirrors the subset of
/// [`UnifiedStreamEvent`] an OpenAI-compatible chat stream produces.
#[derive(Clone, Debug)]
pub enum ApiEvent {
    /// Incremental visible reply text (`delta.content`).
    Text(String),
    /// Incremental reasoning / chain-of-thought text (`delta.reasoning_content`).
    Reasoning(String),
    /// A fully-assembled tool call — its `function.arguments` were reassembled
    /// across SSE fragments and parsed into [`ToolCall::args`].
    ToolCall(ToolCall),
    /// A tool call whose arguments are not valid JSON. The loop does not run
    /// it: it answers the call with `error` and what was sent, so the model
    /// can send it again.
    BadToolCall {
        id: String,
        name: String,
        raw_args: String,
        error: String,
    },
    Usage(TokenUsage),
    /// The server stopped generating at a token limit (`finish_reason:
    /// "length"`), not because the model finished. Sent before `Done`.
    Truncated,
    Done(StopReason),
    Error(String),
}

/// A model tool call. `args` is the parsed JSON object reassembled from the
/// streamed `function.arguments` fragments.
#[derive(Clone, Debug)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub args: serde_json::Value,
}

/// A chat-completions client for an OpenAI-compatible API. The harness is
/// generic over this so the next API provider (OpenAI, Gemini, Qwen, …) only
/// implements the trait — the loop, tools, and write integration are shared.
#[async_trait::async_trait]
pub trait ApiClient: Send + Sync {
    async fn complete(
        &self,
        request: ApiRequest,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ApiEvent>> + Send>>>;

    /// Ask the server what it accepts (a llama-server's `GET /props`).
    /// `None` when the server has nothing to say or could not be asked; the
    /// caller then keeps its defaults.
    async fn probe_server(&self) -> Option<crate::swarm::backend::llamacpp::ServerFacts> {
        None
    }

    /// Whether the server is up but still loading its model.
    async fn is_loading(&self) -> bool {
        false
    }
}

/// In-process tool-agent session: the multi-round loop in [`agent_loop`] over
/// the registry built from `agent.availableTools`, gaviero's MCP tools,
/// context7, the ask tool, and — connected lazily on the first turn — the
/// tools of every permitted `mcp.extraServers` entry.
///
/// Writes go straight to disk: TUI chat reviews the turn through host capture,
/// and outside it the per-turn snapshot reverts a failed turn. `write_gate` is
/// held only because every session is constructed with one.
pub struct ToolAgentSession {
    client: Arc<dyn ApiClient>,
    observer: Arc<dyn AcpObserver>,
    model: String,
    workspace_root: PathBuf,
    additional_roots: Vec<PathBuf>,
    scope: FileScope,
    tools: ToolRegistry,
    /// `agent.availableTools` names `Agent`: every turn gets one of its own.
    sub_agents: bool,
    /// Names of the gaviero MCP retrieval tools this session holds, in `tools`
    /// order. Empty when no server was threaded in or the allow-list omitted
    /// them; drives [`RetrievalToolset`] so the pull stanza matches reality.
    retrieval_tools: Vec<String>,
    limits: agent_loop::LoopLimits,
    profile: ProviderProfile,
    policy: ToolPolicy,
    /// `AgentOptions::effort`, the host-resolved default for this session.
    /// `Turn::effort` overrides it per turn; thinking mode is never disabled.
    effort: String,
    /// The server this session talks to, from `profile.provider`.
    dialect: ApiDialect,
    #[allow(dead_code)] // Option-B writes are direct-to-disk; see the struct doc
    write_gate: Arc<Mutex<WriteGatePipeline>>,
    cancel_token: CancellationToken,
    /// `AgentOptions::host_capture`: the host records and reviews the turn's
    /// changes, so writes need no turn snapshot and nothing is reverted here
    /// on error or cancel (the review shows those turns too).
    host_capture: bool,
    /// `AgentOptions::session_read_folders`: the conversation's `/add-dir`
    /// grants, readable through [`ToolCtx::confine_read`] (never writable).
    session_read_folders: Vec<PathBuf>,
    /// `AgentOptions::claims`: the turn's writer ([`ToolCtx::claims`]).
    claims: Option<Arc<crate::write_claims::ClaimWriter>>,
    /// `AgentOptions::transcript`: where this chat's tool calls are kept.
    transcript: Option<Box<crate::acp::session::TranscriptOptions>>,
    /// Whether [`Self::connect_extra_servers`] has run. Connections live in
    /// the registry's `RemoteMcpTool`s and close when the session drops.
    extra_servers_connected: bool,
    /// Whether the server has answered [`ApiClient::probe_server`]. A failed
    /// probe (server still loading, `/props` missing) is retried next turn.
    server_probed: bool,
}

impl ToolAgentSession {
    /// Construct from the registry's [`SessionConstruction`]. Resolves the
    /// [`ApiClientConfig`] of the profile's dialect (`deepseek:` → env/secrets
    /// key + api.deepseek.com; `llamacpp:` → `providers.llamacpp.baseUrl`,
    /// optional key) and builds a [`DeepseekClient`]. Resolution failure is
    /// surfaced lazily on the first turn so construction stays infallible
    /// (matches the other arms).
    pub(super) fn new(args: SessionConstruction) -> Self {
        let SessionConstruction {
            write_gate,
            observer,
            workspace_root,
            additional_roots,
            profile,
            cancel_token,
            options,
            mcp_server,
            ..
        } = args;
        let dialect = ApiDialect::from_provider(&profile.provider).unwrap_or_default();
        let config = resolve_api_config(&workspace_root, dialect);
        // Registry membership is *derived* from the tool surface rather than
        // answering "is Bash available?" a second time (Phase 3). Two
        // behaviour notes, both deliberate:
        //
        // * an unpopulated `availableTools` now yields the documented default
        //   (no `Bash`) instead of `full_chat()`;
        // * an explicit `"availableTools": []` yields an empty registry — it
        //   previously fell through to `full_chat()`, handing the most
        //   permissive tool set to the most restrictive setting.
        let surface =
            super::tool_surface::AgentToolSurface::from_agent_options(&options, &workspace_root);
        let mut tools = ToolRegistry::from_names(surface.available());
        tools.extend_web_search(surface.available(), surface.policy());
        // Gaviero's MCP retrieval tools, adapted to the in-process loop. Appended
        // after the fs/exec tools so those keep a stable position in the `tools`
        // array (prompt-cache friendliness). `extend_mcp` returns exactly the
        // names it added, which is what the pull stanza is then built from — so
        // the prompt can only ever name tools this session really holds.
        //
        // MCP visibility is the *server's* to decide: `mcp.permissions` and
        // `mcp.gavieroServer.exposedTools` were applied where the server was
        // built, and `in_process_tool_specs` returns only what survives them.
        // It must **not** be filtered by `options.available_tools` — that is the
        // Claude-shaped fs surface, no MCP tool is a member of it, and passing it
        // as an allow-list silently removed every retrieval tool. See
        // `ToolRegistry::extend_mcp`.
        let retrieval_tools = match &mcp_server {
            Some(server) => tools.extend_mcp(server),
            None => Vec::new(),
        };
        // context7 for the in-process loop (Phase 2d). A *native* tool over
        // context7's REST API rather than an MCP client — `tools/context7.rs`
        // explains why that leg needs no new dependency.
        //
        // The gate is deliberately identical to dsh's `session/new` entry: the
        // provider's table row (`context7_allowed`), the workspace's
        // `mcp.context7.enabled`, *and* `mcp.permissions`. Deriving all three
        // from the same sources is what makes "the same MCPs" a property rather
        // than three parallel implementations that can drift.
        //
        // Names are appended to `tools` but *not* to `retrieval_tools`: the pull
        // stanza describes gaviero's own memory/kb tools, and context7 is
        // external documentation. Its tools are discoverable through their own
        // schema descriptions, as they are for every other provider.
        let mut context7_tools = Vec::new();
        if profile.mcp_capabilities().context7 {
            let workspace = crate::workspace::Workspace::single_folder(workspace_root.clone());
            let ctx7 = crate::mcp::resolve_context7_config(&workspace, Some(&workspace_root));
            let permissions =
                crate::mcp::resolve_mcp_permissions(&workspace, Some(&workspace_root));
            if ctx7.enabled && permissions.server_allowed("context7") {
                context7_tools = tools.extend_context7(ctx7.rest_base());
            }
        }
        if !context7_tools.is_empty() {
            tracing::debug!(
                tools = ?context7_tools,
                "in-process session holds context7 native tools"
            );
        }
        // `AskUserQuestion` for the in-process loop (Phase 4). Registered off
        // the provider's *prompt channel*, not off `agent.availableTools`: the
        // name is not a member of that list for any provider, it is what a
        // provider gains by having a multi-choice channel. Mirrors Claude's
        // `ensure_ask_user_question` injection (`acp/session.rs`), and keeps the
        // table the single answer to "can this provider ask a question?".
        //
        // The tool's answer channel is the observer, which the loop always
        // passes (`send_turn` builds `ctx.observer` from `self.observer`); a
        // session constructed without one reports that as a tool error rather
        // than silently succeeding with no answer.
        let mut ask_tools = Vec::new();
        if profile.prompt_kind.has_multi_choice() {
            ask_tools = tools.extend_ask();
        }
        if !ask_tools.is_empty() {
            tracing::debug!(
                tools = ?ask_tools,
                "in-process session holds the ask tool"
            );
        }
        // Host-resolved shell policy (workspace cascade). Read back off the
        // surface rather than re-resolving: `from_agent_options` already
        // applied the host's policy, and a second resolution is how the two
        // views drift apart.
        let policy = surface.policy().clone();
        let host_capture = options.host_capture;
        let effort = options.effort.clone();
        let session_read_folders = options.session_read_folders.clone();
        let claims = options.claims.as_ref().map(|c| c.writer.clone());
        Self {
            client: Arc::new(DeepseekClient::new(config)),
            observer: Arc::from(observer),
            // API model id is unprefixed (`deepseek-v4-pro`); `args.model` is
            // the user-facing `deepseek:…` spec.
            model: profile.model.clone(),
            workspace_root: workspace_root.clone(),
            additional_roots,
            // Chat has no scope restriction; the swarm passes the work unit's
            // owned_paths in Phase 6.
            scope: FileScope::default(),
            tools,
            sub_agents: surface.available().iter().any(|name| name == "Agent"),
            retrieval_tools,
            limits: resolve_loop_limits(&workspace_root),
            profile,
            policy,
            effort,
            dialect,
            write_gate,
            cancel_token,
            host_capture,
            session_read_folders,
            claims,
            transcript: options.transcript,
            extra_servers_connected: false,
            server_probed: false,
        }
    }

    /// Ask a llama-server, once per session, which effort levels its template
    /// accepts and how large its context is. The levels are recorded for
    /// [`crate::swarm::backend::effort::effort_support`] under this session's
    /// model id; the context size replaces the 64K default that the
    /// conversation is fitted into. DeepSeek publishes neither here.
    async fn probe_server(&mut self) {
        if self.server_probed || self.dialect != ApiDialect::LlamaCpp {
            return;
        }
        let Some(facts) = self.client.probe_server().await else {
            return;
        };
        self.server_probed = true;
        if let Some(window) = facts.context_window {
            self.profile.max_context_tokens = Some(window);
            self.observer.on_context_window(window as u64);
        }
        tracing::debug!(
            model = %self.model,
            levels = ?facts.effort_levels,
            context_window = ?facts.context_window,
            "llama-server reported its effort levels and context size"
        );
        crate::swarm::backend::llamacpp::record_server_facts(&self.model, facts);
    }

    /// Connect every permitted `mcp.extraServers` entry and register its
    /// tools, once per session.
    ///
    /// Runs at the top of the first `send_turn`: construction is synchronous
    /// while MCP `initialize` + `tools/list` are async, and a session that
    /// never runs a turn never spawns a server. The gate is the one dsh's
    /// `session/new` applies — the provider row, `mcp.extraServers`, and
    /// `mcp.permissions` (server *and* per-tool) — so "the same MCPs" holds by
    /// construction. A server that fails to connect is reported in the stream
    /// and skipped; it never fails the turn.
    async fn connect_extra_servers(&mut self) {
        if self.extra_servers_connected {
            return;
        }
        self.extra_servers_connected = true;
        if !self.profile.extra_servers_allowed {
            return;
        }
        let ws = crate::workspace::Workspace::single_folder(self.workspace_root.clone());
        let root = Some(self.workspace_root.as_path());
        let permissions = crate::mcp::resolve_mcp_permissions(&ws, root);
        let failed = mcp_servers::connect_extra_servers(
            &crate::mcp::extra_servers_from_workspace(&ws, root),
            &permissions,
            &self.workspace_root,
            self.claims.as_deref(),
            &mut self.tools,
        )
        .await;
        for text in failed {
            self.observer.on_stream_chunk(&format!("[mcp: {text}]\n\n"));
        }
    }

    /// Capabilities advertised to the system-prompt builder. `tool_use=true` +
    /// `supports_file_blocks=false` means the model is taught to edit via
    /// Write/Edit/MultiEdit tool calls, never the in-band `<file>` marker.
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            tool_use: true,
            streaming: true,
            // Model-derived: V4.1-Flash takes images, V4-Pro does not.
            vision: self.vision(),
            extended_thinking: true,
            max_context_tokens: self.profile.max_context_tokens.unwrap_or(0),
            supports_system_prompt: true,
            supports_file_blocks: false,
            // Names of the gaviero MCP tools this session actually holds (empty
            // when no server was wired, or when the allow-list excluded them).
            // Deriving the stanza from live state is what keeps the prompt from
            // instructing the model to call a tool it cannot reach.
            retrieval: RetrievalToolset::from_exposed(&self.retrieval_tools),
        }
    }

    fn vision(&self) -> bool {
        self.dialect.supports_vision(&self.model)
    }

    /// Assemble the user-facing prompt from the turn's planner selections.
    /// User message first (mirrors `LegacyAgentSession`), then graph / memory /
    /// skill blocks.
    fn build_prompt(turn: &Turn) -> String {
        let mut parts = vec![turn.user_message.clone()];
        if let Some(b) = render_graph_block(&turn.graph_selections) {
            parts.push(b);
        }
        if let Some(b) = render_memory_block(&turn.memory_selections) {
            parts.push(b);
        }
        if let Some(b) = render_skill_block(&turn.skill_selections) {
            parts.push(b);
        }
        parts.join("\n\n")
    }

    /// The part of the prompt the next turns get to see: what the user wrote,
    /// with the skills and files that belong to it. The graph and memory
    /// blocks are chosen anew for every turn.
    fn saved_prompt(turn: &Turn) -> String {
        let mut text = turn.user_message.clone();
        if let Some(skills) = render_skill_block(&turn.skill_selections) {
            text.push_str(&format!("\n\n{skills}"));
        }
        let files: Vec<(String, String)> = turn
            .file_refs
            .iter()
            .filter_map(|f| Some((f.path.to_string_lossy().into_owned(), f.content.clone()?)))
            .collect();
        build_enriched_prompt(&text, &[], &files)
    }
}

#[async_trait::async_trait]
impl AgentSession for ToolAgentSession {
    async fn send_turn(
        &mut self,
        turn: Turn,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<UnifiedStreamEvent>> + Send>>> {
        // A server started on demand answers nothing until its model is
        // loaded, `/props` included.
        if self.dialect == ApiDialect::LlamaCpp
            && let Err(msg) = loading::wait_until_loaded(
                self.client.as_ref(),
                self.observer.as_ref(),
                &self.cancel_token,
                &self.limits.load_wait,
            )
            .await
        {
            self.observer.on_message_complete("assistant", "");
            anyhow::bail!(msg);
        }
        // Before the conversation is built (fitted into the server's window)
        // and before the effort is mapped (onto the server's levels).
        self.probe_server().await;
        self.connect_extra_servers().await;

        let system = crate::instructions::append_to_system_prompt_with_grants(
            default_editor_system_prompt(&self.capabilities()),
            &self.workspace_root,
            &self.additional_roots,
            &self.session_read_folders,
        );
        let prompt = Self::build_prompt(&turn);
        let user_content =
            attachments::user_content(prompt, &turn.file_refs, self.vision(), self.dialect).await;
        let mut messages = build_messages(&system, turn.replay_history.as_ref(), user_content);
        // With saved tool calls the earlier turns are more than their text.
        let transcript = self.transcript.as_deref().map(|options| {
            let mut transcript = Transcript::open(options);
            let earlier = transcript.history(turn.replay_history.as_ref());
            let request = messages.len() - 1;
            messages.splice(1..request, earlier);
            transcript.begin(&Self::saved_prompt(&turn));
            transcript
        });
        // Per-turn effort, resolved the same way the ACP path resolves it:
        // the turn's value wins over the session default. DeepSeek's thinking
        // mode is always on, so an unset/`off`/`auto` effort becomes its
        // `high` rather than nothing; llama.cpp sends a level only when one
        // was chosen — the nearest the server accepts — leaving the chat
        // template's default otherwise.
        let effort = turn.effort.as_deref().unwrap_or(self.effort.as_str());
        let reasoning_effort = self.dialect.reasoning_effort(&self.model, Some(effort));
        let snapshot = Arc::new(TokioMutex::new(TurnSnapshot::new()));
        let ctx = ToolCtx {
            workspace_root: self.workspace_root.clone(),
            additional_roots: self.additional_roots.clone(),
            scope: self.scope.clone(),
            snapshot: Some(snapshot.clone()),
            policy: self.policy.clone(),
            auto_approve: turn.auto_approve,
            observer: Some(self.observer.clone()),
            sensitive: crate::scope_enforcer::SensitivePolicy::resolve(&self.workspace_root)
                .with_session_read_folders(&self.session_read_folders),
            claims: self.claims.clone(),
            background: Default::default(),
        };
        let mut tools = self.tools.clone();
        if self.sub_agents {
            tools.push(AgentTool {
                client: self.client.clone(),
                observer: self.observer.clone(),
                model: self.model.clone(),
                effort: reasoning_effort.map(str::to_string),
                window: self.profile.max_context_tokens,
                limits: self.limits.clone(),
                cancel: self.cancel_token.clone(),
                tools: self.tools.clone(),
                instructions: tools::agent::instructions(
                    &self.workspace_root,
                    &self.additional_roots,
                    &self.session_read_folders,
                ),
            });
        }

        let mut outcome = agent_loop::run_agent_loop(
            self.client.as_ref(),
            &tools,
            &ctx,
            self.observer.as_ref(),
            &self.model,
            reasoning_effort,
            Conversation::new(messages, self.profile.max_context_tokens).saved_to(transcript),
            &self.limits,
            &self.cancel_token,
        )
        .await;

        // Before the files are taken back or reported, and before the host
        // looks at what the turn changed.
        for command in ctx.background.stop_all().await {
            let command = crate::acp::client::summary_line(&command);
            let line = format!("\n\n[stopped when the turn ended: `{command}`]");
            self.observer.on_stream_chunk(&line);
            outcome.visible.push_str(&line);
        }

        if outcome.total_cost_usd > 0.0 {
            self.observer
                .as_ref()
                .on_turn_cost_usd(outcome.total_cost_usd);
        }

        // Host capture: the host diffs the tree after the turn and reviews
        // every change (cancelled and failed turns included), so the snapshot
        // here is not used to revert or report anything.
        let had_edits = !self.host_capture && !snapshot.lock().await.is_empty();
        if outcome.error.is_some() || self.cancel_token.is_cancelled() {
            if had_edits && let Err(e) = snapshot.lock().await.revert_all().await {
                tracing::warn!("tool-agent revert on error/cancel failed: {e:#}");
            }
        } else if had_edits {
            // Only the paths matter: the host syncs its open buffers to disk and
            // never undoes an individual file of the set (see the TUI's
            // `agent_writes.rs`).
            let paths = snapshot.lock().await.touched_paths();
            self.observer.as_ref().on_tool_agent_edits(&paths);
        }

        // Fire on_message_complete even on error (parity with
        // ObservedStreamSession) so the post-turn memory pass still runs.
        self.observer
            .as_ref()
            .on_message_complete("assistant", &outcome.visible);

        if let Some(msg) = outcome.error {
            anyhow::bail!(msg);
        }

        Ok(Box::pin(futures::stream::empty()))
    }

    fn continuity_mode(&self) -> ContinuityMode {
        self.profile.continuity_mode
    }

    fn continuity_handle(&self) -> Option<&ContinuityHandle> {
        // StatelessReplay: no server-side thread. The ledger owns replay.
        None
    }

    async fn close(self: Box<Self>) {}
}

/// The notice a UI shows when an in-process tool-agent provider (`deepseek:`,
/// `llamacpp:`) cannot honour part of the configured tool surface, or `None`
/// when it honours all of it.
///
/// `agent.availableTools` is the single source of truth for every provider,
/// and Claude/Cursor honour names the in-process loop has no implementation
/// for (`NotebookEdit`, `TodoWrite`, `Task`, …). Skipping them silently is how
/// a settings divergence goes unnoticed, so they are *declared* — the same
/// posture [`crate::context_planner::ToolEnforcement::ui_disclosure`] takes for
/// unenforced providers. Not reported is what the loop does serve: the
/// registry tools, `Agent`, `BashOutput` and `KillShell` (they come with
/// `Bash`), `AskUserQuestion` on a multi-choice prompt channel,
/// `mcp__gaviero*`, `mcp__context7*` when context7 is enabled and permitted,
/// and `mcp__<server>*` for a permitted `mcp.extraServers` entry once the
/// provider row allows extra servers. While the row does not, configured extra
/// servers are reported as unreachable. `WebSearch` has a sentence of its own
/// while `agent.toolAgent.searxngUrl` is not set.
///
/// Deterministic for a given configuration, because the TUI announces it
/// once per conversation by content.
pub fn tool_agent_disclosure(
    available_tools: &[String],
    profile: &ProviderProfile,
    workspace: &crate::workspace::Workspace,
    root: Option<&Path>,
) -> Option<String> {
    ApiDialect::from_provider(&profile.provider)?;
    let provider = profile.provider.as_str();
    let permissions = crate::mcp::resolve_mcp_permissions(workspace, root);
    let context7_on = profile.context7_allowed
        && crate::mcp::resolve_context7_config(workspace, root).enabled
        && permissions.server_allowed("context7");
    let extras: Vec<String> = crate::mcp::extra_servers_from_workspace(workspace, root)
        .into_iter()
        .filter(|s| permissions.server_allowed(&s.name))
        .map(|s| s.name)
        .collect();

    let mut unsupported: Vec<&str> = Vec::new();
    for name in available_tools {
        let served = if tools::REGISTRY_TOOLS.contains(&name.as_str())
            || matches!(name.as_str(), "Agent" | "BashOutput" | "KillShell" | "WebSearch")
        {
            true
        } else if name == crate::acp::session::ASK_USER_QUESTION_TOOL {
            profile.prompt_kind.has_multi_choice()
        } else if let Some(rest) = name.strip_prefix("mcp__") {
            let server = rest.split("__").next().unwrap_or(rest);
            match server {
                "gaviero" => true,
                "context7" => context7_on,
                other => profile.extra_servers_allowed && extras.iter().any(|e| e == other),
            }
        } else {
            false
        };
        if !served && !unsupported.contains(&name.as_str()) {
            unsupported.push(name);
        }
    }

    let mut lines: Vec<String> = Vec::new();
    if !unsupported.is_empty() {
        lines.push(format!(
            "{provider} runs gaviero's in-process tool loop, which has no equivalent for {} \
             (named in `agent.availableTools`); this agent cannot use them.",
            unsupported.join(", ")
        ));
    }
    if available_tools.iter().any(|name| name == "WebSearch")
        && ToolPolicy::from_workspace(workspace, root).searxng_url.is_none()
    {
        lines.push(
            "WebSearch needs the address of a SearXNG server in \"agent.toolAgent.searxngUrl\"; \
             this agent has no web search until it is set."
                .to_string(),
        );
    }
    if !profile.extra_servers_allowed && !extras.is_empty() {
        lines.push(format!(
            "`mcp.extraServers` {} cannot be reached by {provider}.",
            extras.join(", ")
        ));
    }
    (!lines.is_empty()).then(|| lines.join(" "))
}

/// Resolve the per-turn tool-round cap for this workspace.
///
/// Path-based fallback, mirroring [`ToolPolicy::resolve`]: a host holding a
/// [`crate::workspace::Workspace`] should hand the resolved value down, but no
/// [`SessionConstruction`] field carries it — `AgentOptions` has no workspace.
/// Inside a swarm worktree there is no `.gaviero/settings.json` of its own
/// (`.gaviero/**` is gitignored), so the cascade is read from
/// `workspace_root`; falling back to the default is the safe direction, since
/// an under-tight bound costs one hand-off round while an unbounded loop spins.
fn resolve_loop_limits(workspace_root: &Path) -> agent_loop::LoopLimits {
    let ws = crate::workspace::Workspace::single_folder(workspace_root.to_path_buf());
    agent_loop::LoopLimits::from_workspace(&ws, Some(workspace_root))
}

/// Resolve the API config of `dialect` from the settings cascade + env/secrets.
///
/// `providers.deepseek.baseUrl` / `.pricing` and `providers.llamacpp.baseUrl`
/// resolve like every other key (folder → workspace → user
/// `~/.gaviero/settings.json`), root-scoped the same way as
/// [`resolve_loop_limits`]. The legacy snake_case `providers.deepseek.base_url`
/// is still honoured when the camelCase key is absent at every level.
pub(crate) fn resolve_api_config(
    workspace_root: &std::path::Path,
    dialect: ApiDialect,
) -> Result<ApiClientConfig> {
    use crate::workspace::settings;
    let ws = crate::workspace::Workspace::single_folder(workspace_root.to_path_buf());
    let root = Some(workspace_root);
    if dialect == ApiDialect::LlamaCpp {
        let base_url = ws
            .resolve_setting_opt(settings::PROVIDERS_LLAMACPP_BASE_URL, root)
            .and_then(|v| v.as_str().map(str::trim).map(str::to_string))
            .filter(|s| !s.is_empty());
        return ApiClientConfig::resolve_llamacpp(workspace_root, base_url);
    }
    let base_url = ws
        .resolve_setting_opt(settings::PROVIDERS_DEEPSEEK_BASE_URL, root)
        .or_else(|| ws.resolve_setting_opt("providers.deepseek.base_url", root))
        .and_then(|v| v.as_str().map(str::trim).map(str::to_string))
        .filter(|s| !s.is_empty());
    let pricing = ws
        .resolve_setting_opt(settings::PROVIDERS_DEEPSEEK_PRICING, root)
        .and_then(|v| match serde_json::from_value(v) {
            Ok(table) => Some(table),
            Err(e) => {
                tracing::warn!(
                    "ignoring invalid {}: {e}",
                    settings::PROVIDERS_DEEPSEEK_PRICING
                );
                None
            }
        });
    ApiClientConfig::resolve_deepseek(workspace_root, base_url, pricing)
}

/// The models that the llama.cpp server of `workspace_root` offers, as
/// `llamacpp:<id>` specs in the server's order, for the `/model` list.
///
/// Asking starts a server that is started on demand, and waits up to 5
/// minutes while it loads its model: ask only when the user picks a
/// `llamacpp:` model. `on_loading` is called once when there is such a wait.
pub async fn discover_llamacpp_models(
    workspace_root: &Path,
    on_loading: impl FnOnce() + Send,
) -> Result<Vec<String>> {
    let client = DeepseekClient::new(resolve_api_config(workspace_root, ApiDialect::LlamaCpp));
    let ids =
        loading::models_when_loaded(&client, &loading::LoadWait::default(), on_loading).await?;
    let specs = ids.into_iter().map(|id| format!("llamacpp:{id}"));
    Ok(specs
        .filter(|spec| crate::swarm::backend::shared::validate_model_spec(spec).is_ok())
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn workspace_with(settings: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let gaviero = dir.path().join(".gaviero");
        std::fs::create_dir_all(&gaviero).unwrap();
        std::fs::write(gaviero.join("settings.json"), settings).unwrap();
        std::fs::write(
            gaviero.join("secrets.toml"),
            "[deepseek]\napi_key = \"test-key\"\n",
        )
        .unwrap();
        dir
    }

    #[test]
    fn camel_case_provider_keys_resolve_through_the_cascade() {
        let dir = workspace_with(
            r#"{ "providers": { "deepseek": {
                "baseUrl": "https://gateway.example/v1/",
                "base_url": "https://legacy.example",
                "pricing": { "cache_hit_in": 1.0, "cache_miss_in": 2.0, "out": 3.0 }
            } } }"#,
        );
        let cfg = resolve_api_config(dir.path(), ApiDialect::Deepseek).unwrap();
        assert_eq!(cfg.base_url, "https://gateway.example/v1");
        let pricing = cfg.pricing.expect("pricing override");
        assert_eq!(pricing.out, 3.0);
    }

    #[test]
    fn legacy_snake_case_base_url_is_still_read() {
        let dir = workspace_with(
            r#"{ "providers": { "deepseek": { "base_url": "https://legacy.example" } } }"#,
        );
        let cfg = resolve_api_config(dir.path(), ApiDialect::Deepseek).unwrap();
        assert_eq!(cfg.base_url, "https://legacy.example");
        assert!(cfg.pricing.is_none());
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn profile(spec: &str) -> ProviderProfile {
        crate::context_planner::build_provider_profile(
            &crate::context_planner::ModelSpec::parse(spec),
            &crate::context_planner::RuntimeConfig::default(),
        )
    }

    /// An operator's `agent.availableTools`: what the loop serves in some way
    /// is not reported, the two names it has nothing for are, and `WebSearch`
    /// is as long as it has no address.
    #[test]
    fn disclosure_reports_only_unserved_tool_names() {
        let available = names(&[
            "Read", "Glob", "Grep", "Write", "Edit", "MultiEdit", "Bash", "BashOutput",
            "KillShell", "AskUserQuestion", "WebSearch", "WebFetch", "Agent", "NotebookEdit",
            "mcp__gaviero", "mcp__context7", "mcp__arxiv",
        ]);
        let notice = |settings: &str, available: &[String]| {
            let dir = workspace_with(settings);
            let ws = crate::workspace::Workspace::single_folder(dir.path().to_path_buf());
            let profile = profile("deepseek:deepseek-flash");
            tool_agent_disclosure(available, &profile, &ws, Some(dir.path()))
        };
        let without = notice(r#"{ "mcp": { "context7": { "enabled": true } } }"#, &available)
            .expect("unserved names must be disclosed");
        assert_eq!(
            without,
            "deepseek runs gaviero's in-process tool loop, which has no equivalent for \
             NotebookEdit, mcp__arxiv (named in `agent.availableTools`); this agent cannot use \
             them. WebSearch needs the address of a SearXNG server in \
             \"agent.toolAgent.searxngUrl\"; this agent has no web search until it is set."
        );

        let with_address = r#"{ "agent": { "toolAgent": { "searxngUrl": "http://search:8888" } },
            "mcp": { "context7": { "enabled": true } } }"#;
        let with = notice(with_address, &available).unwrap();
        assert!(with.contains("NotebookEdit, mcp__arxiv") && !with.contains("Web"), "{with}");
        assert_eq!(notice(with_address, &names(&["Read", "WebSearch", "Agent"])), None);
    }

    /// The same condition decides what the notice says and what the model is
    /// offered.
    #[tokio::test]
    async fn a_chat_is_offered_web_search_only_with_an_address() {
        for address in [None, Some("http://127.0.0.1:9")] {
            let (server, dir) = chat_server(&[json!({ "content": "ok" })]).await;
            let options = crate::acp::session::AgentOptions {
                available_tools: Some(names(&["Read", "WebSearch", "WebFetch", "Agent"])),
                tool_policy: Some(ToolPolicy {
                    searxng_url: address.map(|url| Arc::new(url.to_string())),
                    ..ToolPolicy::default()
                }),
                ..Default::default()
            };
            chat_turn_with(dir.path(), options, Box::new(Quiet), |_| {}).await;
            let requests = server.received_requests().await.unwrap();
            let request = requests.iter().find(|r| r.url.path().ends_with("completions")).unwrap();
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            let offered: Vec<&str> = body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["function"]["name"].as_str().unwrap())
                .filter(|name| *name != "AskUserQuestion")
                .collect();
            let want: &[&str] = match address {
                None => &["Read", "WebFetch", "Agent"],
                Some(_) => &["Read", "WebFetch", "WebSearch", "Agent"],
            };
            assert_eq!(offered, want);
        }
    }

    /// `deepseek:` reaches `mcp.extraServers` through its own client, so a
    /// configured extra server is served, not disclosed — unless
    /// `mcp.permissions` denies it.
    #[test]
    fn configured_extra_servers_are_served_unless_denied() {
        let dir = workspace_with(
            r#"{ "mcp": { "extraServers": [ { "name": "arxiv", "command": "arxiv-mcp" } ] } }"#,
        );
        let ws = crate::workspace::Workspace::single_folder(dir.path().to_path_buf());
        let available = names(&["Read", "mcp__arxiv"]);
        let deepseek = profile("deepseek:deepseek-v4-pro");
        assert!(deepseek.extra_servers_allowed);
        assert_eq!(
            tool_agent_disclosure(&available, &deepseek, &ws, Some(dir.path())),
            None
        );

        let dir = workspace_with(
            r#"{ "mcp": {
                "extraServers": [ { "name": "arxiv", "command": "arxiv-mcp" } ],
                "permissions": { "deny": ["arxiv:*"] }
            } }"#,
        );
        let ws = crate::workspace::Workspace::single_folder(dir.path().to_path_buf());
        let notice = tool_agent_disclosure(&available, &deepseek, &ws, Some(dir.path()))
            .expect("a denied server is not served");
        assert!(notice.contains("mcp__arxiv"), "{notice}");
    }

    #[test]
    fn disclosure_is_silent_when_everything_is_served_or_not_deepseek() {
        let dir = workspace_with("{}");
        let ws = crate::workspace::Workspace::single_folder(dir.path().to_path_buf());
        let fs_only = names(&["Read", "Grep", "Bash", "mcp__gaviero"]);
        assert_eq!(
            tool_agent_disclosure(&fs_only, &profile("deepseek:deepseek-flash"), &ws, Some(dir.path())),
            None
        );
        let web = names(&["WebSearch"]);
        assert_eq!(
            tool_agent_disclosure(&web, &profile("claude:sonnet"), &ws, Some(dir.path())),
            None
        );
    }

    #[test]
    fn absent_provider_keys_fall_back_to_defaults() {
        let dir = workspace_with("{}");
        let cfg = resolve_api_config(dir.path(), ApiDialect::Deepseek).unwrap();
        assert_eq!(cfg.base_url, config::DEFAULT_DEEPSEEK_BASE_URL);
        assert!(cfg.pricing.is_none());
        let cfg = resolve_api_config(dir.path(), ApiDialect::LlamaCpp).unwrap();
        assert_eq!(cfg.base_url, config::DEFAULT_LLAMACPP_BASE_URL);
        assert_eq!(cfg.dialect, ApiDialect::LlamaCpp);
    }

    /// `providers.llamacpp.baseUrl` points the session at a server elsewhere;
    /// the workspace's DeepSeek key (`workspace_with` writes one) is not sent
    /// to it.
    #[test]
    fn llamacpp_base_url_resolves_through_the_cascade() {
        let dir = workspace_with(
            r#"{ "providers": { "llamacpp": { "baseUrl": "http://gpu-box:8081/v1/" } } }"#,
        );
        let cfg = resolve_api_config(dir.path(), ApiDialect::LlamaCpp).unwrap();
        assert_eq!(cfg.base_url, "http://gpu-box:8081/v1");
        if std::env::var(config::LLAMACPP_API_KEY_ENV).is_err() {
            assert_eq!(cfg.api_key.expose(), "", "a DeepSeek key must not leak to llama.cpp");
        }
    }

    struct Quiet;
    impl AcpObserver for Quiet {
        fn on_stream_chunk(&self, _t: &str) {}
        fn on_tool_call_started(&self, _t: &str) {}
        fn on_streaming_status(&self, _t: &str) {}
        fn on_message_complete(&self, _r: &str, _c: &str) {}
        fn on_proposal_deferred(&self, _p: &Path, _o: Option<&str>, _n: &str) {}
    }

    struct NoGate;
    impl crate::observer::WriteGateObserver for NoGate {
        fn on_proposal_created(&self, _p: &crate::types::WriteProposal) {}
        fn on_proposal_updated(&self, _id: u64) {}
        fn on_proposal_finalized(&self, _path: &str) {}
    }

    /// A `llamacpp:` server that answers its requests with `replies`, one
    /// after another, and a workspace that points at it.
    async fn chat_server(replies: &[Value]) -> (wiremock::MockServer, tempfile::TempDir) {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        for delta in replies {
            let chunk = json!({ "choices": [{ "index": 0, "delta": delta, "finish_reason": "stop" }] });
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_string(format!("data: {chunk}\n\ndata: [DONE]\n\n")),
                )
                .up_to_n_times(1)
                .mount(&server)
                .await;
        }
        let url = format!("{}/v1", server.uri());
        let dir = workspace_with(
            &json!({ "providers": { "llamacpp": { "baseUrl": url } } }).to_string(),
        );
        (server, dir)
    }

    fn calls(name: &str, args: Value) -> Value {
        json!({ "tool_calls": [{
            "index": 0, "id": "call", "type": "function",
            "function": { "name": name, "arguments": args.to_string() }
        }] })
    }

    fn reads(file: &str) -> Value {
        calls("Read", json!({ "file_path": file }))
    }

    /// Run one chat turn in a session of its own, as the TUI does.
    async fn chat_turn(
        root: &Path,
        transcript: Option<crate::acp::session::TranscriptOptions>,
        change: impl FnOnce(&mut Turn),
    ) {
        let options = crate::acp::session::AgentOptions {
            transcript: transcript.map(Box::new),
            ..Default::default()
        };
        chat_turn_with(root, options, Box::new(Quiet), change).await;
    }

    async fn chat_turn_with(
        root: &Path,
        options: crate::acp::session::AgentOptions,
        observer: Box<dyn AcpObserver>,
        change: impl FnOnce(&mut Turn),
    ) {
        let mut session = chat_session(root, options, observer, CancellationToken::new());
        let mut turn = look();
        change(&mut turn);
        let _done = session.send_turn(turn).await.expect("the turn succeeds");
    }

    fn chat_session(
        root: &Path,
        options: crate::acp::session::AgentOptions,
        observer: Box<dyn AcpObserver>,
        cancel_token: CancellationToken,
    ) -> ToolAgentSession {
        let spec = "llamacpp:transcript-test";
        ToolAgentSession::new(SessionConstruction {
            write_gate: Arc::new(Mutex::new(WriteGatePipeline::new(
                crate::write_gate::WriteMode::AutoAccept,
                Box::new(NoGate),
            ))),
            observer,
            model: spec.to_string(),
            ollama_base_url: None,
            workspace_root: root.to_path_buf(),
            additional_roots: vec![],
            agent_id: "transcript-test".to_string(),
            conv_id: None,
            options,
            profile: profile(spec),
            cancel_token,
            mcp_server: None,
        })
    }

    fn look() -> Turn {
        Turn {
            user_message: "look".into(),
            memory_selections: vec![],
            graph_selections: vec![],
            file_refs: vec![],
            skill_selections: vec![],
            replay_history: None,
            effort: None,
            auto_approve: true,
            metadata: Default::default(),
        }
    }

    async fn sent(server: &wiremock::MockServer) -> Vec<Vec<Value>> {
        let requests = server.received_requests().await.unwrap();
        requests
            .iter()
            .filter(|r| r.url.path() == "/v1/chat/completions")
            .map(|r| {
                let body: Value = serde_json::from_slice(&r.body).unwrap();
                body["messages"].as_array().unwrap().clone()
            })
            .collect()
    }

    /// The second turn, in a session of its own, sends the first turn's call,
    /// its result and the answer. What the user wrote comes back with its
    /// skills and files, without the graph and memory blocks of that turn.
    #[tokio::test]
    async fn the_next_turn_sends_the_tool_calls_of_the_last_one() {
        use crate::context_planner::ledger::Role;
        let (server, dir) = chat_server(&[
            reads("a.txt"),
            json!({ "content": "I read it" }),
            json!({ "content": "as I said" }),
        ])
        .await;
        std::fs::write(dir.path().join("a.txt"), "the word is quince\n").unwrap();
        let data = tempfile::tempdir().unwrap();
        let file = data.path().join("conversations/c1.transcript.jsonl");
        let options = |turn: &str, replayed: Vec<(usize, String)>| {
            Some(crate::acp::session::TranscriptOptions {
                path: file.clone(),
                turn_id: turn.into(),
                replayed,
            })
        };

        chat_turn(dir.path(), options("t1", vec![]), |turn| {
            turn.memory_selections.push(crate::context_planner::MemorySelection {
                id: None,
                namespace: None,
                scope_label: None,
                score: None,
                trust: None,
                content: "remembered-thing".into(),
                source_hash: None,
                updated_at: None,
            });
            turn.graph_selections.push(crate::context_planner::GraphSelection {
                path: None,
                kind: crate::context_planner::GraphSelectionKind::OutlineOnly,
                token_estimate: 1,
                content: "graph-thing".into(),
                rank_score: None,
                confidence: None,
                symbols: vec![],
                content_digest: None,
            });
            turn.skill_selections.push(crate::context_planner::SkillSelection {
                name: "s".into(),
                scope_level: 0,
                rendered_body: "skill-thing".into(),
                folder: None,
            });
            turn.file_refs.push(crate::context_planner::FileAttachment {
                path: "b.txt".into(),
                content: Some("file-thing".into()),
            });
        })
        .await;
        let first = sent(&server).await;
        let first_request = first[0].last().unwrap()["content"].as_str().unwrap().to_string();
        assert!(first_request.contains("remembered-thing") && first_request.contains("graph-thing"));

        std::fs::remove_file(dir.path().join("a.txt")).unwrap();
        chat_turn(dir.path(), options("t2", vec![(0, "t1".into())]), |turn| {
            turn.user_message = "what was the word?".into();
            turn.replay_history = Some(crate::context_planner::ReplayPayload {
                entries: vec![(Role::User, "look".into()), (Role::Assistant, "I read it".into())],
            });
        })
        .await;

        let all = sent(&server).await;
        let messages = &all[2];
        let roles: Vec<&str> = messages.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(roles, ["system", "user", "assistant", "tool", "assistant", "user"]);
        let earlier = messages[1]["content"].as_str().unwrap();
        assert!(earlier.starts_with("look"), "{earlier}");
        for (thing, there) in [
            ("skill-thing", true),
            ("file-thing", true),
            ("remembered-thing", false),
            ("graph-thing", false),
        ] {
            assert_eq!(earlier.contains(thing), there, "{thing}: {earlier}");
        }
        assert!(messages[3]["content"].as_str().unwrap().contains("the word is quince"));
        assert_eq!(messages[4]["content"], "I read it");
        assert_eq!(messages[5]["content"], "what was the word?");
        let saved = std::fs::read_to_string(&file).unwrap();
        assert!(!saved.contains("remembered-thing") && !saved.contains("graph-thing"));
    }

    /// Keeps the files the turn reports and its text.
    #[derive(Clone, Default)]
    struct Edits(Arc<std::sync::Mutex<(Vec<PathBuf>, String)>>);
    impl AcpObserver for Edits {
        fn on_stream_chunk(&self, text: &str) {
            self.0.lock().unwrap().1.push_str(text);
        }
        fn on_tool_agent_edits(&self, paths: &[PathBuf]) {
            self.0.lock().unwrap().0.extend_from_slice(paths);
        }
        fn on_tool_call_started(&self, _t: &str) {}
        fn on_streaming_status(&self, _t: &str) {}
        fn on_message_complete(&self, _r: &str, _c: &str) {}
        fn on_proposal_deferred(&self, _p: &Path, _o: Option<&str>, _n: &str) {}
    }

    /// What a sub-agent writes in a chat belongs to the turn, and its text is
    /// for the agent that called it.
    #[tokio::test]
    async fn a_chat_turn_reports_what_its_sub_agent_wrote() {
        let (server, dir) = chat_server(&[
            calls("Agent", json!({ "description": "write", "prompt": "THE TASK" })),
            calls("Write", json!({ "file_path": "new.txt", "contents": "x" })),
            json!({ "content": "sub-agent text" }),
            json!({ "content": "done" }),
        ])
        .await;
        let options = crate::acp::session::AgentOptions {
            available_tools: Some(names(&["Read", "Write", "Agent"])),
            ..Default::default()
        };
        let edits = Edits::default();
        chat_turn_with(dir.path(), options, Box::new(edits.clone()), |_| {}).await;
        let (paths, text) = edits.0.lock().unwrap().clone();
        assert_eq!(paths, [dir.path().join("new.txt")]);
        assert_eq!(text, "done");
        let sent = sent(&server).await;
        assert_eq!(sent[1][1]["content"], "THE TASK");
        assert_eq!(sent[3].last().unwrap()["content"], "sub-agent text");
    }

    /// However a turn ends, what it started in the background ends with it:
    /// the host looks at the files next.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_background_command_ends_with_the_chat_turn() {
        const TICKS: &str = "while :; do echo x >> ticks; sleep 0.05; done";
        const ANSWER: &str =
            "done\n\n<turn_annotations>\n{\"v\": 1, \"flags\": []}\n</turn_annotations>";
        let start = calls("Bash", json!({ "command": TICKS, "run_in_background": true }));
        let wait =
            |secs: u64| calls("BashOutput", json!({ "bash_id": "bash_1", "wait_secs": secs }));
        let options = || crate::acp::session::AgentOptions {
            available_tools: Some(names(&["Bash"])),
            ..Default::default()
        };
        let ticks = |root: &Path| std::fs::metadata(root.join("ticks")).map_or(0, |m| m.len());
        let assert_it_is_quiet = async |root: &Path| {
            let now = ticks(root);
            assert!(now > 0);
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            assert_eq!(ticks(root), now);
        };

        let (server, dir) =
            chat_server(&[start.clone(), wait(1), json!({ "content": ANSWER })]).await;
        let seen = Edits::default();
        chat_turn_with(dir.path(), options(), Box::new(seen.clone()), |_| {}).await;
        assert_it_is_quiet(dir.path()).await;
        let text = seen.0.lock().unwrap().1.clone();
        assert_eq!(text, format!("{ANSWER}\n\n[stopped when the turn ended: `{TICKS}`]"));
        // The line does not hide the block from what reads it.
        let parsed = crate::memory::parse_and_strip(&text);
        assert!(parsed.annotations.is_some() && parsed.stripped.contains("[stopped when"));
        let offered = server.received_requests().await.unwrap();
        let body = String::from_utf8_lossy(&offered.last().unwrap().body).into_owned();
        assert!(body.contains("\"BashOutput\"") && body.contains("\"KillShell\""), "{body}");

        for dropped in [false, true] {
            let (_server, dir) = chat_server(&[start.clone(), wait(600)]).await;
            let cancel = CancellationToken::new();
            let mut session = chat_session(dir.path(), options(), Box::new(Quiet), cancel.clone());
            let mut turn = session.send_turn(look());
            let two_ticks = async {
                while ticks(dir.path()) < 4 {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            };
            tokio::select! {
                _ = &mut turn => panic!("the turn ended by itself"),
                () = two_ticks => {}
            }
            if dropped {
                drop(turn);
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            } else {
                cancel.cancel();
                assert!(turn.await.is_err());
            }
            assert_it_is_quiet(dir.path()).await;
        }
    }

    /// Without the option (swarm, one-shot calls, an unknown data folder)
    /// nothing is saved, and the replay is the text, as before.
    #[tokio::test]
    async fn without_the_option_nothing_is_saved() {
        use crate::context_planner::ledger::Role;
        let (server, dir) = chat_server(&[json!({ "content": "ok" })]).await;
        let files = || {
            let mut all: Vec<_> = walkdir::WalkDir::new(dir.path())
                .into_iter()
                .map(|e| e.unwrap().into_path())
                .collect();
            all.sort();
            all
        };
        let before = files();
        chat_turn(dir.path(), None, |turn| {
            turn.replay_history = Some(crate::context_planner::ReplayPayload {
                entries: vec![(Role::User, "u1".into()), (Role::Assistant, "a1".into())],
            });
        })
        .await;
        assert_eq!(files(), before);
        let messages = &sent(&server).await[0];
        let texts: Vec<&str> =
            messages[1..].iter().map(|m| m["content"].as_str().unwrap()).collect();
        assert_eq!(texts, ["u1", "a1", "look"]);
    }

    #[test]
    fn llamacpp_gets_the_tool_surface_disclosure() {
        let dir = workspace_with("{}");
        let ws = crate::workspace::Workspace::single_folder(dir.path().to_path_buf());
        let profile = crate::context_planner::build_provider_profile(
            &crate::context_planner::ModelSpec::parse("llamacpp:qwen3.8-27b"),
            &crate::context_planner::RuntimeConfig::default(),
        );
        let notice =
            tool_agent_disclosure(&["NotebookEdit".to_string()], &profile, &ws, Some(dir.path()))
                .expect("NotebookEdit has no in-process equivalent");
        assert!(notice.starts_with("llamacpp runs gaviero's in-process tool loop"), "{notice}");
    }
}
