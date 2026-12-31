//! Swarm work-unit entry point for the in-process tool-agent harness (Unit 17).

use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::Mutex as TokioMutex;
use tokio_util::sync::CancellationToken;

use crate::mcp::McpConfigSynth;
use crate::observer::AcpObserver;
use crate::types::FileScope;
use crate::write_claims::{ClaimWriter, FileWrite};

use super::ApiClient;
use super::client::DeepseekClient;
use super::config::ApiDialect;
use super::conversation::Conversation;
use super::loading::CANCELLED;
use super::policy::ToolPolicy;
use super::replay::build_messages;
use super::resolve_api_config;
use super::snapshot::TurnSnapshot;
use super::tools::agent::AgentTool;
use super::tools::{ToolCtx, ToolRegistry};

/// Inputs for one swarm work-unit turn through the tool-agent harness.
pub struct SwarmTurnRequest {
    pub model: String,
    pub workspace_root: PathBuf,
    pub additional_roots: Vec<PathBuf>,
    pub scope: FileScope,
    pub system_prompt: String,
    pub user_prompt: String,
    /// The tools the agent gets. Empty means none, not a default set: the
    /// one-shot calls (merge, planner, review, memory clean-up) want text only.
    pub allowed_tools: Vec<String>,
    pub auto_approve: bool,
    /// Provider-neutral effort requested by the work unit. Thinking mode is
    /// always on, so an unset/`off`/`auto` value resolves to DeepSeek's `high`
    /// rather than disabling reasoning.
    pub effort: Option<String>,
    /// Shell policy resolved by the host from the *workspace* cascade.
    /// `None` falls back to resolving from `workspace_root`, which inside a
    /// swarm worktree finds no settings file and therefore no denylist.
    pub tool_policy: Option<ToolPolicy>,
    /// Which server the loop talks to (`deepseek:` or `llamacpp:`).
    pub dialect: ApiDialect,
    /// The agent's writer: [`ToolCtx::claims`].
    pub claims: Option<Arc<ClaimWriter>>,
    /// The run's MCP servers. Their tools are added to `allowed_tools`, unless
    /// that is empty.
    pub mcp: Option<Arc<McpConfigSynth>>,
}

/// Outcome of a swarm harness turn.
pub struct SwarmTurnOutcome {
    pub visible: String,
    pub error: Option<String>,
    pub total_cost_usd: f64,
    pub modified_paths: Vec<PathBuf>,
}

impl SwarmTurnOutcome {
    /// The turn ended before the model was asked.
    fn not_started(error: String) -> Self {
        Self {
            visible: String::new(),
            error: Some(error),
            total_cost_usd: 0.0,
            modified_paths: vec![],
        }
    }
}

