//! Runtime execution state for a `CompiledPlan`.
//!
//! `ExecutionState` is the mutable counterpart to the immutable `CompiledPlan`.
//! It tracks per-node progress (status, attempt count, cost, timing) and
//! can be serialized to disk for checkpoint/resume support.
//!
//! ## Checkpoint format
//! State is saved to `.gaviero/state/{plan_hash}.json` after each node
//! completes. On `--resume`, the saved state is loaded and completed nodes
//! are skipped.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use super::models::{AgentManifest, WorkUnit};
use super::plan::CompiledPlan;

// ── Node status ──────────────────────────────────────────────

/// Lifecycle state of a single plan node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum NodeStatus {
    /// Not yet started; waiting for dependencies.
    #[default]
    Pending,
    /// Dependencies incomplete (at least one is still running/pending).
    Blocked,
    /// All dependencies satisfied; waiting for a semaphore permit.
    Ready,
    /// Currently executing.
    Running,
    /// Finished successfully.
    Completed,
    /// Finished but with validation warnings (output exists, flagged).
    SoftFailure,
    /// Finished with an unrecoverable error or exhausted all retries.
    HardFailure,
    /// Skipped because its `TriggerRule` conditions were not met.
    Skipped,
}

impl NodeStatus {
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Completed | Self::SoftFailure | Self::HardFailure | Self::Skipped
        )
    }

    pub fn is_success(&self) -> bool {
        matches!(self, Self::Completed | Self::SoftFailure)
    }
}

// ── Per-node state ───────────────────────────────────────────

/// Runtime state for a single work unit.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeState {
    pub status: NodeStatus,
    /// Number of attempts made (0 = not started, 1 = first attempt complete).
    pub attempt: u8,
    /// The manifest produced by the last agent run, if any.
    pub result: Option<AgentManifest>,
    /// Validation error messages accumulated across attempts.
    pub validation_issues: Vec<String>,
    /// Estimated cost in USD for this node.
    pub cost_usd: f64,
    // Timing — skipped during serialization (Instant is not serializable)
    #[serde(skip)]
    pub started_at: Option<Instant>,
    #[serde(skip)]
    pub completed_at: Option<Instant>,
}

impl Default for NodeState {
    fn default() -> Self {
        Self {
            status: NodeStatus::Pending,
            attempt: 0,
            result: None,
            validation_issues: Vec::new(),
            cost_usd: 0.0,
            started_at: None,
            completed_at: None,
        }
    }
}

fn plan_digests(plan: &CompiledPlan) -> HashMap<String, String> {
    plan.graph
        .node_weights()
        .map(|n| (n.work_unit.id.clone(), input_digest(&n.work_unit)))
        .collect()
}

// ── ExecutionState ───────────────────────────────────────────

/// Mutable runtime state for an entire plan execution.
///
/// Keys are `work_unit.id` strings (not `NodeIndex`) so the state is stable
/// across serialization/deserialization.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ExecutionState {
    /// Per-node state, keyed by `work_unit.id`.
    pub node_states: HashMap<String, NodeState>,
    /// Accumulated cost estimate across all nodes.
    pub cost_estimate_usd: f64,
    /// Work unit ids materialized by runtime fan-out (for resume: skip re-spawn).
    #[serde(default)]
    pub spawned_ids: Vec<String>,
    /// Digest of what each recorded result was asked and by which model, by
    /// unit id. Absent in checkpoints written before it existed. The plan hash
    /// leaves prompts out on purpose (a reworded prompt still finds its
    /// checkpoint), so this is how `--resume` can say that a finished result
    /// came from another prompt.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub unit_inputs: HashMap<String, String>,
    /// The digests of the plan being executed ([`Self::use_inputs_of`]):
    /// what a result recorded from now on was asked.
    #[serde(skip)]
    plan_inputs: HashMap<String, String>,
}

