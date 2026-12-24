use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use super::*;
use crate::history::{
    ChangedFile, FilesChanged, HistoryKind, HistoryRecord, ReviewDecision, TurnEnd, TurnReview,
    TurnStart,
};
use crate::instance_status::{ConvState, ConvStatus, InstanceStatus, Liveness, now_ms};
use crate::swarm::live_run::LiveRun;

const HOUR: i64 = 60 * 60 * 1000;

fn rfc3339(ms: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)
        .unwrap()
        .to_rfc3339()
}

fn line(conv: &str, turn: &str, seq: u32, ms: i64, payload: HistoryKind) -> String {
    let record = HistoryRecord {
        v: 1,
        ts: rfc3339(ms),
        conv_id: Some(conv.into()),
        turn_id: Some(turn.into()),
        seq,
        payload,
    };
    let mut s = serde_json::to_string(&record).unwrap();
    s.push('\n');
    s
}

fn start(title: &str, prompt: &str) -> HistoryKind {
    HistoryKind::TurnStart(TurnStart {
        provider: "claude".into(),
        model: "claude:opus".into(),
        conv_title: Some(title.into()),
        workspace_root: "/w".into(),
        prompt: prompt.into(),
        prompt_bytes: prompt.len(),
        prompt_truncated: false,
        input_tokens_est: None,
        estimator: None,
        after_reset: false,
        model_resolved: None,
        harness: None,
        queue_item: None,
        skills: Vec::new(),
    })
}

fn end(response: &str) -> HistoryKind {
    let mut e = TurnEnd::new(false, None, 0);
    e.assistant_excerpt = Some(response.to_string());
    e.assistant_bytes = response.len();
    HistoryKind::TurnEnd(e)
}

fn annotated(body: &str, thread: &str, questions: &[&str]) -> String {
    let qs: Vec<String> = questions.iter().map(|q| format!("{q:?}")).collect();
    format!(
        "{body}\n\n<turn_annotations>\n{{\"v\":1,\"flags\":[],\"session_thread\":{thread:?},\"open_questions\":[{}]}}\n</turn_annotations>",
        qs.join(",")
    )
}

/// A turn: start, end (response), in one string.
fn turn(conv: &str, turn_id: &str, title: &str, ms: i64, response: &str) -> String {
    let mut s = line(conv, turn_id, 0, ms, start(title, "do the thing"));
    s.push_str(&line(conv, turn_id, 1, ms + 1000, end(response)));
    s
}

fn history_path(root: &Path) -> PathBuf {
    root.join(".gaviero").join("history").join("turns.ndjson")
}

fn write_history(root: &Path, text: &str) {
    let path = history_path(root);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn append_history(root: &Path, text: &str) {
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(history_path(root))
        .unwrap();
    f.write_all(text.as_bytes()).unwrap();
}

fn beacon(target: &Path, convs: Vec<ConvStatus>) -> (InstanceStatus, Liveness) {
    let mut s = InstanceStatus::new(
        target.to_path_buf(),
        target.to_path_buf(),
        vec![target.to_path_buf()],
        target.file_name().unwrap().to_string_lossy().to_string(),
    );
    s.conversations = convs;
    (s, Liveness::Live)
}

fn conv(id: &str, title: &str, state: ConvState, since: i64, end: Option<i64>) -> ConvStatus {
    ConvStatus {
        id: id.into(),
        title: title.into(),
        state,
        state_since_ms: since,
        last_turn_end_ms: end,
        background_agents: 0,
    }
}

fn cli_run(id: &str, ws: &Path, phase: &str, running: bool, at_ms: i64) -> LiveRun {
    let mut run = LiveRun::new(id.into(), format!("script-{id}"), "f".into(), Vec::new());
    run.workspace = Some(ws.to_path_buf());
    run.root = Some(ws.to_path_buf());
    run.phase = phase.into();
    run.running = running;
    run.started_at = at_ms / 1000;
    run.updated_at = at_ms / 1000;
    run.cost_usd = 0.25;
    run
}

fn inputs() -> OverviewInputs {
    OverviewInputs {
        seen_since_ms: 0,
        ..OverviewInputs::default()
    }
}

fn canon(p: &Path) -> PathBuf {
    crate::util::fs::simplify_path(&std::fs::canonicalize(p).unwrap())
}

#[test]
fn tail_first_read_seeks_and_skips_partial_line() {
    let dir = tempfile::tempdir().unwrap();
    let now = now_ms();
    // Filler lines (no turn ids) push the file past the tail window.
    let filler = format!("{{\"v\":1,\"pad\":\"{}\"}}\n", "x".repeat(1000));
    let mut text = String::new();
    while (text.len() as u64) < TAIL_BYTES + 10_000 {
        text.push_str(&filler);
    }
    text.push_str(&turn("c1", "t1", "Refactor", now, "done"));
    write_history(dir.path(), &text);
    let mut tail = HistoryTail::new(history_path(dir.path()));
    tail.refresh();
    assert!(tail.last_read <= TAIL_BYTES, "read {}", tail.last_read);
    let turns = tail.turns();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].conv_title.as_deref(), Some("Refactor"));
}

#[test]
fn tail_reads_only_appended_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let now = now_ms();
    write_history(dir.path(), &turn("c1", "t1", "A", now, "one"));
    let mut tail = HistoryTail::new(history_path(dir.path()));
    tail.refresh();
    assert_eq!(tail.turns().len(), 1);
    tail.refresh();
    assert_eq!(tail.last_read, 0);
    let more = turn("c1", "t2", "A", now + 5000, "two");
    append_history(dir.path(), &more);
    tail.refresh();
    assert_eq!(tail.last_read, more.len() as u64);
    assert_eq!(tail.turns().len(), 2);
}

#[test]
fn tail_keeps_torn_last_line_for_next_read() {
    let dir = tempfile::tempdir().unwrap();
    let now = now_ms();
    let full = turn("c1", "t1", "Torn", now, "body");
    let (head, rest) = full.split_at(full.len() - 20);
    write_history(dir.path(), head);
    let mut tail = HistoryTail::new(history_path(dir.path()));
    tail.refresh();
    let t = &tail.turns()[0];
    assert_eq!(t.ended_ms, None, "the torn turn_end is not applied yet");
    append_history(dir.path(), rest);
    tail.refresh();
    assert!(tail.turns()[0].ended_ms.is_some());
}

#[test]
fn tail_restarts_after_rotation() {
    let dir = tempfile::tempdir().unwrap();
    let now = now_ms();
    let mut text = turn("c1", "t1", "Old", now, "one");
    text.push_str(&turn("c1", "t2", "Old", now + 1, "two"));
    write_history(dir.path(), &text);
    let mut tail = HistoryTail::new(history_path(dir.path()));
    tail.refresh();
    assert_eq!(tail.turns().len(), 2);
    // Rotation: the file is renamed away and a shorter one starts.
    std::fs::rename(history_path(dir.path()), dir.path().join("rotated")).unwrap();
    write_history(dir.path(), &turn("c2", "t3", "New", now + 2, "three"));
    tail.refresh();
    let turns = tail.turns();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].turn_id, "t3");
}

