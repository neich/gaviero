//! `strategy best_of_N` through the real `swarm::pipeline::execute` path:
//! every attempt in its own git worktree, the ones that fail the checks
//! dropped, and a judge that does not know which attempt is which.
//!
//! Agents and judge are scripted answers of a mock Ollama server.
#![cfg(unix)]

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

use gaviero_core::git::WorktreeManager;
use gaviero_core::iteration::Strategy;
use gaviero_core::observer::{AcpObserver, SwarmObserver};
use gaviero_core::repo_map::SpecificityConfig;
use gaviero_core::swarm::models::{AgentStatus, SwarmResult, WorkUnit};
use gaviero_core::swarm::pipeline::{SwarmConfig, execute};
use gaviero_core::swarm::plan::{CompiledPlan, ExecutionMode, LoopConfig, LoopUntilCondition};
use gaviero_core::types::{FileScope, ModelTier, PrivacyLevel};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const TASK: &str = "TASK-MARK write the note";
/// Only the judge's prompt says this.
const JUDGE: &str = "Choose the one solution to keep";

#[allow(deprecated)]
fn unit(id: &str) -> WorkUnit {
    WorkUnit {
        id: id.to_string(),
        description: format!("unit {id}"),
        scope: FileScope {
            owned_paths: vec!["out/".into(), "src/".into()],
            read_only_paths: vec![],
            interface_contracts: HashMap::new(),
        },
        produces_json: vec![],
        produces: vec![],
        depends_on: vec![],
        backend: Default::default(),
        model: Some("ollama:qwen".to_string()),
        effort: None,
        extra: vec![],
        tier: ModelTier::Cheap,
        privacy: PrivacyLevel::Public,
        coordinator_instructions: TASK.to_string(),
        estimated_tokens: 0,
        max_retries: 0,
        timeout_secs: 60,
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
        context_depth: 0,
        extra_allowed_tools: vec![],
    }
}

fn plan(units: Vec<WorkUnit>, n: u32) -> CompiledPlan {
    let mut plan = CompiledPlan::from_work_units(units, Some(2));
    plan.execution_mode = ExecutionMode::Repo;
    plan.iteration_config.strategy = Strategy::BestOfN { n };
    plan
}

fn config_for(workspace: &Path, url: &str, max_parallel: usize) -> SwarmConfig {
    SwarmConfig {
        execution_mode: ExecutionMode::Repo,
        max_parallel,
        workspace_root: workspace.to_path_buf(),
        model: "ollama:qwen".to_string(),
        ollama_base_url: Some(url.to_string()),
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
        run_timeout_secs: 120,
        chat_injection: Default::default(),
        skills_emit: Default::default(),
        skill_catalog: None,
        memory_root: None,
        graph_db_path: None,
        claims: None,
    }
}

struct Quiet;
impl SwarmObserver for Quiet {
    fn on_phase_changed(&self, _: &str) {}
    fn on_agent_state_changed(&self, _: &str, _: &AgentStatus, _: &str) {}
    fn on_tier_started(&self, _: usize, _: usize) {}
    fn on_merge_conflict(&self, _: &str, _: &[String]) {}
    fn on_completed(&self, _: &SwarmResult) {}
}
impl AcpObserver for Quiet {
    fn on_stream_chunk(&self, _: &str) {}
    fn on_tool_call_started(&self, _: &str) {}
    fn on_streaming_status(&self, _: &str) {}
    fn on_message_complete(&self, _: &str, _: &str) {}
    fn on_proposal_deferred(&self, _: &Path, _: Option<&str>, _: &str) {}
}

/// An agent's answer that writes `files` and says `text`.
fn writes(files: &[(&str, &str)], text: &str) -> Option<String> {
    let blocks: Vec<String> = files
        .iter()
        .map(|(file, content)| format!("<file path=\"{file}\">\n{content}\n</file>"))
        .collect();
    Some(format!("{}\n{text}", blocks.join("\n")))
}

type Judge = Box<dyn Fn(&str) -> String + Send + Sync>;

