//! Launching and steering DSL script runs from the SWARM panel.
//!
//! The run is `gaviero_core::swarm::pipeline::execute` on the same setup as
//! `gaviero-cli --script` ([`gaviero_core::swarm::script_run`]), so a script
//! behaves the same from either entry point. Its writes go through the
//! pipeline's Write Gate, not a chat turn's review.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::sync::mpsc;

use super::App;
use super::completion::{self, CompletionSource};
use super::state::{Focus, SidePanelMode};
use crate::event::Event;
use crate::keymap::Action;
use crate::panels::swarm_dashboard::{
    ActivityLine, DashboardFocus, FieldRole, FormValues, HistoryRow, ListTarget, PlannedAgent,
    RunRecordState, ScriptRow, SwarmForm, SwarmUpdate, SwarmView,
};
use crate::widgets::prompt_input::{self, AutocompleteMode};
use crate::widgets::render_utils::strip_ansi;
use crate::widgets::text_input::TextInput;
use gaviero_core::harness::HarnessStamp;
use gaviero_core::script_profiles::ProfileCatalog;
use gaviero_core::scripts::{ScriptCatalog, is_repo_scoped};
use gaviero_core::swarm::execution_state::{ExecutionState, NodeStatus};
use gaviero_core::swarm::models::{AgentStatus, SwarmResult};
use gaviero_core::swarm::plan::ExecutionMode;
use gaviero_core::swarm::run_history::{
    KEEP_RUNS, RunAgentRecord, RunHistory, RunInputs, RunOutcome, RunTierOverride,
    SwarmRunRecord, resume_checkpoint,
};
use gaviero_core::swarm::{pipeline, script_run};
use gaviero_core::workspace::settings as S;

// ── Observers ───────────────────────────────────────────────────

struct TuiSwarmObserver {
    tx: mpsc::UnboundedSender<Event>,
    run: u64,
}

impl TuiSwarmObserver {
    fn send(&self, update: SwarmUpdate) {
        let _ = self.tx.send(Event::Swarm {
            run: self.run,
            update,
        });
    }
}

impl gaviero_core::observer::SwarmObserver for TuiSwarmObserver {
    fn on_phase_changed(&self, phase: &str) {
        self.send(SwarmUpdate::Phase(phase.to_string()));
    }

    fn on_agent_state_changed(&self, id: &str, status: &AgentStatus, detail: &str) {
        self.send(SwarmUpdate::Agent {
            id: id.to_string(),
            status: status.clone(),
            detail: detail.to_string(),
        });
    }

    fn on_tier_started(&self, current: usize, total: usize) {
        self.send(SwarmUpdate::Tier { current, total });
    }

    fn on_merge_conflict(&self, branch: &str, files: &[String]) {
        self.send(SwarmUpdate::Notice(format!(
            "Merge conflict in {branch}: {}",
            files.join(", ")
        )));
    }

    fn on_unit_notice(&self, id: &str, message: &str) {
        self.send(SwarmUpdate::Notice(format!("{id}: {message}")));
    }

    /// `execute`'s return value is what ends the run in the panel.
    fn on_completed(&self, _result: &SwarmResult) {}

    fn on_tier_dispatch(&self, id: &str, tier: gaviero_core::types::ModelTier, backend: &str) {
        self.send(SwarmUpdate::Dispatch {
            id: id.to_string(),
            tier,
            backend: backend.to_string(),
        });
    }

    fn on_loop_iteration_started(&self, current: u32, max: u32, _agents: &[String]) {
        self.send(SwarmUpdate::Notice(format!("Loop pass {current}/{max}")));
    }

    fn on_loop_gate_failed(&self, probe: &str, status: &str, output: &str) {
        let diagnostic = output.lines().next().unwrap_or_default().trim();
        self.send(SwarmUpdate::Notice(if diagnostic.is_empty() {
            format!("Loop gate failed: {probe} ({status})")
        } else {
            format!("Loop gate failed: {probe} ({status}) - {diagnostic}")
        }));
    }

    fn on_cost_update(&self, estimate: &gaviero_core::swarm::verify::CostEstimate) {
        self.send(SwarmUpdate::Cost(estimate.estimated_usd));
    }
}

/// Per-agent stream. Permission requests keep the trait default, as they do
/// under `gaviero-cli`: what agents may do is set by the script and settings.
struct TuiSwarmAgentObserver {
    tx: mpsc::UnboundedSender<Event>,
    run: u64,
    agent: String,
}

impl TuiSwarmAgentObserver {
    fn send(&self, update: SwarmUpdate) {
        let _ = self.tx.send(Event::Swarm {
            run: self.run,
            update,
        });
    }
}

impl gaviero_core::observer::AcpObserver for TuiSwarmAgentObserver {
    fn on_stream_chunk(&self, text: &str) {
        self.send(SwarmUpdate::Text {
            id: self.agent.clone(),
            text: text.to_string(),
        });
    }

    fn on_tool_call_started(&self, tool_name: &str) {
        self.send(SwarmUpdate::Tool {
            id: self.agent.clone(),
            summary: tool_name.to_string(),
        });
    }

    fn on_streaming_status(&self, status: &str) {
        self.send(SwarmUpdate::Status {
            id: self.agent.clone(),
            status: status.to_string(),
        });
    }

    fn on_message_complete(&self, role: &str, content: &str) {
        if role == "assistant" {
            self.send(SwarmUpdate::Message {
                id: self.agent.clone(),
                content: content.to_string(),
            });
        }
    }

    fn on_proposal_deferred(&self, path: &Path, old_content: Option<&str>, new_content: &str) {
        let old_lines = old_content.map(|s| s.lines().count()).unwrap_or(0);
        let new_lines = new_content.lines().count();
        self.send(SwarmUpdate::File {
            id: self.agent.clone(),
            path: path.display().to_string(),
            additions: new_lines.saturating_sub(old_lines),
            deletions: old_lines.saturating_sub(new_lines),
        });
    }
}

// ── Opening the panel ───────────────────────────────────────────

/// `Alt+w`: show the panel. The picker is refreshed; a run stays on screen.
pub(super) fn open_panel(app: &mut App) {
    app.panel_visible.side_panel = true;
    app.side_panel = SidePanelMode::SwarmDashboard;
    app.focus = Focus::SidePanel;
    match app.swarm_dashboard.view {
        SwarmView::Picker => refresh_picker(app),
        SwarmView::History => refresh_history(app),
        _ => {}
    }
}

/// Reload the script list from every scope.
pub(super) fn refresh_picker(app: &mut App) {
    let catalog = ScriptCatalog::scan(&app.workspace, &ScriptCatalog::global_scripts_dir());
    let active = super::side_panel::skill_completion_repo_id(app);

    let rows: Vec<ScriptRow> = catalog
        .complete("", active.as_deref())
        .into_iter()
        .map(|script| ScriptRow {
            name: script.name.clone(),
            source: catalog.source_label(script),
            description: script.description.clone(),
            path: script.source_path.clone(),
            owner: is_repo_scoped(script)
                .then(|| app.workspace.folder_for_path(&script.source_path))
                .flatten()
                .map(Path::to_path_buf),
        })
        .collect();

    let picker = &mut app.swarm_dashboard.picker;
    picker.rows = rows;
    picker.searched = catalog
        .scanned_dirs()
        .iter()
        .map(|d| d.path.display().to_string())
        .collect();
    picker.warnings = catalog
        .warnings()
        .iter()
        .map(|w| format!("{}: {}", w.name, w.message))
        .collect();
    let visible = picker.visible().len();
    picker.scroll.selected = picker.scroll.selected.min(visible.saturating_sub(1));
}

fn workspace_folders(app: &App) -> Vec<(String, PathBuf)> {
    let folders: Vec<(String, PathBuf)> = app
        .workspace
        .folders()
        .iter()
        .map(|f| (f.display_name().to_string(), f.path.clone()))
        .collect();
    if folders.is_empty() {
        vec![(".".to_string(), PathBuf::from("."))]
    } else {
        folders
    }
}

/// The folder a script starts in: the one that owns it, else the active
/// buffer's, else the first.
fn default_folder(app: &App, script: &ScriptRow, folders: &[(String, PathBuf)]) -> usize {
    let preferred = script.owner.clone().or_else(|| {
        app.buffers
            .get(app.active_buffer)
            .and_then(|b| b.path.as_deref())
            .and_then(|p| app.workspace.folder_for_path(p))
            .map(Path::to_path_buf)
    });
    preferred
        .and_then(|p| folders.iter().position(|(_, f)| *f == p))
        .unwrap_or(0)
}

/// Picker `Enter`: read the script's inputs and show the form.
fn open_form(app: &mut App, script: ScriptRow) {
    match gaviero_dsl::inspect_file(&script.path) {
        Ok(inspection) => {
            let folders = workspace_folders(app);
            let selected = default_folder(app, &script, &folders);
            let profiles =
                ProfileCatalog::scan(&app.workspace, &ScriptCatalog::global_scripts_dir())
                    .names();
            let mut form =
                SwarmForm::new(script, inspection, folders, selected).with_profiles(profiles);
            if let Some(previous) = app.swarm_dashboard.last_forms.get(&form.script.path) {
                form.restore_from(previous);
            }
            app.swarm_dashboard.form = Some(form);
            app.swarm_dashboard.view = SwarmView::Form;
            reload_profile_info(app);
            refresh_form_warnings(app);
        }
        Err(report) => {
            app.swarm_dashboard.picker.error =
                Some(format!("{}: {}", script.name, report_text(&report)));
        }
    }
}

/// A path typed in the filter, resolved against the active folder.
fn script_from_typed_path(app: &App, typed: &str) -> Option<ScriptRow> {
    let typed = typed.trim().strip_prefix('@').unwrap_or(typed.trim());
    if !typed.ends_with(".gaviero") {
        return None;
    }
    let folders = workspace_folders(app);
    let candidate = Path::new(typed);
    let path = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        folders
            .iter()
            .map(|(_, folder)| folder.join(candidate))
            .find(|p| p.is_file())?
    };
    if !path.is_file() {
        return None;
    }
    let name = path.file_name()?.to_string_lossy().to_string();
    let owner = app.workspace.folder_for_path(&path).map(Path::to_path_buf);
    Some(ScriptRow {
        name,
        source: "path".to_string(),
        description: None,
        path,
        owner,
    })
}

/// A picker row for a script known only by its path (a run from History).
/// Named as the catalog names it: its folder, or the file for a loose script.
fn script_row_from_path(
    workspace: &gaviero_core::workspace::Workspace,
    path: &Path,
) -> Option<ScriptRow> {
    if !path.is_file() {
        return None;
    }
    let stem = path.file_stem()?.to_string_lossy().to_string();
    let in_own_folder = path
        .parent()
        .and_then(|dir| dir.file_name())
        .is_some_and(|dir| dir.to_string_lossy() == stem);
    let name = if in_own_folder {
        stem
    } else {
        path.file_name()?.to_string_lossy().to_string()
    };
    Some(ScriptRow {
        name,
        source: "history".to_string(),
        description: None,
        path: path.to_path_buf(),
        owner: workspace.folder_for_path(path).map(Path::to_path_buf),
    })
}

/// What the user should know before starting: writes land in this checkout.
fn refresh_form_warnings(app: &mut App) {
    let chat_turn_running = app
        .chat_state
        .conversations
        .iter()
        .any(|c| c.is_streaming || c.has_running_background_agents());
    let Some(form) = app.swarm_dashboard.form.as_mut() else {
        return;
    };
    let mut warnings = Vec::new();
    if form.execution_mode() == ExecutionMode::Repo {
        let root = &form.folders[form.selected_folder()].1;
        if let Ok(repo) = gaviero_core::git::GitRepo::open(root)
            && let Ok(status) = repo.file_status()
        {
            let changed = status
                .iter()
                .filter(|e| !matches!(e.status, gaviero_core::git::FileStatus::Untracked))
                .count();
            if changed > 0 {
                warnings.push(format!(
                    "{changed} uncommitted change(s) here. The run writes to this checkout."
                ));
            }
        }
    }
    if chat_turn_running {
        warnings.push("A chat turn is running: its review will include this run's edits.".into());
    }
    form.warnings = warnings;
}

/// A DSL diagnostic with its source span, not just its one-line summary.
fn report_text(report: &impl std::fmt::Debug) -> String {
    strip_ansi(&format!("{report:?}"))
}

// ── Launch ──────────────────────────────────────────────────────

/// Form `Run`: compile with the entered values and start the run. Any problem
/// stays on the form; nothing has run yet.
fn launch(app: &mut App) {
    match prepare_and_start(app) {
        Ok(()) => {}
        Err(message) => {
            if let Some(form) = app.swarm_dashboard.form.as_mut() {
                form.error = Some(message);
            }
        }
    }
}

fn prepare_and_start(app: &mut App) -> Result<(), String> {
    let form = app
        .swarm_dashboard
        .form
        .as_mut()
        .ok_or_else(|| "no script selected".to_string())?;
    form.error = None;
    let mut values = form.collect()?;
    let named_roots = super::side_panel::completion_named_roots(&app.workspace);
    if let Err((name, message)) =
        locate_path_vars(&mut values, &form.inspection, &named_roots)
    {
        form.focus_field(&name);
        return Err(message);
    }
    let script = form.script.clone();
    let execution_mode = form.execution_mode();

    // `$skill` is expanded once, here; the record keeps the result, so a
    // continued run compiles the same prompt whatever the catalog holds then.
    let mut skill_notes = Vec::new();
    let prompt = values.prompt.as_deref().map(|prompt| {
        let repo = gaviero_core::memory::scope::hash_path(&values.root);
        let (expanded, notes) = expand_prompt_skills(prompt, &app.skill_catalog, &repo);
        skill_notes = notes;
        expanded
    });
    let label = match &values.workflow {
        Some(workflow) if workflow != &script.name => format!("{} / {workflow}", script.name),
        _ => script.name.clone(),
    };
    let inputs = RunInputs {
        form_root: values.root,
        workflow: values.workflow,
        profile: values.profile,
        prompt,
        vars: values.vars,
        params: values.params,
        agent_tiers: values.agent_tiers,
        tier_overrides: values
            .tier_overrides
            .into_iter()
            .map(|o| RunTierOverride {
                tier: o.tier,
                client: o.client,
                effort: o.effort,
            })
            .collect(),
    };
    let prepared = prepare_run(app, &script.path, label, execution_mode, &inputs, skill_notes)?;

    let history = history_for(app, &prepared.root);
    history.prune(KEEP_RUNS.saturating_sub(1));
    let mut record = SwarmRunRecord::new(
        RunHistory::new_run_id(),
        script.path.clone(),
        prepared.label.clone(),
        prepared.root.clone(),
        prepared.plan.hash(),
        inputs,
    );
    record.harness = Some(HarnessStamp::collect(crate::BUILD, &prepared.root, &[]));
    start_run(app, prepared, RunRecordState::new(history, record), None);
    Ok(())
}