#[test]
fn thread_and_questions_come_from_annotations_block() {
    let dir = tempfile::tempdir().unwrap();
    let now = now_ms();
    let response = annotated("Did it.", "Refactoring the parser", &["Keep the old API?", "Bump version?"]);
    write_history(dir.path(), &turn("c1", "t1", "Parser", now, &response));
    let mut tail = HistoryTail::new(history_path(dir.path()));
    tail.refresh();
    let t = &tail.turns()[0];
    assert!(t.annotated);
    assert_eq!(t.thread.as_deref(), Some("Refactoring the parser"));
    assert_eq!(t.open_questions, vec!["Keep the old API?", "Bump version?"]);
}

#[test]
fn truncated_response_has_no_thread() {
    let dir = tempfile::tempdir().unwrap();
    let now = now_ms();
    let response = annotated("Did it.", "Thread", &[]);
    // Cut inside the block, as the 256 KiB cap would.
    let cut = &response[..response.len() - 30];
    write_history(dir.path(), &turn("c1", "t1", "T", now, cut));
    let mut tail = HistoryTail::new(history_path(dir.path()));
    tail.refresh();
    let t = &tail.turns()[0];
    assert!(t.thread.is_none());
    assert!(!t.annotated);
}

#[test]
fn cards_cover_live_and_recent_and_drop_old() {
    let base = tempfile::tempdir().unwrap();
    let live = base.path().join("live");
    let recent = base.path().join("recent");
    let old = base.path().join("old");
    let quiet = base.path().join("quiet");
    for d in [&live, &recent, &old, &quiet] {
        std::fs::create_dir_all(d).unwrap();
    }
    let now = now_ms();
    write_history(&recent, &turn("c1", "t1", "Recent", now - HOUR, "x"));
    write_history(&old, &turn("c1", "t1", "Old", now - WINDOW_MS - HOUR, "x"));
    let mut inp = inputs();
    inp.beacons = vec![beacon(&live, vec![])];
    inp.targets = vec![recent.clone(), old.clone(), quiet.clone()];
    let board = OverviewCache::new().build(&inp, now);
    let names: Vec<&str> = board.cards.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, vec!["live", "recent"], "live first, then by activity");
    assert!(board.cards[0].live.is_live());
}

#[test]
fn open_cards_order_by_newest_turn_response() {
    let base = tempfile::tempdir().unwrap();
    let alpha = base.path().join("alpha");
    let beta = base.path().join("beta");
    let gamma = base.path().join("gamma");
    let closed = base.path().join("closed");
    for d in [&alpha, &beta, &gamma, &closed] {
        std::fs::create_dir_all(d).unwrap();
    }
    let now = now_ms();
    // alpha answered 3 h ago; its newer turn is still running (no response).
    let mut text = turn("c1", "t1", "A", now - 3 * HOUR, "x");
    text.push_str(&line("c1", "t2", 0, now - 60_000, start("A", "still going")));
    write_history(&alpha, &text);
    write_history(&beta, &turn("c1", "t1", "B", now - HOUR, "x"));
    // gamma's response is only on its beacon so far.
    // closed answered after alpha and beta, but nothing has it open.
    write_history(&closed, &turn("c1", "t1", "C", now - 10 * 60_000, "x"));
    let mut inp = inputs();
    inp.beacons = vec![
        beacon(&alpha, vec![]),
        beacon(&beta, vec![]),
        beacon(&gamma, vec![conv("c1", "G", ConvState::Idle, now - 30_000, Some(now - 30_000))]),
    ];
    inp.targets = vec![closed.clone()];
    let board = OverviewCache::new().build(&inp, now);
    let names: Vec<&str> = board.cards.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, vec!["gamma", "beta", "alpha", "closed"]);
    assert_eq!(board.cards[1].last_response_ms, now - HOUR + 1000);
}

#[test]
fn one_card_per_workspace_and_cli_run_lands_on_it() {
    let base = tempfile::tempdir().unwrap();
    let a = base.path().join("a");
    let b = base.path().join("b");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    let ws = base.path().join("both.gaviero-workspace");
    std::fs::write(
        &ws,
        r#"{"folders":[{"path":"a"},{"path":"b"}]}"#,
    )
    .unwrap();
    let now = now_ms();
    let mut inp = inputs();
    inp.targets = vec![ws.clone(), a.clone()];
    inp.cli_runs = vec![cli_run("r1", &ws, "running", true, now)];
    let board = OverviewCache::new().build(&inp, now);
    let ws_card = board
        .cards
        .iter()
        .find(|c| c.key == canon(&ws))
        .expect("workspace card");
    assert_eq!(ws_card.roots.len(), 2);
    assert_eq!(ws_card.state_root, canon(&a));
    assert_eq!(ws_card.live.runs_running, 1);
    assert_eq!(ws_card.activity[0].kind, ActivityKind::CliRun);
    assert_eq!(ws_card.activity[0].folder.as_deref(), Some("f"));
    // The bare folder `a` has no activity of its own: no card.
    assert_eq!(board.cards.len(), 1);
}

#[test]
fn needs_you_kinds_oldest_first() {
    let base = tempfile::tempdir().unwrap();
    let p = base.path().join("p");
    std::fs::create_dir_all(&p).unwrap();
    let now = now_ms();
    let mut inp = inputs();
    inp.beacons = vec![beacon(
        &p,
        vec![
            conv("c1", "Perm", ConvState::WaitingPermission, now - 3000, None),
            conv("c2", "Ask", ConvState::WaitingQuestion, now - 5000, None),
            conv("c3", "Rev", ConvState::Review, now - 1000, Some(now - 1000)),
            conv("c4", "Busy", ConvState::Working, now - 9000, None),
        ],
    )];
    inp.cli_runs = vec![
        cli_run("bad", &p, "failed", false, now - 4000),
        cli_run("ok", &p, "completed", false, now - 2000),
    ];
    let board = OverviewCache::new().build(&inp, now);
    let kinds: Vec<NeedsKind> = board.needs_you.iter().map(|n| n.kind).collect();
    assert_eq!(
        kinds,
        vec![
            NeedsKind::WaitingQuestion,
            NeedsKind::RunFailed,
            NeedsKind::WaitingPermission,
            NeedsKind::Finished,
            NeedsKind::Review,
        ]
    );
    assert_eq!(board.needs_you[0].title, "Ask");
    assert_eq!(board.needs_you[0].conv_id.as_deref(), Some("c2"));
    let card = &board.cards[0];
    assert_eq!((card.live.working, card.live.waiting, card.live.review), (1, 2, 1));
}

