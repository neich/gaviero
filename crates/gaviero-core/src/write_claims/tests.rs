use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::*;
use crate::turn_capture::now_ns;
use crate::turn_capture::store::hash_bytes;
use crate::write_trace::TraceLine;

type R = anyhow::Result<()>;

struct Fx {
    _tmp: tempfile::TempDir,
    journal: ClaimJournal,
    ws: PathBuf,
}

fn fx() -> anyhow::Result<Fx> {
    let tmp = tempfile::tempdir()?;
    let journal = ClaimJournal::at(tmp.path().join("claims"));
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws)?;
    let ws = std::fs::canonicalize(&ws)?;
    Ok(Fx {
        _tmp: tmp,
        journal,
        ws,
    })
}

fn write(p: &Path, s: &str) {
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(p, s).unwrap();
}

fn h(s: &str) -> String {
    hash_bytes(s.as_bytes())
}

fn claims_of<'a>(snap: &'a JournalSnapshot, id: &str) -> &'a [Claim] {
    &snap
        .writers
        .iter()
        .find(|w| w.info.id == id)
        .expect("writer in snapshot")
        .claims
}

/// Give the next writer a strictly later start than everything so far.
fn tick() {
    std::thread::sleep(Duration::from_millis(2));
}

#[test]
fn register_writes_info_and_finish_sets_ended() -> R {
    let f = fx()?;
    let w = f
        .journal
        .register("chat-1-t1", WriterKind::ChatTurn, "chat 'x'", vec![f.ws.clone()])?;
    let path = f.journal.dir().join("chat-1-t1.writer.json");
    let info: WriterInfo = serde_json::from_slice(&std::fs::read(&path)?)?;
    assert_eq!(&info, w.info());
    assert_eq!(info.kind, WriterKind::ChatTurn);
    assert_eq!(info.label, "chat 'x'");
    assert_eq!(info.pid, std::process::id());
    assert_eq!(info.roots, vec![f.ws.clone()]);
    assert_eq!(info.ended_ns, None);

    w.finish();
    let info: WriterInfo = serde_json::from_slice(&std::fs::read(&path)?)?;
    let ended = info.ended_ns.expect("finish sets ended_ns");
    assert!(ended >= info.started_ns);
    // A second finish writes nothing.
    w.finish();
    let again: WriterInfo = serde_json::from_slice(&std::fs::read(&path)?)?;
    assert_eq!(again.ended_ns, Some(ended));

    // Dropping a writer finishes it too.
    let w2 = f
        .journal
        .register("chat-1-t2", WriterKind::ChatTurn, "chat 'y'", vec![])?;
    drop(w2);
    let info: WriterInfo =
        serde_json::from_slice(&std::fs::read(f.journal.dir().join("chat-1-t2.writer.json"))?)?;
    assert!(info.ended_ns.is_some());
    Ok(())
}

#[test]
fn record_appends_claims_with_after_hash_and_absent_for_deleted() -> R {
    let f = fx()?;
    let w = f
        .journal
        .register("w", WriterKind::SwarmAgent, "w", vec![f.ws.clone()])?;
    let a = f.ws.join("a.txt");
    write(&a, "one");
    w.record(&FileWrite {
        path: a.clone(),
        before: Before::Absent,
    });
    std::fs::remove_file(&a)?;
    w.record(&FileWrite {
        path: a.clone(),
        before: Before::Hash(h("one")),
    });

    let lines = std::fs::read_to_string(f.journal.dir().join("w.claims.ndjson"))?;
    assert_eq!(lines.lines().count(), 2);
    let snap = f.journal.snapshot(0);
    let claims = claims_of(&snap, "w");
    assert_eq!(claims.len(), 2);
    assert_eq!(claims[0].key, claim_key(&a));
    assert_eq!(claims[0].before, Before::Absent);
    assert_eq!(claims[0].after.as_deref(), Some(h("one").as_str()));
    assert_eq!(claims[1].before, Before::Hash(h("one")));
    assert_eq!(claims[1].after, None);
    assert!(claims[0].at_ns <= claims[1].at_ns);
    Ok(())
}

#[test]
fn record_resolves_unknown_before_from_baseline() -> R {
    let f = fx()?;
    let w = f
        .journal
        .register("w", WriterKind::ChatTurn, "w", vec![f.ws.clone()])?;
    let known = f.ws.join("known.txt");
    let fresh = f.ws.join("sub").join("fresh.txt");
    let outside_dir = f._tmp.path().join("elsewhere");
    let outside = outside_dir.join("o.txt");
    let mut entries = HashMap::new();
    entries.insert(claim_key(&known), Before::Hash(h("old")));
    w.set_baseline(vec![f.ws.clone()], entries);
    // A second baseline is ignored.
    w.set_baseline(vec![outside_dir.clone()], HashMap::new());

    write(&known, "new");
    write(&fresh, "new");
    write(&outside, "new");
    w.record_all(&[
        FileWrite::unknown(&known),
        FileWrite::unknown(&fresh),
        FileWrite::unknown(&outside),
    ]);
    let snap = f.journal.snapshot(0);
    let claims = claims_of(&snap, "w");
    assert_eq!(claims[0].before, Before::Hash(h("old")));
    assert_eq!(claims[1].before, Before::Absent);
    assert_eq!(claims[2].before, Before::Unknown);
    Ok(())
}

