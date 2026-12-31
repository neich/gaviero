//! Unified backend runner.
//!
//! Consumes a `Box<dyn AgentBackend>` and produces an `AgentManifest`,
//! replacing the dual code paths in the old `AgentRunner`.

use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use futures::StreamExt;
use tokio::sync::Mutex;

use crate::agent_session::tool_agent::config::ApiDialect;
use crate::agent_session::tool_agent::mcp_servers::gaviero_is_reachable;
use crate::agent_session::tool_agent::policy::ToolPolicy;
use crate::context_planner::{
    ContextPlanner, ModelSpec, PlannerFingerprint, PlannerInput, RuntimeConfig, SessionLedger,
    build_provider_profile,
};
use crate::mcp::{ALL_MCP_TOOLS, McpConfigSynth, TOOL_SYMBOL_DOC, TOOL_SYMBOL_SEARCH};
use crate::memory::MemoryStores;
use crate::observer::AcpObserver;
use crate::repo_map::{RepoMap, TopologyConfig, build_folder_topology};
use crate::scope_enforcer::SensitivePolicy;
use crate::swarm::board::{SharedBoard, parse_discoveries};
use crate::validation_gate::ValidationPipeline;
use crate::write_gate::{AutoAcceptAction, WriteGatePipeline};

use super::super::models::{AgentManifest, AgentStatus, WorkUnit};
use super::shared::{default_editor_system_prompt, render_swarm_prompt};
use super::{AgentBackend, CompletionRequest, RetrievalToolset, UnifiedStreamEvent};

/// Hardcoded base tool surface granted to every swarm work unit whose
/// backend supports tool use. Anything beyond this set must be opted
/// into either by the unit's DSL `tools [...]` declaration or by the
/// workspace-level `agent.availableTools` setting.
const SWARM_BASE_TOOLS: &[&str] = &["Read", "Glob", "Grep", "Write", "Edit", "MultiEdit"];

/// Compute the effective `--tools` list for a swarm work unit.
///
/// Precedence (chosen so the DSL stays the audit record for any unit
/// that opts in explicitly):
///   1. If `dsl_extras` is non-empty, it wins; `workspace_extras` is ignored.
///   2. Otherwise `workspace_extras` fills in.
///
/// Names already in [`SWARM_BASE_TOOLS`] are deduped silently.
pub(super) fn resolve_swarm_tools(
    dsl_extras: &[String],
    workspace_extras: &[String],
) -> Vec<String> {
    let mut tools: Vec<String> = SWARM_BASE_TOOLS.iter().map(|s| (*s).to_string()).collect();
    let extras: &[String] = if !dsl_extras.is_empty() {
        dsl_extras
    } else {
        workspace_extras
    };
    for extra in extras {
        if !tools.iter().any(|t| t == extra) {
            tools.push(extra.clone());
        }
    }
    tools
}

/// PUSH→PULL Phase 3: per-agent `<repo_outline>` token budget for a swarm work
/// unit.
///
/// The swarm analogue of the chat thin anchor (Phase 1): for strong,
/// tool-capable agents the per-agent outline is a thin ~1200-token anchor over
/// the agent's own scope — `collect_graph` ranks `work_unit.scope.owned_paths`
/// from the warm shared `Arc<RepoMap>` at this budget — and the agent pulls
/// specifics on demand via the read-only MCP tools (the retrieval stanza is
/// already emitted for these backends). This is a *budget value*, not a new
/// renderer, and is token-equivalent to one shared coordinator brief injected
/// per agent (N×1200 either way) while staying scoped to each agent's files.
/// Agents that can't pull, or that explicitly requested per-agent graph
/// context, keep the full push.
///
///   - `skip_repo_context` (Document mode)        → 0
///   - explicit `context { depth 0 }` opt-out      → 0 (pull only)
///   - explicit `callers_of` / `tests_for` request → 8000 full push
///   - small-local / non-tool-using backend        → 8000 full push
///   - strong, tool-capable (the default)          → 1200 thin anchor
pub(super) fn swarm_graph_budget(
    work_unit: &WorkUnit,
    profile: &crate::context_planner::ProviderProfile,
    skip_repo_context: bool,
) -> usize {
    // Matches the chat `agent.anchorBudgetTokens` default. The swarm uses a
    // const rather than the workspace cascade, consistent with its "default
    // topology settings (not workspace cascade)" convention below.
    const SWARM_ANCHOR_BUDGET_TOKENS: usize = 1_200;
    // Full per-agent push budget (the pre-PUSH→PULL swarm default).
    const SWARM_PUSH_BUDGET_TOKENS: usize = 8_000;

    let explicit_context =
        !work_unit.context_callers_of.is_empty() || !work_unit.context_tests_for.is_empty();
    if skip_repo_context {
        0
    } else if work_unit.context_depth == 0 && !explicit_context {
        // Explicit DSL opt-out of pushed graph context → pull only.
        0
    } else if explicit_context
        || profile.bootstrap_tier == crate::context_planner::BootstrapTier::SmallLocal
        || !profile.supports_tool_use
    {
        SWARM_PUSH_BUDGET_TOKENS
    } else {
        SWARM_ANCHOR_BUDGET_TOKENS
    }
}

/// The gaviero tools that an agent running in this process gets, for its
/// prompt. The symbol tools count only when `exposed_tools` names them: they
/// need the enrichment sidecar, and nothing here says whether there is one.
fn gaviero_tool_names(mcp: &McpConfigSynth, exposed_tools: Option<&[String]>) -> Vec<String> {
    if !gaviero_is_reachable(mcp) {
        return Vec::new();
    }
    let mut names = match exposed_tools {
        Some(tools) => tools.to_vec(),
        None => ALL_MCP_TOOLS
            .iter()
            .filter(|name| ![TOOL_SYMBOL_SEARCH, TOOL_SYMBOL_DOC].contains(name))
            .map(|name| name.to_string())
            .collect(),
    };
    names.retain(|name| mcp.permissions.tool_allowed("gaviero", name));
    names
}

/// Run a work unit through any `AgentBackend`, producing an `AgentManifest`.
///
/// When `validation` is provided, runs the validation pipeline after each agent
/// turn. On failure the error is fed back as a corrective prompt and the agent
/// retries up to `work_unit.max_retries` additional times.
///
/// When `repo_map` is provided, a ranked context outline is prepended to the
/// agent's base prompt so that even cheap-tier models have optimal scope.
///
/// The whole dispatch — every retry included — is bounded by
/// `work_unit.timeout_secs`. This is the single choke point every swarm agent
/// passes through, so the bound holds regardless of which backend, dispatch
/// path, or provider session is involved. On expiry the agent becomes a
/// `Failed` manifest rather than an error, so the caller's normal
/// failure handling (delivery gate, loop verdict, merge skip) applies instead
/// of the run unwinding.
#[allow(clippy::too_many_arguments)]
pub async fn run_backend(
    backend: &dyn AgentBackend,
    work_unit: &WorkUnit,
    write_gate: Arc<Mutex<WriteGatePipeline>>,
    workspace_root: &Path,
    memory: Option<&Arc<MemoryStores>>,
    read_namespaces: &[String],
    observer: &dyn AcpObserver,
    validation: Option<&ValidationPipeline>,
    board: Option<&SharedBoard>,
    repo_map: Option<&RepoMap>,
    impact_text: Option<&str>,
    pre_fetched_memory: Option<&str>,
    workspace_extra_tools: &[String],
    tool_policy: Option<&ToolPolicy>,
    exposed_tools: Option<&[String]>,
    skip_repo_context: bool,
    skill_catalog: Option<&crate::skills::SkillCatalog>,
    claims: Option<&crate::write_claims::RunClaims>,
    mcp: Option<&Arc<McpConfigSynth>>,
) -> Result<AgentManifest> {
    let inner = run_backend_inner(
        backend,
        work_unit,
        write_gate,
        workspace_root,
        memory,
        read_namespaces,
        observer,
        validation,
        board,
        repo_map,
        impact_text,
        pre_fetched_memory,
        workspace_extra_tools,
        tool_policy,
        exposed_tools,
        skip_repo_context,
        skill_catalog,
        claims,
        mcp,
    );
    if work_unit.timeout_secs == 0 {
        return inner.await;
    }
    let budget = std::time::Duration::from_secs(work_unit.timeout_secs);
    match tokio::time::timeout(budget, inner).await {
        Ok(result) => result,
        Err(_) => {
            let msg = format!(
                "agent '{}' exceeded its {}s dispatch budget",
                work_unit.id, work_unit.timeout_secs
            );
            tracing::error!("{}", msg);
            observer.on_streaming_status("timed out");
            Ok(AgentManifest {
                work_unit_id: work_unit.id.clone(),
                status: AgentStatus::Failed(msg.clone()),
                modified_files: vec![],
                branch: None,
                summary: Some(msg),
                output: None,
                cost_usd: 0.0,
            })
        }
    }
}

