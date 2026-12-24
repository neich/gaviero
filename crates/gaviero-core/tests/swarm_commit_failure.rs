//! A commit that fails must fail its unit, through the real
//! `swarm::pipeline::execute` path with per-agent git worktrees.
//!
//! What each agent leaves in its worktree comes from a `post-checkout` hook,
//! which `git worktree add` runs inside the new worktree; the commit is made
//! to fail with a `pre-commit` hook.
#![cfg(unix)]

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;

use gaviero_core::observer::{AcpObserver, SwarmObserver};
use gaviero_core::repo_map::SpecificityConfig;
use gaviero_core::swarm::models::{AgentStatus, SwarmResult, WorkUnit};
use gaviero_core::swarm::pipeline::{SwarmConfig, execute};
use gaviero_core::swarm::plan::{CompiledPlan, ExecutionMode, LoopConfig, LoopUntilCondition};
use gaviero_core::types::{FileScope, ModelTier, PrivacyLevel};
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Only in an agent's worktree, never in the main tree.
const AGENT_WORK: &str = r#"#!/bin/sh
case "$(basename "$PWD")" in gaviero-*) ;; *) exit 0 ;; esac
mkdir -p out && echo made > "out/$(basename "$PWD").md" && echo noise > debug.log
"#;

const REFUSE: &str = "#!/bin/sh\necho hook says no\nexit 1\n";

/// Lets each worktree commit once and refuses its next commit.
const REFUSE_SECOND: &str = r#"#!/bin/sh
seen="$(git rev-parse --git-common-dir)/seen-$(basename "$PWD")"
if [ -e "$seen" ]; then echo hook says no; exit 1; fi
touch "$seen"
"#;