/// Digest of the prompt, model, effort and tier of `unit`.
fn input_digest(unit: &WorkUnit) -> String {
    crate::harness::short_digest([
        unit.coordinator_instructions.as_str(),
        unit.model.as_deref().unwrap_or(""),
        unit.effort.as_deref().unwrap_or(""),
        &format!("{:?}", unit.tier),
    ])
}

/// The plan unit behind `id`: the unit itself, or the template a runtime
/// `for` clone (`<template>@<item>`) was made from.
fn plan_unit_id<'a>(id: &'a str, digests: &HashMap<String, String>) -> Option<&'a str> {
    if digests.contains_key(id) {
        return Some(id);
    }
    id.split_once('@')
        .map(|(template, _)| template)
        .filter(|template| digests.contains_key(*template))
}

impl ExecutionState {
    /// Create a fresh state for the given plan (all nodes `Pending`).
    pub fn new_from_plan(plan: &CompiledPlan) -> Self {
        let node_states = plan
            .graph
            .node_weights()
            .map(|n| (n.work_unit.id.clone(), NodeState::default()))
            .collect();
        Self {
            node_states,
            cost_estimate_usd: 0.0,
            spawned_ids: Vec::new(),
            unit_inputs: HashMap::new(),
            plan_inputs: HashMap::new(),
        }
    }

    /// The plan this state is run with from now on. Every result recorded
    /// after this call stores what its unit was asked in `plan`; the ones
    /// already there keep what they ran with.
    pub fn use_inputs_of(&mut self, plan: &CompiledPlan) {
        self.plan_inputs = plan_digests(plan);
    }

    /// Completed units whose prompt, model, effort or tier in `plan` is not
    /// the one they ran with, sorted. Units with no recorded digest (an older
    /// checkpoint) are left out: nothing is known about them.
    pub fn changed_inputs(&self, plan: &CompiledPlan) -> Vec<String> {
        let current = plan_digests(plan);
        let mut changed: Vec<String> = self
            .completed_ids()
            .filter(|id| {
                let Some(unit) = plan_unit_id(id, &current) else {
                    return false;
                };
                self.unit_inputs
                    .get(*id)
                    .is_some_and(|digest| digest != &current[unit])
            })
            .map(str::to_string)
            .collect();
        changed.sort();
        changed
    }

    fn completed_ids(&self) -> impl Iterator<Item = &str> {
        self.node_states
            .iter()
            .filter(|(_, node)| node.status == NodeStatus::Completed)
            .map(|(id, _)| id.as_str())
    }

    /// Returns `true` when every node is in a terminal state.
    pub fn all_terminal(&self) -> bool {
        self.node_states.values().all(|s| s.status.is_terminal())
    }

    /// Returns the status of a node by work-unit id.
    pub fn status(&self, id: &str) -> NodeStatus {
        self.node_states
            .get(id)
            .map(|s| s.status.clone())
            .unwrap_or(NodeStatus::Pending)
    }

    /// Update node status.
    pub fn set_status(&mut self, id: &str, status: NodeStatus) {
        self.node_states.entry(id.to_string()).or_default().status = status;
    }

    /// Record the result of a completed agent run.
    ///
    /// Cost is read from `manifest.cost_usd` — no separate parameter needed.
    pub fn record_result(&mut self, id: &str, manifest: AgentManifest) {
        if let Some(unit) = plan_unit_id(id, &self.plan_inputs) {
            let digest = self.plan_inputs[unit].clone();
            self.unit_inputs.insert(id.to_string(), digest);
        }
        let state = self.node_states.entry(id.to_string()).or_default();
        state.attempt += 1;
        let cost = manifest.cost_usd;
        state.cost_usd += cost;
        state.completed_at = Some(Instant::now());

        let status = match &manifest.status {
            super::models::AgentStatus::Completed => NodeStatus::Completed,
            super::models::AgentStatus::Failed(_) => NodeStatus::HardFailure,
            _ => NodeStatus::HardFailure,
        };
        state.status = status;
        state.result = Some(manifest);
        self.cost_estimate_usd += cost;
    }