/// A compiled run, ready to start.
struct PreparedRun {
    label: String,
    root: PathBuf,
    plan: gaviero_core::swarm::plan::CompiledPlan,
    config: pipeline::SwarmConfig,
    planned: Vec<PlannedAgent>,
    notes: Vec<String>,
}

/// Compile `script` with `inputs` and set up its run, as `gaviero-cli
/// --script` does. `inputs` are final: skills already expanded, file vars
/// already located. Nothing runs yet.
fn prepare_run(
    app: &App,
    script: &Path,
    label: String,
    execution_mode: ExecutionMode,
    inputs: &RunInputs,
    extra_notes: Vec<String>,
) -> Result<PreparedRun, String> {
    let anchor = script_run::anchor_script_run(
        &inputs.form_root,
        &inputs.form_root,
        None,
        true,
        execution_mode,
        inputs.vars.clone(),
    )
    .map_err(|e| format!("{e:#}"))?;
    let root = std::fs::canonicalize(&anchor.root)
        .map_err(|e| format!("resolving {}: {e}", anchor.root.display()))?;
    let mut notes = anchor.notes;
    let mut vars = anchor.vars;
    notes.extend(
        script_run::materialize_external_vars(&root, &mut vars).map_err(|e| format!("{e:#}"))?,
    );
    let worktree_context_paths = script_run::worktree_context_paths(&root, &root, &vars, None);

    let profile = ProfileCatalog::scan(&app.workspace, &ScriptCatalog::global_scripts_dir())
        .select(
            inputs.profile.as_deref(),
            Some(&gaviero_core::memory::scope::hash_path(&root)),
            &root,
        )?;
    if let Some(profile) = &profile {
        notes.push(format!("Profile: {}", profile.name));
    }
    notes.extend(extra_notes);

    let tier_overrides: Vec<gaviero_dsl::TierOverride> = inputs
        .tier_overrides
        .iter()
        .map(|o| gaviero_dsl::TierOverride {
            tier: o.tier.clone(),
            client: o.client.clone(),
            effort: o.effort.clone(),
        })
        .collect();
    for (agent, tier) in &inputs.agent_tiers {
        notes.push(format!("Agent {agent} runs on tier {tier}"));
    }
    for o in &tier_overrides {
        notes.push(match (&o.client, &o.effort) {
            (Some(client), Some(effort)) => {
                format!("Tier {} runs on client {client} at effort {effort}", o.tier)
            }
            (Some(client), None) => format!("Tier {} runs on client {client}", o.tier),
            (None, Some(effort)) => format!("Tier {} runs at effort {effort}", o.tier),
            (None, None) => continue,
        });
    }
    let plan = gaviero_dsl::compile_file_with_models(
        script,
        profile.as_ref(),
        &tier_overrides,
        inputs.workflow.as_deref(),
        inputs.prompt.as_deref(),
        &vars,
        &inputs.agent_tiers,
        &inputs.params,
    )
    .map_err(|report| report_text(&report))?;

    let workspace = &app.workspace;
    let model = workspace
        .resolve_setting(S::AGENT_MODEL, Some(&root))
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| "claude:sonnet".to_string());
    let ollama_base_url = workspace
        .resolve_setting(S::AGENT_OLLAMA_BASE_URL, Some(&root))
        .as_str()
        .map(str::to_string);
    pipeline::preflight_plan_models(&plan, &model, ollama_base_url.as_deref())
        .map_err(|e| format!("{e:#}"))?;

    let mcp_config = mcp_config_for_run(app, &root, &vars);
    gaviero_core::mcp::validate_codex_trust_for_extras(&mcp_config, &plan, &model)
        .map_err(|e| format!("{e:#}"))?;

    let planned = planned_agents(&plan)?;
    let config = swarm_config(
        app,
        &plan,
        root.clone(),
        model,
        ollama_base_url,
        mcp_config,
        worktree_context_paths,
        &label,
    );
    Ok(PreparedRun {
        label,
        root,
        plan,
        config,
        planned,
        notes,
    })
}

/// Where a run's record is kept: the workspace folder it ran in, else its root.
fn history_for(app: &App, root: &Path) -> RunHistory {
    let folder = app.workspace.folder_for_path(root).unwrap_or(root);
    RunHistory::for_folder(folder)
}

/// Show the run, save its record and start it. `initial_state` continues a
/// run from its checkpoint: the agents it completed are not run again.
fn start_run(
    app: &mut App,
    prepared: PreparedRun,
    mut state: RunRecordState,
    initial_state: Option<ExecutionState>,
) {
    let PreparedRun {
        label,
        root,
        plan,
        config,
        planned,
        notes,
    } = prepared;
    let memory = app.memory.clone();
    let run = app.swarm_dashboard.begin_run(label, root, planned, notes);

    if let Some(checkpoint) = &initial_state {
        let earlier: Vec<RunAgentRecord> = state.record.agents.clone();
        let mut done: Vec<&String> = checkpoint
            .node_states
            .iter()
            .filter(|(_, node)| node.status == NodeStatus::Completed)
            .map(|(id, _)| id)
            .collect();
        done.sort();
        for id in done {
            let detail = earlier
                .iter()
                .find(|a| &a.id == id)
                .map(|a| a.detail.clone())
                .filter(|d| !d.is_empty())
                .unwrap_or_else(|| "done in an earlier pass".to_string());
            let activity = load_activity(&state.history, &state.record.id, id);
            app.swarm_dashboard.seed_completed(id, detail, activity);
        }
    }

    state.record.outcome = RunOutcome::Running;
    state.record.ended_at = None;
    state.record.agents = app.swarm_dashboard.record_agents();
    if let Err(e) = state.history.save(&state.record) {
        tracing::warn!("swarm run record not saved: {e:#}");
        app.swarm_dashboard.status_message.push_str(&format!(
            "\nThis run is not recorded in History: {e:#}"
        ));
    }
    app.swarm_dashboard.record = Some(state);

    let tx = app.event_tx.clone();
    let task = tokio::spawn({
        let tx = tx.clone();
        async move {
            let observer = TuiSwarmObserver {
                tx: tx.clone(),
                run,
            };
            let agent_tx = tx.clone();
            let make_observer =
                move |agent: &str| -> Box<dyn gaviero_core::observer::AcpObserver> {
                    Box::new(TuiSwarmAgentObserver {
                        tx: agent_tx.clone(),
                        run,
                        agent: agent.to_string(),
                    })
                };
            let update = match pipeline::execute(
                &plan,
                &config,
                initial_state,
                memory,
                &observer,
                make_observer,
            )
            .await
            {
                Ok(result) => SwarmUpdate::Completed(Box::new(result)),
                Err(e) => SwarmUpdate::Failed(format!("{e:#}")),
            };
            let _ = tx.send(Event::Swarm { run, update });
        }
    });
    app.swarm_dashboard.abort = Some(task.abort_handle());
    tokio::spawn(async move {
        if let Err(e) = task.await {
            let update = if e.is_cancelled() {
                SwarmUpdate::Stopped
            } else {
                SwarmUpdate::Failed(format!("the run crashed: {e}"))
            };
            let _ = tx.send(Event::Swarm { run, update });
        }
    });
}

// ── Run history ─────────────────────────────────────────────────

/// Every run update goes through here: the panel shows it, and the run's
/// record is saved whenever an agent changes state and when the run ends,
/// so a run cut short (editor closed, machine asleep) is still in History.
pub(super) fn apply_update(app: &mut App, run: u64, update: SwarmUpdate) {
    let current = run == app.swarm_dashboard.run_id;
    let end = match &update {
        SwarmUpdate::Completed(result) if result.success => Some(RunOutcome::Completed),
        SwarmUpdate::Completed(_) => Some(RunOutcome::CompletedWithFailures),
        SwarmUpdate::Failed(_) => Some(RunOutcome::Failed),
        SwarmUpdate::Stopped => Some(RunOutcome::Stopped),
        _ => None,
    };
    let progress = end.is_some() || matches!(update, SwarmUpdate::Agent { .. });
    let reverted = matches!(update, SwarmUpdate::Reverted(Ok(())));
    app.swarm_dashboard.apply(run, update);
    if current && progress && !app.swarm_dashboard.viewing_history {
        save_progress(&mut app.swarm_dashboard, end);
    }
    // An undone run's checkpoint no longer describes the tree: continuing it
    // would skip agents whose work is gone.
    if current
        && reverted
        && let Some(state) = app.swarm_dashboard.record.as_mut()
    {
        state.record.reverted = true;
        state.resumable = false;
        if let Err(e) = state.history.save(&state.record) {
            tracing::warn!("swarm run record not saved: {e:#}");
        }
    }
}

fn save_progress(
    dash: &mut crate::panels::swarm_dashboard::SwarmDashboardState,
    end: Option<RunOutcome>,
) {
    let agents = dash.record_agents();
    let cost = dash.estimated_cost_usd;
    let message = dash.status_message.clone();
    let Some(state) = dash.record.as_mut() else {
        return;
    };
    state.record.agents = agents;
    state.record.cost_usd = cost;
    // Output is saved as it changes, so an interrupted run keeps it too.
    for agent in &dash.agents {
        if agent.activity.is_empty()
            || state.saved_revisions.get(&agent.id) == Some(&agent.revision())
        {
            continue;
        }
        let json = match serde_json::to_string(&agent.activity) {
            Ok(json) => json,
            Err(e) => {
                tracing::warn!("swarm output of {} not saved: {e}", agent.id);
                continue;
            }
        };
        match state.history.write_agent_log(&state.record.id, &agent.id, &json) {
            Ok(()) => {
                state.saved_revisions.insert(agent.id.clone(), agent.revision());
            }
            Err(e) => tracing::warn!("swarm output of {} not saved: {e:#}", agent.id),
        }
    }
    if let Some(outcome) = end {
        state.record.outcome = outcome;
        state.record.ended_at = Some(chrono::Utc::now().timestamp());
        state.record.message = message;
    }
    if let Err(e) = state.history.save(&state.record) {
        tracing::warn!("swarm run record not saved: {e:#}");
    }
    if end.is_some() {
        state.resumable = resume_checkpoint(&state.record, &state.history.list()).is_some();
    }
}

/// An agent's saved output; empty when there is none or it does not parse.
fn load_activity(history: &RunHistory, run_id: &str, agent: &str) -> Vec<ActivityLine> {
    history
        .read_agent_log(run_id, agent)
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default()
}

/// Reload History: the runs of every workspace folder, newest first.
pub(super) fn refresh_history(app: &mut App) {
    let dash = &app.swarm_dashboard;
    let live = dash
        .record
        .as_ref()
        .filter(|_| dash.running)
        .map(|state| state.record.id.clone());
    let mut folders: Vec<PathBuf> = workspace_folders(app).into_iter().map(|(_, p)| p).collect();
    folders.dedup();
    let mut rows = Vec::new();
    for folder in folders {
        let history = RunHistory::for_folder(&folder);
        let records = history.list();
        for record in &records {
            let is_live = live.as_ref() == Some(&record.id);
            rows.push(HistoryRow {
                history: history.clone(),
                record: record.clone(),
                resumable: !is_live && resume_checkpoint(record, &records).is_some(),
                interrupted: !is_live && record.outcome == RunOutcome::Running,
            });
        }
    }
    rows.sort_by(|a, b| {
        b.record
            .started_at
            .cmp(&a.record.started_at)
            .then_with(|| b.record.id.cmp(&a.record.id))
    });
    let list = &mut app.swarm_dashboard.history;
    list.rows = rows;
    list.scroll.selected = list.scroll.selected.min(list.rows.len().saturating_sub(1));
}

fn open_history(app: &mut App) {
    app.swarm_dashboard.view = SwarmView::History;
    refresh_history(app);
}

/// History `Enter`: show the run as it ended. The live run is shown live.
fn open_history_row(app: &mut App) {
    let Some(row) = app.swarm_dashboard.history.selected().cloned() else {
        return;
    };
    let dash = &mut app.swarm_dashboard;
    let is_live = dash.running
        && dash
            .record
            .as_ref()
            .is_some_and(|state| state.record.id == row.record.id);
    if is_live {
        dash.view = SwarmView::Run;
        return;
    }
    let activity = row
        .record
        .agents
        .iter()
        .map(|a| (a.id.clone(), load_activity(&row.history, &row.record.id, &a.id)))
        .collect();
    dash.show_record(row, activity);
}