#[test]
fn finished_respects_seen_marks_and_since() {
    let base = tempfile::tempdir().unwrap();
    let p = base.path().join("p");
    std::fs::create_dir_all(&p).unwrap();
    let now = now_ms();
    let key = canon(&p);
    let mut inp = inputs();
    inp.beacons = vec![beacon(
        &p,
        vec![
            conv("seen", "S", ConvState::Idle, now - 100, Some(now - 5000)),
            conv("new", "N", ConvState::Idle, now - 100, Some(now - 1000)),
            conv("before", "B", ConvState::Idle, now - 100, Some(now - 20_000)),
        ],
    )];
    inp.seen = BTreeMap::from([(item_key_conv(&key, "seen"), now - 4000)]);
    inp.seen_since_ms = now - 10_000;
    let board = OverviewCache::new().build(&inp, now);
    let titles: Vec<&str> = board.needs_you.iter().map(|n| n.title.as_str()).collect();
    assert_eq!(titles, vec!["N"]);
    assert_eq!(board.needs_you[0].kind, NeedsKind::Finished);
}

#[test]
fn pending_reviews_of_closed_projects_are_blockers() {
    let base = tempfile::tempdir().unwrap();
    let p = base.path().join("p");
    std::fs::create_dir_all(&p).unwrap();
    let now = now_ms();
    write_history(&p, &turn("c9", "t1", "Closed chat", now - HOUR, "x"));
    let pending = p.join(".gaviero").join("turns").join("pending");
    std::fs::create_dir_all(&pending).unwrap();
    let review = serde_json::json!({
        "set": {
            "turn_id": "t1", "conv_id": "c9",
            "started_at_ms": now - HOUR, "ended_at_ms": now - HOUR + 1000,
            "outcome": "completed", "files": []
        }
    });
    std::fs::write(pending.join("t1.json"), review.to_string()).unwrap();
    let mut inp = inputs();
    inp.targets = vec![p.clone()];
    let board = OverviewCache::new().build(&inp, now);
    assert_eq!(board.needs_you.len(), 1);
    assert_eq!(board.needs_you[0].kind, NeedsKind::Review);
    assert_eq!(board.needs_you[0].title, "Closed chat");
    // With a live TUI the beacon reports reviews instead.
    inp.beacons = vec![beacon(&p, vec![])];
    let board = OverviewCache::new().build(&inp, now);
    assert!(board.needs_you.is_empty());
}

#[test]
fn note_round_trips_and_empty_removes() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(read_note(dir.path()), None);
    write_note(dir.path(), "  next: finish the parser  ").unwrap();
    assert_eq!(read_note(dir.path()).as_deref(), Some("next: finish the parser"));
    assert!(note_path(dir.path()).ends_with(".gaviero/standing.md"));
    write_note(dir.path(), "").unwrap();
    assert!(!note_path(dir.path()).exists());
    write_note(dir.path(), "").unwrap();
    // A workspace file's card dir is its folder.
    let ws = dir.path().join("x.gaviero-workspace");
    assert_eq!(card_dir_for(&ws), dir.path());
}

#[test]
fn pin_unpin_close_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let card = dir.path();
    assert_eq!(read_follow_ups(card).unwrap(), FollowUpsFile::default());
    let now = now_ms();
    let pin = |text: &str| FollowUpEdit::Pin { text: text.into() };

    edit_follow_ups(card, &pin("  Should the lexer keep comments?  "), now).unwrap();
    edit_follow_ups(card, &pin("Release notes for 0.2"), now).unwrap();
    // The same text again is a no-op.
    edit_follow_ups(card, &pin("Should the lexer keep comments?"), now).unwrap();
    let file = read_follow_ups(card).unwrap();
    let ids: Vec<&str> = file.pinned.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(ids, ["f1", "f2"]);
    assert_eq!(file.pinned[0].text, "Should the lexer keep comments?");
    assert_eq!(file.next_id, 3);
    assert!(follow_ups_path(card).ends_with(".gaviero/follow-ups.json"));

    edit_follow_ups(card, &FollowUpEdit::NotDone { id: "f2".into() }, now + 5).unwrap();
    assert_eq!(read_follow_ups(card).unwrap().pinned[1].not_done_ms, now + 5);

    edit_follow_ups(card, &FollowUpEdit::Unpin { id: "f1".into() }, now).unwrap();
    edit_follow_ups(card, &FollowUpEdit::Close { id: "f2".into() }, now).unwrap();
    // Unknown ids change nothing.
    edit_follow_ups(card, &FollowUpEdit::Close { id: "f9".into() }, now).unwrap();
    let file = read_follow_ups(card).unwrap();
    assert!(file.pinned.is_empty());
    let dismissed: Vec<&str> = file.dismissed.iter().map(|d| d.text.as_str()).collect();
    assert_eq!(dismissed, ["Release notes for 0.2"], "closing keeps it off the card");

    // Ids are never reused.
    edit_follow_ups(card, &pin("Benchmark the parser"), now).unwrap();
    assert_eq!(read_follow_ups(card).unwrap().pinned[0].id, "f3");

    // A dismissal older than the window is dropped on the next edit.
    edit_follow_ups(card, &FollowUpEdit::Dismiss { text: "Old question".into() }, now).unwrap();
    edit_follow_ups(card, &pin("Benchmark the parser"), now + WINDOW_MS + 1).unwrap();
    assert!(read_follow_ups(card).unwrap().dismissed.is_empty());

    let block = render_follow_ups_block(&read_follow_ups(card).unwrap().pinned).unwrap();
    assert!(block.starts_with("<follow_ups>\n"), "{block}");
    assert!(block.contains("- f3: Benchmark the parser\n"), "{block}");
    assert!(block.ends_with("</follow_ups>"), "{block}");
    assert_eq!(render_follow_ups_block(&[]), None);
}

#[test]
fn sixth_pin_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let now = now_ms();
    for i in 0..MAX_PINNED {
        edit_follow_ups(dir.path(), &FollowUpEdit::Pin { text: format!("item {i}") }, now).unwrap();
    }
    let err = edit_follow_ups(dir.path(), &FollowUpEdit::Pin { text: "one more".into() }, now)
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "5 follow-ups are already pinned; close or unpin one first"
    );
    assert_eq!(read_follow_ups(dir.path()).unwrap().pinned.len(), MAX_PINNED);
    // Re-pinning a pinned text is still a no-op, not a refusal.
    edit_follow_ups(dir.path(), &FollowUpEdit::Pin { text: "item 0".into() }, now).unwrap();
}

#[test]
fn unreadable_follow_ups_file_is_never_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let path = follow_ups_path(dir.path());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "{ not json").unwrap();
    assert!(read_follow_ups(dir.path()).is_err());
    let edit = FollowUpEdit::Pin { text: "anything".into() };
    assert!(edit_follow_ups(dir.path(), &edit, now_ms()).is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ not json");
}

/// A response whose annotations claim pinned follow-ups are done.
fn claims_done(body: &str, ids: &[&str]) -> String {
    let ids: Vec<String> = ids.iter().map(|id| format!("{id:?}")).collect();
    format!(
        "{body}\n\n<turn_annotations>\n{{\"v\":1,\"flags\":[],\"follow_ups_done\":[{}]}}\n</turn_annotations>",
        ids.join(",")
    )
}

