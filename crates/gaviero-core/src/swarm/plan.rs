//! Compiled execution plan: a `petgraph` DAG of `WorkUnit`s.
//!
//! `CompiledPlan` is the output of `gaviero_dsl::compile()` and the input to
//! `swarm::pipeline::execute()`. It replaces the previous `Vec<WorkUnit>`
//! handoff, adding dependency edges, trigger rules, and checkpoint metadata.
//!
//! ## Type placement
//! Defined here (in `gaviero-core`) rather than in `gaviero-dsl` so that
//! `pipeline.rs` can reference it without introducing a circular dependency.
//! `gaviero-dsl` already depends on `gaviero-core` and returns this type.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;

use petgraph::Direction;
use petgraph::graph::{DiGraph, NodeIndex};
use serde::{Deserialize, Serialize};

use super::models::WorkUnit;
use crate::iteration::IterationConfig;

// ── VerificationConfig ───────────────────────────────────────

/// Controls which post-edit verification checks are run.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct VerificationConfig {
    pub compile: bool,
    pub clippy: bool,
    pub test: bool,
    /// Run only tests affected by the blast radius of modified files.
    #[serde(default)]
    pub impact_tests: bool,
}

// ── Graph types ──────────────────────────────────────────────

/// A single node in the execution plan DAG.
#[derive(Debug, Clone)]
pub struct PlanNode {
    pub work_unit: WorkUnit,
}

/// The kind of dependency between two `PlanNode`s.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum DependencyEdge {
    /// Output of `from` feeds input of `to` (data dependency).
    Data,
    /// `from` must complete before `to` starts (ordering constraint only).
    Ordering,
}

/// When should a node be triggered relative to its dependencies?
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub enum TriggerRule {
    /// Start only when all dependencies succeeded. **Default.**
    #[default]
    AllSuccess,
    /// Start when all dependencies are terminal (including failures).
    AllDone,
    /// Start when at least one dependency failed (error handler pattern).
    OneFailed,
}

// ── Loop config ─────────────────────────────────────────────

/// Exit condition for an explicit loop in the execution plan.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum LoopUntilCondition {
    /// Verification checks pass (compile/clippy/test).
    Verify(VerificationConfig),
    /// A named judge agent returns pass/fail.
    Agent(String),
    /// A shell command exits with code 0.
    Command(String),
    /// Every sub-condition must pass — the DSL's `until … and …`.
    ///
    /// Evaluated cheapest-first at runtime (`Verify` → `Command` →
    /// `Agent`) regardless of the order the author wrote, so a judge is
    /// only paid for once the deterministic conditions already agree.
    All(Vec<LoopUntilCondition>),
}

impl LoopUntilCondition {
    /// The judge agent this condition will consult, if any.
    ///
    /// `All` holds at most one — the compiler rejects more — so this is
    /// unambiguous.
    pub fn judge_agent(&self) -> Option<&str> {
        match self {
            Self::Agent(name) => Some(name.as_str()),
            Self::All(conditions) => conditions.iter().find_map(Self::judge_agent),
            _ => None,
        }
    }
}

/// How successive iterations of a loop relate to each other in git terms.
///
/// The DSL surface mirrors this enum (`branch_chain stacked` /
/// `branch_chain none`) on the `loop {}` block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum BranchChainMode {
    /// Default — each iteration runs in a fresh worktree from the
    /// workflow's pre-swarm HEAD; branch is reused (`gaviero/{id}`) and
    /// overwritten each iteration. Source mutations DO NOT carry across
    /// iterations under this mode.
    #[default]
    None,
    /// Each iteration's worktree HEAD is set to the previous iteration's
    /// last committed branch tip; iterations get distinct branch names
    /// (`gaviero/{id}-iter{N}`) so prior commits survive. Use this for
    /// loops whose body agents mutate source code that later iterations
    /// must observe. Branch chain is preserved after the workflow exits;
    /// the merge phase intentionally skips stacked-loop manifests.
    Stacked,
}

/// How a consensus-style loop treats judge verdicts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ConsensusMode {
    #[default]
    Strict,
    PartialOk,
    Explore,
}

/// Soft cap on workers materialized from one SpawnManifest (v1).
pub const DEFAULT_MAX_SPAWN: u32 = 16;

