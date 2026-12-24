//! End-to-end CLI tests for the `--history` per-turn reader.
//!
//! A fixture log is written through the same `HistoryRecorder` the TUI uses,
//! into `<tempdir>/.gaviero/history/turns.ndjson`; the binary must read it
//! back through the shared reader in every output mode. No network, no ONNX.

use std::process::{Command, Output};

use gaviero_core::history::{
    HistoryKind, HistoryRecorder, ProviderUsage, ToolOutput, TurnEnd, TurnStart,
    memory_injection_record, tool_call_record,
};

fn gaviero_cli() -> std::path::PathBuf {
    // CARGO_BIN_EXE_<name> is set by Cargo for integration tests.
    std::path::PathBuf::from(env!("CARGO_BIN_EXE_gaviero-cli"))
}

fn start(prompt: &str) -> TurnStart {
    TurnStart {
        provider: "claude".into(),
        model: "claude:sonnet".into(),
        conv_title: Some("history cli".into()),
        workspace_root: ".".into(),
        prompt: prompt.into(),
        prompt_bytes: 0,
        prompt_truncated: false,
        input_tokens_est: None,
        estimator: None,
        after_reset: false,
        model_resolved: None,
        harness: None,
        queue_item: None,
        skills: Vec::new(),
    }
}

/// One complete Claude-shaped turn and one cancelled turn.
fn fixture() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().expect("tempdir");
    let r = HistoryRecorder::for_workspace(tmp.path());
    r.begin_turn("c1", "c1-100", start("explain the token estimator"), false);
    r.tool_started("c1-100", "Read src/tokens.rs");
    r.tool_completed(
        "c1-100",
        tool_call_record(
            "Read",
            Some("toolu_1".into()),
            Some(9),
            Some(serde_json::json!({"file_path": "src/tokens.rs"})),
            ToolOutput::Full {
                content: "pub fn estimate_text_tokens".into(),
                is_error: false,
            },
            Some("Read src/tokens.rs".into()),
        ),
    );
    r.push(
        "c1-100",
        HistoryKind::MemoryInjection(memory_injection_record(
            1,
            4,
            40,
            2000,
            Some("<project_memory>words×1.3</project_memory>".into()),
            None,
        )),
    );
    r.note_usage(
        "c1-100",
        ProviderUsage {
            input_tokens: 5,
            cache_creation_input_tokens: 340,
            cache_read_input_tokens: 12_000,
            output_tokens: 1_204,
        },
    );
    r.end_turn("c1-100", TurnEnd::new(false, None, 0));
    r.begin_turn("c1", "c1-200", start("never mind"), false);
    r.end_turn("c1-200", TurnEnd::new(true, None, 0));
    tmp
}

fn run(repo: &std::path::Path, extra: &[&str]) -> Output {
    Command::new(gaviero_cli())
        .arg("--repo")
        .arg(repo)
        .arg("--history")
        .args(extra)
        .output()
        .expect("spawn gaviero-cli")
}

fn stdout_of(output: &Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    assert!(
        output.status.success(),
        "gaviero-cli failed:\nstdout: {stdout}\nstderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
}

#[test]
fn summary_lists_turns_with_labelled_numbers() {
    let tmp = fixture();
    let out = stdout_of(&run(tmp.path(), &[]));
    assert!(out.contains("History — 2 turn(s)"), "{out}");
    assert!(out.contains("turn c1-100"), "{out}");
    assert!(out.contains("cancelled"), "{out}");
    assert!(out.contains("1 call(s)"), "{out}");
    // exact prefix = 5 + 340 + 12,000
    assert!(out.contains("exact 12,345 in / 1,204 out"), "{out}");
    assert!(out.contains("~ = estimate"), "{out}");
}

#[test]
fn summary_shows_the_model_sent_and_the_harness() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let r = HistoryRecorder::for_workspace(tmp.path());
    let mut begin = start("which model is this");
    begin.model = "claude:opus".into();
    begin.model_resolved = Some("claude:claude-opus-5-5".into());
    begin.harness = Some(gaviero_core::harness::HarnessStamp {
        build: "f7ae50a2-dirty".into(),
        editor_prompt: "0123456789ab".into(),
        instructions: None,
    });
    r.begin_turn("c1", "c1-100", begin, false);
    r.note_model_reported("c1-100", "claude-opus-5-5");
    r.end_turn("c1-100", TurnEnd::new(false, None, 0));

    let out = stdout_of(&run(tmp.path(), &[]));
    assert!(
        out.contains("  model   claude:claude-opus-5-5 · reported claude-opus-5-5\n"),
        "{out}"
    );
    assert!(
        out.contains(
            "  harness build f7ae50a2-dirty · editor prompt 0123456789ab · no GAVIERO.md\n"
        ),
        "{out}"
    );

    assert!(!out.contains("  skills  "), "a turn without skills names none: {out}");

    // A turn from an older build renders as before.
    let older = fixture();
    let out = stdout_of(&run(older.path(), &[]));
    assert!(!out.contains("  model   ") && !out.contains("  harness "), "{out}");
}