/// `c` twice: continue the run on screen from its checkpoint, running only
/// the agents it did not complete, with the inputs it was started with.
/// Refused when the script's agents (ids and descriptions) changed since.
fn continue_run(app: &mut App) {
    let dash = &mut app.swarm_dashboard;
    if !dash.can_continue() {
        return;
    }
    let Some(state) = dash.record.as_ref() else {
        return;
    };
    let history = state.history.clone();
    let mut record = state.record.clone();
    let Some(checkpoint) = resume_checkpoint(&record, &history.list()) else {
        if let Some(state) = dash.record.as_mut() {
            state.resumable = false;
        }
        dash.status_message =
            "This run can no longer be continued: its checkpoint is gone or a later run of \
             the same script replaced it."
                .to_string();
        return;
    };
    let execution_mode = match gaviero_dsl::inspect_file(&record.script_path) {
        Ok(inspection) => record
            .inputs
            .workflow
            .as_deref()
            .and_then(|name| inspection.workflows.iter().find(|w| w.name == name))
            .map_or(inspection.default_execution, |w| w.execution),
        Err(report) => {
            dash.status_message = format!(
                "Cannot continue: {}: {}",
                record.script_path.display(),
                report_text(&report)
            );
            return;
        }
    };
    let done = checkpoint
        .node_states
        .values()
        .filter(|n| n.status == NodeStatus::Completed)
        .count();
    let note = format!(
        "Continuing: {done} of {} agents already done.",
        checkpoint.node_states.len()
    );
    let prepared = match prepare_run(
        app,
        &record.script_path,
        record.script_label.clone(),
        execution_mode,
        &record.inputs,
        vec![note],
    ) {
        Ok(prepared) => prepared,
        Err(message) => {
            app.swarm_dashboard.status_message = format!("Cannot continue: {message}");
            return;
        }
    };
    // The checkpoint is keyed by the plan's agents (ids and descriptions,
    // `CompiledPlan::hash`). An edit that keeps them — a reworded prompt —
    // is continued with the edited script.
    if prepared.plan.hash() != record.plan_hash {
        app.swarm_dashboard.status_message = "Cannot continue: the script's agents changed \
             since this run, so its checkpoint no longer matches them. Run it again from the form."
            .to_string();
        return;
    }
    record.resumes += 1;
    record.harness = Some(HarnessStamp::collect(crate::BUILD, &prepared.root, &[]));
    let script_path = record.script_path.clone();
    start_run(app, prepared, RunRecordState::new(history, record), Some(checkpoint));
    app.swarm_dashboard.last_script = Some(script_path);
}

/// Turn each `file` and `dir` var into the path agents should see. Values
/// come from the same list as `@` in chat, so in a multi-folder workspace they
/// can start with a folder label. On a missing file, returns the var and the
/// message.
fn locate_path_vars(
    values: &mut FormValues,
    inspection: &gaviero_dsl::ScriptInspection,
    named_roots: &[(String, PathBuf)],
) -> Result<(), (String, String)> {
    let (files, dirs) = (inspection.file_var_names(), inspection.dir_var_names());
    let root = values.root.clone();
    for (name, value) in values.vars.iter_mut() {
        let is_dir = dirs.contains(name);
        if !is_dir && !files.contains(name) {
            continue;
        }
        let typed = super::side_panel::expand_tilde(value.trim().trim_start_matches('@'));
        if is_dir {
            // Only undoes what completion inserted. A folder that is not
            // there is the script's business, like any other string.
            let lookup = match typed.trim_end_matches(['/', '\\']) {
                "" => typed.as_str(),
                trimmed => trimmed,
            };
            if root.join(lookup).is_dir() {
                *value = lookup.to_string();
            } else if let Some(host) =
                super::side_panel::resolve_named_path(lookup, named_roots, Path::is_dir)
            {
                *value = script_run::path_spec_for_worktree(&root, &host);
            }
            continue;
        }
        let direct = root.join(&typed);
        let host = if direct.is_file() {
            Some(direct)
        } else {
            super::side_panel::resolve_named_path(&typed, named_roots, Path::is_file)
        };
        let Some(host) = host else {
            return Err((name.clone(), format!("{name}: file not found: {typed}")));
        };
        *value = script_run::path_spec_for_worktree(&root, &host);
    }
    Ok(())
}

/// Resolve `$skill` in the prompt as chat does when it sends: the invocation
/// leaves the text and the skill's instructions follow it. The pipeline only
/// attaches skills by path, so a literal `$name` would do nothing there.
/// Returns the prompt and a note per invocation that names no skill.
fn expand_prompt_skills(
    prompt: &str,
    catalog: &gaviero_core::skills::SkillCatalog,
    repo: &str,
) -> (String, Vec<String>) {
    let (text, resolved, warnings) =
        crate::panels::agent_chat::parse_skill_invocations(prompt, catalog, Some(repo));
    let selections: Vec<gaviero_core::context_planner::SkillSelection> = resolved
        .into_iter()
        .map(|skill| gaviero_core::context_planner::SkillSelection {
            name: skill.name,
            scope_level: skill.scope_level,
            rendered_body: skill.rendered_body,
            folder: skill.folder,
        })
        .collect();
    let expanded = match gaviero_core::swarm::backend::shared::render_skill_block(&selections) {
        Some(block) => format!("{text}\n\n{block}"),
        None => text,
    };
    let notes = warnings
        .into_iter()
        .map(|w| format!("Skill warning ({}): {}", w.name, w.message))
        .collect();
    (expanded, notes)
}

fn planned_agents(
    plan: &gaviero_core::swarm::plan::CompiledPlan,
) -> Result<Vec<PlannedAgent>, String> {
    let ordered = plan.work_units_ordered().map_err(|e| format!("{e:#}"))?;
    Ok(ordered
        .iter()
        .chain(plan.loop_judge_units.iter())
        .map(|unit| PlannedAgent {
            id: unit.id.clone(),
            tier: unit.tier.clone(),
            model: unit.model.clone(),
        })
        .collect())
}

/// Agents reach this TUI's MCP server, which serves the first folder's
/// endpoint whichever folder the run is in.
fn mcp_config_for_run(
    app: &App,
    root: &Path,
    vars: &[(String, String)],
) -> gaviero_core::mcp::McpConfigSynth {
    use gaviero_core::mcp::{McpConfigOverrides, McpEndpoint, TrustConsent};

    let server_root = app
        .workspace
        .roots()
        .first()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| root.to_path_buf());
    let codex_trust = match app
        .workspace
        .resolve_setting(S::MCP_GAVIERO_CODEX_TRUST, Some(root))
        .as_str()
        .unwrap_or("unknown")
    {
        "granted" | "trusted" => TrustConsent::Granted,
        "denied" | "untrusted" => TrustConsent::Denied,
        _ => TrustConsent::Unknown,
    };
    let overrides = McpConfigOverrides {
        codex_trust: Some(codex_trust),
        extra_urls: script_run::mcp_urls_from_script_vars(vars),
        ..Default::default()
    };
    gaviero_core::mcp::resolve_mcp_config_synth(
        &app.workspace,
        root,
        McpEndpoint::for_workspace(&server_root),
        &overrides,
    )
}

/// The same configuration `gaviero-cli --script` builds, from this session.
fn swarm_config(
    app: &App,
    plan: &gaviero_core::swarm::plan::CompiledPlan,
    root: PathBuf,
    model: String,
    ollama_base_url: Option<String>,
    mcp_config: gaviero_core::mcp::McpConfigSynth,
    worktree_context_paths: Vec<String>,
    writer_label: &str,
) -> pipeline::SwarmConfig {
    let workspace = &app.workspace;
    let write_namespace = workspace.resolve_namespace(Some(&root));
    let mut read_namespaces = workspace.resolve_read_namespaces(Some(&root));
    if !read_namespaces.contains(&write_namespace) {
        read_namespaces.insert(0, write_namespace.clone());
    }
    let max_parallel = plan.max_parallel.unwrap_or(1);
    let (swarm_extra_tools, _) = workspace.resolve_agent_tools(Some(&root));
    let extract_agent_findings = app.memory_writer.is_some()
        && workspace
            .resolve_setting(S::MEMORY_EXTRACTOR_ENABLED, Some(&root))
            .as_bool()
            .unwrap_or(true);

    // A document run anchored inside a folder is not itself a folder: its
    // memory belongs to the owner, and it must not share the owner's graph,
    // since a build deletes every file it did not scan.
    let owner = workspace.folder_for_path(&root).map(Path::to_path_buf);
    let graph_db_path = owner
        .as_deref()
        .filter(|folder| std::fs::canonicalize(folder).ok().as_deref() != Some(root.as_path()))
        .map(|folder| {
            folder
                .join(".gaviero")
                .join("graphs")
                .join(gaviero_core::memory::hash_path(&root))
                .join("code_graph.db")
        });

    pipeline::SwarmConfig {
        execution_mode: plan.execution_mode,
        max_parallel,
        use_worktrees: plan.execution_mode == ExecutionMode::Repo && max_parallel > 1,
        model,
        ollama_base_url,
        read_namespaces,
        write_namespace,
        context_files: vec![],
        worktree_context_paths,
        excludes: vec![],
        memory_writer: app.memory_writer.clone(),
        mcp_config: Some(mcp_config),
        specificity: workspace.resolve_specificity_config(Some(&root)),
        swarm_extra_tools,
        tool_policy: Some(
            gaviero_core::agent_session::tool_agent::policy::ToolPolicy::from_workspace(
                workspace,
                Some(&root),
            ),
        ),
        exposed_tools: Some(gaviero_core::mcp::resolve_exposed_tools(
            workspace,
            Some(&root),
        )),
        extract_agent_findings,
        resume_from_artifacts: true,
        knowledge_invalidation: None,
        run_timeout_secs: 0,
        chat_injection: workspace.resolve_chat_injection_config(Some(&root)),
        skills_emit: gaviero_core::skills::emit::EmitSettings::from_workspace(
            workspace,
            Some(&root),
        ),
        skill_catalog: Some(Arc::clone(&app.skill_catalog)),
        memory_root: owner,
        graph_db_path,
        // Write claims: the run and each agent publish what they write, so
        // chat turn reviews (this TUI's and others') leave those files out.
        claims: app.claims_journal.clone().map(|journal| {
            gaviero_core::write_claims::SwarmClaimConfig {
                journal,
                label: format!("SWARM '{writer_label}'"),
                consume: workspace
                    .resolve_setting(S::TURN_REVIEW_ATTRIBUTION, Some(&root))
                    .as_bool()
                    .unwrap_or(true),
                trace: workspace.trace_writes(Some(&root)),
            }
        }),
        workspace_root: root,
    }
}

// ── Input ───────────────────────────────────────────────────────

pub(super) fn handle_action(app: &mut App, action: Action) {
    match app.swarm_dashboard.view {
        SwarmView::Picker => handle_picker(app, action),
        SwarmView::History => handle_history(app, action),
        SwarmView::Form => handle_form(app, action),
        SwarmView::Run => handle_run(app, action),
    }
}

fn handle_history(app: &mut App, action: Action) {
    let list = &mut app.swarm_dashboard.history;
    let count = list.rows.len();
    match action {
        Action::CursorUp | Action::InsertChar('k') => list.scroll.move_up(),
        Action::CursorDown | Action::InsertChar('j') => list.scroll.move_down(count),
        Action::PageUp => {
            for _ in 0..10 {
                list.scroll.move_up();
            }
        }
        Action::PageDown => {
            for _ in 0..10 {
                list.scroll.move_down(count);
            }
        }
        Action::Enter => open_history_row(app),
        Action::Tab => {
            app.swarm_dashboard.view = SwarmView::Picker;
            refresh_picker(app);
        }
        _ => {}
    }
}

/// `Esc` steps back one level. Returns whether it did anything.
pub(super) fn handle_escape(app: &mut App) -> bool {
    let dash = &mut app.swarm_dashboard;
    match dash.view {
        SwarmView::Form => {
            // Closing the popup must not throw away what was typed.
            if let Some(prompt) = dash.form.as_mut().and_then(|f| f.focused_prompt())
                && prompt.autocomplete.is_open()
            {
                prompt.autocomplete.reset();
                return true;
            }
            if let Some(form) = dash.form.as_mut()
                && form.completion.is_open()
            {
                form.completion.reset();
                return true;
            }
            dash.form = None;
            dash.view = SwarmView::Picker;
            refresh_picker(app);
            true
        }
        SwarmView::Picker if dash.has_run() => {
            dash.view = SwarmView::Run;
            true
        }
        SwarmView::Picker => false,
        SwarmView::History => {
            dash.view = SwarmView::Picker;
            refresh_picker(app);
            true
        }
        SwarmView::Run => {
            if dash.diff_agent.is_some() {
                dash.diff_agent = None;
                true
            } else if dash.pending_stop_confirm
                || dash.pending_undo_confirm
                || dash.pending_continue_confirm
            {
                dash.pending_stop_confirm = false;
                dash.pending_undo_confirm = false;
                dash.pending_continue_confirm = false;
                true
            } else if dash.output_maximized {
                dash.output_maximized = false;
                true
            } else if !dash.running && dash.viewing_history {
                open_history(app);
                true
            } else if !dash.running {
                dash.view = SwarmView::Picker;
                refresh_picker(app);
                true
            } else {
                false
            }
        }
    }
}

/// Text typed or pasted while the picker or a form field has the keyboard.
pub(super) fn handle_paste(app: &mut App, text: &str) {
    let dash = &mut app.swarm_dashboard;
    match dash.view {
        SwarmView::Picker => {
            dash.picker.filter.insert_str(text.trim());
            dash.picker.filter_changed();
        }
        SwarmView::Form => {
            if let Some(form) = dash.form.as_mut() {
                if let Some(prompt) = form.focused_prompt() {
                    prompt.insert_str(text);
                    refresh_prompt_autocomplete(app);
                } else if form.on_list() {
                    form.paste_into_list(text);
                    refresh_field_completion(app);
                } else if let Some(input) = form.focused_input() {
                    input.insert_str(&text.replace(['\r', '\n'], " "));
                    refresh_field_completion(app);
                }
            }
        }
        SwarmView::History | SwarmView::Run => {}
    }
}

/// Apply a text-editing action. Returns false if it was not one.
fn edit_input(input: &mut TextInput, action: &Action) -> bool {
    match action {
        Action::InsertChar(ch) => input.insert_char(*ch),
        Action::Backspace => input.backspace(),
        Action::Delete => input.delete(),
        Action::DeleteWordBack => input.delete_word_back(),
        Action::CursorLeft => input.move_left(),
        Action::CursorRight => input.move_right(),
        Action::WordLeft => input.move_word_left(),
        Action::WordRight => input.move_word_right(),
        Action::Home => input.move_home(),
        Action::End => input.move_end(),
        Action::Undo => input.undo(),
        Action::Redo => input.redo(),
        _ => return false,
    }
    true
}

