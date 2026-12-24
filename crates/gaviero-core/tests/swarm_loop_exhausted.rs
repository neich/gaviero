//! A loop that ends without passing fails the run, through the real
//! `swarm::pipeline::execute` path: its files stay, later steps still run,
//! and the result says why. `on_exhausted accept` opts a loop out.

use std::collections::HashMap;
use std::path::Path;

use gaviero_core::observer::{AcpObserver, SwarmObserver};
use gaviero_core::repo_map::SpecificityConfig;
use gaviero_core::swarm::models::{AgentStatus, SwarmResult, WorkUnit};
use gaviero_core::swarm::pipeline::{SwarmConfig, execute};
use gaviero_core::swarm::plan::{
    CompiledPlan, ConsensusMode, ExecutionMode, LoopConfig, LoopExhaustion, LoopUntilCondition,
};
use gaviero_core::types::{FileScope, ModelTier, PrivacyLevel};
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const WRITER: &str = "WRITER-MARKER";
const JUDGE: &str = "JUDGE-MARKER";
const LATER: &str = "LATER-MARKER";

#[allow(deprecated)]
fn unit(id: &str, marker: &str, output: Option<&str>, depends_on: &[&str]) -> WorkUnit {
    WorkUnit {
        id: id.to_string(),
        description: format!("test unit {id}"),
        scope: FileScope {
            owned_paths: output.iter().map(|s| s.to_string()).collect(),
            read_only_paths: vec![],
            interface_contracts: HashMap::new(),
        },
        produces_json: vec![],
        produces: output.iter().map(|s| s.to_string()).collect(),
        depends_on: depends_on.iter().map(|s| s.to_string()).collect(),
        backend: Default::default(),
        model: Some("ollama:qwen".to_string()),
        effort: None,
        extra: vec![],
        tier: ModelTier::Cheap,
        privacy: PrivacyLevel::Public,
        coordinator_instructions: format!("{marker} pass {{{{ITER}}}}"),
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

fn loop_until(until: LoopUntilCondition) -> LoopConfig {
    LoopConfig {
        agent_ids: vec!["writer".to_string()],
        until,
        max_iterations: 2,
        iter_start: 1,
        strict_judge: true,
        stability: 1,
        judge_timeout_secs: 120,
        branch_chain: Default::default(),
        consensus_mode: Default::default(),
        verdict_output_dir: None,
        irreconcilable_after: 0,
        baseline_units: Vec::new(),
        on_exhausted: Default::default(),
    }
}

fn command(probe: &str) -> LoopConfig {
    loop_until(LoopUntilCondition::Command(probe.to_string()))
}

fn judged() -> LoopConfig {
    loop_until(LoopUntilCondition::Agent("reviewer".to_string()))
}

struct QuietObserver;
impl SwarmObserver for QuietObserver {
    fn on_phase_changed(&self, _phase: &str) {}
    fn on_agent_state_changed(&self, _id: &str, _status: &AgentStatus, _detail: &str) {}
    fn on_tier_started(&self, _current: usize, _total: usize) {}
    fn on_merge_conflict(&self, _branch: &str, _files: &[String]) {}
    fn on_completed(&self, _result: &SwarmResult) {}
}

struct NoopAcpObserver;
impl AcpObserver for NoopAcpObserver {
    fn on_stream_chunk(&self, _text: &str) {}
    fn on_tool_call_started(&self, _tool_name: &str) {}
    fn on_streaming_status(&self, _status: &str) {}
    fn on_message_complete(&self, _role: &str, _content: &str) {}
    fn on_proposal_deferred(&self, _path: &Path, _old: Option<&str>, _new: &str) {}
}

fn config_for(workspace: &Path, ollama_url: &str) -> SwarmConfig {
    SwarmConfig {
        execution_mode: ExecutionMode::Document,
        max_parallel: 1,
        workspace_root: workspace.to_path_buf(),
        model: "ollama:qwen".to_string(),
        ollama_base_url: Some(ollama_url.to_string()),
        use_worktrees: false,
        read_namespaces: vec!["default".to_string()],
        write_namespace: "default".to_string(),
        context_files: vec![],
        worktree_context_paths: vec![],
        excludes: vec![],
        memory_writer: None,
        mcp_config: None,
        specificity: SpecificityConfig::default(),
        swarm_extra_tools: vec![],
        tool_policy: None,
        exposed_tools: None,
        extract_agent_findings: false,
        resume_from_artifacts: false,
        knowledge_invalidation: None,
        run_timeout_secs: 120,
        chat_injection: Default::default(),
        skills_emit: Default::default(),
        skill_catalog: None,
        memory_root: None,
        graph_db_path: None,
        claims: None,
    }
}

fn ndjson(content: &str) -> String {
    let chunk = serde_json::json!({
        "model": "qwen",
        "message": { "role": "assistant", "content": content },
        "done": false
    });
    let done = serde_json::json!({
        "model": "qwen", "done": true, "total_duration": 1_000_000,
        "eval_count": 2, "prompt_eval_count": 5
    });
    format!("{chunk}\n{done}")
}

async fn answer(server: &MockServer, marker: &str, content: &str) {
    Mock::given(method("POST"))
        .and(path("/api/chat"))
        .and(body_string_contains(marker))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(ndjson(content))
                .insert_header("content-type", "application/x-ndjson"),
        )
        .mount(server)
        .await;
}

struct Run {
    result: SwarmResult,
    dir: tempfile::TempDir,
}

impl Run {
    fn wrote(&self, file: &str) -> bool {
        self.dir.path().join(file).is_file()
    }

    /// The step after the loop ran and wrote its file, and so did the loop.
    fn assert_files_and_later_step(&self) {
        assert!(self.wrote("out/report.md"), "the loop's file stays");
        assert!(self.wrote("out/later.md"), "the step after the loop still runs");
        assert!(
            self.result
                .manifests
                .iter()
                .all(|m| matches!(m.status, AgentStatus::Completed)),
            "no agent failed, so only the loop can fail the run: {:?}",
            self.result.manifests
        );
    }
}

/// `writer` inside the loop, then `later`. The mock judge answers `verdict`.
async fn run(loop_config: LoopConfig, verdict: &str) -> Run {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("out")).unwrap();
    let server = MockServer::start().await;
    answer(&server, JUDGE, verdict).await;
    answer(&server, WRITER, "<file path=\"out/report.md\">\ndraft\n</file>").await;
    answer(&server, LATER, "<file path=\"out/later.md\">\nafter\n</file>").await;

    let mut plan = CompiledPlan::from_work_units(
        vec![
            unit("writer", WRITER, Some("out/report.md"), &[]),
            unit("later", LATER, Some("out/later.md"), &["writer"]),
        ],
        Some(1),
    );
    plan.execution_mode = ExecutionMode::Document;
    plan.loop_judge_units = vec![unit("reviewer", JUDGE, None, &[])];
    plan.loop_configs = vec![loop_config];

    let result = execute(
        &plan,
        &config_for(dir.path(), &server.uri()),
        None,
        None,
        &QuietObserver,
        |_id: &str| -> Box<dyn AcpObserver> { Box::new(NoopAcpObserver) },
    )
    .await
    .expect("a loop that does not pass is not a run error");
    Run { result, dir }
}