#[test]
fn snapshot_skips_half_written_lines_and_old_writers() -> R {
    let f = fx()?;
    let old = f
        .journal
        .register("old", WriterKind::SwarmAgent, "old", vec![f.ws.clone()])?;
    old.finish();
    tick();
    let since = now_ns();
    tick();
    let w = f
        .journal
        .register("w", WriterKind::SwarmAgent, "w", vec![f.ws.clone()])?;
    let a = f.ws.join("a.txt");
    write(&a, "x");
    w.record(&FileWrite::unknown(&a));
    // A reader may see a half-written last line.
    {
        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(f.journal.dir().join("w.claims.ndjson"))?;
        file.write_all(b"{\"key\":\"/half")?;
    }
    std::fs::write(f.journal.dir().join("junk.writer.json"), b"not json")?;

    let snap = f.journal.snapshot(since);
    let ids: Vec<&str> = snap.writers.iter().map(|w| w.info.id.as_str()).collect();
    assert_eq!(ids, vec!["w"], "ended-before-since and unparsable writers skipped");
    assert_eq!(claims_of(&snap, "w").len(), 1);
    assert_eq!(snap.writers[0].effective_end_ns, None, "live pid, not finished");

    // Claims older than `since` are dropped from the snapshot.
    let later = now_ns() + 1;
    let snap = f.journal.snapshot(later);
    assert!(claims_of(&snap, "w").is_empty());
    Ok(())
}

#[test]
fn gc_removes_writers_past_ttl_and_dead_pids() -> R {
    let f = fx()?;
    std::fs::create_dir_all(f.journal.dir())?;
    let dead = WriterInfo {
        id: "dead".into(),
        kind: WriterKind::SwarmAgent,
        label: "dead".into(),
        pid: 0,
        roots: vec![f.ws.clone()],
        started_ns: 1,
        ended_ns: None,
        conv: None,
        parent: None,
    };
    let wpath = f.journal.dir().join("dead.writer.json");
    let cpath = f.journal.dir().join("dead.claims.ndjson");
    std::fs::write(&wpath, serde_json::to_vec(&dead)?)?;
    std::fs::write(&cpath, b"")?;
    let old = SystemTime::now() - Duration::from_secs(7 * 60 * 60);
    for p in [&wpath, &cpath] {
        std::fs::File::options()
            .write(true)
            .open(p)?
            .set_modified(old)?;
    }
    // A dead writer with fresh files and a live one survive.
    let recent = WriterInfo {
        id: "recent".into(),
        ..dead.clone()
    };
    std::fs::write(
        f.journal.dir().join("recent.writer.json"),
        serde_json::to_vec(&recent)?,
    )?;
    let live = f
        .journal
        .register("live", WriterKind::ChatTurn, "live", vec![])?;
    // `register` already collected the expired writer.
    assert!(!wpath.exists() && !cpath.exists());

    // Re-plant it and collect explicitly.
    std::fs::write(&wpath, serde_json::to_vec(&dead)?)?;
    std::fs::File::options()
        .write(true)
        .open(&wpath)?
        .set_modified(old)?;
    assert_eq!(f.journal.gc(now_ns()), 1);
    assert!(!wpath.exists());
    assert!(f.journal.dir().join("recent.writer.json").exists());
    assert!(f.journal.dir().join("live.writer.json").exists());
    drop(live);
    Ok(())
}

#[cfg(unix)]
#[test]
fn claim_key_matches_through_a_symlinked_parent() -> R {
    let f = fx()?;
    let real = f.ws.join("real");
    std::fs::create_dir_all(&real)?;
    let link = f.ws.join("link");
    std::os::unix::fs::symlink(&real, &link)?;
    assert_eq!(claim_key(&link.join("a.txt")), claim_key(&real.join("a.txt")));
    assert_eq!(
        claim_key(&real.join("x").join("..").join("a.txt")),
        claim_key(&real.join("a.txt"))
    );
    // Of a missing parent, what is above it still counts.
    let missing = f.ws.join("nope").join("b.txt");
    assert_eq!(
        claim_key(&missing),
        missing.to_string_lossy().replace('\\', "/")
    );
    assert_eq!(
        claim_key(&link.join("gone/deep/b.txt")),
        claim_key(&real.join("gone/deep/b.txt"))
    );
    Ok(())
}

