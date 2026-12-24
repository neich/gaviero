//! A loop's judge gets the diff of what the loop really changed, through the
//! real `swarm::pipeline::execute` path: the tests read it back from the
//! prompt the mock server received.

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;

use gaviero_core::observer::{AcpObserver, SwarmObserver};
use gaviero_core::repo_map::SpecificityConfig;
use gaviero_core::swarm::models::{AgentStatus, SwarmResult, WorkUnit};
use gaviero_core::swarm::pipeline::{SwarmConfig, execute};
use gaviero_core::swarm::plan::{CompiledPlan, ExecutionMode, LoopConfig, LoopUntilCondition};
use gaviero_core::types::{FileScope, ModelTier, PrivacyLevel};
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const WRITER: &str = "WRITER-MARKER";
const JUDGE: &str = "JUDGE-MARKER";

#[allow(deprecated)]
fn unit(id: &str, prompt: &str, owned: &[&str], produces: &[&str]) -> WorkUnit {
    let strings = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    WorkUnit {
        id: id.to_string(),
        description: format!("test unit {id}"),
        scope: FileScope {
            owned_paths: strings(owned),
            read_only_paths: vec![],
            interface_contracts: HashMap::new(),
        },
        produces_json: vec![],
        produces: strings(produces),
        depends_on: vec![],
        backend: Default::default(),
        model: Some("ollama:qwen".to_string()),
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

fn judged_loop(max_iterations: u32) -> LoopConfig {
    LoopConfig {
        agent_ids: vec!["writer".to_string()],
        until: LoopUntilCondition::Agent("reviewer".to_string()),
        max_iterations,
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

fn config_for(workspace: &Path, ollama_url: &str, worktrees: bool) -> SwarmConfig {
    SwarmConfig {
        execution_mode: ExecutionMode::Repo,
        max_parallel: if worktrees { 2 } else { 1 },
        workspace_root: workspace.to_path_buf(),
        model: "ollama:qwen".to_string(),
        ollama_base_url: Some(ollama_url.to_string()),
        use_worktrees: worktrees,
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

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git");
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

/// A folder holding `src/lib.rs`, committed when `with_git`.
fn workspace(with_git: bool) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::create_dir_all(dir.path().join("out")).unwrap();
    std::fs::write(dir.path().join("src/lib.rs"), "fn old() {}\n").unwrap();
    if with_git {
        git(dir.path(), &["init", "-q", "-b", "main"]);
        git(dir.path(), &["config", "user.name", "Test"]);
        git(dir.path(), &["config", "user.email", "test@test.com"]);
        git(dir.path(), &["config", "core.autocrlf", "false"]);
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-q", "-m", "start"]);
    }
    dir
}

/// Text of an agent that writes these files.
fn files(list: &[(&str, &str)]) -> String {
    list.iter()
        .map(|(path, content)| format!("<file path=\"{path}\">\n{content}\n</file>\n"))
        .collect()
}

/// Run the loop with one answer per pass and return every prompt the judge
/// got. The judge refuses every pass, so all of them run.
async fn judge_prompts(dir: &Path, passes: &[String], worktrees: bool) -> Vec<String> {
    let server = MockServer::start().await;
    let respond = |text: &str| {
        ResponseTemplate::new(200)
            .set_body_string(ndjson(text))
            .insert_header("content-type", "application/x-ndjson")
    };
    Mock::given(method("POST"))
        .and(path("/api/chat"))
        .and(body_string_contains(JUDGE))
        .respond_with(respond(r#"{"verdict":"fail","reason":"not yet"}"#))
        .mount(&server)
        .await;
    for (i, pass) in passes.iter().enumerate() {
        Mock::given(method("POST"))
            .and(path("/api/chat"))
            .and(body_string_contains(format!("{WRITER} pass {} ", i + 1)))
            .respond_with(respond(pass))
            .mount(&server)
            .await;
    }

    let writer = unit(
        "writer",
        &format!("{WRITER} pass {{{{ITER}}}} of the loop"),
        &["src/", "out/", ".env"],
        &["out/note-{{ITER}}.md"],
    );
    let judge = unit("reviewer", &format!("{JUDGE}\n{{{{ITER_EVIDENCE}}}}\nEND"), &[], &[]);
    let mut plan = CompiledPlan::from_work_units(vec![writer], Some(1));
    plan.loop_judge_units = vec![judge];
    plan.loop_configs = vec![judged_loop(passes.len() as u32)];
    execute(
        &plan,
        &config_for(dir, &server.uri(), worktrees),
        None,
        None,
        &QuietObserver,
        |_id: &str| -> Box<dyn AcpObserver> { Box::new(NoopAcpObserver) },
    )
    .await
    .expect("execute");

    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .map(|req| serde_json::from_slice::<serde_json::Value>(&req.body).expect("json"))
        .map(|body| {
            body["messages"]
                .as_array()
                .expect("messages")
                .iter()
                .filter_map(|m| m["content"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .filter(|prompt| prompt.contains(JUDGE))
        .collect()
}

#[tokio::test]
async fn the_judge_sees_the_diff_of_the_loop() {
    let dir = workspace(true);
    let prompts = judge_prompts(
        dir.path(),
        &[
            files(&[
                ("src/lib.rs", "fn first() {} // {{ATTEMPTS}}"),
                ("src/extra.rs", "fn extra() {}"),
                ("out/note-1.md", "CLAIM: all is fixed"),
            ]),
            files(&[("out/note-2.md", "CLAIM: now it is")]),
        ],
        false,
    )
    .await;
    assert_eq!(prompts.len(), 2);
    for prompt in &prompts {
        // Also in pass 2, whose agent did not touch the code again.
        assert!(prompt.contains("\n-fn old() {}\n"), "{prompt}");
        assert!(prompt.contains("+++ b/src/extra.rs"), "{prompt}");
        assert!(prompt.contains("+fn first() {} // {{ATTEMPTS}}"), "left as it is: {prompt}");
        let (code, claim) = (prompt.find("+fn extra()"), prompt.find("+CLAIM"));
        assert!(code.unwrap() < claim.unwrap(), "the agent's note comes after the code");
        assert!(prompt.contains("is a claim to check"), "{prompt}");
    }
    assert!(!prompts[0].contains("now it is"));
    assert!(prompts[1].contains("+CLAIM: now it is"));
}

#[tokio::test]
async fn the_judge_sees_the_diff_of_an_agent_in_its_own_worktree() {
    let dir = workspace(true);
    let prompts = judge_prompts(
        dir.path(),
        &[files(&[
            ("src/lib.rs", "fn on_the_branch() {}"),
            ("out/note-1.md", "CLAIM: done"),
        ])],
        true,
    )
    .await;
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].contains("+fn on_the_branch() {}"), "{}", prompts[0]);
}

#[tokio::test]
async fn without_git_the_judge_gets_the_file_list() {
    let dir = workspace(false);
    let prompts = judge_prompts(
        dir.path(),
        &[files(&[
            ("src/lib.rs", "fn first() {}"),
            ("out/note-1.md", "CLAIM: done"),
        ])],
        false,
    )
    .await;
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].contains("There is no diff"), "{}", prompts[0]);
    assert!(prompts[0].contains("- src/lib.rs"), "{}", prompts[0]);
    assert!(!prompts[0].contains("+fn first"), "{}", prompts[0]);
}

#[tokio::test]
async fn a_protected_file_is_named_but_not_shown() {
    let dir = workspace(true);
    std::fs::create_dir_all(dir.path().join(".gaviero")).unwrap();
    // Agents may write it here, but may not read it.
    std::fs::write(
        dir.path().join(".gaviero/settings.json"),
        r#"{"agent": {"permissions": {"read": {"deny": ["src/keys/**"]}}}}"#,
    )
    .unwrap();
    let prompts = judge_prompts(
        dir.path(),
        &[files(&[
            ("src/keys/service.txt", "HIDDEN-VALUE"),
            ("src/lib.rs", "fn first() {}"),
            ("out/note-1.md", "CLAIM: done"),
        ])],
        false,
    )
    .await;
    assert_eq!(prompts.len(), 1);
    assert!(
        prompts[0].contains("- src/keys/service.txt (protected, not shown)"),
        "{}",
        prompts[0]
    );
    assert!(!prompts[0].contains("HIDDEN-VALUE"), "{}", prompts[0]);
    assert!(prompts[0].contains("+fn first() {}"), "{}", prompts[0]);
}

#[tokio::test]
async fn a_long_diff_is_capped() {
    let dir = workspace(true);
    let long = "// a line that is not very short — but there are many\n".repeat(3000);
    let prompts = judge_prompts(
        dir.path(),
        &[files(&[("src/lib.rs", &long), ("out/note-1.md", "CLAIM: done")])],
        false,
    )
    .await;
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].contains("The diff was cut at 20 KB"), "{}", prompts[0].len());
    let evidence = prompts[0].split("### Changes made by this loop").nth(1).unwrap();
    let evidence = evidence.split("\nEND").next().unwrap();
    assert!((20_000..23_000).contains(&evidence.len()), "{}", evidence.len());
}