/// Answers an agent prompt that holds a mark of `by_mark` with its text, the
/// n-th other one with the n-th entry of `agents` (the last one again when
/// there are more; `None` is an error of the provider) and a judge's prompt
/// with `judge`. Keeps every prompt.
#[derive(Clone)]
struct Script {
    by_mark: Vec<(&'static str, Option<String>)>,
    agents: Arc<Vec<Option<String>>>,
    judge: Arc<Judge>,
    agent_prompts: Arc<Mutex<Vec<String>>>,
    judge_prompts: Arc<Mutex<Vec<String>>>,
}

impl Script {
    fn new(agents: Vec<Option<String>>, judge: impl Fn(&str) -> String + Send + Sync + 'static) -> Self {
        Self {
            by_mark: Vec::new(),
            agents: Arc::new(agents),
            judge: Arc::new(Box::new(judge)),
            agent_prompts: Default::default(),
            judge_prompts: Default::default(),
        }
    }

    fn agent_prompts(&self) -> Vec<String> {
        self.agent_prompts.lock().unwrap().clone()
    }

    fn judge_prompts(&self) -> Vec<String> {
        self.judge_prompts.lock().unwrap().clone()
    }

    async fn serve(&self) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/chat"))
            .respond_with(self.clone())
            .mount(&server)
            .await;
        server
    }
}

impl Respond for Script {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        let prompt: String = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["content"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let answer = if prompt.contains(JUDGE) {
            self.judge_prompts.lock().unwrap().push(prompt.clone());
            Some((self.judge)(&prompt))
        } else {
            let mut seen = self.agent_prompts.lock().unwrap();
            let marked = self.by_mark.iter().find(|(mark, _)| prompt.contains(mark));
            let answer = match marked {
                Some((_, answer)) => answer,
                None => &self.agents[seen.len().min(self.agents.len() - 1)],
            };
            seen.push(prompt);
            answer.clone()
        };
        let Some(text) = answer else {
            return ResponseTemplate::new(500).set_body_string("out of order");
        };
        let chunk = serde_json::json!({
            "model": "qwen",
            "message": { "role": "assistant", "content": text },
            "done": false
        });
        let done = serde_json::json!({
            "model": "qwen", "done": true, "total_duration": 1, "eval_count": 1,
            "prompt_eval_count": 1
        });
        ResponseTemplate::new(200)
            .set_body_string(format!("{chunk}\n{done}"))
            .insert_header("content-type", "application/x-ndjson")
    }
}

/// A judge's answer for the solution whose diff holds `text`.
fn choose(prompt: &str, text: &str) -> String {
    let label = prompt
        .split("\n## Solution ")
        .skip(1)
        .find(|part| part.contains(text))
        .and_then(|part| part.chars().next())
        .unwrap_or_else(|| panic!("no solution with {text} in: {prompt}"));
    format!("{{\"choice\": \"{label}\", \"reason\": \"it is complete\"}}")
}

fn no_judge(prompt: &str) -> String {
    panic!("no judge is needed here: {prompt}")
}

fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git").args(args).current_dir(repo).output().unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn repo(files: &[(&str, &str)]) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    git(repo, &["init", "-q", "--initial-branch=main"]);
    git(repo, &["config", "user.email", "test@example.com"]);
    git(repo, &["config", "user.name", "Test User"]);
    git(repo, &["config", "commit.gpgsign", "false"]);
    std::fs::write(repo.join(".gitignore"), ".gaviero/\n.cargo/\ntarget/\n").unwrap();
    for (file, content) in files {
        let file = repo.join(file);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, content).unwrap();
    }
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", "seed"]);
    tmp
}

async fn run(plan: &CompiledPlan, workspace: &Path, script: &Script) -> anyhow::Result<SwarmResult> {
    let server = script.serve().await;
    let config = config_for(workspace, &server.uri(), 2);
    execute(plan, &config, None, None, &Quiet, |_: &str| Box::new(Quiet)).await
}

fn summary(result: &SwarmResult) -> &str {
    result.manifests[0].summary.as_deref().unwrap_or_default()
}

/// Nothing of the attempts is left: no branch and no worktree.
fn assert_only_main_is_left(repo: &Path) {
    let branches = git(repo, &["branch", "--list", "--format=%(refname:short)"]);
    assert!(!branches.contains(".try"), "{branches}");
    let worktrees = git(repo, &["worktree", "list", "--porcelain"]);
    assert_eq!(worktrees.matches("worktree ").count(), 1, "{worktrees}");
}