fn handle_picker(app: &mut App, action: Action) {
    let visible = app.swarm_dashboard.picker.visible().len();
    match action {
        Action::Tab => open_history(app),
        Action::CursorUp => app.swarm_dashboard.picker.scroll.move_up(),
        Action::CursorDown => app.swarm_dashboard.picker.scroll.move_down(visible),
        Action::Enter => {
            let typed = app.swarm_dashboard.picker.filter.text.clone();
            let chosen = app
                .swarm_dashboard
                .picker
                .selected()
                .or_else(|| script_from_typed_path(app, &typed));
            match chosen {
                Some(script) => open_form(app, script),
                None if typed.trim().ends_with(".gaviero") => {
                    app.swarm_dashboard.picker.error = Some(format!("No such file: {typed}"));
                }
                None => {}
            }
        }
        other => {
            let picker = &mut app.swarm_dashboard.picker;
            let before = picker.filter.text.clone();
            edit_input(&mut picker.filter, &other);
            if picker.filter.text != before {
                picker.filter_changed();
            }
        }
    }
}

/// Fill the open popup, ranking skills for the folder the script will run in.
fn refresh_prompt_autocomplete(app: &mut App) {
    let open = app
        .swarm_dashboard
        .form
        .as_mut()
        .and_then(|f| f.focused_prompt())
        .filter(|p| p.autocomplete.active)
        .map(|p| (p.autocomplete.mode, p.autocomplete.query.clone()));
    let Some((mode, query)) = open else {
        return;
    };
    let wants_files = mode == AutocompleteMode::FileRef;
    if wants_files {
        completion::ensure_list(app, CompletionSource::WORKSPACE_FILES, &query);
    }
    let catalog = Arc::clone(&app.skill_catalog);
    let Some(form) = app.swarm_dashboard.form.as_mut() else {
        return;
    };
    let repo = gaviero_core::memory::scope::hash_path(&form.folders[form.selected_folder()].1);
    let Some(prompt) = form.focused_prompt() else {
        return;
    };
    if wants_files {
        prompt_input::set_file_matches(&mut prompt.autocomplete, app.completion_list.paths());
    } else {
        prompt_input::set_skill_matches(&mut prompt.autocomplete, &catalog, Some(&repo));
    }
}

/// The tiers a run would have right now: the ones the profile the form
/// resolves to binds. Only the profile defines tiers; the script merely names
/// them, so a name the profile lacks would not compile and is not offered.
fn active_tiers(app: &App) -> Vec<String> {
    app.swarm_dashboard
        .form
        .as_ref()
        .and_then(|form| form.profile_info.as_ref())
        .map(|info| info.tier_names())
        .unwrap_or_default()
}

/// Read the profile the form's Folder and Profile choices resolve to, for its
/// agent and tier rows. A profile that cannot be read shows no rows; the run
/// reports the problem when it compiles.
fn reload_profile_info(app: &mut App) {
    let Some(form) = app.swarm_dashboard.form.as_ref() else {
        return;
    };
    let root = form.folders[form.selected_folder()].1.clone();
    let canonical = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
    let repo = gaviero_core::memory::scope::hash_path(&canonical);
    let info = ProfileCatalog::scan(&app.workspace, &ScriptCatalog::global_scripts_dir())
        .select(form.selected_profile().as_deref(), Some(&repo), &root)
        .ok()
        .flatten()
        .and_then(|profile| gaviero_dsl::inspect_profile(&profile.path).ok());
    if let Some(form) = app.swarm_dashboard.form.as_mut() {
        form.set_profile_info(info);
    }
}

/// Bring the focused field's popup up to date after its text changed.
fn refresh_field_completion(app: &mut App) {
    let Some(form) = app.swarm_dashboard.form.as_mut() else {
        return;
    };
    form.update_completion();
    if !form.completion.active {
        return;
    }
    let is_tier = form.completion.mode == AutocompleteMode::Tier;
    let wants_dir = form.focused_role() == Some(FieldRole::Dir);
    let query = form.completion.query.clone();
    if is_tier {
        let tiers = active_tiers(app);
        if let Some(form) = app.swarm_dashboard.form.as_mut() {
            prompt_input::set_tier_matches(&mut form.completion, &tiers);
        }
    } else {
        let matches = if wants_dir {
            super::side_panel::dir_completion_matches(app, &query)
        } else {
            super::side_panel::path_completion_matches(app, &query)
        };
        if let Some(form) = app.swarm_dashboard.form.as_mut() {
            form.completion.matches = matches;
        }
    }
}

fn paste_into_prompt(app: &mut App) {
    app.clear_windows_ctrl_v_pending();
    let text = app.get_clipboard();
    if text.is_empty() || super::editing::should_skip_duplicate_text_paste(app) {
        return;
    }
    if let Some(prompt) = app
        .swarm_dashboard
        .form
        .as_mut()
        .and_then(|f| f.focused_prompt())
    {
        prompt.insert_str(&text);
    }
    super::editing::note_text_paste(app);
    refresh_prompt_autocomplete(app);
}

fn copy_prompt_selection(app: &mut App) {
    let Some(prompt) = app
        .swarm_dashboard
        .form
        .as_mut()
        .and_then(|f| f.focused_prompt())
    else {
        return;
    };
    let selected = prompt.input.selected_text().map(str::to_owned);
    prompt.input.sel_anchor = None;
    if let Some(text) = selected {
        app.set_clipboard(&text);
    }
}

/// Keys for the focused prompt box, matching the chat's. Returns false for
/// what the form should handle: Up on the top row, Down on the bottom row,
/// and Tab or Enter with no popup open.
fn handle_prompt(app: &mut App, action: &Action) -> bool {
    match action {
        Action::Paste => {
            paste_into_prompt(app);
            return true;
        }
        Action::Copy => {
            copy_prompt_selection(app);
            return true;
        }
        _ => {}
    }

    let Some(form) = app.swarm_dashboard.form.as_mut() else {
        return false;
    };
    let Some(prompt) = form.focused_prompt() else {
        return false;
    };
    let popup_open = prompt.autocomplete.is_open();
    let mut refresh = false;
    match action {
        Action::Tab | Action::Enter if popup_open => prompt.accept_autocomplete(),
        Action::CursorUp if popup_open => prompt.autocomplete.select_previous(),
        Action::CursorDown if popup_open => prompt.autocomplete.select_next(),
        Action::PageUp if popup_open => prompt
            .autocomplete
            .move_selection(-(prompt_input::POPUP_ROWS as isize)),
        Action::PageDown if popup_open => prompt
            .autocomplete
            .move_selection(prompt_input::POPUP_ROWS as isize),
        Action::CursorUp => return prompt.cursor_up(),
        Action::CursorDown => return prompt.cursor_down(),
        Action::AltEnter => prompt.insert_char('\n'),
        Action::InsertChar(ch) => {
            prompt.insert_char(*ch);
            refresh = true;
        }
        Action::Backspace => {
            prompt.backspace();
            refresh = true;
        }
        Action::DeleteWordBack => {
            prompt.delete_word_back();
            refresh = true;
        }
        Action::Delete => prompt.input.delete(),
        Action::Undo => prompt.input.undo(),
        Action::Redo => prompt.input.redo(),
        Action::SelectAll => prompt.input.select_all(),
        Action::CursorLeft => prompt.input.move_left(),
        Action::CursorRight => prompt.input.move_right(),
        Action::WordLeft => prompt.input.move_word_left(),
        Action::WordRight => prompt.input.move_word_right(),
        Action::SelectLeft => prompt.input.select_left(),
        Action::SelectRight => prompt.input.select_right(),
        Action::SelectWordLeft => prompt.input.select_word_left(),
        Action::SelectWordRight => prompt.input.select_word_right(),
        Action::SelectUp => prompt.select_up(),
        Action::SelectDown => prompt.select_down(),
        Action::Home => prompt.input.move_home(),
        Action::End => prompt.input.move_end(),
        Action::PageUp => prompt.scroll_by(-10),
        Action::PageDown => prompt.scroll_by(10),
        _ => return false,
    }
    form.error = None;
    if refresh {
        refresh_prompt_autocomplete(app);
    }
    true
}

/// `Alt+Up/Down`: size the prompt box. Does nothing where there is no box.
pub(super) fn resize_prompt(app: &mut App, resize: fn(u16) -> u16) {
    let dash = &mut app.swarm_dashboard;
    if dash.view == SwarmView::Form
        && dash.form.as_mut().is_some_and(|f| f.prompt_mut().is_some())
    {
        dash.prompt_rows = resize(dash.prompt_rows);
    }
}

fn handle_form(app: &mut App, action: Action) {
    let Some(form) = app.swarm_dashboard.form.as_mut() else {
        return;
    };
    if form.focused_prompt().is_some() && handle_prompt(app, &action) {
        return;
    }
    let Some(form) = app.swarm_dashboard.form.as_mut() else {
        return;
    };
    if form.completion.is_open() {
        match action {
            Action::Tab | Action::Enter => {
                form.accept_completion();
                return;
            }
            Action::CursorUp => {
                form.completion.select_previous();
                return;
            }
            Action::CursorDown => {
                form.completion.select_next();
                return;
            }
            Action::PageUp => {
                form.completion.move_selection(-(prompt_input::POPUP_ROWS as isize));
                return;
            }
            Action::PageDown => {
                form.completion.move_selection(prompt_input::POPUP_ROWS as isize);
                return;
            }
            _ => {}
        }
    }
    if form.on_list() {
        match action {
            Action::AltEnter => {
                form.add_item_after_focused();
                return;
            }
            Action::Backspace | Action::Delete
                if form.remove_empty_focused_item(action == Action::Backspace) =>
            {
                return;
            }
            Action::InsertChar(_) => form.ensure_list_item(),
            _ => {}
        }
    }
    match action {
        Action::Tab | Action::CursorDown => form.focus_next(),
        Action::CursorUp => form.focus_previous(),
        Action::Enter if form.on_run_button() => launch(app),
        Action::Enter if form.open_choice_list() => {}
        Action::Enter => form.focus_next(),
        Action::CursorLeft | Action::CursorRight | Action::InsertChar(' ')
            if form.focused_input().is_none() =>
        {
            let delta = if action == Action::CursorLeft { -1 } else { 1 };
            let role = form.focused_role();
            form.cycle_focused_choice(delta);
            if matches!(role, Some(FieldRole::Folder | FieldRole::Profile)) {
                reload_profile_info(app);
            }
            refresh_form_warnings(app);
        }
        other => {
            form.error = None;
            if let Some(input) = form.focused_input() {
                edit_input(input, &other);
            }
            if matches!(
                other,
                Action::InsertChar(_) | Action::Backspace | Action::DeleteWordBack
            ) {
                refresh_field_completion(app);
            }
        }
    }
}

fn handle_run(app: &mut App, action: Action) {
    let dash = &mut app.swarm_dashboard;

    match action {
        Action::InsertChar('x') if dash.running => {
            if dash.pending_stop_confirm {
                dash.pending_stop_confirm = false;
                if let Some(abort) = &dash.abort {
                    abort.abort();
                    dash.phase = "stopping".to_string();
                }
            } else {
                dash.pending_stop_confirm = true;
            }
            return;
        }
        Action::InsertChar('n') if !dash.running => {
            dash.view = SwarmView::Picker;
            refresh_picker(app);
            return;
        }
        Action::InsertChar('d') if !dash.running => {
            show_selected_diff(app);
            return;
        }
        // Continuing starts paid agent work: like `x` and `u`, it asks first.
        Action::InsertChar('c') if dash.can_continue() => {
            if dash.pending_continue_confirm {
                dash.pending_continue_confirm = false;
                continue_run(app);
            } else {
                dash.pending_continue_confirm = true;
            }
            return;
        }
        Action::InsertChar('r') if !dash.running && dash.viewing_history => return,
        Action::InsertChar('u') if !dash.running && dash.viewing_history => {
            dash.status_message =
                "Undo is offered only right after a run, not for one opened from History."
                    .to_string();
            return;
        }
        Action::InsertChar('r') if !dash.running => {
            let script = dash.last_script.as_ref().and_then(|path| {
                dash.last_forms
                    .get(path)
                    .map(|form| form.script.clone())
                    // A run continued from History has no form this session.
                    .or_else(|| script_row_from_path(&app.workspace, path))
            });
            if let Some(script) = script {
                open_form(app, script);
            }
            return;
        }
        Action::InsertChar('u') if !dash.running => {
            undo_pressed(app);
            return;
        }
        Action::Enter => {
            dash.output_maximized = !dash.output_maximized;
            return;
        }
        Action::Tab => {
            dash.focus = match dash.focus {
                DashboardFocus::Table => DashboardFocus::Detail,
                DashboardFocus::Detail => DashboardFocus::Table,
            };
            return;
        }
        _ => {}
    }

    if let Some(diff) = dash.diff_agent.as_mut() {
        match action {
            Action::CursorUp | Action::InsertChar('k') => diff.scroll = diff.scroll.saturating_sub(1),
            Action::CursorDown | Action::InsertChar('j') => {
                diff.scroll = diff.scroll.saturating_add(1)
            }
            Action::PageUp => diff.scroll = diff.scroll.saturating_sub(10),
            Action::PageDown => diff.scroll = diff.scroll.saturating_add(10),
            _ => {}
        }
        return;
    }

    let target_output = dash.focus == DashboardFocus::Detail || dash.output_maximized;
    match action {
        Action::CursorUp | Action::InsertChar('k') if !target_output => {
            let index = dash.scroll.selected.saturating_sub(1);
            dash.select_by_user(index);
        }
        Action::CursorDown | Action::InsertChar('j') if !target_output => {
            let index = dash.scroll.selected + 1;
            dash.select_by_user(index);
        }
        Action::PageUp if !target_output => {
            let index = dash.scroll.selected.saturating_sub(10);
            dash.select_by_user(index);
        }
        Action::PageDown if !target_output => {
            let index = dash.scroll.selected + 10;
            dash.select_by_user(index);
        }
        Action::Home if !target_output => dash.select_by_user(0),
        Action::End if !target_output => dash.select_by_user(usize::MAX),
        Action::CursorUp | Action::InsertChar('k') => scroll_output(dash, -1),
        Action::CursorDown | Action::InsertChar('j') => scroll_output(dash, 1),
        Action::PageUp => scroll_output(dash, -10),
        Action::PageDown => scroll_output(dash, 10),
        Action::Home => {
            dash.detail_auto_scroll = false;
            dash.detail_scroll = 0;
        }
        Action::End | Action::InsertChar('f') => dash.detail_auto_scroll = true,
        _ => {}
    }
}