/// One project folder with `history`, built into a board at `now`.
fn card_for(p: &Path, history: &str, now: i64) -> ProjectCard {
    write_history(p, history);
    let mut inp = inputs();
    inp.targets = vec![p.to_path_buf()];
    let board = OverviewCache::new().build(&inp, now);
    board.cards.into_iter().next().expect("a card")
}

#[test]
fn pinned_question_is_listed_once() {
    let base = tempfile::tempdir().unwrap();
    let p = base.path().join("p");
    std::fs::create_dir_all(&p).unwrap();
    let now = now_ms();
    let history = turn(
        "c1",
        "t1",
        "A",
        now - HOUR,
        &annotated("ok", "Thread", &["Keep the old API?", "Bump version?"]),
    );
    edit_follow_ups(&p, &FollowUpEdit::Pin { text: "Keep the old API?".into() }, now).unwrap();
    let card = card_for(&p, &history, now);
    assert_eq!(card.standing.open_questions, vec!["Bump version?".to_string()]);
    assert_eq!(
        card.follow_ups,
        vec![FollowUp { id: "f1".into(), text: "Keep the old API?".into(), done_claimed: false }]
    );
}

#[test]
fn dismissed_question_leaves_the_card() {
    let base = tempfile::tempdir().unwrap();
    let p = base.path().join("p");
    std::fs::create_dir_all(&p).unwrap();
    let now = now_ms();
    let history = turn(
        "c1",
        "t1",
        "A",
        now - HOUR,
        &annotated("ok", "Thread", &["Keep the old API?", "Bump version?"]),
    );
    edit_follow_ups(&p, &FollowUpEdit::Dismiss { text: "Bump version?".into() }, now).unwrap();
    let card = card_for(&p, &history, now);
    assert_eq!(card.standing.open_questions, vec!["Keep the old API?".to_string()]);
    assert!(card.follow_ups.is_empty());
}

#[test]
fn done_claim_needs_a_newer_turn() {
    let base = tempfile::tempdir().unwrap();
    let p = base.path().join("p");
    std::fs::create_dir_all(&p).unwrap();
    let now = now_ms();
    edit_follow_ups(&p, &FollowUpEdit::Pin { text: "Finish the lexer".into() }, now - 2 * HOUR)
        .unwrap();
    // A claim from before the pin does not count.
    let mut history = turn("c1", "t1", "A", now - 3 * HOUR, &claims_done("done", &["f1"]));
    assert!(!card_for(&p, &history, now).follow_ups[0].done_claimed);
    // Neither does a newer turn that names another id.
    history.push_str(&turn("c1", "t2", "A", now - HOUR, &claims_done("done", &["f7"])));
    assert!(!card_for(&p, &history, now).follow_ups[0].done_claimed);
    history.push_str(&turn("c1", "t3", "A", now - HOUR / 2, &claims_done("done", &["f1"])));
    let card = card_for(&p, &history, now);
    assert!(card.follow_ups[0].done_claimed);
    // A claim never removes the pin.
    assert_eq!(read_follow_ups(&p).unwrap().pinned.len(), 1);
}

#[test]
fn not_done_clears_a_claim() {
    let base = tempfile::tempdir().unwrap();
    let p = base.path().join("p");
    std::fs::create_dir_all(&p).unwrap();
    let now = now_ms();
    edit_follow_ups(&p, &FollowUpEdit::Pin { text: "Finish the lexer".into() }, now - 3 * HOUR)
        .unwrap();
    let mut history = turn("c1", "t1", "A", now - 2 * HOUR, &claims_done("done", &["f1"]));
    assert!(card_for(&p, &history, now).follow_ups[0].done_claimed);
    edit_follow_ups(&p, &FollowUpEdit::NotDone { id: "f1".into() }, now - HOUR).unwrap();
    assert!(!card_for(&p, &history, now).follow_ups[0].done_claimed);
    // A later claim marks it again.
    history.push_str(&turn("c1", "t2", "A", now - HOUR / 2, &claims_done("done", &["f1"])));
    assert!(card_for(&p, &history, now).follow_ups[0].done_claimed);
}

#[test]
fn today_counts_turns_runs_and_cost() {
    let base = tempfile::tempdir().unwrap();
    let p = base.path().join("p");
    std::fs::create_dir_all(&p).unwrap();
    let now = now_ms();
    let mut text = turn("c1", "t1", "A", now - 1000, &annotated("ok", "Latest thread", &["Q1"]));
    text.push_str(&line(
        "c1",
        "t1",
        2,
        now - 900,
        HistoryKind::FilesChanged(FilesChanged {
            outcome: "completed".into(),
            files: vec![
                ChangedFile {
                    path: "a.rs".into(),
                    change: "modified".into(),
                    before_sha256: None,
                    after_sha256: None,
                    revertible: true,
                    overlap_with: vec![],
                    maybe_from: vec![],
                },
                ChangedFile {
                    path: "b.rs".into(),
                    change: "added".into(),
                    before_sha256: None,
                    after_sha256: None,
                    revertible: true,
                    overlap_with: vec![],
                    maybe_from: vec![],
                },
            ],
            auto_reverted: vec![],
            between_turns: vec![],
            warnings: vec![],
            left_out: vec![],
        }),
    ));
    text.push_str(&line(
        "c1",
        "t1",
        3,
        now - 800,
        HistoryKind::TurnReview(TurnReview {
            decisions: vec![
                ReviewDecision { path: "a.rs".into(), result: "kept".into(), detail: None },
                ReviewDecision { path: "b.rs".into(), result: "reverted".into(), detail: None },
            ],
        }),
    ));
    text.push_str(&turn("c1", "t2", "A", now - 500, "no annotations"));
    write_history(&p, &text);
    let mut inp = inputs();
    inp.targets = vec![p.clone()];
    inp.cli_runs = vec![cli_run("r1", &p, "completed", false, now - 100)];
    let board = OverviewCache::new().build(&inp, now);
    let card = &board.cards[0];
    assert_eq!(card.today.turns, 2);
    assert_eq!(card.today.runs, 1);
    assert!((card.today.cost_usd - 0.25).abs() < 1e-9);
    let t1 = card
        .activity
        .iter()
        .find(|a| a.summary == "Latest thread")
        .expect("annotated turn line");
    assert_eq!((t1.files, t1.kept, t1.reverted), (2, 1, 1));
    assert_eq!(
        card.standing.thread.as_ref().map(|t| t.0.as_str()),
        Some("Latest thread")
    );
    assert_eq!(card.standing.open_questions, vec!["Q1".to_string()]);
}

// ── Recap ───────────────────────────────────────────────────────

/// A whole chat turn: start (with its prompt and reset mark) and end.
fn chat_turn(conv: &str, turn_id: &str, ms: i64, prompt: &str, response: &str, after_reset: bool) -> String {
    let HistoryKind::TurnStart(mut s) = start(&format!("title {conv}"), prompt) else {
        unreachable!()
    };
    s.after_reset = after_reset;
    let mut out = line(conv, turn_id, 0, ms, HistoryKind::TurnStart(s));
    out.push_str(&line(conv, turn_id, 1, ms + 1000, end(response)));
    out
}