/// One worker entry inside a spawn manifest (dynamic fan-out).
///
/// A worker names a `tier` of the run's model profile, never a model: the
/// manifest is agent-written, and models are chosen by tier only. Without a
/// tier it takes the op's `default_model`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpawnWorkerSpec {
    pub id: String,
    #[serde(default)]
    pub tier: Option<String>,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub owned: Vec<String>,
    #[serde(default)]
    pub read_only: Vec<String>,
    #[serde(default)]
    pub write_ns: Option<String>,
}

/// JSON document agents write to trigger runtime fan-out.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpawnManifest {
    #[serde(default = "spawn_manifest_version")]
    pub version: u32,
    pub workers: Vec<SpawnWorkerSpec>,
}

fn spawn_manifest_version() -> u32 {
    1
}

/// Plan-level fan-out: after `after_unit` succeeds, materialize workers from
/// the blackboard SpawnManifest and run them before dependents of the
/// optional `barrier_id` (defaults to `after_unit`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FanoutOp {
    /// Work unit that must complete before fan-out runs.
    pub after_unit: String,
    /// Max workers to spawn (default [`DEFAULT_MAX_SPAWN`]).
    #[serde(default = "default_max_spawn")]
    pub max_spawn: u32,
    /// Model for workers that name no `tier`. Set by core-built plans only;
    /// DSL `pattern map_reduce` leaves it empty, so its workers need a tier.
    #[serde(default)]
    pub default_model: Option<String>,
    /// Optional synthetic barrier id that reduce agents `depends_on`.
    /// Spawned workers are recorded as completing this barrier as a group.
    #[serde(default)]
    pub barrier_id: Option<String>,
}

fn default_max_spawn() -> u32 {
    DEFAULT_MAX_SPAWN
}

/// A `for <var> in json "<path>" parallel max <N> { <agent> }` step. The body
/// agent is the plan node `unit_id` (a template whose `{{<var>.*}}`
/// placeholders survive compile); the runtime materialises one clone per item.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeForOp {
    pub unit_id: String,
    pub var: String,
    /// Workspace-relative path; may contain `{{ITER}}` / `{{PREV_ITER}}`.
    pub source: String,
    pub max_items: u32,
}

/// What a profile tier resolves to, captured at compile time so
/// runtime-materialised units (`for … in json` items, spawn-manifest
/// workers) can bind to tiers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TierBinding {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub extra: Vec<(String, String)>,
    pub privacy: crate::types::PrivacyLevel,
    pub tier: crate::types::ModelTier,
}

/// A workflow's `budget { wall "<dur>" usd <n> }`: limits checked before every
/// dispatch. `usd` counts the cost providers report (`claude:`, `deepseek:`,
/// `llamacpp:` at $0);
/// the wall clock merges with `--run-timeout` (the smaller non-zero wins).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RunBudget {
    pub wall_secs: Option<u64>,
    pub usd: Option<f64>,
}

/// Configuration for an explicit `loop { ... }` block in a workflow.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoopConfig {
    /// Work unit IDs that participate in this loop, in execution order.
    pub agent_ids: Vec<String>,
    /// Termination condition.
    pub until: LoopUntilCondition,
    /// Hard upper bound on iterations.
    pub max_iterations: u32,
    /// Absolute value of `{{ITER}}` on the first loop pass (default: 1).
    /// Subsequent passes increment by 1.
    #[serde(default = "default_iter_start")]
    pub iter_start: u32,
    /// When `true` (default), an unparseable judge verdict on a completed run
    /// marks the manifest as `Failed` instead of silently treating it as FAIL.
    /// Set to `false` for lenient legacy behaviour.
    #[serde(default = "default_strict_judge")]
    pub strict_judge: bool,
    /// Require K consecutive PASS verdicts before exiting the loop (default: 1).
    /// Only meaningful for `until agent <name>`; ignored for verify/command.
    #[serde(default = "default_stability")]
    pub stability: u32,
    /// Hard timeout for each judge invocation, in seconds (default: 120).
    /// 0 disables the timeout. Only meaningful for `until agent <name>`.
    #[serde(default = "default_judge_timeout_secs")]
    pub judge_timeout_secs: u32,
    /// Whether iterations chain branches. Default `None` matches the
    /// pre-existing reset-each-iteration behaviour.
    #[serde(default)]
    pub branch_chain: BranchChainMode,
    /// Consensus loop behaviour for agent judges (default: strict).
    #[serde(default)]
    pub consensus_mode: ConsensusMode,
    /// When set, path (relative to workspace root) for `consensus-verdict.json`
    /// on partial exit. Populated by the DSL compiler from script `OUT_DIR`.
    #[serde(default)]
    pub verdict_output_dir: Option<String>,
    /// Stop the loop once the judge reports the *same* blocking disagreement
    /// this many consecutive times (default 2; `0` disables).
    ///
    /// `stability` is the mirror of this on the success side: N consecutive
    /// PASS verdicts means agreement is real rather than a fluke, and N
    /// consecutive identical FAIL verdicts means the disagreement is
    /// structural rather than a pass away from resolution. Without it a panel
    /// that has said the same thing twice keeps paying for `max_iterations`
    /// rounds of restating it.
    #[serde(default = "default_irreconcilable_after")]
    pub irreconcilable_after: u32,
    /// Units that form this loop's independent baseline pass (e.g. the clones of
    /// a `for … parallel` step over the same list that precedes the loop).
    /// They may share owned paths with the loop agents and count as already
    /// satisfied when the loop resumes past its first pass.
    #[serde(default)]
    pub baseline_units: Vec<String>,
    /// What it means for the run when this loop ends without passing.
    #[serde(default)]
    pub on_exhausted: LoopExhaustion,
}