/// Move through the output. Reaching the end resumes following it.
pub(super) fn scroll_output(
    dash: &mut crate::panels::swarm_dashboard::SwarmDashboardState,
    delta: isize,
) {
    let total = dash.output_row_count();
    let viewport = dash.detail_rect.height as usize;
    let bottom = total.saturating_sub(viewport);
    let current = if dash.detail_auto_scroll {
        bottom
    } else {
        dash.detail_scroll.min(bottom)
    };
    let next = current.saturating_add_signed(delta).min(bottom);
    dash.detail_scroll = next;
    dash.detail_auto_scroll = next >= bottom;
}

fn show_selected_diff(app: &mut App) {
    let dash = &app.swarm_dashboard;
    let Some(agent) = dash.agents.get(dash.scroll.selected) else {
        return;
    };
    let agent_id = agent.id.clone();
    let Some(branch) = agent.branch.clone() else {
        app.swarm_dashboard.status_message =
            format!("No diff for {agent_id}: it ran without worktree isolation");
        return;
    };
    let pre_sha = dash
        .result
        .as_ref()
        .map(|r| r.pre_swarm_sha.clone())
        .unwrap_or_default();
    let Some(root) = dash.run_root.clone() else {
        return;
    };
    let diff = gaviero_core::git::diff_branch_vs_sha(&root, &pre_sha, &branch).unwrap_or_default();
    app.swarm_dashboard.show_diff(agent_id, diff);
}

fn undo_pressed(app: &mut App) {
    let dash = &mut app.swarm_dashboard;
    let undoable = dash
        .result
        .as_ref()
        .is_some_and(|r| !r.pre_swarm_sha.is_empty());
    if !undoable {
        dash.status_message = "Nothing to undo: this run made no merges.".to_string();
        return;
    }
    if !dash.pending_undo_confirm {
        dash.pending_undo_confirm = true;
        return;
    }
    dash.pending_undo_confirm = false;
    let (Some(result), Some(root)) = (dash.result.clone(), dash.run_root.clone()) else {
        return;
    };
    let run = dash.run_id;
    let tx = app.event_tx.clone();
    let turns = app.turn_capture.clone();
    let revert = move || {
        turns.host_change(|about_to_change| pipeline::revert_swarm(&root, &result, about_to_change))
    };
    tokio::task::spawn(async move {
        let outcome = tokio::task::spawn_blocking(revert)
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r.map_err(|e| format!("{e:#}")));
        let _ = tx.send(Event::Swarm {
            run,
            update: SwarmUpdate::Reverted(outcome),
        });
    });
}

/// Wheel over the panel: the output when the pointer is on it, else the list.
pub(super) fn scroll_wheel(app: &mut App, up: bool, col: u16, row: u16) {
    let delta = crate::theme::MOUSE_SCROLL_DELTA;
    let dash = &mut app.swarm_dashboard;
    match dash.view {
        SwarmView::Picker => {
            let visible = dash.picker.visible().len();
            if up {
                dash.picker.scroll.scroll_up(delta);
            } else {
                dash.picker.scroll.scroll_down(delta, visible);
            }
        }
        SwarmView::History => {
            let count = dash.history.rows.len();
            if up {
                dash.history.scroll.scroll_up(delta);
            } else {
                dash.history.scroll.scroll_down(delta, count);
            }
        }
        SwarmView::Form => {
            if let Some(form) = dash.form.as_mut()
                && form.completion.is_open()
            {
                let step = delta as isize;
                form.completion.move_selection(if up { -step } else { step });
                return;
            }
            if let Some(prompt) = dash.form.as_mut().and_then(|f| f.focused_prompt())
                && prompt.autocomplete.is_open()
            {
                let step = delta as isize;
                prompt.autocomplete.move_selection(if up { -step } else { step });
                return;
            }
            if let Some(prompt) = dash.form.as_mut().and_then(|f| f.prompt_mut())
                && prompt.area.is_some_and(|a| a.contains((col, row).into()))
            {
                let step = delta as i32;
                prompt.scroll_by(if up { -step } else { step });
            }
        }
        SwarmView::Run => {
            if dash.detail_rect.contains((col, row).into()) {
                scroll_output(dash, if up { -(delta as isize) } else { delta as isize });
            } else if up {
                dash.scroll.scroll_up(1);
            } else {
                let count = dash.agents.len();
                dash.scroll.scroll_down(1, count);
            }
        }
    }
}

/// Left click: pick a script or agent, or give the output pane the keyboard.
pub(super) fn click(app: &mut App, col: u16, row: u16) {
    let dash = &mut app.swarm_dashboard;
    match dash.view {
        SwarmView::Picker => {
            if let Some(index) = dash.picker.index_at(col, row) {
                dash.picker.scroll.selected = index;
            }
        }
        SwarmView::History => {
            if let Some(index) = dash.history.index_at(col, row) {
                dash.history.scroll.selected = index;
            }
        }
        SwarmView::Form => {
            if let Some(form) = dash.form.as_mut() {
                match form.list_target_at(col, row) {
                    Some((field, ListTarget::Add)) => form.add_list_item(field, None),
                    Some((field, ListTarget::Remove(index))) => {
                        form.remove_list_item(field, index)
                    }
                    Some((field, ListTarget::Item(index))) => form.focus_list_item(field, index),
                    None => form.press_prompt(col, row),
                }
            }
        }
        SwarmView::Run => {
            let position = (col, row).into();
            if dash.table_rect.contains(position) {
                dash.focus = DashboardFocus::Table;
                let index = dash.scroll.offset + (row - dash.table_rect.y) as usize;
                if index < dash.agents.len() {
                    dash.select_by_user(index);
                }
            } else if dash.detail_rect.contains(position) {
                dash.focus = DashboardFocus::Detail;
            }
        }
    }
}

/// Mouse moved with the button held. True if a prompt-box drag took it.
pub(super) fn drag(app: &mut App, col: u16, row: u16) -> bool {
    match app
        .swarm_dashboard
        .form
        .as_mut()
        .and_then(|f| f.prompt_mut())
    {
        Some(prompt) if prompt.dragging => {
            prompt.extend_drag(col, row);
            true
        }
        _ => false,
    }
}

/// Button released: finish a prompt-box drag, copying what it selected as the
/// chat does.
pub(super) fn end_drag(app: &mut App) {
    let Some(prompt) = app
        .swarm_dashboard
        .form
        .as_mut()
        .and_then(|f| f.prompt_mut())
        .filter(|p| p.dragging)
    else {
        return;
    };
    let selected = prompt
        .input
        .selected_text()
        .filter(|t| !t.is_empty())
        .map(str::to_owned);
    prompt.end_drag();
    if let Some(text) = selected {
        app.set_clipboard(&text);
    }
}