fn flagged(body: &str, thread: &str, flags: &[(&str, &str)], questions: &[&str]) -> String {
    let flags: Vec<String> = flags
        .iter()
        .map(|(kind, text)| format!("{{\"type\":{kind:?},\"importance\":0.8,\"scope\":\"repo\",\"text\":{text:?}}}"))
        .collect();
    let qs: Vec<String> = questions.iter().map(|q| format!("{q:?}")).collect();
    format!(
        "{body}\n\n<turn_annotations>\n{{\"v\":1,\"flags\":[{}],\"session_thread\":{thread:?},\"open_questions\":[{}]}}\n</turn_annotations>",
        flags.join(","),
        qs.join(",")
    )
}

fn files_changed(conv: &str, turn_id: &str, ms: i64, n: usize) -> String {
    let files = (0..n)
        .map(|i| ChangedFile {
            path: format!("f{i}.rs"),
            change: "modified".into(),
            before_sha256: None,
            after_sha256: None,
            revertible: true,
            overlap_with: vec![],
            maybe_from: vec![],
        })
        .collect();
    line(
        conv,
        turn_id,
        2,
        ms,
        HistoryKind::FilesChanged(FilesChanged {
            outcome: "completed".into(),
            files,
            auto_reverted: vec![],
            between_turns: vec![],
            warnings: vec![],
            left_out: vec![],
        }),
    )
}

fn recap_of(root: &Path, now: i64) -> Recap {
    build_recap(root, "proj", root, now)
}

fn prompts(c: &SegmentRecap) -> Vec<&str> {
    c.turns.iter().map(|t| t.prompt.as_str()).collect()
}

#[test]
fn recap_splits_a_conversation_at_each_reset() {
    let dir = tempfile::tempdir().unwrap();
    let now = now_ms();
    let mut text = String::new();
    for (i, (prompt, reset)) in [
        ("old work", false),
        ("first reset", true),
        ("between", false),
        ("second reset", true),
        ("latest", false),
    ]
    .iter()
    .enumerate()
    {
        text.push_str(&chat_turn("c1", &format!("t{i}"), now - 50_000 + i as i64 * 5_000, prompt, "ok", *reset));
    }
    write_history(dir.path(), &text);
    let recap = recap_of(dir.path(), now);
    // Newest first: since the second reset, since the first, before both.
    let segs: Vec<Vec<&str>> = recap.segments.iter().map(prompts).collect();
    assert_eq!(segs, vec![vec!["second reset", "latest"], vec!["first reset", "between"], vec!["old work"]]);
    let c = &recap.segments[0];
    assert_eq!(c.id, "c1/t3");
    assert_eq!(c.reset_at_ms, Some(now - 50_000 + 3 * 5_000));
    assert_eq!(c.start_ms, now - 50_000 + 3 * 5_000);
    assert_eq!(c.omitted, 0);
    assert_eq!(c.title, "title c1");
    assert_eq!(c.model, "claude:opus");
    assert_eq!(recap.segments[1].id, "c1/t1");
    // The conversation's first segment has no recorded reset.
    assert_eq!(recap.segments[2].reset_at_ms, None);
    assert_eq!(recap.segments[2].id, "c1/t0");
}

#[test]
fn recap_without_reset_keeps_newest_turns_and_counts_omitted() {
    let dir = tempfile::tempdir().unwrap();
    let now = now_ms();
    let mut text = String::new();
    for i in 0..15 {
        text.push_str(&chat_turn("c1", &format!("t{i}"), now - 100_000 + i * 5_000, &format!("p{i}"), "ok", false));
    }
    write_history(dir.path(), &text);
    let recap = recap_of(dir.path(), now);
    assert_eq!(recap.segments.len(), 1);
    let c = &recap.segments[0];
    assert_eq!(c.reset_at_ms, None);
    assert_eq!(c.turns.len(), RECAP_MAX_TURNS);
    assert_eq!(c.omitted, 3);
    assert_eq!(c.turns.first().map(|t| t.prompt.as_str()), Some("p3"));
    assert_eq!(c.turns.last().map(|t| t.prompt.as_str()), Some("p14"));
}

#[test]
fn recap_orders_segments_newest_first_and_caps_at_five() {
    let dir = tempfile::tempdir().unwrap();
    let now = now_ms();
    let mut text = chat_turn("old", "o1", now - WINDOW_MS - HOUR, "too old", "ok", false);
    for i in 0..6 {
        text.push_str(&chat_turn(&format!("c{i}"), &format!("t{i}"), now - 60_000 + i * 1_000, "p", "ok", false));
    }
    write_history(dir.path(), &text);
    let recap = recap_of(dir.path(), now);
    let ids: Vec<&str> = recap.segments.iter().map(|c| c.conv_id.as_str()).collect();
    assert_eq!(ids, vec!["c5", "c4", "c3", "c2", "c1"]);
    assert_eq!(RECAP_MAX_SEGMENTS, 5);
    assert_eq!(recap.name, "proj");
    // A project without HISTORY has nothing to recap.
    let empty = tempfile::tempdir().unwrap();
    assert!(recap_of(empty.path(), now).segments.is_empty());
}

#[test]
fn recap_keeps_earlier_segments_only_within_48h_before_the_latest_reset() {
    let dir = tempfile::tempdir().unwrap();
    let now = now_ms();
    let day = 24 * HOUR;
    // c1: worked 4 days ago, reset 3 days ago, worked until 50 h before the
    // latest reset; reset again, worked until 30 h before it.
    let latest_reset = now - 2 * HOUR;
    let mut text = chat_turn("c1", "a0", now - 4 * day, "very old", "ok", false);
    text.push_str(&chat_turn("c1", "a1", now - 3 * day, "too far back", "ok", true));
    text.push_str(&chat_turn("c1", "a2", latest_reset - 50 * HOUR, "too far back 2", "ok", false));
    text.push_str(&chat_turn("c1", "a3", latest_reset - 40 * HOUR, "inside", "ok", true));
    text.push_str(&chat_turn("c1", "a4", latest_reset - 30 * HOUR, "inside 2", "ok", false));
    // c2: one long segment that started 5 days ago and was active 10 h
    // before the latest reset — active in the window, so it counts.
    text.push_str(&chat_turn("c2", "b0", now - 5 * day, "long running", "ok", false));
    text.push_str(&chat_turn("c2", "b1", latest_reset - 10 * HOUR, "long running 2", "ok", false));
    // c3: the latest reset.
    text.push_str(&chat_turn("c3", "c0", latest_reset, "fresh", "ok", true));
    text.push_str(&chat_turn("c3", "c1", now - HOUR, "fresh 2", "ok", false));
    write_history(dir.path(), &text);
    let ids: Vec<String> = recap_of(dir.path(), now).segments.into_iter().map(|s| s.id).collect();
    assert_eq!(ids, vec!["c3/c0", "c2/b0", "c1/a3"]);
}