    // ── Checkpoint I/O ───────────────────────────────────────

    /// Path to the checkpoint file for a given plan hash.
    ///
    /// Anchored on the workspace root, not the process working
    /// directory. A checkpoint describes *that workspace's* run, so
    /// `gaviero-cli --resume` has to find it again regardless of where
    /// the binary was invoked from. Resolving it relatively meant a run
    /// started from one directory left a checkpoint `--resume` could not
    /// see from another, and scattered `.gaviero/state/` directories
    /// wherever the process happened to be.
    pub fn checkpoint_path(workspace_root: &Path, plan_hash: &str) -> PathBuf {
        workspace_root
            .join(".gaviero")
            .join("state")
            .join(format!("{}.json", plan_hash))
    }

    /// Serialize state to `<workspace_root>/.gaviero/state/{hash}.json`.
    pub fn save(&self, workspace_root: &Path, plan_hash: &str) -> anyhow::Result<()> {
        let path = Self::checkpoint_path(workspace_root, plan_hash);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)?;
        std::fs::write(&path, json)?;
        Ok(())
    }

    /// Load state from `<workspace_root>/.gaviero/state/{hash}.json`.
    /// Returns `Ok(None)` if the file does not exist.
    pub fn load(workspace_root: &Path, plan_hash: &str) -> anyhow::Result<Option<Self>> {
        let path = Self::checkpoint_path(workspace_root, plan_hash);
        if !path.exists() {
            return Ok(None);
        }
        let json = std::fs::read_to_string(&path)?;
        let state = serde_json::from_str(&json)?;
        Ok(Some(state))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::swarm::models::AgentStatus;
    use crate::types::{FileScope, ModelTier, PrivacyLevel};

    #[allow(deprecated)]
    fn unit(id: &str, prompt: &str, model: &str) -> WorkUnit {
        WorkUnit {
            id: id.to_string(),
            description: format!("unit {id}"),
            scope: FileScope {
                owned_paths: vec![format!("{id}/")],
                read_only_paths: vec![],
                interface_contracts: HashMap::new(),
            },
            produces_json: vec![],
            produces: vec![],
            depends_on: vec![],
            backend: Default::default(),
            model: Some(model.to_string()),
            effort: None,
            extra: vec![],
            tier: ModelTier::Cheap,
            privacy: PrivacyLevel::Public,
            coordinator_instructions: prompt.to_string(),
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

    fn plan(units: &[(&str, &str, &str)]) -> CompiledPlan {
        CompiledPlan::from_work_units(
            units.iter().map(|(id, prompt, model)| unit(id, prompt, model)).collect(),
            Some(1),
        )
    }

    fn finish(state: &mut ExecutionState, id: &str, status: AgentStatus) {
        state.record_result(
            id,
            AgentManifest {
                work_unit_id: id.to_string(),
                status,
                modified_files: vec![],
                branch: None,
                summary: None,
                output: None,
                cost_usd: 0.0,
            },
        );
    }

    /// What `--resume` reads back.
    fn reload(state: &ExecutionState) -> ExecutionState {
        serde_json::from_str(&serde_json::to_string(state).unwrap()).unwrap()
    }

    #[test]
    fn changed_inputs_names_completed_units_with_a_new_prompt_or_model() {
        let first = plan(&[
            ("a", "write a", "claude:sonnet"),
            ("b", "write b", "claude:sonnet"),
            ("c", "write c", "claude:sonnet"),
            ("d", "write d", "claude:sonnet"),
        ]);
        let mut state = ExecutionState::new_from_plan(&first);
        state.use_inputs_of(&first);
        finish(&mut state, "a", AgentStatus::Completed);
        finish(&mut state, "b", AgentStatus::Completed);
        finish(&mut state, "c", AgentStatus::Completed);
        finish(&mut state, "d", AgentStatus::Failed("boom".into()));
        let state = reload(&state);
        assert!(state.changed_inputs(&first).is_empty());

        let edited = plan(&[
            ("a", "write a better", "claude:sonnet"),
            ("b", "write b", "claude:opus"),
            ("c", "write c", "claude:sonnet"),
            ("d", "write d again", "claude:opus"),
        ]);
        assert_eq!(first.hash(), edited.hash(), "the same checkpoint is found");
        // `d` runs again with its new prompt, so there is nothing to warn of.
        assert_eq!(state.changed_inputs(&edited), vec!["a", "b"]);
    }

    #[test]
    fn an_old_checkpoint_reports_no_change() {
        let first = plan(&[("a", "write a", "claude:sonnet")]);
        let mut state = ExecutionState::new_from_plan(&first);
        finish(&mut state, "a", AgentStatus::Completed);
        let json = serde_json::to_string(&state).unwrap();
        assert!(!json.contains("unit_inputs"), "{json}");
        let state: ExecutionState = serde_json::from_str(&json).unwrap();

        let edited = plan(&[("a", "something else", "claude:opus")]);
        assert!(state.changed_inputs(&edited).is_empty());
        // Resuming does not make the unknown look known.
        let mut state = state;
        state.use_inputs_of(&edited);
        assert!(state.changed_inputs(&first).is_empty());
    }

    #[test]
    fn a_resumed_unit_keeps_the_digest_it_ran_with() {
        let first = plan(&[("a", "one", "claude:sonnet"), ("b", "one", "claude:sonnet")]);
        let mut state = ExecutionState::new_from_plan(&first);
        state.use_inputs_of(&first);
        finish(&mut state, "a", AgentStatus::Completed);
        finish(&mut state, "b", AgentStatus::Failed("limit".into()));

        let second = plan(&[("a", "two", "claude:sonnet"), ("b", "two", "claude:sonnet")]);
        let mut state = reload(&state);
        state.use_inputs_of(&second);
        finish(&mut state, "b", AgentStatus::Completed);

        // `a` ran with prompt one, `b` with prompt two.
        let state = reload(&state);
        assert_eq!(state.changed_inputs(&second), vec!["a"]);
        assert_eq!(state.changed_inputs(&first), vec!["b"]);
    }

    #[test]
    fn a_finished_clone_is_compared_with_its_template() {
        let first = plan(&[("worker", "one {{q.id}}", "claude:sonnet")]);
        let mut state = ExecutionState::new_from_plan(&first);
        state.use_inputs_of(&first);
        finish(&mut state, "worker@q1", AgentStatus::Completed);

        let second = plan(&[("worker", "two {{q.id}}", "claude:sonnet")]);
        let mut state = reload(&state);
        assert_eq!(state.changed_inputs(&second), vec!["worker@q1"]);

        // The resumed run asks the template anew; `q1` still ran with prompt one.
        state.use_inputs_of(&second);
        finish(&mut state, "worker@q2", AgentStatus::Completed);
        let state = reload(&state);
        assert_eq!(state.changed_inputs(&second), vec!["worker@q1"]);
    }

    #[test]
    fn a_unit_that_runs_again_is_known_by_its_latest_prompt() {
        // A loop's agent stays `Completed` between its passes and runs again
        // on resume.
        let first = plan(&[("a", "one", "claude:sonnet")]);
        let mut state = ExecutionState::new_from_plan(&first);
        state.use_inputs_of(&first);
        finish(&mut state, "a", AgentStatus::Completed);

        let second = plan(&[("a", "two", "claude:sonnet")]);
        let mut state = reload(&state);
        assert_eq!(state.changed_inputs(&second), vec!["a"]);
        state.use_inputs_of(&second);
        finish(&mut state, "a", AgentStatus::Completed);
        assert!(reload(&state).changed_inputs(&second).is_empty());
    }
}
