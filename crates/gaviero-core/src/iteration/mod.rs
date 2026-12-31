//! Iteration engine: how one agent run is prepared from the run's strategy.
//!
//! The `IterationEngine` applies the execution strategy (`SinglePass`,
//! `Refine`, `BestOfN`) and the model escalation to a unit, generates tests
//! before the edit when asked to (`test_first`), and calls
//! `swarm::backend::run_backend()` once.
//!
//! ## Relationship to the other loops
//! `run_backend()` contains the *inner* retry loop driven by
//! `WorkUnit::max_retries` (validation → corrective prompt → re-run).
//! `swarm::best_of` is the *outer* one: it runs the engine once per attempt of
//! `BestOfN`, each in its own worktree, and picks.

pub mod convergence;
pub mod test_generator;

use std::path::Path;
use std::sync::Arc;

use tokio::sync::Mutex;

use crate::memory::MemoryStores;
use crate::observer::AcpObserver;
use crate::repo_map::RepoMap;
use crate::swarm::backend::AgentBackend;
use crate::swarm::backend::runner::run_backend;
use crate::swarm::board::SharedBoard;
use crate::swarm::models::{AgentManifest, AgentStatus, WorkUnit};
use crate::types::ModelTier;
use crate::validation_gate::ValidationPipeline;
use crate::write_gate::WriteGatePipeline;

use self::test_generator::TestGenerator;

/// The most attempts `best_of_N` may ask for. Each one is a full agent run.
pub const MAX_BEST_OF: u32 = 5;

// ── Strategy ─────────────────────────────────────────────────────────────────

/// Execution strategy for the iteration engine.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Strategy {
    /// One attempt, no retry beyond the inner validation loop. Legacy behaviour.
    SinglePass,
    /// Iterate until validation passes or the budget is exhausted. **Default.**
    #[default]
    Refine,
    /// N attempts, each in its own git worktree; the ones that fail the checks
    /// are dropped and a judge picks among the rest (`swarm::best_of`). At most
    /// [`MAX_BEST_OF`].
    BestOfN { n: u32 },
}

// ── IterationConfig ───────────────────────────────────────────────────────────

/// Configuration for a single `IterationEngine` run.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct IterationConfig {
    /// Outer-loop strategy.
    pub strategy: Strategy,
    /// Inner-loop retries per attempt (fed into `WorkUnit::max_retries`).
    pub max_retries: u32,
    /// Number of independent attempts for `BestOfN` (ignored otherwise).
    pub max_attempts: u32,
    /// Generate failing tests before the edit loop.
    pub test_first: bool,
    /// Model used for cheap attempts (default: Haiku).
    pub cheap_model: String,
    /// Model used after escalation (default: Sonnet).
    pub expensive_model: String,
    /// Switch to expensive model after this many failed attempts.
    pub escalate_after: u32,
    /// The swarm run's write-claim writers (set by `pipeline::execute`); each
    /// agent dispatch registers its own writer through it.
    #[serde(skip)]
    pub claims: Option<crate::write_claims::RunClaims>,
    /// The run's MCP servers (set by `pipeline::execute`), for the agents that
    /// run in this process and read no config file.
    #[serde(skip)]
    pub mcp: Option<std::sync::Arc<crate::mcp::McpConfigSynth>>,
}

impl Default for IterationConfig {
    fn default() -> Self {
        Self {
            strategy: Strategy::Refine,
            max_retries: 5,
            max_attempts: 1,
            test_first: false,
            cheap_model: "claude-haiku-4-5-20251001".into(),
            expensive_model: "claude-sonnet-4-6".into(),
            escalate_after: 3,
            claims: None,
            mcp: None,
        }
    }
}

// ── IterationResult ───────────────────────────────────────────────────────────

/// The outcome of an `IterationEngine::run()` call.
#[derive(Debug)]
pub struct IterationResult {
    pub manifest: AgentManifest,
    /// Whether the agent finished and all validation gates passed.
    pub all_passed: bool,
}