/// Two attempts that differ, for the tests on the judge.
fn two_notes() -> Vec<Option<String>> {
    vec![
        writes(&[("out/first.md", "note one")], "FIRST-SAYS all is done"),
        writes(&[("out/second.md", "note two")], "SECOND-SAYS all is done"),
    ]
}

#[tokio::test]
async fn attempts_do_not_see_each_other() {
    let dir = repo(&[]);
    let script = Script::new(
        vec![
            writes(&[("out/first.md", "note one")], "[discovery: out/] LEAK-ONE"),
            writes(&[("out/second.md", "note two")], "[discovery: out/] LEAK-TWO"),
            writes(&[("out/third.md", "note three")], "done"),
        ],
        |prompt| choose(prompt, "note three"),
    );

    let result = run(&plan(vec![unit("a")], 3), dir.path(), &script).await.unwrap();

    assert!(result.success, "{}", summary(&result));
    let prompts = script.agent_prompts();
    assert_eq!(prompts.len(), 3);
    // The same prompt word for word, but for the name of its own folder.
    for (i, prompt) in prompts.iter().enumerate() {
        assert_eq!(prompt.replace(&format!(".try{}", i + 1), ".try1"), prompts[0]);
    }
    assert!(!prompts[2].contains("LEAK-"), "{}", prompts[2]);
    // Every solution holds its own file only.
    let judged = &script.judge_prompts()[0];
    for (own, others) in [
        ("note one", ["note two", "note three"]),
        ("note two", ["note one", "note three"]),
        ("note three", ["note one", "note two"]),
    ] {
        let part = judged
            .split("\n## Solution ")
            .skip(1)
            .find(|part| part.contains(own))
            .unwrap();
        assert!(!others.iter().any(|o| part.contains(o)), "{part}");
    }
}

#[tokio::test]
async fn the_picked_attempt_is_merged_and_the_others_leave_nothing() {
    let dir = repo(&[]);
    let script = Script::new(two_notes(), |prompt| choose(prompt, "note two"));

    let result = run(&plan(vec![unit("a")], 2), dir.path(), &script).await.unwrap();

    assert!(result.success, "{}", summary(&result));
    assert!(dir.path().join("out/second.md").exists());
    assert!(!dir.path().join("out/first.md").exists());
    let manifest = &result.manifests[0];
    assert_eq!(manifest.branch.as_deref(), Some("gaviero/a"));
    assert_eq!(manifest.modified_files, [Path::new("out/second.md")]);
    let text = summary(&result);
    assert!(text.contains("2 of 2 attempts passed, attempt 2 taken — it is complete"), "{text}");
    let output = manifest.output.as_deref().unwrap_or_default();
    assert!(output.contains("SECOND-SAYS"), "the picked agent's own answer: {output}");
    assert_only_main_is_left(dir.path());
}

#[tokio::test]
async fn agents_of_one_tier_get_their_attempts_side_by_side() {
    let dir = repo(&[]);
    let mut other = unit("b");
    other.scope.owned_paths = vec!["docs/".into()];
    let mut first = unit("a");
    first.scope.owned_paths = vec!["out/".into()];
    // Every attempt of both agents writes the same file, so no judge is asked.
    let script = Script::new(vec![writes(&[("out/same.md", "same")], "done")], no_judge);

    let result = run(&plan(vec![first, other], 2), dir.path(), &script).await.unwrap();

    assert_eq!(script.agent_prompts().len(), 4);
    assert_eq!(result.manifests.len(), 2);
    for manifest in &result.manifests {
        let text = manifest.summary.as_deref().unwrap_or_default();
        assert!(text.contains("made the same change"), "{text}");
    }
    assert_only_main_is_left(dir.path());
}

