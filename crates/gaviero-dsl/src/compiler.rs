#![allow(deprecated)] // AgentBackend::ClaudeCode is deprecated but still needed for WorkUnit

use std::collections::{HashMap, HashSet};

use miette::NamedSource;

use gaviero_core::iteration::MAX_BEST_OF;
use gaviero_core::swarm::backend::effort::{is_known_effort, known_effort_names};
use gaviero_core::swarm::models::{AgentBackend, WorkUnit};
use gaviero_core::swarm::plan::{CompiledPlan, ConsensusMode, LoopConfig, LoopUntilCondition};
use gaviero_core::types::{FileScope, ModelTier, PrivacyLevel};

use crate::ast::*;
use crate::error::{DslError, DslErrors};
use crate::patterns;
use crate::workflow_params::expand_workflow_params_in_script;

// ── Public types ───────────────────────────────────────────────────────────

/// Backward-compatible alias. New code should use `CompiledPlan` directly.
#[deprecated(note = "Use `CompiledPlan` from `gaviero_core::swarm::plan` instead")]
pub type CompiledScript = CompiledPlan;

// ── AST → WorkUnit compilation ─────────────────────────────────────────────

/// Compile a parsed [`Script`] into a [`CompiledScript`] ready for
/// [`gaviero_core::swarm::pipeline::execute`].
///
/// `workflow` selects which `workflow { steps [...] }` declaration to use
/// for filtering and ordering. `None` means: run all agents in declared
/// order (dependency order check is still performed).
pub fn compile_ast(
    script: &Script,
    source: &str,
    filename: &str,
    workflow: Option<&str>,
    runtime_prompt: Option<&str>,
) -> Result<CompiledPlan, DslErrors> {
    compile_ast_with_vars(
        script,
        source,
        filename,
        workflow,
        runtime_prompt,
        &[],
        &[],
        &[],
    )
}

/// Like [`compile_ast`] but accepts additional variable overrides that take
/// precedence over script-level `vars {}` declarations (but not agent-level vars).
#[allow(clippy::too_many_arguments)]
pub fn compile_ast_with_vars(
    script: &Script,
    source: &str,
    filename: &str,
    workflow: Option<&str>,
    runtime_prompt: Option<&str>,
    override_vars: &[(String, String)],
    agent_tiers: &[(String, String)],
    override_params: &[(String, String)],
) -> Result<CompiledPlan, DslErrors> {
    let sources = vec![(filename.to_string(), source.to_string())];
    compile_ast_with_sources(
        script,
        &sources,
        workflow,
        runtime_prompt,
        override_vars,
        agent_tiers,
        override_params,
    )
}

/// Compile a script that may have been assembled from multiple files (one per
/// `include` directive). `sources[i]` corresponds to `file_id == i` on each
/// top-level declaration, so per-file diagnostics point at the original file
/// the user wrote.
///
/// `sources[0]` is the entry file. Callers that don't use includes can pass a
/// single-element slice; [`compile_ast_with_vars`] is the convenience wrapper.
pub fn compile_ast_with_sources(
    script: &Script,
    sources: &[(String, String)],
    workflow: Option<&str>,
    runtime_prompt: Option<&str>,
    override_vars: &[(String, String)],
    agent_tiers: &[(String, String)],
    override_params: &[(String, String)],
) -> Result<CompiledPlan, DslErrors> {
    let mut script = script.clone();
    crate::workflow_params::apply_agent_tiers(&mut script, workflow, agent_tiers)?;
    expand_workflow_params_in_script(&mut script, workflow, override_params)?;

    if sources.is_empty() {
        return Err(DslErrors::single(DslError::Compile {
            src: NamedSource::new("<input>", String::new()),
            span: (0, 0).into(),
            reason: "compile requires at least one source file".into(),
        }));
    }
    let src_for = |fid: u32| -> NamedSource<String> {
        let idx = fid as usize;
        let (filename, content) = &sources[idx];
        NamedSource::new(filename, content.clone())
    };
    // Entry-file convenience used for errors that aren't attributable to a
    // particular declaration (e.g. workflow-not-found, multiple-workflows).
    let src = || src_for(0);

    // ── Phase 1: index declarations ───────────────────────────────

    let mut client_map: HashMap<&str, &ClientDecl> = HashMap::new();
    let mut agent_map: HashMap<&str, &AgentDecl> = HashMap::new();
    let mut workflow_map: HashMap<&str, &WorkflowDecl> = HashMap::new();
    let mut prompt_map: HashMap<&str, &str> = HashMap::new();
    let mut tier_alias_map: HashMap<&str, &TierAlias> = HashMap::new();
    let mut script_vars: Vec<(String, String)> = Vec::new();
    let mut errors: Vec<DslError> = Vec::new();

    for item in &script.items {
        match item {
            Item::Agent(a) if a.template => continue,
            Item::Vars(decls) => {
                for decl in decls {
                    match &decl.default {
                        // Later declarations override earlier ones for the same key.
                        Some(value) => script_vars.push((decl.name.clone(), value.clone())),
                        None if !override_vars.iter().any(|(k, _)| *k == decl.name) => {
                            errors.push(DslError::Compile {
                                src: NamedSource::new("<cli>", String::new()),
                                span: (0, 1).into(),
                                reason: format!(
                                    "{1} var `{0}` has no default and was not supplied \
                                     — pass `--var {0}=<path>`",
                                    decl.name,
                                    decl.kind.keyword()
                                ),
                            });
                        }
                        None => {}
                    }
                }
            }
            Item::Client(c) => {
                if let Some((effort, span)) = &c.effort
                    && !is_known_effort(effort)
                {
                    errors.push(DslError::Compile {
                        src: src_for(c.file_id),
                        span: (span.start, span.end.saturating_sub(span.start).max(1)).into(),
                        reason: format!(
                            "unknown effort `{effort}`; use one of: {}",
                            known_effort_names()
                        ),
                    });
                }
                if client_map.insert(c.name.as_str(), c).is_some() {
                    errors.push(DslError::Compile {
                        src: src_for(c.file_id),
                        span: (
                            c.name_span.start,
                            c.name_span.end.saturating_sub(c.name_span.start),
                        )
                            .into(),
                        reason: format!("duplicate client name `{}`", c.name),
                    });
                }
            }
            Item::Agent(a) => {
                if agent_map.insert(a.name.as_str(), a).is_some() {
                    errors.push(DslError::Compile {
                        src: src_for(a.file_id),
                        span: (
                            a.name_span.start,
                            a.name_span.end.saturating_sub(a.name_span.start),
                        )
                            .into(),
                        reason: format!("duplicate agent name `{}`", a.name),
                    });
                }
            }
            Item::Workflow(w) => {
                if workflow_map.insert(w.name.as_str(), w).is_some() {
                    errors.push(DslError::Compile {
                        src: src_for(w.file_id),
                        span: (
                            w.name_span.start,
                            w.name_span.end.saturating_sub(w.name_span.start),
                        )
                            .into(),
                        reason: format!("duplicate workflow name `{}`", w.name),
                    });
                }
            }
            Item::Prompt(p) => {
                if prompt_map
                    .insert(p.name.as_str(), p.content.as_str())
                    .is_some()
                {
                    errors.push(DslError::Compile {
                        src: src_for(p.file_id),
                        span: (
                            p.name_span.start,
                            p.name_span.end.saturating_sub(p.name_span.start),
                        )
                            .into(),
                        reason: format!("duplicate prompt name `{}`", p.name),
                    });
                }
            }
            Item::TierAlias(ta) => {
                if tier_alias_map.insert(ta.name.as_str(), ta).is_some() {
                    errors.push(DslError::Compile {
                        src: src_for(ta.file_id),
                        span: (
                            ta.name_span.start,
                            ta.name_span.end.saturating_sub(ta.name_span.start).max(1),
                        )
                            .into(),
                        reason: format!("duplicate tier alias `{}`", ta.name),
                    });
                }
            }
            Item::Include(inc) => {
                // The include resolver should have replaced these with the
                // included file's items. Reaching here means a caller invoked
                // `compile`/`compile_with_vars` (which don't resolve includes)
                // on a script that uses them — direct them to `compile_file`.
                errors.push(DslError::Compile {
                    src: src(),
                    span: (
                        inc.span.start,
                        inc.span.end.saturating_sub(inc.span.start).max(1),
                    )
                        .into(),
                    reason: "`include` is only supported when compiling from a file path; \
                         use `gaviero_dsl::compile_file` (or `gaviero-cli --script`)"
                        .to_string(),
                });
            }
        }
    }

    // ── Tier bindings: the profile's `tier` lines ──
    let effective_tier_bindings: HashMap<String, String> = tier_alias_map
        .values()
        .map(|ta| (ta.name.clone(), ta.client_ref.clone()))
        .collect();

    // Validate every binding resolves to a declared client.
    for (alias, client_ref) in &effective_tier_bindings {
        if client_map.contains_key(client_ref.as_str()) {
            continue;
        }
        if let Some(ta) = tier_alias_map.get(alias.as_str()) {
            errors.push(DslError::Compile {
                src: src_for(ta.file_id),
                span: (
                    ta.client_ref_span.start,
                    ta.client_ref_span
                        .end
                        .saturating_sub(ta.client_ref_span.start)
                        .max(1),
                )
                    .into(),
                reason: format!(
                    "tier alias `{}` references undefined client `{}`",
                    alias, client_ref
                ),
            });
        } else {
            errors.push(DslError::Compile {
                src: src(),
                span: (0, 0).into(),
                reason: format!(
                    "tier override `{}` → `{}` references undefined client `{}` \
                     (declare the client in the main script, usually via `include`)",
                    alias, client_ref, client_ref
                ),
            });
        }
    }

    if !errors.is_empty() {
        return Err(DslErrors::new(errors));
    }

    // ── Phase 2: determine selected workflow and primary agent order ───────

    let selected_workflow: Option<&WorkflowDecl> = if let Some(wf_name) = workflow {
        Some(*workflow_map.get(wf_name).ok_or_else(|| {
            DslErrors::single(DslError::Compile {
                src: src(),
                span: (0, 1).into(),
                reason: format!("workflow `{}` is not defined", wf_name),
            })
        })?)
    } else if workflow_map.len() == 1 {
        workflow_map.values().next().copied()
    } else if workflow_map.is_empty() {
        None
    } else {
        return Err(DslErrors::single(DslError::Compile {
            src: src(),
            span: (0, 1).into(),
            reason: format!(
                "multiple workflows defined ({}); pass --workflow <name> to select one",
                workflow_map.keys().cloned().collect::<Vec<_>>().join(", ")
            ),
        }));
    };

    // Returns (agents, max_parallel, workflow_memory)
    let (agent_order, workflow_max_parallel, workflow_memory): (
        Vec<&AgentDecl>,
        Option<usize>,
        Option<&MemoryBlock>,
    ) = if let Some(wf) = selected_workflow {
        let agents = ordered_agents_from_workflow(wf, &agent_map, sources)?;
        let mp = wf.max_parallel.as_ref().map(|(n, _)| *n);
        (agents, mp, wf.memory.as_ref())
    } else {
        let agents = script
            .items
            .iter()
            .filter_map(|i| {
                if let Item::Agent(a) = i {
                    Some(a)
                } else {
                    None
                }
            })
            .collect();
        (agents, None, None)
    };

    let loop_judge_decls = match selected_workflow {
        Some(wf) => collect_loop_judge_agents(wf, &agent_map, &agent_order, sources)?,
        None => Vec::new(),
    };

    // ── Phase 3: compile each agent to WorkUnit ───────────────────

    let mut work_units = Vec::with_capacity(agent_order.len());
    let mut loop_judge_units = Vec::with_capacity(loop_judge_decls.len());
    let mut compile_errors: Vec<DslError> = Vec::new();

    for decl in agent_order {
        match compile_agent(
            decl,
            &client_map,
            &effective_tier_bindings,
            &prompt_map,
            &script_vars,
            override_vars,
            workflow_memory,
            sources,
            runtime_prompt,
        ) {
            Ok(wu) => work_units.push(wu),
            Err(e) => compile_errors.push(e),
        }
    }

    for decl in loop_judge_decls {
        match compile_agent(
            decl,
            &client_map,
            &effective_tier_bindings,
            &prompt_map,
            &script_vars,
            override_vars,
            workflow_memory,
            sources,
            runtime_prompt,
        ) {
            Ok(wu) => loop_judge_units.push(wu),
            Err(e) => compile_errors.push(e),
        }
    }

    // ── Phase 4: validate depends_on references ───────────────────

    for wu in work_units.iter().chain(loop_judge_units.iter()) {
        if let Some(decl) = agent_map.get(wu.id.as_str())
            && let Some((deps, _)) = &decl.depends_on
        {
            for (dep_name, dep_span) in deps {
                if !agent_map.contains_key(dep_name.as_str()) {
                    compile_errors.push(DslError::Compile {
                        src: src_for(decl.file_id),
                        span: (
                            dep_span.start,
                            dep_span.end.saturating_sub(dep_span.start).max(1),
                        )
                            .into(),
                        reason: format!(
                            "agent `{}` depends_on `{}` which is not defined",
                            wu.id, dep_name
                        ),
                    });
                }
            }
        }
    }

    if !compile_errors.is_empty() {
        return Err(DslErrors::new(compile_errors));
    }

    // ── Phase 5: detect dependency cycles ─────────────────────────

    if let Some(cycle) = detect_cycle(&work_units) {
        let cycle_agent = agent_map.get(cycle[0].as_str());
        let cycle_fid = cycle_agent.map(|a| a.file_id).unwrap_or(0);
        let span = cycle_agent
            .and_then(|a| a.depends_on.as_ref())
            .map(|(_, s)| (s.start, s.end.saturating_sub(s.start).max(1)))
            .unwrap_or((0, 1));
        return Err(DslErrors::single(DslError::Compile {
            src: src_for(cycle_fid),
            span: span.into(),
            reason: format!("dependency cycle detected: {}", cycle.join(" -> ")),
        }));
    }

    // ── Phase 5b: at most one loop per workflow ───────────────────
    //
    // The runtime defers every dependent of a loop body to after the loops
    // block, and Phase 6 makes a second loop depend on the first — so a
    // second loop would run its agents once and never iterate.
    if let Some(wf) = selected_workflow
        && let Some((steps, _)) = &wf.steps
        && let Some(second) = steps
            .iter()
            .filter_map(|s| match s {
                StepItem::Loop(lb) => Some(lb),
                _ => None,
            })
            .nth(1)
    {
        return Err(DslErrors::single(DslError::Compile {
            src: src_for(wf.file_id),
            span: (
                second.span.start,
                second.span.end.saturating_sub(second.span.start).max(1),
            )
                .into(),
            reason: "a workflow may contain at most one `loop` block".to_string(),
        }));
    }

    // ── Phase 6: inject step-ordering barriers for loop blocks ────
    //
    // Agents inside a `loop { }` block implicitly depend on all agents from
    // preceding steps in the workflow `steps [...]` list, so the loop never
    // starts before earlier phases complete. Agent-to-agent steps are left
    // independent (no implicit sequential ordering between bare agent refs).
    if let Some(wf) = selected_workflow
        && let Some((steps, _)) = &wf.steps
    {
        let mut preceding: Vec<String> = Vec::new();
        for step in steps {
            match step {
                StepItem::Agent(name, _) => preceding.push(name.clone()),
                StepItem::For(_) => unreachable!("for blocks are expanded before compilation"),
                StepItem::Loop(lb) => {
                    let loop_ids: Vec<String> = lb.agents.iter().map(|(n, _)| n.clone()).collect();
                    if !preceding.is_empty() {
                        for wu in work_units.iter_mut() {
                            if loop_ids.contains(&wu.id) {
                                for dep in &preceding {
                                    if !wu.depends_on.contains(dep) {
                                        wu.depends_on.push(dep.clone());
                                    }
                                }
                            }
                        }
                    }
                    preceding.extend(loop_ids);
                }
            }
        }
    }

    // ── Phase 7: build iteration / verification configs ───────────

    // Warn when all agents are independent (no depends_on); single-agent with
    // strategy refine may be a better choice.
    let independent_count = work_units
        .iter()
        .filter(|u| u.depends_on.is_empty())
        .count();
    if work_units.len() > 1 && independent_count == work_units.len() {
        eprintln!(
            "⚠ This workflow has {} independent agents. Consider using a single agent with `strategy refine`.",
            work_units.len()
        );
    }

    if let Some(wf) = selected_workflow
        && let Some((StrategyLit::BestOfN(n), span)) = &wf.strategy
        && !(1..=MAX_BEST_OF).contains(n)
    {
        errors.push(DslError::Compile {
            src: src_for(wf.file_id),
            span: (span.start, span.end.saturating_sub(span.start).max(1)).into(),
            reason: format!(
                "`best_of_{n}`: N must be 1 to {MAX_BEST_OF}, as every attempt is a full run of \
                 each agent"
            ),
        });
    }
    let iteration_config = selected_workflow
        .map(build_iteration_config)
        .unwrap_or_default();

    let verification_config = selected_workflow
        .map(build_verification_config)
        .unwrap_or_default();

    // ── Phase 8: extract LoopConfigs from workflow steps ────────

    let mut loop_configs = extract_loop_configs(selected_workflow, &script_vars, override_vars);
    for lc in &mut loop_configs {
        lc.agent_ids = order_loop_agents(&lc.agent_ids, &work_units);
    }

    let workflow_execution = if let Some(wf) = selected_workflow {
        if let Some((mode, _span)) = &wf.execution {
            *mode
        } else {
            gaviero_core::swarm::plan::ExecutionMode::Repo
        }
    } else {
        gaviero_core::swarm::plan::ExecutionMode::Repo
    };

    let mut plan = CompiledPlan::from_work_units(work_units, workflow_max_parallel);
    plan.iteration_config = iteration_config;
    plan.verification_config = verification_config;
    plan.loop_configs = loop_configs;
    plan.loop_judge_units = loop_judge_units;
    plan.execution_mode = workflow_execution;

    // `for … in json` steps. Compile-time vars resolve in the path now;
    // `{{ITER}}` / `{{PREV_ITER}}` are left for the runtime pass.
    if let Some(wf) = selected_workflow {
        plan.runtime_fors = wf
            .runtime_fors
            .iter()
            .map(|rf| gaviero_core::swarm::plan::RuntimeForOp {
                unit_id: rf.agent.clone(),
                var: rf.var.clone(),
                source: apply_vars(
                    &rf.source,
                    &script_vars,
                    override_vars,
                    &[],
                    &[],
                    &rf.agent,
                    runtime_prompt,
                ),
                max_items: rf
                    .max_items
                    .unwrap_or(gaviero_core::swarm::plan::DEFAULT_MAX_SPAWN),
            })
            .collect();
    }

    // `budget { wall "<dur>" usd <n> }`.
    if let Some(wf) = selected_workflow
        && let Some(bb) = &wf.budget
    {
        let at = |span: &Span| (span.start, span.end.saturating_sub(span.start).max(1));
        let mut budget = gaviero_core::swarm::plan::RunBudget::default();
        if bb.wall.is_none() && bb.usd.is_none() {
            errors.push(DslError::Compile {
                src: src_for(wf.file_id),
                span: at(&bb.span).into(),
                reason: "`budget` needs `wall` or `usd`".to_string(),
            });
        }
        if let Some((wall, span)) = &bb.wall {
            match parse_duration_secs(wall) {
                Some(secs) => budget.wall_secs = Some(secs),
                None => errors.push(DslError::Compile {
                    src: src_for(wf.file_id),
                    span: at(span).into(),
                    reason: "`wall` takes a duration like \"90s\", \"30m\" or \"8h\"".to_string(),
                }),
            }
        }
        if let Some((usd, span)) = &bb.usd {
            if *usd > 0.0 {
                budget.usd = Some(*usd);
            } else {
                errors.push(DslError::Compile {
                    src: src_for(wf.file_id),
                    span: at(span).into(),
                    reason: "`usd` must be positive".to_string(),
                });
            }
        }
        plan.budget = Some(budget);
    }

    // Tier bindings, resolved the way `compile_agent` resolves `tier <alias>`,
    // so runtime items can name a `tier`.
    for (alias, client_ref) in &effective_tier_bindings {
        let Some(cd) = client_map.get(client_ref.as_str()) else {
            continue;
        };
        let extra = compile_extra(&cd.extra, &cd.name, sources, cd.file_id)
            .map_err(DslErrors::single)?;
        plan.tier_bindings.insert(
            alias.clone(),
            gaviero_core::swarm::plan::TierBinding {
                model: cd.model.as_ref().map(|(m, _)| m.clone()),
                effort: cd.effort.as_ref().map(|(e, _)| e.clone()),
                extra,
                privacy: cd
                    .privacy
                    .as_ref()
                    .map(|(p, _)| map_privacy(*p))
                    .unwrap_or_default(),
                tier: cd
                    .tier
                    .as_ref()
                    .map(|(t, _)| map_tier(*t))
                    .unwrap_or_default(),
            },
        );
    }

    // Pattern sugar → fanout_ops (map_reduce only in v1).
    if let Some(wf) = selected_workflow
        && let Some(pattern) = &wf.pattern
    {
        match patterns::expand_fanout_ops(pattern) {
            Ok(ops) => {
                // Soft-check: discover / reduce agents should exist in the plan.
                for op in &ops {
                    if !agent_map.contains_key(op.after_unit.as_str()) {
                        let span = match pattern {
                            PatternDecl::MapReduce(mr) => mr.discover.1,
                        };
                        errors.push(DslError::Compile {
                            src: src_for(wf.file_id),
                            span: (span.start, span.end.saturating_sub(span.start).max(1)).into(),
                            reason: format!(
                                "`pattern map_reduce` discover agent `{}` is not defined",
                                op.after_unit
                            ),
                        });
                    }
                }
                match pattern {
                    PatternDecl::MapReduce(mr) => {
                        // Workers are materialised at run time and share the
                        // run root; repo-mode worktrees would need a per-worker
                        // provision + merge the runtime does not do.
                        if workflow_execution != gaviero_core::swarm::plan::ExecutionMode::Document
                        {
                            errors.push(DslError::Compile {
                                src: src_for(wf.file_id),
                                span: (
                                    mr.span.start,
                                    mr.span.end.saturating_sub(mr.span.start).max(1),
                                )
                                    .into(),
                                reason: "`pattern map_reduce` requires `execution_mode document`"
                                    .to_string(),
                            });
                        }
                        if !mr.reduce.0.is_empty() && !agent_map.contains_key(mr.reduce.0.as_str())
                        {
                            errors.push(DslError::Compile {
                                src: src_for(wf.file_id),
                                span: (
                                    mr.reduce.1.start,
                                    mr.reduce.1.end.saturating_sub(mr.reduce.1.start).max(1),
                                )
                                    .into(),
                                reason: format!(
                                    "`pattern map_reduce` reduce agent `{}` is not defined",
                                    mr.reduce.0
                                ),
                            });
                        }
                    }
                }
                plan.fanout_ops = ops;
            }
            Err(e) => {
                errors.push(DslError::Compile {
                    src: src_for(wf.file_id),
                    span: (e.span.start, e.span.end.saturating_sub(e.span.start).max(1)).into(),
                    reason: e.reason,
                });
            }
        }
    }

    if !errors.is_empty() {
        return Err(DslErrors::new(errors));
    }

    Ok(plan)
}