/// `own` starts; `make_other` registers the other writer; it claims `path`.
struct Scene {
    f: Fx,
    own: std::sync::Arc<ClaimWriter>,
    start: i64,
}

fn scene() -> anyhow::Result<Scene> {
    let f = fx()?;
    let own = f
        .journal
        .register("own", WriterKind::ChatTurn, "chat 'me'", vec![f.ws.clone()])?;
    let start = own.info().started_ns;
    Ok(Scene { f, own, start })
}

#[test]
fn classify_foreign_when_claimer_started_first() -> R {
    let f = fx()?;
    let other = f
        .journal
        .register("cli", WriterKind::SwarmAgent, "gaviero-cli 'x' · u1", vec![f.ws.clone()])?;
    tick();
    let own = f
        .journal
        .register("own", WriterKind::ChatTurn, "chat 'me'", vec![f.ws.clone()])?;
    let start = own.info().started_ns;
    let b = f.ws.join("b.txt");
    write(&b, "theirs");
    // Unknown before: only the started-first guard proves it.
    other.record(&FileWrite::unknown(&b));
    let snap = f.journal.snapshot(start);
    assert_eq!(
        snap.classify("own", start, now_ns(), &b, Some(&h("theirs"))),
        Verdict::Foreign("gaviero-cli 'x' · u1".into())
    );
    Ok(())
}

#[test]
fn classify_foreign_when_claim_proves_change_even_if_claimer_started_later() -> R {
    let s = scene()?;
    tick();
    let other = s
        .f
        .journal
        .register("late", WriterKind::SwarmAgent, "late", vec![s.f.ws.clone()])?;
    let b = s.f.ws.join("b.txt");
    write(&b, "old");
    let w = FileWrite::before_now(&b);
    write(&b, "new");
    other.record(&w);
    let snap = s.f.journal.snapshot(s.start);
    assert_eq!(
        snap.classify("own", s.start, now_ns(), &b, Some(&h("new"))),
        Verdict::Foreign("late".into())
    );
    // A new file (before Absent) proves the change too.
    let c = s.f.ws.join("c.txt");
    let w = FileWrite::before_now(&c);
    assert_eq!(w.before, Before::Absent);
    write(&c, "made");
    other.record(&w);
    let snap = s.f.journal.snapshot(s.start);
    assert_eq!(
        snap.classify("own", s.start, now_ns(), &c, Some(&h("made"))),
        Verdict::Foreign("late".into())
    );
    drop(s.own);
    Ok(())
}

#[test]
fn classify_unclaimed_when_later_writer_claims_identical_noop() -> R {
    let s = scene()?;
    let c = s.f.ws.join("c.txt");
    // This turn changes c.txt without a claim (Bash, say).
    write(&c, "mine");
    tick();
    // A writer started mid-turn claims a no-op write of the same bytes.
    let late = s
        .f
        .journal
        .register("late", WriterKind::SwarmAgent, "late", vec![s.f.ws.clone()])?;
    late.record(&FileWrite {
        path: c.clone(),
        before: Before::Hash(h("mine")),
    });
    let snap = s.f.journal.snapshot(s.start);
    assert_eq!(
        snap.classify("own", s.start, now_ns(), &c, Some(&h("mine"))),
        Verdict::Unclaimed(vec!["late".into()])
    );
    // Unknown before from a later writer proves nothing either.
    late.record(&FileWrite::unknown(&c));
    let snap = s.f.journal.snapshot(s.start);
    assert_eq!(
        snap.classify("own", s.start, now_ns(), &c, Some(&h("mine"))),
        Verdict::Unclaimed(vec!["late".into()])
    );
    drop(s.own);
    Ok(())
}

#[test]
fn classify_shared_when_both_claimed() -> R {
    let s = scene()?;
    let other = s
        .f
        .journal
        .register("o", WriterKind::SwarmAgent, "other", vec![s.f.ws.clone()])?;
    let a = s.f.ws.join("a.txt");
    write(&a, "1");
    s.own.record(&FileWrite::unknown(&a));
    write(&a, "2");
    other.record(&FileWrite::unknown(&a));
    let snap = s.f.journal.snapshot(s.start);
    assert_eq!(
        snap.classify("own", s.start, now_ns(), &a, Some(&h("2"))),
        Verdict::Shared(vec!["other".into()])
    );
    // Only this writer: Own.
    let b = s.f.ws.join("b.txt");
    write(&b, "x");
    s.own.record(&FileWrite::unknown(&b));
    let snap = s.f.journal.snapshot(s.start);
    assert_eq!(
        snap.classify("own", s.start, now_ns(), &b, Some(&h("x"))),
        Verdict::Own
    );
    Ok(())
}