#[allow(deprecated)]
fn unit(id: &str, owned: &[&str], instructions: &str, depends_on: &[&str]) -> WorkUnit {
    WorkUnit {
        id: id.to_string(),
        description: format!("test unit {id}"),
        scope: FileScope {
            owned_paths: owned.iter().map(|s| s.to_string()).collect(),
            read_only_paths: vec![],
            interface_contracts: HashMap::new(),
        },
        produces_json: vec![],
        produces: vec![],
        depends_on: depends_on.iter().map(|s| s.to_string()).collect(),
        backend: Default::default(),
        model: Some("ollama:qwen".to_string()),
        effort: None,
        extra: vec![],
        tier: ModelTier::Cheap,
        privacy: PrivacyLevel::Public,
        coordinator_instructions: instructions.to_string(),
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

/// A command-gated loop over `agent_ids` that never converges, so it runs
/// exactly `max_iterations` passes.
fn command_loop(agent_ids: &[&str], max_iterations: u32) -> LoopConfig {
    LoopConfig {
        agent_ids: agent_ids.iter().map(|s| s.to_string()).collect(),
        until: LoopUntilCondition::Command("exit 1".to_string()),
        max_iterations,
        iter_start: 1,
        strict_judge: true,
        stability: 1,
        judge_timeout_secs: 120,
        branch_chain: Default::default(),
        consensus_mode: Default::default(),
        verdict_output_dir: None,
        irreconcilable_after: 2,
        baseline_units: Vec::new(),
        on_exhausted: Default::default(),
    }
}

/// Records every agent status change and every notice, in order.
#[derive(Default)]
struct RecordingObserver {
    states: Mutex<Vec<(String, &'static str, String)>>,
    notices: Mutex<Vec<(String, String)>>,
}

impl RecordingObserver {
    /// The statuses `id` went through, in order.
    fn of(&self, id: &str) -> Vec<&'static str> {
        self.states
            .lock()
            .unwrap()
            .iter()
            .filter(|(agent, _, _)| agent == id)
            .map(|(_, status, _)| *status)
            .collect()
    }

    fn notices(&self) -> Vec<(String, String)> {
        self.notices.lock().unwrap().clone()
    }
}

impl SwarmObserver for RecordingObserver {
    fn on_phase_changed(&self, _phase: &str) {}
    fn on_agent_state_changed(&self, work_unit_id: &str, status: &AgentStatus, detail: &str) {
        let label = match status {
            AgentStatus::Pending => "pending",
            AgentStatus::Running => "running",
            AgentStatus::Completed => "completed",
            AgentStatus::Failed(_) => "failed",
        };
        self.states
            .lock()
            .unwrap()
            .push((work_unit_id.to_string(), label, detail.to_string()));
    }
    fn on_tier_started(&self, _current: usize, _total: usize) {}
    fn on_merge_conflict(&self, _branch: &str, _files: &[String]) {}
    fn on_unit_notice(&self, work_unit_id: &str, message: &str) {
        self.notices
            .lock()
            .unwrap()
            .push((work_unit_id.to_string(), message.to_string()));
    }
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

fn config_for(workspace: &Path, ollama_url: &str, max_parallel: usize) -> SwarmConfig {
    SwarmConfig {
        execution_mode: ExecutionMode::Repo,
        max_parallel,
        workspace_root: workspace.to_path_buf(),
        model: "ollama:qwen".to_string(),
        ollama_base_url: Some(ollama_url.to_string()),
        use_worktrees: true,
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
        // A scheduling bug that loops forever must fail the test, not hang it.
        run_timeout_secs: 120,
        chat_injection: Default::default(),
        skills_emit: Default::default(),
        skill_catalog: None,
        memory_root: None,
        graph_db_path: None,
        claims: None,
    }
}

/// A mock Ollama turn that writes `content` to `file`.
fn ndjson_turn(file: &str, content: &str) -> String {
    let body = format!("<file path=\"{file}\">\n{content}\n</file>");
    let chunk = serde_json::json!({
        "model": "qwen",
        "message": { "role": "assistant", "content": body },
        "done": false
    });
    let done = serde_json::json!({
        "model": "qwen",
        "done": true,
        "total_duration": 1_000_000,
        "eval_count": 2,
        "prompt_eval_count": 5
    });
    format!("{chunk}\n{done}")
}

/// Answer every prompt containing `marker` by writing `file`.
async fn answer(server: &MockServer, marker: &str, file: &str) {
    Mock::given(method("POST"))
        .and(path("/api/chat"))
        .and(body_string_contains(marker))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(ndjson_turn(file, "made"))
                .insert_header("content-type", "application/x-ndjson"),
        )
        .mount(server)
        .await;
}

/// Every prompt the mock server was asked to complete, in arrival order.
async fn prompts_seen(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .map(|req| String::from_utf8_lossy(&req.body).into_owned())
        .collect()
}

fn make_obs(_id: &str) -> Box<dyn AcpObserver> {
    Box::new(NoopAcpObserver)
}

fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(repo)
        .output()
        .unwrap_or_else(|e| panic!("spawn git {args:?}: {e}"));
    assert!(
        out.status.success(),
        "git {args:?} failed: {}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn hook(repo: &Path, name: &str, body: &str) {
    let file = repo.join(".git/hooks").join(name);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, body).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A repository with one commit, whose worktrees start with agent work in
/// them.
fn repo() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = tmp.path();
    git(repo, &["init", "-q", "--initial-branch=main"]);
    git(repo, &["config", "user.email", "test@example.com"]);
    git(repo, &["config", "user.name", "Test User"]);
    git(repo, &["config", "commit.gpgsign", "false"]);
    std::fs::write(repo.join(".gitignore"), "*.log\n.gaviero/\n").unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", "seed"]);
    hook(repo, "post-checkout", AGENT_WORK);
    tmp
}

fn repo_plan(units: Vec<WorkUnit>) -> CompiledPlan {
    let mut plan = CompiledPlan::from_work_units(units, Some(2));
    plan.execution_mode = ExecutionMode::Repo;
    plan
}

/// The error text of a failed unit.
fn failure(result: &SwarmResult, id: &str) -> String {
    let manifest = result
        .manifests
        .iter()
        .rfind(|m| m.work_unit_id == id)
        .unwrap_or_else(|| panic!("{id} has a manifest"));
    match &manifest.status {
        AgentStatus::Failed(text) => text.clone(),
        other => panic!("{id} must have failed, got {other:?}"),
    }
}

/// The branch the failed unit's work was saved on, checked to hold it.
fn kept_branch(repo: &Path, id: &str, text: &str) -> String {
    assert!(text.contains("hook says no"), "{id}: {text}");
    let start = text
        .find(&format!("gaviero-kept/{id}-"))
        .unwrap_or_else(|| panic!("{id}: no kept branch in: {text}"));
    let branch: String = text[start..]
        .chars()
        .take_while(|c| !matches!(c, ';' | ' '))
        .collect();
    assert_eq!(
        git(repo, &["show", &format!("{branch}:out/gaviero-{id}.md")]),
        "made",
        "{id}"
    );
    branch
}

#[tokio::test]
async fn a_failed_commit_fails_the_unit_and_stops_its_dependents() {
    let tmp = repo();
    let workspace = tmp.path();
    hook(workspace, "pre-commit", REFUSE);
    let before = git(workspace, &["rev-parse", "HEAD"]);
    let server = MockServer::start().await;
    answer(&server, "MARK-AAA", "out/gaviero-a.md").await;
    answer(&server, "MARK-BBB", "out/gaviero-b.md").await;
    answer(&server, "MARK-CCC", "out/gaviero-c.md").await;
    let plan = repo_plan(vec![
        unit("a", &["out/gaviero-a.md"], "Write. MARK-AAA", &[]),
        unit("b", &["out/gaviero-b.md"], "Write. MARK-BBB", &[]),
        unit("c", &["out/gaviero-c.md"], "Summarise. MARK-CCC", &["a", "b"]),
    ]);
    let observer = RecordingObserver::default();

    let result = execute(
        &plan,
        &config_for(workspace, &server.uri(), 2),
        None,
        None,
        &observer,
        make_obs,
    )
    .await
    .expect("the run itself ends normally");

    assert!(!result.success, "lost commits must fail the run");
    for id in ["a", "b"] {
        kept_branch(workspace, id, &failure(&result, id));
        assert_eq!(observer.of(id), ["pending", "running", "failed"], "{id}");
    }
    let prompts = prompts_seen(&server).await;
    assert!(
        !prompts.iter().any(|p| p.contains("MARK-CCC")),
        "c must not run without a and b"
    );
    assert_eq!(git(workspace, &["rev-parse", "HEAD"]), before);
}

#[tokio::test]
async fn a_failed_commit_in_a_single_unit_tier_is_never_reported_completed() {
    let tmp = repo();
    let workspace = tmp.path();
    hook(workspace, "pre-commit", REFUSE);
    let server = MockServer::start().await;
    answer(&server, "MARK-AAA", "out/gaviero-a.md").await;
    answer(&server, "MARK-BBB", "out/gaviero-b.md").await;
    let plan = repo_plan(vec![
        unit("a", &["out/gaviero-a.md"], "Write. MARK-AAA", &[]),
        unit("b", &["out/gaviero-b.md"], "Write. MARK-BBB", &["a"]),
    ]);
    let observer = RecordingObserver::default();

    let result = execute(
        &plan,
        &config_for(workspace, &server.uri(), 2),
        None,
        None,
        &observer,
        make_obs,
    )
    .await
    .expect("the run itself ends normally");

    assert!(!result.success);
    kept_branch(workspace, "a", &failure(&result, "a"));
    let states = observer.of("a");
    assert!(!states.contains(&"completed"), "{states:?}");
    assert!(states.contains(&"failed"), "{states:?}");
    let prompts = prompts_seen(&server).await;
    assert!(!prompts.iter().any(|p| p.contains("MARK-BBB")));
}

/// The first pass of a loop runs through the tier dispatch, so the commit is
/// refused only on the second one: the one pass the loop itself runs.
#[tokio::test]
async fn a_failed_commit_fails_a_parallel_loop_agent() {
    let tmp = repo();
    let workspace = tmp.path();
    hook(workspace, "pre-commit", REFUSE_SECOND);
    let server = MockServer::start().await;
    answer(&server, "MARK-XXX", "out/gaviero-x.md").await;
    answer(&server, "MARK-YYY", "out/gaviero-y.md").await;
    let mut plan = repo_plan(vec![
        unit("x", &["out/gaviero-x.md"], "Pass {{ITER}}. MARK-XXX", &[]),
        unit("y", &["out/gaviero-y.md"], "Pass {{ITER}}. MARK-YYY", &[]),
    ]);
    plan.loop_configs = vec![command_loop(&["x", "y"], 2)];
    let observer = RecordingObserver::default();

    let result = execute(
        &plan,
        &config_for(workspace, &server.uri(), 2),
        None,
        None,
        &observer,
        make_obs,
    )
    .await
    .expect("the run itself ends normally");

    assert!(!result.success);
    for id in ["x", "y"] {
        kept_branch(workspace, id, &failure(&result, id));
        assert_eq!(
            observer.of(id),
            ["pending", "running", "completed", "pending", "running", "failed"],
            "{id}"
        );
    }
}

/// Two units, because a plan with a single one runs in the workspace itself.
#[tokio::test]
async fn ignored_files_stay_out_of_the_merge_and_are_named() {
    let tmp = repo();
    let workspace = tmp.path();
    let server = MockServer::start().await;
    answer(&server, "MARK-AAA", "out/gaviero-a.md").await;
    answer(&server, "MARK-BBB", "out/gaviero-b.md").await;
    let plan = repo_plan(vec![
        unit("a", &["."], "Write. MARK-AAA", &[]),
        unit("b", &["out/gaviero-b.md"], "Write. MARK-BBB", &["a"]),
    ]);
    let observer = RecordingObserver::default();

    let result = execute(
        &plan,
        &config_for(workspace, &server.uri(), 2),
        None,
        None,
        &observer,
        make_obs,
    )
    .await
    .expect("run succeeds");

    assert!(result.success, "{:?}", result.manifests);
    assert!(workspace.join("out/gaviero-a.md").exists());
    assert!(
        !workspace.join("debug.log").exists(),
        "an ignored file must not be merged"
    );
    let notices = observer.notices();
    assert!(
        notices
            .iter()
            .any(|(id, text)| id == "a" && text.contains("debug.log")),
        "{notices:?}"
    );
}