#[tracing::instrument(
    skip(backend, write_gate, memory, observer, validation, board, repo_map, impact_text, pre_fetched_memory, tool_policy, exposed_tools, claims, mcp),
    fields(
        agent_id = %work_unit.id,
        tier = ?work_unit.tier,
        backend_name = backend.name(),
        read_namespaces = read_namespaces.len(),
    )
)]
#[allow(clippy::too_many_arguments)]
async fn run_backend_inner(
    backend: &dyn AgentBackend,
    work_unit: &WorkUnit,
    write_gate: Arc<Mutex<WriteGatePipeline>>,
    workspace_root: &Path,
    memory: Option<&Arc<MemoryStores>>,
    read_namespaces: &[String],
    observer: &dyn AcpObserver,
    validation: Option<&ValidationPipeline>,
    board: Option<&SharedBoard>,
    repo_map: Option<&RepoMap>,
    impact_text: Option<&str>,
    // M7: pre-fetched memory text from SwarmContextBundle. Some → planner
    // skips its own DB query. None → per-runner query (single-agent / tests).
    pre_fetched_memory: Option<&str>,
    // Workspace-level fallback for tool grants. Used only when this
    // unit's DSL `tools [...]` is empty — the DSL stays authoritative
    // when present so the unit's checked-in declaration remains the
    // audit record of which tools it can use.
    workspace_extra_tools: &[String],
    // Shell policy resolved from the *workspace* cascade by the front end.
    // Passed explicitly because `workspace_root` here is the agent's
    // worktree, where no `.gaviero/settings.json` exists.
    tool_policy: Option<&ToolPolicy>,
    exposed_tools: Option<&[String]>,
    skip_repo_context: bool,
    skill_catalog: Option<&crate::skills::SkillCatalog>,
    claims: Option<&crate::write_claims::RunClaims>,
    mcp: Option<&Arc<McpConfigSynth>>,
) -> Result<AgentManifest> {
    let agent_id = format!("agent-{}", work_unit.id);

    // 1. Register scope with write gate (once — persists across retries)
    {
        let mut gate = write_gate.lock().await;
        gate.register_agent_scope(&agent_id, &work_unit.scope);
    }

    // Agents that `produces` a file under a new {{OUT_DIR}} need the parent
    // on disk before the Write tool (or a last-chance file-block salvage)
    // can land. Missing parents are a silent produce-check failure, not a
    // model error.
    for rel in &work_unit.produces {
        if rel.contains("{{") {
            continue;
        }
        let path = workspace_root.join(rel);
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            tokio::fs::create_dir_all(parent).await.ok();
        }
    }

    // 2. Build base prompt (memory + scope + task + optional repo context + impact analysis)
    //
    // M1: route through the planner. Per V9 §11 M1 acceptance, the planner +
    // adapter must produce byte-identical output to the legacy `build_prompt`.
    // The planner is invoked once per swarm attempt with a one-shot
    // ephemeral SessionLedger (Findings D/E in baselines/m0.md: swarm has
    // no persistence, no resume, no replay). The legacy `build_prompt`
    // stays in this file as a parity reference until M10.
    let runtime = RuntimeConfig::default();
    let model_spec = ModelSpec::parse(backend.name());
    let provider_profile = build_provider_profile(&model_spec, &runtime);
    let fingerprint = PlannerFingerprint::from_profile(&provider_profile);
    let mut ledger = SessionLedger::new(&provider_profile, fingerprint);

    let owned_paths_buf: Vec<std::path::PathBuf> = work_unit
        .scope
        .owned_paths
        .iter()
        .map(std::path::PathBuf::from)
        .collect();
    let task_text = if work_unit.coordinator_instructions.is_empty() {
        work_unit.description.clone()
    } else {
        work_unit.coordinator_instructions.clone()
    };

    let memory_query_override = work_unit.memory_read_query.as_deref();
    let memory_limit = work_unit.memory_read_limit.unwrap_or(5);

    // PUSH→PULL Phase 3: strong, tool-capable agents get a thin per-agent
    // anchor over their own scope (built from the warm shared RepoMap) and pull
    // specifics on demand; agents that can't pull keep the full push. See
    // `swarm_graph_budget`.
    let graph_budget_tokens = swarm_graph_budget(work_unit, &provider_profile, skip_repo_context);

    // v1: swarm uses default topology settings (not workspace cascade).
    let topology_config = if skip_repo_context {
        TopologyConfig {
            enabled: false,
            ..TopologyConfig::default()
        }
    } else {
        TopologyConfig::default()
    };
    let topology_body = if topology_config.enabled {
        build_folder_topology(workspace_root, &[], &topology_config)
            .ok()
            .filter(|s| !s.is_empty())
    } else {
        None
    };

    let path_lazy_skills = if let Some(catalog) = skill_catalog {
        crate::skills::union_path_lazy_skills(catalog, &work_unit.scope.owned_paths, Vec::new())
    } else {
        Vec::new()
    };

    let planner_input = PlannerInput {
        user_message: &work_unit.description,
        explicit_refs: &[],
        seed_paths: &owned_paths_buf,
        provider_profile: &provider_profile,
        read_namespaces,
        graph_budget_tokens,
        memory_query_override,
        memory_limit,
        file_ref_blobs: &[],
        pre_fetched_impact_text: impact_text,
        pre_fetched_graph_context: None,
        // M7: use bundle-pre-fetched memory when available; planner
        // short-circuits its DB query when this field is Some.
        pre_fetched_memory_context: pre_fetched_memory,
        // Swarm sub-agents always run in a single per-agent worktree;
        // the workspace-wide multi-folder fan-out is a chat-only
        // feature behind the TUI's `/workspace` command.
        extra_folder_paths: &[],
        extra_repo_maps: &[],
        topology_config,
        pre_fetched_topology: topology_body.as_deref(),
        extra_topology_blocks: &[],
        resolved_skills: &path_lazy_skills,
        bootstrap_arms: crate::context_planner::BootstrapArms::swarm_first_turn(),
    };

    let selections = {
        let mut planner = ContextPlanner {
            memory,
            repo_map,
            ledger: &mut ledger,
            workspace_root,
        };
        planner.plan(&planner_input).await?
    };
    if let Some(err) = &selections.metadata.memory_error {
        observer.on_message_complete(
            "system",
            &format!("Memory unavailable for this unit: {err}"),
        );
    }

    let mut base_prompt = render_swarm_prompt(&selections, &work_unit.scope, &task_text);

    // Prepend discoveries + peer artifact lists from the shared blackboard
    if let Some(b) = board {
        let discoveries = b.format_for_prompt(&work_unit.scope.owned_paths).await;
        if !discoveries.is_empty() {
            base_prompt = format!("{}\n\n{}", discoveries, base_prompt);
        }
        let peers = b
            .format_peer_block(
                &work_unit.id,
                Some(&crate::swarm::board::ArtifactKind::Conclusion),
            )
            .await;
        if !peers.is_empty() {
            base_prompt = format!("{}\n\n{}", peers, base_prompt);
        }
    }

    // 3. Retry loop
    let max_attempts = (work_unit.max_retries as usize) + 1;
    // Union of all files written across all attempts (deduped)
    let mut all_modified: std::collections::HashSet<std::path::PathBuf> = Default::default();
    // Corrective suffix appended to the base prompt on retries
    let mut corrective: Option<String> = None;
    // Spend across every attempt: a corrective retry is paid for too, so each
    // manifest below reports the total, not just its last turn.
    let mut turn_cost_usd = 0.0_f64;
    // This agent invocation's write-claim writer (finished when dropped).
    let agent_claims = claims.and_then(|c| c.register_agent(&work_unit.id, workspace_root));
    if let Some(h) = agent_claims.as_ref().filter(|_| claims.is_some_and(|c| c.trace)) {
        let writer = h.writer.clone();
        let scope = crate::turn_capture::walk::CaptureScope {
            roots: vec![workspace_root.to_path_buf()],
            ..Default::default()
        };
        let _ = tokio::task::spawn_blocking(move || writer.start_tracing(&scope)).await;
    }

    for attempt in 0..max_attempts {
        let prompt = match &corrective {
            None => base_prompt.clone(),
            Some(fix) => format!("{}\n\n{}", base_prompt, fix),
        };

        let mut capabilities = backend.capabilities().with_exposed_tools(exposed_tools);
        if ApiDialect::from_provider(&provider_profile.provider).is_some()
            && let Some(mcp) = mcp
        {
            let names = gaviero_tool_names(mcp, exposed_tools);
            capabilities.retrieval = RetrievalToolset::from_exposed(&names);
        }
        let allowed_tools = if capabilities.tool_use {
            resolve_swarm_tools(&work_unit.extra_allowed_tools, workspace_extra_tools)
        } else {
            vec![]
        };

        let request = CompletionRequest {
            prompt,
            system_prompt: Some(crate::instructions::append_to_system_prompt(
                default_editor_system_prompt(&capabilities),
                workspace_root,
                &[],
            )),
            workspace_root: workspace_root.to_path_buf(),
            additional_roots: vec![],
            allowed_tools,
            file_attachments: vec![],
            conversation_history: vec![],
            file_refs: vec![],
            effort: work_unit.effort.clone(),
            extra: work_unit.extra.clone(),
            max_tokens: None,
            auto_approve: true,
            suppress_hooks: true,
            file_scope: work_unit.scope.clone(),
            tool_policy: tool_policy.cloned(),
            exposed_tools: exposed_tools.map(|s| s.to_vec()),
            write_gate: Some(super::WriteGateHandle(write_gate.clone())),
            claims: agent_claims.clone(),
            mcp: mcp.cloned(),
        };

        // M0 instrumentation: per-attempt dispatch metrics for swarm baselines.
        tracing::info!(
            target: "turn_metrics",
            kind = "swarm",
            backend = backend.name(),
            agent_id = %work_unit.id,
            attempt,
            prompt_chars = request.prompt.len(),
            "turn_dispatch"
        );

        // Stream completion
        let stream_result = backend.stream_completion(request).await;
        let mut stream = match stream_result {
            Ok(s) => s,
            Err(e) => {
                return Ok(AgentManifest {
                    work_unit_id: work_unit.id.clone(),
                    status: AgentStatus::Failed(e.to_string()),
                    modified_files: vec![],
                    branch: None,
                    summary: Some(format!("Backend error: {}", e)),
                    output: None,
                    cost_usd: turn_cost_usd,
                });
            }
        };

        // Consume stream
        let mut attempt_modified: Vec<std::path::PathBuf> = Vec::new();
        let mut full_text = String::new();
        let mut had_error = false;
        let mut error_msg = String::new();
        let mut in_thinking = false;
        let mut read_count: usize = 0;

        while let Some(event_result) = stream.next().await {
            let event = match event_result {
                Ok(ev) => ev,
                Err(e) => {
                    had_error = true;
                    error_msg = e.to_string();
                    break;
                }
            };

            match event {
                UnifiedStreamEvent::TextDelta(text) => {
                    if in_thinking {
                        observer.on_stream_chunk("\n</think>\n");
                        in_thinking = false;
                    }
                    full_text.push_str(&text);
                    observer.on_stream_chunk(&text);
                }
                UnifiedStreamEvent::ThinkingDelta(text) => {
                    if !in_thinking {
                        observer.on_stream_chunk("<think>\n");
                        in_thinking = true;
                    }
                    observer.on_stream_chunk(&text);
                }
                UnifiedStreamEvent::ToolCallStart { name, args, .. } => {
                    if name == "Read" {
                        read_count += 1;
                    }
                    let summary =
                        crate::acp::client::format_tool_summary(&name, &args, workspace_root);
                    observer.on_tool_call_started(&summary);
                    observer.on_streaming_status(&format!("Using {}...", name));
                }
                UnifiedStreamEvent::ToolCallDelta { .. } => {}
                UnifiedStreamEvent::ToolCallEnd { .. } => {}
                UnifiedStreamEvent::PathsModified(paths) => {
                    if let Some(h) = &agent_claims {
                        h.writer.record_all(
                            &paths
                                .iter()
                                .cloned()
                                .map(crate::write_claims::FileWrite::unknown)
                                .collect::<Vec<_>>(),
                        );
                    }
                    attempt_modified.extend(paths);
                }
                UnifiedStreamEvent::FilesWritten(writes) => {
                    if let Some(h) = &agent_claims {
                        h.writer.record_all(&writes);
                    }
                }
                UnifiedStreamEvent::FileBlock { path, content } => {
                    match propose_write(
                        &agent_id,
                        Some(&agent_id),
                        &path,
                        &content,
                        workspace_root,
                        &write_gate,
                        observer,
                        agent_claims.as_ref().map(|h| h.writer.as_ref()),
                    )
                    .await
                    {
                        Ok(true) => {
                            attempt_modified.push(workspace_root.join(&path));
                        }
                        Ok(false) => {}
                        // A proposal that cannot be written is a silent data
                        // loss bug, not a warning: the agent believes it
                        // delivered the file, the manifest reports Completed
                        // with no modified files, and downstream consumers
                        // (loop judges, merge, verification) score a panel
                        // that is missing a member. Fail the attempt so the
                        // retry path — and ultimately the manifest — sees it.
                        Err(e) => {
                            had_error = true;
                            error_msg = format!(
                                "failed to apply file proposal for {}: {e:#}",
                                path.display()
                            );
                            tracing::error!("{}", error_msg);
                            break;
                        }
                    }
                }
                UnifiedStreamEvent::Usage(usage) => {
                    if let Some(c) = usage.cost_usd {
                        turn_cost_usd += c;
                    }
                    // M0 instrumentation: log provider-reported token usage.
                    tracing::info!(
                        target: "turn_metrics",
                        kind = "swarm",
                        agent_id = %work_unit.id,
                        attempt,
                        input_tokens = usage.input_tokens,
                        output_tokens = usage.output_tokens,
                        duration_ms = ?usage.duration_ms,
                        "token_usage"
                    );
                }
                UnifiedStreamEvent::Error(msg) => {
                    had_error = true;
                    error_msg = msg;
                }
                UnifiedStreamEvent::Done(_) => {
                    break;
                }
            }
        }

        if in_thinking {
            observer.on_stream_chunk("\n</think>\n");
        }

        // M0 instrumentation: emit per-attempt Read tool count.
        tracing::info!(
            target: "turn_metrics",
            kind = "swarm",
            agent_id = %work_unit.id,
            attempt,
            read_count,
            "turn_read_count"
        );

        if had_error {
            // Propagate hard errors immediately
            return Ok(AgentManifest {
                work_unit_id: work_unit.id.clone(),
                status: AgentStatus::Failed(error_msg.clone()),
                modified_files: all_modified.into_iter().collect(),
                branch: None,
                summary: Some(error_msg),
                output: if full_text.is_empty() {
                    None
                } else {
                    Some(full_text.clone())
                },
                cost_usd: turn_cost_usd,
            });
        }

        if !full_text.is_empty() {
            observer.on_message_complete("assistant", &full_text);

            // Parse and post discoveries to the shared board
            if let Some(b) = board {
                for entry in parse_discoveries(&work_unit.id, &full_text) {
                    b.post(entry).await;
                }
            }
        }

        all_modified.extend(attempt_modified.iter().cloned());

        // Auto-register conclusion artifacts written by this unit
        if let Some(b) = board {
            for path in attempt_modified.iter() {
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if name.contains("-conclusion-v") && name.ends_with(".md") {
                    let key = name.trim_end_matches(".md").to_string();
                    let _ = b
                        .publish(
                            crate::swarm::board::ArtifactKind::Conclusion,
                            &work_unit.id,
                            &key,
                            Some(path),
                            None,
                            work_unit.scope.owned_paths.clone(),
                            None,
                        )
                        .await;
                }
                if name == "spawn_manifest.json"
                    || (name.starts_with("from-") && name.ends_with(".json"))
                {
                    let _ = b
                        .publish(
                            crate::swarm::board::ArtifactKind::SpawnManifest,
                            &work_unit.id,
                            name.trim_end_matches(".json"),
                            Some(path),
                            None,
                            vec![],
                            None,
                        )
                        .await;
                }
            }
            // Also scan workspace shallowly for conclusion files this agent owns
            b.auto_register_conclusions(&work_unit.id, workspace_root, None)
                .await;
        }

        // 4. Inline validation
        if let Some(vp) = validation {
            let files: Vec<std::path::PathBuf> = all_modified.iter().cloned().collect();
            if !files.is_empty() {
                let next_attempt = attempt + 1;
                let can_retry = next_attempt < max_attempts;

                let failure = vp
                    .run_reporting(&files, workspace_root, false, |gate, passed| {
                        observer.on_validation_result(gate, passed, None);
                    })
                    .await;

                if let Some((gate_name, result)) = failure {
                    let message = result.message().unwrap_or("validation failed").to_string();
                    observer.on_validation_result(gate_name, false, Some(&message));

                    if can_retry {
                        observer.on_validation_retry(next_attempt as u8, work_unit.max_retries);
                        // Build corrective prompt using the first failed file as context
                        let failed_file = files
                            .first()
                            .map(|p| p.as_path())
                            .unwrap_or(std::path::Path::new("unknown"));
                        corrective = Some(crate::validation_gate::corrective_prompt(
                            gate_name,
                            failed_file,
                            &message,
                        ));
                        continue; // retry
                    }
                    // Exhausted retries — soft failure: agent output exists but is flagged
                    tracing::warn!(
                        "Agent {} exhausted retries ({} attempts), marking SoftFailure",
                        work_unit.id,
                        max_attempts
                    );
                    return Ok(AgentManifest {
                        work_unit_id: work_unit.id.clone(),
                        status: AgentStatus::Failed(format!(
                            "validation failed after {} retries: {}",
                            max_attempts, message
                        )),
                        modified_files: all_modified.into_iter().collect(),
                        branch: None,
                        summary: Some(format!("Validation failed ({}): {}", gate_name, message)),
                        output: if full_text.is_empty() {
                            None
                        } else {
                            Some(full_text.clone())
                        },
                        cost_usd: turn_cost_usd,
                    });
                }
            }
        }

        // 5. Output contract (DSL `agent { produces [...] }`).
        //
        // Completing a turn is not the same as delivering. A model can
        // narrate a file it never wrote, a proposal can be dropped by scope,
        // and a provider that edits through its own tools reports no
        // modified_files either way — all three end here as `Completed` with
        // the artefact absent. Checking the declared paths is the only signal
        // that distinguishes them, so it decides the manifest status.
        let mut missing = work_unit.missing_declared_artifacts(workspace_root);
        if !missing.is_empty() && !full_text.is_empty() {
            // Claude swarm writes go through native Write/Edit tools, not
            // `FileBlock` events. Models still dump `<file path="…">` in the
            // assistant text (the system prompt tells them not to). When a
            // declared artefact is missing, apply matching in-band blocks
            // through the Write Gate so a narrated inventory.md counts.
            // Bare prose ("Both files written.") still fails — see the
            // missing-output test.
            let blocks = crate::acp::protocol::parse_file_blocks(&full_text);
            for rel in missing.iter() {
                let want = crate::types::normalize_path(rel);
                let Some((_, content)) = blocks
                    .iter()
                    .find(|(p, _)| crate::types::normalize_path(&p.to_string_lossy()) == want)
                else {
                    continue;
                };
                match propose_write(
                    &agent_id,
                    Some(&agent_id),
                    std::path::Path::new(rel),
                    content,
                    workspace_root,
                    &write_gate,
                    observer,
                    agent_claims.as_ref().map(|h| h.writer.as_ref()),
                )
                .await
                {
                    Ok(true) => {
                        all_modified.insert(workspace_root.join(rel));
                    }
                    Ok(false) => {}
                    Err(e) => {
                        tracing::warn!(
                            "failed to apply in-band file block for declared output {rel}: {e:#}"
                        );
                    }
                }
            }
            missing = work_unit.missing_declared_artifacts(workspace_root);
        }
        if !missing.is_empty() {
            let next_attempt = attempt + 1;
            if next_attempt < max_attempts {
                observer.on_validation_retry(next_attempt as u8, work_unit.max_retries);
                corrective = Some(format!(
                    "You did not write the file(s) you were required to produce: {}.\n\
                     Paths are relative to the workspace root. Write each one now, in full, \
                     with the exact path given — do not rename, do not write a different \
                     version, and do not describe the content instead of writing it.",
                    missing.join(", ")
                ));
                continue; // retry
            }
            tracing::error!(
                "Agent {} completed without producing {:?} after {} attempt(s)",
                work_unit.id,
                missing,
                max_attempts
            );
            return Ok(AgentManifest {
                work_unit_id: work_unit.id.clone(),
                status: AgentStatus::Failed(format!(
                    "declared output missing after {} attempt(s): {}",
                    max_attempts,
                    missing.join(", ")
                )),
                modified_files: all_modified.into_iter().collect(),
                branch: None,
                summary: Some(format!("Missing declared output: {}", missing.join(", "))),
                output: if full_text.is_empty() {
                    None
                } else {
                    Some(full_text.clone())
                },
                cost_usd: turn_cost_usd,
            });
        }

        // Validation passed (or no validator) — done
        return Ok(AgentManifest {
            work_unit_id: work_unit.id.clone(),
            status: AgentStatus::Completed,
            modified_files: all_modified.into_iter().collect(),
            branch: None,
            summary: Some(format!("Modified {} files", attempt_modified.len())),
            output: if full_text.is_empty() {
                None
            } else {
                Some(full_text)
            },
            cost_usd: turn_cost_usd,
        });
    }

    // Should be unreachable (loop always returns), but provide a fallback
    Ok(AgentManifest {
        work_unit_id: work_unit.id.clone(),
        status: AgentStatus::Completed,
        modified_files: all_modified.into_iter().collect(),
        branch: None,
        summary: Some("completed".into()),
        output: None,
        cost_usd: turn_cost_usd,
    })
}