/// Run one tool-agent turn for a swarm work unit (Option-B writes, scoped).
pub async fn run_turn(
    req: SwarmTurnRequest,
    observer: Arc<dyn AcpObserver>,
    cancel: &CancellationToken,
) -> SwarmTurnOutcome {
    let client: Arc<dyn ApiClient> = match resolve_api_config(&req.workspace_root, req.dialect) {
        Ok(cfg) => Arc::new(DeepseekClient::new(Ok(cfg))),
        Err(e) => return SwarmTurnOutcome::not_started(format!("{e:#}")),
    };

    // Same cascade as chat (`agent.toolAgent.maxRounds` / `.costCeilingUsd`).
    // A worktree has no `.gaviero/settings.json` of its own, so this reads the
    // user level and the defaults there — never a looser bound than chat's.
    let limits = super::resolve_loop_limits(&req.workspace_root);

    // A server started on demand answers nothing until its model is loaded.
    if req.dialect == ApiDialect::LlamaCpp
        && let Err(error) = super::loading::wait_until_loaded(
            client.as_ref(),
            observer.as_ref(),
            cancel,
            &limits.load_wait,
        )
        .await
    {
        return SwarmTurnOutcome::not_started(error);
    }

    // A llama-server says which effort levels its template accepts and how
    // large its context is; ask before the level is mapped. A failed probe
    // leaves the safe defaults in place.
    if req.dialect == ApiDialect::LlamaCpp
        && let Some(facts) = client.probe_server().await
    {
        crate::swarm::backend::llamacpp::record_server_facts(&req.model, facts);
    }

    let policy = req
        .tool_policy
        .unwrap_or_else(|| ToolPolicy::resolve(&req.workspace_root));
    let mut tools = ToolRegistry::from_names(&req.allowed_tools);
    tools.extend_web_search(&req.allowed_tools, &policy);
    let mcp = req.mcp.as_deref().filter(|mcp| mcp.enabled && !req.allowed_tools.is_empty());
    if let Some(mcp) = mcp {
        let connect = super::mcp_servers::connect_run_servers(
            mcp,
            &req.workspace_root,
            req.claims.as_deref(),
            &mut tools,
        );
        let unreachable = tokio::select! {
            _ = cancel.cancelled() => return SwarmTurnOutcome::not_started(CANCELLED.to_string()),
            lines = connect => lines,
        };
        for text in unreachable {
            observer.on_streaming_status(&format!("mcp: {text}"));
        }
    }

    // Resolve before the request is decomposed. DeepSeek always gets a level
    // (thinking is always on, so never `off`); llama.cpp only a chosen one.
    let reasoning_effort = req.dialect.reasoning_effort(&req.model, req.effort.as_deref());

    let window = crate::swarm::backend::llamacpp::server_facts(&req.model)
        .and_then(|facts| facts.context_window)
        .unwrap_or_else(|| req.dialect.context_window());
    let conversation = Conversation::new(
        build_messages(&req.system_prompt, None, req.user_prompt.as_str()),
        Some(window),
    );
    if req.allowed_tools.iter().any(|name| name == "Agent") {
        tools.push(AgentTool {
            client: client.clone(),
            observer: observer.clone(),
            model: req.model.clone(),
            effort: reasoning_effort.map(str::to_string),
            window: Some(window),
            limits: limits.clone(),
            cancel: cancel.clone(),
            tools: tools.clone(),
            instructions: super::tools::agent::instructions(
                &req.workspace_root,
                &req.additional_roots,
                &[],
            ),
        });
    }
    let snapshot = Arc::new(TokioMutex::new(TurnSnapshot::new()));
    let ctx = ToolCtx {
        workspace_root: req.workspace_root.clone(),
        additional_roots: req.additional_roots,
        scope: req.scope,
        snapshot: Some(snapshot.clone()),
        policy,
        auto_approve: req.auto_approve,
        // Nobody answers a question during a run.
        observer: None,
        sensitive: crate::scope_enforcer::SensitivePolicy::resolve(&req.workspace_root),
        claims: req.claims.clone(),
        background: Default::default(),
    };

    let outcome = super::agent_loop::run_agent_loop(
        client.as_ref(),
        &tools,
        &ctx,
        observer.as_ref(),
        &req.model,
        reasoning_effort,
        conversation,
        &limits,
        cancel,
    )
    .await;

    // Before the files are taken back or reported.
    for command in ctx.background.stop_all().await {
        tracing::info!("stopped when the turn ended: {command}");
    }

    let modified_paths = snapshot.lock().await.touched_paths();
    let failed = outcome.error.is_some() || cancel.is_cancelled();
    if failed && !modified_paths.is_empty() {
        // The revert changes files too, so it is noted before and after.
        if let Some(writer) = &req.claims {
            modified_paths.iter().for_each(|path| writer.record_before(path));
        }
        if let Err(e) = snapshot.lock().await.revert_all().await {
            tracing::warn!("swarm tool-agent revert on error/cancel failed: {e:#}");
        }
        if let Some(writer) = &req.claims {
            for path in &modified_paths {
                writer.record(&FileWrite::unknown(path.clone()));
            }
        }
    }

    SwarmTurnOutcome {
        visible: outcome.visible,
        error: outcome.error,
        total_cost_usd: outcome.total_cost_usd,
        modified_paths: if failed { vec![] } else { modified_paths },
    }
}