#[test]
fn recap_always_keeps_the_latest_segment_even_when_it_is_old() {
    let dir = tempfile::tempdir().unwrap();
    let now = now_ms();
    // The only work: a reset three days ago, active until two days ago.
    let mut text = chat_turn("c1", "a0", now - 6 * 24 * HOUR, "before", "ok", false);
    text.push_str(&chat_turn("c1", "a1", now - 3 * 24 * HOUR, "reset", "ok", true));
    text.push_str(&chat_turn("c1", "a2", now - 2 * 24 * HOUR, "after", "ok", false));
    write_history(dir.path(), &text);
    let ids: Vec<String> = recap_of(dir.path(), now).segments.into_iter().map(|s| s.id).collect();
    // The earlier segment ended three days before the reset: out.
    assert_eq!(ids, vec!["c1/a1"]);
}

#[test]
fn recap_splits_decisions_from_notes_and_takes_latest_questions() {
    let dir = tempfile::tempdir().unwrap();
    let now = now_ms();
    let mut text = chat_turn(
        "c1",
        "t0",
        now - 30_000,
        "before",
        &flagged("x", "pre-reset", &[("decision", "forgotten")], &["Q-pre"]),
        false,
    );
    text.push_str(&chat_turn(
        "c1",
        "t1",
        now - 20_000,
        "one",
        &flagged("x", "Parsing the config", &[("decision", "use X"), ("gotcha", "beware Y")], &["Q-old"]),
        true,
    ));
    text.push_str(&chat_turn(
        "c1",
        "t2",
        now - 10_000,
        "two",
        &flagged("x", "Wiring it in", &[("decision", "use Z"), ("decision", "use X")], &["Q-new"]),
        false,
    ));
    text.push_str(&chat_turn("c1", "t3", now - 5_000, "three", "no annotations here", false));
    write_history(dir.path(), &text);
    let c = &recap_of(dir.path(), now).segments[0];
    assert_eq!(c.decisions, vec!["use Z".to_string(), "use X".to_string()]);
    assert_eq!(c.notes, vec![("gotcha".to_string(), "beware Y".to_string())]);
    assert_eq!(c.open_questions, vec!["Q-new".to_string()]);
    let threads: Vec<Option<&str>> = c.turns.iter().map(|t| t.thread.as_deref()).collect();
    assert_eq!(threads, vec![Some("Parsing the config"), Some("Wiring it in"), None]);
}

#[test]
fn recap_reads_the_rotated_file_when_the_current_one_is_short() {
    let dir = tempfile::tempdir().unwrap();
    let now = now_ms();
    let path = history_path(dir.path());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut rotated = chat_turn("c1", "t1", now - 30_000, "reset here", "ok", true);
    rotated.push_str(&chat_turn("c1", "t2", now - 20_000, "middle", "ok", false));
    std::fs::write(crate::history::rotated_path(&path), rotated).unwrap();
    write_history(dir.path(), &chat_turn("c1", "t3", now - 10_000, "after rotation", "ok", false));
    let c = &recap_of(dir.path(), now).segments[0];
    assert_eq!(prompts(c), vec!["reset here", "middle", "after rotation"]);
    assert_eq!(c.reset_at_ms, Some(now - 30_000));
}

#[test]
fn response_digest_finds_next_steps_commands_and_status() {
    let body = "Done with the parser.\n\n\
        ## Next steps\n\
        1. Run the Windows build.\n\
        2. **Update** the docs.\n\
        \n\
        That wraps it up.\n\
        \n\
        Run these commands:\n\
        ```bash\n\
        $ cargo test -p core\n\
        # a comment\n\
        cargo build\n\
        ```\n\
        \n\
        Status: Blocked at step 4 until the API key arrives.\n\
        - TODO: rename the flag\n\
        - The cache is fine.";
    let d = response_digest(&flagged(body, "next: not a step", &[("decision", "## Next steps")], &[]));
    assert_eq!(
        d.next,
        vec![
            "Run the Windows build.".to_string(),
            "Update the docs.".to_string(),
            "rename the flag".to_string(),
        ]
    );
    assert_eq!(d.commands, vec!["cargo test -p core".to_string(), "cargo build".to_string()]);
    assert_eq!(d.status, vec!["Status: Blocked at step 4 until the API key arrives.".to_string()]);
    assert_eq!(
        d.closing,
        vec![
            "Status: Blocked at step 4 until the API key arrives.".to_string(),
            "TODO: rename the flag".to_string(),
            "The cache is fine.".to_string(),
        ]
    );
    assert!(!d.is_empty());
}

#[test]
fn response_digest_leaves_plain_prose_and_code_alone() {
    let body = "I looked at the lexer and changed how tokens are split. The details are in the diff.\n\n\
        ```rust\n\
        // TODO: handle tabs\n\
        ## Next\n\
        fn main() {}\n\
        ```\n\
        \n\
        ```\n\
        cargo run\n\
        ```\n\
        ```text\n\
        ~~~\n\
        ## Next steps\n\
        - not a step: the other marker does not close a fence\n\
        ```\n\
        Everything compiles.";
    let d = response_digest(body);
    assert!(d.next.is_empty(), "{:?}", d.next);
    assert!(d.commands.is_empty(), "{:?}", d.commands);
    assert!(d.status.is_empty(), "{:?}", d.status);
    assert!(d.is_empty());
    assert_eq!(
        d.closing,
        vec![
            "I looked at the lexer and changed how tokens are split. The details are in the diff.".to_string(),
            "Everything compiles.".to_string(),
        ]
    );
}

#[test]
fn recap_follow_up_reasons() {
    let dir = tempfile::tempdir().unwrap();
    let now = now_ms();
    // Questions, next steps, a command, and changes nobody reviewed.
    let busy = flagged("## Next steps\n- a\n- b\n\n```sh\nmake\n```", "t", &[], &["Q"]);
    let mut text = chat_turn("busy", "b1", now - 30_000, "p", &busy, true);
    text.push_str(&files_changed("busy", "b1", now - 29_000, 2));
    // Reviewed, nothing left.
    text.push_str(&chat_turn("done", "d1", now - 20_000, "p", "All done.", false));
    text.push_str(&files_changed("done", "d1", now - 19_000, 1));
    text.push_str(&line(
        "done",
        "d1",
        3,
        now - 18_000,
        HistoryKind::TurnReview(TurnReview {
            decisions: vec![ReviewDecision { path: "f0.rs".into(), result: "kept".into(), detail: None }],
        }),
    ));
    // A failed turn.
    text.push_str(&line("failed", "f1", 0, now - 10_000, start("title failed", "p")));
    text.push_str(&line(
        "failed",
        "f1",
        1,
        now - 9_000,
        HistoryKind::TurnEnd(TurnEnd::new(false, Some("boom".into()), 0)),
    ));
    write_history(dir.path(), &text);
    let recap = recap_of(dir.path(), now);
    let conv = |id: &str| recap.segments.iter().find(|c| c.conv_id == id).unwrap();
    assert_eq!(
        conv("busy").follow_up,
        vec!["1 open question", "2 next steps", "1 command", "changes not reviewed yet"]
    );
    assert!(conv("done").follow_up.is_empty(), "{:?}", conv("done").follow_up);
    assert_eq!(conv("done").turns[0].kept, 1);
    assert_eq!(conv("failed").follow_up, vec!["last turn failed"]);
}