/// What a loop that ends without passing does to the run: out of attempts,
/// an irreconcilable disagreement, or no progress. Its files stay and later
/// steps run either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LoopExhaustion {
    /// The run fails.
    #[default]
    Fail,
    /// The loop is meant to stop at its limit; the run can still succeed.
    Accept,
}

fn default_irreconcilable_after() -> u32 {
    2
}

fn default_iter_start() -> u32 {
    1
}

fn default_strict_judge() -> bool {
    true
}

fn default_stability() -> u32 {
    1
}

fn default_judge_timeout_secs() -> u32 {
    120
}

// ── Execution mode ───────────────────────────────────────────

/// How a workflow uses the filesystem and git.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExecutionMode {
    /// Git worktrees (when parallel), branch merge, repo-map and code graph.
    #[default]
    Repo,
    /// Filesystem workspace only: versioned artefacts, no git lifecycle.
    Document,
}

// ── CompiledPlan ─────────────────────────────────────────────

/// Immutable execution plan produced by the DSL compiler.
///
/// The `graph` field is a `DiGraph` where edges go from dependency to
/// dependent (i.e. if B depends on A, there is an edge A → B).
#[derive(Debug)]
pub struct CompiledPlan {
    /// DAG of work units and their dependencies.
    pub graph: DiGraph<PlanNode, DependencyEdge>,
    /// Optional `max_parallel` declared in the workflow block.
    pub max_parallel: Option<usize>,
    /// The source `.gaviero` file (for checkpoint naming and `--resume`).
    pub source_file: Option<PathBuf>,
    /// Iteration strategy configuration declared in the workflow block.
    pub iteration_config: IterationConfig,
    /// Post-edit verification checks declared in the workflow block.
    pub verification_config: VerificationConfig,
    /// Explicit loop configurations within the workflow.
    pub loop_configs: Vec<LoopConfig>,
    /// Auxiliary judge agents referenced by `until agent ...`.
    ///
    /// These units are compiled for runtime lookup and on-demand execution,
    /// but they are not scheduled as normal workflow steps in the main DAG.
    pub loop_judge_units: Vec<WorkUnit>,
    /// `execution repo` (default) or `execution document` on the workflow block.
    pub execution_mode: ExecutionMode,
    /// Runtime fan-out ops: after `after_unit` completes, load a SpawnManifest
    /// from the blackboard and materialize additional work units (capped).
    pub fanout_ops: Vec<FanoutOp>,
    /// `for … in json` steps: each names a template node in `graph` that the
    /// runtime replaces with one clone per item of a JSON list.
    pub runtime_fors: Vec<RuntimeForOp>,
    /// Every tier of the run's model profile, resolved to its client's
    /// model settings, so runtime items (`for … in json`, spawn-manifest
    /// workers) can name a `tier`.
    pub tier_bindings: HashMap<String, TierBinding>,
    /// The workflow's `budget { … }`, when declared.
    pub budget: Option<RunBudget>,
}