#[test]
fn classify_host_claim_hides_on_hash_match() -> R {
    let s = scene()?;
    tick();
    let editor = s
        .f
        .journal
        .register("editor-1", WriterKind::Host, "editor", vec![s.f.ws.clone()])?;
    let a = s.f.ws.join("a.txt");
    write(&a, "saved");
    // Started after the turn, before unknown: the editor is trusted anyway.
    editor.record(&FileWrite::unknown(&a));
    let snap = s.f.journal.snapshot(s.start);
    assert_eq!(
        snap.classify("own", s.start, now_ns(), &a, Some(&h("saved"))),
        Verdict::Foreign("editor".into())
    );
    // Content moved on since the save: not the editor's, and the editor is
    // never listed as a possible source.
    assert_eq!(
        snap.classify("own", s.start, now_ns(), &a, Some(&h("later"))),
        Verdict::Unclaimed(vec![])
    );
    drop(s.own);
    Ok(())
}

#[test]
fn classify_hash_mismatch_is_unclaimed_tagged() -> R {
    let f = fx()?;
    let other = f
        .journal
        .register("o", WriterKind::SwarmAgent, "other", vec![f.ws.clone()])?;
    tick();
    let own = f
        .journal
        .register("own", WriterKind::ChatTurn, "chat 'me'", vec![f.ws.clone()])?;
    let start = own.info().started_ns;
    let a = f.ws.join("a.txt");
    write(&a, "theirs");
    other.record(&FileWrite::unknown(&a));
    // Something changed it again afterwards.
    write(&a, "after");
    let snap = f.journal.snapshot(start);
    assert_eq!(
        snap.classify("own", start, now_ns(), &a, Some(&h("after"))),
        Verdict::Unclaimed(vec!["other".into()])
    );
    // A deleted file whose claim says it holds content: same.
    std::fs::remove_file(&a)?;
    assert_eq!(
        snap.classify("own", start, now_ns(), &a, None),
        Verdict::Unclaimed(vec!["other".into()])
    );
    Ok(())
}

#[test]
fn classify_unclaimed_lists_only_active_agent_writers_under_root() -> R {
    let s = scene()?;
    let elsewhere = s.f._tmp.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere)?;
    let _editor = s
        .f
        .journal
        .register("editor-1", WriterKind::Host, "editor", vec![s.f.ws.clone()])?;
    let _under = s
        .f
        .journal
        .register("u", WriterKind::SwarmAgent, "under", vec![s.f.ws.clone()])?;
    let _away = s
        .f
        .journal
        .register("x", WriterKind::SwarmAgent, "away", vec![elsewhere.clone()])?;
    let ended = s
        .f
        .journal
        .register("e", WriterKind::SwarmRun, "ended", vec![s.f.ws.clone()])?;
    ended.finish();
    let a = s.f.ws.join("a.txt");
    write(&a, "x");
    tick();
    let snap = s.f.journal.snapshot(s.start);
    let now = now_ns();
    // "ended" finished inside the window, so it still counts.
    assert_eq!(
        snap.classify("own", s.start, now, &a, Some(&h("x"))),
        Verdict::Unclaimed(vec!["ended".into(), "under".into()])
    );
    // A window starting after "ended" finished leaves it out.
    let snap = s.f.journal.snapshot(now);
    assert_eq!(
        snap.classify("own", now, now_ns(), &a, Some(&h("x"))),
        Verdict::Unclaimed(vec!["under".into()])
    );
    // A writer whose roots don't hold the path counts once it claims it.
    let away = s
        .f
        .journal
        .register("x2", WriterKind::SwarmAgent, "away2", vec![elsewhere])?;
    away.record(&FileWrite {
        path: a.clone(),
        before: Before::Hash(h("x")),
    });
    let snap = s.f.journal.snapshot(s.start);
    match snap.classify("own", s.start, now_ns(), &a, Some(&h("x"))) {
        Verdict::Unclaimed(labels) => assert!(labels.contains(&"away2".to_string())),
        other => panic!("expected Unclaimed, got {other:?}"),
    }
    drop(s.own);
    Ok(())
}

#[test]
fn proves_change_needs_a_known_differing_before() {
    assert!(!proves_change(&Before::Unknown, Some("a")));
    assert!(proves_change(&Before::Absent, Some("a")));
    assert!(!proves_change(&Before::Absent, None));
    assert!(proves_change(&Before::Hash("a".into()), Some("b")));
    assert!(proves_change(&Before::Hash("a".into()), None));
    assert!(!proves_change(&Before::Hash("a".into()), Some("a")));
}

fn trace_of<'a>(snap: &'a JournalSnapshot, id: &str) -> &'a WriterRecord {
    snap.writers.iter().find(|w| w.info.id == id).expect("writer in snapshot")
}