/// Create a write proposal through the Write Gate.
///
/// Returns `Ok(true)` if a proposal was created, `Ok(false)` if skipped
/// (sensitive path, scope rejected, duplicate, unchanged content, empty diff).
pub(crate) async fn propose_write(
    agent_id: &str,
    conv_id: Option<&str>,
    rel_path: &Path,
    proposed_content: &str,
    workspace_root: &Path,
    write_gate: &Arc<Mutex<WriteGatePipeline>>,
    observer: &dyn AcpObserver,
    claims: Option<&crate::write_claims::ClaimWriter>,
) -> Result<bool> {
    let abs_path = workspace_root.join(rel_path);

    // Sensitive paths are a separate authorization rail from the agent's
    // declared scope. A scope commonly owns `.`, which must not authorize
    // credentials unless the workspace explicitly exempts the path.
    if let Some(reason) = SensitivePolicy::resolve(workspace_root).refusal(rel_path) {
        tracing::warn!(
            "Blocked write by agent '{}' to sensitive path '{}': {}",
            agent_id,
            rel_path.display(),
            reason
        );
        return Ok(false);
    }

    // 1. Scope check + collect conflict peers + allocate ID. Same-path
    // collisions used to drop the later proposal; now we pair the two so
    // the reviewer sees both and resolves with a pick-one decision.
    let (id, is_deferred, conflict_peers) = {
        let mut gate = write_gate.lock().await;
        let path_str = rel_path.to_string_lossy();
        if !gate.is_scope_allowed(agent_id, &path_str) {
            // Dropping the proposal is correct, but say whose it was and
            // against what — an out-of-scope path is usually a workflow
            // misconfiguration (wrong OUT_DIR, stale glob) and the agent
            // otherwise completes as if the file had been written.
            tracing::warn!(
                "Scope rejected: agent '{}' may not write '{}' (owned: {:?})",
                agent_id,
                rel_path.display(),
                gate.owned_paths_for(agent_id)
            );
            return Ok(false);
        }
        let peers = gate.conflict_candidates_for_path(&abs_path);
        let id = gate.next_id();
        let is_deferred = gate.is_deferred_for_conv(conv_id);
        if !peers.is_empty() {
            tracing::warn!(
                "Pairing proposal for {} as conflict with {} existing proposal(s)",
                rel_path.display(),
                peers.len()
            );
        }
        (id, is_deferred, peers)
    };

    // 2. Read original + build proposal (outside lock)
    let original = if abs_path.exists() {
        tokio::fs::read_to_string(&abs_path)
            .await
            .unwrap_or_default()
    } else {
        String::new()
    };

    if original == proposed_content {
        return Ok(false);
    }

    let mut proposal = WriteGatePipeline::build_proposal(
        id,
        agent_id,
        conv_id,
        &abs_path,
        &original,
        proposed_content,
    );

    if proposal.structural_hunks.is_empty() {
        return Ok(false);
    }

    // Seed the conflict link before insertion so the new proposal carries
    // its peers from the moment observers see it.
    proposal.conflicts_with = conflict_peers.clone();

    // 3. Insert proposal + back-fill peers' `conflicts_with`.
    let auto_accept_result = {
        let mut gate = write_gate.lock().await;
        let action = gate.insert_proposal(proposal);
        if !conflict_peers.is_empty() {
            gate.mark_conflict_pair(id, &conflict_peers);
        }
        action
    };

    // 4. Notify observer if deferred
    if is_deferred {
        let old = if original.is_empty() {
            None
        } else {
            Some(original.as_str())
        };
        observer.on_proposal_deferred(&abs_path, old, proposed_content);
    }

    // 5. Auto-accept: perform the disk action outside the lock, and report
    // it as written (hashed before the write: a write claim's proof).
    if let Some(action) = auto_accept_result {
        match action {
            AutoAcceptAction::Write { path, content } => {
                if let Some(w) = claims {
                    w.record_before(&path);
                }
                let claim = crate::write_claims::FileWrite::before_now(&path);
                // Agents legitimately create the first file in a new artefact
                // directory ({{OUT_DIR}} on the init pass, for instance), so a
                // missing parent is expected rather than an error.
                if let Some(parent) = path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    tokio::fs::create_dir_all(parent).await.map_err(|e| {
                        anyhow::anyhow!(
                            "creating parent directory {} for auto-accepted file: {}",
                            parent.display(),
                            e
                        )
                    })?;
                }
                tokio::fs::write(&path, &content)
                    .await
                    .map_err(|e| anyhow::anyhow!("writing auto-accepted file: {}", e))?;
                observer.on_files_written(std::slice::from_ref(&claim));
                if let Some(w) = claims {
                    w.record(&claim);
                }
            }
            AutoAcceptAction::Delete { path } => {
                if let Some(w) = claims {
                    w.record_before(&path);
                }
                let claim = crate::write_claims::FileWrite::before_now(&path);
                match tokio::fs::remove_file(&path).await {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        return Err(anyhow::anyhow!("removing auto-accepted file: {}", e));
                    }
                }
                observer.on_files_written(std::slice::from_ref(&claim));
                if let Some(w) = claims {
                    w.record(&claim);
                }
            }
        }
    }

    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observer::AcpObserver;
    use crate::swarm::backend::mock::MockBackend;
    use crate::swarm::backend::{StopReason, UnifiedStreamEvent};
    use crate::types::FileScope;
    use crate::write_gate::{WriteGatePipeline, WriteMode};
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A recording observer for tests.
    struct TestObserver {
        chunks: Mutex<Vec<String>>,
        message_complete: AtomicBool,
    }

    impl TestObserver {
        fn new() -> Self {
            Self {
                chunks: Mutex::new(Vec::new()),
                message_complete: AtomicBool::new(false),
            }
        }

        async fn chunks(&self) -> Vec<String> {
            self.chunks.lock().await.clone()
        }
    }

    impl AcpObserver for TestObserver {
        fn on_stream_chunk(&self, text: &str) {
            // Use try_lock for sync context
            if let Ok(mut chunks) = self.chunks.try_lock() {
                chunks.push(text.to_string());
            }
        }
        fn on_tool_call_started(&self, _name: &str) {}
        fn on_streaming_status(&self, _status: &str) {}
        fn on_message_complete(&self, _role: &str, _content: &str) {
            self.message_complete.store(true, Ordering::Relaxed);
        }
        fn on_proposal_deferred(
            &self,
            _path: &Path,
            _old_content: Option<&str>,
            _new_content: &str,
        ) {
        }
    }

    fn test_work_unit() -> WorkUnit {
        WorkUnit {
            id: "test-unit".into(),
            description: "test task".into(),
            scope: FileScope {
                owned_paths: vec!["src/".into()],
                read_only_paths: vec![],
                interface_contracts: HashMap::new(),
            },
            produces_json: vec![],
            produces: vec![],
            depends_on: vec![],
            backend: Default::default(),
            model: None,
            effort: None,
            extra: Vec::new(),
            tier: crate::types::ModelTier::Cheap,
            privacy: crate::types::PrivacyLevel::Public,
            coordinator_instructions: String::new(),
            estimated_tokens: 0,
            max_retries: 1,
            timeout_secs: 3600,
            escalation_tier: None,
            read_namespaces: None,
            write_namespace: None,
            memory_importance: None,
            staleness_sources: vec![],
            memory_read_query: None,
            memory_read_limit: None,
            memory_write_content: None,
            impact_scope: false,
            context_callers_of: vec![],
            context_tests_for: vec![],
            context_depth: 2,
            extra_allowed_tools: vec![],
        }
    }

    struct NoopWriteGateObserver;
    impl crate::observer::WriteGateObserver for NoopWriteGateObserver {
        fn on_proposal_created(&self, _proposal: &crate::types::WriteProposal) {}
        fn on_proposal_updated(&self, _proposal_id: u64) {}
        fn on_proposal_finalized(&self, _path: &str) {}
    }

    // ── PUSH→PULL Phase 3: swarm per-agent outline budget ───────────────

    #[test]
    fn swarm_graph_budget_thin_anchor_for_strong_tool_capable() {
        let unit = test_work_unit(); // default context_depth 2, no callers/tests
        let strong = build_provider_profile(
            &ModelSpec::parse("claude:sonnet"),
            &RuntimeConfig::default(),
        );
        // Strong, tool-capable, default depth → thin 1200 anchor (pull on demand).
        assert_eq!(swarm_graph_budget(&unit, &strong, false), 1_200);
        // Document mode (skip_repo_context) → nothing injected.
        assert_eq!(swarm_graph_budget(&unit, &strong, true), 0);
    }

    #[test]
    fn swarm_graph_budget_full_push_for_small_local() {
        let unit = test_work_unit();
        let small = build_provider_profile(
            &ModelSpec::parse("ollama:llama3"),
            &RuntimeConfig::default(),
        );
        // Small-local / non-tool agents keep the full 8000 push (can't pull).
        assert_eq!(swarm_graph_budget(&unit, &small, false), 8_000);
    }

    #[test]
    fn swarm_graph_budget_explicit_context_forces_push() {
        let strong = build_provider_profile(
            &ModelSpec::parse("claude:sonnet"),
            &RuntimeConfig::default(),
        );
        // Explicit callers_of → full push even for a strong agent.
        let mut callers = test_work_unit();
        callers.context_callers_of = vec!["src/lib.rs".to_string()];
        assert_eq!(swarm_graph_budget(&callers, &strong, false), 8_000);
        // Explicit tests_for → full push.
        let mut tests = test_work_unit();
        tests.context_tests_for = vec!["src/lib.rs".to_string()];
        assert_eq!(swarm_graph_budget(&tests, &strong, false), 8_000);
    }

    #[test]
    fn swarm_graph_budget_depth_zero_optout_is_pull_only() {
        let strong = build_provider_profile(
            &ModelSpec::parse("claude:sonnet"),
            &RuntimeConfig::default(),
        );
        let mut unit = test_work_unit();
        unit.context_depth = 0; // explicit `context { depth 0 }`, no callers/tests
        assert_eq!(swarm_graph_budget(&unit, &strong, false), 0);
    }

    // ── gaviero's tools in the prompt of an in-process agent ────────────

    /// Answers at once and keeps the system prompt it was given.
    struct PromptRecorder(&'static str, std::sync::Mutex<String>);

    #[async_trait::async_trait]
    impl AgentBackend for PromptRecorder {
        async fn stream_completion(
            &self,
            request: CompletionRequest,
        ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<UnifiedStreamEvent>> + Send>>>
        {
            assert!(request.mcp.is_some());
            *self.1.lock().unwrap() = request.system_prompt.unwrap();
            let done = UnifiedStreamEvent::Done(StopReason::EndTurn);
            Ok(Box::pin(futures::stream::iter([Ok(done)])))
        }

        fn capabilities(&self) -> crate::swarm::backend::Capabilities {
            crate::swarm::backend::Capabilities { tool_use: true, ..Default::default() }
        }

        fn name(&self) -> &str {
            self.0
        }

        async fn health_check(&self) -> Result<()> {
            Ok(())
        }
    }

    async fn system_prompt(
        backend: &'static str,
        mcp: &McpConfigSynth,
        exposed: Option<&[String]>,
    ) -> String {
        let backend = PromptRecorder(backend, Default::default());
        let write_gate = Arc::new(Mutex::new(WriteGatePipeline::new(
            WriteMode::AutoAccept,
            Box::new(NoopWriteGateObserver),
        )));
        let dir = tempfile::tempdir().unwrap();
        run_backend(
            &backend,
            &test_work_unit(),
            write_gate,
            dir.path(),
            None,
            &["default".to_string()],
            &TestObserver::new(),
            None,
            None,
            None,
            None,
            None,
            &[],
            None,
            exposed,
            true,
            None,
            None,
            Some(&Arc::new(mcp.clone())),
        )
        .await
        .unwrap();
        backend.1.into_inner().unwrap()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_prompt_names_gavieros_tools_only_when_the_agent_gets_them() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = crate::mcp::McpEndpoint::Unix(dir.path().join("mcp.sock"));
        let embedder = Arc::new(crate::memory::NullEmbedder::new(16));
        let server = crate::mcp::GavieroMcpServer::with_defaults(
            MemoryStores::for_tests_in_memory(embedder).unwrap(),
            dir.path().to_path_buf(),
        );
        let handle = crate::mcp::spawn_mcp_server(server, &endpoint).unwrap();
        let mcp = McpConfigSynth { endpoint, ..Default::default() };
        let deny = |pattern: &str| McpConfigSynth {
            permissions: crate::mcp::McpPermissions { allow: vec![], deny: vec![pattern.into()] },
            ..mcp.clone()
        };

        for backend in ["llamacpp:qwen", "deepseek:deepseek-flash"] {
            let prompt = system_prompt(backend, &mcp, None).await;
            assert!(prompt.contains("memory_search for prior decisions"), "{prompt}");
            assert!(prompt.contains("node_doc(path)"), "{prompt}");
            assert!(!prompt.contains("symbol_search"), "{prompt}");
        }
        let exposed = ["memory_search".to_string(), "symbol_search".to_string()];
        let prompt = system_prompt("llamacpp:qwen", &mcp, Some(&exposed)).await;
        assert!(prompt.contains("memory_search for prior decisions"), "{prompt}");
        assert!(prompt.contains("symbol_search(query)"), "{prompt}");
        assert!(!prompt.contains("node_doc"), "{prompt}");

        let prompt = system_prompt("llamacpp:qwen", &deny("gaviero:memory_*"), None).await;
        assert!(!prompt.contains("memory_search for prior decisions"), "{prompt}");
        assert!(prompt.contains("node_doc(path)"), "{prompt}");
        let prompt = system_prompt("llamacpp:qwen", &deny("gaviero:*"), None).await;
        assert!(!prompt.contains("read-only repository tools"), "{prompt}");

        // Every other backend says itself what it has.
        let prompt = system_prompt("ollama:llama3", &mcp, None).await;
        assert!(!prompt.contains("read-only repository tools"), "{prompt}");

        handle.shutdown().await;
        let prompt = system_prompt("llamacpp:qwen", &mcp, Some(&exposed)).await;
        assert!(!prompt.contains("read-only repository tools"), "{prompt}");
    }

    // Test 17: Trait runner success path
    #[tokio::test]
    async fn test_run_backend_success() {
        let events = vec![
            UnifiedStreamEvent::TextDelta("hello ".into()),
            UnifiedStreamEvent::TextDelta("world".into()),
            UnifiedStreamEvent::Done(StopReason::EndTurn),
        ];
        let backend = MockBackend::new("test", events);
        let write_gate = Arc::new(Mutex::new(WriteGatePipeline::new(
            WriteMode::AutoAccept,
            Box::new(NoopWriteGateObserver),
        )));
        let observer = TestObserver::new();
        let unit = test_work_unit();

        let manifest = run_backend(
            &backend,
            &unit,
            write_gate,
            Path::new("/tmp/workspace"),
            None,
            &["default".to_string()],
            &observer,
            None,
            None,
            None,
            None,
            None,
            &[],
            None,
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        assert!(matches!(manifest.status, AgentStatus::Completed));
        assert!(observer.message_complete.load(Ordering::Relaxed));

        let chunks = observer.chunks().await;
        assert_eq!(chunks, vec!["hello ", "world"]);
    }

    // Test 18: Trait runner failure path
    #[tokio::test]
    async fn test_run_backend_failure() {
        let events = vec![
            UnifiedStreamEvent::Error("model unavailable".into()),
            UnifiedStreamEvent::Done(StopReason::Error),
        ];
        let backend = MockBackend::new("test", events);
        let write_gate = Arc::new(Mutex::new(WriteGatePipeline::new(
            WriteMode::AutoAccept,
            Box::new(NoopWriteGateObserver),
        )));
        let observer = TestObserver::new();
        let unit = test_work_unit();

        let manifest = run_backend(
            &backend,
            &unit,
            write_gate,
            Path::new("/tmp/workspace"),
            None,
            &["default".to_string()],
            &observer,
            None,
            None,
            None,
            None,
            None,
            &[],
            None,
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        assert!(matches!(manifest.status, AgentStatus::Failed(_)));
        if let AgentStatus::Failed(msg) = &manifest.status {
            assert!(msg.contains("model unavailable"));
        }
    }

    // Test 19: FileBlock triggers write gate proposal
    #[tokio::test]
    async fn test_run_backend_file_block_creates_proposal() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path();

        // Create the src/ directory and a file to propose changes to
        std::fs::create_dir_all(workspace.join("src")).unwrap();
        std::fs::write(workspace.join("src/main.rs"), "fn main() {}").unwrap();

        let events = vec![
            UnifiedStreamEvent::FileBlock {
                path: PathBuf::from("src/main.rs"),
                content: "fn main() { println!(\"hello\"); }".into(),
            },
            UnifiedStreamEvent::Done(StopReason::EndTurn),
        ];
        let backend = MockBackend::new("test", events);
        let write_gate = Arc::new(Mutex::new(WriteGatePipeline::new(
            WriteMode::Deferred,
            Box::new(NoopWriteGateObserver),
        )));
        let observer = TestObserver::new();
        let unit = test_work_unit();

        let manifest = run_backend(
            &backend,
            &unit,
            write_gate.clone(),
            workspace,
            None,
            &["default".to_string()],
            &observer,
            None,
            None,
            None,
            None,
            None,
            &[],
            None,
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        assert!(matches!(manifest.status, AgentStatus::Completed));
        assert_eq!(manifest.modified_files.len(), 1);

        // Verify proposal exists in write gate
        let gate = write_gate.lock().await;
        let proposals = gate.pending_proposals();
        assert_eq!(proposals.len(), 1);
        assert!(proposals[0].file_path.ends_with("src/main.rs"));
    }

    // Test 20: Scope enforcement — out-of-scope FileBlock rejected
    #[tokio::test]
    async fn test_run_backend_scope_enforcement() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path();

        std::fs::create_dir_all(workspace.join("tests")).unwrap();
        std::fs::write(workspace.join("tests/foo.rs"), "// test").unwrap();

        let events = vec![
            UnifiedStreamEvent::FileBlock {
                path: PathBuf::from("tests/foo.rs"),
                content: "// modified test".into(),
            },
            UnifiedStreamEvent::Done(StopReason::EndTurn),
        ];
        let backend = MockBackend::new("test", events);
        let write_gate = Arc::new(Mutex::new(WriteGatePipeline::new(
            WriteMode::AutoAccept,
            Box::new(NoopWriteGateObserver),
        )));
        let observer = TestObserver::new();
        // WorkUnit scope is restricted to src/ — tests/ is out of scope
        let unit = test_work_unit();

        let manifest = run_backend(
            &backend,
            &unit,
            write_gate,
            workspace,
            None,
            &["default".to_string()],
            &observer,
            None,
            None,
            None,
            None,
            None,
            &[],
            None,
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        // Should complete but with no modified files (scope rejected)
        assert!(matches!(manifest.status, AgentStatus::Completed));
        assert_eq!(manifest.modified_files.len(), 0);
    }

    // Test 21: Auto-accepted file blocks create their parent directory.
    //
    // The init pass of a document workflow writes the first artefact into an
    // {{OUT_DIR}} that does not exist yet. Without `create_dir_all` the write
    // failed, the error was logged and swallowed, and the agent reported
    // Completed having produced nothing.
    #[tokio::test]
    async fn run_backend_records_file_blocks_and_files_written_as_agent_claims() {
        use crate::write_claims::{
            Before, ClaimJournal, FileWrite, RunClaims, SwarmClaimConfig, WriterKind,
        };
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("ws");
        std::fs::create_dir_all(workspace.join("src")).unwrap();
        let edited = workspace.join("src/edited.rs");
        std::fs::write(&edited, "fn x() {}\n").unwrap();

        let events = vec![
            UnifiedStreamEvent::FileBlock {
                path: PathBuf::from("src/new.md"),
                content: "# new\n".into(),
            },
            UnifiedStreamEvent::FilesWritten(vec![FileWrite::unknown(&edited)]),
            UnifiedStreamEvent::Done(StopReason::EndTurn),
        ];
        let backend = MockBackend::new("test", events);
        let write_gate = Arc::new(Mutex::new(WriteGatePipeline::new(
            WriteMode::AutoAccept,
            Box::new(NoopWriteGateObserver),
        )));
        let observer = TestObserver::new();
        let unit = test_work_unit(); // owns src/
        let journal = ClaimJournal::at(tmp.path().join("claims"));
        let run = RunClaims::start(
            &SwarmClaimConfig {
                journal: journal.clone(),
                label: "t".into(),
                consume: true,
                trace: false,
            },
            "r1",
            &workspace,
        )
        .expect("run writer");

        let manifest = run_backend(
            &backend,
            &unit,
            write_gate,
            &workspace,
            None,
            &["default".to_string()],
            &observer,
            None,
            None,
            None,
            None,
            None,
            &[],
            None,
            None,
            false,
            None,
            Some(&run),
            None,
        )
        .await
        .unwrap();
        assert!(matches!(manifest.status, AgentStatus::Completed));

        let snap = journal.snapshot(0);
        let agent = snap
            .writers
            .iter()
            .find(|w| w.info.kind == WriterKind::SwarmAgent)
            .expect("agent writer registered");
        assert_eq!(agent.info.label, format!("t · {}", unit.id));
        assert!(agent.info.ended_ns.is_some(), "the agent writer finished");
        let new_key = crate::write_claims::claim_key(&workspace.join("src/new.md"));
        let edited_key = crate::write_claims::claim_key(&edited);
        let block = agent
            .claims
            .iter()
            .find(|c| c.key == new_key)
            .expect("FileBlock claimed");
        assert_eq!(block.before, Before::Absent, "a new file");
        assert!(block.after.is_some());
        assert!(
            agent.claims.iter().any(|c| c.key == edited_key),
            "FilesWritten claimed: {:?}",
            agent.claims
        );
    }

    #[tokio::test]
    async fn test_run_backend_file_block_creates_missing_parent_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path();

        let events = vec![
            UnifiedStreamEvent::FileBlock {
                path: PathBuf::from("src/deeply/nested/out.md"),
                content: "## Conclusion\n".into(),
            },
            UnifiedStreamEvent::Done(StopReason::EndTurn),
        ];
        let backend = MockBackend::new("test", events);
        let write_gate = Arc::new(Mutex::new(WriteGatePipeline::new(
            WriteMode::AutoAccept,
            Box::new(NoopWriteGateObserver),
        )));
        let observer = TestObserver::new();
        let unit = test_work_unit(); // owns src/

        let manifest = run_backend(
            &backend,
            &unit,
            write_gate,
            workspace,
            None,
            &["default".to_string()],
            &observer,
            None,
            None,
            None,
            None,
            None,
            &[],
            None,
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        assert!(matches!(manifest.status, AgentStatus::Completed));
        assert_eq!(manifest.modified_files.len(), 1);
        // Trailing whitespace is normalized when the gate reassembles the
        // accepted hunks; what matters here is that the file exists at all.
        let written = std::fs::read_to_string(workspace.join("src/deeply/nested/out.md")).unwrap();
        assert_eq!(written.trim_end(), "## Conclusion");
    }

    // Test 21b: `produces` turns "completed but empty-handed" into Failed.
    //
    // The agent narrates success and the stream ends cleanly; nothing was
    // written. Without the output contract this is indistinguishable from a
    // real success, which is what let a silent reviewer survive four
    // iterations of a consensus loop.
    #[tokio::test]
    async fn test_run_backend_fails_when_declared_output_is_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path();

        let events = vec![
            UnifiedStreamEvent::TextDelta("Both files written.".into()),
            UnifiedStreamEvent::Done(StopReason::EndTurn),
        ];
        let backend = MockBackend::new("test", events);
        let write_gate = Arc::new(Mutex::new(WriteGatePipeline::new(
            WriteMode::AutoAccept,
            Box::new(NoopWriteGateObserver),
        )));
        let observer = TestObserver::new();
        let mut unit = test_work_unit();
        unit.max_retries = 0; // single attempt, no corrective retry
        unit.produces = vec!["src/report.md".into()];

        let manifest = run_backend(
            &backend,
            &unit,
            write_gate,
            workspace,
            None,
            &["default".to_string()],
            &observer,
            None,
            None,
            None,
            None,
            None,
            &[],
            None,
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        match &manifest.status {
            AgentStatus::Failed(msg) => assert!(msg.contains("src/report.md"), "got: {msg}"),
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    /// `produces json`: a declared file that exists but does not parse as
    /// JSON gets the corrective retry, then fails the agent.
    #[tokio::test]
    async fn invalid_json_produces_fails_after_retry() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path();

        let events = vec![
            UnifiedStreamEvent::TextDelta(
                "<file path=\"src/report.json\">
{not json
</file>
".into(),
            ),
            UnifiedStreamEvent::Done(StopReason::EndTurn),
        ];
        let backend = MockBackend::new("test", events);
        let write_gate = Arc::new(Mutex::new(WriteGatePipeline::new(
            WriteMode::AutoAccept,
            Box::new(NoopWriteGateObserver),
        )));
        let observer = TestObserver::new();
        let mut unit = test_work_unit();
        unit.max_retries = 1;
        unit.produces = vec!["src/report.json".into()];
        unit.produces_json = vec!["src/report.json".into()];

        let manifest = run_backend(
            &backend,
            &unit,
            write_gate,
            workspace,
            None,
            &["default".to_string()],
            &observer,
            None,
            None,
            None,
            None,
            None,
            &[],
            None,
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        assert!(
            workspace.join("src/report.json").exists(),
            "the in-band block is applied, so the failure is about JSON, not absence"
        );
        match &manifest.status {
            AgentStatus::Failed(msg) => assert!(msg.contains("invalid JSON"), "got: {msg}"),
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    /// A corrective retry is paid for too: the manifest reports the cost of
    /// every attempt, not just the last turn.
    #[tokio::test]
    async fn cost_accumulates_across_retries() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path();

        let events = vec![
            UnifiedStreamEvent::TextDelta("Both files written.".into()),
            UnifiedStreamEvent::Usage(crate::swarm::backend::TokenUsage {
                input_tokens: 10,
                output_tokens: 5,
                cost_usd: Some(0.5),
                duration_ms: None,
            }),
            UnifiedStreamEvent::Done(StopReason::EndTurn),
        ];
        let backend = MockBackend::new("test", events);
        let write_gate = Arc::new(Mutex::new(WriteGatePipeline::new(
            WriteMode::AutoAccept,
            Box::new(NoopWriteGateObserver),
        )));
        let observer = TestObserver::new();
        let mut unit = test_work_unit();
        unit.max_retries = 1; // two attempts: the first, then one corrective retry
        unit.produces = vec!["src/report.md".into()];

        let manifest = run_backend(
            &backend,
            &unit,
            write_gate,
            workspace,
            None,
            &["default".to_string()],
            &observer,
            None,
            None,
            None,
            None,
            None,
            &[],
            None,
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        assert!(matches!(manifest.status, AgentStatus::Failed(_)));
        assert!(
            (manifest.cost_usd - 1.0).abs() < 1e-9,
            "two attempts at $0.50 each, got {}",
            manifest.cost_usd
        );
    }

    #[tokio::test]
    async fn test_run_backend_salvages_in_band_file_block_for_declared_output() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path();

        let events = vec![
            UnifiedStreamEvent::TextDelta(
                "# Repository inventory\n\n\
                 <file path=\"src/report.md\">\n\
                 MODULE_COUNT: 1\n\
                 VERDICT: PROCEED\n\
                 </file>\n"
                    .into(),
            ),
            UnifiedStreamEvent::Done(StopReason::EndTurn),
        ];
        let backend = MockBackend::new("test", events);
        let write_gate = Arc::new(Mutex::new(WriteGatePipeline::new(
            WriteMode::AutoAccept,
            Box::new(NoopWriteGateObserver),
        )));
        let observer = TestObserver::new();
        let mut unit = test_work_unit();
        unit.max_retries = 0;
        unit.produces = vec!["src/report.md".into()];

        let manifest = run_backend(
            &backend,
            &unit,
            write_gate,
            workspace,
            None,
            &["default".to_string()],
            &observer,
            None,
            None,
            None,
            None,
            None,
            &[],
            None,
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        assert!(
            matches!(manifest.status, AgentStatus::Completed),
            "got {:?}",
            manifest.status
        );
        let written = std::fs::read_to_string(workspace.join("src/report.md")).unwrap();
        assert!(written.contains("MODULE_COUNT: 1"), "got: {written}");
    }

    #[tokio::test]
    async fn test_run_backend_completes_when_declared_output_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path();

        let events = vec![
            UnifiedStreamEvent::FileBlock {
                path: PathBuf::from("src/report.md"),
                content: "## Report\n".into(),
            },
            UnifiedStreamEvent::Done(StopReason::EndTurn),
        ];
        let backend = MockBackend::new("test", events);
        let write_gate = Arc::new(Mutex::new(WriteGatePipeline::new(
            WriteMode::AutoAccept,
            Box::new(NoopWriteGateObserver),
        )));
        let observer = TestObserver::new();
        let mut unit = test_work_unit();
        unit.max_retries = 0;
        unit.produces = vec!["src/report.md".into()];

        let manifest = run_backend(
            &backend,
            &unit,
            write_gate,
            workspace,
            None,
            &["default".to_string()],
            &observer,
            None,
            None,
            None,
            None,
            None,
            &[],
            None,
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        assert!(
            matches!(manifest.status, AgentStatus::Completed),
            "got {:?}",
            manifest.status
        );
    }

    // Test 21c: the dispatch budget is what makes a run finite.
    //
    // A backend that never yields Done models the observed freeze: the
    // provider subprocess stays alive but silent, so the session's idle loop
    // spins forever and the stream consumer waits on it. The budget turns
    // that into a Failed manifest the loop can act on.
    #[tokio::test]
    async fn test_run_backend_times_out_on_a_silent_backend() {
        let backend = MockBackend::new(
            "test",
            vec![UnifiedStreamEvent::TextDelta("thinking...".into())],
        )
        .with_delay(std::time::Duration::from_secs(3600));
        let write_gate = Arc::new(Mutex::new(WriteGatePipeline::new(
            WriteMode::AutoAccept,
            Box::new(NoopWriteGateObserver),
        )));
        let observer = TestObserver::new();
        let mut unit = test_work_unit();
        unit.timeout_secs = 1;

        let manifest = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            run_backend(
                &backend,
                &unit,
                write_gate,
                Path::new("/tmp/workspace"),
                None,
                &["default".to_string()],
                &observer,
                None,
                None,
                None,
                None,
                None,
                &[],
                None,
                None,
                false,
                None,
                None,
                None,
            ),
        )
        .await
        .expect("the budget must fire well inside the test's own guard")
        .unwrap();

        match &manifest.status {
            AgentStatus::Failed(msg) => {
                assert!(msg.contains("dispatch budget"), "got: {msg}");
                assert!(msg.contains("test-unit"), "got: {msg}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    /// `timeout 0` is the documented opt-out; it must not degenerate into an
    /// instant timeout.
    #[tokio::test]
    async fn test_run_backend_zero_timeout_disables_the_budget() {
        let events = vec![
            UnifiedStreamEvent::TextDelta("done".into()),
            UnifiedStreamEvent::Done(StopReason::EndTurn),
        ];
        let backend = MockBackend::new("test", events);
        let write_gate = Arc::new(Mutex::new(WriteGatePipeline::new(
            WriteMode::AutoAccept,
            Box::new(NoopWriteGateObserver),
        )));
        let observer = TestObserver::new();
        let mut unit = test_work_unit();
        unit.timeout_secs = 0;

        let manifest = run_backend(
            &backend,
            &unit,
            write_gate,
            Path::new("/tmp/workspace"),
            None,
            &["default".to_string()],
            &observer,
            None,
            None,
            None,
            None,
            None,
            &[],
            None,
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        assert!(matches!(manifest.status, AgentStatus::Completed));
    }

    // Test 22: Stream contract — runner always terminates even with just Done
    #[tokio::test]
    async fn test_run_backend_terminates_on_done() {
        let events = vec![UnifiedStreamEvent::Done(StopReason::EndTurn)];
        let backend = MockBackend::new("test", events);
        let write_gate = Arc::new(Mutex::new(WriteGatePipeline::new(
            WriteMode::AutoAccept,
            Box::new(NoopWriteGateObserver),
        )));
        let observer = TestObserver::new();
        let unit = test_work_unit();

        let manifest = run_backend(
            &backend,
            &unit,
            write_gate,
            Path::new("/tmp"),
            None,
            &["default".to_string()],
            &observer,
            None,
            None,
            None,
            None,
            None,
            &[],
            None,
            None,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        assert!(matches!(manifest.status, AgentStatus::Completed));
    }

    // ── resolve_swarm_tools precedence ──────────────────────────────

    #[test]
    fn resolve_swarm_tools_no_extras_returns_base_set() {
        let tools = resolve_swarm_tools(&[], &[]);
        assert_eq!(
            tools,
            vec!["Read", "Glob", "Grep", "Write", "Edit", "MultiEdit"]
        );
    }

    #[test]
    fn resolve_swarm_tools_dsl_extras_appended_and_deduped() {
        let dsl = vec!["Bash".into(), "WebFetch".into(), "Read".into()];
        let tools = resolve_swarm_tools(&dsl, &[]);
        assert_eq!(
            tools,
            vec![
                "Read",
                "Glob",
                "Grep",
                "Write",
                "Edit",
                "MultiEdit",
                "Bash",
                "WebFetch"
            ]
        );
    }

    #[test]
    fn resolve_swarm_tools_workspace_fills_when_dsl_empty() {
        let workspace = vec!["Bash".into()];
        let tools = resolve_swarm_tools(&[], &workspace);
        assert!(tools.contains(&"Bash".to_string()));
        assert!(tools.contains(&"Read".to_string()));
    }

    #[test]
    fn resolve_swarm_tools_dsl_overrides_workspace() {
        // Unit declares its own tools — workspace setting must NOT
        // sneak Bash in. Preserves the audit invariant: when DSL is
        // present, it is the sole source of truth for that unit.
        let dsl = vec!["WebFetch".into()];
        let workspace = vec!["Bash".into()];
        let tools = resolve_swarm_tools(&dsl, &workspace);
        assert!(tools.contains(&"WebFetch".to_string()));
        assert!(
            !tools.contains(&"Bash".to_string()),
            "workspace must not override an explicit DSL declaration"
        );
    }
}