impl CompiledPlan {
    /// Extract all work units in topological order (dependencies first).
    ///
    /// Uses Kahn's algorithm with a `BTreeSet` ready-queue so that nodes at
    /// the same topological level are emitted in insertion (NodeIndex) order.
    /// This preserves declaration order for independent agents, which matters
    /// for test determinism and predictable CLI output.
    ///
    /// Returns `Err` if the graph contains a cycle (should have been caught
    /// by the DSL compiler, but checked here defensively).
    pub fn work_units_ordered(&self) -> anyhow::Result<Vec<WorkUnit>> {
        let mut in_degree: HashMap<NodeIndex, usize> = self
            .graph
            .node_indices()
            .map(|idx| {
                let deg = self
                    .graph
                    .neighbors_directed(idx, Direction::Incoming)
                    .count();
                (idx, deg)
            })
            .collect();

        // BTreeSet gives us stable ordering by NodeIndex within each ready tier.
        let mut ready: BTreeSet<NodeIndex> = in_degree
            .iter()
            .filter(|&(_, &deg)| deg == 0)
            .map(|(&idx, _)| idx)
            .collect();

        let mut result = Vec::with_capacity(self.graph.node_count());
        while let Some(idx) = ready.iter().next().copied() {
            ready.remove(&idx);
            result.push(self.graph[idx].work_unit.clone());
            for neighbor in self.graph.neighbors_directed(idx, Direction::Outgoing) {
                let deg = in_degree.get_mut(&neighbor).expect("node in graph");
                *deg -= 1;
                if *deg == 0 {
                    ready.insert(neighbor);
                }
            }
        }

        if result.len() == self.graph.node_count() {
            Ok(result)
        } else {
            Err(anyhow::anyhow!("dependency cycle in plan graph"))
        }
    }

    /// Return all work units in insertion order (no topological guarantee).
    pub fn work_units_unordered(&self) -> Vec<&WorkUnit> {
        self.graph.node_weights().map(|n| &n.work_unit).collect()
    }

    /// Find the `NodeIndex` for a work unit by its id.
    pub fn node_for_id(&self, id: &str) -> Option<NodeIndex> {
        self.graph
            .node_indices()
            .find(|&idx| self.graph[idx].work_unit.id == id)
    }

    /// Build a trivial `CompiledPlan` from a flat `Vec<WorkUnit>`.
    ///
    /// Dependencies declared in `work_unit.depends_on` become `Ordering`
    /// edges. Use this when constructing a plan programmatically (e.g. from
    /// `--task` or `--work-units` CLI flags).
    pub fn from_work_units(units: Vec<WorkUnit>, max_parallel: Option<usize>) -> Self {
        let mut graph: DiGraph<PlanNode, DependencyEdge> = DiGraph::new();
        let mut id_to_idx: std::collections::HashMap<String, NodeIndex> = Default::default();

        // First pass: add all nodes
        for unit in &units {
            let idx = graph.add_node(PlanNode {
                work_unit: unit.clone(),
            });
            id_to_idx.insert(unit.id.clone(), idx);
        }

        // Second pass: add dependency edges
        for unit in &units {
            let to = id_to_idx[&unit.id];
            for dep_id in &unit.depends_on {
                if let Some(&from) = id_to_idx.get(dep_id) {
                    graph.add_edge(from, to, DependencyEdge::Ordering);
                }
            }
        }

        Self {
            graph,
            max_parallel,
            source_file: None,
            iteration_config: IterationConfig::default(),
            verification_config: VerificationConfig::default(),
            loop_configs: Vec::new(),
            loop_judge_units: Vec::new(),
            execution_mode: ExecutionMode::default(),
            fanout_ops: Vec::new(),
            runtime_fors: Vec::new(),
            tier_bindings: HashMap::new(),
            budget: None,
        }
    }

    /// A stable hash over the plan's work unit IDs and descriptions.
    ///
    /// Used to name checkpoint files so that a resumed run uses the same
    /// checkpoint as the original.
    pub fn hash(&self) -> String {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let mut hasher = DefaultHasher::new();
        // Sort by id for stability regardless of graph traversal order
        let mut ids: Vec<(&str, &str)> = self
            .graph
            .node_weights()
            .map(|n| (n.work_unit.id.as_str(), n.work_unit.description.as_str()))
            .collect();
        ids.extend(
            self.loop_judge_units
                .iter()
                .map(|u| (u.id.as_str(), u.description.as_str())),
        );
        ids.sort_unstable();
        for (id, desc) in ids {
            id.hash(&mut hasher);
            desc.hash(&mut hasher);
        }
        format!("{:016x}", hasher.finish())
    }
}