#[test]
fn an_old_writer_file_still_loads() -> R {
    let f = fx()?;
    std::fs::create_dir_all(f.journal.dir())?;
    let json = format!(
        r#"{{"id":"old","kind":"chat_turn","label":"chat 'x'","pid":{},"roots":[],"started_ns":5,"ended_ns":null}}"#,
        std::process::id()
    );
    std::fs::write(f.journal.dir().join("old.writer.json"), json)?;
    let snap = f.journal.snapshot(0);
    let old = trace_of(&snap, "old");
    assert_eq!((&old.info.conv, &old.info.parent), (&None, &None));
    assert!(old.trace.is_empty());
    Ok(())
}

#[test]
fn record_before_keeps_the_old_content() -> R {
    let f = fx()?;
    let w = f
        .journal
        .register_for("w", WriterKind::ChatTurn, "chat 'x'", vec![f.ws.clone()], Some("conv-1"))?;
    let p = f.ws.join("a.txt");
    write(&p, "one");
    w.record_before(&p);
    write(&p, "two");
    w.record_before(&f.ws.join("new.txt"));
    // The rest of a line that another process is just writing.
    let trace_path = f.journal.dir().join("w.trace.ndjson");
    let mut trace = std::fs::read_to_string(&trace_path)?;
    trace.push_str("{\"t\":\"touch\",\"ke");
    std::fs::write(&trace_path, trace)?;

    let snap = f.journal.snapshot(0);
    let rec = trace_of(&snap, "w");
    assert_eq!(rec.info.conv.as_deref(), Some("conv-1"));
    let got: Vec<_> = rec
        .trace
        .iter()
        .map(|l| match l {
            TraceLine::Touch { key, before, stored, dir: false, .. } => {
                (key.clone(), before.clone(), *stored)
            }
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        got,
        [
            (claim_key(&p), Before::Hash(h("one")), true),
            (claim_key(&f.ws.join("new.txt")), Before::Absent, false),
        ]
    );
    assert_eq!(std::fs::read_to_string(rec.objects_dir.join(h("one")))?, "one");
    assert!(f.journal.snapshot(now_ns() + 1).writers[0].trace.is_empty());
    // Noting writes is not tracing: nobody watched the agent's processes.
    assert_eq!(w.trace_state(), TraceState::Off);
    Ok(())
}

/// Two running chat turns, `a.txt` and `b.txt` with "zero" in them, and a
/// watch for each turn.
struct Pair {
    f: Fx,
    one: std::sync::Arc<ClaimWriter>,
    two: std::sync::Arc<ClaimWriter>,
    watch_one: SharedWriteWatch,
    watch_two: SharedWriteWatch,
}

fn pair() -> anyhow::Result<Pair> {
    let f = fx()?;
    write(&f.ws.join("a.txt"), "zero");
    write(&f.ws.join("b.txt"), "zero");
    let turn = |id: &str| {
        let (label, conv) = (format!("chat '{id}'"), format!("conv-{id}"));
        let kind = WriterKind::ChatTurn;
        f.journal.register_for(id, kind, &label, vec![f.ws.clone()], Some(&conv))
    };
    let (one, two) = (turn("one")?, turn("two")?);
    let watch = |w: &std::sync::Arc<ClaimWriter>| SharedWriteWatch::new(f.journal.clone(), w.clone());
    let (watch_one, watch_two) = (watch(&one), watch(&two));
    Ok(Pair { f, one, two, watch_one, watch_two })
}

fn change(w: &ClaimWriter, path: &Path, text: &str) {
    w.record_before(path);
    write(path, text);
    tick();
}

fn shared(with: &str, path: &str) -> SharedWrite {
    SharedWrite { with: with.into(), path: path.into() }
}

#[test]
fn two_running_agents_are_told_once_each() -> R {
    let mut p = pair()?;
    let (a, b) = (p.f.ws.join("a.txt"), p.f.ws.join("b.txt"));
    let new = p.f.ws.join("sub/new.txt");
    change(&p.one, &a, "one");
    change(&p.two, &b, "two");
    assert_eq!((p.watch_one.poll(), p.watch_two.poll()), (vec![], vec![]), "a file each");

    // The second one has noted the write but not made it yet.
    p.two.record_before(&a);
    assert_eq!((p.watch_one.poll(), p.watch_two.poll()), (vec![], vec![]));
    write(&a, "one two");
    tick();
    assert_eq!(p.watch_one.poll(), [shared("chat 'two'", "a.txt")]);
    assert_eq!(p.watch_two.poll(), [shared("chat 'one'", "a.txt")]);

    // The same file again is no news, another one is, and so is a third agent.
    change(&p.one, &a, "three");
    change(&p.two, &a, "four");
    assert_eq!((p.watch_one.poll(), p.watch_two.poll()), (vec![], vec![]));
    change(&p.one, &new, "one");
    change(&p.two, &new, "two");
    change(&p.one, &b, "one");
    let run = p.f.journal.register("run", WriterKind::SwarmAgent, "run · u1", vec![p.f.ws.clone()])?;
    change(&run, &a, "five");
    assert_eq!(
        p.watch_one.poll(),
        [shared("chat 'two'", "b.txt"), shared("chat 'two'", "sub/new.txt"), shared("run · u1", "a.txt")]
    );

    // A turn that starts now has nothing to do with what came before.
    let late = p.f.journal.register("late", WriterKind::ChatTurn, "late", vec![p.f.ws.clone()])?;
    let mut watch = SharedWriteWatch::new(p.f.journal.clone(), late.clone());
    change(&late, &a, "late");
    assert_eq!(watch.poll(), []);
    assert_eq!(p.watch_two.poll().len(), 4, "late and the run on a.txt, one on the other two");
    Ok(())
}

#[test]
fn opening_without_changing_is_not_reported() -> R {
    let mut p = pair()?;
    let a = p.f.ws.join("a.txt");
    p.two.record_before(&a);
    tick();
    change(&p.one, &a, "one");
    // Opened and saved as it was.
    change(&p.two, &a, "one");
    assert_eq!((p.watch_one.poll(), p.watch_two.poll()), (vec![], vec![]));
    change(&p.one, &a, "one more");
    assert_eq!((p.watch_one.poll(), p.watch_two.poll()), (vec![], vec![]));
    // It is told as soon as the other one does change it.
    change(&p.two, &a, "two");
    assert_eq!(p.watch_one.poll(), [shared("chat 'two'", "a.txt")]);
    assert_eq!(p.watch_two.poll(), [shared("chat 'one'", "a.txt")]);
    Ok(())
}

#[test]
fn a_renamed_folder_counts_for_the_files_in_it() -> R {
    let mut p = pair()?;
    let (old, new) = (p.f.ws.join("old"), p.f.ws.join("new"));
    for name in ["x.txt", "opened.txt", "later.txt"] {
        write(&old.join(name), "zero");
    }
    change(&p.one, &old.join("x.txt"), "one");
    // As the helper notes it.
    let mut trace = crate::write_trace::open_trace(&p.f.journal.trace_of("two"))?;
    for (path, before, from) in
        [(&old, Before::Unknown, None), (&new, Before::Absent, Some(claim_key(&old)))]
    {
        let (key, made_ns, at_ns) = (claim_key(path), None, now_ns());
        let line = TraceLine::Touch { key, before, dir: true, stored: false, from, made_ns, at_ns };
        crate::write_trace::append_line(&mut trace, &line)?;
    }
    assert_eq!((p.watch_one.poll(), p.watch_two.poll()), (vec![], vec![]), "not renamed yet");
    std::fs::rename(&old, &new)?;
    tick();
    assert_eq!(p.watch_one.poll(), [shared("chat 'two'", "old/x.txt")]);
    assert_eq!(p.watch_two.poll(), [shared("chat 'one'", "old/x.txt")]);

    p.one.record_before(&new.join("opened.txt"));
    tick();
    assert_eq!((p.watch_one.poll(), p.watch_two.poll()), (vec![], vec![]));
    change(&p.one, &new.join("later.txt"), "one");
    assert_eq!(p.watch_one.poll(), [shared("chat 'two'", "new/later.txt")]);
    assert_eq!(p.watch_two.poll(), [shared("chat 'one'", "new/later.txt")]);
    Ok(())
}

#[test]
fn the_editor_is_not_reported() -> R {
    let mut p = pair()?;
    let a = p.f.ws.join("a.txt");
    let editor = p.f.journal.register("editor", WriterKind::Host, "editor", vec![p.f.ws.clone()])?;
    change(&p.one, &a, "one");
    change(&editor, &a, "typed");
    assert_eq!(p.watch_one.poll(), []);
    // What the editor changed is not counted for an agent that only opened it.
    p.two.record_before(&a);
    tick();
    change(&editor, &a, "typed more");
    assert_eq!((p.watch_one.poll(), p.watch_two.poll()), (vec![], vec![]));
    Ok(())
}

/// Else the file that was in the way would count as the one to be renamed.
#[test]
fn only_a_rename_that_went_well_is_noted() -> R {
    let f = fx()?;
    let editor = f.journal.register("editor", WriterKind::Host, "editor", vec![f.ws.clone()])?;
    let (a, b) = (f.ws.join("a.txt"), f.ws.join("b.txt"));
    write(&a, "one");
    let moves = || -> Vec<(String, i64)> {
        let snap = f.journal.snapshot(0);
        let touch = |line: &TraceLine| match line {
            TraceLine::Touch { key, from: Some(_), at_ns, .. } => Some((key.clone(), *at_ns)),
            _ => None,
        };
        snap.writers[0].trace.iter().filter_map(touch).collect()
    };
    let taken = || Err(std::io::ErrorKind::AlreadyExists.into());
    assert!(editor.record_move(&a, &b, taken).is_err());
    assert_eq!(moves(), []);

    let mut renamed_ns = 0;
    editor.record_move(&a, &b, || {
        renamed_ns = now_ns();
        std::fs::rename(&a, &b)
    })?;
    // With the time before it, for whoever changes the file right after.
    let noted = moves();
    assert!(matches!(&noted[..], [(key, at)] if *key == claim_key(&b) && *at <= renamed_ns), "{noted:?}");
    Ok(())
}

#[test]
fn gc_removes_contents_nobody_needs_any_more() -> R {
    let f = fx()?;
    let register = |id: &str, kind| f.journal.register(id, kind, id, vec![f.ws.clone()]);
    write(&f.ws.join("a.txt"), "one");
    let editor = register("editor", WriterKind::Host)?;
    let turn = register("turn", WriterKind::ChatTurn)?;
    let done = register("done", WriterKind::ChatTurn)?;
    done.record_before(&f.ws.join("a.txt"));
    done.finish();
    let trace = f.journal.dir().join("done.trace.ndjson");
    let objects = f.journal.dir().join("done.objects");
    let later = now_ns() + 10 * 60 * 1_000_000_000;

    f.journal.gc(later);
    assert!(trace.exists() && objects.exists(), "a running turn began before its end");
    turn.finish();
    f.journal.gc(now_ns());
    assert!(trace.exists(), "a turn that is just starting may need it");
    f.journal.gc(later);
    assert!(!trace.exists() && !objects.exists(), "the editor does not hold it");
    assert!(f.journal.dir().join("done.writer.json").exists());

    // What is past its time goes whole, whatever it holds.
    editor.record_before(&f.ws.join("a.txt"));
    editor.finish();
    f.journal.gc(now_ns() + 2 * CLAIM_TTL_NS);
    assert_eq!(std::fs::read_dir(f.journal.dir())?.count(), 0);
    Ok(())
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod traced {
    use super::*;
    use crate::turn_capture::walk::CaptureScope;

    fn scope(f: &Fx) -> CaptureScope {
        CaptureScope {
            roots: vec![f.ws.clone()],
            ..CaptureScope::default()
        }
    }

    fn command(f: &Fx, script: &str) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new("bash");
        cmd.arg("-c").arg(script).current_dir(&f.ws);
        cmd
    }

    /// `false` when the tests themselves are being traced.
    async fn can_trace(f: &Fx, w: &ClaimWriter) -> anyhow::Result<bool> {
        let mut cmd = command(f, "true");
        w.trace_command(&mut cmd);
        cmd.status().await?;
        if matches!(w.trace_state(), TraceState::Incomplete(_)) {
            println!("skipped: this process is already traced");
            return Ok(false);
        }
        Ok(true)
    }

    #[tokio::test]
    async fn a_trace_is_complete_only_when_every_launch_was_attached() -> R {
        let f = fx()?;
        let w = f.journal.register("w", WriterKind::ChatTurn, "w", vec![f.ws.clone()])?;
        let mut cmd = command(&f, "echo $GAVIERO_WRITER_ID");
        w.trace_command(&mut cmd);
        assert_eq!(cmd.output().await?.stdout, b"w\n", "the agent's own gaviero runs are its children");
        assert_eq!(w.trace_state(), TraceState::Off, "nobody asked for a trace");

        let w = f.journal.register("w2", WriterKind::ChatTurn, "w2", vec![f.ws.clone()])?;
        assert!(w.start_tracing_in_thread(&scope(&f)));
        assert!(matches!(w.trace_state(), TraceState::Incomplete(_)), "nothing was launched");
        w.trace_in_process();
        assert_eq!(w.trace_state(), TraceState::Complete);
        if !can_trace(&f, &w).await? {
            return Ok(());
        }
        let mut cmd = command(&f, "echo x > a.txt");
        w.trace_command(&mut cmd);
        assert!(cmd.status().await?.success());
        assert_eq!(w.trace_state(), TraceState::Complete);
        assert!(!w.tracer_died());
        let snap = f.journal.snapshot(0);
        assert!(
            matches!(&trace_of(&snap, "w2").trace[..],
                [TraceLine::Touch { key, .. }] if *key == claim_key(&f.ws.join("a.txt")))
        );

        // A process that another tracer already watches stays without ours.
        let outer = f.journal.register("outer", WriterKind::ChatTurn, "o", vec![f.ws.clone()])?;
        assert!(outer.start_tracing_in_thread(&scope(&f)));
        let mut cmd = command(&f, "true");
        outer.trace_command(&mut cmd);
        w.trace_command(&mut cmd);
        assert!(cmd.status().await?.success());
        assert_eq!(outer.trace_state(), TraceState::Complete);
        assert_eq!(
            w.trace_state(),
            TraceState::Incomplete("1 of 3 agent processes ran untraced".into())
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_dead_helper_makes_the_trace_incomplete() -> R {
        let f = fx()?;
        let w = f.journal.register("w", WriterKind::ChatTurn, "w", vec![f.ws.clone()])?;
        assert!(!w.start_tracing_from(Path::new("/bin/false"), &scope(&f)));
        assert!(matches!(w.trace_state(), TraceState::Incomplete(why) if why.contains("started")));

        // It gets ready, and ends at the next thing it is told. Written by
        // another process: this one must not have it open when it starts.
        let helper = f.ws.join("helper");
        let source = "#!/usr/bin/env python3\nimport socket\ns = socket.socket(fileno=0)\n\
                      s.recv(1 << 18)\ns.send(b'R')\ns.recv(16)\n";
        let made = std::process::Command::new("sh")
            .args(["-c", "printf %s \"$2\" > \"$1\" && chmod +x \"$1\"", "sh"])
            .arg(&helper)
            .arg(source)
            .status()?;
        assert!(made.success());
        let start = |id: &str| -> anyhow::Result<_> {
            let w = f.journal.register(id, WriterKind::ChatTurn, id, vec![f.ws.clone()])?;
            assert!(w.start_tracing_from(&helper, &scope(&f)));
            assert!(!w.tracer_died());
            Ok(w)
        };
        let stopped = |w: &ClaimWriter| {
            matches!(w.trace_state(), TraceState::Incomplete(why) if why.contains("stopped"))
        };
        let early = start("w2")?;
        assert!(stopped(&early));
        // What starts now can still write.
        let mut cmd = command(&f, "echo x > a.txt");
        early.trace_command(&mut cmd);
        assert!(cmd.status().await?.success());
        assert!(!early.tracer_died());

        let w = start("w3")?;
        let mut cmd = command(&f, "true");
        w.trace_command(&mut cmd);
        cmd.status().await?;
        for _ in 0..100 {
            if w.tracer_died() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(w.tracer_died() && stopped(&w));
        w.trace_in_process();
        assert!(!w.tracer_died() && stopped(&w), "gaviero writes for this agent");
        let w = start("w4")?;
        let mut cmd = command(&f, "true");
        w.trace_command(&mut cmd);
        cmd.status().await?;
        w.finish();
        assert!(!w.tracer_died(), "the turn is over");
        Ok(())
    }

    #[tokio::test]
    async fn gc_keeps_a_trace_that_is_still_written() -> R {
        let f = fx()?;
        let w = f.journal.register("w", WriterKind::ChatTurn, "w", vec![f.ws.clone()])?;
        assert!(w.start_tracing_in_thread(&scope(&f)));
        if !can_trace(&f, &w).await? {
            return Ok(());
        }
        let script = "echo a > a.txt; setsid bash -c 'sleep 1; echo b > b.txt' \
                      </dev/null >/dev/null 2>&1 &";
        let mut cmd = command(&f, script);
        w.trace_command(&mut cmd);
        cmd.status().await?;
        drop(cmd);
        w.finish();
        let ended = now_ns();
        let trace = f.journal.dir().join("w.trace.ndjson");
        let later = || now_ns() + 10 * 60 * 1_000_000_000;
        f.journal.gc(later());
        assert!(trace.exists(), "a process of the turn still runs");
        for _ in 0..200 {
            if std::fs::read_to_string(&trace)?.contains("\"end\"") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let snap = f.journal.snapshot(ended);
        let left = trace_of(&snap, "w");
        assert_eq!(left.trace.len(), 1, "its write after the turn's end is there: {left:?}");
        assert!(left.effective_end_ns.is_some_and(|e| e > ended));
        f.journal.gc(later());
        assert!(!trace.exists());
        Ok(())
    }
}

#[test]
fn run_claims_register_run_and_agent_writers() -> R {
    let f = fx()?;
    let cfg = SwarmClaimConfig {
        journal: f.journal.clone(),
        label: "gaviero-cli 'fix'".into(),
        consume: true,
        trace: false,
    };
    let run = RunClaims::start(&cfg, "r1", &f.ws).expect("run writer");
    assert_eq!(
        run.run_writer.id(),
        format!("swarm-{}-r1", std::process::id())
    );
    assert_eq!(run.run_writer.info().kind, WriterKind::SwarmRun);
    let a = run.register_agent("u1", &f.ws).expect("agent writer");
    let b = run.register_agent("u1", &f.ws).expect("agent writer");
    assert_eq!(a.writer.id(), format!("{}-u1-0", run.run_writer.id()));
    assert_eq!(b.writer.id(), format!("{}-u1-1", run.run_writer.id()));
    assert_eq!(a.writer.info().label, "gaviero-cli 'fix' · u1");
    assert_eq!(a.writer.info().kind, WriterKind::SwarmAgent);
    assert!(a.consume);
    Ok(())
}