/// Read `execution repo|document` from a workflow without full compilation.
pub fn peek_workflow_execution_mode(
    script: &crate::ast::Script,
    workflow: Option<&str>,
) -> gaviero_core::swarm::plan::ExecutionMode {
    use crate::ast::Item;
    use gaviero_core::swarm::plan::ExecutionMode;

    let workflows: Vec<&crate::ast::WorkflowDecl> = script
        .items
        .iter()
        .filter_map(|i| match i {
            Item::Workflow(w) => Some(w),
            _ => None,
        })
        .collect();

    let selected = match workflow {
        Some(name) => workflows.iter().find(|w| w.name == name).copied(),
        None if workflows.len() == 1 => workflows.first().copied(),
        None => None,
    };

    selected
        .and_then(|wf| wf.execution.as_ref().map(|(m, _)| *m))
        .unwrap_or(ExecutionMode::Repo)
}

// ── Helpers ────────────────────────────────────────────────────────────────

/// DFS-based cycle detection. Returns the cycle path if found.
fn detect_cycle(work_units: &[WorkUnit]) -> Option<Vec<String>> {
    // Use String keys to avoid lifetime entanglement between deps map and state map.
    let deps: HashMap<String, Vec<String>> = work_units
        .iter()
        .map(|wu| (wu.id.clone(), wu.depends_on.clone()))
        .collect();

    #[derive(Clone, Copy, PartialEq)]
    enum Visit {
        Unvisited,
        InProgress,
        Done,
    }

    let mut state: HashMap<String, Visit> =
        deps.keys().map(|k| (k.clone(), Visit::Unvisited)).collect();
    let mut path: Vec<String> = Vec::new();

    let keys: Vec<String> = deps.keys().cloned().collect();
    for node in &keys {
        if state[node] == Visit::Unvisited && dfs_visit(node, &deps, &mut state, &mut path) {
            return Some(path);
        }
    }
    return None;

    fn dfs_visit(
        node: &str,
        deps: &HashMap<String, Vec<String>>,
        state: &mut HashMap<String, Visit>,
        path: &mut Vec<String>,
    ) -> bool {
        state.insert(node.to_string(), Visit::InProgress);
        path.push(node.to_string());

        if let Some(dep_list) = deps.get(node) {
            for dep in dep_list {
                match state.get(dep.as_str()).copied() {
                    Some(Visit::InProgress) => {
                        path.push(dep.clone());
                        return true;
                    }
                    Some(Visit::Unvisited) | None => {
                        if dfs_visit(dep, deps, state, path) {
                            return true;
                        }
                    }
                    Some(Visit::Done) => {}
                }
            }
        }

        path.pop();
        state.insert(node.to_string(), Visit::Done);
        false
    }
}