/// Running agents, for the quit dialog.
pub(super) fn running_agent_ids(app: &App) -> Vec<String> {
    if !app.swarm_dashboard.running {
        return Vec::new();
    }
    app.swarm_dashboard
        .agents
        .iter()
        .filter(|a| matches!(a.status, AgentStatus::Running))
        .map(|a| a.id.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::panels::swarm_dashboard::SwarmDashboardState;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::time::Duration;

    const SCRIPT: &str = r#"// description: Write one report
agent writer {
    description "write the report"
    tier local
    scope { owned ["{{OUT_DIR}}/report.md"] }
    produces ["{{OUT_DIR}}/report.md"]
    prompt "Write the report about {{PROMPT}}."
    max_retries 0
}

vars { OUT_DIR "default_out" }

workflow run {
    execution_mode document
    steps [writer]
    max_parallel 1
}
"#;

    /// Reads one HTTP request and returns its body.
    fn read_request(stream: &std::net::TcpStream) -> String {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                break;
            }
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
        let mut body = vec![0u8; content_length];
        let _ = reader.read_exact(&mut body);
        String::from_utf8_lossy(&body).to_string()
    }

    /// An Ollama that writes `path` on every chat and records what it was asked.
    fn fake_ollama(path: &'static str) -> (String, std::sync::mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (seen_tx, seen_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let _ = seen_tx.send(read_request(&stream));
                let content = format!("<file path=\"{path}\">\nreport body\n</file>");
                let chunk = serde_json::json!({
                    "model": "qwen",
                    "message": {"role": "assistant", "content": content},
                    "done": false
                });
                let done = serde_json::json!({"model": "qwen", "done": true});
                let body = format!("{chunk}\n{done}\n");
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (format!("http://{addr}"), seen_rx)
    }

    /// An Ollama that accepts the request and never answers.
    fn silent_ollama() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for stream in listener.incoming().flatten() {
                held.push(stream);
            }
        });
        format!("http://{addr}")
    }

    fn app_with_script(
        dir: &Path,
        base_url: &str,
    ) -> (App, mpsc::UnboundedReceiver<Event>) {
        app_with_source(dir, base_url, SCRIPT)
    }

    fn app_with_source(
        dir: &Path,
        base_url: &str,
        source: &str,
    ) -> (App, mpsc::UnboundedReceiver<Event>) {
        let script_dir = dir.join(".gaviero/dsl/report");
        std::fs::create_dir_all(&script_dir).unwrap();
        std::fs::write(script_dir.join("report.gaviero"), source).unwrap();
        // Scripts name tiers only; the workspace's `default` profile says
        // `local` is the fake Ollama. A test that writes its own profiles
        // keeps them alone.
        let profiles = dir.join(".gaviero/dsl/profiles");
        if !profiles.exists() {
            std::fs::create_dir_all(&profiles).unwrap();
            std::fs::write(
                profiles.join("default.gaviero"),
                "client local { model \"ollama:qwen\" privacy public }\ntier local local\n",
            )
            .unwrap();
        }
        std::fs::write(
            dir.join(".gaviero/settings.json"),
            serde_json::json!({
                "agent": { "ollamaBaseUrl": base_url },
                "memory": { "extractor": { "enabled": false } },
            })
            .to_string(),
        )
        .unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        let app = App::new(
            gaviero_core::workspace::Workspace::single_folder(dir.to_path_buf()),
            tx,
        );
        (app, rx)
    }

    fn type_text(app: &mut App, text: &str) {
        for ch in text.chars() {
            handle_action(app, Action::InsertChar(ch));
        }
    }

    /// Feed run events to the panel until `done` holds.
    async fn pump_until(
        app: &mut App,
        rx: &mut mpsc::UnboundedReceiver<Event>,
        done: impl Fn(&App) -> bool,
    ) {
        tokio::time::timeout(Duration::from_secs(30), async {
            while !done(app) {
                match rx.recv().await {
                    Some(Event::Swarm { run, update }) => apply_update(app, run, update),
                    Some(_) => {}
                    None => panic!("event channel closed"),
                }
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "timed out; phase={} status={}",
                app.swarm_dashboard.phase, app.swarm_dashboard.status_message
            )
        });
    }

    /// Open the panel, pick the only script, and fill in its prompt.
    fn open_filled_form(app: &mut App) {
        open_panel(app);
        assert_eq!(app.swarm_dashboard.picker.rows.len(), 1);
        assert_eq!(app.swarm_dashboard.picker.rows[0].name, "report");
        assert_eq!(
            app.swarm_dashboard.picker.rows[0].description.as_deref(),
            Some("Write one report")
        );
        handle_action(app, Action::Enter);
        assert_eq!(app.swarm_dashboard.view, SwarmView::Form);
        type_text(app, "the moon");
    }

    fn press_run(app: &mut App) {
        while !app.swarm_dashboard.form.as_ref().unwrap().on_run_button() {
            handle_action(app, Action::Enter);
        }
        handle_action(app, Action::Enter);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_script_runs_from_the_panel_with_the_entered_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (url, asked) = fake_ollama("custom_out/report.md");
        let (mut app, mut rx) = app_with_script(&root, &url);

        open_filled_form(&mut app);
        handle_action(&mut app, Action::Tab);
        // The var field is pre-filled with the script's default.
        for _ in 0.."default_out".len() {
            handle_action(&mut app, Action::Backspace);
        }
        type_text(&mut app, "custom_out");
        press_run(&mut app);

        assert_eq!(
            app.swarm_dashboard.view,
            SwarmView::Run,
            "error: {:?}",
            app.swarm_dashboard.form.as_ref().and_then(|f| f.error.clone())
        );
        assert_eq!(app.swarm_dashboard.agents[0].id, "writer");

        pump_until(&mut app, &mut rx, |a| !a.swarm_dashboard.running).await;

        let dash = &app.swarm_dashboard;
        assert_eq!(dash.phase, "completed", "{}", dash.status_message);
        assert!(matches!(dash.agents[0].status, AgentStatus::Completed));
        assert!(
            !dash.agents[0].activity.is_empty(),
            "the agent's output reached the panel"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("custom_out/report.md"))
                .unwrap()
                .trim_end(),
            "report body",
            "the var override reached the agent's scope and the file was written"
        );
        let request = asked.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(request.contains("the moon"), "prompt reached the agent: {request}");
    }

    /// Open the form with a profile offering two clients, apply `choose` to
    /// it, press Run, and return the model the `writer` agent was planned on
    /// and the run's notes.
    fn run_with_model_choices(choose: impl Fn(&mut App)) -> (Option<String>, String) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let profiles = root.join(".gaviero/dsl/profiles");
        std::fs::create_dir_all(&profiles).unwrap();
        std::fs::write(
            profiles.join("default.gaviero"),
            concat!(
                "client local { model \"ollama:qwen\" privacy public }
",
                "client other { model \"ollama:llama\" privacy public }
",
                "tier local local
tier spare other
",
            ),
        )
        .unwrap();
        let (mut app, _rx) = app_with_script(&root, "http://127.0.0.1:9");
        open_filled_form(&mut app);
        choose(&mut app);
        press_run(&mut app);
        let dash = &mut app.swarm_dashboard;
        assert_eq!(
            dash.view,
            SwarmView::Run,
            "error: {:?}",
            dash.form.as_ref().and_then(|f| f.error.clone())
        );
        if let Some(abort) = dash.abort.take() {
            abort.abort();
        }
        (dash.agents[0].backend.clone(), dash.status_message.clone())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_form_moves_an_agent_to_another_tier() {
        let (model, notes) = run_with_model_choices(|app| {
            let form = app.swarm_dashboard.form.as_mut().unwrap();
            form.focus_field("writer");
            assert_eq!(form.fields[form.focus].choice(), Some("local"));
            handle_action(app, Action::CursorRight);
            let form = app.swarm_dashboard.form.as_ref().unwrap();
            assert_eq!(form.fields[form.focus].choice(), Some("spare"));
        });
        assert_eq!(model.as_deref(), Some("ollama:llama"));
        assert!(notes.contains("Agent writer runs on tier spare"), "{notes}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_form_points_a_tier_at_another_client_of_the_profile() {
        let (model, notes) = run_with_model_choices(|app| {
            let form = app.swarm_dashboard.form.as_mut().unwrap();
            let tier_row = form
                .fields
                .iter()
                .position(|f| f.role == FieldRole::TierModel && f.name == "local")
                .unwrap();
            form.focus = tier_row;
            handle_action(app, Action::InsertChar(' '));
        });
        assert_eq!(model.as_deref(), Some("ollama:llama"));
        assert!(notes.contains("Tier local runs on client other"), "{notes}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_tier_model_is_picked_from_its_list_with_enter_and_arrows() {
        let (model, notes) = run_with_model_choices(|app| {
            let form = app.swarm_dashboard.form.as_mut().unwrap();
            form.focus = form
                .fields
                .iter()
                .position(|f| f.role == FieldRole::TierModel && f.name == "local")
                .unwrap();
            handle_action(app, Action::Enter);
            let form = app.swarm_dashboard.form.as_ref().unwrap();
            assert!(form.completion.is_open(), "Enter lists the clients");
            assert_eq!(form.completion.matches.len(), 2);
            handle_action(app, Action::CursorDown);
            handle_action(app, Action::Enter);
            let form = app.swarm_dashboard.form.as_ref().unwrap();
            assert!(!form.completion.is_open());
            assert_eq!(form.fields[form.focus].role, FieldRole::TierEffort);
        });
        assert_eq!(model.as_deref(), Some("ollama:llama"));
        assert!(notes.contains("Tier local runs on client other"), "{notes}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn running_a_script_again_starts_from_the_values_of_its_last_run() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (url, _asked) = fake_ollama("custom_out/report.md");
        let (mut app, mut rx) = app_with_script(&root, &url);

        open_filled_form(&mut app);
        handle_action(&mut app, Action::Tab);
        for _ in 0.."default_out".len() {
            handle_action(&mut app, Action::Backspace);
        }
        type_text(&mut app, "custom_out");
        press_run(&mut app);
        assert_eq!(app.swarm_dashboard.view, SwarmView::Run);
        pump_until(&mut app, &mut rx, |a| !a.swarm_dashboard.running).await;

        // `r` on the finished run: the same values, ready to run again.
        handle_action(&mut app, Action::InsertChar('r'));
        assert_eq!(app.swarm_dashboard.view, SwarmView::Form);
        assert_eq!(field_text(&app, "Prompt"), "the moon");
        assert_eq!(field_text(&app, "OUT_DIR"), "custom_out");
        assert!(app.swarm_dashboard.form.as_ref().unwrap().on_run_button());

        // Picking the script from the list restores them too.
        handle_escape(&mut app);
        assert_eq!(app.swarm_dashboard.view, SwarmView::Picker);
        handle_action(&mut app, Action::Enter);
        assert_eq!(field_text(&app, "Prompt"), "the moon");
        assert_eq!(field_text(&app, "OUT_DIR"), "custom_out");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stopped_run_keeps_its_values_for_the_next_one() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (mut app, mut rx) = app_with_script(&root, &silent_ollama());

        open_filled_form(&mut app);
        press_run(&mut app);
        pump_until(&mut app, &mut rx, |a| {
            matches!(a.swarm_dashboard.agents[0].status, AgentStatus::Running)
        })
        .await;
        assert!(
            handle_action_is_ignored_while_running(&mut app),
            "`r` does nothing while the run is going"
        );
        handle_action(&mut app, Action::InsertChar('x'));
        handle_action(&mut app, Action::InsertChar('x'));
        pump_until(&mut app, &mut rx, |a| !a.swarm_dashboard.running).await;

        handle_action(&mut app, Action::InsertChar('r'));
        assert_eq!(app.swarm_dashboard.view, SwarmView::Form);
        assert_eq!(field_text(&app, "Prompt"), "the moon");
    }

    /// Press `r` during a run; true when the run view stayed on screen.
    fn handle_action_is_ignored_while_running(app: &mut App) -> bool {
        handle_action(app, Action::InsertChar('r'));
        app.swarm_dashboard.view == SwarmView::Run
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stopping_ends_a_run_that_would_otherwise_never_finish() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (mut app, mut rx) = app_with_script(&root, &silent_ollama());

        open_filled_form(&mut app);
        press_run(&mut app);
        assert_eq!(app.swarm_dashboard.view, SwarmView::Run);
        pump_until(&mut app, &mut rx, |a| {
            matches!(a.swarm_dashboard.agents[0].status, AgentStatus::Running)
        })
        .await;

        handle_action(&mut app, Action::InsertChar('x'));
        assert!(app.swarm_dashboard.running, "one press only asks to confirm");
        assert!(app.swarm_dashboard.pending_stop_confirm);
        handle_action(&mut app, Action::InsertChar('x'));

        pump_until(&mut app, &mut rx, |a| !a.swarm_dashboard.running).await;
        assert_eq!(app.swarm_dashboard.phase, "stopped");
        assert!(matches!(app.swarm_dashboard.agents[0].status, AgentStatus::Failed(_)));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_compile_error_stays_on_the_form_and_starts_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (mut app, _rx) = app_with_script(&root, "http://127.0.0.1:9");

        open_filled_form(&mut app);
        std::fs::write(
            root.join(".gaviero/dsl/report/report.gaviero"),
            "agent writer { tier missing prompt \"x\" }\n",
        )
        .unwrap();
        press_run(&mut app);

        let dash = &app.swarm_dashboard;
        assert_eq!(dash.view, SwarmView::Form);
        assert!(!dash.running);
        assert!(!dash.has_run());
        let error = dash.form.as_ref().unwrap().error.clone().unwrap();
        assert!(error.contains("missing"), "diagnostic keeps its detail: {error}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_missing_prompt_is_refused_before_compiling() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (mut app, _rx) = app_with_script(&root, "http://127.0.0.1:9");

        open_panel(&mut app);
        handle_action(&mut app, Action::Enter);
        press_run(&mut app);

        let form = app.swarm_dashboard.form.as_ref().unwrap();
        assert_eq!(form.error.as_deref(), Some("Prompt is required"));
        assert_eq!(form.fields[form.focus].name, "Prompt");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_path_typed_in_the_filter_opens_that_script() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (mut app, _rx) = app_with_script(&root, "http://127.0.0.1:9");
        std::fs::write(root.join("other.gaviero"), SCRIPT).unwrap();

        open_panel(&mut app);
        type_text(&mut app, "other.gaviero");
        handle_action(&mut app, Action::Enter);

        assert_eq!(app.swarm_dashboard.view, SwarmView::Form);
        assert_eq!(app.swarm_dashboard.form.as_ref().unwrap().script.source, "path");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn escape_walks_back_from_form_to_picker() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (mut app, _rx) = app_with_script(&root, "http://127.0.0.1:9");

        open_panel(&mut app);
        handle_action(&mut app, Action::Enter);
        assert!(handle_escape(&mut app));
        assert_eq!(app.swarm_dashboard.view, SwarmView::Picker);
        assert!(!handle_escape(&mut app), "nothing further to step back to");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn escape_returns_to_the_scripts_only_once_the_run_has_ended() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (mut app, _rx) = app_with_script(&root, "http://127.0.0.1:9");
        let run = app.swarm_dashboard.begin_run(
            "report".into(),
            root.clone(),
            vec![PlannedAgent {
                id: "writer".into(),
                tier: gaviero_core::types::ModelTier::Cheap,
                model: None,
            }],
            vec![],
        );

        assert!(!handle_escape(&mut app), "a live run stays on screen");
        assert_eq!(app.swarm_dashboard.view, SwarmView::Run);

        app.swarm_dashboard.apply(run, SwarmUpdate::Stopped);
        app.swarm_dashboard.output_maximized = true;
        assert!(handle_escape(&mut app));
        assert_eq!(app.swarm_dashboard.view, SwarmView::Run, "the expanded output closes first");

        assert!(handle_escape(&mut app));
        assert_eq!(app.swarm_dashboard.view, SwarmView::Picker);
        assert_eq!(app.swarm_dashboard.picker.rows.len(), 1, "the list is fresh");

        assert!(handle_escape(&mut app));
        assert_eq!(app.swarm_dashboard.view, SwarmView::Run, "the last run can be reopened");
    }

    const FILE_SCRIPT: &str = r#"agent writer {
    tier local
    scope { owned ["report.md"] }
    produces ["report.md"]
    prompt "Summarize {{BRIEF}}."
    max_retries 0
}

vars { BRIEF file }

workflow run {
    execution_mode document
    steps [writer]
    max_parallel 1
}
"#;

    const ROSTER_SCRIPT: &str = r#"agent worker { tier local prompt "w" }
agent judge { tier local prompt "j" }
workflow run {
    param panel [ { id "a" tier low } ]
    steps [ loop { agents [worker] reviewers panel until agent judge } judge ]
}
"#;

    fn field_text(app: &App, name: &str) -> String {
        let form = app.swarm_dashboard.form.as_ref().unwrap();
        let field = form.fields.iter().find(|f| f.name == name).unwrap();
        field.text().unwrap_or_else(|| panic!("{name} is not a text field"))
    }

    fn completion_matches(app: &App) -> Vec<String> {
        app.swarm_dashboard.form.as_ref().unwrap().completion.matches.clone()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_is_chosen_from_completion_and_reaches_the_agent() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::write(root.join("docs/brief.md"), "x").unwrap();
        let (url, asked) = fake_ollama("report.md");
        let (mut app, mut rx) = app_with_source(&root, &url, FILE_SCRIPT);
        open_panel(&mut app);
        handle_action(&mut app, Action::Enter);

        type_text(&mut app, "brie");
        assert_eq!(completion_matches(&app), vec!["docs/brief.md".to_string()]);
        handle_action(&mut app, Action::Enter);
        assert_eq!(field_text(&app, "BRIEF"), "docs/brief.md");

        press_run(&mut app);
        assert_eq!(
            app.swarm_dashboard.view,
            SwarmView::Run,
            "error: {:?}",
            app.swarm_dashboard.form.as_ref().and_then(|f| f.error.clone())
        );
        pump_until(&mut app, &mut rx, |a| !a.swarm_dashboard.running).await;

        let request = asked.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(request.contains("Summarize docs/brief.md."), "{request}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_missing_file_stays_on_the_form_with_the_field_focused() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (mut app, _rx) = app_with_source(&root, "http://127.0.0.1:9", FILE_SCRIPT);
        open_panel(&mut app);
        handle_action(&mut app, Action::Enter);

        type_text(&mut app, "nope.md");
        assert!(completion_matches(&app).is_empty());
        press_run(&mut app);

        let dash = &app.swarm_dashboard;
        assert_eq!(dash.view, SwarmView::Form);
        assert!(!dash.has_run());
        let form = dash.form.as_ref().unwrap();
        assert_eq!(form.error.as_deref(), Some("BRIEF: file not found: nope.md"));
        assert_eq!(form.focused_role(), Some(FieldRole::File));
    }

    #[test]
    fn a_folder_labelled_path_becomes_relative_to_the_run_root() {
        let outer = tempfile::tempdir().unwrap();
        let outer_path = outer.path().canonicalize().unwrap();
        let (one, two) = (outer_path.join("one"), outer_path.join("two"));
        std::fs::create_dir_all(one.join("docs")).unwrap();
        std::fs::create_dir_all(&two).unwrap();
        std::fs::write(one.join("docs/a.md"), "x").unwrap();
        std::fs::write(two.join("b.md"), "x").unwrap();
        let roots = vec![("one".to_string(), one.clone()), ("two".to_string(), two.clone())];
        let inspection = file_inspection(gaviero_dsl::VarKind::File);
        let values = |value: &str| FormValues {
            root: one.clone(),
            workflow: None,
            profile: None,
            prompt: None,
            vars: vec![("IN".to_string(), value.to_string())],
            params: Vec::new(),
            agent_tiers: Vec::new(),
            tier_overrides: Vec::new(),
        };

        let mut labelled = values("one/docs/a.md");
        locate_path_vars(&mut labelled, &inspection, &roots).unwrap();
        assert_eq!(labelled.vars[0].1, "docs/a.md");

        let mut other_folder = values("two/b.md");
        locate_path_vars(&mut other_folder, &inspection, &roots).unwrap();
        assert_eq!(
            PathBuf::from(&other_folder.vars[0].1),
            two.join("b.md"),
            "outside the run root stays absolute, for run preparation to copy in"
        );

        let mut missing = values("one/none.md");
        assert_eq!(locate_path_vars(&mut missing, &inspection, &roots).unwrap_err().0, "IN");

        // The same paths as a `dir` var.
        let inspection = file_inspection(gaviero_dsl::VarKind::Dir);
        let mut folder = values("one/docs/");
        locate_path_vars(&mut folder, &inspection, &roots).unwrap();
        assert_eq!(folder.vars[0].1, "docs", "label and trailing slash are gone");

        let mut run_root = values("one");
        locate_path_vars(&mut run_root, &inspection, &roots).unwrap();
        assert_eq!(run_root.vars[0].1, ".", "a label alone is that folder");

        let mut not_there = values("output/new");
        locate_path_vars(&mut not_there, &inspection, &roots).unwrap();
        assert_eq!(not_there.vars[0].1, "output/new", "left as typed");
    }

    fn file_inspection(kind: gaviero_dsl::VarKind) -> gaviero_dsl::ScriptInspection {
        gaviero_dsl::ScriptInspection {
            workflows: Vec::new(),
            vars: vec![gaviero_dsl::VarInspection {
                name: "IN".to_string(),
                default: None,
                kind,
            }],
            requires_prompt: false,
            accepts_prompt: false,
            default_execution: ExecutionMode::Repo,
            tiers: Vec::new(),
            agents: Vec::new(),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_folder_is_chosen_from_completion_and_reaches_the_agent() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("docs/specs")).unwrap();
        std::fs::write(root.join("docs/specs/a.md"), "x").unwrap();
        let (url, asked) = fake_ollama("report.md");
        let script = FILE_SCRIPT.replace("BRIEF file", "BRIEF dir");
        let (mut app, mut rx) = app_with_source(&root, &url, &script);
        open_panel(&mut app);
        handle_action(&mut app, Action::Enter);

        type_text(&mut app, "spec");
        assert_eq!(completion_matches(&app), vec!["docs/specs".to_string()]);
        handle_action(&mut app, Action::Enter);
        assert_eq!(field_text(&app, "BRIEF"), "docs/specs");

        press_run(&mut app);
        assert_eq!(
            app.swarm_dashboard.view,
            SwarmView::Run,
            "error: {:?}",
            app.swarm_dashboard.form.as_ref().and_then(|f| f.error.clone())
        );
        pump_until(&mut app, &mut rx, |a| !a.swarm_dashboard.running).await;

        let request = asked.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(request.contains("Summarize docs/specs."), "{request}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_folder_that_does_not_exist_yet_runs_and_empty_folders_are_offered() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("empty_one")).unwrap();
        let (url, asked) = fake_ollama("report.md");
        let script = FILE_SCRIPT.replace("BRIEF file", "BRIEF dir");
        let (mut app, mut rx) = app_with_source(&root, &url, &script);
        open_panel(&mut app);
        handle_action(&mut app, Action::Enter);

        type_text(&mut app, "empty_");
        assert_eq!(completion_matches(&app), vec!["empty_one".to_string()]);
        for _ in 0.."empty_".len() {
            handle_action(&mut app, Action::Backspace);
        }

        type_text(&mut app, "out/new");
        assert!(completion_matches(&app).is_empty());
        press_run(&mut app);
        assert_eq!(
            app.swarm_dashboard.view,
            SwarmView::Run,
            "error: {:?}",
            app.swarm_dashboard.form.as_ref().and_then(|f| f.error.clone())
        );
        pump_until(&mut app, &mut rx, |a| !a.swarm_dashboard.running).await;

        let request = asked.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(request.contains("Summarize out/new."), "{request}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn every_matching_file_is_offered_and_reachable() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("docs")).unwrap();
        for i in 0..12 {
            std::fs::write(root.join(format!("docs/note{i:02}.md")), "x").unwrap();
        }
        let (mut app, _rx) = app_with_source(&root, "http://127.0.0.1:9", FILE_SCRIPT);
        open_panel(&mut app);
        handle_action(&mut app, Action::Enter);

        type_text(&mut app, "note");
        let matches = completion_matches(&app);
        assert_eq!(matches.len(), 12, "{matches:?}");

        handle_action(&mut app, Action::PageDown);
        assert_eq!(app.swarm_dashboard.form.as_ref().unwrap().completion.selected, 8);
        handle_action(&mut app, Action::PageUp);
        assert_eq!(app.swarm_dashboard.form.as_ref().unwrap().completion.selected, 0);

        scroll_wheel(&mut app, false, 0, 0);
        let after_wheel = app.swarm_dashboard.form.as_ref().unwrap().completion.selected;
        assert_eq!(after_wheel, crate::theme::MOUSE_SCROLL_DELTA);

        for _ in 0..20 {
            handle_action(&mut app, Action::CursorDown);
        }
        handle_action(&mut app, Action::Enter);
        assert_eq!(field_text(&app, "BRIEF"), matches[11]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_field_refuses_a_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("docs")).unwrap();
        let (mut app, _rx) = app_with_source(&root, "http://127.0.0.1:9", FILE_SCRIPT);
        open_panel(&mut app);
        handle_action(&mut app, Action::Enter);

        type_text(&mut app, "docs");
        assert!(completion_matches(&app).is_empty());
        press_run(&mut app);

        let form = app.swarm_dashboard.form.as_ref().unwrap();
        assert_eq!(form.error.as_deref(), Some("BRIEF: file not found: docs"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn roster_tiers_come_from_the_profile_selected_on_the_form() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let profiles = root.join(".gaviero/dsl/profiles");
        std::fs::create_dir_all(&profiles).unwrap();
        let client = "client a { model \"ollama:qwen\" privacy public }\n";
        std::fs::write(profiles.join("fast.gaviero"), format!("{client}tier quick a\ntier deep a\n")).unwrap();
        std::fs::write(profiles.join("slow.gaviero"), format!("{client}tier glacial a\n")).unwrap();
        let (mut app, _rx) = app_with_source(&root, "http://127.0.0.1:9", ROSTER_SCRIPT);
        open_panel(&mut app);
        handle_action(&mut app, Action::Enter);

        // The form opens on the first input; go up to the Profile
        // selector: auto -> fast.
        app.swarm_dashboard.form.as_mut().unwrap().focus_field("Profile");
        handle_action(&mut app, Action::CursorRight);
        handle_action(&mut app, Action::Tab);
        for _ in 0.."low".len() {
            handle_action(&mut app, Action::Backspace);
        }
        assert_eq!(
            completion_matches(&app),
            vec!["quick".to_string(), "deep".to_string()]
        );

        handle_action(&mut app, Action::CursorDown);
        handle_action(&mut app, Action::Enter);
        assert_eq!(field_text(&app, "panel"), "a=deep");

        // Same field, the other profile.
        handle_action(&mut app, Action::CursorUp);
        handle_action(&mut app, Action::CursorRight);
        handle_action(&mut app, Action::Tab);
        for _ in 0.."deep".len() {
            handle_action(&mut app, Action::Backspace);
        }
        assert_eq!(completion_matches(&app), vec!["glacial".to_string()]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn list_items_are_added_and_removed_with_keys_and_clicks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (mut app, _rx) = app_with_source(&root, "http://127.0.0.1:9", ROSTER_SCRIPT);
        open_panel(&mut app);
        handle_action(&mut app, Action::Enter);
        app.swarm_dashboard.form.as_mut().unwrap().focus_field("panel");
        assert_eq!(field_text(&app, "panel"), "a=low");

        // Alt+Enter: a new item below; typing fills it.
        handle_action(&mut app, Action::AltEnter);
        type_text(&mut app, "b=mid");
        assert_eq!(field_text(&app, "panel"), "a=low,b=mid");

        // Backspace on an emptied item removes it and returns to the one above.
        handle_action(&mut app, Action::AltEnter);
        handle_action(&mut app, Action::Backspace);
        assert_eq!(field_text(&app, "panel"), "a=low,b=mid");
        type_text(&mut app, "y");
        assert_eq!(field_text(&app, "panel"), "a=low,b=midy");

        // Mouse: `x` removes the first item, `+` appends an empty one.
        let area = ratatui::layout::Rect::new(0, 0, 60, 20);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        app.swarm_dashboard.render(area, &mut buf, true);
        let screen: Vec<String> = (0..area.height)
            .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol().to_string()).collect())
            .collect();
        let at = |needle: &str| {
            screen
                .iter()
                .enumerate()
                .find_map(|(y, line)| line.find(needle).map(|x| (x as u16, y as u16)))
                .unwrap_or_else(|| panic!("{needle} not drawn:\n{}", screen.join("\n")))
        };
        let (plus_x, plus_y) = at("(list) +");
        let (x_x, x_y) = at("x a=low");
        click(&mut app, x_x, x_y);
        assert_eq!(field_text(&app, "panel"), "b=midy");
        click(&mut app, plus_x + "(list) ".len() as u16, plus_y);
        type_text(&mut app, "c");
        assert_eq!(field_text(&app, "panel"), "b=midy,c");
    }

    /// Open the form with a repo skill named `lint` available.
    fn form_with_a_skill(root: &Path, url: &str) -> (App, mpsc::UnboundedReceiver<Event>) {
        let skill_dir = root.join(".gaviero/skills/lint");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: lint\ndescription: Run the linter on changed files\n---\nCheck every warning.\n",
        )
        .unwrap();
        let (mut app, rx) = app_with_script(root, url);
        open_panel(&mut app);
        handle_action(&mut app, Action::Enter);
        (app, rx)
    }

    fn prompt_text(app: &mut App) -> String {
        let form = app.swarm_dashboard.form.as_mut().unwrap();
        form.prompt_mut().unwrap().input.text.clone()
    }

    fn popup_matches(app: &mut App) -> Vec<String> {
        let form = app.swarm_dashboard.form.as_mut().unwrap();
        form.prompt_mut().unwrap().autocomplete.matches.clone()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn every_at_match_in_the_prompt_box_is_reachable() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("docs")).unwrap();
        for i in 0..30 {
            std::fs::write(root.join(format!("docs/note{i:02}.md")), "x").unwrap();
        }
        let (mut app, _rx) = app_with_script(&root, "http://127.0.0.1:9");
        open_panel(&mut app);
        handle_action(&mut app, Action::Enter);

        type_text(&mut app, "@note");
        let matches = popup_matches(&mut app);
        assert_eq!(matches.len(), 30, "{matches:?}");

        let selected = |app: &mut App| {
            let form = app.swarm_dashboard.form.as_mut().unwrap();
            form.prompt_mut().unwrap().autocomplete.selected
        };
        handle_action(&mut app, Action::PageDown);
        assert_eq!(selected(&mut app), 8);
        handle_action(&mut app, Action::PageUp);
        assert_eq!(selected(&mut app), 0);
        scroll_wheel(&mut app, false, 0, 0);
        assert_eq!(selected(&mut app), crate::theme::MOUSE_SCROLL_DELTA);

        for _ in 0..5 {
            handle_action(&mut app, Action::PageDown);
        }
        handle_action(&mut app, Action::Enter);
        assert_eq!(prompt_text(&mut app), format!("@{} ", matches[29]));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn alt_enter_adds_a_line_and_arrows_leave_the_box_only_at_its_edges() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (mut app, _rx) = app_with_script(&root, "http://127.0.0.1:9");
        open_panel(&mut app);
        handle_action(&mut app, Action::Enter);

        type_text(&mut app, "one");
        handle_action(&mut app, Action::AltEnter);
        type_text(&mut app, "two");
        assert_eq!(prompt_text(&mut app), "one\ntwo");

        let focus = |app: &App| app.swarm_dashboard.form.as_ref().unwrap().focus;
        let prompt_focus = focus(&app);
        handle_action(&mut app, Action::CursorUp);
        assert_eq!(focus(&app), prompt_focus, "Up moved within the box");

        handle_action(&mut app, Action::CursorDown);
        assert_eq!(focus(&app), prompt_focus, "Down moved back to the last row");
        handle_action(&mut app, Action::CursorDown);
        assert_eq!(focus(&app), prompt_focus + 1, "the last row leaves the box");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn alt_arrows_size_the_swarm_box_and_leave_the_chat_box_alone() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (mut app, _rx) = app_with_script(&root, "http://127.0.0.1:9");
        open_panel(&mut app);
        handle_action(&mut app, Action::Enter);

        app.handle_action(Action::MoveLineUp);
        app.handle_action(Action::MoveLineUp);
        assert_eq!(app.swarm_dashboard.prompt_rows, 5);
        assert_eq!(app.chat_state.input_area_rows, 0);

        app.handle_action(Action::MoveLineDown);
        assert_eq!(app.swarm_dashboard.prompt_rows, 4);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_skill_completes_with_enter_and_keeps_the_prompt_focused() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (mut app, _rx) = form_with_a_skill(&root, "http://127.0.0.1:9");
        let before = app.swarm_dashboard.form.as_ref().unwrap().focus;

        type_text(&mut app, "$li");
        assert_eq!(popup_matches(&mut app), vec!["$lint".to_string()]);

        handle_action(&mut app, Action::Enter);

        assert_eq!(prompt_text(&mut app), "$lint ");
        assert_eq!(app.swarm_dashboard.form.as_ref().unwrap().focus, before);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn escape_closes_the_popup_before_it_discards_the_form() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (mut app, _rx) = form_with_a_skill(&root, "http://127.0.0.1:9");

        type_text(&mut app, "$li");
        assert!(handle_escape(&mut app));

        assert_eq!(app.swarm_dashboard.view, SwarmView::Form);
        assert_eq!(prompt_text(&mut app), "$li");
        assert!(popup_matches(&mut app).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_skill_in_the_prompt_reaches_the_agent_as_its_instructions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (url, asked) = fake_ollama("default_out/report.md");
        let (mut app, mut rx) = form_with_a_skill(&root, &url);

        type_text(&mut app, "the moon $lint");
        press_run(&mut app);
        assert_eq!(app.swarm_dashboard.view, SwarmView::Run);
        pump_until(&mut app, &mut rx, |a| !a.swarm_dashboard.running).await;

        let request = asked.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(request.contains("Check every warning."), "{request}");
        assert!(!request.contains("$lint"), "the invocation is consumed: {request}");
    }

    #[test]
    fn scrolling_up_stops_following_and_the_end_resumes_it() {
        let mut dash = SwarmDashboardState::new();
        let run = dash.begin_run(
            "s".into(),
            PathBuf::from("/a"),
            vec![PlannedAgent {
                id: "a".into(),
                tier: gaviero_core::types::ModelTier::Cheap,
                model: None,
            }],
            vec![],
        );
        dash.apply(
            run,
            SwarmUpdate::Text {
                id: "a".into(),
                text: (0..50).map(|i| format!("line {i}\n")).collect(),
            },
        );
        dash.detail_rect = ratatui::layout::Rect::new(0, 0, 40, 10);

        scroll_output(&mut dash, -1);
        assert!(!dash.detail_auto_scroll);
        assert_eq!(dash.detail_scroll, 39);

        scroll_output(&mut dash, 1);
        assert!(dash.detail_auto_scroll, "back at the end, following resumes");
    }

    // ── Run history ─────────────────────────────────────────────

    const TWO_STEP_SCRIPT: &str = r#"// description: Two parts
agent first {
    description "write part one"
    tier local
    scope { owned ["out/first.md"] }
    produces ["out/first.md"]
    prompt "Write the FIRST part about {{PROMPT}}."
    max_retries 0
}

agent second {
    description "write part two"
    tier local
    depends_on [first]
    scope { owned ["out/second.md"] }
    produces ["out/second.md"]
    prompt "Write the SECOND part."
    max_retries 0
}

workflow run {
    execution_mode document
    steps [first second]
    max_parallel 1
}
"#;

    /// An Ollama that writes the part the prompt asks for, and answers
    /// request number `fail_on` (1-based) with an error, as a provider whose
    /// usage limit ran out would.
    fn flaky_ollama(fail_on: usize) -> (String, std::sync::mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (seen_tx, seen_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for (index, stream) in listener.incoming().enumerate() {
                let Ok(mut stream) = stream else { continue };
                let request = read_request(&stream);
                let _ = seen_tx.send(request.clone());
                if index + 1 == fail_on {
                    let _ = write!(
                        stream,
                        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 5\r\n\
                         Connection: close\r\n\r\nlimit"
                    );
                    continue;
                }
                let path = if request.contains("SECOND") {
                    "out/second.md"
                } else {
                    "out/first.md"
                };
                let content = format!("<file path=\"{path}\">\npart body\n</file>");
                let chunk = serde_json::json!({
                    "model": "qwen",
                    "message": {"role": "assistant", "content": content},
                    "done": false
                });
                let done = serde_json::json!({"model": "qwen", "done": true});
                let body = format!("{chunk}\n{done}\n");
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (format!("http://{addr}"), seen_rx)
    }

    fn drain(rx: &std::sync::mpsc::Receiver<String>) -> Vec<String> {
        std::iter::from_fn(|| rx.recv_timeout(Duration::from_millis(200)).ok()).collect()
    }

    /// Open the only script, type `prompt` and run it to the end.
    async fn run_to_end(app: &mut App, rx: &mut mpsc::UnboundedReceiver<Event>, prompt: &str) {
        open_panel(app);
        handle_action(app, Action::Enter);
        assert_eq!(
            app.swarm_dashboard.view,
            SwarmView::Form,
            "{:?}",
            app.swarm_dashboard.picker.error
        );
        type_text(app, prompt);
        press_run(app);
        assert_eq!(
            app.swarm_dashboard.view,
            SwarmView::Run,
            "error: {:?}",
            app.swarm_dashboard.form.as_ref().and_then(|f| f.error.clone())
        );
        pump_until(app, rx, |a| !a.swarm_dashboard.running).await;
    }

    fn records(root: &Path) -> Vec<SwarmRunRecord> {
        RunHistory::for_folder(root).list()
    }

    fn render_text(app: &mut App) -> String {
        let area = ratatui::layout::Rect::new(0, 0, 120, 30);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        app.swarm_dashboard.render(area, &mut buf, true);
        (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_panel_run_is_recorded_with_its_inputs_and_output() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (url, _asked) = fake_ollama("default_out/report.md");
        let (mut app, mut rx) = app_with_script(&root, &url);

        run_to_end(&mut app, &mut rx, "the moon").await;
        assert_eq!(app.swarm_dashboard.phase, "completed");

        let saved = records(&root);
        assert_eq!(saved.len(), 1);
        let record = &saved[0];
        assert_eq!(record.outcome, RunOutcome::Completed);
        assert_eq!(record.inputs.prompt.as_deref(), Some("the moon"));
        assert_eq!(record.script_label, "report / run");
        assert!(record.ended_at.is_some());
        assert_eq!(record.agents.len(), 1);
        assert_eq!(record.agents[0].id, "writer");
        assert_eq!(record.agents[0].status, AgentStatus::Completed);
        assert_eq!(
            record.harness,
            Some(HarnessStamp::collect(crate::BUILD, &root, &[]))
        );
        assert_eq!(
            record.agents[0].model_resolved, record.agents[0].backend,
            "only Claude has aliases to resolve"
        );
        assert!(record.agents[0].model_resolved.is_some());
        let output = load_activity(&RunHistory::for_folder(&root), &record.id, "writer");
        assert!(!output.is_empty(), "the agent's output was saved");
        assert!(
            !app.swarm_dashboard.can_continue(),
            "a completed run has nothing to continue"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn history_lists_runs_newest_first_and_marks_interrupted_ones() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (mut app, _rx) = app_with_script(&root, "http://127.0.0.1:9");
        let history = RunHistory::for_folder(&root);
        let inputs = RunInputs {
            form_root: root.clone(),
            ..Default::default()
        };

        let mut done = SwarmRunRecord::new(
            "20260101-000000-000".into(),
            root.join("s.gaviero"),
            "older".into(),
            root.clone(),
            "plan-a".into(),
            inputs.clone(),
        );
        done.started_at = 100;
        done.outcome = RunOutcome::Completed;
        history.save(&done).unwrap();

        // Cut short: the record still says running and the checkpoint has an
        // agent that never finished.
        let mut cut = SwarmRunRecord::new(
            "20260102-000000-000".into(),
            root.join("s.gaviero"),
            "newer".into(),
            root.clone(),
            "plan-b".into(),
            inputs,
        );
        cut.started_at = 200;
        history.save(&cut).unwrap();
        let mut checkpoint = ExecutionState::default();
        checkpoint.set_status("writer", NodeStatus::Running);
        checkpoint.save(&root, "plan-b").unwrap();

        open_panel(&mut app);
        handle_action(&mut app, Action::Tab);
        assert_eq!(app.swarm_dashboard.view, SwarmView::History);
        let rows = &app.swarm_dashboard.history.rows;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].record.script_label, "newer");
        assert!(rows[0].interrupted && rows[0].resumable);
        assert_eq!(rows[1].record.script_label, "older");
        assert!(!rows[1].interrupted && !rows[1].resumable);

        let text = render_text(&mut app);
        let newer = text.lines().find(|l| l.contains("newer")).unwrap();
        assert!(newer.contains("interrupted") && newer.contains("can continue"), "{newer}");
        let older = text.lines().find(|l| l.contains("older")).unwrap();
        assert!(older.contains("completed") && !older.contains("can continue"), "{older}");

        // Tab and Esc both go back to the scripts.
        handle_action(&mut app, Action::Tab);
        assert_eq!(app.swarm_dashboard.view, SwarmView::Picker);
        handle_action(&mut app, Action::Tab);
        assert!(handle_escape(&mut app));
        assert_eq!(app.swarm_dashboard.view, SwarmView::Picker);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn opening_a_past_run_shows_its_agents_and_saved_output() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (url, _asked) = fake_ollama("default_out/report.md");
        let (mut app, mut rx) = app_with_script(&root, &url);
        run_to_end(&mut app, &mut rx, "the moon").await;
        let live_output = app.swarm_dashboard.agents[0].activity.len();

        // A later session: nothing in memory but what was saved.
        let (mut app, _rx) = app_with_script(&root, &url);
        open_panel(&mut app);
        handle_action(&mut app, Action::Tab);
        handle_action(&mut app, Action::Enter);

        let dash = &app.swarm_dashboard;
        assert_eq!(dash.view, SwarmView::Run);
        assert!(dash.viewing_history && !dash.running);
        assert_eq!(dash.phase, "completed");
        assert_eq!(dash.agents.len(), 1);
        assert_eq!(dash.agents[0].id, "writer");
        assert!(matches!(dash.agents[0].status, AgentStatus::Completed));
        assert_eq!(dash.agents[0].activity.len(), live_output, "saved output restored");

        handle_action(&mut app, Action::InsertChar('u'));
        assert!(app.swarm_dashboard.status_message.contains("Undo is offered only"));
        assert!(handle_escape(&mut app));
        assert_eq!(app.swarm_dashboard.view, SwarmView::History);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_interrupted_run_continues_with_only_the_unfinished_agents() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        // The second agent's request fails, as when a usage limit runs out.
        let (url, asked) = flaky_ollama(2);
        let (mut app, mut rx) = app_with_source(&root, &url, TWO_STEP_SCRIPT);

        run_to_end(&mut app, &mut rx, "the moon").await;
        assert_eq!(
            app.swarm_dashboard.phase,
            "completed with failures",
            "{}",
            app.swarm_dashboard.status_message
        );
        assert_eq!(drain(&asked).len(), 2);
        assert!(app.swarm_dashboard.can_continue());
        assert_eq!(records(&root)[0].outcome, RunOutcome::CompletedWithFailures);

        // Later, from History. The record was written by an older gaviero.
        let mut older = records(&root).remove(0);
        older.harness = None;
        RunHistory::for_folder(&root).save(&older).unwrap();
        let (mut app, mut rx) = app_with_source(&root, &url, TWO_STEP_SCRIPT);
        open_panel(&mut app);
        handle_action(&mut app, Action::Tab);
        assert!(app.swarm_dashboard.history.rows[0].resumable);
        handle_action(&mut app, Action::Enter);
        assert!(render_text(&mut app).contains("c continue"));
        handle_action(&mut app, Action::InsertChar('c'));
        assert!(!app.swarm_dashboard.running, "one `c` only asks");
        assert!(render_text(&mut app).contains("Press c again"));
        handle_action(&mut app, Action::InsertChar('c'));
        assert!(
            app.swarm_dashboard.running,
            "continue started: {}",
            app.swarm_dashboard.status_message
        );
        pump_until(&mut app, &mut rx, |a| !a.swarm_dashboard.running).await;

        let dash = &app.swarm_dashboard;
        assert_eq!(dash.phase, "completed", "{}", dash.status_message);
        let asked_now = drain(&asked);
        assert_eq!(asked_now.len(), 1, "only the unfinished agent ran");
        assert!(asked_now[0].contains("SECOND"), "{}", asked_now[0]);
        assert!(matches!(dash.agents[0].status, AgentStatus::Completed));
        assert!(matches!(dash.agents[1].status, AgentStatus::Completed));
        assert!(!dash.agents[0].activity.is_empty(), "the first pass's output is shown");
        assert!(root.join("out/second.md").is_file());

        let saved = records(&root);
        assert_eq!(saved.len(), 1, "continuing keeps the same record");
        assert_eq!(saved[0].outcome, RunOutcome::Completed);
        assert_eq!(saved[0].resumes, 1);
        assert!(saved[0].harness.is_some(), "the newest pass stamps the record");
        assert!(!app.swarm_dashboard.can_continue());
    }

    /// The checkpoint is keyed by the agents: a script whose agents changed
    /// cannot be continued from it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_whose_script_agents_changed_is_not_continued() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (url, asked) = flaky_ollama(2);
        let (mut app, mut rx) = app_with_source(&root, &url, TWO_STEP_SCRIPT);
        run_to_end(&mut app, &mut rx, "the moon").await;
        assert!(app.swarm_dashboard.can_continue());
        drain(&asked);

        let script = root.join(".gaviero/dsl/report/report.gaviero");
        std::fs::write(
            &script,
            TWO_STEP_SCRIPT.replace("write part two", "write part two and three"),
        )
        .unwrap();
        handle_action(&mut app, Action::InsertChar('c'));
        handle_action(&mut app, Action::InsertChar('c'));

        let dash = &app.swarm_dashboard;
        assert!(!dash.running);
        assert!(dash.status_message.contains("changed"), "{}", dash.status_message);
        assert!(drain(&asked).is_empty(), "nothing ran");
        assert_eq!(records(&root)[0].resumes, 0);
    }

    /// The editor went away mid-run: the record still says running and the
    /// checkpoint has the second agent unfinished. A later session lists it as
    /// interrupted and continues it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_cut_short_by_closing_the_editor_is_continued_later() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (url, asked) = flaky_ollama(2);
        let (mut app, mut rx) = app_with_source(&root, &url, TWO_STEP_SCRIPT);
        run_to_end(&mut app, &mut rx, "the moon").await;
        drain(&asked);

        let history = RunHistory::for_folder(&root);
        let mut record = history.list().remove(0);
        record.outcome = RunOutcome::Running;
        record.ended_at = None;
        history.save(&record).unwrap();
        let mut checkpoint = ExecutionState::load(&root, &record.plan_hash)
            .unwrap()
            .unwrap();
        assert_eq!(checkpoint.status("first"), NodeStatus::Completed);
        checkpoint.set_status("second", NodeStatus::Running);
        checkpoint.save(&root, &record.plan_hash).unwrap();

        let (mut app, mut rx) = app_with_source(&root, &url, TWO_STEP_SCRIPT);
        open_panel(&mut app);
        handle_action(&mut app, Action::Tab);
        let row = &app.swarm_dashboard.history.rows[0];
        assert!(row.interrupted && row.resumable);
        handle_action(&mut app, Action::Enter);
        assert_eq!(app.swarm_dashboard.phase, "interrupted");
        handle_action(&mut app, Action::InsertChar('c'));
        handle_action(&mut app, Action::InsertChar('c'));
        assert!(app.swarm_dashboard.running, "{}", app.swarm_dashboard.status_message);
        pump_until(&mut app, &mut rx, |a| !a.swarm_dashboard.running).await;

        assert_eq!(app.swarm_dashboard.phase, "completed", "{}", app.swarm_dashboard.status_message);
        let asked_now = drain(&asked);
        assert_eq!(asked_now.len(), 1);
        assert!(asked_now[0].contains("SECOND"));
        assert_eq!(records(&root)[0].outcome, RunOutcome::Completed);

        // `r` now opens the script's form, though this session never had one.
        handle_action(&mut app, Action::InsertChar('r'));
        assert_eq!(app.swarm_dashboard.view, SwarmView::Form);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_undone_run_cannot_be_continued() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (url, _asked) = flaky_ollama(2);
        let (mut app, mut rx) = app_with_source(&root, &url, TWO_STEP_SCRIPT);
        run_to_end(&mut app, &mut rx, "the moon").await;
        assert!(app.swarm_dashboard.can_continue());

        let run = app.swarm_dashboard.run_id;
        apply_update(&mut app, run, SwarmUpdate::Reverted(Ok(())));
        assert!(!app.swarm_dashboard.can_continue());
        handle_action(&mut app, Action::InsertChar('c'));
        assert!(!app.swarm_dashboard.pending_continue_confirm);
        assert!(records(&root)[0].reverted);

        open_panel(&mut app);
        handle_escape(&mut app);
        handle_action(&mut app, Action::Tab);
        assert!(!app.swarm_dashboard.history.rows[0].resumable);
    }
}
