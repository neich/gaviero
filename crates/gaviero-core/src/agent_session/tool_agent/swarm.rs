//! Swarm work-unit entry point for the in-process tool-agent harness (Unit 17).

use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::Mutex as TokioMutex;
use tokio_util::sync::CancellationToken;

use crate::observer::AcpObserver;
use crate::types::FileScope;

use super::ApiClient;
use super::client::DeepseekClient;
use super::config::ApiDialect;
use super::policy::ToolPolicy;
use super::replay::build_messages;
use super::resolve_api_config;
use super::snapshot::TurnSnapshot;
use super::tools::{ToolCtx, ToolRegistry};

/// Inputs for one swarm work-unit turn through the tool-agent harness.
pub struct SwarmTurnRequest {
    pub model: String,
    pub workspace_root: PathBuf,
    pub additional_roots: Vec<PathBuf>,
    pub scope: FileScope,
    pub system_prompt: String,
    pub user_prompt: String,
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
}

/// Outcome of a swarm harness turn.
pub struct SwarmTurnOutcome {
    pub visible: String,
    pub error: Option<String>,
    pub total_cost_usd: f64,
    pub modified_paths: Vec<PathBuf>,
}

/// Run one tool-agent turn for a swarm work unit (Option-B writes, scoped).
pub async fn run_turn(
    req: SwarmTurnRequest,
    observer: &dyn AcpObserver,
    cancel: &CancellationToken,
) -> SwarmTurnOutcome {
    let client = match resolve_api_config(&req.workspace_root, req.dialect) {
        Ok(cfg) => DeepseekClient::new(Ok(cfg)),
        Err(e) => {
            return SwarmTurnOutcome {
                visible: String::new(),
                error: Some(format!("{e:#}")),
                total_cost_usd: 0.0,
                modified_paths: vec![],
            };
        }
    };

    let tools = if req.allowed_tools.is_empty() {
        ToolRegistry::with_writes()
    } else {
        ToolRegistry::from_names(&req.allowed_tools)
    };

    // A llama-server says which effort levels its template accepts and how
    // large its context is; ask before the level is mapped. A failed probe
    // leaves the safe defaults in place.
    if req.dialect == ApiDialect::LlamaCpp
        && let Some(facts) = client.probe_server().await
    {
        crate::swarm::backend::llamacpp::record_server_facts(&req.model, facts);
    }

    // Resolve before the request is decomposed. DeepSeek always gets a level
    // (thinking is always on, so never `off`); llama.cpp only a chosen one.
    let reasoning_effort = req.dialect.reasoning_effort(&req.model, req.effort.as_deref());

    let messages = build_messages(&req.system_prompt, None, req.user_prompt.as_str());
    let snapshot = Arc::new(TokioMutex::new(TurnSnapshot::new()));
    let policy = req
        .tool_policy
        .unwrap_or_else(|| ToolPolicy::resolve(&req.workspace_root));
    let ctx = ToolCtx {
        workspace_root: req.workspace_root.clone(),
        additional_roots: req.additional_roots,
        scope: req.scope,
        snapshot: Some(snapshot.clone()),
        policy,
        auto_approve: req.auto_approve,
        observer: None,
        sensitive: crate::scope_enforcer::SensitivePolicy::resolve(&req.workspace_root),
    };

    // Same cascade as chat (`agent.toolAgent.maxRounds` / `.costCeilingUsd`).
    // A worktree has no `.gaviero/settings.json` of its own, so this reads the
    // user level and the defaults there — never a looser bound than chat's.
    let limits = super::resolve_loop_limits(&req.workspace_root);
    let outcome = super::agent_loop::run_agent_loop(
        &client,
        &tools,
        &ctx,
        observer,
        &req.model,
        reasoning_effort,
        messages,
        &limits,
        cancel,
    )
    .await;

    let modified_paths = snapshot.lock().await.touched_paths();
    let failed = outcome.error.is_some() || cancel.is_cancelled();
    if failed
        && !modified_paths.is_empty()
        && let Err(e) = snapshot.lock().await.revert_all().await
    {
        tracing::warn!("swarm tool-agent revert on error/cancel failed: {e:#}");
    }

    SwarmTurnOutcome {
        visible: outcome.visible,
        error: outcome.error,
        total_cost_usd: outcome.total_cost_usd,
        modified_paths: if failed { vec![] } else { modified_paths },
    }
}