const REFUSED: &str = r#"{"verdict":"fail","reason":"missing bounds check"}"#;

#[tokio::test]
async fn a_command_loop_out_of_attempts_fails_the_run_and_later_steps_still_run() {
    let run = run(command("exit 3"), "").await;
    run.assert_files_and_later_step();
    assert!(!run.result.success);
    assert_eq!(run.result.incomplete.len(), 1, "{:?}", run.result.incomplete);
    let reason = &run.result.incomplete[0];
    assert!(reason.contains("the loop of writer did not pass"), "{reason}");
    assert!(reason.contains("max_iterations 2"), "{reason}");
}

#[tokio::test]
async fn a_judge_loop_out_of_attempts_fails_the_run() {
    let run = run(judged(), REFUSED).await;
    run.assert_files_and_later_step();
    assert!(!run.result.success);
    assert_eq!(run.result.incomplete.len(), 1, "{:?}", run.result.incomplete);
}

#[tokio::test]
async fn on_exhausted_accept_keeps_the_run_successful() {
    for (loop_config, verdict) in [
        (command("exit 3"), ""),
        (judged(), REFUSED),
        (judged(), r#"{"verdict":"irreconcilable","reason":"they contradict"}"#),
    ] {
        let accepted = LoopConfig {
            on_exhausted: LoopExhaustion::Accept,
            ..loop_config
        };
        let run = run(accepted, verdict).await;
        run.assert_files_and_later_step();
        assert!(run.result.success, "{verdict}: {:?}", run.result.incomplete);
        assert!(run.result.incomplete.is_empty());
    }
}

#[tokio::test]
async fn an_irreconcilable_loop_fails_the_run() {
    let run_judge = run(judged(), r#"{"verdict":"irreconcilable","reason":"they contradict"}"#).await;
    run_judge.assert_files_and_later_step();
    assert!(!run_judge.result.success);
    assert!(
        run_judge.result.incomplete[0].contains("irreconcilable"),
        "{:?}",
        run_judge.result.incomplete
    );

    // The same refusal, twice running, is the runtime's own version of it.
    let repeated = LoopConfig {
        max_iterations: 5,
        irreconcilable_after: 2,
        ..judged()
    };
    let verdict = r#"{"verdict":"fail","reason":"no bounds check","blockers":[{"agent":"writer","criterion":"bounds","detail":"missing"}]}"#;
    let run_repeat = run(repeated, verdict).await;
    run_repeat.assert_files_and_later_step();
    assert!(!run_repeat.result.success);
    assert!(
        run_repeat.result.incomplete[0].contains("same disagreement 2 times running"),
        "{:?}",
        run_repeat.result.incomplete
    );
}

#[tokio::test]
async fn an_explore_loop_at_its_limit_is_not_a_failure() {
    let explore = LoopConfig {
        consensus_mode: ConsensusMode::Explore,
        ..judged()
    };
    let run = run(explore, REFUSED).await;
    run.assert_files_and_later_step();
    assert!(run.result.success, "{:?}", run.result.incomplete);
}

#[tokio::test]
async fn a_loop_that_passes_has_no_incomplete_reason() {
    let first = run(command("exit 0"), "").await;
    first.assert_files_and_later_step();
    assert!(first.result.success);
    assert!(first.result.incomplete.is_empty());

    // One pass where two in a row are needed is not enough.
    let unstable = LoopConfig {
        max_iterations: 1,
        stability: 2,
        ..judged()
    };
    let once = run(unstable, r#"{"verdict":"pass","reason":"fine"}"#).await;
    assert!(!once.result.success);
    assert!(
        once.result.incomplete[0].contains("1 of the 2 passes in a row"),
        "{:?}",
        once.result.incomplete
    );
}

#[tokio::test]
async fn a_loop_whose_agent_delivers_nothing_fails_the_run() {
    let dir = tempfile::tempdir().expect("tempdir");
    let server = MockServer::start().await;
    answer(&server, WRITER, "I looked at it and changed nothing.").await;
    let mut writer = unit("writer", WRITER, None, &[]);
    writer.scope.owned_paths = vec!["out/**".to_string()];
    let mut plan = CompiledPlan::from_work_units(vec![writer], Some(1));
    plan.execution_mode = ExecutionMode::Document;
    plan.loop_configs = vec![LoopConfig {
        max_iterations: 8,
        ..command("exit 3")
    }];

    let result = execute(
        &plan,
        &config_for(dir.path(), &server.uri()),
        None,
        None,
        &QuietObserver,
        |_id: &str| -> Box<dyn AcpObserver> { Box::new(NoopAcpObserver) },
    )
    .await
    .expect("no progress is not a run error");
    assert!(!result.success);
    assert_eq!(result.incomplete.len(), 1, "{:?}", result.incomplete);
    assert!(
        result.incomplete[0].contains("no agent delivered anything"),
        "{:?}",
        result.incomplete
    );
}