fn ordered_agents_from_workflow<'a>(
    wf: &WorkflowDecl,
    agent_map: &HashMap<&str, &'a AgentDecl>,
    sources: &[(String, String)],
) -> Result<Vec<&'a AgentDecl>, DslErrors> {
    let src = || {
        let (filename, content) = &sources[wf.file_id as usize];
        NamedSource::new(filename, content.clone())
    };

    let steps = match &wf.steps {
        Some((s, _)) => s,
        None => {
            return Err(DslErrors::single(DslError::Compile {
                src: src(),
                span: (wf.span.start, wf.span.end.saturating_sub(wf.span.start)).into(),
                reason: format!("workflow `{}` has no `steps` field", wf.name),
            }));
        }
    };

    let mut agents: Vec<&AgentDecl> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut errors = Vec::new();

    // Flatten StepItems: agent refs resolve directly, loop blocks contribute
    // their inner agent list. Agents are deduplicated by name so the same
    // agent can appear in both a linear step and a loop without being compiled
    // twice. Declaration order is preserved (first occurrence wins).
    for step in steps {
        let refs: Vec<(&str, &Span)> = match step {
            StepItem::Agent(name, span) => vec![(name.as_str(), span)],
            StepItem::Loop(lb) => lb.agents.iter().map(|(n, s)| (n.as_str(), s)).collect(),
            StepItem::For(_) => unreachable!("for blocks are expanded before compilation"),
        };
        for (name, name_span) in refs {
            if seen.contains(name) {
                continue;
            }
            match agent_map.get(name) {
                Some(a) if a.template => errors.push(DslError::Compile {
                    src: src(),
                    span: (
                        name_span.start,
                        name_span.end.saturating_sub(name_span.start),
                    )
                    .into(),
                    reason: format!(
                        "workflow step `{}` references a template agent — use `reviewers` expansion instead",
                        name
                    ),
                }),
                Some(a) => {
                    seen.insert(name);
                    agents.push(*a);
                }
                None => errors.push(DslError::Compile {
                    src: src(),
                    span: (
                        name_span.start,
                        name_span.end.saturating_sub(name_span.start),
                    )
                        .into(),
                    reason: format!("workflow step `{}` is not a defined agent", name),
                }),
            }
        }
    }

    if !errors.is_empty() {
        return Err(DslErrors::new(errors));
    }
    Ok(agents)
}

fn collect_loop_judge_agents<'a>(
    wf: &WorkflowDecl,
    agent_map: &HashMap<&str, &'a AgentDecl>,
    primary_agents: &[&'a AgentDecl],
    sources: &[(String, String)],
) -> Result<Vec<&'a AgentDecl>, DslErrors> {
    let src = || {
        let (filename, content) = &sources[wf.file_id as usize];
        NamedSource::new(filename, content.clone())
    };

    let Some((steps, _)) = &wf.steps else {
        return Ok(Vec::new());
    };

    let primary_ids: HashSet<&str> = primary_agents.iter().map(|a| a.name.as_str()).collect();
    let mut judges: Vec<&AgentDecl> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut errors = Vec::new();

    for step in steps {
        let StepItem::Loop(lb) = step else { continue };
        if lb.consensus_mode == ConsensusModeLit::Explore {
            continue;
        }
        // A judge can sit inside an `until … and …` composition, so ask
        // the condition rather than pattern-matching the outer shape.
        let named = lb.until.agents();
        if named.len() > 1 {
            let (_, span) = named[1];
            errors.push(DslError::Compile {
                src: src(),
                span: (span.start, span.end.saturating_sub(span.start).max(1)).into(),
                reason: format!(
                    "`until` names {} judge agents; at most one is allowed — a loop has a single \
                     verdict, so a second judge has no defined precedence",
                    named.len()
                ),
            });
            continue;
        }
        let Some((name, span)) = named.into_iter().next() else {
            continue;
        };

        if seen.contains(name.as_str()) {
            continue;
        }

        if primary_ids.contains(name.as_str()) {
            errors.push(DslError::Compile {
                src: src(),
                span: (span.start, span.end.saturating_sub(span.start).max(1)).into(),
                reason: format!(
                    "loop judge agent `{}` also appears as a workflow step — judges must use a distinct name to avoid id shadowing at runtime",
                    name
                ),
            });
            continue;
        }

        match agent_map.get(name.as_str()) {
            Some(agent) => {
                seen.insert(name.as_str());
                judges.push(*agent);
            }
            None => errors.push(DslError::Compile {
                src: src(),
                span: (span.start, span.end.saturating_sub(span.start).max(1)).into(),
                reason: format!("loop condition references undefined judge agent `{}`", name),
            }),
        }
    }

    if errors.is_empty() {
        Ok(judges)
    } else {
        Err(DslErrors::new(errors))
    }
}

/// Apply compile-time variable substitution to a template string.
///
/// Substitution order (agent vars override script vars; built-ins override all):
/// 1. Merge script vars + agent vars (agent wins on collision)
/// 2. Apply merged vars in a single pass
/// 3. Apply built-ins: `{{PROMPT}}` and `{{AGENT}}` (cannot be shadowed)
///
/// `{{ITER}}` and `{{PREV_ITER}}` are intentionally left untouched —
/// they are injected at runtime by the loop executor.
fn apply_vars(
    text: &str,
    script_vars: &[(String, String)],
    override_vars: &[(String, String)],
    agent_vars: &[(String, String)],
    item_vars: &[(String, String)],
    agent_name: &str,
    runtime_prompt: Option<&str>,
) -> String {
    const RESERVED: &[&str] = &["PROMPT", "AGENT", "ITER", "PREV_ITER"];

    // Priority (highest to lowest, after built-ins):
    //   agent vars > CLI override vars > script vars
    let mut merged: Vec<(&str, &str)> = Vec::new();

    for (k, v) in script_vars {
        if RESERVED.contains(&k.as_str()) {
            continue;
        }
        if !agent_vars.iter().any(|(ak, _)| ak == k) && !override_vars.iter().any(|(ok, _)| ok == k)
        {
            merged.push((k.as_str(), v.as_str()));
        }
    }
    for (k, v) in override_vars {
        if RESERVED.contains(&k.as_str()) {
            continue;
        }
        if !agent_vars.iter().any(|(ak, _)| ak == k) {
            merged.push((k.as_str(), v.as_str()));
        }
    }
    for (k, v) in agent_vars {
        if RESERVED.contains(&k.as_str()) {
            tracing::warn!(
                agent = agent_name,
                key = %k,
                "agent vars key shadows a reserved variable and will be ignored"
            );
            continue;
        }
        merged.push((k.as_str(), v.as_str()));
    }

    // Item vars (`for` / roster expansion) go first, so placeholders inside
    // their values — `{{OUT_DIR}}` in a peer block, say — are still
    // substituted by the layers below. One pass per layer; no fixpoint.
    let mut result = text.to_string();
    for (k, v) in item_vars {
        result = result.replace(&format!("{{{{{k}}}}}"), v);
    }
    for (k, v) in merged {
        result = result.replace(&format!("{{{{{k}}}}}"), v);
    }

    // Built-ins (applied last, cannot be overridden by user vars)
    if let Some(rp) = runtime_prompt {
        result = result.replace("{{PROMPT}}", rp);
    }
    result = result.replace("{{AGENT}}", agent_name);
    result
}

#[allow(clippy::too_many_arguments)]
fn compile_agent(
    decl: &AgentDecl,
    client_map: &HashMap<&str, &ClientDecl>,
    effective_tier_bindings: &HashMap<String, String>,
    prompt_map: &HashMap<&str, &str>,
    script_vars: &[(String, String)],
    override_vars: &[(String, String)],
    workflow_memory: Option<&MemoryBlock>,
    sources: &[(String, String)],
    runtime_prompt: Option<&str>,
) -> Result<WorkUnit, DslError> {
    let src = || {
        let (filename, content) = &sources[decl.file_id as usize];
        NamedSource::new(filename, content.clone())
    };

    // ── The agent's tier → the profile's client ──────────────────
    //
    // `tier_ref` already carries the workflow's `tiers { }` block, `--tier`
    // and a list item's `tier` (applied before cloning). It is the only way
    // an agent gets a model.
    let Some((tier_name, tier_span)) = &decl.tier_ref else {
        let span = decl.name_span;
        return Err(DslError::Compile {
            src: src(),
            span: (span.start, span.end.saturating_sub(span.start).max(1)).into(),
            reason: format!(
                "agent `{}` declares no tier — add `tier <name>` (e.g. `tier high`); \
                 the run's model profile says which model each tier uses",
                decl.name
            ),
        });
    };
    let at_tier = (
        tier_span.start,
        tier_span.end.saturating_sub(tier_span.start).max(1),
    );
    let client_ref = effective_tier_bindings
        .get(tier_name.as_str())
        .ok_or_else(|| {
            let mut known: Vec<&str> = effective_tier_bindings.keys().map(String::as_str).collect();
            known.sort_unstable();
            DslError::Compile {
                src: src(),
                span: at_tier.into(),
                reason: if known.is_empty() {
                    format!(
                        "agent `{}` uses tier `{}`, but no model profile is bound — choose \
                         one with `--profile`, or add a `default` profile under \
                         .gaviero/dsl/profiles/",
                        decl.name, tier_name
                    )
                } else {
                    format!(
                        "agent `{}` uses tier `{}`, which the run's model profile does not \
                         define (it defines: {})",
                        decl.name,
                        tier_name,
                        known.join(", ")
                    )
                },
            }
        })?;
    let cd = client_map
        .get(client_ref.as_str())
        .ok_or_else(|| DslError::Compile {
            src: src(),
            span: at_tier.into(),
            reason: format!(
                "tier alias `{}` references undefined client `{}`",
                tier_name, client_ref
            ),
        })?;

    let tier = cd
        .tier
        .as_ref()
        .map(|(t, _)| map_tier(*t))
        .unwrap_or_default();
    let model = cd.model.as_ref().map(|(m, _)| m.clone());
    let effort = cd.effort.as_ref().map(|(e, _)| e.clone());
    let extra = compile_extra(&cd.extra, &cd.name, sources, cd.file_id)?;
    let privacy = cd
        .privacy
        .as_ref()
        .map(|(p, _)| map_privacy(*p))
        .unwrap_or_default();

    // Build scope. Paths get the same compile-time var substitution as
    // prompts/descriptions so scripts can drive output roots via --var
    // (e.g. owned ["{{OUT_DIR}}/briefing.md"] → owned ["plans/log/briefing.md"]).
    let sub = |s: &str| {
        apply_vars(
            s,
            script_vars,
            override_vars,
            &decl.vars,
            &decl.item_vars,
            &decl.name,
            runtime_prompt,
        )
    };
    let scope = if let Some(sb) = &decl.scope {
        FileScope {
            owned_paths: sb.owned.iter().map(|p| sub(p)).collect(),
            read_only_paths: sb.read_only.iter().map(|p| sub(p)).collect(),
            interface_contracts: HashMap::new(),
        }
    } else {
        FileScope {
            owned_paths: vec![".".to_string()],
            read_only_paths: Vec::new(),
            interface_contracts: HashMap::new(),
        }
    };

    // `produces` gets the same compile-time substitution as scope paths, so a
    // declaration can be written against {{OUT_DIR}} / {{REVIEWER_ID}}.
    // {{ITER}} / {{PREV_ITER}} deliberately survive — the loop substitutes
    // them per pass so one declaration covers every iteration.
    let produces: Vec<String> = decl.produces.iter().map(|p| sub(p)).collect();
    let produces_json: Vec<String> = decl.produces_json.iter().map(|p| sub(p)).collect();

    let depends_on = decl
        .depends_on
        .as_ref()
        .map(|(deps, _)| deps.iter().map(|(s, _)| s.clone()).collect())
        .unwrap_or_default();

    let description = {
        let raw = match &decl.description {
            Some((s, _)) => s.as_str(),
            None => &decl.name,
        };
        apply_vars(
            raw,
            script_vars,
            override_vars,
            &decl.vars,
            &decl.item_vars,
            &decl.name,
            runtime_prompt,
        )
    };

    // Resolve prompt: inline string or reference to a named prompt declaration.
    let prompt_text: Option<&str> = match &decl.prompt {
        Some((PromptSource::Inline(s), _)) => Some(s.as_str()),
        Some((PromptSource::Ref(name, ref_span), _)) => match prompt_map.get(name.as_str()) {
            Some(content) => Some(content),
            None => {
                return Err(DslError::Compile {
                    src: src(),
                    span: (
                        ref_span.start,
                        ref_span.end.saturating_sub(ref_span.start).max(1),
                    )
                        .into(),
                    reason: format!("undefined prompt `{}`", name),
                });
            }
        },
        None => None,
    };

    // Apply all compile-time substitutions.
    // {{ITER}} and {{PREV_ITER}} are intentionally left for runtime.
    let coordinator_instructions = match prompt_text {
        Some(s) => apply_vars(
            s,
            script_vars,
            override_vars,
            &decl.vars,
            &decl.item_vars,
            &decl.name,
            runtime_prompt,
        ),
        None => runtime_prompt.unwrap_or("").to_string(),
    };

    let max_retries = decl.max_retries.as_ref().map(|(n, _)| *n).unwrap_or(1);
    // `None` = runtime default; `Some(0)` = explicitly unbounded.
    let timeout_secs = decl
        .timeout_secs
        .as_ref()
        .map(|(n, _)| *n)
        .unwrap_or(gaviero_core::swarm::models::DEFAULT_AGENT_TIMEOUT_SECS);

    // ── Memory merge logic ────────────────────────────────────────
    //
    // read_ns: additive — workflow namespaces prepended, agent namespaces
    //          appended, duplicates removed (order preserved).
    // write_ns: agent overrides workflow; None if neither declares one.
    // importance: agent-only; None → store uses default (0.5).
    // staleness_sources: agent-only.
    let read_namespaces: Option<Vec<String>> = {
        let mut merged: Vec<String> = workflow_memory
            .map(|m| m.read_ns.clone())
            .unwrap_or_default();
        for ns in decl
            .memory
            .as_ref()
            .map(|m| m.read_ns.clone())
            .unwrap_or_default()
        {
            if !merged.contains(&ns) {
                merged.push(ns);
            }
        }
        if merged.is_empty() {
            None
        } else {
            Some(merged)
        }
    };

    let write_namespace: Option<String> = decl
        .memory
        .as_ref()
        .and_then(|m| m.write_ns.clone())
        .or_else(|| workflow_memory.and_then(|m| m.write_ns.clone()));

    let memory_importance: Option<f32> = decl.memory.as_ref().and_then(|m| m.importance);

    let staleness_sources: Vec<String> = decl
        .memory
        .as_ref()
        .map(|m| m.staleness_sources.iter().map(|p| sub(p)).collect())
        .unwrap_or_default();

    // ── Explicit memory control fields ───────────────────────────
    let memory_read_query: Option<String> = decl
        .memory
        .as_ref()
        .and_then(|m| m.read_query.as_ref())
        .map(|(s, _)| {
            apply_vars(
                s,
                script_vars,
                override_vars,
                &decl.vars,
                &decl.item_vars,
                &decl.name,
                runtime_prompt,
            )
        });

    let memory_read_limit: Option<usize> = decl
        .memory
        .as_ref()
        .and_then(|m| m.read_limit.as_ref())
        .map(|(n, _)| *n);

    let memory_write_content: Option<String> = decl
        .memory
        .as_ref()
        .and_then(|m| m.write_content.as_ref())
        .map(|(s, _)| {
            apply_vars(
                s,
                script_vars,
                override_vars,
                &decl.vars,
                &decl.item_vars,
                &decl.name,
                runtime_prompt,
            )
        });

    // ── Graph / impact fields ─────────────────────────────────────
    let impact_scope = decl
        .scope
        .as_ref()
        .and_then(|s| s.impact_scope.as_ref())
        .map(|(v, _)| *v)
        .unwrap_or(false);

    let context_callers_of: Vec<String> = decl
        .context
        .as_ref()
        .map(|c| c.callers_of.clone())
        .unwrap_or_default();

    let context_tests_for: Vec<String> = decl
        .context
        .as_ref()
        .map(|c| c.tests_for.clone())
        .unwrap_or_default();

    let context_depth: u32 = decl
        .context
        .as_ref()
        .and_then(|c| c.depth.as_ref())
        .map(|(n, _)| *n)
        .unwrap_or(2);

    Ok(WorkUnit {
        id: decl.name.clone(),
        description,
        scope,
        produces,
        produces_json,
        depends_on,
        backend: AgentBackend::default(),
        model,
        effort,
        extra,
        tier,
        privacy,
        coordinator_instructions,
        estimated_tokens: 0,
        max_retries,
        timeout_secs,
        escalation_tier: None,
        read_namespaces,
        write_namespace,
        memory_importance,
        staleness_sources,
        memory_read_query,
        memory_read_limit,
        memory_write_content,
        impact_scope,
        context_callers_of,
        context_tests_for,
        context_depth,
        extra_allowed_tools: decl.tools.clone(),
    })
}