// ── Summary ─────────────────────────────────────────────────────

mod summaries {
    use super::*;
    use crate::overview::summary::{
        SummaryConfig, SummaryState, SummaryStore, parse_summary, plan_summary, record_summary,
        summarize_with,
    };
    use crate::swarm::backend::mock::MockBackend;
    use crate::swarm::backend::{StopReason, UnifiedStreamEvent};

    fn on() -> SummaryConfig {
        SummaryConfig {
            enabled: true,
            model: "claude:sonnet".into(),
        }
    }

    /// Two conversations: c1 reset once (two segments), c2 one segment.
    fn project(now: i64) -> String {
        let mut text = chat_turn("c1", "a0", now - 50 * 60_000, "set up the parser", "ok", false);
        text.push_str(&chat_turn(
            "c1",
            "a1",
            now - 40 * 60_000,
            "add the lexer",
            &flagged("Done.", "Lexer added", &[("decision", "use logos")], &["Keep tabs?"]),
            true,
        ));
        text.push_str(&chat_turn("c2", "b0", now - 30 * 60_000, "fix the docs", "Docs fixed.", false));
        text
    }

    fn plan(store: &SummaryStore, root: &Path, now: i64, force: bool) -> (crate::overview::ProjectSummary, Vec<crate::overview::SummaryJob>) {
        plan_summary(store, root, "proj", root, &on(), now, force)
    }

    #[test]
    fn plans_one_job_per_segment_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let store = SummaryStore::at(cache.path().to_path_buf());
        let now = now_ms();
        write_history(dir.path(), &project(now));
        let (summary, jobs) = plan(&store, dir.path(), now, false);
        let ids: Vec<&str> = summary.items.iter().map(|i| i.id.as_str()).collect();
        // Same ids and order as the recap's segments.
        let recap_ids: Vec<String> = recap_of(dir.path(), now).segments.into_iter().map(|s| s.id).collect();
        assert_eq!(ids, recap_ids);
        assert_eq!(ids, vec!["c2/b0", "c1/a1", "c1/a0"]);
        assert!(summary.items.iter().all(|i| i.state == SummaryState::Pending));
        assert_eq!(summary.pending(), 3);
        assert_eq!(summary.items[0].title, "title c2");
        assert_eq!(summary.items[1].fallback, "Lexer added");
        assert_eq!(summary.items[0].fallback, "fix the docs");
        assert!(summary.items[1].reset && !summary.items[2].reset);
        assert_eq!(summary.since_ms(), Some(now - 50 * 60_000));
        let job_ids: Vec<&str> = jobs.iter().map(|j| j.id.as_str()).collect();
        assert_eq!(job_ids, vec!["c2/b0", "c1/a1", "c1/a0"]);
        assert_eq!(jobs[1].content_key, "1:a1");
        assert_eq!(jobs[1].model, "claude:sonnet");
        let p = &jobs[1].prompt;
        for needle in [
            "Project: proj",
            "Conversation: \"title c1\"",
            "fresh context (/reset)",
            "User: add the lexer",
            "Agent's note: Lexer added",
            "Agent: Done.",
            "Decisions: use logos",
            "Still open: Keep tabs?",
            "{\"headline\": \"...\", \"summary\": \"...\"}",
        ] {
            assert!(p.contains(needle), "missing {needle:?} in\n{p}");
        }
        // The annotation block itself never reaches the prompt.
        assert!(!p.contains("turn_annotations"), "{p}");
        // Nothing was written yet.
        assert_eq!(std::fs::read_dir(cache.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_recorded_summary_is_ready_until_the_segment_grows() {
        let dir = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let store = SummaryStore::at(cache.path().to_path_buf());
        let now = now_ms();
        write_history(dir.path(), &project(now));
        let (_, jobs) = plan(&store, dir.path(), now, false);
        for job in &jobs {
            record_summary(&store, job, Ok((format!("did {}", job.id), "In short.".into())), now).unwrap();
        }
        let (summary, jobs) = plan(&store, dir.path(), now, false);
        assert!(jobs.is_empty(), "{jobs:?}");
        match &summary.items[0].state {
            SummaryState::Ready(s) => {
                assert_eq!(s.headline, "did c2/b0");
                assert_eq!(s.model, "claude:sonnet");
            }
            other => panic!("{other:?}"),
        }
        // A new finished turn in c2: only that segment is due again, and its
        // old summary stays on show meanwhile.
        append_history(dir.path(), &chat_turn("c2", "b1", now - 10 * 60_000, "and the README", "ok", false));
        let (summary, jobs) = plan(&store, dir.path(), now, false);
        let job_ids: Vec<&str> = jobs.iter().map(|j| j.id.as_str()).collect();
        assert_eq!(job_ids, vec!["c2/b0"]);
        assert_eq!(jobs[0].content_key, "2:b1");
        assert!(matches!(&summary.items[0].state, SummaryState::Outdated(s) if s.headline == "did c2/b0"));
        assert!(matches!(summary.items[1].state, SummaryState::Ready(_)));
        // A turn that is still running is not summarised.
        append_history(dir.path(), &line("c2", "b2", 0, now - 60_000, start("title c2", "still going")));
        let (_, again) = plan(&store, dir.path(), now, false);
        assert_eq!(again[0].content_key, "2:b1");
    }

    #[test]
    fn a_failure_waits_unless_forced_and_off_sends_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let store = SummaryStore::at(cache.path().to_path_buf());
        let now = now_ms();
        write_history(dir.path(), &project(now));
        let (_, jobs) = plan(&store, dir.path(), now, false);
        record_summary(&store, &jobs[0], Err("not signed in".into()), now).unwrap();
        let (summary, jobs_after) = plan(&store, dir.path(), now + 1_000, false);
        assert_eq!(summary.items[0].state, SummaryState::Failed("not signed in".into()));
        assert_eq!(summary.items[0].error.as_deref(), Some("not signed in"));
        assert!(!jobs_after.iter().any(|j| j.id == "c2/b0"));
        // Forced, or once the retry delay is over, it is tried again.
        let (_, forced) = plan(&store, dir.path(), now + 1_000, true);
        assert!(forced.iter().any(|j| j.id == "c2/b0"));
        let later = now + crate::overview::summary::RETRY_AFTER_MS + 1;
        let (_, retried) = plan(&store, dir.path(), later, false);
        assert!(retried.iter().any(|j| j.id == "c2/b0"));
        // Another model is not held back by this model's failure.
        let other = SummaryConfig { enabled: true, model: "codex:gpt-6.1-sol".into() };
        let (_, other_jobs) = plan_summary(&store, dir.path(), "proj", dir.path(), &other, now + 1_000, false);
        assert!(other_jobs.iter().any(|j| j.id == "c2/b0"));
        // Off: no model call, every segment says so.
        let off = SummaryConfig { enabled: false, model: "claude:sonnet".into() };
        let (summary, jobs) = plan_summary(&store, dir.path(), "proj", dir.path(), &off, now, true);
        assert!(jobs.is_empty());
        assert!(!summary.enabled);
        assert!(summary.items.iter().all(|i| i.state == SummaryState::Off && i.error.is_none()));
    }

    #[test]
    fn segments_no_longer_covered_leave_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let store = SummaryStore::at(cache.path().to_path_buf());
        let now = now_ms();
        write_history(dir.path(), &project(now));
        let (_, jobs) = plan(&store, dir.path(), now, false);
        for job in &jobs {
            record_summary(&store, job, Ok(("h".into(), "s".into())), now).unwrap();
        }
        let file = std::fs::read_dir(cache.path()).unwrap().next().unwrap().unwrap().path();
        assert!(std::fs::read_to_string(&file).unwrap().contains("c1/a0"));
        // Five newer segments push the three out of the selection.
        let mut text = String::new();
        for i in 0..5 {
            text.push_str(&chat_turn(&format!("n{i}"), &format!("n{i}"), now - 5 * 60_000 + i * 1_000, "p", "ok", false));
        }
        append_history(dir.path(), &text);
        let (summary, _) = plan(&store, dir.path(), now, false);
        assert_eq!(summary.items.len(), 5);
        let body = std::fs::read_to_string(&file).unwrap();
        assert!(!body.contains("c1/a0") && !body.contains("c2/b0"), "{body}");
        // A cache written for another card is never read for this one.
        let other = tempfile::tempdir().unwrap();
        write_history(other.path(), &project(now));
        let (summary, _) = plan(&store, other.path(), now, false);
        assert!(summary.items.iter().all(|i| i.state == SummaryState::Pending));
    }