#[test]
fn summary_names_the_skills_of_a_turn() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let r = HistoryRecorder::for_workspace(tmp.path());
    let mut begin = start("$gated-batch go");
    let skill = |name: &str, by_path| gaviero_core::history::SkillUse { name: name.into(), by_path };
    begin.skills = vec![skill("gated-batch", false), skill("lint", true)];
    r.begin_turn("c1", "c1-100", begin, false);
    r.end_turn("c1-100", TurnEnd::new(false, None, 0));

    let out = stdout_of(&run(tmp.path(), &[]));
    assert!(out.contains("  skills  gated-batch, lint (by path)\n"), "{out}");
}

#[test]
fn turn_dump_prints_every_record_of_that_turn() {
    let tmp = fixture();
    let out = stdout_of(&run(tmp.path(), &["--history-turn", "c1-100"]));
    assert!(!out.contains("turn c1-200"), "{out}");
    for kind in ["turn_start", "tool_call", "memory_injection", "turn_end"] {
        assert!(out.contains(kind), "missing {kind}: {out}");
    }
    assert!(out.contains("pub fn estimate_text_tokens"), "{out}");
}

#[test]
fn json_mode_is_raw_ndjson() {
    let tmp = fixture();
    let out = stdout_of(&run(tmp.path(), &["--history-json", "--history-last", "1"]));
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(
        lines.len(),
        2,
        "turn_start + turn_end of the newest turn: {out}"
    );
    for line in lines {
        let v: serde_json::Value = serde_json::from_str(line).expect("valid JSON line");
        assert_eq!(v["turn_id"], "c1-200");
    }
}

#[test]
fn stats_aggregate_by_provider() {
    let tmp = fixture();
    let out = stdout_of(&run(tmp.path(), &["--history-stats"]));
    assert!(out.contains("History stats — 2 turn(s)"), "{out}");
    assert!(out.contains("1 complete · 1 cancelled"), "{out}");
    assert!(out.lines().any(|l| l.starts_with("claude")), "{out}");
}

/// Two builds and a turn from before the stamps. The newer build has one
/// reverted file and one failed tool call.
#[test]
fn stats_group_by_harness_and_model() {
    use gaviero_core::history::{ReviewDecision, TurnReview};

    let tmp = tempfile::tempdir().expect("tempdir");
    let r = HistoryRecorder::for_workspace(tmp.path());
    let turn = |id: &str, build: Option<&str>, tool_errors: &[bool], files: &[&str]| {
        let mut begin = start("do it");
        if let Some(build) = build {
            begin.model_resolved = Some("claude:claude-opus-5-6".into());
            begin.harness = Some(gaviero_core::harness::HarnessStamp {
                build: build.into(),
                editor_prompt: "0123456789ab".into(),
                instructions: None,
            });
        }
        r.begin_turn("c1", id, begin, false);
        for &is_error in tool_errors {
            let output = ToolOutput::Full {
                content: "text".into(),
                is_error,
            };
            r.tool_completed(id, tool_call_record("Bash", None, None, None, output, None));
        }
        r.end_turn(id, TurnEnd::new(false, None, 0));
        let decisions = files
            .iter()
            .enumerate()
            .map(|(i, result)| ReviewDecision {
                path: format!("f{i}.rs"),
                result: result.to_string(),
                detail: None,
            })
            .collect();
        r.push_after_turn(Some("c1"), id, HistoryKind::TurnReview(TurnReview { decisions }));
    };
    turn("t0", None, &[true], &["kept"]);
    turn("t1", Some("aaaa1111"), &[], &["kept", "kept"]);
    turn("t2", Some("bbbb2222"), &[false, true, false, false], &["kept", "reverted"]);
    turn("t3", Some("bbbb2222"), &[], &["reverted_hunks"]);

    let out = stdout_of(&run(tmp.path(), &["--history-stats"]));
    let row = |build: &str| -> Vec<String> {
        out.lines()
            .find(|l| l.starts_with(build))
            .unwrap_or_else(|| panic!("no row {build}: {out}"))
            .split_whitespace()
            .map(str::to_string)
            .collect()
    };
    let model = "claude:claude-opus-5-6";
    // turns, kept, reverted, partly, errors/known, rate
    assert_eq!(
        row("aaaa1111"),
        ["aaaa1111", "0123456789ab", "none", model, "1", "2", "0", "0", "0/0", "—"],
        "{out}"
    );
    assert_eq!(
        row("bbbb2222"),
        ["bbbb2222", "0123456789ab", "none", model, "2", "1", "1", "1", "1/4", "25.0%"],
        "{out}"
    );
    assert!(row("(before stamps)").ends_with(&["1/1".into(), "100.0%".into()]), "{out}");
    assert!(out.contains("observational"), "{out}");
    // The table by provider is still there, and comes first.
    assert!(out.find("provider").unwrap() < out.find("aaaa1111").unwrap(), "{out}");
}

#[test]
fn unknown_turn_fails_and_missing_log_does_not() {
    let tmp = fixture();
    let output = run(tmp.path(), &["--history-turn", "nope"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("no turn `nope`"));

    let empty = tempfile::tempdir().expect("tempdir");
    let out = stdout_of(&run(empty.path(), &[]));
    assert!(out.contains("No history turns"), "{out}");
}