impl IterationResult {
    /// An error becomes a failed manifest, like any other failure of an agent.
    fn of(unit: &WorkUnit, outcome: anyhow::Result<AgentManifest>) -> Self {
        let manifest = outcome.unwrap_or_else(|e| AgentManifest {
            work_unit_id: unit.id.clone(),
            status: AgentStatus::Failed(format!("{e}")),
            modified_files: vec![],
            branch: None,
            summary: Some(format!("{e}")),
            output: None,
            cost_usd: 0.0,
        });
        Self {
            all_passed: manifest.status == AgentStatus::Completed,
            manifest,
        }
    }

    /// Convert into a single-element `SwarmResult`-compatible manifest vec.
    pub fn into_manifest(self) -> AgentManifest {
        self.manifest
    }
}

// ── IterationEngine ───────────────────────────────────────────────────────────

/// Outer-loop execution controller.
pub struct IterationEngine {
    pub config: IterationConfig,
}

impl IterationEngine {
    pub fn new(config: IterationConfig) -> Self {
        Self { config }
    }

    /// Run the unit once, with the inner retries its strategy allows.
    ///
    /// * `SinglePass` — inner `WorkUnit::max_retries` is capped at 1 (CLI
    ///   `--no-iterate`).
    /// * `Refine` — inner retries come from `WorkUnit::max_retries` (DSL
    ///   `agent { max_retries }` or the CLI `--task` synthetic unit). The
    ///   engine must not clobber that with `IterationConfig.max_retries` —
    ///   that default of 5 is what turned a script's `max_retries 1` into six
    ///   produce-check dispatches.
    /// * `BestOfN` — like `Refine`: this is one attempt of the unit. The
    ///   attempts need a worktree each, so `swarm::best_of` makes them.
    #[allow(clippy::too_many_arguments)]
    pub async fn run(
        &self,
        backend: &dyn crate::swarm::backend::AgentBackend,
        work_unit: WorkUnit,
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
        tool_policy: Option<&crate::agent_session::tool_agent::policy::ToolPolicy>,
        exposed_tools: Option<&[String]>,
        skip_repo_context: bool,
        skill_catalog: Option<&crate::skills::SkillCatalog>,
    ) -> IterationResult {
        // Test-first: generate failing tests before the edit loop
        if self.config.test_first
            && !skip_repo_context
            && !matches!(self.config.strategy, Strategy::SinglePass)
        {
            let generator = TestGenerator::new();
            let test_files = generator
                .generate(
                    &work_unit.coordinator_instructions,
                    &work_unit.scope,
                    backend,
                    &self.config.cheap_model,
                    workspace_root,
                    observer,
                    validation,
                )
                .await;
            if test_files.is_empty() {
                tracing::warn!("test-first: no test files generated — proceeding without tests");
            } else {
                tracing::info!("test-first: {} test files generated", test_files.len());
            }
        }

        let unit = self.unit_for_attempt(&work_unit, 0);
        let outcome = run_backend(
            backend,
            &unit,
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
            self.config.claims.as_ref(),
            self.config.mcp.as_ref(),
        )
        .await;
        IterationResult::of(&unit, outcome)
    }

