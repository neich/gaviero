//! `gaviero-cli --write-tracer` run as gaviero runs it: beside an agent's
//! processes, with the traces in a claim journal.
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gaviero_core::turn_capture::walk::CaptureScope;
use gaviero_core::write_claims::{ClaimJournal, ClaimWriter, TraceState, WriterKind};
use gaviero_core::write_trace::TraceLine;

struct Fx {
    _tmp: tempfile::TempDir,
    journal: ClaimJournal,
    ws: PathBuf,
}

fn fx() -> Fx {
    let tmp = tempfile::tempdir().unwrap();
    let top = std::fs::canonicalize(tmp.path()).unwrap();
    let ws = top.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    Fx {
        journal: ClaimJournal::at(top.join("claims")),
        ws,
        _tmp: tmp,
    }
}

impl Fx {
    /// A writer whose processes the real helper traces.
    fn traced_writer(&self, id: &str) -> Arc<ClaimWriter> {
        let writer = self
            .journal
            .register(id, WriterKind::ChatTurn, id, vec![self.ws.clone()])
            .unwrap();
        let scope = CaptureScope {
            roots: vec![self.ws.clone()],
            ..CaptureScope::default()
        };
        let helper = Path::new(env!("CARGO_BIN_EXE_gaviero-cli"));
        assert!(writer.start_tracing_from(helper, &scope));
        writer
    }

    /// The workspace files the writer's trace names.
    fn touched(&self, id: &str) -> BTreeSet<String> {
        let root = format!("{}/", self.ws.display());
        let snapshot = self.journal.snapshot(0);
        let writer = snapshot.writers.iter().find(|w| w.info.id == id).unwrap();
        writer
            .trace
            .iter()
            .filter_map(|line| match line {
                TraceLine::Touch { key, .. } => Some(key.strip_prefix(&root).unwrap().to_string()),
                _ => None,
            })
            .collect()
    }
}

async fn run(writer: Option<&ClaimWriter>, dir: &Path, script: &str) {
    let mut cmd = tokio::process::Command::new("bash");
    cmd.arg("-c").arg(script).current_dir(dir);
    if let Some(writer) = writer {
        writer.trace_command(&mut cmd);
    }
    let out = cmd.output().await.unwrap();
    assert!(out.status.success(), "{out:?}");
}

/// `false` when the tests themselves are being traced.
fn is_traced(writer: &ClaimWriter) -> bool {
    match writer.trace_state() {
        TraceState::Complete => true,
        TraceState::Incomplete(why) if why.contains("ran untraced") => {
            println!("skipped: this process is already traced");
            false
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn the_real_helper_records_two_agents_apart() {
    let fx = fx();
    std::fs::write(fx.ws.join("shared.txt"), "one\ntwo\nthree\n").unwrap();
    let (a, b) = (fx.traced_writer("a"), fx.traced_writer("b"));
    let script = |name: &str, line: &str| {
        format!("echo x > {name}.txt; for i in 1 2 3; do sed -i 's/{line}/{line}{name}/' shared.txt; sleep 0.1; done")
    };
    let (script_a, script_b) = (script("a", "one"), script("b", "three"));
    tokio::join!(run(Some(&a), &fx.ws, &script_a), run(Some(&b), &fx.ws, &script_b));
    if !is_traced(&a) || !is_traced(&b) {
        return;
    }
    for (own, other) in [("a", "b"), ("b", "a")] {
        let got = fx.touched(own);
        assert!(got.contains("shared.txt") && got.contains(&format!("{own}.txt")), "{got:?}");
        assert!(!got.contains(&format!("{other}.txt")), "{own} did not write that: {got:?}");
    }
}

/// The helpers this test process started that still run.
fn helpers() -> BTreeSet<u32> {
    let mut found = BTreeSet::new();
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        let read = |name: &str| std::fs::read_to_string(entry.path().join(name)).unwrap_or_default();
        let parent = read("stat")
            .rsplit(')')
            .next()
            .and_then(|rest| rest.split_whitespace().nth(1)?.parse::<u32>().ok());
        if read("cmdline").contains("--write-tracer")
            && parent.is_some_and(|p| p == 1 || p == std::process::id())
        {
            found.insert(pid);
        }
    }
    found
}

#[tokio::test]
async fn the_helper_ends_with_its_last_process() {
    let fx = fx();
    let others = helpers();
    let writer = fx.traced_writer("a");
    // Other tests of this file start helpers, too: look at the new ones only,
    // and wait until they are all gone.
    let started: BTreeSet<u32> = helpers().difference(&others).copied().collect();
    assert!(!started.is_empty());
    let script = "setsid sleep 0.5 </dev/null >/dev/null 2>&1 & echo x > a.txt";
    run(Some(&writer), &fx.ws, script).await;
    if !is_traced(&writer) {
        return;
    }
    writer.finish();
    assert!(!helpers().is_disjoint(&started), "something it traces still runs");
    let until = Instant::now() + Duration::from_secs(10);
    while !helpers().is_disjoint(&started) {
        assert!(Instant::now() < until, "still running: {:?}", helpers());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[ignore = "a measurement"]
#[tokio::test]
async fn tracing_overhead() {
    let fx = fx();
    let writer = fx.traced_writer("a");
    let script = "python3 -c \"
import os
for i in range(20000):
    os.close(os.open('f', os.O_CREAT | os.O_WRONLY))
    os.unlink('f')\"";
    let timed = async |writer: Option<&ClaimWriter>| {
        let start = Instant::now();
        run(writer, &fx.ws, script).await;
        start.elapsed()
    };
    let plain = timed(None).await;
    let traced = timed(Some(&writer)).await;
    println!("20000 files created and removed: {plain:?} untraced, {traced:?} traced");
    if !is_traced(&writer) {
        return;
    }
    assert!(traced < plain * 2 + Duration::from_secs(1));
}