/// Validate a client's `extra { ... }` pairs and flatten them into
/// `Vec<(key, value)>` for the compiled `WorkUnit`.
///
/// Fails if the same key appears more than once — surfacing the span of the
/// second occurrence so the diagnostic points at the redeclaration.
fn compile_extra(
    pairs: &[ExtraPair],
    client_name: &str,
    sources: &[(String, String)],
    client_file_id: u32,
) -> Result<Vec<(String, String)>, DslError> {
    let mut seen: HashMap<&str, &Span> = HashMap::new();
    let mut out: Vec<(String, String)> = Vec::with_capacity(pairs.len());

    for pair in pairs {
        if let Some(_first) = seen.insert(pair.key.as_str(), &pair.key_span) {
            // HashMap::insert returns the *previous* span; `pair.key_span` is
            // the second occurrence, which is what we want to point at.
            let (filename, content) = &sources[client_file_id as usize];
            return Err(DslError::Compile {
                src: NamedSource::new(filename, content.clone()),
                span: (
                    pair.key_span.start,
                    pair.key_span.end.saturating_sub(pair.key_span.start).max(1),
                )
                    .into(),
                reason: format!(
                    "duplicate extra key `{}` in client `{}`",
                    pair.key, client_name
                ),
            });
        }
        out.push((pair.key.clone(), pair.value.clone()));
    }

    Ok(out)
}

fn map_tier(t: TierLit) -> ModelTier {
    match t {
        TierLit::Cheap => ModelTier::Cheap,
        TierLit::Expensive => ModelTier::Expensive,
        // Deprecated aliases
        TierLit::Coordinator | TierLit::Reasoning => ModelTier::Expensive,
        TierLit::Execution | TierLit::Mechanical => ModelTier::Cheap,
    }
}

fn map_privacy(p: PrivacyLit) -> PrivacyLevel {
    match p {
        PrivacyLit::Public => PrivacyLevel::Public,
        PrivacyLit::LocalOnly => PrivacyLevel::LocalOnly,
    }
}

fn build_iteration_config(wf: &WorkflowDecl) -> gaviero_core::iteration::IterationConfig {
    use gaviero_core::iteration::{IterationConfig, Strategy};
    let strategy = wf
        .strategy
        .as_ref()
        .map(|(s, _)| match s {
            StrategyLit::SinglePass => Strategy::SinglePass,
            StrategyLit::Refine => Strategy::Refine,
            StrategyLit::BestOfN(n) => Strategy::BestOfN { n: *n },
        })
        .unwrap_or_default();
    let max_retries = wf.max_retries.as_ref().map(|(n, _)| *n).unwrap_or(5);
    let max_attempts = wf.attempts.as_ref().map(|(n, _)| *n).unwrap_or(1);
    let test_first = wf.test_first.as_ref().map(|(b, _)| *b).unwrap_or(false);
    let escalate_after = wf.escalate_after.as_ref().map(|(n, _)| *n).unwrap_or(3);
    IterationConfig {
        strategy,
        max_retries,
        max_attempts,
        test_first,
        escalate_after,
        ..IterationConfig::default()
    }
}

fn build_verification_config(wf: &WorkflowDecl) -> gaviero_core::swarm::plan::VerificationConfig {
    wf.verify
        .as_ref()
        .map(|v| gaviero_core::swarm::plan::VerificationConfig {
            compile: v.compile,
            clippy: v.clippy,
            test: v.test,
            impact_tests: v.impact_tests,
        })
        .unwrap_or_default()
}

fn extract_loop_configs(
    wf: Option<&WorkflowDecl>,
    script_vars: &[(String, String)],
    override_vars: &[(String, String)],
) -> Vec<LoopConfig> {
    let wf = match wf {
        Some(w) => w,
        None => return Vec::new(),
    };
    let steps = match &wf.steps {
        Some((s, _)) => s,
        None => return Vec::new(),
    };

    let out_dir = resolve_var("OUT_DIR", script_vars, override_vars)
        .unwrap_or_else(|| "consensus_runs/latest".to_string());

    steps
        .iter()
        .filter_map(|step| {
            if let StepItem::Loop(lb) = step {
                let until = map_until_condition(&lb.until, script_vars, override_vars);
                Some(LoopConfig {
                    agent_ids: lb.agents.iter().map(|(n, _)| n.clone()).collect(),
                    until,
                    max_iterations: lb.max_iterations,
                    iter_start: lb.iter_start,
                    strict_judge: lb.strict_judge,
                    stability: lb.stability.max(1),
                    judge_timeout_secs: lb.judge_timeout_secs,
                    irreconcilable_after: lb.irreconcilable_after,
                    branch_chain: match lb.branch_chain {
                        BranchChainLit::None => gaviero_core::swarm::plan::BranchChainMode::None,
                        BranchChainLit::Stacked => {
                            gaviero_core::swarm::plan::BranchChainMode::Stacked
                        }
                    },
                    consensus_mode: match lb.consensus_mode {
                        ConsensusModeLit::Strict => ConsensusMode::Strict,
                        ConsensusModeLit::PartialOk => ConsensusMode::PartialOk,
                        ConsensusModeLit::Explore => ConsensusMode::Explore,
                    },
                    verdict_output_dir: Some(out_dir.clone()),
                    baseline_units: lb.baseline_units.clone(),
                    on_exhausted: match lb.on_exhausted {
                        OnExhaustedLit::Fail => gaviero_core::swarm::plan::LoopExhaustion::Fail,
                        OnExhaustedLit::Accept => {
                            gaviero_core::swarm::plan::LoopExhaustion::Accept
                        }
                    },
                })
            } else {
                None
            }
        })
        .collect()
}

