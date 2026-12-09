//! Eval harness on the production chat retrieval path
//! (`memory::eval_harness`), run on the lifecycle fixture.
//!
//! The fixture needs no source files: its memories are `{"seed": …}` lines.
//! Needs the ONNX embedder and reranker models, so it is ignored by default.

use std::path::PathBuf;

use gaviero_core::memory::eval::load_fixture;
use gaviero_core::memory::{HarnessConfig, load_seeds, run_harness_cases};

fn lifecycle_fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("eval/lifecycle.jsonl")
}

/// Superseded, soft-deleted and summary memories never reach the chat
/// block, and every case's own memory is among the first five injected.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires ONNX embedder + reranker models; run with `cargo test --test memory_eval_harness -- --ignored`"]
async fn lifecycle_fixture_never_injects_forbidden_memories() {
    let fixture = lifecycle_fixture();
    let cases = load_fixture(&fixture).expect("cases");
    let seeds = load_seeds(&fixture).expect("seeds");
    assert!(!cases.is_empty() && !seeds.is_empty());

    let mut cfg = tokio::task::spawn_blocking(HarnessConfig::builtin)
        .await
        .expect("config task")
        .expect("built-in config");
    // Top five only: a must-memory missing from five injected items is a miss.
    cfg.chat.max_items = 5;

    let source_root = tempfile::tempdir().expect("tempdir");
    let report = run_harness_cases(&cases, &seeds, source_root.path(), &cfg)
        .await
        .expect("harness run");

    assert_eq!(report.total, cases.len());
    assert_eq!(report.forbid_hit_rate, 0.0, "a forbidden memory was injected: {report:#?}");
    assert_eq!(
        report.under_retrieval, 0.0,
        "a case's memory is not in the first five: {report:#?}"
    );
}
