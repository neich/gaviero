use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

use super::*;
use crate::turn_capture::store::hash_bytes;
use crate::write_claims::claim_key;

/// A workspace and one trace of it, with the helper on a thread.
struct Fx {
    tmp: tempfile::TempDir,
    root: PathBuf,
    config: TraceConfig,
}

fn fx() -> Fx {
    let tmp = tempfile::tempdir().unwrap();
    let top = std::fs::canonicalize(tmp.path()).unwrap();
    let root = top.join("ws");
    std::fs::create_dir_all(&root).unwrap();
    let config = config(&top, &root, "a");
    Fx { tmp, root, config }
}

fn config(top: &Path, root: &Path, name: &str) -> TraceConfig {
    TraceConfig {
        version: TRACE_VERSION,
        trace_file: top.join(format!("{name}.trace.ndjson")),
        objects_dir: top.join(format!("{name}.objects")),
        roots: vec![root.to_path_buf()],
        excludes: Vec::new(),
        include_ignored: Vec::new(),
    }
}

fn command(dir: &Path, script: &str) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("bash");
    cmd.arg("-c").arg(script).current_dir(dir);
    cmd
}

/// Run `script` traced; `None` when the tests themselves are being traced.
async fn traced(t: &WriteTracer, dir: &Path, script: &str) -> Option<std::process::Output> {
    let mut cmd = command(dir, script);
    t.attach(&mut cmd);
    let out = cmd.output().await.unwrap();
    if t.status().unwrap().failed > 0 {
        println!("skipped: this process is already traced");
        return None;
    }
    assert!(out.status.success(), "{script}: {out:?}");
    Some(out)
}