/// `<digits>[s|m|h]` → seconds (no suffix means seconds). `None` for any
/// other shape, for zero, and on overflow.
fn parse_duration_secs(text: &str) -> Option<u64> {
    let text = text.trim();
    let (digits, unit) = match text.char_indices().last()? {
        (i, 's') => (&text[..i], 1),
        (i, 'm') => (&text[..i], 60),
        (i, 'h') => (&text[..i], 3600),
        _ => (text, 1),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let secs = digits.parse::<u64>().ok()?.checked_mul(unit)?;
    (secs > 0).then_some(secs)
}

/// Order a loop's agents so each comes after the loop agents it
/// `depends_on`. Stable: agents with no ordering constraint between them
/// keep their written order (`agents [...]` first, then `for` clones).
/// Dependencies on agents outside the loop play no part here — the loop as
/// a whole already runs after them.
///
/// The sequential and stacked loop passes walk `agent_ids` in order, so this
/// is what makes `curator { depends_on [investigator] }` run after the
/// investigators in every pass.
fn order_loop_agents(agent_ids: &[String], work_units: &[WorkUnit]) -> Vec<String> {
    let members: HashSet<&str> = agent_ids.iter().map(String::as_str).collect();
    let deps_of = |id: &str| -> Vec<&str> {
        work_units
            .iter()
            .find(|u| u.id == id)
            .map(|u| {
                u.depends_on
                    .iter()
                    .map(String::as_str)
                    .filter(|d| members.contains(d) && *d != id)
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut placed: Vec<String> = Vec::with_capacity(agent_ids.len());
    let mut remaining: Vec<&String> = agent_ids.iter().collect();
    while !remaining.is_empty() {
        let next = remaining.iter().position(|id| {
            deps_of(id)
                .iter()
                .all(|d| placed.iter().any(|p| p.as_str() == *d))
        });
        // Cycles are rejected before this runs; keep the rest as written
        // rather than loop forever if one ever slips through.
        let Some(idx) = next else {
            placed.extend(remaining.into_iter().cloned());
            break;
        };
        placed.push(remaining.remove(idx).clone());
    }
    placed
}

fn resolve_var(
    key: &str,
    script_vars: &[(String, String)],
    override_vars: &[(String, String)],
) -> Option<String> {
    override_vars
        .iter()
        .rev()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.clone())
        .or_else(|| {
            script_vars
                .iter()
                .rev()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
        })
}

fn map_until_condition(
    cond: &UntilCondition,
    script_vars: &[(String, String)],
    override_vars: &[(String, String)],
) -> LoopUntilCondition {
    match cond {
        UntilCondition::Verify(vb) => {
            LoopUntilCondition::Verify(gaviero_core::swarm::plan::VerificationConfig {
                compile: vb.compile,
                clippy: vb.clippy,
                test: vb.test,
                impact_tests: vb.impact_tests,
            })
        }
        UntilCondition::Agent(name, _) => LoopUntilCondition::Agent(name.clone()),
        UntilCondition::Command(cmd, _) => {
            // Substitute script-level + CLI override vars so probes can
            // refer to {{OUT_DIR}} etc. {{ITER}} / {{PREV_ITER}} are
            // reserved and substituted later by the runtime per iteration.
            let expanded = apply_vars(cmd, script_vars, override_vars, &[], &[], "", None);
            LoopUntilCondition::Command(expanded)
        }
        UntilCondition::All(conditions, _) => LoopUntilCondition::All(
            conditions
                .iter()
                .map(|c| map_until_condition(c, script_vars, override_vars))
                .collect(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{lexer, parser};
    use gaviero_core::types::ModelTier;

    /// Bind tier `t` (most fixtures' agents use it) to a tier with no
    /// model, the way a profile would. Fixtures that declare their own
    /// clients and tier lines stand for an already-merged profile.
    fn with_test_tier(mut script: Script) -> Script {
        let bound = script
            .items
            .iter()
            .any(|i| matches!(i, Item::TierAlias(t) if t.name == "t"));
        if !bound {
            let span: Span = (0..0).into();
            script.items.push(Item::Client(ClientDecl {
                name: "__test_t".into(),
                name_span: span,
                tier: None,
                model: None,
                effort: None,
                extra: Vec::new(),
                privacy: None,
                is_default: false,
                span,
                file_id: 0,
            }));
            script.items.push(Item::TierAlias(TierAlias {
                name: "t".into(),
                name_span: span,
                client_ref: "__test_t".into(),
                client_ref_span: span,
                span,
                file_id: 0,
            }));
        }
        script
    }

    fn compile_str(src: &str) -> Result<Vec<WorkUnit>, DslErrors> {
        let (tokens, _) = lexer::lex(src);
        let (ast, errs) = parser::parse(&tokens, src, "test.gaviero");
        assert!(errs.is_empty(), "parse errors: {:?}", errs);
        compile_ast(&with_test_tier(ast.unwrap()), src, "test.gaviero", None, None)
            .map(|c| c.work_units_ordered().expect("toposort in tests"))
    }

    const FULL_EXAMPLE: &str = r##"
        client opus   { tier coordinator model "claude-opus-4-7" } tier opus opus
        client sonnet { tier execution   model "claude-sonnet-4-6" } tier sonnet sonnet

        agent researcher {
            description "Research the codebase"
            tier opus
            scope { owned ["docs/architecture.md"] read_only ["src/**"] }
            prompt #"Analyze the codebase and write a comprehensive architecture document."#
            max_retries 2
        }

        agent implementer {
            description "Implement the feature"
            tier sonnet
            depends_on [researcher]
            scope { owned ["src/feature/"] read_only ["docs/architecture.md"] }
            prompt #"Based on the architecture document, implement the feature."#
        }

        workflow feature_dev { steps [researcher implementer] }
    "##;

    /// `produces` gets the same compile-time var substitution as scope paths,
    /// but `{{ITER}}` must survive — the loop substitutes it per pass so one
    /// declaration covers every iteration.
    #[test]
    fn produces_substitutes_vars_but_defers_iter() {
        let src = r##"
            vars { OUT_DIR "plans/out" }
            client sonnet { tier execution model "claude:sonnet" } tier sonnet sonnet
            agent writer {
                tier sonnet
                scope { owned ["{{OUT_DIR}}/report-v*.md"] }
                produces [
                    "{{OUT_DIR}}/report-v{{ITER}}.md"
                    "{{OUT_DIR}}/log-v{{ITER}}.md"
                ]
                prompt #"Write the report."#
            }
            workflow w { steps [writer] }
        "##;
        let units = compile_str(src).expect("should compile");
        assert_eq!(
            units[0].produces,
            vec![
                "plans/out/report-v{{ITER}}.md",
                "plans/out/log-v{{ITER}}.md"
            ]
        );
    }

    #[test]
    fn produces_defaults_to_empty_when_absent() {
        let units = compile_str(FULL_EXAMPLE).expect("should compile");
        assert!(units[0].produces.is_empty());
    }

    /// The dispatch budget is what bounds a run, so an agent that declares
    /// nothing must still get one — the default cannot be "unbounded".
    #[test]
    fn agent_timeout_defaults_to_a_finite_budget() {
        let units = compile_str(FULL_EXAMPLE).expect("should compile");
        assert_eq!(
            units[0].timeout_secs,
            gaviero_core::swarm::models::DEFAULT_AGENT_TIMEOUT_SECS
        );
        assert!(units[0].timeout_secs > 0);
    }

    #[test]
    fn agent_timeout_is_declarable_and_zero_means_unbounded() {
        let src = r##"
            client sonnet { tier execution model "claude:sonnet" } tier sonnet sonnet
            agent quick  { tier sonnet timeout 90 prompt #"go"# }
            agent unbounded { tier sonnet timeout 0 prompt #"go"# }
            workflow w { steps [quick unbounded] }
        "##;
        let units = compile_str(src).expect("should compile");
        let by = |id: &str| units.iter().find(|u| u.id == id).unwrap();
        assert_eq!(by("quick").timeout_secs, 90);
        assert_eq!(by("unbounded").timeout_secs, 0);
    }

    fn judged_loop_script(extra: &str) -> String {
        format!(
            r##"
            client sonnet {{ tier execution model "claude:sonnet" }} tier sonnet sonnet
            agent worker {{ tier sonnet scope {{ owned ["a/"] }} prompt #"go"# }}
            agent judge  {{ tier sonnet prompt #"judge"# }}
            workflow w {{ steps [ loop {{ agents [worker] until agent judge {extra} }} ] }}
            "##
        )
    }

    fn loop_on_exhausted(extra: &str) -> gaviero_core::swarm::plan::LoopExhaustion {
        let src = judged_loop_script(extra);
        let (tokens, _) = lexer::lex(&src);
        let (ast, errs) = parser::parse(&tokens, &src, "test.gaviero");
        assert!(errs.is_empty(), "parse errors: {errs:?}");
        compile_ast(&with_test_tier(ast.unwrap()), &src, "test.gaviero", None, None)
            .expect("compiles")
            .loop_configs[0]
            .on_exhausted
    }

    #[test]
    fn on_exhausted_defaults_to_fail() {
        use gaviero_core::swarm::plan::LoopExhaustion;
        assert_eq!(loop_on_exhausted(""), LoopExhaustion::Fail);
        assert_eq!(loop_on_exhausted("on_exhausted fail"), LoopExhaustion::Fail);
    }

    #[test]
    fn on_exhausted_accept_is_compiled_into_the_loop() {
        use gaviero_core::swarm::plan::LoopExhaustion;
        assert_eq!(
            loop_on_exhausted("on_exhausted accept max_iterations 3"),
            LoopExhaustion::Accept
        );
    }

    #[test]
    fn on_exhausted_rejects_other_values() {
        let src = judged_loop_script("on_exhausted ignore");
        let (tokens, _) = lexer::lex(&src);
        let (_, errs) = parser::parse(&tokens, &src, "test.gaviero");
        let text = format!("{errs:?}");
        assert!(
            text.contains("takes `fail` or `accept`, not `ignore`"),
            "{text}"
        );
    }

    #[test]
    fn best_of_takes_one_to_five_attempts() {
        use gaviero_core::iteration::Strategy;
        let compiled = |n: u32| {
            let src = format!(
                "agent a {{ tier t description \"task\" }}\n\
                 workflow w {{ steps [a] strategy best_of_{n} }}\n"
            );
            let (tokens, _) = lexer::lex(&src);
            let (ast, errs) = parser::parse(&tokens, &src, "test.gaviero");
            assert!(errs.is_empty(), "{errs:?}");
            let script = with_test_tier(ast.unwrap());
            let at = src.find("best_of_").unwrap();
            (compile_ast(&script, &src, "test.gaviero", None, None), at)
        };
        for n in [1, 5] {
            let plan = compiled(n).0.unwrap();
            assert_eq!(plan.iteration_config.strategy, Strategy::BestOfN { n });
        }
        for n in [0, 6] {
            let (result, at) = compiled(n);
            let errors = result.unwrap_err();
            let DslError::Compile { span, reason, .. } = &errors.errors[0] else {
                panic!("{errors:?}");
            };
            assert!(reason.contains(&format!("`best_of_{n}`: N must be 1 to 5")), "{reason}");
            assert_eq!(span.offset(), at, "the error is at the strategy");
        }
    }

    #[test]
    fn on_exhausted_words_stay_usable_as_names() {
        let src = r##"
            client sonnet { tier execution model "claude:sonnet" } tier sonnet sonnet
            agent accept { tier sonnet prompt #"go"# }
            agent fail { tier sonnet depends_on [accept] prompt #"go"# }
            agent on_exhausted { tier sonnet depends_on [fail] prompt #"go"# }
            workflow w { steps [accept fail on_exhausted] }
        "##;
        let units = compile_str(src).expect("the words are not reserved");
        assert_eq!(units.len(), 3);
    }

    #[test]
    fn loop_irreconcilable_after_is_declarable_and_defaults_to_two() {
        let base = r##"
            client sonnet { tier execution model "claude:sonnet" } tier sonnet sonnet
            agent worker { tier sonnet scope { owned ["a/"] } prompt #"go"# }
            agent judge  { tier sonnet prompt #"judge"# }
        "##;
        let plan = |extra: &str| {
            let src = format!(
                "{base}\nworkflow w {{ steps [ loop {{ agents [worker] until agent judge {extra} }} ] }}"
            );
            let (tokens, _) = lexer::lex(&src);
            let (ast, errs) = parser::parse(&tokens, &src, "test.gaviero");
            assert!(errs.is_empty(), "parse errors: {errs:?}");
            compile_ast(&with_test_tier(ast.unwrap()), &src, "test.gaviero", None, None).expect("compiles")
        };
        assert_eq!(plan("").loop_configs[0].irreconcilable_after, 2);
        assert_eq!(
            plan("irreconcilable_after 3").loop_configs[0].irreconcilable_after,
            3
        );
        assert_eq!(
            plan("irreconcilable_after 0").loop_configs[0].irreconcilable_after,
            0
        );
    }

    #[test]
    fn full_example_compiles() {
        let units = compile_str(FULL_EXAMPLE).expect("should compile");
        assert_eq!(units.len(), 2);

        assert_eq!(units[0].id, "researcher");
        assert_eq!(units[0].tier, ModelTier::Expensive);
        assert_eq!(units[0].model, Some("claude-opus-4-7".to_string()));
        assert!(
            units[0]
                .coordinator_instructions
                .contains("architecture document")
        );
        assert_eq!(units[0].max_retries, 2);
        assert_eq!(units[0].scope.owned_paths, vec!["docs/architecture.md"]);
        assert_eq!(units[0].scope.read_only_paths, vec!["src/**"]);

        assert_eq!(units[1].id, "implementer");
        assert_eq!(units[1].tier, ModelTier::Cheap);
        assert_eq!(units[1].depends_on, vec!["researcher"]);
        assert!(
            units[1]
                .coordinator_instructions
                .contains("architecture document")
        );
    }

    #[test]
    fn undefined_client_ref() {
        let src = r#"agent x { tier nonexistent }"#;
        let result = compile_str(src);
        assert!(result.is_err());
        let errs = result.unwrap_err();
        let msg = format!("{}", errs.errors[0]);
        assert!(msg.contains("nonexistent"), "error: {}", msg);
    }

    #[test]
    fn duplicate_agent_name() {
        let src = r#"agent x { tier t } agent x { tier t }"#;
        let result = compile_str(src);
        assert!(result.is_err());
    }

    #[test]
    fn agent_no_client_uses_defaults() {
        let src = r#"agent simple { tier t description "task" }"#;
        let units = compile_str(src).expect("should compile");
        assert_eq!(units[0].tier, ModelTier::Cheap); // Cheap is now the default
        assert_eq!(units[0].model, None);
        assert!(units[0].effort.is_none());
    }

    #[test]
    fn client_effort_flows_to_work_unit() {
        let src = r#"
            client deep { model "opus" effort high } tier deep deep
            agent a { tier deep description "task" }
        "#;
        let units = compile_str(src).expect("should compile");
        assert_eq!(units[0].effort.as_deref(), Some("high"));
        assert_eq!(units[0].model.as_deref(), Some("opus"));
    }

    #[test]
    fn a_default_marker_does_not_choose_the_model() {
        let src = r#"
            client fast { model "haiku" effort low default } tier fast fast
            client deep { model "opus" effort high } tier deep deep
            agent a { tier deep description "task" }
        "#;
        let units = compile_str(src).expect("should compile");
        assert_eq!(units[0].effort.as_deref(), Some("high"));
    }

    #[test]
    fn client_extra_flows_to_work_unit() {
        let src = r#"
            client deep {
                model "opus"
                extra {
                    thinking_budget "8000"
                    max_tokens      "32768"
                }
            } tier deep deep
            agent a { tier deep description "task" }
        "#;
        let units = compile_str(src).expect("should compile");
        assert_eq!(units[0].extra.len(), 2);
        assert_eq!(units[0].extra[0], ("thinking_budget".into(), "8000".into()));
        assert_eq!(units[0].extra[1], ("max_tokens".into(), "32768".into()));
    }

    #[test]
    fn duplicate_extra_key_is_compile_error() {
        let src = r#"
            client deep {
                model "opus"
                extra {
                    thinking_budget "8000"
                    thinking_budget "9000"
                }
            } tier deep deep
            agent a { tier deep description "task" }
        "#;
        let err = compile_str(src).expect_err("duplicate extra key should fail");
        let msg = format!("{:?}", err);
        assert!(
            msg.contains("duplicate extra key")
                && msg.contains("thinking_budget")
                && msg.contains("deep"),
            "unexpected error: {}",
            msg
        );
    }

    #[test]
    fn tier_alias_resolves_to_client_fields() {
        let src = r#"
            client deep { model "opus" effort xhigh } tier deep deep
            tier expensive deep
            agent a { tier expensive description "task" }
        "#;
        let units = compile_str(src).expect("should compile");
        assert_eq!(units[0].model.as_deref(), Some("opus"));
        assert_eq!(units[0].effort.as_deref(), Some("xhigh"));
    }

    #[test]
    fn a_misspelled_effort_is_a_compile_error() {
        // A profile's client with a misspelled effort fails the compile.
        let src = r#"
            client deep { model "claude:opus" effort hgih } tier deep deep
            agent a { tier deep prompt "p" }
        "#;
        let error = format!("{:?}", compile_str(src).unwrap_err());
        assert!(error.contains("unknown effort `hgih`"), "{error}");
        assert!(error.contains("xhigh"), "lists the valid names: {error}");
    }

    #[test]
    fn a_real_level_the_model_lacks_still_compiles() {
        let src = r#"
            client fast { model "dsh:deepseek-flash" effort xhigh } tier fast fast
            agent a { tier fast prompt "p" }
        "#;
        compile_str(src).unwrap();
    }

    #[test]
    fn tier_alias_propagates_extras() {
        let src = r#"
            client deep {
                model "opus"
                extra { thinking_budget "8000" }
            } tier deep deep
            tier expensive deep
            agent a { tier expensive description "task" }
        "#;
        let units = compile_str(src).expect("should compile");
        assert_eq!(units[0].extra.len(), 1);
        assert_eq!(units[0].extra[0].0, "thinking_budget");
    }

    #[test]
    fn undefined_tier_alias_is_compile_error() {
        let src = r#"
            client deep { model "opus" } tier deep deep
            agent a { tier ghost description "task" }
        "#;
        let err = compile_str(src).expect_err("undefined alias should fail");
        let msg = format!("{:?}", err);
        assert!(
            msg.contains("uses tier `ghost`") && msg.contains("it defines: deep, t"),
            "unexpected error: {}",
            msg
        );
    }

    #[test]
    fn tier_alias_to_undefined_client_is_compile_error() {
        let src = r#"
            tier expensive ghost_client
            agent a { tier expensive description "task" }
        "#;
        let err = compile_str(src).expect_err("alias→ghost tier should fail");
        let msg = format!("{:?}", err);
        assert!(
            msg.contains("tier alias") && msg.contains("ghost_client"),
            "unexpected error: {}",
            msg
        );
    }

    #[test]
    fn duplicate_tier_alias_is_compile_error() {
        let src = r#"
            client a { model "opus" } tier a a
            client b { model "haiku" } tier b b
            tier cheap a
            tier cheap b
        "#;
        let err = compile_str(src).expect_err("duplicate alias should fail");
        let msg = format!("{:?}", err);
        assert!(
            msg.contains("duplicate tier alias") && msg.contains("cheap"),
            "unexpected error: {}",
            msg
        );
    }

    #[test]
    fn tier_alias_with_custom_name_resolves() {
        let src = r#"
            client c { model "haiku" effort low } tier c c
            tier blazingly_fast c
            agent a { tier blazingly_fast description "task" }
        "#;
        let units = compile_str(src).expect("should compile");
        assert_eq!(units[0].model.as_deref(), Some("haiku"));
        assert_eq!(units[0].effort.as_deref(), Some("low"));
    }

    #[test]
    fn the_agent_tier_alone_chooses_the_client() {
        let src = r#"
            client fast { model "haiku" default } tier fast fast
            client deep { model "opus" } tier deep deep
            tier expensive deep
            agent a { tier expensive description "task" }
        "#;
        let units = compile_str(src).expect("should compile");
        assert_eq!(units[0].model.as_deref(), Some("opus"));
    }

    #[test]
    fn extras_empty_when_no_extra_block() {
        let src = r#"
            client deep { model "opus" } tier deep deep
            agent a { tier deep description "task" }
        "#;
        let units = compile_str(src).expect("should compile");
        assert!(units[0].extra.is_empty());
    }

    #[test]
    fn the_agent_tier_alone_chooses_the_client_and_its_tier_lit() {
        let src = r#"
            client sonnet { tier cheap model "claude-sonnet-4-6" default } tier sonnet sonnet
            client opus { tier expensive model "claude-opus-4-7" } tier opus opus
            agent a { description "explicit opus" tier opus }
        "#;
        let units = compile_str(src).expect("should compile");
        assert_eq!(units[0].tier, ModelTier::Expensive);
        assert_eq!(units[0].model, Some("claude-opus-4-7".to_string()));
    }

    #[test]
    fn agent_no_scope_gets_dot_scope() {
        let src = r#"agent x { tier t description "t" }"#;
        let units = compile_str(src).expect("compile");
        assert_eq!(units[0].scope.owned_paths, vec!["."]);
    }

    #[test]
    fn workflow_filter() {
        let src = r#"
            agent a { tier t description "a" }
            agent b { tier t description "b" }
            workflow only_a { steps [a] }
        "#;
        let (tokens, _) = lexer::lex(src);
        let (ast, _) = parser::parse(&tokens, src, "t");
        let compiled = compile_ast(&with_test_tier(ast.unwrap()), src, "t", Some("only_a"), None).unwrap();
        let units = compiled.work_units_ordered().expect("toposort in tests");
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].id, "a");
    }

    #[test]
    fn undefined_workflow_step_errors() {
        let src = r#"agent a { tier t } workflow w { steps [a ghost] }"#;
        let (tokens, _) = lexer::lex(src);
        let (ast, _) = parser::parse(&tokens, src, "t");
        let result = compile_ast(&with_test_tier(ast.unwrap()), src, "t", None, None);
        assert!(result.is_err());
        let msg = format!("{:?}", result.unwrap_err());
        assert!(msg.contains("ghost"), "{}", msg);
    }

    #[test]
    fn cycle_detection_simple() {
        let src = r#"
            agent a { tier t depends_on [b] }
            agent b { tier t depends_on [a] }
        "#;
        let result = compile_str(src);
        assert!(result.is_err());
        let msg = format!("{:?}", result.unwrap_err());
        assert!(msg.contains("cycle"), "expected cycle error, got: {}", msg);
    }

    #[test]
    fn cycle_detection_three_nodes() {
        let src = r#"
            agent a { tier t depends_on [c] }
            agent b { tier t depends_on [a] }
            agent c { tier t depends_on [b] }
        "#;
        let result = compile_str(src);
        assert!(result.is_err());
        let msg = format!("{:?}", result.unwrap_err());
        assert!(msg.contains("cycle"), "expected cycle error, got: {}", msg);
    }

    #[test]
    fn no_cycle_linear_chain() {
        let src = r#"
            agent a { tier t description "first" }
            agent b { tier t depends_on [a] description "second" }
            agent c { tier t depends_on [b] description "third" }
        "#;
        let result = compile_str(src);
        assert!(result.is_ok(), "linear chain should not be a cycle");
    }

    #[test]
    fn self_dependency_is_cycle() {
        let src = r#"agent self_ref { tier t depends_on [self_ref] }"#;
        let result = compile_str(src);
        assert!(result.is_err());
        let msg = format!("{:?}", result.unwrap_err());
        assert!(msg.contains("cycle"), "self-dep should be a cycle: {}", msg);
    }

    #[test]
    fn workflow_max_parallel_propagated() {
        let src = r#"
            agent a { tier t description "first" }
            workflow w { steps [a] max_parallel 3 }
        "#;
        let (tokens, _) = lexer::lex(src);
        let (ast, _) = parser::parse(&tokens, src, "t");
        let compiled = compile_ast(&with_test_tier(ast.unwrap()), src, "t", None, None).unwrap();
        assert_eq!(compiled.max_parallel, Some(3));
    }

    #[test]
    fn memory_merge_additive_read_ns() {
        let src = r#"
            agent a { tier t
                memory {
                    read_ns ["agent-ns"]
                    write_ns "agent-out"
                }
            }
            workflow w {
                steps [a]
                memory {
                    read_ns ["workflow-ns"]
                    write_ns "wf-out"
                }
            }
        "#;
        let units = compile_str(src).unwrap();
        // read_ns: workflow first, agent second
        let ns = units[0].read_namespaces.as_ref().unwrap();
        assert_eq!(ns[0], "workflow-ns");
        assert_eq!(ns[1], "agent-ns");
        // write_ns: agent overrides workflow
        assert_eq!(units[0].write_namespace.as_deref(), Some("agent-out"));
    }

    #[test]
    fn memory_merge_workflow_write_ns_fallback() {
        let src = r#"
            agent a { tier t description "t" }
            workflow w {
                steps [a]
                memory { write_ns "wf-default" }
            }
        "#;
        let units = compile_str(src).unwrap();
        assert_eq!(units[0].write_namespace.as_deref(), Some("wf-default"));
    }

    #[test]
    fn memory_importance_and_staleness() {
        let src = r#"
            agent scan { tier t
                memory {
                    importance 0.8
                    staleness_sources ["src/" "Cargo.toml"]
                }
            }
        "#;
        let units = compile_str(src).unwrap();
        assert!(matches!(units[0].memory_importance, Some(v) if (v - 0.8).abs() < 1e-5));
        assert_eq!(units[0].staleness_sources, vec!["src/", "Cargo.toml"]);
    }

    #[test]
    fn memory_none_when_not_declared() {
        let src = r#"agent a { tier t description "task" }"#;
        let units = compile_str(src).unwrap();
        assert!(units[0].read_namespaces.is_none());
        assert!(units[0].write_namespace.is_none());
        assert!(units[0].memory_importance.is_none());
        assert!(units[0].staleness_sources.is_empty());
    }

    #[test]
    fn undefined_depends_on_has_span() {
        let src = r#"agent a { tier t depends_on [nonexistent] }"#;
        let result = compile_str(src);
        assert!(result.is_err());
        let err = &result.unwrap_err().errors[0];
        // The span should point at "nonexistent", not at file start (0,1)
        if let DslError::Compile { span, .. } = err {
            let offset: usize = span.offset();
            assert!(
                offset > 0,
                "span should point at the bad dep, not file start"
            );
        }
    }

    fn compile_str_with_prompt<'a>(
        src: &'a str,
        runtime_prompt: Option<&'a str>,
    ) -> Result<Vec<WorkUnit>, DslErrors> {
        let (tokens, _) = lexer::lex(src);
        let (ast, errs) = parser::parse(&tokens, src, "test.gaviero");
        assert!(errs.is_empty(), "parse errors: {:?}", errs);
        compile_ast(&with_test_tier(ast.unwrap()), src, "test.gaviero", None, runtime_prompt)
            .map(|c| c.work_units_ordered().expect("toposort in tests"))
    }

    #[test]
    fn runtime_prompt_substituted_in_coordinator_instructions() {
        let src = r##"agent x { tier t prompt #"Task: {{PROMPT}}"# }"##;
        let units = compile_str_with_prompt(src, Some("implement login")).unwrap();
        assert_eq!(units[0].coordinator_instructions, "Task: implement login");
    }

    #[test]
    fn runtime_prompt_fixed_prompt_unchanged() {
        let src = r##"agent x { tier t prompt #"Fixed task: do the thing"# }"##;
        let units = compile_str_with_prompt(src, Some("ignored")).unwrap();
        assert_eq!(
            units[0].coordinator_instructions,
            "Fixed task: do the thing"
        );
    }

    #[test]
    fn runtime_prompt_fallback_no_prompt_field() {
        let src = r#"agent x { tier t description "t" }"#;
        let units = compile_str_with_prompt(src, Some("do the thing")).unwrap();
        assert_eq!(units[0].coordinator_instructions, "do the thing");
    }

    #[test]
    fn runtime_prompt_none_no_prompt_field_empty() {
        let src = r#"agent x { tier t description "t" }"#;
        let units = compile_str_with_prompt(src, None).unwrap();
        assert_eq!(units[0].coordinator_instructions, "");
    }

    #[test]
    fn runtime_prompt_substituted_in_description() {
        let src = r#"agent x { tier t description "Process {{PROMPT}}" }"#;
        let units = compile_str_with_prompt(src, Some("files")).unwrap();
        assert_eq!(units[0].description, "Process files");
    }

    #[test]
    fn runtime_prompt_multiple_placeholder_occurrences() {
        let src = r##"agent x { tier t prompt #"{{PROMPT}} and also {{PROMPT}}"# }"##;
        let units = compile_str_with_prompt(src, Some("X")).unwrap();
        assert_eq!(units[0].coordinator_instructions, "X and also X");
    }

    #[test]
    fn memory_read_query_and_limit_compiled() {
        let src = r#"
            agent x { tier t
                memory {
                    read_query "custom search query"
                    read_limit 10
                }
            }
        "#;
        let units = compile_str(src).unwrap();
        assert_eq!(
            units[0].memory_read_query.as_deref(),
            Some("custom search query")
        );
        assert_eq!(units[0].memory_read_limit, Some(10));
    }

    #[test]
    fn memory_write_content_compiled() {
        let src = r##"
            agent x { tier t
                memory {
                    write_ns "output"
                    write_content #"Findings: {{SUMMARY}}"#
                }
            }
        "##;
        let units = compile_str(src).unwrap();
        assert_eq!(units[0].write_namespace.as_deref(), Some("output"));
        assert_eq!(
            units[0].memory_write_content.as_deref(),
            Some("Findings: {{SUMMARY}}")
        );
    }

    #[test]
    fn memory_read_query_prompt_substitution() {
        let src = r#"
            agent x { tier t
                memory {
                    read_query "find results for {{PROMPT}}"
                }
            }
        "#;
        let units = compile_str_with_prompt(src, Some("auth bugs")).unwrap();
        assert_eq!(
            units[0].memory_read_query.as_deref(),
            Some("find results for auth bugs")
        );
    }

    #[test]
    fn memory_fields_none_when_not_declared() {
        let src = r#"agent x { tier t description "t" }"#;
        let units = compile_str(src).unwrap();
        assert!(units[0].memory_read_query.is_none());
        assert!(units[0].memory_read_limit.is_none());
        assert!(units[0].memory_write_content.is_none());
    }

    // ── Loop tests ───────────────────────────────────────────────

    fn compile_plan(src: &str) -> Result<CompiledPlan, DslErrors> {
        let (tokens, _) = lexer::lex(src);
        let (ast, errs) = parser::parse(&tokens, src, "test.gaviero");
        assert!(errs.is_empty(), "parse errors: {:?}", errs);
        compile_ast(&with_test_tier(ast.unwrap()), src, "test.gaviero", None, None)
    }

    #[test]
    fn loop_config_extracted_verify() {
        let src = r#"
            agent a { tier t description "impl" }
            agent b { tier t description "test" }
            workflow w {
                steps [
                    loop {
                        agents [a b]
                        max_iterations 5
                        until { compile true test true }
                    }
                ]
            }
        "#;
        let plan = compile_plan(src).unwrap();
        assert_eq!(plan.loop_configs.len(), 1);
        let lc = &plan.loop_configs[0];
        assert_eq!(lc.agent_ids, vec!["a", "b"]);
        assert_eq!(lc.max_iterations, 5);
        assert!(
            matches!(&lc.until, LoopUntilCondition::Verify(v) if v.compile && v.test && !v.clippy)
        );
    }

    #[test]
    fn loop_config_extracted_command() {
        let src = r#"
            agent fixer { tier t description "fix" }
            workflow w {
                steps [
                    loop {
                        agents [fixer]
                        max_iterations 3
                        until command "make test"
                    }
                ]
            }
        "#;
        let plan = compile_plan(src).unwrap();
        assert_eq!(plan.loop_configs.len(), 1);
        assert!(
            matches!(&plan.loop_configs[0].until, LoopUntilCondition::Command(cmd) if cmd == "make test")
        );
    }

    #[test]
    fn loop_config_extracted_agent() {
        let src = r#"
            agent impl_agent { tier t description "implement" }
            agent judge { tier t description "evaluate quality" }
            workflow w {
                steps [
                    loop {
                        agents [impl_agent]
                        max_iterations 3
                        until agent judge
                    }
                ]
            }
        "#;
        let plan = compile_plan(src).unwrap();
        assert_eq!(plan.loop_configs.len(), 1);
        assert!(
            matches!(&plan.loop_configs[0].until, LoopUntilCondition::Agent(name) if name == "judge")
        );
        assert_eq!(plan.loop_judge_units.len(), 1);
        assert_eq!(plan.loop_judge_units[0].id, "judge");
    }

    #[test]
    fn undefined_loop_judge_is_compile_error() {
        let src = r#"
            agent impl_agent { tier t description "implement" }
            workflow w {
                steps [
                    loop {
                        agents [impl_agent]
                        max_iterations 3
                        until agent judge
                    }
                ]
            }
        "#;

        let err = compile_plan(src).expect_err("undefined loop judge should fail");
        assert!(
            err.errors
                .iter()
                .any(|e| e.to_string().contains("undefined judge agent `judge`")),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn loop_stability_judge_timeout_strict_judge_defaults_and_overrides() {
        // Defaults when no judge-control fields are present.
        let src = r#"
            agent impl_agent { tier t description "implement" }
            agent judge { tier t description "judge" }
            workflow w {
                steps [
                    loop {
                        agents [impl_agent]
                        max_iterations 3
                        until agent judge
                    }
                ]
            }
        "#;
        let plan = compile_plan(src).unwrap();
        let lc = &plan.loop_configs[0];
        assert_eq!(lc.stability, 1, "default stability");
        assert_eq!(lc.judge_timeout_secs, 120, "default judge_timeout");
        assert!(lc.strict_judge, "default strict_judge");

        // Explicit overrides.
        let src = r#"
            agent impl_agent { tier t description "implement" }
            agent judge { tier t description "judge" }
            workflow w {
                steps [
                    loop {
                        agents [impl_agent]
                        max_iterations 10
                        stability 3
                        judge_timeout 45
                        strict_judge false
                        until agent judge
                    }
                ]
            }
        "#;
        let plan = compile_plan(src).unwrap();
        let lc = &plan.loop_configs[0];
        assert_eq!(lc.stability, 3);
        assert_eq!(lc.judge_timeout_secs, 45);
        assert!(!lc.strict_judge);
    }

    #[test]
    fn reviewers_loop_expands_init_and_refine_agents() {
        let src = concat!(
            "prompt p #\"init {{REVIEWER_ID}}\"#\n",
            "prompt r #\"refine {{REVIEWER_ID}}\"#\n",
            "client c { model \"claude:sonnet\" } tier c c\n",
            "agent tinit { tier t template true prompt p scope { owned [\"out/x-*\"] } }\n",
            "agent tref { tier t template true prompt r scope { owned [\"out/y-*\"] } }\n",
            "agent judge { tier c prompt \"judge\" }\n",
            "workflow w { steps [ loop {\n",
            "  reviewers [ { id \"a\" tier c } { id \"b\" } ]\n",
            "  template_init tinit template_refine tref max_iterations 3 until agent judge\n",
            "} ] }\n",
        );
        let plan = compile_plan(src).unwrap();
        let units = plan.work_units_unordered();
        let ids: Vec<_> = units.iter().map(|u| u.id.as_str()).collect();
        assert!(ids.contains(&"a-init"));
        assert!(ids.contains(&"b-init"));
        assert!(ids.contains(&"a-refine"));
        assert!(ids.contains(&"b-refine"));
        // An entry's `tier` moves both of its clones; without one they keep
        // the template's tier.
        let model = |id: &str| units.iter().find(|u| u.id == id).unwrap().model.clone();
        assert_eq!(model("a-init").as_deref(), Some("claude:sonnet"));
        assert_eq!(model("a-refine").as_deref(), Some("claude:sonnet"));
        assert_eq!(model("b-refine"), None, "tier t has no model");
        assert_eq!(
            plan.loop_configs[0].agent_ids,
            ["a-refine".to_string(), "b-refine".to_string()]
        );
        assert_eq!(plan.loop_judge_units.len(), 1);
    }

    #[test]
    fn loop_judge_shadowing_workflow_agent_is_compile_error() {
        // Using an agent's name as `until agent <name>` is ambiguous at runtime
        // (shadowing the workflow unit_map). The compiler must reject it.
        let src = r#"
            agent impl_agent { tier t description "implement" }
            workflow w {
                steps [
                    loop {
                        agents [impl_agent]
                        max_iterations 3
                        until agent impl_agent
                    }
                ]
            }
        "#;

        let err = compile_plan(src).expect_err("shadowing should fail");
        assert!(
            err.errors
                .iter()
                .any(|e| e.to_string().contains("also appears as a workflow step")),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn no_loop_configs_when_no_loops() {
        let src = r#"
            agent a { tier t description "t" }
            workflow w { steps [a] }
        "#;
        let plan = compile_plan(src).unwrap();
        assert!(plan.loop_configs.is_empty());
    }

    #[test]
    fn loop_agents_included_in_work_units() {
        let src = r#"
            agent pre { tier t description "pre-step" }
            agent looped { tier t description "in loop" }
            agent post { tier t description "post-step" }
            workflow w {
                steps [
                    pre
                    loop {
                        agents [looped]
                        max_iterations 3
                        until { test true }
                    }
                    post
                ]
            }
        "#;
        let plan = compile_plan(src).unwrap();
        let units = plan.work_units_ordered().unwrap();
        let ids: Vec<&str> = units.iter().map(|u| u.id.as_str()).collect();
        assert!(ids.contains(&"pre"));
        assert!(ids.contains(&"looped"));
        assert!(ids.contains(&"post"));
    }

    #[test]
    fn loop_agents_depend_on_preceding_steps() {
        let src = r#"
            agent init-a  { tier t description "first init" }
            agent init-b  { tier t description "second init" }
            agent refine  { tier t description "refine" }
            agent judge   { tier t description "judge" }
            workflow w {
                steps [
                    init-a
                    init-b
                    loop {
                        agents [refine]
                        max_iterations 5
                        until agent judge
                    }
                ]
            }
        "#;
        let plan = compile_plan(src).unwrap();
        let units = plan.work_units_ordered().unwrap();
        let refine = units.iter().find(|u| u.id == "refine").unwrap();
        let mut deps = refine.depends_on.clone();
        deps.sort();
        assert_eq!(deps, vec!["init-a", "init-b"]);
        // init agents themselves have no injected deps
        let init_a = units.iter().find(|u| u.id == "init-a").unwrap();
        assert!(init_a.depends_on.is_empty());
        let init_b = units.iter().find(|u| u.id == "init-b").unwrap();
        assert!(init_b.depends_on.is_empty());
    }

    // ── Graph / impact tests ─────────────────────────────────────

    #[test]
    fn impact_scope_compiled() {
        let src = r#"
            agent x { tier t
                scope {
                    owned ["src/"]
                    impact_scope true
                }
            }
        "#;
        let units = compile_str(src).unwrap();
        assert!(units[0].impact_scope);
    }

    #[test]
    fn impact_scope_false_by_default() {
        let src = r#"agent x { tier t description "t" }"#;
        let units = compile_str(src).unwrap();
        assert!(!units[0].impact_scope);
    }

    #[test]
    fn context_block_compiled() {
        let src = r#"
            agent x { tier t
                context {
                    callers_of ["src/auth.rs"]
                    tests_for  ["src/auth/"]
                    depth      3
                }
            }
        "#;
        let units = compile_str(src).unwrap();
        assert_eq!(units[0].context_callers_of, vec!["src/auth.rs"]);
        assert_eq!(units[0].context_tests_for, vec!["src/auth/"]);
        assert_eq!(units[0].context_depth, 3);
    }

    #[test]
    fn context_defaults_when_not_declared() {
        let src = r#"agent x { tier t description "t" }"#;
        let units = compile_str(src).unwrap();
        assert!(units[0].context_callers_of.is_empty());
        assert!(units[0].context_tests_for.is_empty());
        assert_eq!(units[0].context_depth, 2);
    }

    #[test]
    fn tools_field_propagates_to_work_unit() {
        let src = r#"
            agent x { tier t
                description "runs cargo"
                tools ["Bash" "WebFetch"]
            }
        "#;
        let units = compile_str(src).unwrap();
        assert_eq!(units[0].extra_allowed_tools, vec!["Bash", "WebFetch"]);
    }

    #[test]
    fn tools_defaults_to_empty_when_absent() {
        let src = r#"agent x { tier t description "t" }"#;
        let units = compile_str(src).unwrap();
        assert!(units[0].extra_allowed_tools.is_empty());
    }

    #[test]
    fn impact_tests_in_verify() {
        let src = r#"
            agent a { tier t description "t" }
            workflow w {
                steps [a]
                verify { compile true impact_tests true }
            }
        "#;
        let plan = compile_plan(src).unwrap();
        assert!(plan.verification_config.compile);
        assert!(plan.verification_config.impact_tests);
        assert!(!plan.verification_config.test);
    }

    #[test]
    fn impact_tests_in_loop_until() {
        let src = r#"
            agent a { tier t description "impl" }
            workflow w {
                steps [
                    loop {
                        agents [a]
                        max_iterations 3
                        until { compile true impact_tests true }
                    }
                ]
            }
        "#;
        let plan = compile_plan(src).unwrap();
        assert_eq!(plan.loop_configs.len(), 1);
        if let LoopUntilCondition::Verify(v) = &plan.loop_configs[0].until {
            assert!(v.compile);
            assert!(v.impact_tests);
        } else {
            panic!("expected Verify");
        }
    }

    // ── H0 / PR-4: `until … and …` ───────────────────────────────────────────

    /// A workflow whose loop uses `until <body>`, with a judge declared.
    fn loop_script(until_body: &str) -> String {
        format!(
            r#"
            agent a {{ tier t description "impl" }}
            agent judge {{ tier t description "evaluate" }}
            agent judge2 {{ tier t description "also evaluate" }}
            workflow w {{
                steps [
                    loop {{
                        agents [a]
                        max_iterations 3
                        {until_body}
                    }}
                ]
            }}
        "#
        )
    }

    #[test]
    fn until_and_compiles_to_an_all_condition() {
        let plan = compile_plan(&loop_script(
            r#"until command "cargo test --quiet" and agent judge"#,
        ))
        .unwrap();

        let LoopUntilCondition::All(conditions) = &plan.loop_configs[0].until else {
            panic!("expected All, got {:?}", plan.loop_configs[0].until);
        };
        assert_eq!(conditions.len(), 2);
        assert!(
            matches!(&conditions[0], LoopUntilCondition::Command(c) if c == "cargo test --quiet")
        );
        assert!(matches!(&conditions[1], LoopUntilCondition::Agent(n) if n == "judge"));
    }

    #[test]
    fn a_judge_inside_an_all_is_still_compiled_as_a_judge_unit() {
        // Judge extraction used to pattern-match the outer condition, so
        // a judge behind `and` would have been silently dropped and then
        // "not found in compiled plan" at runtime.
        let plan = compile_plan(&loop_script(
            r#"until command "cargo check" and agent judge"#,
        ))
        .unwrap();

        assert!(
            plan.loop_judge_units.iter().any(|u| u.id == "judge"),
            "judge unit missing: {:?}",
            plan.loop_judge_units
                .iter()
                .map(|u| &u.id)
                .collect::<Vec<_>>()
        );
        assert_eq!(plan.loop_configs[0].until.judge_agent(), Some("judge"));
    }

    #[test]
    fn until_rejects_more_than_one_judge() {
        let err = compile_plan(&loop_script("until agent judge and agent judge2"))
            .expect_err("a loop has one verdict, so two judges have no precedence");

        let msg = format!("{err:?}");
        assert!(
            msg.contains("judge agents") || msg.contains("at most one"),
            "diagnostic should explain the one-judge rule, got: {msg}"
        );
    }

    #[test]
    fn until_and_substitutes_vars_in_every_command() {
        let src = r#"
            vars { OUT_DIR "reports" }
            agent a { tier t description "impl" }
            agent judge { tier t description "evaluate" }
            workflow w {
                steps [
                    loop {
                        agents [a]
                        max_iterations 3
                        until command "test -f {{OUT_DIR}}/a.md" and agent judge
                    }
                ]
            }
        "#;
        let plan = compile_plan(src).unwrap();

        let LoopUntilCondition::All(conditions) = &plan.loop_configs[0].until else {
            panic!("expected All");
        };
        assert!(
            matches!(&conditions[0], LoopUntilCondition::Command(c) if c == "test -f reports/a.md"),
            "vars must be substituted inside a composed command: {:?}",
            conditions[0]
        );
    }

    #[test]
    fn single_conditions_compile_exactly_as_before() {
        for (body, check) in [
            ("until agent judge", "Agent"),
            (r#"until command "cargo check""#, "Command"),
            ("until { compile true }", "Verify"),
        ] {
            let plan = compile_plan(&loop_script(body)).unwrap();
            let until = &plan.loop_configs[0].until;
            assert!(
                !matches!(until, LoopUntilCondition::All(_)),
                "{body} must not become an All"
            );
            assert!(format!("{until:?}").contains(check), "{body} -> {until:?}");
        }
    }

    // ── Named prompt declaration tests ────────────────────────────────────────

    #[test]
    fn named_prompt_resolves() {
        let src = r#"
            prompt my-prompt "do the thing"
            agent x { tier t prompt my-prompt }
        "#;
        let units = compile_str(src).expect("should compile");
        assert_eq!(units[0].coordinator_instructions, "do the thing");
    }

    #[test]
    fn named_prompt_with_runtime_prompt_substitution() {
        let src = r#"
            prompt body "task: {{PROMPT}}"
            agent x { tier t prompt body }
        "#;
        let (tokens, _) = lexer::lex(src);
        let (ast, errs) = parser::parse(&tokens, src, "test.gaviero");
        assert!(errs.is_empty(), "parse errors: {:?}", errs);
        let units = compile_ast(
            &with_test_tier(ast.unwrap()),
            src,
            "test.gaviero",
            None,
            Some("build the feature"),
        )
        .map(|c| c.work_units_ordered().expect("toposort"))
        .expect("compile");
        assert_eq!(units[0].coordinator_instructions, "task: build the feature");
    }

    #[test]
    fn named_prompt_agent_substitution() {
        let src = r#"
            prompt body "write to {{AGENT}}-output.md"
            agent alpha { tier t prompt body }
            agent beta  { tier t prompt body }
        "#;
        let units = compile_str(src).expect("should compile");
        let alpha = units.iter().find(|u| u.id == "alpha").unwrap();
        let beta = units.iter().find(|u| u.id == "beta").unwrap();
        assert_eq!(alpha.coordinator_instructions, "write to alpha-output.md");
        assert_eq!(beta.coordinator_instructions, "write to beta-output.md");
    }

    #[test]
    fn named_prompt_undefined_ref_errors() {
        let src = r#"agent x { tier t prompt missing-prompt }"#;
        let result = compile_str(src);
        assert!(result.is_err());
        let msg = format!("{}", result.unwrap_err().errors[0]);
        assert!(msg.contains("missing-prompt"), "error: {}", msg);
    }

    #[test]
    fn named_prompt_duplicate_decl_errors() {
        let src = r#"
            prompt foo "first"
            prompt foo "second"
            agent x { tier t prompt foo }
        "#;
        let result = compile_str(src);
        assert!(result.is_err());
        let msg = format!("{}", result.unwrap_err().errors[0]);
        assert!(msg.contains("foo"), "error: {}", msg);
    }

    #[test]
    fn inline_prompt_still_works() {
        let src = r#"agent x { tier t prompt "inline text" }"#;
        let units = compile_str(src).expect("should compile");
        assert_eq!(units[0].coordinator_instructions, "inline text");
    }

    #[test]
    fn inline_prompt_agent_substitution() {
        let src = r#"agent my-agent { tier t prompt "hello {{AGENT}}" }"#;
        let units = compile_str(src).expect("should compile");
        assert_eq!(units[0].coordinator_instructions, "hello my-agent");
    }

    // ── vars tests ───────────────────────────────────────────────────────────

    #[test]
    fn script_vars_substituted_in_prompt() {
        let src = r#"
            vars { PLANS "plans" }
            agent x { tier t prompt "write to {{PLANS}}/out.md" }
        "#;
        let units = compile_str(src).expect("should compile");
        assert_eq!(units[0].coordinator_instructions, "write to plans/out.md");
    }

    #[test]
    fn agent_vars_substituted_in_prompt() {
        let src = r#"
            agent x { tier t
                vars { MODEL "claude" }
                prompt "write to {{MODEL}}-output.md"
            }
        "#;
        let units = compile_str(src).expect("should compile");
        assert_eq!(
            units[0].coordinator_instructions,
            "write to claude-output.md"
        );
    }

    #[test]
    fn agent_vars_override_script_vars() {
        let src = r#"
            vars { MODEL "default" }
            agent x { tier t
                vars { MODEL "claude" }
                prompt "model: {{MODEL}}"
            }
        "#;
        let units = compile_str(src).expect("should compile");
        assert_eq!(units[0].coordinator_instructions, "model: claude");
    }

    #[test]
    fn script_vars_used_when_no_agent_vars() {
        let src = r#"
            vars { PLANS "plans" }
            agent x { tier t prompt "path: {{PLANS}}/file.md" }
            agent y { tier t prompt "also: {{PLANS}}/other.md" }
        "#;
        let units = compile_str(src).expect("should compile");
        assert_eq!(units[0].coordinator_instructions, "path: plans/file.md");
        assert_eq!(units[1].coordinator_instructions, "also: plans/other.md");
    }

    #[test]
    fn vars_substituted_in_scope_paths() {
        // Scope paths get the same compile-time var substitution as prompts,
        // so --var OUT_DIR=... can relocate a script's output root without
        // touching the file.
        let src = r#"
            vars { OUT_DIR "plans/log" }
            agent x { tier t
                scope {
                    owned     ["{{OUT_DIR}}/out.md" "src/{{AGENT}}/"]
                    read_only ["{{OUT_DIR}}/" "src/"]
                }
                memory {
                    write_ns          "ns"
                    staleness_sources ["{{OUT_DIR}}/"]
                }
                prompt "noop"
            }
        "#;
        let units = compile_str(src).expect("should compile");
        assert_eq!(
            units[0].scope.owned_paths,
            vec!["plans/log/out.md", "src/x/"]
        );
        assert_eq!(units[0].scope.read_only_paths, vec!["plans/log/", "src/"]);
        assert_eq!(units[0].staleness_sources, vec!["plans/log/"]);
    }

    #[test]
    fn iter_and_prev_iter_survive_compile_time() {
        // {{ITER}} and {{PREV_ITER}} must NOT be substituted at compile time —
        // they are reserved for the runtime loop executor.
        let src = r##"
            agent x { tier t prompt #"read v{{PREV_ITER}} write v{{ITER}}"# }
        "##;
        let units = compile_str(src).expect("should compile");
        assert_eq!(
            units[0].coordinator_instructions,
            "read v{{PREV_ITER}} write v{{ITER}}"
        );
    }

    #[test]
    fn iter_start_parsed_and_propagated() {
        let src = r#"
            agent a { tier t description "refine" }
            workflow w {
                steps [
                    loop {
                        agents [a]
                        max_iterations 5
                        iter_start 2
                        until command "false"
                    }
                ]
            }
        "#;
        let plan = compile_plan(src).expect("should compile");
        assert_eq!(plan.loop_configs.len(), 1);
        assert_eq!(plan.loop_configs[0].iter_start, 2);
        assert_eq!(plan.loop_configs[0].max_iterations, 5);
    }

    #[test]
    fn iter_start_defaults_to_1() {
        let src = r#"
            agent a { tier t description "t" }
            workflow w {
                steps [
                    loop {
                        agents [a]
                        max_iterations 3
                        until command "false"
                    }
                ]
            }
        "#;
        let plan = compile_plan(src).expect("should compile");
        assert_eq!(plan.loop_configs[0].iter_start, 1);
    }

    #[test]
    fn vars_combined_with_agent_and_prompt_substitution() {
        // All three types of substitution should work together.
        let src = r#"
            vars { DIR "plans" }
            agent claude { tier t
                vars { MODEL "claude" }
                prompt "Read {{DIR}}/codex-plan-v1.md write {{DIR}}/{{MODEL}}-plan-v2.md by {{AGENT}}"
            }
        "#;
        let units = compile_str(src).expect("should compile");
        assert_eq!(
            units[0].coordinator_instructions,
            "Read plans/codex-plan-v1.md write plans/claude-plan-v2.md by claude"
        );
    }

    #[test]
    fn template_plan_refinement_example() {
        // Smoke-test the full plan_refinement.gaviero example structure
        let src = r##"
            client opus  { tier expensive model "claude-opus-4-7" privacy public } tier opus opus
            client codex { tier expensive model "codex:gpt-5.4"   privacy public } tier codex codex

            vars { PLANS "plans" }

            prompt init-body   #"Write to {{PLANS}}/{{MODEL_NAME}}-plan-v1.md"#
            prompt refine-body #"Read {{PLANS}}/claude-plan-v{{PREV_ITER}}.md write {{PLANS}}/{{MODEL_NAME}}-plan-v{{ITER}}.md"#

            agent claude-init  { vars { MODEL_NAME "claude" } tier opus  prompt init-body }
            agent codex-init   { vars { MODEL_NAME "codex"  } tier codex prompt init-body }
            agent claude-refine { vars { MODEL_NAME "claude" } tier opus  prompt refine-body }
            agent codex-refine  { vars { MODEL_NAME "codex"  } tier codex prompt refine-body }

            workflow feature-plan-refinement {
                steps [
                    claude-init
                    codex-init
                    loop {
                        agents [claude-refine codex-refine]
                        max_iterations 5
                        iter_start 2
                        until command "false"
                    }
                ]
                max_parallel 2
            }
        "##;
        let plan = compile_plan(src).expect("should compile");

        // 4 distinct work units (no deduplication of different agents)
        let units = plan.work_units_ordered().expect("toposort");
        assert_eq!(units.len(), 4);

        // All use expensive tier
        for u in &units {
            assert_eq!(
                u.tier,
                ModelTier::Expensive,
                "agent {} should be expensive",
                u.id
            );
        }

        // Init agents have MODEL_NAME and PLANS substituted at compile time
        let cinit = units.iter().find(|u| u.id == "claude-init").unwrap();
        assert_eq!(
            cinit.coordinator_instructions,
            "Write to plans/claude-plan-v1.md"
        );

        // Refine agents: PLANS and MODEL_NAME substituted; ITER/PREV_ITER left for runtime
        let crefine = units.iter().find(|u| u.id == "claude-refine").unwrap();
        assert_eq!(
            crefine.coordinator_instructions,
            "Read plans/claude-plan-v{{PREV_ITER}}.md write plans/claude-plan-v{{ITER}}.md"
        );

        // Loop config: iter_start=2, max_iterations=5
        assert_eq!(plan.loop_configs.len(), 1);
        assert_eq!(plan.loop_configs[0].iter_start, 2);
        assert_eq!(plan.loop_configs[0].max_iterations, 5);
        assert_eq!(
            plan.loop_configs[0].agent_ids,
            vec!["claude-refine", "codex-refine"]
        );

        // max_parallel preserved
        assert_eq!(plan.max_parallel, Some(2));
    }

    #[test]
    fn map_reduce_pattern_emits_fanout_ops() {
        let src = r#"
            agent discover { tier t description "write spawn_manifest.json" }
            agent reduce { tier t
                description "aggregate"
                depends_on [discover]
            }
            workflow map-reduce {
                execution_mode document
                pattern map_reduce {
                    discover discover
                    reduce reduce
                    max_spawn 8
                }
                steps [discover reduce]
            }
        "#;
        let plan = compile_plan(src).unwrap();
        assert_eq!(plan.fanout_ops.len(), 1);
        assert_eq!(plan.fanout_ops[0].after_unit, "discover");
        assert_eq!(plan.fanout_ops[0].max_spawn, 8);
    }

    #[test]
    fn map_reduce_pattern_defaults_max_spawn() {
        let src = r#"
            agent discover { tier t description "d" }
            agent reduce { tier t description "r" depends_on [discover] }
            workflow w {
                execution_mode document
                pattern map_reduce {
                    discover discover
                    reduce reduce
                }
                steps [discover reduce]
            }
        "#;
        let plan = compile_plan(src).unwrap();
        assert_eq!(plan.fanout_ops.len(), 1);
        assert_eq!(
            plan.fanout_ops[0].max_spawn,
            gaviero_core::swarm::plan::DEFAULT_MAX_SPAWN
        );
    }
}