/// The crate the check is run in: its test passes only with the right number.
const CRATE: &[(&str, &str)] = &[
    (
        "Cargo.toml",
        "[package]\nname = \"best_of_probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    ),
    ("Cargo.lock", "version = 3\n\n[[package]]\nname = \"best_of_probe\"\nversion = \"0.1.0\"\n"),
    ("src/lib.rs", "pub fn answer() -> u32 {\n    0\n}\n"),
    (
        "tests/answer.rs",
        "#[test]\nfn it_is_right() {\n    assert_eq!(best_of_probe::answer(), 42);\n}\n",
    ),
];

/// A repository with that crate. The check after the merge builds inside it and
/// not where the user's cargo config says: tests run side by side, and cargo
/// would mix up their crates.
fn crate_repo() -> tempfile::TempDir {
    let dir = repo(CRATE);
    std::fs::create_dir(dir.path().join(".cargo")).unwrap();
    let config = "[build]\ntarget-dir = \"target\"\n";
    std::fs::write(dir.path().join(".cargo/config.toml"), config).unwrap();
    dir
}

fn answers(n: u32) -> Option<String> {
    let code = format!("pub fn answer() -> u32 {{\n    {n}\n}}");
    writes(&[("src/lib.rs", &code)], "ALL-TESTS-PASS")
}

#[tokio::test]
async fn an_attempt_that_fails_the_check_is_dropped() {
    let dir = crate_repo();
    // The first one lies about its tests.
    let script = Script::new(vec![answers(41), answers(42)], no_judge);
    let mut plan = plan(vec![unit("a")], 2);
    plan.verification_config.test = true;

    let result = run(&plan, dir.path(), &script).await.unwrap();

    assert!(result.success, "{}", summary(&result));
    let text = summary(&result);
    assert!(text.contains("1 of 2 attempts passed, attempt 2 taken"), "{text}");
    assert!(text.contains("Dropped: attempt 1: cargo test failed"), "{text}");
    let merged = std::fs::read_to_string(dir.path().join("src/lib.rs")).unwrap();
    assert!(merged.contains("42"), "{merged}");
    assert_only_main_is_left(dir.path());
}

/// Two agents of one tier are checked at the same time. Built into one folder,
/// the code of one would be judged by the tests of the other.
#[tokio::test]
async fn a_check_never_gets_another_agents_build() {
    let dir = crate_repo();
    let mut right = unit("right");
    right.scope.owned_paths = vec!["src/".into()];
    right.coordinator_instructions = "RIGHT-MARK".into();
    // Leaves the wrong answer of the repository as it is.
    let mut idle = unit("idle");
    idle.scope.owned_paths = vec!["out/".into()];
    idle.coordinator_instructions = "IDLE-MARK".into();
    let mut script = Script::new(vec![None], no_judge);
    script.by_mark = vec![
        ("RIGHT-MARK", answers(42)),
        ("IDLE-MARK", writes(&[("out/note.md", "note")], "ALL-TESTS-PASS")),
    ];
    let mut plan = plan(vec![right, idle], 2);
    plan.verification_config.test = true;

    let result = run(&plan, dir.path(), &script).await.unwrap();

    let of = |id: &str| result.manifests.iter().find(|m| m.work_unit_id == id).unwrap();
    let text = of("right").summary.as_deref().unwrap_or_default();
    assert!(text.contains("2 of 2 attempts passed"), "{text}");
    let text = of("idle").summary.as_deref().unwrap_or_default();
    assert!(text.contains("no attempt passed"), "{text}");
    assert_eq!(text.matches("cargo test failed").count(), 2, "{text}");
    // Their build folders are gone.
    let shared = WorktreeManager::new(dir.path().to_path_buf()).cargo_target_dir();
    for entry in std::fs::read_dir(shared.parent().unwrap()).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        assert!(!name.starts_with(".cargo-target."), "{name}");
    }
}

#[tokio::test]
async fn the_judge_prompt_does_not_name_attempts() {
    let dir = repo(&[]);
    let script = Script::new(two_notes(), |prompt| choose(prompt, "note one"));

    let result = run(&plan(vec![unit("a")], 2), dir.path(), &script).await.unwrap();

    assert!(result.success, "{}", summary(&result));
    let prompts = script.judge_prompts();
    assert_eq!(prompts.len(), 1);
    let prompt = &prompts[0];
    assert!(prompt.contains(TASK), "{prompt}");
    assert!(prompt.contains("\n## Solution A\n") && prompt.contains("\n## Solution B\n"), "{prompt}");
    assert!(prompt.contains("+note one") && prompt.contains("+note two"), "{prompt}");
    let lower = prompt.to_lowercase();
    // No number, no branch, no cost, and nothing an agent said about its work.
    for hint in ["attempt", ".try", "gaviero/", "cost", "usd", "first-says", "second-says"] {
        assert!(!lower.contains(hint), "`{hint}` in: {prompt}");
    }
}