    #[test]
    fn the_prompt_redacts_secrets_and_shortens_old_turns() {
        let dir = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let store = SummaryStore::at(cache.path().to_path_buf());
        let now = now_ms();
        let secret = format!("{}{}", "sk-ant-api03-", "Xq7Lm2Pz9Rt4Vw8Ky3Nb6Hc1Jd5Fg0Sa"); // pragma: allowlist secret
        let long = "x".repeat(5_000);
        let mut text = String::new();
        for i in 0..35 {
            let prompt = if i == 0 { format!("use key {secret} please {long}") } else { format!("step {i}") };
            text.push_str(&chat_turn("c1", &format!("t{i:02}"), now - 100 * 60_000 + i * 60_000, &prompt, &format!("reply {i} {long}"), false));
        }
        write_history(dir.path(), &text);
        let (_, jobs) = plan(&store, dir.path(), now, false);
        let p = &jobs[0].prompt;
        assert!(!p.contains("Xq7Lm2Pz9Rt4"), "secret leaked");
        assert!(p.contains("[REDACTED:anthropic-api-key]"));
        // Turns 1–5 are older than the newest 30: no reply excerpt.
        assert!(!p.contains("reply 0 "), "old turn kept its reply");
        assert!(p.contains("## Turn 1 ·") && p.contains("## Turn 35 ·"));
        assert!(p.contains("Agent: reply 34 "));
        // Long replies keep their start and end only.
        assert!(p.len() < 35 * 2_500, "prompt is {} bytes", p.len());
    }

    #[test]
    fn replies_parse_as_json_or_plain_text() {
        let (h, s) = parse_summary("```json\n{\"headline\": \"Added the lexer\", \"summary\": \"It works.\\nTabs open.\"}\n```").unwrap();
        assert_eq!((h.as_str(), s.as_str()), ("Added the lexer", "It works. Tabs open."));
        let (h, s) = parse_summary("## Fixed the docs\nThe README is current.\nNothing left.").unwrap();
        assert_eq!((h.as_str(), s.as_str()), ("Fixed the docs", "The README is current. Nothing left."));
        // No headline: the summary's first sentence.
        let (h, _) = parse_summary("{\"summary\": \"Split the parser. Then tests.\"}").unwrap();
        assert_eq!(h, "Split the parser.");
        let (h, _) = parse_summary(&format!("{{\"headline\": \"{}\", \"summary\": \"x\"}}", "w".repeat(300))).unwrap();
        assert_eq!(h.chars().count(), crate::overview::summary::HEADLINE_CHARS + 1);
        assert!(parse_summary("   \n").is_err());
    }

    #[tokio::test]
    async fn summarize_with_asks_the_backend_and_parses() {
        let cache = tempfile::tempdir().unwrap();
        let backend = MockBackend::new(
            "mock",
            vec![
                UnifiedStreamEvent::TextDelta("{\"headline\": \"Added the lexer\",".into()),
                UnifiedStreamEvent::TextDelta(" \"summary\": \"Done.\"}".into()),
                UnifiedStreamEvent::Done(StopReason::EndTurn),
            ],
        );
        let job = crate::overview::SummaryJob {
            card_key: PathBuf::from("/p"),
            id: "c1/t1".into(),
            content_key: "1:t1".into(),
            model: "claude:sonnet".into(),
            end_ms: 0,
            prompt: "summarise".into(),
        };
        let cwd = cache.path().join("overview");
        let out = summarize_with(&backend, &job, &cwd).await.unwrap();
        assert_eq!(out, ("Added the lexer".to_string(), "Done.".to_string()));
        assert!(cwd.is_dir());
    }

    /// Live: one real call to the default model through its CLI, on a
    /// synthetic segment. `cargo test -p gaviero-core --lib live_default_model -- --ignored`.
    #[tokio::test]
    #[ignore = "calls the real claude:sonnet through the Claude CLI"]
    async fn live_default_model_writes_a_summary() {
        let dir = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let store = SummaryStore::at(cache.path().to_path_buf());
        let now = now_ms();
        write_history(dir.path(), &project(now));
        let (_, jobs) = plan(&store, dir.path(), now, false);
        let job = jobs.iter().find(|j| j.id == "c1/a1").unwrap();
        let (headline, summary) = crate::overview::summary::summarize(job, store.dir()).await.unwrap();
        eprintln!("headline: {headline}\nsummary: {summary}");
        assert!(!headline.is_empty() && headline.chars().count() <= crate::overview::summary::HEADLINE_CHARS + 1);
        assert!(!summary.is_empty());
        // Nothing but the model's own scratch lands in the cache folder.
        let names: Vec<String> = std::fs::read_dir(cache.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(names.iter().all(|n| n == ".gaviero"), "{names:?}");
    }

    #[test]
    fn config_comes_from_the_project_settings() {
        let dir = tempfile::tempdir().unwrap();
        let gav = dir.path().join(".gaviero");
        std::fs::create_dir_all(&gav).unwrap();
        std::fs::write(
            gav.join("settings.json"),
            r#"{"overview": {"summary": {"enabled": false, "model": "codex:gpt-6.1-sol"}}}"#,
        )
        .unwrap();
        let config = SummaryConfig::for_project(dir.path());
        assert_eq!(config, SummaryConfig { enabled: false, model: "codex:gpt-6.1-sol".into() });
        assert_eq!(SummaryConfig::default().model, "claude:sonnet");
    }
}