    /// [`run`](Self::run) with a backend made for the prepared unit.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_with_backend_factory<F>(
        &self,
        work_unit: WorkUnit,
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
        tool_policy: Option<&crate::agent_session::tool_agent::policy::ToolPolicy>,
        exposed_tools: Option<&[String]>,
        skip_repo_context: bool,
        skill_catalog: Option<&crate::skills::SkillCatalog>,
        resolve_backend: F,
    ) -> IterationResult
    where
        F: Fn(&WorkUnit) -> anyhow::Result<Box<dyn AgentBackend>>,
    {
        if self.config.test_first
            && !skip_repo_context
            && !matches!(self.config.strategy, Strategy::SinglePass)
        {
            let generator = TestGenerator::new();
            let generator_unit = self.unit_for_attempt(&work_unit, 0);
            match resolve_backend(&generator_unit) {
                Ok(backend) => {
                    let model_name = generator_unit
                        .model
                        .as_deref()
                        .unwrap_or(&self.config.cheap_model);
                    let test_files = generator
                        .generate(
                            &work_unit.coordinator_instructions,
                            &work_unit.scope,
                            backend.as_ref(),
                            model_name,
                            workspace_root,
                            observer,
                            validation,
                        )
                        .await;
                    if test_files.is_empty() {
                        tracing::warn!(
                            "test-first: no test files generated — proceeding without tests"
                        );
                    } else {
                        tracing::info!("test-first: {} test files generated", test_files.len());
                    }
                }
                Err(e) => {
                    tracing::warn!("test-first: backend resolution failed: {}", e);
                }
            }
        }

        let unit = self.unit_for_attempt(&work_unit, 0);
        let outcome = match resolve_backend(&unit) {
            Ok(backend) => {
                run_backend(
                    backend.as_ref(),
                    &unit,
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
                    self.config.claims.as_ref(),
                    self.config.mcp.as_ref(),
                )
                .await
            }
            Err(e) => Err(e),
        };
        IterationResult::of(&unit, outcome)
    }

    /// The unit as attempt number `attempt` (from 0) runs it: how many inner
    /// retries it gets, and the model when the script chose none. `best_of_N`
    /// counts the attempts that were dropped before it.
    pub(crate) fn unit_for_attempt(&self, work_unit: &WorkUnit, attempt: u32) -> WorkUnit {
        let mut unit = work_unit.clone();

        unit.max_retries = match &self.config.strategy {
            Strategy::SinglePass => work_unit.max_retries.min(1),
            _ => work_unit.max_retries,
        };

        // Respect DSL-pinned models. When the WorkUnit already has a concrete
        // model (from a `client` block), the iteration engine's cheap→expensive
        // escalation is skipped — the user picked that model intentionally,
        // and the router routes by `unit.model` directly.
        if work_unit.model.is_none() {
            if attempt >= self.config.escalate_after {
                unit.model = Some(self.config.expensive_model.clone());
                unit.tier = ModelTier::Expensive;
            } else {
                unit.model = Some(self.config.cheap_model.clone());
                unit.tier = ModelTier::Cheap;
            }
        }

        unit
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observer::WriteGateObserver;
    use crate::swarm::backend::mock::MockBackend;
    use crate::swarm::backend::{StopReason, UnifiedStreamEvent};
    use crate::swarm::models::AgentStatus;
    use crate::types::{FileScope, PrivacyLevel, WriteProposal};
    use crate::write_gate::{WriteGatePipeline, WriteMode};
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::Arc;
    use tokio::sync::Mutex;

    struct NoopGateObs;
    impl WriteGateObserver for NoopGateObs {
        fn on_proposal_created(&self, _: &WriteProposal) {}
        fn on_proposal_updated(&self, _: u64) {}
        fn on_proposal_finalized(&self, _: &str) {}
    }

    fn make_unit(id: &str) -> WorkUnit {
        WorkUnit {
            id: id.into(),
            description: "test task".into(),
            scope: FileScope {
                owned_paths: vec![".".into()],
                read_only_paths: vec![],
                interface_contracts: HashMap::new(),
            },
            produces_json: vec![],
            produces: vec![],
            depends_on: vec![],
            #[allow(deprecated)]
            backend: Default::default(),
            model: None,
            effort: None,
            extra: Vec::new(),
            tier: ModelTier::Cheap,
            privacy: PrivacyLevel::Public,
            coordinator_instructions: "do something".into(),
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

    fn make_gate() -> Arc<Mutex<WriteGatePipeline>> {
        Arc::new(Mutex::new(WriteGatePipeline::new(
            WriteMode::AutoAccept,
            Box::new(NoopGateObs),
        )))
    }

    fn success_backend() -> MockBackend {
        MockBackend::new(
            "test",
            vec![
                UnifiedStreamEvent::TextDelta("task done".into()),
                UnifiedStreamEvent::Done(StopReason::EndTurn),
            ],
        )
    }

    struct NoopObserver;
    impl AcpObserver for NoopObserver {
        fn on_stream_chunk(&self, _: &str) {}
        fn on_tool_call_started(&self, _: &str) {}
        fn on_streaming_status(&self, _: &str) {}
        fn on_message_complete(&self, _: &str, _: &str) {}
        fn on_proposal_deferred(&self, _: &Path, _: Option<&str>, _: &str) {}
    }

    #[tokio::test]
    async fn single_pass_runs_once() {
        let engine = IterationEngine::new(IterationConfig {
            strategy: Strategy::SinglePass,
            ..Default::default()
        });
        let backend = success_backend();
        let result = engine
            .run(
                &backend,
                make_unit("t"),
                make_gate(),
                Path::new("/tmp"),
                None,
                &[],
                &NoopObserver,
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
            )
            .await;
        assert!(result.all_passed);
        assert_eq!(result.manifest.status, AgentStatus::Completed);
    }

    /// The attempts of `best_of_N` are `swarm::best_of`'s, which tests what
    /// each of them runs with. The engine never repeats a unit by itself, not
    /// even one that failed.
    #[tokio::test]
    async fn best_of_n_is_one_attempt_for_the_engine() {
        let engine = IterationEngine::new(IterationConfig {
            strategy: Strategy::BestOfN { n: 3 },
            cheap_model: "cheap-model".into(),
            ..Default::default()
        });
        let seen_models = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));

        let result = engine
            .run_with_backend_factory(
                make_unit("t"),
                make_gate(),
                Path::new("/tmp"),
                None,
                &[],
                &NoopObserver,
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
                {
                    let seen_models = Arc::clone(&seen_models);
                    move |unit| {
                        seen_models
                            .lock()
                            .expect("recorded models lock")
                            .push(unit.model.clone().unwrap_or_default());
                        Ok(Box::new(MockBackend::new(
                            "failing",
                            vec![
                                UnifiedStreamEvent::Error("attempt failed".into()),
                                UnifiedStreamEvent::Done(StopReason::Error),
                            ],
                        ))
                            as Box<dyn crate::swarm::backend::AgentBackend>)
                    }
                },
            )
            .await;

        let seen = seen_models.lock().expect("recorded models lock").clone();
        assert_eq!(seen, ["cheap-model"]);
        assert!(!result.all_passed);
    }

    #[test]
    fn dsl_pinned_model_is_preserved_across_attempts() {
        // Regression: DSL `client` blocks populate unit.model; the iteration
        // engine must NOT override it with cheap_model/expensive_model. The
        // user picked that model intentionally.
        let engine = IterationEngine::new(IterationConfig {
            strategy: Strategy::BestOfN { n: 2 },
            escalate_after: 1,
            cheap_model: "cheap-default".into(),
            expensive_model: "expensive-default".into(),
            ..Default::default()
        });
        let model_of = |unit: &WorkUnit, attempt| engine.unit_for_attempt(unit, attempt).model;

        let mut unit = make_unit("t");
        assert_eq!(model_of(&unit, 0).as_deref(), Some("cheap-default"));
        assert_eq!(model_of(&unit, 1).as_deref(), Some("expensive-default"));
        unit.model = Some("claude-opus-4-7".into());
        for attempt in 0..2 {
            assert_eq!(model_of(&unit, attempt), unit.model, "attempt {attempt}");
        }
    }

    #[test]
    fn unit_for_attempt_preserves_dsl_max_retries_under_refine() {
        let engine = IterationEngine::new(IterationConfig {
            strategy: Strategy::Refine,
            max_retries: 5,
            ..Default::default()
        });
        let mut unit = make_unit("t");
        unit.max_retries = 1;
        let prepared = engine.unit_for_attempt(&unit, 0);
        assert_eq!(
            prepared.max_retries, 1,
            "IterationConfig.max_retries must not clobber a DSL agent max_retries"
        );
    }

    #[test]
    fn unit_for_attempt_caps_inner_retries_on_single_pass() {
        let engine = IterationEngine::new(IterationConfig {
            strategy: Strategy::SinglePass,
            max_retries: 5,
            ..Default::default()
        });
        let mut unit = make_unit("t");
        unit.max_retries = 5;
        let prepared = engine.unit_for_attempt(&unit, 0);
        assert_eq!(prepared.max_retries, 1);
    }
}