#[tokio::test]
async fn an_unusable_verdict_falls_back_to_the_first_survivor() {
    let dir = repo(&[]);
    let script = Script::new(two_notes(), |_| "Both are fine, really.".to_string());

    let result = run(&plan(vec![unit("a")], 2), dir.path(), &script).await.unwrap();

    assert!(result.success, "{}", summary(&result));
    assert_eq!(script.judge_prompts().len(), 1);
    let text = summary(&result);
    assert!(text.contains("attempt 1 taken — the first that passed"), "{text}");
    assert!(text.contains("no usable answer"), "{text}");
    assert!(dir.path().join("out/first.md").exists());
    assert!(!dir.path().join("out/second.md").exists());
}

#[tokio::test]
async fn one_survivor_needs_no_judge() {
    let dir = repo(&[]);
    let script = Script::new(vec![None, two_notes()[1].clone()], no_judge);

    let result = run(&plan(vec![unit("a")], 2), dir.path(), &script).await.unwrap();

    assert!(result.success, "{}", summary(&result));
    assert!(script.judge_prompts().is_empty());
    let text = summary(&result);
    assert!(text.contains("1 of 2 attempts passed, attempt 2 taken — the only one"), "{text}");
    assert!(dir.path().join("out/second.md").exists());
}

/// The work of attempts that only failed the check is not thrown away.
#[tokio::test]
async fn without_a_survivor_the_agent_fails_and_the_work_is_kept() {
    let dir = crate_repo();
    let script = Script::new(vec![answers(41)], no_judge);
    let mut plan = plan(vec![unit("a")], 2);
    plan.verification_config.test = true;

    let result = run(&plan, dir.path(), &script).await.unwrap();

    assert!(!result.success);
    let text = summary(&result);
    assert!(text.contains("no attempt passed"), "{text}");
    for branch in ["gaviero/a.try1", "gaviero/a.try2"] {
        assert!(text.contains(branch), "{text}");
        assert!(git(dir.path(), &["show", &format!("{branch}:src/lib.rs")]).contains("41"));
    }
    let main = std::fs::read_to_string(dir.path().join("src/lib.rs")).unwrap();
    assert!(!main.contains("41"), "{main}");
}

#[tokio::test]
async fn no_repository_is_a_clear_error() {
    let dir = tempfile::tempdir().unwrap();
    let script = Script::new(two_notes(), no_judge);

    let error = run(&plan(vec![unit("a")], 2), dir.path(), &script).await.unwrap_err();

    let text = format!("{error:#}");
    assert!(text.contains("best_of_2") && text.contains("a git repository"), "{text}");
    assert!(script.agent_prompts().is_empty(), "no agent was started");
}

#[tokio::test]
async fn max_parallel_one_is_a_clear_error() {
    let dir = repo(&[]);
    let script = Script::new(two_notes(), no_judge);
    let mut plan = plan(vec![unit("a")], 2);
    plan.max_parallel = Some(1);

    let error = run(&plan, dir.path(), &script).await.unwrap_err();

    let text = format!("{error:#}");
    assert!(text.contains("best_of_2") && text.contains("`max_parallel`"), "{text}");
    assert!(script.agent_prompts().is_empty(), "no agent was started");
}

#[tokio::test]
async fn loop_agents_get_one_attempt_per_pass() {
    let dir = repo(&[]);
    let script = Script::new(two_notes(), no_judge);
    let mut plan = plan(vec![unit("a")], 3);
    plan.loop_configs = vec![LoopConfig {
        agent_ids: vec!["a".into()],
        until: LoopUntilCondition::Command("exit 1".to_string()),
        max_iterations: 2,
        iter_start: 1,
        strict_judge: true,
        stability: 1,
        judge_timeout_secs: 60,
        branch_chain: Default::default(),
        consensus_mode: Default::default(),
        verdict_output_dir: None,
        irreconcilable_after: 2,
        baseline_units: Vec::new(),
        on_exhausted: Default::default(),
    }];

    run(&plan, dir.path(), &script).await.unwrap();

    assert_eq!(script.agent_prompts().len(), 2, "two passes, one attempt each");
}