fn lines(config: &TraceConfig) -> Vec<TraceLine> {
    std::fs::read_to_string(&config.trace_file)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// `(path under the root, before, is a folder)` of every touch, in order.
fn touches(fx: &Fx) -> Vec<(String, Before, bool)> {
    let root = format!("{}/", claim_key(&fx.root));
    lines(&fx.config)
        .into_iter()
        .filter_map(|l| match l {
            TraceLine::Touch { key, before, dir, .. } => {
                let rel = key.strip_prefix(&root).expect("a path in the workspace");
                Some((rel.to_string(), before, dir))
            }
            _ => None,
        })
        .collect()
}

fn hash(text: &str) -> Before {
    Before::Hash(hash_bytes(text.as_bytes()))
}

#[tokio::test]
async fn records_each_write_with_the_content_before_it() {
    let fx = fx();
    for (name, text) in [("a.txt", "one\n"), ("sed.txt", "x\n"), ("gone.txt", "g\n")] {
        std::fs::write(fx.root.join(name), text).unwrap();
    }
    std::fs::create_dir_all(fx.root.join("d")).unwrap();
    std::fs::write(fx.root.join("d/in.txt"), "in\n").unwrap();
    std::os::unix::fs::symlink("a.txt", fx.root.join("link.txt")).unwrap();
    std::os::unix::fs::symlink("late.txt", fx.root.join("dangling.txt")).unwrap();
    let t = WriteTracer::start_in_thread(&fx.config).unwrap();

    let steps = [
        "echo two >> a.txt",
        "echo three >> link.txt",
        "echo new > dangling.txt",
        "sed -i s/x/y/ sed.txt",
        "rm gone.txt",
        "python3 -c \"import os; os.rename('a.txt', 'b.txt')\"",
        "mv d e",
        "echo out > out.txt; { echo more > /dev/stdout; } >> out.txt",
    ];
    for step in steps {
        if traced(&t, &fx.root, step).await.is_none() {
            return;
        }
    }

    let got = touches(&fx);
    let of = |name: &str| -> Vec<Before> {
        got.iter().filter(|(p, ..)| p == name).map(|(_, b, _)| b.clone()).collect()
    };
    let grown = "one\ntwo\nthree\n";
    // Appended to twice, once through the link, then renamed away.
    assert_eq!(of("a.txt"), [hash("one\n"), hash("one\ntwo\n"), hash(grown)], "{got:?}");
    assert_eq!(of("link.txt"), [], "a link is not the file it leads to: {got:?}");
    assert_eq!(of("late.txt"), [Before::Absent], "written through the link: {got:?}");
    assert_eq!(of("sed.txt"), [hash("x\n")], "replaced by a rename: {got:?}");
    assert_eq!(of("gone.txt"), [hash("g\n")]);
    assert_eq!(of("b.txt"), [Before::Absent]);
    assert_eq!(of("out.txt").first(), Some(&Before::Absent));
    assert_eq!(of("out.txt").last(), Some(&hash("out\n")), "/dev/stdout is the file: {got:?}");
    let folders: Vec<&str> = got.iter().filter(|t| t.2).map(|t| t.0.as_str()).collect();
    assert_eq!(folders, ["d", "e"], "both names of the renamed folder");

    for text in ["one\n", "one\ntwo\n", grown, "x\n", "g\n"] {
        let object = fx.config.objects_dir.join(hash_bytes(text.as_bytes()));
        assert_eq!(std::fs::read_to_string(object).unwrap(), text);
    }
    assert_eq!(
        t.status().unwrap(),
        TraceStatus { attached: steps.len() as u32, failed: 0, lost: None }
    );
}

#[tokio::test]
async fn reads_and_paths_outside_leave_no_line() {
    let fx = fx();
    std::fs::write(fx.root.join("a.txt"), "a\n").unwrap();
    let t = WriteTracer::start_in_thread(&fx.config).unwrap();
    let script = "cat a.txt; ls; echo x > ../outside.txt; mkdir -p .git .gaviero n; \
                  echo x > .git/index; echo x > .gaviero/state; echo x > /dev/null; rmdir n";
    if traced(&t, &fx.root, script).await.is_none() {
        return;
    }
    assert!(fx.tmp.path().join("outside.txt").exists());
    assert_eq!(lines(&fx.config), []);
}

#[tokio::test]
async fn an_ignored_folder_is_noted_once_and_never_read() {
    let fx = fx();
    std::fs::write(fx.root.join(".gitignore"), "target/\n").unwrap();
    std::fs::create_dir_all(fx.root.join("target/deep")).unwrap();
    std::fs::write(fx.root.join("target/deep/x"), "secret").unwrap();
    let t = WriteTracer::start_in_thread(&fx.config).unwrap();
    let script = "for i in 1 2 3; do echo $i > target/deep/x; echo $i > target/$i; done";
    if traced(&t, &fx.root, script).await.is_none() {
        return;
    }
    let got = lines(&fx.config);
    let target = claim_key(&fx.root.join("target"));
    assert!(
        matches!(got.as_slice(), [TraceLine::Ignored { key, .. }] if *key == target),
        "{got:?}"
    );
    assert!(!fx.config.objects_dir.exists(), "nothing of it was kept");

    // The rules can change while the agent runs.
    let script = "echo 'late/' > .gitignore; mkdir late; echo x > late/x; echo x > target/y";
    traced(&t, &fx.root, script).await.unwrap();
    let got = lines(&fx.config);
    let keys: Vec<String> = got
        .iter()
        .skip(1)
        .map(|l| match l {
            TraceLine::Ignored { key, .. } => format!("ignored {key}"),
            TraceLine::Touch { key, .. } => format!("touch {key}"),
            TraceLine::End => "end".into(),
        })
        .collect();
    let key = |rel: &str| claim_key(&fx.root.join(rel));
    assert_eq!(
        keys,
        [
            format!("touch {}", key(".gitignore")),
            format!("ignored {}", key("late")),
            format!("touch {}", key("target/y")),
        ]
    );
}

#[tokio::test]
async fn an_unreadable_path_marks_the_trace_lost_and_the_command_goes_on() {
    let mut fx = fx();
    std::fs::write(fx.root.join("a.txt"), "one\n").unwrap();

    // No room for more contents: the write is still noted, by its hash.
    let full = AtomicU64::new(OBJECTS_MAX_BYTES);
    let got = save_before(&fx.config.objects_dir, &fx.root.join("a.txt"), &full);
    assert_eq!(got, (hash("one\n"), false, false));
    let free = AtomicU64::new(0);
    let got = save_before(&fx.config.objects_dir, &fx.root.join("a.txt"), &free);
    assert_eq!(got, (hash("one\n"), true, false));

    // Every write to this device fails, like one to a full disk.
    fx.config.trace_file = PathBuf::from("/dev/full");
    let t = WriteTracer::start_in_thread(&fx.config).unwrap();
    if traced(&t, &fx.root, "echo two >> a.txt; echo x > b.txt").await.is_none() {
        return;
    }
    assert_eq!(std::fs::read_to_string(fx.root.join("a.txt")).unwrap(), "one\ntwo\n");
    let status = t.status().unwrap();
    assert!(status.lost.unwrap().contains("could not be written"));
}

#[tokio::test]
async fn a_background_process_keeps_its_tracer() {
    let fx = fx();
    let t = WriteTracer::start_in_thread(&fx.config).unwrap();
    let script = "setsid bash -c 'sleep 1; echo late > late.txt; echo $? > rc.txt' \
                  </dev/null >/dev/null 2>&1 &";
    if traced(&t, &fx.root, script).await.is_none() {
        return;
    }
    assert!(!fx.root.join("late.txt").exists());
    drop(t);
    let until = Instant::now() + Duration::from_secs(20);
    while lines(&fx.config).last() != Some(&TraceLine::End) {
        assert!(Instant::now() < until, "the helper did not end: {:?}", lines(&fx.config));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(std::fs::read_to_string(fx.root.join("rc.txt")).unwrap(), "0\n");
    let names: Vec<String> = touches(&fx).into_iter().map(|t| t.0).collect();
    assert_eq!(names, ["late.txt", "rc.txt"]);
}

#[tokio::test]
async fn exit_code_and_output_are_unchanged() {
    let fx = fx();
    let t = WriteTracer::start_in_thread(&fx.config).unwrap();
    if traced(&t, &fx.root, "true").await.is_none() {
        return;
    }
    let script = "echo out; echo err >&2; echo x > f; cat f; echo x > missing/f; kill -TERM $$";
    let plain = command(&fx.root, script).output().await.unwrap();
    let mut cmd = command(&fx.root, script);
    t.attach(&mut cmd);
    let traced = cmd.output().await.unwrap();
    assert_eq!(traced.status, plain.status);
    assert_eq!(traced.stdout, plain.stdout);
    assert_eq!(traced.stderr, plain.stderr);
    assert!(!plain.status.success() && !plain.stdout.is_empty() && !plain.stderr.is_empty());
}

#[tokio::test]
async fn a_traced_command_inside_a_traced_command_still_runs() {
    let fx = fx();
    let top = fx.root.parent().unwrap();
    let outer = WriteTracer::start_in_thread(&fx.config).unwrap();
    if traced(&outer, &fx.root, "true").await.is_none() {
        return;
    }
    let inner_config = config(top, &fx.root, "inner");
    let inner = WriteTracer::start_in_thread(&inner_config).unwrap();
    let mut cmd = command(&fx.root, "echo x > inner.txt");
    // The first filter is there when the second one is installed, as in a
    // gaviero that a traced agent started.
    outer.attach(&mut cmd);
    inner.attach(&mut cmd);
    assert!(cmd.output().await.unwrap().status.success());
    let status = inner.status().unwrap();
    assert_eq!((status.attached, status.failed), (0, 1));
    assert_eq!(lines(&inner_config), []);
    assert_eq!(touches(&fx), [("inner.txt".to_string(), Before::Absent, false)]);
}

/// A sandbox with the workspace at its usual path is traced like any other
/// program. One that shows it elsewhere makes the trace unusable, instead of
/// hiding its writes.
#[tokio::test]
async fn a_sandboxed_program_is_followed_or_the_trace_is_lost() {
    let fx = fx();
    let root = fx.root.display();
    let same = format!("bwrap --ro-bind / / --dev /dev --bind {root} {root} bash -c 'echo x > {root}/in.txt'");
    let moved = format!("bwrap --ro-bind / / --dev /dev --tmpfs /mnt --bind {root} /mnt bash -c 'echo x > /mnt/moved.txt'");
    if !command(&fx.root, &same).output().await.is_ok_and(|o| o.status.success()) {
        println!("no bwrap here");
        return;
    }
    std::fs::remove_file(fx.root.join("in.txt")).unwrap();
    let t = WriteTracer::start_in_thread(&fx.config).unwrap();
    if traced(&t, &fx.root, &same).await.is_none() {
        return;
    }
    assert_eq!(touches(&fx), [("in.txt".to_string(), Before::Absent, false)]);
    assert_eq!(t.status().unwrap().lost, None);
    traced(&t, &fx.root, &moved).await.unwrap();
    assert!(fx.root.join("moved.txt").exists());
    assert!(t.status().unwrap().lost.unwrap().contains("other paths"));
}
