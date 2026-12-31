use super::authors::Author;
use super::*;

struct Ws {
    _dir: tempfile::TempDir,
    root: PathBuf,
    cap: Arc<TurnCapture>,
}

fn ws() -> Ws {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("ws");
    std::fs::create_dir_all(&root).unwrap();
    let cap = TurnCapture::for_workspace(&root);
    Ws {
        _dir: dir,
        root,
        cap,
    }
}

impl Ws {
    fn scope(&self) -> CaptureScope {
        CaptureScope {
            roots: vec![self.root.clone()],
            ..CaptureScope::default()
        }
    }

    fn write(&self, rel: &str, body: &str) {
        let p = self.root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }

    fn read(&self, rel: &str) -> Option<String> {
        std::fs::read_to_string(self.root.join(rel)).ok()
    }

    fn turn(&self, id: &str, edit: impl FnOnce(&Ws)) -> TurnChangeSet {
        let h = self.cap.begin(id, Some("conv"), self.scope()).unwrap();
        edit(self);
        self.cap.end(h, TurnOutcome::Completed).unwrap().set
    }
}

fn kinds(set: &TurnChangeSet) -> Vec<(String, ChangeKind)> {
    set.files.iter().map(|c| (c.rel.clone(), c.kind)).collect()
}

/// Make the blob store unwritable: a plain file where `objects/` must go.
fn break_store(w: &Ws) {
    let objects = w.root.join(".gaviero/turns/objects");
    let _ = std::fs::remove_dir_all(&objects);
    std::fs::create_dir_all(objects.parent().unwrap()).unwrap();
    std::fs::write(&objects, "not a directory").unwrap();
}

#[test]
fn begin_fails_when_the_blob_store_cannot_be_written() {
    let w = ws();
    w.write("a.txt", "v1\n");
    break_store(&w);
    // An error sends the caller to the Write Gate; an Ok with `a.txt`
    // missing from the baseline would let edits to it land unreviewed.
    assert!(w.cap.begin("t1", Some("conv"), w.scope()).is_err());
}

#[test]
fn a_store_that_breaks_mid_turn_still_reports_the_change() {
    let w = ws();
    w.write("a.txt", "v1\n");
    let h = w.cap.begin("t1", Some("conv"), w.scope()).unwrap();
    w.write("a.txt", "v2\n");
    break_store(&w);
    let set = w.cap.end(h, TurnOutcome::Completed).unwrap().set;
    assert_eq!(kinds(&set), vec![("a.txt".into(), ChangeKind::Modified)]);
    assert!(set.warnings.iter().any(|m| m.contains("without its content")));
}

#[test]
fn detects_add_modify_delete_rename_made_by_anything() {
    let w = ws();
    w.write("keep.txt", "same\n");
    w.write("mod.txt", "before\n");
    w.write("del.txt", "doomed\n");
    w.write("old.txt", "moved\n");

    let set = w.turn("t1", |w| {
        // What a shell command would do — no tool channel involved.
        w.write("mod.txt", "after\n");
        w.write("new.txt", "fresh\n");
        std::fs::remove_file(w.root.join("del.txt")).unwrap();
        std::fs::rename(w.root.join("old.txt"), w.root.join("moved.txt")).unwrap();
    });

    assert_eq!(
        kinds(&set),
        vec![
            ("del.txt".into(), ChangeKind::Deleted),
            ("mod.txt".into(), ChangeKind::Modified),
            ("moved.txt".into(), ChangeKind::Added),
            ("new.txt".into(), ChangeKind::Added),
            ("old.txt".into(), ChangeKind::Deleted),
        ]
    );
    assert!(set.files.iter().all(|c| c.revertible));
}

#[test]
fn revert_restores_every_kind_byte_exact() {
    let w = ws();
    w.write("mod.txt", "no trailing newline");
    w.write("del.txt", "doomed\n");
    let set = w.turn("t1", |w| {
        w.write("mod.txt", "changed\n");
        w.write("new.txt", "fresh\n");
        std::fs::remove_file(w.root.join("del.txt")).unwrap();
    });
    for c in &set.files {
        assert_eq!(
            revert_file(&w.cap, c, false).unwrap(),
            RevertOutcome::Reverted,
            "{}",
            c.rel
        );
    }
    assert_eq!(w.read("mod.txt").as_deref(), Some("no trailing newline"));
    assert_eq!(w.read("del.txt").as_deref(), Some("doomed\n"));
    assert_eq!(w.read("new.txt"), None);
}

#[test]
fn revert_refuses_a_drifted_file_unless_forced() {
    let w = ws();
    w.write("a.txt", "v1\n");
    let set = w.turn("t1", |w| w.write("a.txt", "v2\n"));
    w.write("a.txt", "v3 user edit\n");
    let c = &set.files[0];
    assert!(has_drifted(c));
    assert_eq!(
        revert_file(&w.cap, c, false).unwrap(),
        RevertOutcome::Drifted
    );
    assert_eq!(w.read("a.txt").as_deref(), Some("v3 user edit\n"));
    assert_eq!(
        revert_file(&w.cap, c, true).unwrap(),
        RevertOutcome::Reverted
    );
    assert_eq!(w.read("a.txt").as_deref(), Some("v1\n"));
}

#[test]
fn hunk_revert_keeps_the_other_hunks() {
    let w = ws();
    let before: String = (0..20).map(|i| format!("line {i}\n")).collect();
    w.write("f.txt", &before);
    let set = w.turn("t1", |w| {
        let after = before
            .replace("line 1\n", "LINE 1\n")
            .replace("line 18\n", "LINE 18\n");
        w.write("f.txt", &after);
    });
    let c = &set.files[0];
    let hunks = file_hunks(&w.cap, c).unwrap();
    assert_eq!(hunks.len(), 2);
    assert_eq!(
        revert_hunks(&w.cap, c, &[1], false).unwrap(),
        RevertOutcome::Reverted
    );
    let now = w.read("f.txt").unwrap();
    assert!(
        now.contains("LINE 1\n") && now.contains("line 18\n"),
        "{now}"
    );
}

#[test]
fn unchanged_tree_and_rewritten_identical_bytes_are_empty() {
    let w = ws();
    w.write("a.txt", "same\n");
    let set = w.turn("t1", |w| w.write("a.txt", "same\n"));
    assert!(set.is_empty(), "{set:?}");
}

#[test]
fn same_tick_rewrite_with_equal_size_is_still_detected() {
    let w = ws();
    w.write("a.txt", "aaaa\n");
    let p = w.root.join("a.txt");
    let mtime = std::fs::metadata(&p).unwrap().modified().unwrap();
    let set = w.turn("t1", |w| {
        w.write("a.txt", "bbbb\n");
        // Force the mtime back: only the racy guard can catch this.
        std::fs::File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
    });
    assert_eq!(kinds(&set), vec![("a.txt".into(), ChangeKind::Modified)]);
}

#[test]
fn host_writes_are_not_attributed_to_the_agent() {
    let w = ws();
    w.write("editor.txt", "v1\n");
    w.write("agent.txt", "v1\n");
    let set = w.turn("t1", |w| {
        w.write("editor.txt", "saved by user\n");
        w.cap
            .ledger()
            .record(&w.root.join("editor.txt"), Some(b"saved by user\n"));
        w.write("agent.txt", "v2\n");
    });
    assert_eq!(
        kinds(&set),
        vec![("agent.txt".into(), ChangeKind::Modified)]
    );
}

#[test]
fn sensitive_paths_are_auto_reverted() {
    let w = ws();
    w.write(".gitignore", ".env\n");
    w.write(".env", "SECRET=old\n");
    let mut set = w.turn("t1", |w| {
        w.write(".env", "SECRET=new\n");
        w.write("ok.txt", "x\n");
    });
    w.cap.auto_revert_sensitive(&mut set);
    assert_eq!(kinds(&set), vec![("ok.txt".into(), ChangeKind::Added)]);
    assert_eq!(set.auto_reverted, vec![".env".to_string()]);
    assert_eq!(w.read(".env").as_deref(), Some("SECRET=old\n"));
}

#[test]
fn edits_in_included_ignored_folders_are_reviewed_and_revertible() {
    let w = ws();
    w.write(".gitignore", "plans/\ntarget/\n");
    w.write("plans/next.md", "v1\n");
    w.write("target/debug/out", "old\n");
    let scope = CaptureScope {
        include_ignored: vec!["plans".into()],
        ..w.scope()
    };
    let h = w.cap.begin("t1", Some("conv"), scope).unwrap();
    w.write("plans/next.md", "v2\n");
    w.write("plans/new.md", "fresh\n");
    w.write("target/debug/out", "rebuilt\n");
    let set = w.cap.end(h, TurnOutcome::Completed).unwrap().set;
    assert_eq!(
        kinds(&set),
        vec![
            ("plans/new.md".into(), ChangeKind::Added),
            ("plans/next.md".into(), ChangeKind::Modified),
        ]
    );
    let modified = set.files.iter().find(|c| c.rel == "plans/next.md").unwrap();
    assert!(modified.revertible);
    assert_eq!(revert_file(&w.cap, modified, false).unwrap(), RevertOutcome::Reverted);
    assert_eq!(w.read("plans/next.md").as_deref(), Some("v1\n"));
}

#[test]
fn overlapping_turns_mark_each_other() {
    let w = ws();
    w.write("shared.txt", "v1\n");
    w.write("a_only.txt", "v1\n");
    let a = w.cap.begin("turn-a", Some("conv-a"), w.scope()).unwrap();
    let b = w.cap.begin("turn-b", Some("conv-b"), w.scope()).unwrap();
    w.write("shared.txt", "from a\n");
    w.write("a_only.txt", "from a\n");
    let a_end = w.cap.end(a, TurnOutcome::Completed).unwrap();
    w.cap
        .save_pending(&PendingReview::new(a_end.set.clone()))
        .unwrap();
    w.write("shared.txt", "from b\n");
    let b_end = w.cap.end(b, TurnOutcome::Completed).unwrap();

    // A filesystem diff cannot attribute a write inside two open windows: B
    // sees A's `a_only.txt` write too. Both reviews carry the mark instead.
    for rel in ["shared.txt", "a_only.txt"] {
        let in_b = b_end.set.files.iter().find(|c| c.rel == rel).unwrap();
        assert_eq!(in_b.overlap_with, vec!["turn-a".to_string()], "{rel}");
    }
    assert_eq!(b_end.overlapped_reviews, vec!["turn-a".to_string()]);
    let a_pending = w.cap.load_pending();
    for c in &a_pending[0].set.files {
        assert_eq!(c.overlap_with, vec!["turn-b".to_string()], "{}", c.rel);
    }
}

#[test]
fn a_turn_that_ended_before_another_began_is_not_an_overlap() {
    let w = ws();
    w.write("f.txt", "v1\n");
    let a = w.turn("turn-a", |w| w.write("f.txt", "a\n"));
    w.cap.save_pending(&PendingReview::new(a)).unwrap();
    let b = w.turn("turn-b", |w| w.write("f.txt", "b\n"));
    assert!(b.files[0].overlap_with.is_empty());
}

#[test]
fn background_saves_never_land_after_the_archive() {
    let w = ws();
    w.write("f.txt", "v1\n");
    let set = w.turn("t1", |w| w.write("f.txt", "v2\n"));
    let review = PendingReview::new(set);
    for _ in 0..20 {
        w.cap.save_pending_later(review.clone());
    }
    w.cap.archive_later(ReviewedTurn {
        set: review.set.clone(),
        resolved: Default::default(),
    });
    w.cap.flush();
    assert!(w.cap.load_pending().is_empty());
    assert_eq!(w.cap.recent_reviewed().len(), 1);
}

#[test]
fn resolve_applies_decisions_and_archives() {
    let w = ws();
    w.write("keep.txt", "k1\n");
    w.write("back.txt", "b1\n");
    let set = w.turn("t1", |w| {
        w.write("keep.txt", "k2\n");
        w.write("back.txt", "b2\n");
    });
    let mut review = PendingReview::new(set);
    w.cap.save_pending(&review).unwrap();
    let back_key = review
        .set
        .files
        .iter()
        .find(|c| c.rel == "back.txt")
        .unwrap()
        .key();
    review
        .decisions
        .insert(back_key.clone(), FileDecision::Revert);

    let done = w.cap.resolve(&review, &HashSet::new());
    assert_eq!(
        done.resolved.get(&back_key),
        Some(&ResolvedDecision::Reverted)
    );
    assert_eq!(w.read("keep.txt").as_deref(), Some("k2\n"));
    assert_eq!(w.read("back.txt").as_deref(), Some("b1\n"));
    assert!(w.cap.load_pending().is_empty());
    assert_eq!(w.cap.recent_reviewed().len(), 1);

    // The revert is a host write: the next turn does not report it.
    let next = w.turn("t2", |_| {});
    assert!(next.is_empty(), "{next:?}");
}

#[test]
fn retention_keeps_the_last_five_reviewed_turns() {
    let w = ws();
    w.write("f.txt", "0\n");
    for i in 1..=7 {
        // The end times, which are milliseconds, tell which one is newer.
        std::thread::sleep(std::time::Duration::from_millis(2));
        let set = w.turn(&format!("t{i}"), |w| w.write("f.txt", &format!("{i}\n")));
        w.cap.resolve(&PendingReview::new(set), &HashSet::new());
    }
    let recent = w.cap.recent_reviewed();
    assert_eq!(recent.len(), RETAINED_TURNS);
    assert_eq!(recent[0].set.turn_id, "t7");
    // Everything is inside the grace window so far; collect as if it had passed.
    assert!(w.cap.store().contains(&store::hash_bytes(b"0\n")));
    w.cap.gc_with_grace(std::time::Duration::ZERO);
    // t3's pre-image ("2\n") is still recoverable; t1's ("0\n") is gone.
    assert!(w.cap.store().contains(&store::hash_bytes(b"2\n")));
    assert!(!w.cap.store().contains(&store::hash_bytes(b"0\n")));
}

#[test]
fn a_pinned_turn_outlives_retention_until_unpinned() {
    let w = ws();
    w.write("f.txt", "0\n");
    // t1 is a prompt-queue block: pinned before it ends, like the TUI does.
    w.cap.pin_turn("t1").unwrap();
    for i in 1..=7 {
        // Distinct end times, so retention ranks t1 oldest for sure.
        std::thread::sleep(std::time::Duration::from_millis(2));
        let set = w.turn(&format!("t{i}"), |w| w.write("f.txt", &format!("{i}\n")));
        w.cap.resolve(&PendingReview::new(set), &HashSet::new());
    }
    w.cap.gc_with_grace(std::time::Duration::ZERO);
    let archive = w.root.join(".gaviero/turns/sets/t1.json");
    assert!(archive.exists(), "the pinned archive is kept");
    assert!(w.cap.store().contains(&store::hash_bytes(b"0\n")), "its pre-image too");
    assert!(w.cap.store().contains(&store::hash_bytes(b"1\n")), "and its post-image");
    assert!(!w.root.join(".gaviero/turns/sets/t2.json").exists(), "t2 is past retention");
    let recent: Vec<String> = w.cap.recent_reviewed().into_iter().map(|r| r.set.turn_id).collect();
    assert_eq!(recent.len(), RETAINED_TURNS + 1, "{recent:?}");
    assert!(recent.contains(&"t1".to_string()), "a pinned turn can still be undone: {recent:?}");

    w.cap.unpin_turn("t1");
    let recent: Vec<String> = w.cap.recent_reviewed().into_iter().map(|r| r.set.turn_id).collect();
    assert!(!recent.contains(&"t1".to_string()), "{recent:?}");
    w.cap.gc_with_grace(std::time::Duration::ZERO);
    assert!(!archive.exists());
    assert!(!w.cap.store().contains(&store::hash_bytes(b"0\n")));
}

#[test]
fn between_turn_changes_are_reported_at_the_next_begin() {
    let w = ws();
    w.write("a.txt", "1\n");
    let _ = w.turn("t1", |_| {});
    w.write("a.txt", "user edit\n");
    let h = w.cap.begin("t2", None, w.scope()).unwrap();
    assert_eq!(h.between_turns, vec!["a.txt".to_string()]);
    let set = w.cap.end(h, TurnOutcome::Completed).unwrap().set;
    assert!(set.is_empty());
}

#[cfg(unix)]
fn mode_of(p: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).unwrap().permissions().mode() & 0o7777
}

#[cfg(unix)]
fn chmod(p: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(unix)]
#[test]
fn revert_of_a_delete_restores_the_pre_turn_mode() {
    let w = ws();
    w.write("run.sh", "#!/bin/sh\necho hi\n");
    w.write("secret.conf", "k=v\n");
    chmod(&w.root.join("run.sh"), 0o755);
    chmod(&w.root.join("secret.conf"), 0o640);
    let set = w.turn("t1", |w| {
        std::fs::remove_file(w.root.join("run.sh")).unwrap();
        std::fs::remove_file(w.root.join("secret.conf")).unwrap();
    });
    for c in &set.files {
        assert_eq!(c.kind, ChangeKind::Deleted, "{}", c.rel);
        assert_eq!(revert_file(&w.cap, c, false).unwrap(), RevertOutcome::Reverted);
    }
    assert_eq!(w.read("run.sh").as_deref(), Some("#!/bin/sh\necho hi\n"));
    assert_eq!(mode_of(&w.root.join("run.sh")), 0o755);
    assert_eq!(mode_of(&w.root.join("secret.conf")), 0o640);
}

#[cfg(unix)]
#[test]
fn revert_of_an_edit_restores_the_pre_turn_mode() {
    let w = ws();
    w.write("run.sh", "#!/bin/sh\n");
    chmod(&w.root.join("run.sh"), 0o755);
    let set = w.turn("t1", |w| {
        w.write("run.sh", "#!/bin/sh\nrm -rf build\n");
        chmod(&w.root.join("run.sh"), 0o644);
    });
    assert_eq!(revert_file(&w.cap, &set.files[0], false).unwrap(), RevertOutcome::Reverted);
    assert_eq!(mode_of(&w.root.join("run.sh")), 0o755);
}

#[cfg(unix)]
#[test]
fn a_chmod_between_turns_reaches_the_baseline() {
    let w = ws();
    w.write("run.sh", "#!/bin/sh\n");
    let p = w.root.join("run.sh");
    // Old enough that the next begin reuses the entry instead of rehashing.
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    std::fs::File::options().write(true).open(&p).unwrap().set_modified(old).unwrap();
    chmod(&p, 0o644);
    let _ = w.turn("t1", |_| {});
    // A chmod changes neither size nor mtime.
    chmod(&p, 0o755);
    let set = w.turn("t2", |w| std::fs::remove_file(w.root.join("run.sh")).unwrap());
    assert_eq!(set.files[0].before.as_ref().unwrap().mode, Some(0o755));
    revert_file(&w.cap, &set.files[0], false).unwrap();
    assert_eq!(mode_of(&p), 0o755);
}

#[cfg(unix)]
#[test]
fn a_restore_without_a_recorded_mode_is_not_private() {
    // Records written before modes were captured: the restored file gets the
    // mode any new file would, not the temp file's 0600.
    let w = ws();
    let plain = w.root.join("plain.txt");
    std::fs::write(&plain, "x").unwrap();
    let restored = w.root.join("restored.txt");
    store::restore_write(&restored, b"x", None).unwrap();
    assert_eq!(mode_of(&restored), mode_of(&plain));
}

// ── Write-claim attribution ──────────────────────────────────────────────

use crate::write_claims::{ClaimJournal, ClaimWriter, FileWrite, WriterKind};

fn journal(w: &Ws) -> ClaimJournal {
    ClaimJournal::at(w._dir.path().join("claims"))
}

/// Open a turn attributed against `journal`, with its own `ChatTurn` writer.
fn open_attributed(w: &Ws, journal: &ClaimJournal, id: &str) -> (TurnHandle, Arc<ClaimWriter>) {
    let h = w.cap.begin(id, Some("conv"), w.scope()).unwrap();
    let writer = journal
        .register(
            &format!("chat-test-{id}"),
            WriterKind::ChatTurn,
            "chat 'test'",
            w.scope().roots,
        )
        .unwrap();
    let (roots, entries) = h.claim_baseline();
    writer.set_baseline(roots, entries);
    (h.attribute(journal.clone(), writer.clone()), writer)
}

fn attributed_turn(
    w: &Ws,
    journal: &ClaimJournal,
    id: &str,
    edit: impl FnOnce(&Ws, &ClaimWriter),
) -> TurnChangeSet {
    let (h, writer) = open_attributed(w, journal, id);
    edit(w, &writer);
    w.cap.end(h, TurnOutcome::Completed).unwrap().set
}

fn file<'a>(set: &'a TurnChangeSet, rel: &str) -> &'a FileChange {
    set.files
        .iter()
        .find(|c| c.rel == rel)
        .unwrap_or_else(|| panic!("{rel} not in {:?}", kinds(set)))
}

/// A writer registered from here on starts strictly later.
fn tick() {
    std::thread::sleep(std::time::Duration::from_millis(2));
}

const CLI: &str = "gaviero-cli 'x' · u1";

#[test]
fn foreign_claimed_change_is_left_out() {
    let w = ws();
    w.write("a.txt", "v1\n");
    w.write("b.txt", "v1\n");
    let j = journal(&w);
    let cli = j
        .register("cli-u1", WriterKind::SwarmAgent, CLI, vec![w.root.clone()])
        .unwrap();
    let set = attributed_turn(&w, &j, "t1", |w, _| {
        w.write("a.txt", "mine\n");
        w.write("b.txt", "theirs\n");
        cli.record(&FileWrite::unknown(w.root.join("b.txt")));
    });
    assert_eq!(kinds(&set), vec![("a.txt".into(), ChangeKind::Modified)]);
    assert_eq!(
        set.left_out,
        vec![LeftOut {
            rel: "b.txt".into(),
            root: w.root.clone(),
            writer: CLI.into(),
        }]
    );
    assert_eq!(file(&set, "a.txt").maybe_from, vec![CLI.to_string()]);
}

#[test]
fn own_claimed_change_is_kept_without_tags_even_with_others_active() {
    let w = ws();
    w.write("a.txt", "v1\n");
    let j = journal(&w);
    let _cli = j
        .register("cli-u1", WriterKind::SwarmAgent, CLI, vec![w.root.clone()])
        .unwrap();
    let set = attributed_turn(&w, &j, "t1", |w, me| {
        w.write("a.txt", "mine\n");
        me.record(&FileWrite::unknown(w.root.join("a.txt")));
    });
    assert_eq!(kinds(&set), vec![("a.txt".into(), ChangeKind::Modified)]);
    let a = file(&set, "a.txt");
    assert!(a.maybe_from.is_empty());
    assert!(a.overlap_with.is_empty());
    assert!(set.left_out.is_empty());
    assert!(!set.warnings.iter().any(|m| m.contains("⚠shared")));
}

#[test]
fn both_claimed_change_is_kept_and_overlap_marked_with_label() {
    let w = ws();
    w.write("a.txt", "v1\n");
    let j = journal(&w);
    let cli = j
        .register("cli-u1", WriterKind::SwarmAgent, CLI, vec![w.root.clone()])
        .unwrap();
    let set = attributed_turn(&w, &j, "t1", |w, me| {
        w.write("a.txt", "mine\n");
        me.record(&FileWrite::unknown(w.root.join("a.txt")));
        w.write("a.txt", "theirs\n");
        cli.record(&FileWrite::unknown(w.root.join("a.txt")));
    });
    assert_eq!(kinds(&set), vec![("a.txt".into(), ChangeKind::Modified)]);
    assert_eq!(file(&set, "a.txt").overlap_with, vec![CLI.to_string()]);
    assert!(set.left_out.is_empty());
}

#[test]
fn later_writer_noop_claim_cannot_hide_this_turns_change() {
    let w = ws();
    w.write("c.txt", "v1\n");
    let j = journal(&w);
    let set = attributed_turn(&w, &j, "t1", |w, _| {
        // The turn changes c.txt without a claim (Bash, say).
        w.write("c.txt", "mine\n");
        tick();
        // A writer started mid-turn claims a no-op write of those bytes.
        let late = j
            .register("late", WriterKind::SwarmAgent, "late", vec![w.root.clone()])
            .unwrap();
        let path = w.root.join("c.txt");
        late.record(&FileWrite {
            path: path.clone(),
            before: crate::write_claims::Before::Hash(hash_file(&path).unwrap()),
        });
    });
    assert_eq!(kinds(&set), vec![("c.txt".into(), ChangeKind::Modified)]);
    assert!(set.left_out.is_empty());
    assert_eq!(file(&set, "c.txt").maybe_from, vec!["late".to_string()]);
}

#[test]
fn host_writer_claim_hides_like_the_ledger() {
    let w = ws();
    w.write("editor.txt", "v1\n");
    w.write("agent.txt", "v1\n");
    let j = journal(&w);
    let set = attributed_turn(&w, &j, "t1", |w, _| {
        tick();
        // Another TUI's editor (not this capture's ledger), started mid-turn:
        // the host is trusted without a before-hash.
        let editor = j
            .register("editor-9", WriterKind::Host, "editor", vec![w.root.clone()])
            .unwrap();
        w.write("editor.txt", "saved by user\n");
        editor.record(&FileWrite::unknown(w.root.join("editor.txt")));
        w.write("agent.txt", "v2\n");
    });
    assert_eq!(
        kinds(&set),
        vec![("agent.txt".into(), ChangeKind::Modified)]
    );
    assert_eq!(set.left_out.len(), 1);
    assert_eq!(set.left_out[0].rel, "editor.txt");
    assert_eq!(set.left_out[0].writer, "editor");
    // The editor is never named as a possible source.
    assert!(file(&set, "agent.txt").maybe_from.is_empty());

    // This capture's own host writes reach the journal as `editor` claims.
    let host = j
        .register("editor-1", WriterKind::Host, "editor", vec![w.root.clone()])
        .unwrap();
    w.cap.set_host_writer(host);
    let p = w.root.join("saved.txt");
    std::fs::write(&p, "x").unwrap();
    w.cap.record_host_write(&p, Some(b"x"));
    assert!(w.cap.ledger().attributes(&p, Some(&store::hash_bytes(b"x")), 0));
    let snap = j.snapshot(0);
    let rec = snap
        .writers
        .iter()
        .find(|r| r.info.id == "editor-1")
        .unwrap();
    assert_eq!(rec.claims.len(), 1);
    assert_eq!(rec.claims[0].key, crate::write_claims::claim_key(&p));
}

#[test]
fn attribution_off_reports_everything_like_today() {
    let w = ws();
    w.write("a.txt", "v1\n");
    w.write("b.txt", "v1\n");
    let j = journal(&w);
    let cli = j
        .register("cli-u1", WriterKind::SwarmAgent, CLI, vec![w.root.clone()])
        .unwrap();
    // No `.attribute(..)`.
    let set = w.turn("t1", |w| {
        w.write("a.txt", "mine\n");
        w.write("b.txt", "theirs\n");
        cli.record(&FileWrite::unknown(w.root.join("b.txt")));
    });
    assert_eq!(
        kinds(&set),
        vec![
            ("a.txt".into(), ChangeKind::Modified),
            ("b.txt".into(), ChangeKind::Modified),
        ]
    );
    assert!(set.files.iter().all(|c| c.maybe_from.is_empty()));
    assert!(set.left_out.is_empty());
    assert!(set.warnings.is_empty());
}

#[test]
fn shared_warning_names_the_writers() {
    let w = ws();
    let j = journal(&w);
    let _cli = j
        .register("cli-u1", WriterKind::SwarmAgent, CLI, vec![w.root.clone()])
        .unwrap();
    let _swarm = j
        .register(
            "swarm-u2",
            WriterKind::SwarmAgent,
            "SWARM 'y' · u2",
            vec![w.root.clone()],
        )
        .unwrap();
    let set = attributed_turn(&w, &j, "t1", |w, _| {
        w.write("one.txt", "1\n");
        w.write("two.txt", "2\n");
    });
    assert_eq!(set.files.len(), 2);
    assert!(
        set.warnings.contains(
            &"2 files marked ⚠shared changed while SWARM 'y' · u2, gaviero-cli 'x' · u1 also ran — they may not come from this agent"
                .to_string()
        ),
        "{:?}",
        set.warnings
    );

    let w = ws();
    let j = journal(&w);
    let _cli = j
        .register("cli-u1", WriterKind::SwarmAgent, CLI, vec![w.root.clone()])
        .unwrap();
    let set = attributed_turn(&w, &j, "t1", |w, _| w.write("one.txt", "1\n"));
    assert!(
        set.warnings.contains(
            &format!("1 file marked ⚠shared changed while {CLI} also ran — they may not come from this agent")
        ),
        "{:?}",
        set.warnings
    );
}

#[test]
fn attribution_does_not_affect_in_process_overlap_of_kept_files() {
    let w = ws();
    w.write("common.txt", "v1\n");
    let j = journal(&w);
    let (a, a_writer) = open_attributed(&w, &j, "turn-a");
    tick();
    let (b, b_writer) = open_attributed(&w, &j, "turn-b");
    w.write("a.txt", "from a\n");
    a_writer.record(&FileWrite::unknown(w.root.join("a.txt")));
    w.write("b.txt", "from b\n");
    b_writer.record(&FileWrite::unknown(w.root.join("b.txt")));
    // Nobody claims this one (a shell command).
    w.write("common.txt", "shell\n");

    let a_end = w.cap.end(a, TurnOutcome::Completed).unwrap();
    w.cap
        .save_pending(&PendingReview::new(a_end.set.clone()))
        .unwrap();
    let b_end = w.cap.end(b, TurnOutcome::Completed).unwrap();

    let rels = |s: &TurnChangeSet| s.files.iter().map(|c| c.rel.clone()).collect::<Vec<_>>();
    assert_eq!(rels(&a_end.set), vec!["a.txt", "common.txt"]);
    assert_eq!(rels(&b_end.set), vec!["b.txt", "common.txt"]);
    assert_eq!(a_end.set.left_out[0].rel, "b.txt");
    assert_eq!(b_end.set.left_out[0].rel, "a.txt");

    // Only the file both turns kept is overlap-marked.
    assert!(file(&b_end.set, "b.txt").overlap_with.is_empty());
    assert_eq!(
        file(&b_end.set, "common.txt").overlap_with,
        vec!["turn-a".to_string()]
    );
    assert_eq!(b_end.overlapped_reviews, vec!["turn-a".to_string()]);
    let a_pending = w.cap.load_pending();
    let a_files = &a_pending[0].set.files;
    for c in a_files {
        let want: Vec<String> = if c.rel == "common.txt" {
            vec!["turn-b".into()]
        } else {
            vec![]
        };
        assert_eq!(c.overlap_with, want, "{}", c.rel);
    }
}

/// Long enough for a file made before it to count as untouched by a turn that
/// starts after it. The ctime cannot be set back, so the test has to wait.
fn age_files() {
    std::thread::sleep(std::time::Duration::from_millis(2100));
}

fn decide_all(set: &TurnChangeSet, decision: FileDecision) -> PendingReview {
    let mut review = PendingReview::new(set.clone());
    for c in &set.files {
        review.decisions.insert(c.key(), decision.clone());
    }
    review
}

#[test]
fn un_ignored_files_the_turn_did_not_touch_are_left_out() {
    let w = ws();
    w.write(".gitignore", "data/\n*.log\n");
    w.write("data/mine.csv", "years of work\n");
    w.write("data/.env", "SECRET=1\n");
    w.write("a.log", "noise\n");
    age_files();

    let mut set = w.turn("t1", |w| w.write(".gitignore", ""));

    assert_eq!(
        kinds(&set),
        vec![(".gitignore".into(), ChangeKind::Modified)]
    );
    assert_eq!(
        set.warnings,
        ["3 files that were ignored when the turn started are visible now; the agent \
          did not touch them, so they are not in this review: data/ (2), a.log"]
    );

    w.cap.auto_revert_sensitive(&mut set);
    assert!(set.auto_reverted.is_empty(), "{:?}", set.auto_reverted);
    w.cap
        .resolve(&decide_all(&set, FileDecision::Revert), &HashSet::new());
    assert_eq!(w.read("data/mine.csv").as_deref(), Some("years of work\n"));
    assert_eq!(w.read("data/.env").as_deref(), Some("SECRET=1\n"));
    assert_eq!(w.read("a.log").as_deref(), Some("noise\n"));
}

#[test]
fn an_un_ignored_file_the_turn_changed_cannot_be_rejected() {
    let w = ws();
    w.write(".gitignore", "data/\n");
    w.write("data/out.csv", "old\n");
    w.write("data/.env", "SECRET=1\n");
    age_files();

    let mut set = w.turn("t1", |w| {
        w.write(".gitignore", "");
        w.write("data/out.csv", "new\n");
        w.write("data/.env", "SECRET=2\n");
    });

    assert_eq!(
        kinds(&set),
        vec![
            (".gitignore".into(), ChangeKind::Modified),
            ("data/.env".into(), ChangeKind::Modified),
            ("data/out.csv".into(), ChangeKind::Modified),
        ]
    );
    assert_eq!(
        set.warnings,
        ["2 files were ignored when the turn started and changed during it: they can be \
          accepted but not rejected, because there is no earlier copy: data/ (2)"]
    );
    let change = file(&set, "data/out.csv");
    assert!(!change.revertible);
    for force in [false, true] {
        let outcome = revert_file(&w.cap, change, force).unwrap();
        assert!(
            matches!(&outcome, RevertOutcome::NotRevertible(why)
                if why.contains("ignored when the turn started")),
            "{outcome:?}"
        );
    }
    w.cap.auto_revert_sensitive(&mut set);
    assert!(set.auto_reverted.is_empty(), "{:?}", set.auto_reverted);
    w.cap
        .resolve(&decide_all(&set, FileDecision::Revert), &HashSet::new());
    assert_eq!(w.read("data/out.csv").as_deref(), Some("new\n"));
    assert_eq!(w.read("data/.env").as_deref(), Some("SECRET=2\n"));
}

#[test]
fn a_new_file_is_still_added_and_rejectable_after_a_rule_is_removed() {
    let w = ws();
    w.write(".gitignore", "*.log\nbuild/\n");
    w.write("old.log", "noise\n");
    age_files();

    let set = w.turn("t1", |w| {
        w.write(".gitignore", "");
        w.write("new.log", "fresh\n");
        // The rule was there, the folder was not.
        w.write("build/out.txt", "fresh\n");
    });

    assert_eq!(
        kinds(&set),
        vec![
            (".gitignore".into(), ChangeKind::Modified),
            ("build/out.txt".into(), ChangeKind::Added),
            ("new.log".into(), ChangeKind::Added),
        ]
    );
    for rel in ["new.log", "build/out.txt"] {
        let change = file(&set, rel);
        assert!(change.revertible, "{rel}");
        assert_eq!(
            revert_file(&w.cap, change, false).unwrap(),
            RevertOutcome::Reverted
        );
        assert_eq!(w.read(rel), None);
    }
    assert_eq!(w.read("old.log").as_deref(), Some("noise\n"));
}

#[test]
fn a_newly_ignored_folder_is_not_reported_deleted() {
    let w = ws();
    w.write(".gitignore", "");
    w.write("src/a.rs", "v1\n");
    w.write("src/b.rs", "v1\n");

    let set = w.turn("t1", |w| {
        w.write(".gitignore", "src/\n");
        w.write("src/a.rs", "v2\n");
    });

    assert_eq!(
        kinds(&set),
        vec![
            (".gitignore".into(), ChangeKind::Modified),
            ("src/a.rs".into(), ChangeKind::Modified),
        ]
    );
    assert_eq!(
        revert_file(&w.cap, file(&set, "src/a.rs"), false).unwrap(),
        RevertOutcome::Reverted
    );
    assert_eq!(w.read("src/a.rs").as_deref(), Some("v1\n"));
    assert_eq!(w.read("src/b.rs").as_deref(), Some("v1\n"));

    // The baseline holds what a walk lists, so the next turn is quiet.
    let next = w.turn("t2", |_| {});
    assert!(next.is_empty(), "{next:?}");
}

#[test]
fn a_file_deleted_after_being_ignored_is_still_deleted() {
    let w = ws();
    w.write(".gitignore", "");
    w.write("src/a.rs", "v1\n");
    w.write("src/b.rs", "v1\n");

    let set = w.turn("t1", |w| {
        w.write(".gitignore", "src/\n");
        std::fs::remove_file(w.root.join("src/a.rs")).unwrap();
    });

    assert_eq!(
        kinds(&set),
        vec![
            (".gitignore".into(), ChangeKind::Modified),
            ("src/a.rs".into(), ChangeKind::Deleted),
        ]
    );
    assert_eq!(
        revert_file(&w.cap, file(&set, "src/a.rs"), false).unwrap(),
        RevertOutcome::Reverted
    );
    assert_eq!(w.read("src/a.rs").as_deref(), Some("v1\n"));
}

#[test]
fn new_files_in_included_ignored_folders_stay_added() {
    let w = ws();
    w.write(".gitignore", "plans/\n");
    w.write("plans/next.md", "v1\n");
    let scope = CaptureScope {
        include_ignored: vec!["plans".into()],
        ..w.scope()
    };
    let h = w.cap.begin("t1", Some("conv"), scope).unwrap();
    w.write("plans/new.md", "fresh\n");
    w.write("plans/deep/new.md", "fresh\n");
    let set = w.cap.end(h, TurnOutcome::Completed).unwrap().set;

    assert_eq!(
        kinds(&set),
        vec![
            ("plans/deep/new.md".into(), ChangeKind::Added),
            ("plans/new.md".into(), ChangeKind::Added),
        ]
    );
    assert!(set.files.iter().all(|c| c.revertible));
}

#[test]
fn a_note_on_files_lists_at_most_five_folders() {
    let rels: Vec<String> = (0..7)
        .map(|n| format!("f{n}.log"))
        .chain(["big/a".into(), "big/b".into(), "one/deep/x".into()])
        .collect();
    assert_eq!(
        by_top_folder(&rels),
        "big/ (2), f0.log, f1.log, f2.log, f3.log and 4 more"
    );
}

/// The old name still opens the file, through a link, but the file is gone
/// from there: taking it for unchanged would leave the moved copy as a plain
/// `Added`, and rejecting that deletes the only content.
#[cfg(unix)]
#[test]
fn a_folder_moved_and_linked_back_keeps_its_content_on_reject() {
    for (from, to) in [("skills", ".agents/skills"), ("src", "lib")] {
        let w = ws();
        w.write(&format!("{from}/a.md"), "the only copy\n");
        w.write(".agents/keep.txt", "x\n");
        let set = w.turn("t1", |w| {
            std::fs::rename(w.root.join(from), w.root.join(to)).unwrap();
            std::os::unix::fs::symlink(w.root.join(to), w.root.join(from)).unwrap();
        });

        assert_eq!(file(&set, &format!("{from}/a.md")).kind, ChangeKind::Deleted);
        w.cap
            .resolve(&decide_all(&set, FileDecision::Revert), &HashSet::new());
        assert_eq!(
            w.read(&format!("{from}/a.md")).as_deref(),
            Some("the only copy\n"),
            "{from} -> {to}"
        );
    }
}

/// The old name opens another file now, which is none of the turn's business.
#[cfg(unix)]
#[test]
fn a_reject_does_not_write_through_a_link() {
    for root_is_a_link in [false, true] {
        let mut w = ws();
        w.write("real/a", "mine\n");
        w.write("other/a", "another file\n");
        w.write("t", "mine\n");
        if root_is_a_link {
            let link = w._dir.path().join("link");
            std::os::unix::fs::symlink(&w.root, &link).unwrap();
            w.root = link;
        }
        let set = w.turn("t1", |w| {
            std::fs::remove_dir_all(w.root.join("real")).unwrap();
            std::os::unix::fs::symlink("other", w.root.join("real")).unwrap();
            std::fs::remove_file(w.root.join("t")).unwrap();
            std::os::unix::fs::symlink("other/a", w.root.join("t")).unwrap();
        });
        assert_eq!(
            kinds(&set),
            [("real/a".into(), ChangeKind::Deleted), ("t".into(), ChangeKind::Deleted)]
        );
        for revert in [
            revert_file(&w.cap, &set.files[0], false),
            revert_file(&w.cap, &set.files[0], true),
            undo_own_lines(&w.cap, &set.files[0]),
        ] {
            let RevertOutcome::NotRevertible(why) = revert.unwrap() else { panic!("written") };
            assert!(why.contains("link"), "{why}");
        }
        assert_eq!(w.read("other/a").as_deref(), Some("another file\n"));
        // A link in the file's own place is replaced.
        assert_eq!(revert_file(&w.cap, &set.files[1], true).unwrap(), RevertOutcome::Reverted);
        assert!(!w.root.join("t").is_symlink());
        assert_eq!(w.read("t").as_deref(), Some("mine\n"));
        assert_eq!(w.read("other/a").as_deref(), Some("another file\n"));
    }
}

#[test]
fn a_file_comes_back_where_only_empty_folders_are() {
    let w = ws();
    w.write("f", "mine\n");
    let set = w.turn("t1", |w| {
        std::fs::remove_file(w.root.join("f")).unwrap();
        w.write("f/a/new", "new\n");
        std::fs::create_dir_all(w.root.join("f/b/c")).unwrap();
    });
    assert_eq!(kinds(&set), [("f".into(), ChangeKind::Deleted), ("f/a/new".into(), ChangeKind::Added)]);
    assert!(revert_file(&w.cap, &set.files[0], true).is_err());
    assert!(w.root.join("f/b/c").is_dir());
    for i in [1, 0] {
        assert_eq!(revert_file(&w.cap, &set.files[i], false).unwrap(), RevertOutcome::Reverted);
    }
    assert_eq!(w.read("f").as_deref(), Some("mine\n"));
}

/// Neither a link that the walk had followed before the turn nor an odd name
/// is a reason to refuse a confirmed reject.
#[cfg(target_os = "linux")]
#[test]
fn a_confirmed_reject_restores_a_file_in_its_own_place() {
    use std::os::unix::ffi::OsStrExt;
    let odd = std::ffi::OsStr::from_bytes(b"caf\xe9.txt");
    for name in [std::ffi::OsStr::new("a"), odd] {
        for shared in [false, true] {
            let w = ws();
            w.write(".gitignore", "plans\n");
            w.write("../elsewhere/k", "k\n");
            w.write("../other/k", "k\n");
            std::os::unix::fs::symlink("../elsewhere", w.root.join("plans")).unwrap();
            let scope = CaptureScope { include_ignored: vec!["plans".into()], ..w.scope() };
            for folder in ["", "plans"] {
                let path = w.root.join(folder).join(name);
                std::fs::write(&path, "mine\n").unwrap();
                let h = w.cap.begin("t1", Some("conv"), scope.clone()).unwrap();
                std::fs::remove_file(&path).unwrap();
                let mut set = w.cap.end(h, TurnOutcome::Completed).unwrap().set;
                assert_eq!(set.files.len(), 1, "{set:?}");
                std::fs::write(&path, "later\n").unwrap();
                if shared {
                    set.files[0].shared_with = vec!["editor".into()];
                }
                let outcome = revert_file(&w.cap, &set.files[0], true).unwrap();
                let now = std::fs::read_to_string(&path).unwrap();
                match shared {
                    false => assert_eq!((outcome, &*now), (RevertOutcome::Reverted, "mine\n")),
                    true => {
                        assert!(matches!(outcome, RevertOutcome::Entangled(_)), "{outcome:?}");
                        assert_eq!(now, "later\n");
                    }
                }
                std::fs::remove_file(&path).unwrap();
                // The link leads elsewhere now, where another file has the name.
                if folder == "plans" {
                    std::fs::remove_file(w.root.join("plans")).unwrap();
                    std::os::unix::fs::symlink("../other", w.root.join("plans")).unwrap();
                    std::fs::write(&path, "another file\n").unwrap();
                    let outcome = revert_file(&w.cap, &set.files[0], true).unwrap();
                    assert!(matches!(outcome, RevertOutcome::NotRevertible(_)), "{outcome:?}");
                    assert_eq!(std::fs::read_to_string(&path).unwrap(), "another file\n");
                }
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn ignore_rules_count_in_a_workspace_folder_that_is_a_link() {
    let w = ws();
    w.write(".gitignore", "data/\n*.log\n");
    w.write("data/mine.csv", "years of work\n");
    w.write("a.log", "noise\n");
    let link = w.root.parent().unwrap().join("link");
    std::os::unix::fs::symlink(&w.root, &link).unwrap();
    age_files();

    let scope = CaptureScope {
        roots: vec![link],
        ..CaptureScope::default()
    };
    let h = w.cap.begin("t1", Some("conv"), scope).unwrap();
    w.write(".gitignore", "");
    let set = w.cap.end(h, TurnOutcome::Completed).unwrap().set;

    assert_eq!(
        kinds(&set),
        vec![(".gitignore".into(), ChangeKind::Modified)]
    );
}

#[cfg(unix)]
#[test]
fn new_files_in_an_included_folder_that_is_a_link_stay_added() {
    let w = ws();
    w.write(".gitignore", "plans\n");
    let target = w.root.parent().unwrap().join("elsewhere");
    std::fs::create_dir_all(&target).unwrap();
    std::os::unix::fs::symlink(&target, w.root.join("plans")).unwrap();
    let scope = CaptureScope {
        include_ignored: vec!["plans".into()],
        ..w.scope()
    };
    let h = w.cap.begin("t1", Some("conv"), scope).unwrap();
    w.write("plans/new.md", "fresh\n");
    let set = w.cap.end(h, TurnOutcome::Completed).unwrap().set;

    assert_eq!(kinds(&set), vec![("plans/new.md".into(), ChangeKind::Added)]);
    assert!(set.files[0].revertible);
}

/// Linux only: other systems refuse such names.
#[cfg(target_os = "linux")]
#[test]
fn a_newly_ignored_file_with_a_broken_name_is_not_reported_deleted() {
    use std::os::unix::ffi::OsStrExt;
    let w = ws();
    w.write(".gitignore", "");
    let name = std::ffi::OsStr::from_bytes(b"caf\xe9.txt");
    std::fs::create_dir_all(w.root.join("src")).unwrap();
    std::fs::write(w.root.join("src").join(name), "v1\n").unwrap();

    let set = w.turn("t1", |w| w.write(".gitignore", "src/\n"));

    assert_eq!(
        kinds(&set),
        vec![(".gitignore".into(), ChangeKind::Modified)]
    );
}

#[test]
fn an_old_review_file_still_loads() {
    let w = ws();
    w.write("a.txt", "v1\n");
    let set = w.turn("t1", |w| w.write("a.txt", "v2\n"));
    let review = PendingReview::new(set);
    // What nobody shares is saved as older builds save it.
    let older = serde_json::to_string(&review).unwrap();
    assert!(!older.contains("shared_with") && !older.contains("steps"), "{older}");
    assert_eq!(serde_json::from_str::<PendingReview>(&older).unwrap(), review);

    let mut shared = review;
    let after = shared.set.files[0].after.clone();
    let c = &mut shared.set.files[0];
    c.shared_with = vec!["editor".into()];
    c.steps = vec![
        AuthorStep { author: Author::Own, after: None, moved_here: false },
        AuthorStep { author: Author::Other("editor".into()), after, moved_here: false },
    ];
    let json = serde_json::to_string(&shared).unwrap();
    assert!(!json.contains("moved_here"), "{json}");
    assert_eq!(serde_json::from_str::<PendingReview>(&json).unwrap(), shared);
    shared.set.files[0].steps[1].moved_here = true;
    let json = serde_json::to_string(&shared).unwrap();
    assert_eq!(serde_json::from_str::<PendingReview>(&json).unwrap(), shared);
}

#[test]
fn lines_written_after_the_turn_survive_a_reject() {
    let w = ws();
    w.write("f.txt", "1\n2\n3\n");
    let set = w.turn("t1", |w| {
        w.write("f.txt", "1a\n2\n3\n");
        w.write("new.txt", "a\n");
        w.write("bin", "a\0");
    });
    w.write("f.txt", "1a\n2\n3 later\n");
    let c = file(&set, "f.txt");
    assert_eq!(revert_file(&w.cap, c, false).unwrap(), RevertOutcome::Drifted);
    assert_eq!(undo_own_lines(&w.cap, c).unwrap(), RevertOutcome::Reverted);
    assert_eq!(w.read("f.txt").as_deref(), Some("1\n2\n3 later\n"));
    // A second time there is nothing left to do.
    w.write("f.txt", "1\n2\n3\n");
    assert_eq!(undo_own_lines(&w.cap, c).unwrap(), RevertOutcome::AlreadyAtBefore);

    // Written over the turn's own line, or into the file it made.
    w.write("f.txt", "1 later\n2\n3\n");
    let entangled = |lines: &[&str]| {
        RevertOutcome::Entangled(authors::Entangled {
            with: "a later change".into(),
            lines: lines.iter().map(|l| l.to_string()).collect(),
        })
    };
    assert_eq!(undo_own_lines(&w.cap, c).unwrap(), entangled(&["1a"]));
    assert_eq!(w.read("f.txt").as_deref(), Some("1 later\n2\n3\n"));
    w.write("new.txt", "a\nlater\n");
    assert_eq!(undo_own_lines(&w.cap, file(&set, "new.txt")).unwrap(), entangled(&[]));

    // No text: only the whole file can go back, and that is for the user to say.
    w.write("bin", "b\0");
    assert_eq!(undo_own_lines(&w.cap, file(&set, "bin")).unwrap(), RevertOutcome::Drifted);
    assert_eq!(w.read("bin").as_deref(), Some("b\0"));
}

#[test]
fn a_reject_looks_again_right_before_it_writes() {
    let w = ws();
    w.write("f.txt", "1\n2\n");
    let set = w.turn("t1", |w| w.write("f.txt", "1a\n2\n"));
    let replace = |found, text| revert::replace(&w.cap, &set.files[0], found, text).unwrap();
    // An agent writes it after the reject has read it.
    w.write("f.txt", "1a\n2\n3\n");
    assert!(!replace(Some("1a\n2\n"), Some("1\n2\n")));
    assert!(!replace(Some("1a\n2\n"), None));
    assert!(!replace(None, Some("1\n2\n")));
    assert_eq!(w.read("f.txt").as_deref(), Some("1a\n2\n3\n"));
    assert!(replace(Some("1a\n2\n3\n"), Some("1\n2\n3\n")));
    assert_eq!(w.read("f.txt").as_deref(), Some("1\n2\n3\n"));
}

#[test]
fn a_shared_file_without_steps_is_never_restored_whole() {
    let w = ws();
    w.write("f.txt", "1\n2\n");
    let mut set = w.turn("t1", |w| w.write("f.txt", "1a\n2b\n"));
    set.files[0].shared_with = vec!["chat 'opus-2'".into()];
    let c = &set.files[0];
    let refused = RevertOutcome::Entangled(authors::Entangled {
        with: "chat 'opus-2'".into(),
        lines: vec![],
    });
    assert_eq!(revert_file(&w.cap, c, true).unwrap(), refused);
    assert_eq!(undo_own_lines(&w.cap, c).unwrap(), refused);
    // Every hunk is the whole file.
    assert_eq!(revert_hunks(&w.cap, c, &[0], true).unwrap(), refused);
    assert!(labelled_rows(&w.cap, c).is_none());

    for decision in [FileDecision::Revert, FileDecision::RevertHunks(vec![0])] {
        let review = decide_all(&set, decision);
        let force = set.files.iter().map(|c| c.key()).collect();
        let reviewed = w.cap.resolve(&review, &force);
        assert_eq!(
            reviewed.resolved.values().collect::<Vec<_>>(),
            [&ResolvedDecision::Failed(
                "chat 'opus-2' changed it too, and the changes cannot be told apart".into()
            )]
        );
    }
    assert_eq!(w.read("f.txt").as_deref(), Some("1a\n2b\n"));
}

/// Turns whose commands are really traced.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod traced {
    use std::collections::BTreeSet;

    use super::*;
    use crate::write_trace::TraceLine;

    /// A workspace for a test that runs alone among these tests: together they
    /// keep the machine too busy for the tests that measure time.
    struct Alone {
        ws: Ws,
        _turn: std::sync::MutexGuard<'static, ()>,
    }

    fn ws() -> Alone {
        static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let turn = TURN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        Alone { ws: super::ws(), _turn: turn }
    }

    impl std::ops::Deref for Alone {
        type Target = Ws;

        fn deref(&self) -> &Ws {
            &self.ws
        }
    }

    impl std::ops::DerefMut for Alone {
        fn deref_mut(&mut self) -> &mut Ws {
            &mut self.ws
        }
    }

    /// A running turn of a conversation, labelled `chat '<conv>'`.
    struct Agent {
        handle: TurnHandle,
        writer: Arc<ClaimWriter>,
    }

    fn open(w: &Ws, j: &ClaimJournal, conv: &str, id: &str) -> Agent {
        let handle = w.cap.begin(id, Some(conv), w.scope()).unwrap();
        let label = format!("chat '{conv}'");
        let roots = w.scope().roots;
        let writer =
            j.register_for(id, WriterKind::ChatTurn, &label, roots, Some(conv)).unwrap();
        let (roots, entries) = handle.claim_baseline();
        writer.set_baseline(roots, entries);
        Agent { handle: handle.attribute(j.clone(), writer.clone()), writer }
    }

    /// `None` when the tests themselves are being traced.
    async fn start(w: &Ws, j: &ClaimJournal, conv: &str, id: &str) -> Option<Agent> {
        let agent = open(w, j, conv, id);
        assert!(agent.writer.start_tracing_in_thread(&w.scope()));
        run(w, &agent.writer, "true").await;
        if agent.writer.trace_state() != TraceState::Complete {
            println!("skipped: this process is already traced");
            return None;
        }
        Some(agent)
    }

    async fn run(w: &Ws, writer: &ClaimWriter, script: &str) {
        let mut cmd = tokio::process::Command::new("bash");
        cmd.arg("-c").arg(script).current_dir(&w.root);
        writer.trace_command(&mut cmd);
        let status = cmd.status().await.unwrap();
        assert!(status.success(), "{script}: {status}");
    }

    impl Agent {
        async fn run(&self, w: &Ws, script: &str) {
            run(w, &self.writer, script).await;
        }

        fn end(self, w: &Ws) -> TurnChangeSet {
            w.cap.end(self.handle, TurnOutcome::Completed).unwrap().set
        }
    }

    fn rels(set: &TurnChangeSet) -> Vec<&str> {
        set.files.iter().map(|c| c.rel.as_str()).collect()
    }

    /// `(file, who)`, sorted.
    fn left_out(set: &TurnChangeSet) -> Vec<(&str, &str)> {
        let mut out: Vec<_> =
            set.left_out.iter().map(|l| (l.rel.as_str(), l.writer.as_str())).collect();
        out.sort();
        out
    }

    /// The steps of a shared file, with their texts.
    fn steps(w: &Ws, c: &FileChange) -> Vec<(Author, String)> {
        c.steps
            .iter()
            .map(|s| {
                let hash = s.after.as_ref().unwrap().sha256.as_deref().unwrap();
                let text = String::from_utf8(w.cap.store().get(hash).unwrap()).unwrap();
                (s.author.clone(), text)
            })
            .collect()
    }

    fn other(label: &str) -> Author {
        Author::Other(label.into())
    }

    /// The host's own writer, as the TUI registers it.
    fn editor(w: &Ws, j: &ClaimJournal) {
        let host =
            j.register("editor-1", WriterKind::Host, "editor", w.scope().roots).unwrap();
        w.cap.set_host_writer(host);
    }

    fn save_in_editor(w: &Ws, rel: &str, text: &str) {
        let path = w.root.join(rel);
        w.cap.host_write_begins(&path);
        std::fs::write(&path, text).unwrap();
        w.cap.record_host_write(&path, Some(text.as_bytes()));
    }

    #[tokio::test]
    async fn two_agents_with_bash_only_get_their_own_files() {
        let w = ws();
        for name in ["a.txt", "b.txt", "gone.txt"] {
            w.write(name, "v1\n");
        }
        let j = journal(&w);
        let Some(a) = start(&w, &j, "opus-1", "a").await else { return };
        let Some(b) = start(&w, &j, "opus-2", "b").await else { return };
        a.run(&w, "sed -i s/v1/a/ a.txt; echo new > made-by-a.txt").await;
        b.run(&w, "echo b >> b.txt; rm gone.txt; mkdir d; echo x > d/made-by-b.txt").await;
        let a = a.end(&w);
        let b = b.end(&w);

        assert_eq!(rels(&a), ["a.txt", "made-by-a.txt"]);
        assert_eq!(rels(&b), ["b.txt", "d/made-by-b.txt", "gone.txt"]);
        let (chat_a, chat_b) = ("chat 'opus-1'", "chat 'opus-2'");
        assert_eq!(
            left_out(&a),
            [("b.txt", chat_b), ("d/made-by-b.txt", chat_b), ("gone.txt", chat_b)]
        );
        assert_eq!(left_out(&b), [("a.txt", chat_a), ("made-by-a.txt", chat_a)]);
        for set in [&a, &b] {
            assert!(set.warnings.is_empty(), "{:?}", set.warnings);
            for c in &set.files {
                assert!(c.maybe_from.is_empty() && c.shared_with.is_empty(), "{c:?}");
                assert!(c.overlap_with.is_empty(), "{c:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_shared_file_keeps_the_steps_of_both() {
        let w = ws();
        w.write("f.txt", "1\n2\n3\n4\n5\n6\n");
        let j = journal(&w);
        let Some(a) = start(&w, &j, "opus-1", "a").await else { return };
        let Some(b) = start(&w, &j, "opus-2", "b").await else { return };
        a.run(&w, "sed -i 's/^1$/1a/' f.txt").await;
        a.run(&w, "sed -i 's/^2$/2a/' f.txt").await;
        b.run(&w, "sed -i 's/^6$/6b/' f.txt").await;
        a.run(&w, "sed -i 's/^3$/3a/' f.txt").await;
        let texts = [
            "1a\n2a\n3\n4\n5\n6\n".to_string(),
            "1a\n2a\n3\n4\n5\n6b\n".to_string(),
            "1a\n2a\n3a\n4\n5\n6b\n".to_string(),
        ];
        let a = a.end(&w);
        // What only a trace held is kept with the review.
        w.cap.save_pending(&PendingReview::new(a.clone())).unwrap();
        let b = b.end(&w);
        w.cap.save_pending(&PendingReview::new(b.clone())).unwrap();
        w.cap.gc_with_grace(std::time::Duration::ZERO);

        let [first, second, third] = texts;
        let c = file(&a, "f.txt");
        assert_eq!(c.shared_with, ["chat 'opus-2'"]);
        assert_eq!(c.overlap_with, ["chat 'opus-2'"]);
        assert_eq!(c.steps.last().unwrap().after, c.after);
        assert_eq!(
            steps(&w, c),
            [
                (Author::Own, first.clone()),
                (other("chat 'opus-2'"), second.clone()),
                (Author::Own, third.clone()),
            ]
        );
        let c = file(&b, "f.txt");
        assert_eq!(c.shared_with, ["chat 'opus-1'"]);
        assert_eq!(
            steps(&w, c),
            [
                (other("chat 'opus-1'"), first),
                (Author::Own, second),
                (other("chat 'opus-1'"), third),
            ]
        );
        assert!(left_out(&a).is_empty() && left_out(&b).is_empty());
    }

    #[tokio::test]
    async fn a_file_nobody_wrote_is_left_out_and_named() {
        let w = ws();
        w.write("mine.txt", "v1\n");
        w.write("both.txt", "1\n2\n3\n");
        let j = journal(&w);
        let Some(a) = start(&w, &j, "opus-1", "a").await else { return };
        // The tests are not traced: they are the program outside.
        w.write("other.txt", "from vim\n");
        a.run(&w, "echo a > mine.txt").await;
        w.write("both.txt", "1\n2\n3 vim\n");
        let Some(b) = start(&w, &j, "opus-2", "b").await else { return };
        a.run(&w, "sed -i 's/^1$/1a/' both.txt").await;
        b.run(&w, "sed -i 's/^2$/2b/' both.txt").await;
        let a = a.end(&w);
        assert_eq!(rels(&a), ["both.txt", "mine.txt"]);
        assert_eq!(left_out(&a), [("other.txt", "a program outside gaviero")]);
        // What it changed in a file of two agents is not the turn's either.
        assert_eq!(file(&a, "both.txt").shared_with, [OUTSIDE, "chat 'opus-2'"]);
        assert_eq!(steps(&w, file(&a, "both.txt"))[0], (other(OUTSIDE), "1\n2\n3 vim\n".into()));
    }

    #[tokio::test]
    async fn an_agent_that_only_opened_a_file_does_not_share_it() {
        let w = ws();
        w.write("f.txt", "v1\n");
        let j = journal(&w);
        let Some(a) = start(&w, &j, "opus-1", "a").await else { return };
        let Some(b) = start(&w, &j, "opus-2", "b").await else { return };
        a.run(&w, ": >> f.txt").await;
        b.run(&w, "echo b >> f.txt").await;
        // Changed and put back.
        a.run(&w, ": >> f.txt; cp f.txt /dev/shm/$$; echo x > f.txt; cat /dev/shm/$$ > f.txt; rm /dev/shm/$$")
            .await;
        let a = a.end(&w);
        let b = b.end(&w);
        assert!(a.files.is_empty(), "{a:?}");
        assert_eq!(left_out(&a), [("f.txt", "chat 'opus-2'")]);
        assert_eq!(rels(&b), ["f.txt"]);
        assert!(file(&b, "f.txt").shared_with.is_empty());
    }

    #[tokio::test]
    async fn overwritten_changes_belong_to_the_other_agent() {
        let w = ws();
        w.write("f.txt", "base\n");
        let j = journal(&w);
        let Some(a) = start(&w, &j, "opus-1", "a").await else { return };
        let Some(b) = start(&w, &j, "opus-2", "b").await else { return };
        a.run(&w, "echo mine >> f.txt").await;
        b.run(&w, "printf 'base\\ntheirs\\n' > f.txt").await;
        let a = a.end(&w);
        let b = b.end(&w);
        assert!(a.files.is_empty(), "nothing of it is left: {a:?}");
        assert_eq!(left_out(&a), [("f.txt", "chat 'opus-2'")]);
        assert_eq!(file(&b, "f.txt").shared_with, ["chat 'opus-1'"]);
    }

    #[tokio::test]
    async fn a_renamed_folder_is_the_agents_own() {
        for through_a_link in [false, true] {
            let mut w = ws();
            w.write("old/a.txt", "a\n");
            w.write("old/deep/b.txt", "b\n");
            w.write("gone/c.txt", "c\n");
            if through_a_link {
                let link = w._dir.path().join("link");
                std::os::unix::fs::symlink(&w.root, &link).unwrap();
                w.root = link;
            }
            let j = journal(&w);
            let Some(a) = start(&w, &j, "opus-1", "a").await else { return };
            let Some(b) = start(&w, &j, "opus-2", "b").await else { return };
            a.run(&w, "mv old new; rm -r gone").await;
            let a = a.end(&w);
            let b = b.end(&w);
            assert_eq!(
                kinds(&a),
                [
                    ("gone/c.txt".into(), ChangeKind::Deleted),
                    ("new/a.txt".into(), ChangeKind::Added),
                    ("new/deep/b.txt".into(), ChangeKind::Added),
                    ("old/a.txt".into(), ChangeKind::Deleted),
                    ("old/deep/b.txt".into(), ChangeKind::Deleted),
                ]
            );
            assert!(a.left_out.is_empty() && b.files.is_empty());
            assert!(b.left_out.iter().all(|l| l.writer == "chat 'opus-1'"), "{:?}", b.left_out);
        }
    }

    /// Before a script with git commands.
    const GIT: &str = "export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 \
        GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t;";

    /// Make the workspace a repository with these files in it.
    fn commit(w: &Ws, files: &str) {
        let script = format!("{GIT} git init -q && git add {files} && git commit -qm x");
        let mut cmd = std::process::Command::new("bash");
        assert!(cmd.arg("-c").arg(script).current_dir(&w.root).status().unwrap().success());
    }

    #[tokio::test]
    async fn a_stash_leaves_the_lines_with_those_who_wrote_them() {
        let w = ws();
        w.write("f.txt", "1\n2\n3\n4\n5\n");
        w.write("a.txt", "v1\n");
        commit(&w, "f.txt a.txt");
        let j = journal(&w);
        let Some(a) = start(&w, &j, "opus-1", "a").await else { return };
        let Some(b) = start(&w, &j, "opus-2", "b").await else { return };
        a.run(&w, "sed -i 's/^1$/1a/' f.txt; echo a > a.txt").await;
        b.run(&w, "sed -i 's/^5$/5b/' f.txt").await;
        b.run(&w, &format!("{GIT} git stash -q && [ $(cat a.txt) = v1 ] && git stash pop -q")).await;
        assert_eq!(w.read("a.txt").as_deref(), Some("a\n"));
        let a = a.end(&w);
        let b = b.end(&w);

        assert_eq!(rels(&a), ["a.txt", "f.txt"]);
        assert!(file(&a, "a.txt").shared_with.is_empty());
        let (first, both) = ("1a\n2\n3\n4\n5\n".to_string(), "1a\n2\n3\n4\n5b\n".to_string());
        assert_eq!(
            steps(&w, file(&a, "f.txt")),
            [(Author::Own, first.clone()), (other("chat 'opus-2'"), both.clone())]
        );
        assert_eq!(rels(&b), ["f.txt"]);
        assert_eq!(left_out(&b), [("a.txt", "chat 'opus-1'")]);
        assert_eq!(
            steps(&w, file(&b, "f.txt")),
            [(other("chat 'opus-1'"), first), (Author::Own, both)]
        );
    }

    #[tokio::test]
    async fn a_file_made_again_by_another_agent_keeps_the_first_ones_lines() {
        let w = ws();
        let j = journal(&w);
        let Some(a) = start(&w, &j, "opus-1", "a").await else { return };
        let Some(b) = start(&w, &j, "opus-2", "b").await else { return };
        a.run(&w, "printf '1\\n2\\n' > new.txt").await;
        b.run(&w, "rm new.txt; printf '1\\n2\\n3b\\n' > new.txt").await;
        let a = a.end(&w);
        let b = b.end(&w);
        assert_eq!(
            steps(&w, file(&a, "new.txt")),
            [
                (Author::Own, "1\n2\n".into()),
                (other("chat 'opus-2'"), "1\n2\n3b\n".into())
            ]
        );
        assert_eq!(revert_file(&w.cap, file(&b, "new.txt"), false).unwrap(), RevertOutcome::Reverted);
        assert_eq!(w.read("new.txt").as_deref(), Some("1\n2\n"));
    }

    #[tokio::test]
    async fn changes_follow_a_file_the_other_agent_renames() {
        let w = ws();
        w.write("d/x.txt", "1\n2\n3\n");
        w.write("d/plain.txt", "p\n");
        w.write("f.txt", "1\n2\n3\n");
        let j = journal(&w);
        let Some(a) = start(&w, &j, "opus-1", "a").await else { return };
        let Some(b) = start(&w, &j, "opus-2", "b").await else { return };
        a.run(&w, "sed -i 's/^1$/1a/' d/x.txt f.txt; echo a > d/new.txt").await;
        b.run(&w, "mv d e; mv f.txt g.txt").await;
        b.run(&w, "sed -i 's/^3$/3b/' g.txt").await;
        a.run(&w, "sed -i 's/^2$/2a/' e/x.txt").await;
        let a = a.end(&w);
        let b = b.end(&w);

        let chat_b = || other("chat 'opus-2'");
        let made = |rel: &str| steps(&w, file(&a, rel));
        assert_eq!(
            made("e/x.txt"),
            [(chat_b(), "1\n2\n3\n".to_string()), (Author::Own, "1a\n2a\n3\n".to_string())]
        );
        assert_eq!(
            made("g.txt"),
            [
                (chat_b(), "1\n2\n3\n".to_string()),
                (Author::Own, "1a\n2\n3\n".to_string()),
                (chat_b(), "1a\n2\n3b\n".to_string()),
            ]
        );
        assert!(file(&a, "e/new.txt").shared_with.is_empty(), "{a:?}");
        assert_eq!(
            left_out(&a),
            [("d/plain.txt", "chat 'opus-2'"), ("e/plain.txt", "chat 'opus-2'")]
        );
        assert!(left_out(&b).contains(&("e/new.txt", "chat 'opus-1'")), "{b:?}");

        let reject = |set: &TurnChangeSet, rel: &str| {
            revert_file(&w.cap, file(set, rel), true).unwrap()
        };
        // Without the other's rename there is no file with the first one's lines.
        assert!(matches!(reject(&b, "e/x.txt"), RevertOutcome::Entangled(_)));
        assert_eq!(w.read("e/x.txt").as_deref(), Some("1a\n2a\n3\n"));
        // The lines that the first one changed are from before the turn.
        assert_eq!(reject(&a, "g.txt"), RevertOutcome::Reverted);
        assert_eq!(w.read("g.txt").as_deref(), Some("1\n2\n3b\n"));
        assert_eq!(reject(&a, "e/x.txt"), RevertOutcome::Reverted);
        assert_eq!(w.read("e/x.txt").as_deref(), Some("1\n2\n3\n"));
        assert_eq!(reject(&a, "e/new.txt"), RevertOutcome::Reverted);
        assert_eq!(w.read("e/new.txt"), None);
    }

    /// The same in gaviero's own file tree, which no trace sees.
    #[tokio::test]
    async fn changes_follow_a_file_the_user_renames() {
        let w = ws();
        for rel in ["f.txt", "d/x.txt"] {
            w.write(rel, "1\n2\n3\n4\n5\n");
        }
        w.write("d/plain.txt", "p\n");
        let j = journal(&w);
        editor(&w, &j);
        let Some(a) = start(&w, &j, "opus-1", "a").await else { return };
        let Some(b) = start(&w, &j, "opus-2", "b").await else { return };
        a.run(&w, "sed -i 's/^1$/1a/' f.txt d/x.txt").await;
        for (from, to) in [("f.txt", "g.txt"), ("d", "e")] {
            w.cap.host_rename(&w.root.join(from), &w.root.join(to)).unwrap();
        }
        b.run(&w, "sed -i 's/^5$/5b/' g.txt e/x.txt").await;
        let (a, b) = (a.end(&w), b.end(&w));

        // What an agent changed under the old name is listed there, too.
        assert_eq!(rels(&a), ["d/x.txt", "e/x.txt", "f.txt", "g.txt"]);
        assert_eq!(rels(&b), ["e/x.txt", "g.txt"]);
        assert!(a.left_out.is_empty() && b.left_out.is_empty(), "the user's own doing: {a:?} {b:?}");
        for rel in ["g.txt", "e/x.txt"] {
            assert_eq!(file(&a, rel).shared_with, ["chat 'opus-2'", "editor"]);
            assert_eq!(
                steps(&w, file(&a, rel)),
                [
                    (other("editor"), "1\n2\n3\n4\n5\n".to_string()),
                    (Author::Own, "1a\n2\n3\n4\n5\n".to_string()),
                    (other("chat 'opus-2'"), "1a\n2\n3\n4\n5b\n".to_string()),
                ]
            );
            // The lines were there before the turn, whatever the file's name.
            for (set, left) in [(&a, "1\n2\n3\n4\n5b\n"), (&b, "1\n2\n3\n4\n5\n")] {
                let outcome = revert_file(&w.cap, file(set, rel), false).unwrap();
                assert_eq!(outcome, RevertOutcome::Reverted);
                assert_eq!(w.read(rel).as_deref(), Some(left));
            }
        }
    }

    /// What was in a file before the turn is not the user's because they gave
    /// the file another name: who takes it out is shown it, and can be undone.
    #[tokio::test]
    async fn what_an_agent_takes_out_of_a_file_the_user_renamed_is_shown() {
        use ChangeKind::{Added, Deleted};
        let cases: [(&str, &str, ChangeKind, &[&str]); 14] = [
            ("sed -i 1d h", "h", Added, &["f1"]),
            (": > h", "h", Added, &["f1", "f2", "f3"]),
            ("sed -i 1d e/x", "e/x", Added, &["x1"]),
            ("rm h; echo new > h", "f", Deleted, &[]),
            ("mv h i", "f", Deleted, &[]),
            ("mv h i; sed -i 1d i", "f", Deleted, &[]),
            ("mv h k", "f", Deleted, &[]),
            ("mv e d; sed -i 1d d/x", "d/x", ChangeKind::Modified, &["x1"]),
            ("rm h", "f", Deleted, &[]),
            ("mv h i; rm i", "f", Deleted, &[]),
            ("rm -r e", "d/x", Deleted, &[]),
            ("mv e/x y; rm -r y", "d/x", Deleted, &[]),
            ("mv h ../gone", "f", Deleted, &[]),
            ("sed -i s/^f1$/new/ h; rm h", "f", Deleted, &[]),
        ];
        for by_user in [true, false] {
            for (cmd, rel, kind, removed) in cases {
                let w = ws();
                w.write("f", "f1\nf2\nf3\n");
                w.write("d/x", "x1\nx2\nx3\n");
                w.write("k", "k\n");
                let j = journal(&w);
                editor(&w, &j);
                let Some(a) = start(&w, &j, "opus-1", "a").await else { return };
                let Some(b) = start(&w, &j, "opus-2", "b").await else { return };
                if by_user {
                    for (from, to) in [("f", "h"), ("d", "e")] {
                        w.cap.host_rename(&w.root.join(from), &w.root.join(to)).unwrap();
                    }
                } else {
                    b.run(&w, "mv f h; mv d e").await;
                }
                a.run(&w, cmd).await;
                let set = a.end(&w);
                let told = format!("{cmd}, renamed by the user: {by_user}: {set:?}");
                let shown = set.files.iter().find(|c| c.rel == rel).unwrap_or_else(|| panic!("{told}"));
                assert_eq!(shown.kind, kind, "{told}");
                if removed.is_empty() {
                    assert_eq!(shown.shared_with, Vec::<String>::new(), "{told}");
                } else if kind == Added {
                    let mover = if by_user { "editor" } else { "chat 'opus-2'" };
                    assert_eq!(shown.shared_with, [mover], "{told}");
                    let rows = labelled_rows(&w.cap, shown).unwrap().into_iter();
                    let own: Vec<_> = rows
                        .filter(|r| r.change == authors::RowChange::Removed)
                        .map(|r| (r.text, r.author.unwrap()))
                        .collect();
                    let expected = removed.iter().map(|line| (line.to_string(), Author::Own));
                    assert_eq!(own, expected.collect::<Vec<_>>(), "{told}");
                }
                assert_eq!(revert_file(&w.cap, shown, false).unwrap(), RevertOutcome::Reverted, "{told}");
                let back = w.read(rel).unwrap();
                let whole = if rel.contains('/') { "x1\nx2\nx3\n" } else { "f1\nf2\nf3\n" };
                assert_eq!(back, whole, "{told}");
            }
        }
    }

    /// And only what the agent did is.
    #[tokio::test]
    async fn a_removal_after_a_rename_is_of_who_removed_it() {
        let w = ws();
        for rel in ["f", "g", "k", "m", "n", "p"] {
            w.write(rel, &format!("{rel}1\n{rel}2\n"));
        }
        let j = journal(&w);
        editor(&w, &j);
        let Some(a) = start(&w, &j, "opus-1", "a").await else { return };
        let Some(b) = start(&w, &j, "opus-2", "b").await else { return };
        let rename = |from: &str, to: &str| {
            w.cap.host_rename(&w.root.join(from), &w.root.join(to)).unwrap();
        };
        // The user renames and removes: nobody's.
        rename("f", "f2");
        w.cap.host_remove(&w.root.join("f2")).unwrap();
        // An agent renames, the other one removes.
        a.run(&w, "mv g g2").await;
        b.run(&w, "rm g2").await;
        // Removed, and then the name goes to another file of the user.
        rename("k", "k2");
        a.run(&w, "rm k2").await;
        rename("m", "k2");
        // Made again as it was, by a program and by the user.
        rename("n", "n2");
        a.run(&w, "cp n2 t; rm n2; mv t n2").await;
        rename("p", "p2");
        a.run(&w, "rm p2").await;
        w.cap.host_change(|about| {
            about(&w.root.join("p2"));
            w.write("p2", "p1\np2\n");
        });
        let (a, b) = (a.end(&w), b.end(&w));
        let deleted = |rel: &str| (rel.to_string(), ChangeKind::Deleted);
        // Who gave it the other name has taken away the first one.
        assert_eq!(kinds(&a), [deleted("g"), deleted("k")], "{a:?}");
        assert_eq!(kinds(&b), [deleted("g")], "{b:?}");
        assert!(a.files.iter().chain(&b.files).all(|c| c.shared_with.is_empty()), "{a:?} {b:?}");
    }

    /// Without a complete trace, too, a rename by the user hides nothing that
    /// an agent did, and shows nothing that no agent did.
    #[tokio::test]
    async fn untraced_changes_stay_with_a_file_the_user_renames() {
        for (attributed, claims) in [(true, true), (true, false), (false, false)] {
            let w = ws();
            let all = ["d/plain.txt", "d/x.txt", "f.txt", "h.txt", "plain.txt", "saved.txt", "twice.txt"];
            all.iter().for_each(|rel| w.write(rel, &format!("1\n2\n{rel}\n")));
            w.write("hide.txt", "1\n2\n");
            w.write(".gitignore", "*.log\n");
            let j = journal(&w);
            editor(&w, &j);
            let agent = attributed.then(|| open(&w, &j, "opus-1", "a"));
            let alone = (!attributed).then(|| w.cap.begin("a", Some("opus-1"), w.scope()).unwrap());
            let edit = |rel: &str| {
                w.write(rel, &format!("1a\n2\n{rel}\n"));
                if let Some(agent) = agent.as_ref().filter(|_| claims) {
                    agent.writer.record(&FileWrite::unknown(w.root.join(rel)));
                }
            };
            let rename = |from: &str, to: &str| {
                w.cap.host_rename(&w.root.join(from), &w.root.join(to)).unwrap();
            };
            // Changed before the rename, between two, and after it.
            ["f.txt", "d/x.txt"].iter().for_each(|rel| edit(rel));
            rename("f.txt", "g.txt");
            rename("d", "e");
            rename("twice.txt", "between.txt");
            edit("between.txt");
            rename("between.txt", "again.txt");
            rename("h.txt", "i.txt");
            edit("i.txt");
            // The user's own: only a new name, and a text of theirs with one.
            rename("plain.txt", "one.txt");
            rename("one.txt", "two.txt");
            save_in_editor(&w, "saved.txt", "the user's\n");
            rename("saved.txt", "as.txt");
            rename("hide.txt", "hidden.log");
            let set = match (agent, alone) {
                (Some(agent), _) => agent.end(&w),
                (None, turn) => w.cap.end(turn.unwrap(), TurnOutcome::Completed).unwrap().set,
            };
            let told = ["again.txt", "d/x.txt", "e/x.txt", "f.txt", "g.txt", "h.txt", "i.txt", "twice.txt"];
            assert_eq!(rels(&set), told, "{attributed} {claims}");
            assert!(set.left_out.is_empty(), "{set:?}");
            // Rejected as a whole, everything is where it was.
            for c in &set.files {
                assert_eq!(revert_file(&w.cap, c, false).unwrap(), RevertOutcome::Reverted);
            }
            for rel in ["d/x.txt", "f.txt", "h.txt", "twice.txt"] {
                assert_eq!(w.read(rel), Some(format!("1\n2\n{rel}\n")));
            }
            assert_eq!(w.read("as.txt").as_deref(), Some("the user's\n"));
        }
    }

    /// What the user renamed and the agent then removed is a change of it.
    #[tokio::test]
    async fn an_untraced_removal_after_a_rename_is_told() {
        let w = ws();
        ["f.txt", "g.txt"].iter().for_each(|rel| w.write(rel, "1\n2\n"));
        let j = journal(&w);
        editor(&w, &j);
        let a = open(&w, &j, "opus-1", "a");
        for (from, to) in [("f.txt", "f2.txt"), ("g.txt", "g2.txt")] {
            w.cap.host_rename(&w.root.join(from), &w.root.join(to)).unwrap();
        }
        std::fs::remove_file(w.root.join("f2.txt")).unwrap();
        w.cap.host_remove(&w.root.join("g2.txt")).unwrap();
        assert_eq!(rels(&a.end(&w)), ["f.txt"]);
    }

    /// So is one that made room for a file of the user.
    #[tokio::test]
    async fn an_untraced_removal_before_a_rename_is_told() {
        for attributed in [true, false] {
            let w = ws();
            let all = ["f.txt", "g.txt", "h.txt", "i.txt", "p.txt", "q.txt", "r.txt", "s.txt"];
            all.iter().for_each(|rel| w.write(rel, &format!("1\n2\n{rel}\n")));
            let j = journal(&w);
            editor(&w, &j);
            let agent = attributed.then(|| open(&w, &j, "opus-1", "a"));
            let alone = (!attributed).then(|| w.cap.begin("a", Some("opus-1"), w.scope()).unwrap());
            let rename = |from: &str, to: &str| {
                w.cap.host_rename(&w.root.join(from), &w.root.join(to)).unwrap();
            };
            ["g.txt", "i.txt"].iter().for_each(|rel| std::fs::remove_file(w.root.join(rel)).unwrap());
            rename("f.txt", "g.txt");
            rename("h.txt", "i.txt");
            rename("i.txt", "k.txt");
            // The user made room themselves.
            w.cap.host_remove(&w.root.join("p.txt")).unwrap();
            rename("q.txt", "p.txt");
            rename("r.txt", "r2.txt");
            rename("s.txt", "r.txt");
            let set = match (agent, alone) {
                (Some(agent), _) => agent.end(&w),
                (None, turn) => w.cap.end(turn.unwrap(), TurnOutcome::Completed).unwrap().set,
            };
            assert_eq!(rels(&set), ["f.txt", "g.txt", "i.txt"], "{attributed}: {set:?}");
        }
    }

    /// Only what a file held under the name it had when the turn began says
    /// whether somebody has changed it since.
    #[tokio::test]
    async fn an_untraced_copy_over_a_file_the_user_renames_is_told() {
        let w = ws();
        ["f.txt", "x.txt", "y.txt"].iter().for_each(|rel| w.write(rel, &format!("{rel}\n")));
        let j = journal(&w);
        editor(&w, &j);
        let path = |rel: &str| w.root.join(rel);
        let rename = |from: &str, to: &str| w.cap.host_rename(&path(from), &path(to)).unwrap();
        // It had this name before the turn, and another file has it now.
        rename("f.txt", "g.txt");
        w.write("f.txt", "new\n");
        let a = open(&w, &j, "opus-1", "a");
        std::fs::copy(path("f.txt"), path("g.txt")).unwrap();
        rename("g.txt", "h.txt");
        // The name between two others is of a file that the user removed.
        std::fs::copy(path("y.txt"), path("x.txt")).unwrap();
        w.cap.host_remove(&path("y.txt")).unwrap();
        rename("x.txt", "y.txt");
        rename("y.txt", "z.txt");
        let set = a.end(&w);
        assert_eq!(rels(&set), ["g.txt", "h.txt", "x.txt", "z.txt"]);
        // `y.txt` is all the user's.
        assert_eq!(left_out(&set), []);
    }

    /// Whoever takes the name first has it.
    #[tokio::test]
    async fn a_rename_never_replaces_a_file_made_meanwhile() {
        let w = ws();
        // Keeping what the file holds takes a while, before it gets its name.
        editor(&w, &journal(&w));
        let (from, to) = (w.root.join("big.bin"), w.root.join("new.txt"));
        let mut renamed = 0;
        for round in 0..40 {
            std::fs::write(&from, vec![b'x'; 2 << 20]).unwrap();
            let made = std::thread::scope(|scope| {
                let agent = scope.spawn(|| {
                    std::thread::sleep(std::time::Duration::from_micros(500 * round));
                    std::fs::File::create_new(&to).is_ok()
                });
                let result = w.cap.host_rename(&from, &to);
                assert_eq!(result.is_err(), from.exists(), "{result:?}");
                renamed += usize::from(result.is_ok());
                let made = agent.join().unwrap();
                assert!(!(made && result.is_ok()), "round {round}: the new file is lost");
                made
            });
            assert_eq!(std::fs::metadata(&to).unwrap().len() == 0, made);
            std::fs::remove_file(&to).unwrap();
        }
        println!("{renamed} of 40 were renamed");
    }

    #[tokio::test]
    async fn what_the_user_removes_is_no_change_of_an_agent() {
        let w = ws();
        for rel in ["f.txt", "d/x.txt", "d/sub/y.txt"] {
            w.write(rel, "1\n2\n");
        }
        let j = journal(&w);
        editor(&w, &j);
        let Some(a) = start(&w, &j, "opus-1", "a").await else { return };
        a.run(&w, "sed -i 's/^1$/1a/' d/x.txt; echo a > d/new.txt").await;
        for rel in ["f.txt", "d"] {
            w.cap.host_remove(&w.root.join(rel)).unwrap();
        }
        let a = a.end(&w);
        // The one it had changed is told to be gone, and who removed it.
        assert_eq!(rels(&a), ["d/x.txt"]);
        let change = file(&a, "d/x.txt");
        assert_eq!(change.shared_with, ["editor"]);
        let authors: Vec<_> = change.steps.iter().map(|s| (&s.author, s.after.is_some())).collect();
        assert_eq!(authors, [(&Author::Own, true), (&other("editor"), false)]);
        assert!(a.left_out.is_empty(), "{a:?}");
    }

    #[tokio::test]
    async fn a_name_that_exists_is_never_taken() {
        let w = ws();
        w.write("f.txt", "f\n");
        w.write("g.txt", "g\n");
        w.write("d/x.txt", "x\n");
        for (from, to) in [("f.txt", "g.txt"), ("f.txt", "d"), ("d", "g.txt")] {
            let e = w.cap.host_rename(&w.root.join(from), &w.root.join(to)).unwrap_err();
            assert_eq!(e.kind(), std::io::ErrorKind::AlreadyExists);
        }
        assert!(w.cap.host_rename(&w.root.join("no.txt"), &w.root.join("n.txt")).is_err());
        for (rel, text) in [("f.txt", "f\n"), ("g.txt", "g\n"), ("d/x.txt", "x\n")] {
            assert_eq!(w.read(rel).as_deref(), Some(text));
        }
    }

    /// A file that gaviero wanted to change and then did not is the agent's.
    #[tokio::test]
    async fn a_change_of_gaviero_that_fails_leaves_the_file_with_its_agent() {
        let w = ws();
        w.write("f.txt", "1\n");
        w.write("g.txt", "1\n");
        let j = journal(&w);
        editor(&w, &j);
        let Some(a) = start(&w, &j, "opus-1", "a").await else { return };
        a.run(&w, "echo a >> f.txt; echo a >> g.txt").await;
        w.cap.host_change(|about_to_change| {
            about_to_change(&w.root.join("f.txt"));
            about_to_change(&w.root.join("g.txt"));
            std::fs::write(w.root.join("g.txt"), "1\n").unwrap();
        });
        let a = a.end(&w);
        assert_eq!(rels(&a), ["f.txt"]);
        assert!(file(&a, "f.txt").shared_with.is_empty(), "{a:?}");
        // Without a trace the ledger decides.
        assert!(!w.cap.ledger().attributes(&w.root.join("f.txt"), None, 0));
        assert!(w.cap.ledger().attributes(
            &w.root.join("g.txt"),
            Some(&store::hash_bytes(b"1\n")),
            0
        ));
    }

    /// The git panel's discard and branch switch.
    #[tokio::test]
    async fn what_the_user_takes_back_with_git_is_no_change_of_an_agent() {
        let w = ws();
        for rel in ["clean.txt", "dirty.txt", "g.txt", "h.txt", "users.txt"] {
            w.write(rel, "1\n2\n");
        }
        let git =|args: &str| {
            let status = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
                .args(args.split(' '))
                .current_dir(&w.root)
                .status();
            assert!(status.unwrap().success(), "git {args}");
        };
        git("init -q -b start");
        git("add -A");
        git("commit -q -m start");
        git("checkout -q -b other");
        w.write("h.txt", "1\n2\nother\n");
        git("commit -q -a -m other");
        git("checkout -q start");
        let repo = crate::git::GitRepo::open(&w.root).unwrap();

        // Changed before the turn and not committed: a discard goes back to
        // what was there before that.
        w.write("dirty.txt", "0\n1\n2\n");
        w.write("users.txt", "0\n1\n2\n");

        let j = journal(&w);
        editor(&w, &j);
        let Some(a) = start(&w, &j, "opus-1", "a").await else { return };
        a.run(&w, "sed -i 's/^1$/1a/' clean.txt dirty.txt g.txt").await;
        for rel in ["clean.txt", "dirty.txt", "users.txt"] {
            w.cap.host_change(|about| repo.discard_changes(rel, about)).unwrap();
            assert_eq!(w.read(rel).as_deref(), Some("1\n2\n"));
        }
        w.cap.host_change(|about| repo.checkout("other", about)).unwrap();
        assert_eq!(w.read("h.txt").as_deref(), Some("1\n2\nother\n"));
        let a = a.end(&w);
        assert_eq!(rels(&a), ["g.txt"]);
        assert!(file(&a, "g.txt").shared_with.is_empty(), "{a:?}");
        // The agent had changed `dirty.txt`, but what is another now than
        // before the turn is the user's doing. The rest goes without a word.
        assert_eq!(left_out(&a), [("dirty.txt", "editor")]);
    }

    /// What a test prepares, and what an agent without a trace does.
    fn sh(w: &Ws, script: &str) {
        let script = format!("set -e; {GIT} {script}");
        let mut cmd = std::process::Command::new("bash");
        let status = cmd.arg("-c").arg(&script).current_dir(&w.root).status().unwrap();
        assert!(status.success(), "{script}");
    }

    /// How a turn can know what its agent wrote.
    const HOW: [&str; 4] = ["traced", "untraced", "attribution off", "in another window"];

    /// A turn in `scope`, and the gaviero it runs in. `None` when it should be
    /// traced and cannot be.
    async fn begin(w: &Ws, j: &ClaimJournal, how: &str, scope: &CaptureScope) -> Option<(Ws, Agent)> {
        let cap = match how {
            "in another window" => TurnCapture::for_workspace(&w.root),
            _ => w.cap.clone(),
        };
        let here = Ws { _dir: tempfile::tempdir().unwrap(), root: w.root.clone(), cap };
        let handle = here.cap.begin("a", Some("opus-1"), scope.clone()).unwrap();
        let roots = scope.roots.clone();
        let writer =
            j.register_for("a", WriterKind::ChatTurn, "chat 'opus-1'", roots, Some("opus-1")).unwrap();
        let (roots, entries) = handle.claim_baseline();
        writer.set_baseline(roots, entries);
        if how == "traced" {
            assert!(writer.start_tracing_in_thread(scope));
            run(w, &writer, "true").await;
            if writer.trace_state() != TraceState::Complete {
                println!("skipped: this process is already traced");
                return None;
            }
        }
        let handle = match how {
            "attribution off" => handle,
            _ => handle.attribute(j.clone(), writer.clone()),
        };
        Some((here, Agent { handle, writer }))
    }

    /// What the user does in the editor, the file tree or the git panel.
    fn user_does(w: &Ws, act: &str) {
        let words: Vec<&str> = act.split(' ').collect();
        let path = |i: usize| w.root.join(words[i]);
        let repo = || crate::git::GitRepo::open(&w.root).unwrap();
        match words[0] {
            // A new file beside it that then gets its name.
            "save" => {
                let (path, new) = (path(1), path(1).with_file_name(".new"));
                w.cap.host_write_begins(&path);
                std::fs::write(&new, "saved\n").unwrap();
                std::fs::rename(&new, &path).unwrap();
                w.cap.record_host_write(&path, Some(b"saved\n"));
            }
            "new" => {
                assert!(!path(1).exists(), "{act}");
                std::fs::create_dir_all(path(1).parent().unwrap()).unwrap();
                // `new f #1`: with this line, too.
                let first: String = words[2..].iter().map(|line| format!("{line}\n")).collect();
                save_in_editor(w, words[1], &format!("{first}mine\n"));
            }
            "rename" => w.cap.host_rename(&path(1), &path(2)).unwrap(),
            "remove" => w.cap.host_remove(&path(1)).unwrap(),
            "discard" => {
                w.cap.host_change(|about| repo().discard_changes(words[1], about)).unwrap();
            }
            "switch" => w.cap.host_change(|about| repo().checkout(words[1], about)).unwrap(),
            "reset" => {
                let reset = |about: &mut dyn FnMut(&Path)| crate::git::reset_hard(&w.root, words[1], about);
                w.cap.host_change(reset).unwrap();
            }
            _ => panic!("{act}"),
        }
    }

    /// A repository with the branches `files` and `links`, in one of these
    /// states: a branch is checked out, or `dirty`: `files`, with the links
    /// of the other one in the files' places.
    fn with_links(state: &str) -> Alone {
        const LINK: &str = "rm -rf real was gone link; ln -s other real; ln -s o was; \
            ln -s nowhere gone; echo link > link;";
        let w = ws();
        for rel in ["t", "o", "k", "was", "gone", "other/a", "other/c", "real/a", "real/sub/b"] {
            w.write(rel, &format!("{rel}\n"));
        }
        let commit = "git add -A && git commit -qm";
        sh(&w, &format!("git init -q -b files; echo .gaviero > .git/info/exclude; ln -s o link; {commit} 1"));
        sh(&w, &format!("git checkout -q -b links; {LINK} rm t; {commit} 2"));
        match state {
            "links" => {}
            "files" => sh(&w, "git checkout -q files"),
            _ => sh(&w, &format!("git checkout -q files; {LINK} echo not committed > o")),
        }
        w
    }

    /// Without a trace too, where gaviero knows its own changes by the names
    /// that the review has for them.
    #[tokio::test]
    async fn what_the_user_does_at_a_link_is_no_change_of_an_agent() {
        let acts = [
            ("links", "save real/a"),
            ("links", "save real/new"),
            ("links", "save was"),
            ("links", "rename real/a real/b"),
            ("links", "rename real/a a2"),
            ("links", "rename o real/o"),
            ("links", "rename was was2"),
            ("links", "rename real real2"),
            ("links", "remove real/a"),
            ("links", "remove was"),
            ("links", "remove real"),
            ("links", "switch files"),
            ("files", "switch links"),
            ("dirty", "discard real/a"),
            ("dirty", "discard real/sub/b"),
            ("dirty", "discard real"),
            ("dirty", "discard was"),
            ("dirty", "discard gone"),
            ("dirty", "discard link"),
            ("links", "reset files"),
            ("files", "reset links"),
        ];
        for ((state, act), how) in acts.iter().flat_map(|act| HOW.map(|how| (*act, how))) {
            if act.starts_with("rename") && how == "in another window" {
                continue; // no claim tells of a rename
            }
            let w = with_links(state);
            let j = journal(&w);
            editor(&w, &j);
            let Some((here, a)) = begin(&w, &j, how, &w.scope()).await else { return };
            // A reset takes back the agent's changes too.
            let own = if act.starts_with("reset") { vec![] } else { vec!["k", "other/c"] };
            match how {
                "traced" => a.run(&w, "echo a >> k; echo a >> other/c").await,
                _ => sh(&w, "echo a >> k; echo a >> other/c"),
            }
            user_does(&w, act);
            let a = a.end(&here);
            let told = format!("{state}, {act}, {how}: {a:?}");
            assert_eq!(rels(&a), own, "{told}");
            assert!(a.files.iter().all(|c| c.shared_with.is_empty()), "{told}");
        }
    }

    /// A link that leads elsewhere does not make what the user does there the
    /// reason why the agent's own changes are gone.
    #[tokio::test]
    async fn what_an_agent_does_with_a_link_is_not_taken_for_the_users() {
        const REPLACE: &str = "rm -r real; ln -s other real";
        // What the agent does, what the user does then, and the agent's files.
        let scenes: [(&str, &str, &str, &[&str]); 9] = [
            ("files", REPLACE, "save real/a", &["real/a", "real/sub/b"]),
            ("files", REPLACE, "remove real/a", &["real/a", "real/sub/b"]),
            ("files", REPLACE, "rename real/a real/z", &["real/a", "real/sub/b"]),
            ("files", REPLACE, "save other/a", &["real/a", "real/sub/b"]),
            ("files", REPLACE, "remove other/a", &["real/a", "real/sub/b"]),
            ("files", "rm t; ln -s o t", "save o", &["t"]),
            ("files", "echo a >> other/a", "switch links", &["other/a"]),
            ("links", "echo a >> other/a", "rename real/a real/z", &["other/a", "other/z"]),
            ("dirty", "echo a >> other/a", "discard real/a", &["other/a"]),
        ];
        for ((state, script, act, own), how) in scenes.iter().flat_map(|s| HOW.map(|how| (*s, how))) {
            if act.starts_with("rename") && how == "in another window" {
                continue; // no claim tells of a rename
            }
            let w = with_links(state);
            let j = journal(&w);
            editor(&w, &j);
            let Some((here, a)) = begin(&w, &j, how, &w.scope()).await else { return };
            match how {
                "traced" => a.run(&w, script).await,
                _ => sh(&w, script),
            }
            user_does(&w, act);
            let a = a.end(&here);
            // Only a trace can tell that the old name is gone by the user.
            let own = match (act, how) {
                ("rename real/a real/z", "traced") if state == "links" => &["other/z"][..],
                _ => own,
            };
            assert_eq!(rels(&a), own, "{state}, {script}, {act}, {how}: {a:?}");
        }
    }

    /// The walk enters an included folder that is a link, and names its files
    /// by the link.
    #[tokio::test]
    async fn what_the_user_does_in_an_included_folder_that_is_a_link_is_theirs() {
        let acts = ["save plans/a", "save plans/new", "remove plans/a", "rename plans/a plans/b"];
        for (act, how) in acts.iter().flat_map(|act| HOW.map(|how| (*act, how))) {
            if act.starts_with("rename") && how == "in another window" {
                continue; // no claim tells of a rename
            }
            let w = ws();
            w.write("../elsewhere/a", "a\n");
            w.write("../elsewhere/k", "k\n");
            w.write(".gitignore", "plans\n");
            sh(&w, "ln -s ../elsewhere plans");
            let scope = CaptureScope { include_ignored: vec!["plans".into()], ..w.scope() };
            let j = journal(&w);
            editor(&w, &j);
            let Some((here, a)) = begin(&w, &j, how, &scope).await else { return };
            match how {
                "traced" => a.run(&w, "echo a >> plans/k").await,
                _ => sh(&w, "echo a >> plans/k"),
            }
            user_does(&w, act);
            let a = a.end(&here);
            assert_eq!(rels(&a), ["plans/k"], "{act}, {how}: {a:?}");
        }
    }

    /// The review lists these files although an ignore rule names each of them.
    #[tokio::test]
    async fn what_the_user_does_with_a_folder_of_ignored_files_is_theirs() {
        let cases = [
            (".gaviero/**\n", ".gaviero/dsl/one"),
            (".gaviero/\n", ".gaviero/dsl/one"),
            ("logs/**\n", "logs/old"),
            ("*.log\n", "logs/old"),
            ("*.log\n", "logs"),
            ("logs/\n", "logs"),
            // The included folder is only a part of what is moved.
            ("top/logs/\n", "top"),
            (".env\n", "logs/old"),
        ];
        let acts = ["remove", "rename"].into_iter().flat_map(|act| HOW.map(|how| (act, how)));
        for ((act, how), (rule, folder)) in acts.flat_map(|a| cases.map(|case| (a, case))) {
            if act == "rename" && how == "in another window" {
                continue; // no claim tells of a rename
            }
            let w = ws();
            w.write(".gitignore", rule);
            let sub = if folder == "top" { "/logs" } else { "" };
            w.write(&format!("{folder}{sub}/x.log"), "x\n");
            w.write(&format!("{folder}{sub}/sub/.env"), "x\n");
            w.write("k", "k\n");
            let include_ignored = vec!["logs".into(), "top/logs".into(), "logs2".into()];
            let scope = CaptureScope { include_ignored, ..w.scope() };
            let j = journal(&w);
            editor(&w, &j);
            let Some((here, a)) = begin(&w, &j, how, &scope).await else { return };
            match how {
                "traced" => a.run(&w, "echo a >> k").await,
                _ => sh(&w, "echo a >> k"),
            }
            let to = if folder == "logs" { "logs2".into() } else { format!("{folder}2") };
            user_does(&w, &if act == "remove" { format!("remove {folder}") } else { format!("rename {folder} {to}") });
            let a = a.end(&here);
            assert_eq!(rels(&a), ["k"], "{rule:?}, {act} {folder}, {how}: {a:?}");
            assert!(a.auto_reverted.is_empty(), "{rule:?}, {act} {folder}, {how}: {a:?}");
        }
    }

    /// `M f with editor`, and whether a reject would take a last copy away.
    fn in_short(c: &FileChange) -> String {
        let kind = &format!("{:?}", c.kind)[..1];
        let with = match c.shared_with.is_empty() {
            true => String::new(),
            false => format!(" with {}", c.shared_with.join(", ")),
        };
        format!("{kind} {}{with}{}", c.rel, if c.revertible { "" } else { ", the only copy" })
    }

    /// Every line in the files, and a file that has it.
    fn places_of_lines(w: &Ws) -> BTreeMap<String, String> {
        let mut places = BTreeMap::new();
        for f in &listed(w)[0] {
            places.extend(w.read(f).unwrap().lines().map(|line| (line.to_string(), f.clone())));
        }
        places
    }

    fn all_lines(w: &Ws) -> BTreeSet<String> {
        places_of_lines(w).into_keys().collect()
    }

    /// `path` is `name`, or is in the folder of that name.
    fn is_under(path: &str, name: &str) -> bool {
        path.strip_prefix(name).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    }

    /// A file gets another name, the agent takes it away there, and the old
    /// name is used again. What the agent took away is told, and no reject
    /// takes away the only copy of a text that is older than the turn.
    #[tokio::test]
    async fn a_file_is_followed_when_its_old_name_is_used_again() {
        // `a: ` a command of the agent; the rest is what the user does. Then
        // the files of the review, with a trace and without one.
        type Files = &'static [&'static str];
        const ONLY_COPY: Files = &["M f with editor", "A i, the only copy"];
        let stories: [(&[&str], Files, Files); 31] = [
            (&["rename f h", "new f", "a: rm h"], &["M f with editor"], &["M f"]),
            (&["rename f h", "a: rm h", "new f"], &["M f with editor"], &["M f"]),
            (&["rename f h", "a: rm h", "rename g f"], &["M f with editor"], &["M f", "D g"]),
            (&["rename f h", "rename g f", "a: rm h"], &["M f with editor"], &["M f", "D g"]),
            (&["rename f h", "rename h i", "new f", "a: rm i"], &["M f with editor"], &["M f"]),
            (&["rename d e", "a: rm e/x", "new d/x"], &["M d/x with editor"], &["M d/x"]),
            (&["rename d e", "a: rm -r e", "new d/x"], &["M d/x with editor", "D d/y"], &["M d/x", "D d/y"]),
            (&["rename f h", "a: rm h", "rename g h", "new f"], &["M f with editor"], &["M f"]),
            // The agent uses the name itself.
            (&["rename f h", "a: rm h", "a: echo a > f"], &["M f"], &["M f"]),
            // It moves the file on.
            (&["rename f h", "new f", "a: mv h i"], ONLY_COPY, &["M f", "A i"]),
            (&["rename f h", "new f", "a: mv h i; sed -i 1d i"], ONLY_COPY, &["M f", "A i"]),
            (&["rename f h", "a: sed -i 1d h; mv h i", "new f"], ONLY_COPY, &["M f", "A i"]),
            (&["rename f h", "rename g f", "a: mv h i"], ONLY_COPY, &["M f", "D g", "A i"]),
            (&["a: mv f i", "new f"], ONLY_COPY, &["M f", "A i"]),
            (
                &["a: mv d e", "new d/x"],
                &["M d/x with editor", "D d/y", "A e/x, the only copy", "A e/y"],
                &["M d/x", "D d/y", "A e/x", "A e/y"],
            ),
            (&["rename f h", "a: mv h i"], &["D f", "A i"], &["D f", "A i"]),
            (&["a: mv f i; echo a > f"], &["M f", "A i"], &["M f", "A i"]),
            // It puts another file in the place of the renamed one. That can
            // leave a name with what it held before the turn.
            (&["rename f i", "rename g f", "a: mv i f"], &["D g"], &["D g"]),
            (&["rename f i", "rename g f", "a: mv i f", "new g"], &["M g with editor"], &["M g"]),
            (&["rename f i", "rename g f", "a: mv i f; sed -i 1d f"], &["M f", "D g"], &["M f", "D g"]),
            (&["rename f i", "rename g h", "a: mv i h", "rename h f"], &["D g"], &["D g"]),
            (&["remove f", "rename g f", "a: printf 'f1\\nf2\\nf3\\nf4\\n' > f"], &["D g"], &["D g"]),
            (&["remove f", "rename g f", "a: rm f; printf 'f1\\nf2\\nf3\\nf4\\n' > f"], &["D g"], &["D g"]),
            (&["rename g h", "a: mv f h"], &["D f", "A h with editor"], &["D f", "D g", "A h"]),
            (&["a: mv f g; sed -i 1d g"], &["D f", "M g"], &["D f", "M g"]),
            (&["a: mv f g", "new f"], &["M f with editor", "M g, the only copy"], &["M f", "M g"]),
            // It copies the file and removes it, or only copies it.
            (&["a: cp f i; rm f", "new f"], ONLY_COPY, &["M f", "A i"]),
            (&["a: cp f i", "new d/z"], &["A i"], &["A i"]),
            // It changes the file, or is not in it at all.
            (&["rename f h", "new f", "a: sed -i 1d h"], &["A h with editor"], &["M f", "A h"]),
            (&["a: rm f", "new f"], &["M f with editor"], &["M f"]),
            (&["rename f h", "new f", "remove h", "rename f i", "new f"], &[], &[]),
        ];
        let hows = ["traced", "untraced", "attribution off"];
        for ((steps, traced, untraced), how) in stories.iter().flat_map(|s| hows.map(|how| (*s, how))) {
            let w = ws();
            for rel in ["f", "g", "d/x", "d/y"] {
                w.write(rel, &(1..=4).map(|n| format!("{rel}{n}\n")).collect::<String>());
            }
            let j = journal(&w);
            editor(&w, &j);
            let Some((here, a)) = begin(&w, &j, how, &w.scope()).await else { return };
            let before = all_lines(&w);
            let mut removed = BTreeSet::new();
            for step in steps {
                match step.strip_prefix("a: ") {
                    Some(cmd) if how == "traced" => a.run(&w, cmd).await,
                    Some(cmd) => sh(&w, cmd),
                    None => {
                        let there = all_lines(&w);
                        user_does(&w, step);
                        removed.extend(&there - &all_lines(&w));
                    }
                }
            }
            let set = a.end(&here);
            let told = format!("{how}, {steps:?}: {set:?}");
            let files: Vec<String> = set.files.iter().map(in_short).collect();
            assert_eq!(files, if how == "traced" { traced } else { untraced }, "{told}");

            // What is gone is in a file of the review.
            let text = |side: Option<&str>| match side {
                Some(hash) => String::from_utf8(here.cap.store().get(hash).unwrap()).unwrap(),
                None => String::new(),
            };
            let versions = set.files.iter().flat_map(|c| {
                let steps = c.steps.iter().filter_map(|s| s.after.as_ref()?.sha256.as_deref());
                steps.map(Some).chain([c.before_hash()])
            });
            let shown: String = versions.map(text).collect();
            let now = all_lines(&w);
            for line in before.iter().filter(|l| !now.contains(*l) && !removed.contains(*l)) {
                assert!(shown.lines().any(|l| l == line), "{line} is gone: {told}");
            }
            // And a reject brings it back, or does nothing.
            for c in &set.files {
                match revert_file(&here.cap, c, false).unwrap() {
                    RevertOutcome::Reverted => assert!(c.revertible, "{told}"),
                    RevertOutcome::Entangled(_) => assert!(!c.shared_with.is_empty(), "{told}"),
                    RevertOutcome::NotRevertible(why) => {
                        assert!(why.contains("only copy") && !c.revertible, "{why}: {told}");
                    }
                    outcome => panic!("{outcome:?}: {told}"),
                }
            }
            let kept = if how == "traced" { now } else { &before - &removed };
            let lost: Vec<&String> = kept.iter().filter(|l| before.contains(*l)).collect();
            let rejected = all_lines(&w);
            assert!(lost.iter().all(|l| rejected.contains(*l)), "{rejected:?}: {told}");
        }
    }

    /// Play `steps`: `a: ` a command of the agent, the rest is what the user
    /// does. The files of the review, and what each reject says, the new files
    /// first. `None` when the turn should be traced and cannot be.
    async fn story(w: &Ws, how: &str, steps: &[&str]) -> Option<(Vec<String>, Vec<RevertOutcome>)> {
        let j = journal(w);
        editor(w, &j);
        let (here, a) = begin(w, &j, how, &w.scope()).await?;
        for step in steps {
            match step.strip_prefix("a: ") {
                Some(cmd) if how == "traced" => a.run(w, cmd).await,
                Some(cmd) => sh(w, cmd),
                None => user_does(w, step),
            }
        }
        let set = a.end(&here);
        let (new, old): (Vec<_>, Vec<_>) = set.files.iter().partition(|c| c.before.is_none());
        let rejects = new.into_iter().chain(old).map(|c| revert_file(&here.cap, c, false).unwrap());
        Some((set.files.iter().map(in_short).collect(), rejects.collect()))
    }

    /// Files of one language often begin with the same line. What the user puts
    /// where the first file was is another one all the same.
    #[tokio::test]
    async fn a_new_file_with_a_line_of_the_old_one_is_another_file() {
        type Files = &'static [&'static str];
        const ONLY_COPY: Files = &["M f with editor", "A i, the only copy"];
        let stories: [(&[&str], Files, Files); 9] = [
            // The next version of the first one is the user's; what the agent
            // took out of it under its new name is told all the same.
            (&["rename f h", "a: mv h i", "new f #1"], &["A i, the only copy"], &["M f", "A i"]),
            (&["rename f h", "a: sed -i /f1/d h; mv h i", "new f #1"], ONLY_COPY, &["M f", "A i"]),
            (&["rename f h", "new f #1", "a: rm h"], &["M f with editor"], &["M f"]),
            (&["rename f h", "a: rm h", "new f #1"], &["M f with editor"], &["M f"]),
            (&["a: rm f", "new f #1"], &["M f with editor"], &["M f"]),
            (&["a: mv f i", "new f #1"], ONLY_COPY, &["M f", "A i"]),
            (&["a: mv f i", "new f #1", "a: echo a >> f"], ONLY_COPY, &["M f", "A i"]),
            (&["rename f h", "new f #1", "a: mv h i; echo a >> f"], ONLY_COPY, &["M f", "A i"]),
            // Nothing of the first one is missing in the new one.
            (&["a: rm f", "new f #1 f1 f2"], &[], &["M f"]),
        ];
        for ((steps, traced, untraced), how) in
            stories.iter().flat_map(|s| ["traced", "untraced"].map(|how| (*s, how)))
        {
            let w = ws();
            w.write("f", "#1\nf1\nf2\n");
            w.write("g", "#1\ng1\ng2\n");
            let Some((files, rejects)) = story(&w, how, steps).await else { return };
            let told = format!("{how}, {steps:?}: {rejects:?}");
            assert_eq!(files, if how == "traced" { traced } else { untraced }, "{told}");
            let there = all_lines(&w);
            let kept = ["f1", "f2"].iter().all(|line| there.contains(*line));
            // A reject that would need to know who took a line away is refused.
            let refused = rejects.iter().any(|r| matches!(r, RevertOutcome::Entangled(_)));
            assert!(kept || refused && !steps[0].contains("mv"), "{there:?}: {told}");
        }
    }

    /// The folder that a removed file was in gets another name, or goes away.
    /// Whoever did that did not remove the file.
    #[tokio::test]
    async fn a_removed_file_is_told_when_its_folder_is_renamed_since() {
        let outside = tempfile::tempdir().unwrap();
        // `b: `: a second agent; LINE: what every file begins with, if anything;
        // NEW: writes another file.
        let stories: [(&[&str], &[&str]); 41] = [
            // A move to a place in the workspace had failed: nothing ever came there.
            (&["b: mv d no/d || true", "rename d i", "a: rm -r i"], &["D d/x"]),
            (&["b: mv d no/d || true", "rename d i", "a: mv i OUTSIDE"], &["D d/x"]),
            (&["b: mv d no/d || true; mv d i", "a: rm i/x"], &["D d/x"]),
            (&["b: mv d no/d || true; mkdir no; mv d no/d", "a: mv no OUTSIDE"], &["D d/x"]),
            (&["b: mv d no/d || true", "a: mv d OUTSIDE"], &["D d/x"]),
            (&["rename d i", "b: mv i no/i || true", "a: rm i/x"], &["D d/x"]),
            (&["b: mv d/x no/x || true", "rename d i", "a: rm -r i"], &["D d/x"]),
            (&["a: mv d no/d || true", "b: mv d OUTSIDE"], &[]),
            (&["a: mv d no/d || true", "rename d i"], &[]),
            (&["a: mv d no/d || true", "rename d i", "b: rm i/x"], &[]),
            (
                &["rename d i", "a: mv i OUTSIDE/no/i || true", "b: mv i no/i || true; mv i OUTSIDE"],
                &["D d/x with chat 'b'"],
            ),
            // The folder itself goes, and then the one above it gets another name.
            (&["rename d s/w", "a: mv s/w OUTSIDE", "rename s i"], &["D d/x"]),
            (&["rename d s/w", "a: mv s/w OUTSIDE", "rename s i", "rename i j"], &["D d/x"]),
            (&["b: mv d s/w", "a: mv s/w OUTSIDE", "b: mv s i"], &["D d/x"]),
            (&["a: mv s/e OUTSIDE", "rename s i"], &["D s/e/y"]),
            // Or that goes away too, or another one of its name. A trace does not
            // say whether the first move had failed: both are told.
            (&["rename d s/w", "a: mv s/w OUTSIDE", "b: mv s OUTSIDE.2"], &["D d/x with chat 'b'"]),
            (
                &["rename d s/w", "b: mv s/w OUTSIDE", "a: mv s OUTSIDE.2"],
                &["D d/x with chat 'b'", "D s/e/y", "D s/z"],
            ),
            (&["a: mv s/e OUTSIDE", "b: mv s OUTSIDE.2"], &["D s/e/y with chat 'b'"]),
            (
                &["rename d i", "a: mv i OUTSIDE", "b: mkdir i; NEW > i/n; mv i OUTSIDE.2"],
                &["D d/x with chat 'b'"],
            ),
            (
                &["a: mv d OUTSIDE", "b: mkdir d; NEW > d/n; mv d OUTSIDE.2"],
                &["D d/x with chat 'b'"],
            ),
            (&["b: mv d OUTSIDE/no/d || true", "a: mv d OUTSIDE"], &["D d/x with chat 'b'"]),
            (
                &["b: mv d OUTSIDE/no/d || true", "rename d i", "a: mv i OUTSIDE"],
                &["D d/x with chat 'b'"],
            ),
            (
                &["b: mv d OUTSIDE/no/d || true", "b: NEW > d/n", "a: mv d OUTSIDE"],
                &["D d/x with chat 'b'"],
            ),
            // It had come back.
            (
                &["b: mv d OUTSIDE", "b: mv OUTSIDE d", "a: mv d OUTSIDE"],
                &["D d/x with chat 'b'"],
            ),
            // The move had failed: somebody finds the file after it.
            (&["b: mv s/e OUTSIDE/no/e || true", "rename s i", "a: rm i/e/y"], &["D s/e/y"]),
            (
                &["b: mv d OUTSIDE/no/d || true", "b: NEW > d/n", "rename d i", "a: rm i/x"],
                &["D d/x"],
            ),
            (
                &["a: mv d OUTSIDE/no/d || true", "b: NEW > d/n", "rename d i"],
                &["D d/x with editor"],
            ),
            (
                &["b: mv d OUTSIDE/no/d || true", "a: mv d i"],
                &["D d/x with chat 'b'", "A i/x, the only copy"],
            ),
            // Who gives the folder another name after that removed nothing.
            (&["rename f d/h", "b: rm d/h", "new f LINE", "a: mv d e"], &["D d/x", "A e/x"]),
            (&["b: rm d/x", "a: mv d e"], &[]),
            (&["b: rm d/x", "a: mv d e", "b: mkdir d; NEW > d/x"], &[]),
            (&["a: rm d/x", "b: mv d e", "a: mkdir d; NEW > d/x"], &["M d/x"]),
            (&["b: mv s/e OUTSIDE", "a: mv s i"], &["A i/z", "D s/z"]),
            (&["rename f d/h", "new f LINE", "a: rm d/h", "rename d e"], &["M f with editor"]),
            (&["rename f d/h", "a: rm d/h", "new f LINE", "rename d e"], &["M f with editor"]),
            (
                &["rename f d/h", "new f LINE", "a: rm d/h", "rename d e", "rename e i"],
                &["M f with editor"],
            ),
            (&["rename d/x h", "a: rm h", "rename d e", "new d/x LINE"], &["M d/x with editor"]),
            (&["b: mv f d/h; NEW > f", "a: rm d/h", "b: mv d e"], &["M f with chat 'b'"]),
            (&["b: mv f d/h; NEW > f", "a: rm d/h", "b: mv d OUTSIDE"], &["M f with chat 'b'"]),
            // It removed nothing.
            (&["rename f d/h", "new f LINE", "rename d e", "a: true"], &[]),
            (&["b: mv f d/h; NEW > f; mv d OUTSIDE", "a: true"], &[]),
        ];
        for (n, ((steps, told), line)) in
            stories.iter().flat_map(|s| ["", "one"].map(|line| (s, line))).enumerate()
        {
            let w = ws();
            for rel in ["f", "d/x", "s/e/y", "s/z"] {
                w.write(rel, format!("{line}\n{rel}1\n{rel}2\n").trim_start());
            }
            let j = journal(&w);
            editor(&w, &j);
            let Some(a) = start(&w, &j, "a", "a").await else { return };
            let Some(b) = start(&w, &j, "b", "b").await else { return };
            let folder = outside.path().join(n.to_string());
            for step in *steps {
                let step = step.replace("NEW", r"printf '%s\n' LINE b").replace("LINE", line);
                let step = step.replace("OUTSIDE", folder.to_str().unwrap());
                match (step.strip_prefix("a: "), step.strip_prefix("b: ")) {
                    (Some(cmd), _) => a.run(&w, cmd).await,
                    (_, Some(cmd)) => b.run(&w, cmd).await,
                    _ => user_does(&w, step.trim_end()),
                }
            }
            let set = a.end(&w);
            let files: Vec<String> = set.files.iter().map(in_short).collect();
            assert_eq!(files, *told, "{line:?}, {steps:?}: {:?}", left_out(&set));
        }
    }

    /// The agent's move was undone. Where the file is now, it is because of the
    /// user, and the review tells what the agent changed in it.
    #[tokio::test]
    async fn a_file_moved_to_and_fro_is_there_because_of_who_moved_it_last() {
        let steps = ["a: mv f i", "rename i f", "rename f i", "a: sed -i /f1/d i"];
        for (how, expected, back) in
            [("traced", &["A i with editor"][..], "i"), ("untraced", &["D f", "A i"], "f")]
        {
            let w = ws();
            w.write("f", "f1\nf2\n");
            let Some((files, rejects)) = story(&w, how, &steps).await else { return };
            assert_eq!(files, expected, "{how}: {rejects:?}");
            assert_eq!(listed(&w)[0], [back], "{how}: {rejects:?}");
            assert_eq!(w.read(back).unwrap(), "f1\nf2\n", "{how}: {rejects:?}");
        }
    }

    /// The reject in one review can put a text back that the other review would
    /// take away. That was elsewhere at the end of its turn, and is not anymore.
    #[tokio::test]
    async fn a_reject_does_not_remove_what_another_one_put_back() {
        let w = ws();
        let (f, g) = ("#1\n#2\n#3\nf1\n", "#1\n#2\n#3\ng1\n");
        w.write("f", f);
        w.write("g", g);
        let j = journal(&w);
        let Some(a) = start(&w, &j, "opus-1", "a").await else { return };
        a.run(&w, "rm f; mv g f").await;
        let Some(b) = start(&w, &j, "opus-2", "b").await else { return };
        b.run(&w, "mv f g").await;
        let (a, b) = (a.end(&w), b.end(&w));
        assert_eq!(a.files.iter().map(in_short).collect::<Vec<_>>(), ["D f with chat 'opus-2'"]);
        for rel in ["g", "f"] {
            revert_file(&w.cap, file(&b, rel), false).unwrap();
        }
        assert_eq!((w.read("f").as_deref(), w.read("g")), (Some(g), None));
        let result = revert_file(&w.cap, file(&a, "f"), false).unwrap();
        assert!(matches!(result, RevertOutcome::Entangled(_)), "{result:?}");
        assert_eq!(w.read("f").unwrap(), g);
    }

    /// What is in an ignored folder is in no review, and a trace says only that
    /// the agent changed something there. A file can come out of it or go in.
    #[tokio::test]
    async fn a_file_that_was_in_an_ignored_folder_is_followed() {
        type Files = &'static [&'static str];
        const FROM_THERE: Files = &["A r, the only copy"];
        // With a trace and without one.
        let stories: [(&[&str], Files, Files); 14] = [
            (&["a: mv out/r r"], FROM_THERE, FROM_THERE),
            (&["a: mv out/r r; echo a >> r"], FROM_THERE, FROM_THERE),
            (&["a: mv out/r k"], &["M k, the only copy"], &["M k, the only copy"]),
            // It is not the agent that brings it here.
            (&["rename out/r r", "a: echo a >> k"], &["M k"], &["M k"]),
            (&["rename out/r r", "rename r s", "rename out x"], &[], &[]),
            (&["rename out/r r", "a: echo a >> r"], &["A r with editor"], FROM_THERE),
            (&["rename out/r s", "a: mv s r"], FROM_THERE, FROM_THERE),
            // Made in this turn: a reject may delete it.
            (&["a: echo a > out/n; mv out/n n"], &["A n"], &["A n"]),
            // The agent takes it away there, or changes it.
            (&["rename k out/k", "a: rm out/k"], &["D k"], &["D k"]),
            (&["rename d out/d", "a: rm out/d/x"], &["D d/x"], &["D d/x"]),
            (&["rename d out/d", "a: rm out/d/x", "rename out o"], &["D d/x"], &["D d/x"]),
            (&["rename k out/k", "a: echo a >> out/k", "rename out/k k"], &["M k"], &["M k"]),
            (&["rename k out/k", "a: echo a > out/n"], &[], &[]),
            (&["rename k out/k", "a: echo a > out/n", "rename out/k m"], &[], &[]),
        ];
        let mut ready = Vec::new();
        for ((steps, traced, untraced), how) in
            stories.iter().flat_map(|s| ["traced", "untraced"].map(|how| (*s, how)))
        {
            let w = super::ws();
            w.write(".gitignore", "out/\n");
            for rel in ["out/r", "k", "d/x"] {
                w.write(rel, &format!("{rel}1\n{rel}2\n"));
            }
            ready.push((w, steps, how, if how == "traced" { traced } else { untraced }));
        }
        // The files are older than the turns.
        tokio::time::sleep(std::time::Duration::from_millis(2_100)).await;
        for (w, steps, how, expected) in ready {
            let Some((files, rejects)) = story(&w, how, steps).await else { return };
            let told = format!("{how}, {steps:?}: {rejects:?}");
            assert_eq!(files, expected, "{told}");
            let there = all_lines(&w);
            for line in ["out/r1", "out/r2", "k1", "k2", "d/x1", "d/x2"] {
                let is_refused = files == ["M k, the only copy"] && line.starts_with('k');
                assert!(there.contains(line) || is_refused, "{line} is gone: {told}");
            }
            let all_back = rejects.iter().all(|r| *r == RevertOutcome::Reverted);
            assert!(files.is_empty() || !all_back || !there.contains("a"), "{told}");
        }
    }

    /// Two agents and the user move files into an ignored folder and out of it.
    /// What one of them has written there counts as the other's in no review.
    #[tokio::test]
    async fn an_ignored_folder_hides_no_other_agent() {
        type Files = &'static [&'static str];
        const B: &str = "chat 'opus-2'";
        // The steps, the review of a, and what it leaves out.
        let stories: [(&[&str], Files, Files); 53] = [
            (&["a: rm k", "b: echo b > out/n; mv out/n n", "a: mv n k"], &["M k with B"], &[]),
            (&["b: echo b > out/n; mv out/n n", "a: mv n m"], &["A m with B"], &[]),
            (&["b: echo b > out/n", "a: mv out/n n"], &["A n with B"], &[]),
            (&["b: echo b > out/n", "rename out/n n", "a: echo a >> n"], &["A n with B, editor"], &[]),
            // It is a's own wherever it goes.
            (&["a: echo a > out/n", "rename out/n n", "a: mv n m"], &["A m"], &[]),
            // Older than the turns: nobody wrote it.
            (&["b: mv out/r r", "a: mv r s"], &["A s, the only copy"], &[]),
            // The user's move is known, and where b takes it from there, too.
            (&["rename k out/k", "b: mv out/k k", "a: echo a >> k"], &["M k"], &[]),
            (&["a: echo a >> k", "rename k out/k", "b: mv out/k m"], &["A m with B"], &["k"]),
            // The trace of b does not say where it took it. For a, the file is
            // gone then: b's review tells that a had changed it.
            (&["a: echo a >> k", "b: mv k out/k"], &[], &["k"]),
            // When it comes out again, its text says which one it is.
            (&["a: echo a >> k", "b: mv k out/k; mv out/k m"], &["A m with B"], &["k"]),
            // All that b did was to move it, and a has moved it on.
            (&["a: echo a >> k", "b: mv k x", "a: mv x m"], &["D k", "A m"], &[]),
            (&["a: echo a >> k", "b: mv k out/k", "a: mv out/k m"], &["D k", "A m"], &[]),
            // The same for the user's move. What a then takes out of the file is
            // told under its first name.
            (&["rename k s", "a: mv s m"], &["D k", "A m"], &[]),
            (&["rename k out/k", "a: mv out/k m"], &["D k", "A m"], &[]),
            (&["rename k out/k", "a: mv out/k d/x; sed -i /k1/d d/x"], &["M d/x", "D k"], &[]),
            // b was there too: what a found is not known.
            (
                &["rename k out/k", "b: echo b >> out/k", "a: mv out/k m"],
                &["D k with editor", "A m with B"],
                &[],
            ),
            // Files that nobody touched, or that are new, go with their folder.
            (&["b: mv d out/d; mv out/d/x m"], &[], &["d/x", "d/y", "m"]),
            (&["b: mkdir e; echo b > e/n", "a: mv e out/e; mv out/e f"], &[], &["f/n"]),
            (&["new e/n", "rename e g", "a: mv g out/g; mv out/g/n m"], &[], &["m"]),
            (
                &["b: echo b > d/n", "a: mv d out/s; mv out d"],
                &["A d/r, the only copy", "A d/s/x", "A d/s/y", "D d/x", "D d/y"],
                &["d/s/n"],
            ),
            (
                &["b: mkdir e; echo b > e/n", "a: mv e out/e; echo a >> out/e/n; mv out/e f"],
                &["A f/n with B"],
                &[],
            ),
            // It took the place of another file there.
            (
                &["a: mv d/x out/r", "b: echo b >> out/r; mv out/r m"],
                &["D d/x", "A m with B"],
                &[],
            ),
            // Another one took its place there, and nothing says that.
            (
                &["b: mv d/x out/s", "a: mv out/r out/s; mv out/s m"],
                &["D d/x", "A m, the only copy"],
                &[],
            ),
            // b's text stays b's when a writes the file again.
            (
                &["b: echo b > out/n", "a: mv out/n n; (cat n; echo a) > t; rm n; mv t n"],
                &["A n with B"],
                &[],
            ),
            // The file that comes out is not the one that went in with the folder.
            (
                &[
                    "a: mv d out/s",
                    "b: echo b >> k; mv k out/s/g; mv out/s/g out/s/x",
                    "a: mv out/s i",
                ],
                &["D d/x", "D d/y", "A i/x with B", "A i/y"],
                &["k"], // b took it away, and nothing with its name came to `i`
            ),
            // a had removed the file before its folder went in there.
            (
                &["b: mv d e", "a: rm e/x", "b: mv e out/e; rm out/r"],
                &["D d/x with B"],
                &["d/y"],
            ),
            // Two files in there that begin alike.
            (
                &[
                    "new out/t #1 #2",
                    "a: sed -i '1i #1\\n#2' d/x; mv d/x out/s",
                    "rename out/t i",
                    "a: echo a >> i",
                ],
                &["D d/x", "A i with editor"],
                &[],
            ),
            // What is at `e` in the end is not the file that came out as `d/x`.
            (
                &["rename k out/k", "a: mv out/k d/x; mv out/r d/x", "rename d/x e"],
                &["D d/x with editor", "A e with editor, the only copy", "D k"],
                &[],
            ),
            // `h` begins like `n`, but its place in the folder is another one.
            (
                &["new d/h", "b: cp d/h d/n; echo b >> d/n", "a: mv d out/s; mv out/s/n m"],
                &["D d/x", "D d/y"],
                &["m"],
            ),
            // The user's own, like every file they move.
            (&["new e/n", "a: mv e out/e; mv out/e p", "rename p q"], &[], &[]),
            (&["new e/n", "a: mv e/n out/n", "rename e g", "a: mv out/n m"], &[], &["m"]),
            // The user moves another folder there, or removes the file there.
            (&["remove out", "new n", "rename d out", "a: mv n out/s; mv out/s m"], &[], &["m"]),
            (&["save out/s", "new n", "a: rm out/s; mv n out/s; mv out/s m"], &[], &["m"]),
            (
                &["rename k out/s", "a: mv d/x out/s", "rename out e"],
                &["D d/x", "A e/s with editor", "D k"],
                &[],
            ),
            (&["save out/s", "a: mv out/s m"], &[], &["m"]),
            // a had removed the file before the user came there again.
            (&["rename k out/k", "a: rm out/k", "new out/k"], &["D k"], &[]),
            (&["rename d out/d", "a: rm out/d/x", "remove out/d"], &["D d/x"], &[]),
            // What is there now is another file, which only its text says.
            (&["rename k out/k", "new n", "a: rm out/k; mv n out/k"], &["D k"], &[]),
            (&["rename k out/k", "a: sed -i /k1/d out/k"], &[], &[]),
            // The folder is not listed, but the file that the user saved there is
            // known.
            (&["save out/r", "a: mv out/r out/s; mv out/s m"], &["A m with editor"], &[]),
            // Nothing is hidden here, but the folder's new name is all that the
            // trace tells: it is the same as when the file itself gets one.
            (&["a: echo a >> d/x", "rename d e"], &["A e/x with editor"], &["d/x"]),
            (&["a: echo a >> d/x", "rename d e", "remove e"], &[], &["d/x"]),
            (&["a: echo a >> d/x", "rename d e", "a: rm e/x"], &["D d/x"], &[]),
            // Also when it is a new version by then.
            (
                &["b: sed 1d d/x > t; rm d/x; mv t d/x; mv d e", "a: rm -r e"],
                &["D d/x with B", "D d/y"],
                &[],
            ),
            // The file was gone before that.
            (&["a: rm d/x", "rename d e"], &["D d/x"], &[]),
            (&["a: rm d/x", "remove d"], &["D d/x"], &[]),
            // The same as when a moves it at once: a reject keeps what is the
            // user's.
            (&["new n", "a: mv n m"], &[], &["m"]),
            (&["new n", "a: mv n out/n; mv out/n m"], &[], &["m"]),
            (&["new n", "a: mv n out/n; echo a >> out/n; mv out/n m"], &["A m with editor"], &[]),
            (&["new e/n", "a: mv e out/e; mv out/e/n m"], &[], &["m"]),
            (&["save k", "a: mv k m"], &["D k with editor", "A m with editor"], &[]),
            (
                &["save k", "a: mv k out/k; mv out/k m"],
                &["D k with editor", "A m with editor"],
                &[],
            ),
            (&["b: echo b > n", "a: mv n out/n; mv out/n m"], &[], &["m"]),
        ];
        let mut ready = Vec::new();
        for story in stories {
            let w = super::ws();
            w.write(".gitignore", "out/\n");
            for rel in ["out/r", "k", "d/x", "d/y"] {
                w.write(rel, &format!("{rel}1\n{rel}2\n"));
            }
            ready.push((w, story));
        }
        // The files are older than the turns.
        tokio::time::sleep(std::time::Duration::from_millis(2_100)).await;
        let mut wrong = Vec::new();
        for (w, (steps, review, others)) in ready {
            let j = journal(&w);
            editor(&w, &j);
            let Some(a) = start(&w, &j, "opus-1", "a").await else { return };
            let Some(b) = start(&w, &j, "opus-2", "b").await else { return };
            for step in steps {
                match step.split_once(": ") {
                    Some(("a", cmd)) => a.run(&w, cmd).await,
                    Some((_, cmd)) => b.run(&w, cmd).await,
                    None => user_does(&w, step),
                }
            }
            let set = a.end(&w);
            let files: Vec<String> = set.files.iter().map(|c| in_short(c).replace(B, "B")).collect();
            let left_out: Vec<&str> = left_out(&set).into_iter().map(|(rel, _)| rel).collect();
            if files != review || left_out != others {
                wrong.push(format!("{steps:?}: {files:?}, left out {left_out:?}"));
            }
            if review.is_empty() && steps.contains(&"b: mv k out/k") {
                let theirs = b.end(&w);
                assert_eq!(in_short(file(&theirs, "k")), "D k with chat 'opus-1'", "{steps:?}");
            }
            let had = all_lines(&w);
            let rejects: Vec<_> =
                set.files.iter().map(|c| revert_file(&w.cap, c, false).unwrap()).collect();
            let has = all_lines(&w);
            let lost: Vec<_> = had.difference(&has).filter(|line| *line != "a").collect();
            if !lost.is_empty() {
                wrong.push(format!("{lost:?} lost: {steps:?}: {rejects:?}"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// Its content is not kept, so no reject brings it back.
    #[tokio::test]
    async fn a_large_file_is_told_and_never_lost() {
        type Files = &'static [&'static str];
        let stories: [(&[&str], Files, Files); 4] = [
            (
                &["rename f i", "rename g f", "a: mv i f"],
                &["D g with editor, the only copy"],
                &["D g, the only copy"],
            ),
            (
                &["rename f h", "a: echo a >> h"],
                &["A h with editor"],
                &["D f, the only copy", "A h, the only copy"],
            ),
            (&["a: mv f h"], &["D f, the only copy", "A h, the only copy"], &["D f, the only copy", "A h, the only copy"]),
            (&["a: rm f"], &["D f, the only copy"], &["D f, the only copy"]),
        ];
        for ((steps, traced, untraced), how) in
            stories.iter().flat_map(|s| ["traced", "untraced"].map(|how| (*s, how)))
        {
            let w = ws();
            for rel in ["f", "g"] {
                w.write(rel, &format!("{rel}1\n{}\n", "x".repeat(MAX_BLOB_BYTES as usize)));
            }
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            let Some((files, rejects)) = story(&w, how, steps).await else { return };
            let told = format!("{how}, {steps:?}: {rejects:?}");
            assert_eq!(files, if how == "traced" { traced } else { untraced }, "{told}");
            assert!(rejects.iter().all(|r| *r != RevertOutcome::Reverted), "{told}");
        }
    }

    /// Two files of the same size and time, as `git checkout` makes them.
    #[tokio::test]
    async fn a_file_as_large_and_as_old_as_the_one_it_replaces_is_another_file() {
        let set_time = |w: &Ws, rel: &str, at: std::time::SystemTime| {
            let file = std::fs::File::options().write(true).open(w.root.join(rel)).unwrap();
            file.set_modified(at).unwrap();
        };
        let mut ready = Vec::new();
        for how in ["traced", "untraced"] {
            let w = ws();
            let at = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
            for rel in ["f", "g", "k"] {
                w.write(rel, &format!("{rel}1\n"));
                set_time(&w, rel, at);
            }
            ready.push((w.ws, how, at));
        }
        for (w, how, at) in ready {
            let j = journal(&w);
            let Some((here, a)) = begin(&w, &j, how, &w.scope()).await else { return };
            let script = "mv f g; touch -r g t; echo k2 > k; touch -r t k; rm t";
            match how {
                "traced" => a.run(&w, script).await,
                _ => sh(&w, script),
            }
            assert_eq!(std::fs::metadata(w.root.join("k")).unwrap().modified().unwrap(), at);
            assert_eq!(rels(&a.end(&here)), ["f", "g", "k"], "{how}");
        }
    }

    /// The agent puts another file in the place of a renamed one, and that goes
    /// on: the first name has a file by then, and the last one nothing of it.
    #[tokio::test]
    async fn a_file_that_another_one_replaced_is_told_when_that_moves_on() {
        for head in ["", "#1\n"] {
            let w = ws();
            for rel in ["f", "k"] {
                w.write(rel, &format!("{head}{rel}1\n{rel}2\n"));
            }
            let j = journal(&w);
            let Some(a) = start(&w, &j, "a", "a").await else { return };
            let Some(b) = start(&w, &j, "b", "b").await else { return };
            b.run(&w, &format!("printf '{}b\\n' > i", head.replace('\n', "\\n"))).await;
            b.run(&w, "mv f e; mv k f").await;
            a.run(&w, "mv i e").await;
            b.run(&w, "mv e i").await;
            let files: Vec<String> = a.end(&w).files.iter().map(in_short).collect();
            // Without a line in common only that a had a part in `i` is known.
            let told = if head.is_empty() { "A i with chat 'b'" } else { "M f with chat 'b'" };
            assert_eq!(files, [told], "{head:?}");
        }
    }

    /// The backup that `sed -i.bak` leaves is the first file under another name.
    /// Who removes that has not removed the file, and wrote no line of it.
    #[tokio::test]
    async fn who_removes_the_backup_of_an_edit_did_not_make_the_file() {
        let w = ws();
        w.write("f", "1\n2\n3\n4\n");
        let j = journal(&w);
        let Some(a) = start(&w, &j, "a", "a").await else { return };
        let Some(b) = start(&w, &j, "b", "b").await else { return };
        let Some(c) = start(&w, &j, "c", "c").await else { return };
        a.run(&w, "sed '$a a' f > t; mv t f").await;
        b.run(&w, "sed -i.bak 4d f").await;
        c.run(&w, "sed 1d f > t; mv t f").await;
        a.run(&w, "rm f.bak").await;
        let sets = [a, b, c].map(|agent| agent.end(&w));
        for (set, (expected, left)) in sets.iter().zip([
            ("M f with chat 'b', chat 'c'", "2\n3\n"),
            ("M f with chat 'a', chat 'c'", "2\n3\n4\na\n"),
            ("M f with chat 'a', chat 'b'", "1\n2\n3\na\n"),
        ]) {
            assert_eq!(in_short(file(set, "f")), expected);
            assert_eq!(revert_file(&w.cap, file(set, "f"), false).unwrap(), RevertOutcome::Reverted);
            assert_eq!(w.read("f").unwrap(), left, "{expected}");
            w.write("f", "2\n3\na\n");
        }
    }

    /// Another file had its name by then, and the agent put it over that one.
    #[tokio::test]
    async fn a_line_that_is_deleted_before_the_file_gets_its_name_back_is_told() {
        const OLD: &str = "1\n2\n3\n";
        for (edit, new, rejected) in [
            ("2d", "1\n3\n", OLD),
            ("1,2d", "3\n", OLD),
            // Its line is where that of the other file was: refused.
            ("2s/$/a/", "1\n2a\n3\n", "1\n2a\n3\n"),
        ] {
            let w = ws();
            w.write("f", OLD);
            let j = journal(&w);
            let Some(a) = start(&w, &j, "a", "a").await else { return };
            let Some(b) = start(&w, &j, "b", "b").await else { return };
            b.run(&w, "mv f g; echo b > f").await;
            a.run(&w, &format!("sed -i '{edit}' g; mv g f")).await;
            assert_eq!(w.read("f").unwrap(), new);
            let set = a.end(&w);
            assert_eq!(rels(&set), ["f"], "{edit}: {:?}", left_out(&set));
            revert_file(&w.cap, &set.files[0], false).unwrap();
            assert_eq!(w.read("f").unwrap(), rejected, "{edit}");
        }
    }

    /// What the edit had taken out is gone with the backup.
    #[tokio::test]
    async fn who_only_removes_the_backup_of_an_edit_is_shown_what_is_gone() {
        for (edit, expected) in [("4d", &["M f with chat 'b'"][..]), ("4a b", &[])] {
            let w = ws();
            w.write("f", "1\n2\n3\n4\n");
            let j = journal(&w);
            let Some(a) = start(&w, &j, "a", "a").await else { return };
            let Some(b) = start(&w, &j, "b", "b").await else { return };
            b.run(&w, &format!("sed -i.bak '{edit}' f")).await;
            a.run(&w, "rm f.bak").await;
            let set = a.end(&w);
            assert_eq!(set.files.iter().map(in_short).collect::<Vec<_>>(), expected, "{edit}");
            assert!(set.files.iter().all(|c| c.steps.is_empty()), "no names in the diff");
        }
    }

    /// `sed -i.bak` makes a new file. Its lines are older than the turn all the
    /// same, so who deletes one of them is shown that, whatever its name is.
    #[tokio::test]
    async fn a_line_that_is_deleted_after_a_new_version_got_another_name_is_told() {
        for by_user in [true, false] {
            let w = ws();
            w.write("f", "1\n2\n3\n");
            let j = journal(&w);
            editor(&w, &j);
            let Some(a) = start(&w, &j, "a", "a").await else { return };
            let Some(b) = start(&w, &j, "b", "b").await else { return };
            b.run(&w, "sed -i.bak 2d f; rm f.bak").await;
            match by_user {
                true => user_does(&w, "rename f h"),
                false => b.run(&w, "mv f h").await,
            }
            a.run(&w, "sed -i.bak 1d h; rm h.bak").await;
            let set = a.end(&w);
            let files: Vec<String> = set.files.iter().map(in_short).collect();
            let told = if by_user { "A h with chat 'b', editor" } else { "A h with chat 'b'" };
            assert_eq!(files, [told]);
            assert_eq!(revert_file(&w.cap, &set.files[0], false).unwrap(), RevertOutcome::Reverted);
            assert_eq!(w.read("h").unwrap(), "1\n3\n");
        }
    }

    /// The same when the file is gone in the end, and it does not matter whether
    /// it got its other name before the new version or after it.
    #[tokio::test]
    async fn a_line_that_was_deleted_in_a_file_that_is_gone_is_told() {
        let again = |f: &str| format!("sed 2d {f} > t; rm {f}; mv t {f}");
        let orders = [
            [again("f"), "mv f h".into()],
            ["mv f h".into(), again("h")],
            ["mv f h".into(), "sed -i 2d h".into()],
            ["sed -i 2d f".into(), "mv f h".into()],
        ];
        for steps in orders {
            let w = ws();
            w.write("f", "1\n2\n3\n");
            let j = journal(&w);
            let Some(a) = start(&w, &j, "a", "a").await else { return };
            let Some(b) = start(&w, &j, "b", "b").await else { return };
            for step in &steps {
                b.run(&w, step).await;
            }
            a.run(&w, "sed -i 1d h").await;
            b.run(&w, "rm h").await;
            let set = a.end(&w);
            let files: Vec<String> = set.files.iter().map(in_short).collect();
            assert_eq!(files, ["D f with chat 'b'"], "{steps:?}");
            let rows = labelled_rows(&w.cap, &set.files[0]).unwrap();
            let gone = |row: &&authors::Row| row.change == authors::RowChange::Removed;
            let by: Vec<_> = rows.iter().filter(gone).map(|row| row.author.clone()).collect();
            let theirs = Some(other("chat 'b'"));
            assert_eq!(by, [Some(Author::Own), theirs.clone(), theirs], "{steps:?}");
        }
    }

    /// It holds what the file held before the turn, too: a reject that cannot
    /// bring that back under its old name does not delete it.
    #[tokio::test]
    async fn a_new_version_that_was_moved_can_be_the_only_copy() {
        const AGAIN: &str = "sed 2d f > t; rm f; mv t f";
        type Steps = &'static [(&'static str, &'static str)];
        let stories: [(Steps, &[&str]); 34] = [
            // The review brings it back.
            (&[("b", AGAIN), ("b", "mv f h"), ("a", "mv h g")], &["D f with chat 'b'", "M g"]),
            (&[("b", AGAIN), ("a", "mv f h")], &["D f with chat 'b'", "A h with chat 'b'"]),
            (&[("a", AGAIN), ("a", "mv f h")], &["D f", "A h"]),
            // It does not.
            (
                &[("a", "mv f h; sed 2d h > t; rm h; mv t h"), ("b", "mv g f")],
                &["M f with chat 'b'", "A h, the only copy"],
            ),
            (
                &[("a", AGAIN), ("a", "mv f h"), ("b", "mv g f")],
                &["M f with chat 'b'", "A h, the only copy"],
            ),
            // The review does not list where it was.
            (&[("a", "mv out/r r; sed 2d r > t; rm r; mv t r")], &["A r, the only copy"]),
            (&[("a", "mv out/r r; sed -i 2d r")], &["A r, the only copy"]),
            (&[("a", "mv out o; sed -i 2d o/r")], &["A o/r, the only copy"]),
            // Also when the agent had been at work there before.
            (&[("a", "echo a > out/n; mv out/r r; sed -i 2d r")], &["A r, the only copy"]),
            (
                &[("a", "echo a > out/n; mv out/r r; sed 2d r > t; rm r; mv t r; mv r q")],
                &["A q, the only copy"],
            ),
            (
                &[("a", "echo a > out/n; mv out/r r; sed 2d r > out/t; mv out/t r")],
                &["A r, the only copy"],
            ),
            (&[("a", "mv out/r r; sed 2d r > out/t; mv out/t r")], &["A r, the only copy"]),
            (
                &[("a", "echo a > out/n; mv out/r r; mv r out/r; sed -i 2d out/r; mv out/r r")],
                &["A r, the only copy"],
            ),
            (&[("a", "echo a > out/n; mv out/r g; sed -i 2d g")], &["M g, the only copy"]),
            (&[("a", "echo a >> 0.tmp; mv 0.tmp n; sed -i p n")], &["A n, the only copy"]),
            (
                &[("a", "echo a > out/n; mv out/r r; sed 2d r > 1.tmp; mv 1.tmp r")],
                &["A r, the only copy"],
            ),
            // By way of another such place.
            (&[("a", "mv out/r 1.tmp; mv 1.tmp r; sed -i 2d r")], &["A r, the only copy"]),
            (
                &[("a", "mkdir new; mv out/r new/r; mv new/r r; sed -i 2d r")],
                &["A r, the only copy"],
            ),
            (&[("a", "mv OUTSIDE/o r; sed -i 2d r")], &["A r, the only copy"]),
            (&[("a", "mv OUTSIDE/o g")], &["M g, the only copy"]),
            // The new version was made there, and the old one removed first.
            (
                &[("a", "mv out/r r; sed 2d r > out/t; rm r; mv out/t r")],
                &["A r, the only copy"],
            ),
            (
                &[("a", "mv OUTSIDE/o r; t=$(mktemp -p OUTSIDE); sed 2d r > $t; rm r; mv $t r; echo a >> r")],
                &["A r, the only copy"],
            ),
            // `mv` to another file system and back makes such a copy.
            (
                &[("a", "cp -p OUTSIDE/o OUTSIDE/t; rm OUTSIDE/o; mv OUTSIDE/t n")],
                &["A n, the only copy"],
            ),
            (
                &[("a", "cp -p out/r OUTSIDE/t; rm out/r; mv OUTSIDE/t n; sed -i 2d n")],
                &["A n, the only copy"],
            ),
            (
                &[("a", "mkdir -p OUTSIDE/p; cp -p out/r OUTSIDE/p; rm out/r; mv OUTSIDE/p p")],
                &["A p/r, the only copy"],
            ),
            // It came with its folder: nothing says how old it was.
            (&[("a", "mkdir -p new/p; echo a > new/p/n; mv new/p p")], &["A p/n"]),
            (
                &[("a", "mkdir -p new/p; echo a > new/p/n; mv new/p p; sed -i p p/n")],
                &["A p/n, the only copy"],
            ),
            // The agent made it there in the turn.
            (&[("a", "echo a > out/n; mv out/n n; sed -i p n")], &["A n"]),
            (&[("a", "echo a > out/n; mv out/n g")], &["M g"]),
            (&[("a", "echo a > out/n; mv out/n n; echo b >> n")], &["A n"]),
            (&[("a", "echo a > out/n; mv out/n n; sed p n > out/t; rm n; mv out/t n")], &["A n"]),
            (&[("a", "echo a > out/n; sed p g > out/t; mv out/t g")], &["M g"]),
            (&[("a", "echo a > 1.tmp; mv 1.tmp n; echo b > 2.tmp; mv 2.tmp n; sed -i p n")], &["A n"]),
            (&[("a", "t=$(mktemp -p OUTSIDE); sed 2d g > $t; mv $t g; sed -i 1d g")], &["M g"]),
        ];
        let outside = tempfile::tempdir().unwrap();
        for (steps, told) in stories {
            let w = ws();
            w.write(".gitignore", "out/\nnew/\n*.tmp\n");
            for rel in ["f", "g", "out/r", "0.tmp"] {
                w.write(rel, &format!("{rel}1\n{rel}2\n{rel}3\n"));
            }
            std::fs::write(outside.path().join("o"), "o1\no2\no3\n").unwrap();
            // They must be older than the turn by the clock of the file system.
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            let j = journal(&w);
            let Some(a) = start(&w, &j, "a", "a").await else { return };
            let Some(b) = start(&w, &j, "b", "b").await else { return };
            for (who, cmd) in steps {
                let cmd = cmd.replace("OUTSIDE", outside.path().to_str().unwrap());
                if *who == "a" { &a } else { &b }.run(&w, &cmd).await;
            }
            let set = a.end(&w);
            let files: Vec<String> = set.files.iter().map(in_short).collect();
            assert_eq!(files, told, "{steps:?}");
            for c in &set.files {
                revert_file(&w.cap, c, false).unwrap();
            }
            let o = std::fs::read_to_string(outside.path().join("o")).unwrap_or_default();
            for line in ["f1", "f3", "out/r1", "out/r3", "o1", "o3"] {
                assert!(all_lines(&w).contains(line) || o.contains(line), "{line} is lost: {steps:?}");
            }
        }
    }

    /// `mv` cannot rename a file on another file system: it copies the file and
    /// removes it there. A reject must not delete that copy.
    /// `OTHER_FS=<folder> cargo test .. a_file_from_another_file_system -- --ignored`
    #[tokio::test]
    #[ignore = "needs OTHER_FS, a folder on another file system than the temp folder"]
    async fn a_file_from_another_file_system_can_be_the_only_copy() {
        let other = std::env::var("OTHER_FS").expect("OTHER_FS is not set");
        for (cmd, told, is_kept) in [
            ("mv OTHER/o n", "A n, the only copy", true),
            ("mv OTHER/o n; sed -i 2d n", "A n, the only copy", true),
            ("mv OTHER/o n; mv n m; echo x >> m", "A m, the only copy", true),
            ("mv OTHER/o k", "M k, the only copy", true),
            ("mv OTHER/d d", "A d/o, the only copy", true),
            ("mv OTHER/d d; sed -i 2d d/o", "A d/o, the only copy", true),
            ("python3 -c \"import shutil; shutil.move('OTHER/o', 'n')\"", "A n, the only copy", true),
            // By way of a third place, where it is a copy already.
            ("mv OTHER/o HERE/t; mv HERE/t n", "A n, the only copy", true),
            ("mv OTHER/o HERE/t; mv HERE/t n; sed -i 2d n", "A n, the only copy", true),
            ("mv OTHER/d HERE/d; mv HERE/d d", "A d/o, the only copy", true),
            ("mv OTHER/o n; mv n HERE/n; mv HERE/n m", "A m, the only copy", true),
            ("mv OTHER/o HERE/o; mv HERE/o OTHER/t; mv OTHER/t n", "A n, the only copy", true),
            // It is still there, or was made in the turn.
            ("cp OTHER/o n", "A n", false),
            ("mv OTHER/o OTHER/q; mv OTHER/q OTHER/o; cp OTHER/o n; echo x > n", "A n", false),
            ("sed 2d k > OTHER/t; mv OTHER/t k; sed -i 1d k", "M k", false),
        ] {
            let w = ws();
            w.write("k", "k1\nk2\nk3\n");
            let there = tempfile::tempdir_in(&other).unwrap();
            std::fs::create_dir(there.path().join("d")).unwrap();
            for rel in ["o", "d/o"] {
                std::fs::write(there.path().join(rel), "o1\no2\no3\n").unwrap();
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            let j = journal(&w);
            let Some(a) = start(&w, &j, "a", "a").await else { return };
            let here = tempfile::tempdir().unwrap();
            let cmd = cmd.replace("HERE", here.path().to_str().unwrap());
            a.run(&w, &cmd.replace("OTHER", there.path().to_str().unwrap())).await;
            let set = a.end(&w);
            assert_eq!(set.files.iter().map(in_short).collect::<Vec<_>>(), [told], "{cmd}");
            revert_file(&w.cap, &set.files[0], false).unwrap();
            assert_eq!(all_lines(&w).contains("o1"), is_kept, "{cmd}");
            assert!(is_kept || all_lines(&w).contains("k2"), "{cmd}");
        }
    }

    /// A removed file is also told when another agent uses its old name.
    #[tokio::test]
    async fn a_removed_file_is_told_when_another_agent_uses_its_old_name() {
        for order in [["a", "b"], ["b", "a"]] {
            let w = ws();
            w.write("f", "1\n2\n");
            let j = journal(&w);
            editor(&w, &j);
            let Some(a) = start(&w, &j, "a", "a").await else { return };
            let Some(b) = start(&w, &j, "b", "b").await else { return };
            user_does(&w, "rename f h");
            for who in order {
                match who {
                    "a" => a.run(&w, "rm h").await,
                    _ => b.run(&w, "echo b > f").await,
                }
            }
            for (agent, with) in [(a, "b"), (b, "a")] {
                let set = agent.end(&w);
                let files: Vec<String> = set.files.iter().map(in_short).collect();
                assert_eq!(files, [format!("M f with chat '{with}'")], "{order:?}: {set:?}");
                let gone: Vec<Author> = labelled_rows(&w.cap, &set.files[0])
                    .unwrap()
                    .into_iter()
                    .filter(|row| row.change == authors::RowChange::Removed)
                    .filter_map(|row| row.author)
                    .collect();
                let by_a = if with == "b" { Author::Own } else { other("chat 'a'") };
                assert_eq!(gone, [by_a.clone(), by_a], "{order:?}: {set:?}");
            }
        }
    }

    /// Which of two lines came first is not known, whoever wrote the second
    /// one again since then.
    #[tokio::test]
    async fn a_line_in_the_place_of_a_removed_one_blocks_the_reject() {
        for again in [&[][..], &["s/20/30/"], &["s/20/30/", "s/30/40/"]] {
            let w = ws();
            w.write("f", "a\nx = 10\nb\nc\n");
            let j = journal(&w);
            let Some(a) = start(&w, &j, "a", "a").await else { return };
            let Some(b) = start(&w, &j, "b", "b").await else { return };
            let Some(c) = start(&w, &j, "c", "c").await else { return };
            a.run(&w, "sed -i /x/d f").await;
            b.run(&w, "sed -i '1a x = 20' f").await;
            for (who, sed) in [&c, &b].into_iter().zip(again) {
                who.run(&w, &format!("sed -i '{sed}' f")).await;
            }
            let there = w.read("f");
            let a = a.end(&w);
            let outcome = revert_file(&w.cap, file(&a, "f"), false).unwrap();
            let RevertOutcome::Entangled(entangled) = outcome else { panic!("{again:?}: {outcome:?}") };
            assert_eq!(entangled.lines, ["x = 10"], "{again:?}");
            assert_eq!(w.read("f"), there, "{again:?}");
        }
    }

    #[tokio::test]
    async fn a_file_moved_away_and_back_is_no_change_of_the_mover() {
        let w = ws();
        w.write("d/f.txt", "1\n2\n");
        let j = journal(&w);
        let Some(a) = start(&w, &j, "opus-1", "a").await else { return };
        let Some(b) = start(&w, &j, "opus-2", "b").await else { return };
        a.run(&w, "sed -i 's/^1$/1a/' d/f.txt").await;
        b.run(&w, "mv d/f.txt g.txt; mv g.txt d/f.txt; mv d e; mv e d").await;
        let a = a.end(&w);
        assert_eq!(rels(&a), ["d/f.txt"]);
        assert!(left_out(&b.end(&w)).contains(&("d/f.txt", "chat 'opus-1'")));
    }

    /// Many programs write a new file and rename it to the name of the old one.
    /// When the name is free by then, the other agent's lines are still in it.
    #[tokio::test]
    async fn a_file_put_in_place_of_the_old_one_keeps_the_other_agents_lines() {
        let nine = |first: &str, last: &str| format!("{first}\n2\n3\n4\n5\n6\n7\n8\n{last}\n");
        let patch = "--- f.txt\n+++ f.txt\n@@ -1,3 +1,3 @@\n-1\n+1a\n 2\n 3\n";
        let mut scripts = vec![
            "sed -i.bak 's/^1$/1a/' f.txt; rm f.txt.bak",
            "sed -i.bak 's/^1$/1a/' f.txt",
            "sed 's/^1$/1a/' f.txt > t; rm f.txt; mv t f.txt",
            "sed 's/^1$/1a/' f.txt > t; mkdir d; mv t d/t; rm f.txt; mv d/t f.txt",
            "mv f.txt old; sed 's/^1$/1a/' old > t; mv t f.txt; rm old",
        ];
        if std::process::Command::new("patch").arg("--version").output().is_ok() {
            scripts.push("patch -b -s f.txt p; rm p");
        }
        for script in scripts {
            let w = ws();
            w.write("f.txt", &nine("1", "9"));
            w.write("p", patch);
            let j = journal(&w);
            let Some(a) = start(&w, &j, "opus-1", "a").await else { return };
            let Some(b) = start(&w, &j, "opus-2", "b").await else { return };
            b.run(&w, "sed -i 's/^9$/9b/' f.txt").await;
            a.run(&w, script).await;
            let (a, b) = (a.end(&w), b.end(&w));

            let (first, both) = (nine("1", "9b"), nine("1a", "9b"));
            assert_eq!(w.read("f.txt"), Some(both.clone()), "{script}");
            assert_eq!(
                steps(&w, file(&a, "f.txt")),
                [(other("chat 'opus-2'"), first.clone()), (Author::Own, both.clone())],
                "{script}"
            );
            assert_eq!(
                steps(&w, file(&b, "f.txt")),
                [(Author::Own, first.clone()), (other("chat 'opus-1'"), both)],
                "{script}"
            );
            assert_eq!(
                revert_file(&w.cap, file(&a, "f.txt"), false).unwrap(),
                RevertOutcome::Reverted,
                "{script}"
            );
            assert_eq!(w.read("f.txt"), Some(first), "{script}");
        }
    }

    /// Both a file that the turn moves to a name and what had the name before
    /// have a past.
    #[tokio::test]
    async fn a_moved_file_takes_the_place_of_one_that_was_changed() {
        let w = ws();
        w.write("f.txt", "1\n2\n");
        w.write("g.txt", "7\n8\n");
        let j = journal(&w);
        let Some(a) = start(&w, &j, "opus-1", "a").await else { return };
        let Some(b) = start(&w, &j, "opus-2", "b").await else { return };
        let Some(c) = start(&w, &j, "opus-3", "c").await else { return };
        b.run(&w, "echo 3b >> f.txt").await;
        c.run(&w, "echo 9c >> g.txt").await;
        a.run(&w, "rm f.txt; mv g.txt f.txt").await;
        // Back and forth, which changes nothing.
        b.run(&w, "for i in $(seq 40); do mv f.txt x; mv x f.txt; done").await;
        let (a, b, c) = (a.end(&w), b.end(&w), c.end(&w));
        assert_eq!(rels(&a), ["f.txt", "g.txt"]);
        assert_eq!(
            steps(&w, file(&a, "f.txt")),
            [
                (other("chat 'opus-2'"), "1\n2\n3b\n".to_string()),
                (Author::Own, "7\n8\n".to_string()),
                (other("chat 'opus-3'"), "7\n8\n9c\n".to_string()),
            ]
        );
        assert!(left_out(&b).contains(&("f.txt", "chat 'opus-3'")), "all of it was replaced");
        assert!(rels(&c).contains(&"f.txt"));
    }

    /// A folder that a file goes into or that takes an empty folder's place is
    /// no folder that anyone replaced.
    #[tokio::test]
    async fn moves_into_and_onto_folders_leave_the_files_in_them_alone() {
        let w = ws();
        w.write("f.txt", "1\n");
        w.write("d/x.txt", "1\n");
        w.write("d/vim.txt", "1\n");
        w.write("s/y.txt", "1\n2\n");
        let j = journal(&w);
        let Some(a) = start(&w, &j, "opus-1", "a").await else { return };
        let Some(b) = start(&w, &j, "opus-2", "b").await else { return };
        b.run(&w, "echo 2b >> d/x.txt; echo 3b >> s/y.txt").await;
        w.write("d/vim.txt", "vim\n");
        a.run(&w, "mv f.txt d; mkdir e; mv -T s e; sed -i 's/^1$/1a/' e/y.txt").await;
        let (a, b) = (a.end(&w), b.end(&w));
        let chat_b = "chat 'opus-2'";
        assert_eq!(rels(&a), ["d/f.txt", "e/y.txt", "f.txt", "s/y.txt"]);
        assert_eq!(left_out(&a), [("d/vim.txt", OUTSIDE), ("d/x.txt", chat_b)]);
        assert!(file(&b, "d/x.txt").shared_with.is_empty());

        // The moved file has the other's line, also after a reject.
        assert_eq!(
            steps(&w, file(&a, "e/y.txt"))[1..],
            [(other(chat_b), "1\n2\n3b\n".into()), (Author::Own, "1a\n2\n3b\n".into())]
        );
        let outcome = revert_file(&w.cap, file(&a, "e/y.txt"), true).unwrap();
        assert!(matches!(outcome, RevertOutcome::Entangled(_)), "{outcome:?}");
        assert_eq!(w.read("e/y.txt").as_deref(), Some("1a\n2\n3b\n"));
    }

    /// Several names a new file has had can have an earlier text.
    #[tokio::test]
    async fn a_new_file_goes_on_from_the_text_it_was_made_of() {
        let w = ws();
        for name in ["f.txt", "g.txt"] {
            w.write(name, "1\n2\n3\n");
        }
        commit(&w, "f.txt");
        let j = journal(&w);
        let Some(a) = start(&w, &j, "opus-1", "a").await else { return };
        let Some(b) = start(&w, &j, "opus-2", "b").await else { return };
        let Some(c) = start(&w, &j, "opus-3", "c").await else { return };
        // The backup is what the stash brought back, not the older backup.
        b.run(&w, "sed -i.bak 's/^2$/2b/' f.txt; rm f.txt.bak").await;
        c.run(&w, &format!("{GIT} git stash -q && git stash pop -q")).await;
        a.run(&w, "sed -i.bak 's/^1$/1a/' f.txt").await;
        // The first `t` went on as `g.txt`, whose past is longer.
        a.run(&w, "mv g.txt t; sed 's/^1$/1a/' t > g.txt; rm t").await;
        c.run(&w, "sed 's/^3$/3c/' g.txt > t; mv t g.txt; ln g.txt t; rm g.txt; mv t g.txt").await;
        // This one has nothing to do with the file that had the name before.
        b.run(&w, "echo b > t; rm t").await;
        a.run(&w, "echo a > t; mv t new.txt").await;
        let a = a.end(&w);

        let of = |rel: &str, line: &str| {
            let rows = labelled_rows(&w.cap, file(&a, rel)).unwrap();
            rows.into_iter().find(|r| r.text == line).unwrap().author.unwrap()
        };
        assert_eq!(of("f.txt.bak", "2b"), other("chat 'opus-2'"));
        assert_eq!(of("f.txt", "2b"), other("chat 'opus-2'"));
        assert_eq!(of("g.txt", "1a"), Author::Own);
        assert_eq!(of("g.txt", "3c"), other("chat 'opus-3'"));
        assert!(file(&a, "new.txt").shared_with.is_empty());
    }

    #[tokio::test]
    async fn a_file_renamed_outside_is_known_by_what_the_agent_left() {
        let w = ws();
        w.write("f.txt", "1\n2\n");
        let j = journal(&w);
        let Some(a) = start(&w, &j, "opus-1", "a").await else { return };
        let Some(b) = start(&w, &j, "opus-2", "b").await else { return };
        a.writer.record_before(&w.root.join("f.txt"));
        w.write("f.txt", "1a\n2\n");
        a.writer.record(&FileWrite::unknown(w.root.join("f.txt")));
        std::fs::rename(w.root.join("f.txt"), w.root.join("g.txt")).unwrap();
        w.write("other.txt", "vim\n");
        let (a, b) = (a.end(&w), b.end(&w));
        assert_eq!(rels(&a), ["f.txt", "g.txt"]);
        assert_eq!(left_out(&a), [("other.txt", OUTSIDE)]);
        assert!(left_out(&b).contains(&("g.txt", "chat 'opus-1'")), "{b:?}");
    }

    #[tokio::test]
    async fn the_note_names_who_changed_the_file() {
        let w = ws();
        w.write("f.txt", "1\n");
        let j = journal(&w);
        let Some(a) = start(&w, &j, "opus-1", "a").await else { return };
        let Some(b) = start(&w, &j, "opus-2", "b").await else { return };
        let Some(c) = start(&w, &j, "opus-3", "c").await else { return };
        b.run(&w, "echo 2 >> f.txt").await;
        c.run(&w, ": >> f.txt").await;
        assert_eq!(left_out(&a.end(&w)), [("f.txt", "chat 'opus-2'")]);
    }

    #[tokio::test]
    async fn a_folder_moved_onto_the_settings_is_seen() {
        let mut w = ws();
        w.cap = TurnCapture::with_dir(w._dir.path().join("turns"));
        let j = journal(&w);
        let Some(a) = start(&w, &j, "opus-1", "a").await else { return };
        let Some(b) = start(&w, &j, "opus-2", "b").await else { return };
        a.run(&w, "mkdir n; echo '{}' > n/settings.json; mv n .gaviero").await;
        assert_eq!(rels(&a.end(&w)), [".gaviero/settings.json"]);
        assert_eq!(left_out(&b.end(&w)), [(".gaviero/settings.json", "chat 'opus-1'")]);
    }

    #[tokio::test]
    async fn a_folder_replaced_by_a_link_is_the_agents_own() {
        let w = ws();
        w.write("old/x.txt", "x\n");
        w.write("new/x.txt", "x\n");
        let j = journal(&w);
        let Some(a) = start(&w, &j, "opus-1", "a").await else { return };
        a.run(&w, "rm -r old; ln -s new old").await;
        let a = a.end(&w);
        assert_eq!(kinds(&a), [("old/x.txt".into(), ChangeKind::Deleted)]);
        assert!(a.left_out.is_empty() && a.files[0].shared_with.is_empty(), "{a:?}");
    }

    #[tokio::test]
    async fn a_conversation_open_twice_is_two_agents() {
        let w = ws();
        w.write("a.txt", "1\n");
        w.write("b.txt", "1\n");
        let j = journal(&w);
        let Some(a) = start(&w, &j, "opus-1", "a").await else { return };
        let Some(b) = start(&w, &j, "opus-1", "b").await else { return };
        // The second one runs in another gaviero.
        let path = j.dir().join("b.writer.json");
        let mut info: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        info["pid"] = 1.into();
        std::fs::write(&path, info.to_string()).unwrap();
        a.run(&w, "echo a > a.txt").await;
        b.run(&w, "echo b > b.txt").await;
        let a = a.end(&w);
        assert_eq!(rels(&a), ["a.txt"]);
        assert_eq!(left_out(&a), [("b.txt", "chat 'opus-1'")]);
    }

    #[tokio::test]
    async fn a_file_the_user_saved_stays_in_the_review() {
        let w = ws();
        w.write("f.txt", "1\n2\n3\n");
        w.write("user.txt", "v1\n");
        let j = journal(&w);
        editor(&w, &j);
        let Some(a) = start(&w, &j, "opus-1", "a").await else { return };
        a.run(&w, "sed -i 's/^1$/1a/' f.txt").await;
        save_in_editor(&w, "f.txt", "1a\n2\n3 user\n");
        save_in_editor(&w, "user.txt", "v2\n");
        let a = a.end(&w);
        assert_eq!(rels(&a), ["f.txt"]);
        assert_eq!(file(&a, "f.txt").shared_with, ["editor"]);
        assert_eq!(
            steps(&w, file(&a, "f.txt")),
            [(Author::Own, "1a\n2\n3\n".into()), (other("editor"), "1a\n2\n3 user\n".into())]
        );
        assert!(a.left_out.is_empty(), "the user knows what they saved: {:?}", a.left_out);
    }

    #[tokio::test]
    async fn a_process_left_by_the_last_turn_is_the_agents_own() {
        let w = ws();
        let j = journal(&w);
        let go = w._dir.path().join("go");
        let Some(first) = start(&w, &j, "opus-1", "a1").await else { return };
        let script = format!(
            "setsid bash -c 'until [ -e {} ]; do sleep 0.05; done; echo late > late.txt' \
             </dev/null >/dev/null 2>&1 &",
            go.display()
        );
        first.run(&w, &script).await;
        assert!(first.end(&w).files.is_empty());
        tick();
        let Some(next) = start(&w, &j, "opus-1", "a2").await else { return };
        let Some(b) = start(&w, &j, "opus-2", "b").await else { return };
        std::fs::write(&go, "").unwrap();
        for _ in 0..200 {
            if w.read("late.txt").as_deref() == Some("late\n") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let next = next.end(&w);
        let b = b.end(&w);
        assert_eq!(kinds(&next), [("late.txt".into(), ChangeKind::Added)]);
        assert!(file(&next, "late.txt").shared_with.is_empty());
        assert!(b.files.is_empty());
        assert_eq!(left_out(&b), [("late.txt", "a process chat 'opus-1' left running")]);
    }

    #[tokio::test]
    async fn a_nested_gaviero_run_is_the_agents_own() {
        let w = ws();
        let j = journal(&w);
        let Some(a) = start(&w, &j, "opus-1", "a1").await else { return };
        let Some(b) = start(&w, &j, "opus-2", "b").await else { return };
        // A `gaviero-cli` the agent runs registers its writers with the
        // agent's as their parent, which it finds in its environment.
        let nested = |id: &str, parent: &str| {
            let label = format!("gaviero-cli 'x' · {id}");
            let writer = j.register(id, WriterKind::SwarmAgent, &label, w.scope().roots).unwrap();
            let path = j.dir().join(format!("{id}.writer.json"));
            let mut info: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            info["parent"] = parent.into();
            std::fs::write(&path, info.to_string()).unwrap();
            assert!(writer.start_tracing_in_thread(&w.scope()));
            writer
        };
        let outer = nested("run", "a1");
        let inner = nested("unit", "run");
        run(&w, &outer, "echo 1 > one.txt").await;
        run(&w, &inner, "echo 2 > two.txt").await;
        let a = a.end(&w);
        let b = b.end(&w);
        assert_eq!(rels(&a), ["one.txt", "two.txt"]);
        assert!(a.files.iter().all(|c| c.shared_with.is_empty()));
        assert!(b.files.is_empty());
        assert_eq!(
            left_out(&b),
            [("one.txt", "chat 'opus-1'"), ("two.txt", "chat 'opus-1'")]
        );

        // It goes on after the turn that started it.
        tick();
        let Some(next) = start(&w, &j, "opus-1", "a2").await else { return };
        let Some(b) = start(&w, &j, "opus-2", "b2").await else { return };
        run(&w, &inner, "echo 3 > three.txt").await;
        assert_eq!(rels(&next.end(&w)), ["three.txt"]);
        assert_eq!(
            left_out(&b.end(&w)),
            [("three.txt", "a process chat 'opus-1' left running")]
        );
    }

    #[tokio::test]
    async fn reject_of_a_shared_file_keeps_the_other_agents_lines() {
        let w = ws();
        let before = "1\n2\n3\n4\n5\n6\n";
        w.write("f.txt", before);
        std::process::Command::new("chmod").arg("755").arg(w.root.join("f.txt")).status().unwrap();
        let j = journal(&w);
        let Some(a) = start(&w, &j, "opus-1", "a").await else { return };
        let Some(b) = start(&w, &j, "opus-2", "b").await else { return };
        a.run(&w, "sed -i 's/^1$/1a/' f.txt").await;
        b.run(&w, "sed -i 's/^6$/6b/' f.txt; echo b > made.txt").await;
        a.run(&w, "sed -i '/^3$/d' f.txt; echo a >> made.txt").await;
        let a = a.end(&w);
        let b = b.end(&w);

        use authors::RowChange::*;
        let rows: Vec<_> = labelled_rows(&w.cap, file(&a, "f.txt"))
            .unwrap()
            .into_iter()
            .map(|r| (r.change, r.text, r.author))
            .collect();
        let row = |change, text: &str, author| (change, text.to_string(), author);
        let chat_b = || Some(other("chat 'opus-2'"));
        assert_eq!(
            rows,
            [
                row(Removed, "1", Some(Author::Own)),
                row(Added, "1a", Some(Author::Own)),
                row(Context, "2", None),
                row(Removed, "3", Some(Author::Own)),
                row(Context, "4", None),
                row(Context, "5", None),
                row(Removed, "6", chat_b()),
                row(Added, "6b", chat_b()),
            ]
        );

        // `force` would lose the other's lines, so it changes nothing.
        assert_eq!(revert_file(&w.cap, file(&a, "f.txt"), true).unwrap(), RevertOutcome::Reverted);
        assert_eq!(w.read("f.txt").as_deref(), Some("1\n2\n3\n4\n5\n6b\n"));
        assert_eq!(mode_of(&w.root.join("f.txt")) & 0o777, 0o755);
        assert_eq!(
            revert_file(&w.cap, file(&a, "made.txt"), false).unwrap(),
            RevertOutcome::Reverted
        );
        assert_eq!(w.read("made.txt").as_deref(), Some("b\n"));

        // The other's review comes after that, and takes its own lines back.
        assert_eq!(revert_file(&w.cap, file(&b, "f.txt"), false).unwrap(), RevertOutcome::Reverted);
        assert_eq!(w.read("f.txt").as_deref(), Some(before));
    }

    #[tokio::test]
    async fn a_shared_file_comes_back_where_only_empty_folders_are() {
        let w = ws();
        w.write("f", "1\n2\n3\n");
        w.write("g", "g\n");
        w.write("e/h", "h\n");
        let j = journal(&w);
        editor(&w, &j);
        let Some(a) = start(&w, &j, "opus-1", "a").await else { return };
        save_in_editor(&w, "f", "2\n3\n");
        a.run(&w, "mv f g; mv e f").await;
        let set = a.end(&w);
        assert_eq!(file(&set, "f").shared_with, ["editor"]);
        assert!(revert_file(&w.cap, file(&set, "f"), false).is_err());
        assert!(w.root.join("f/h").is_file());
        for rel in ["f/h", "f", "g", "e/h"] {
            let outcome = revert_file(&w.cap, file(&set, rel), false).unwrap();
            assert_eq!(outcome, RevertOutcome::Reverted, "{rel}");
        }
        let after = ["f", "g", "e/h"].map(|rel| w.read(rel).unwrap());
        assert_eq!(after, ["2\n3\n", "g\n", "h\n"]);
    }

    #[tokio::test]
    async fn reject_is_refused_when_both_changed_a_line() {
        let w = ws();
        w.write("f.txt", "1\n2\n3\n");
        let j = journal(&w);
        let Some(a) = start(&w, &j, "opus-1", "a").await else { return };
        let Some(b) = start(&w, &j, "opus-2", "b").await else { return };
        a.run(&w, "sed -i 's/^1$/1a/; s/^3$/3a/' f.txt").await;
        b.run(&w, "sed -i 's/^3a$/3b/' f.txt").await;
        let (a, b) = (a.end(&w), b.end(&w));
        for (set, with) in [(&a, "chat 'opus-2'"), (&b, "chat 'opus-1'")] {
            let outcome = revert_file(&w.cap, file(set, "f.txt"), true).unwrap();
            let RevertOutcome::Entangled(entangled) = outcome else { panic!("{outcome:?}") };
            assert_eq!(entangled.to_string(), format!("{with} changed the same lines: \"3a\""));
        }
        assert_eq!(w.read("f.txt").as_deref(), Some("1a\n2\n3b\n"));
    }

    #[tokio::test]
    async fn a_sensitive_file_is_still_restored_whole() {
        let w = ws();
        w.write(".env", "KEY=old\n");
        let j = journal(&w);
        let Some(a) = start(&w, &j, "opus-1", "a").await else { return };
        let Some(b) = start(&w, &j, "opus-2", "b").await else { return };
        a.run(&w, "echo A=1 >> .env").await;
        b.run(&w, "echo B=1 >> .env").await;
        let mut a = a.end(&w);
        b.end(&w);
        assert_eq!(file(&a, ".env").shared_with, ["chat 'opus-2'"]);
        w.cap.auto_revert_sensitive(&mut a);
        assert!(a.files.is_empty());
        assert_eq!(a.auto_reverted, [".env"]);
        assert_eq!(w.read(".env").as_deref(), Some("KEY=old\n"));
    }

    /// Its agent wrote it, whoever undid that and put it back.
    #[tokio::test]
    async fn a_change_that_was_undone_and_put_back_is_of_who_made_it() {
        let w = ws();
        w.write("f.txt", "1\n2\n3\n");
        let j = journal(&w);
        editor(&w, &j);
        let Some(b) = start(&w, &j, "opus-2", "b").await else { return };
        b.run(&w, "sed -i 's/^1$/1b/' f.txt").await;
        let Some(a) = start(&w, &j, "opus-1", "a").await else { return };
        a.run(&w, "sed -i 's/^1b$/1/' f.txt").await;
        let a = a.end(&w);
        assert_eq!(rels(&a), ["f.txt"]);
        let outcome = revert_file(&w.cap, file(&a, "f.txt"), false).unwrap();
        assert_eq!(outcome, RevertOutcome::Reverted);
        assert_eq!(w.read("f.txt").as_deref(), Some("1b\n2\n3\n"));

        let b = b.end(&w);
        assert_eq!(rels(&b), ["f.txt"]);
        assert!(file(&b, "f.txt").shared_with.is_empty(), "{b:?}");
        assert!(b.left_out.is_empty(), "{b:?}");
        revert_file(&w.cap, file(&b, "f.txt"), false).unwrap();
        assert_eq!(w.read("f.txt").as_deref(), Some("1\n2\n3\n"));
    }

    /// When its author's review came while it was not in the file, only the
    /// one who brought it back can be shown it. And when it was in the file
    /// before its author began, only the one who had made it before that.
    #[tokio::test]
    async fn a_change_brought_back_after_its_author_ended_is_shown() {
        const TO_1B: &str = "sed -i 's/^1$/1b/' f.txt";
        const FROM_1B: &str = "sed -i s/1b/1/ f.txt";
        const IN_H: &str = "sed -i 's/^1$/1b/' h.txt";
        const BEGINS: &str = "begins";
        let (stash, pop) = (&*format!("{GIT} git stash -q"), &*format!("{GIT} git stash pop -q"));
        // Who does what; an empty command ends the turn. At the end the turn
        // of "a" ends, and then those that are still running.
        let shown: [&[(&str, &str)]; 20] = [
            // Here "b" shows the file under its new name as its own.
            &[("a", TO_1B), ("b", BEGINS), ("a", FROM_1B), ("b", TO_1B), ("b", "mv f.txt h.txt")],
            // The file has got another name since then.
            &[("a", TO_1B), ("b", BEGINS), ("a", FROM_1B), ("c", "mv f.txt h.txt"), ("b", IN_H)],
            &[("a", TO_1B), ("b", BEGINS), ("c", "mv f.txt h.txt"), ("a", "sed -i s/1b/1/ h.txt"), ("b", IN_H)],
            &[("a", TO_1B), ("c", "mv f.txt h.txt"), ("b", BEGINS), ("a", "sed -i s/1b/1/ h.txt"), ("b", IN_H)],
            // What "b" does is no change to what it found.
            &[("a", TO_1B), ("b", BEGINS), ("a", "sed -i s/1b/1/ f.txt"), ("b", TO_1B)],
            &[("a", TO_1B), ("b", BEGINS), ("a", "sed -i s/1b/1/ f.txt"), ("b", TO_1B), ("b", "")],
            &[("a", TO_1B), ("b", BEGINS), ("a", stash), ("b", "sed -i 's/^1$/1b/; s/5/5b/' f.txt")],
            &[("a", "rm f.txt"), ("b", BEGINS), ("a", "git checkout -q f.txt"), ("b", "rm f.txt")],
            &[("b", TO_1B), ("a", stash), ("b", ""), ("a", pop)],
            &[("b", TO_1B), ("c", "sed -i 1d f.txt"), ("c", ""), ("b", ""), ("a", "sed -i 1i1b f.txt")],
            &[("b", TO_1B), ("c", "sed -i s/1b/1c/ f.txt"), ("c", ""), ("b", ""), ("a", "sed -i s/1c/1b/ f.txt")],
            &[("b", TO_1B), ("a", "sed -i s/1b/1/ f.txt"), ("b", ""), ("a", TO_1B)],
            &[("b", TO_1B), ("a", "sed -i s/1b/1c/ f.txt"), ("b", ""), ("a", "sed -i s/1c/1b/ f.txt")],
            &[("b", TO_1B), ("c", "sed -i s/1b/1/ f.txt"), ("c", ""), ("b", ""), ("a", TO_1B)],
            // Lines taken out, a file removed and one that was made.
            &[("b", "sed -i 2,3d f.txt"), ("a", stash), ("b", ""), ("a", pop)],
            &[("b", "rm f.txt"), ("a", "git checkout -q f.txt"), ("b", ""), ("a", "rm f.txt")],
            &[("b", "echo 1b > new.txt"), ("a", "mv new.txt ../t"), ("b", ""), ("a", "cp ../t new.txt")],
            &[("b", "echo 1b > new.txt"), ("a", "cp new.txt ../t; rm new.txt"), ("b", ""), ("a", "cp ../t new.txt")],
            &[("b", "echo 1b > new.txt"), ("a", "mv new.txt ../t"), ("b", ""), ("a", "mv ../t new.txt")],
            &[("b", TO_1B), ("a", "mv f.txt ../t"), ("b", ""), ("a", "mv ../t f.txt")],
        ];
        // It was in the file when the review of its author came, or that is
        // still to come, or it is not there now.
        let not_shown: [&[(&str, &str)]; 7] = [
            &[("a", TO_1B), ("a", "sed -i s/1b/1/ f.txt"), ("b", BEGINS), ("b", TO_1B)],
            &[("a", "echo } >> f.txt"), ("b", BEGINS), ("a", "sed -i '/}/d' f.txt"), ("b", "echo b } | xargs -n1 >> f.txt")],
            &[("b", TO_1B), ("b", ""), ("a", stash), ("a", pop)],
            &[("b", TO_1B), ("a", stash), ("a", pop)],
            &[("b", TO_1B), ("a", stash), ("a", pop), ("b", "")],
            &[("b", TO_1B), ("c", "sed -i s/5/5c/ f.txt"), ("b", ""), ("a", "sed -i s/5c/5/ f.txt")],
            &[("b", TO_1B), ("a", stash), ("b", "echo 6 >> f.txt"), ("b", "")],
        ];
        let all = shown.iter().map(|s| (*s, true)).chain(not_shown.iter().map(|s| (*s, false)));
        for (steps, is_shown) in all {
            let w = ws();
            w.write("f.txt", "1\n2\n3\n4\n5\n");
            commit(&w, "f.txt");
            let j = journal(&w);
            let mut agents = BTreeMap::new();
            for name in ["a", "b", "c"] {
                if !steps.contains(&(name, BEGINS)) {
                    let Some(agent) = start(&w, &j, name, name).await else { return };
                    agents.insert(name, agent);
                }
            }
            let mut seen = Vec::new();
            for (who, cmd) in steps {
                if cmd.is_empty() {
                    seen.push(agents.remove(who).unwrap().end(&w));
                } else if *cmd == BEGINS {
                    let Some(agent) = start(&w, &j, who, who).await else { return };
                    agents.insert(who, agent);
                } else {
                    agents[who].run(&w, cmd).await;
                }
            }
            let a = agents.remove("a").unwrap().end(&w);
            let told = format!("{steps:?}: {a:?}");
            assert_eq!(!a.files.is_empty(), is_shown, "{told}");
            if steps.contains(&("b", "mv f.txt h.txt")) {
                assert_eq!(rels(&a), ["f.txt"], "{told}");
            }
            // The file that it made again and removed again is all its own.
            if let Some(c) = a.files.iter().find(|c| c.kind != ChangeKind::Deleted) {
                assert!(c.shared_with.contains(&"chat 'b'".to_string()), "{told}");
                assert!(c.steps.is_empty(), "nothing in it is the agent's own: {told}");
                let outcome = revert_file(&w.cap, c, true).unwrap();
                assert!(matches!(outcome, RevertOutcome::Entangled(_)), "{told}");
            }
            // Each line that came or went is in one of the reviews.
            seen.push(a);
            seen.extend(agents.into_values().map(|agent| agent.end(&w)));
            for (rel, before) in [("f.txt", "1\n2\n3\n4\n5\n"), ("new.txt", ""), ("h.txt", "")] {
                let now = w.read(rel).unwrap_or_default();
                let files = seen.iter().flat_map(|set| set.files.iter().filter(|c| c.rel == rel));
                let shown: Vec<String> = files
                    .map(|c| match c.after_hash() {
                        Some(hash) => String::from_utf8(w.cap.store().get(hash).unwrap()).unwrap(),
                        None => String::new(),
                    })
                    .collect();
                for line in before.lines().chain(now.lines()) {
                    let has = |text: &str| text.lines().any(|l| l == line);
                    let told_of = shown.iter().any(|text| has(text) == has(&now));
                    assert!(has(before) == has(&now) || told_of, "{rel}, line {line}, {told}");
                }
            }
        }
    }

    /// What [`play`] does next: a number from its seed.
    struct Dice(u64);

    impl Dice {
        fn pick(&mut self, n: usize) -> usize {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 33) as usize % n
        }

        fn of<'a>(&mut self, all: &'a [String]) -> &'a str {
            &all[self.pick(all.len())]
        }
    }

    /// The files and the folders of the workspace, sorted.
    fn listed(w: &Ws) -> [Vec<String>; 2] {
        let mut found = [Vec::new(), Vec::new()];
        let mut open = vec![w.root.clone()];
        while let Some(folder) = open.pop() {
            for entry in std::fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                let rel = path.strip_prefix(&w.root).unwrap().to_str().unwrap().to_string();
                if !rel.starts_with('.') {
                    found[usize::from(path.is_dir())].push(rel);
                    if path.is_dir() {
                        open.push(path);
                    }
                }
            }
        }
        found.iter_mut().for_each(|all| all.sort());
        found
    }

    /// A command for one of the agents. `edit` is a `sed` command that changes
    /// the file `f`, and `new` a name that is free.
    fn command(dice: &mut Dice, f: &str, edit: &str, new: &str, folders: &[String]) -> String {
        let base = f.rsplit('/').next().unwrap();
        let folder = dice.of(folders);
        let other = dice.of(folders);
        match dice.pick(22) {
            0..=2 => format!("sed -i '{edit}' {f}"),
            3 => format!("rm -f {f}.bak; sed -i.bak '{edit}' {f}; rm {f}.bak"),
            4 => format!("rm -f {f}.bak; sed -i.bak '{edit}' {f}"),
            5 => format!("sed '{edit}' {f} > t; cat t > {f}; rm t"),
            6 => format!("sed '{edit}' {f} > t; mv t {f}"),
            7 => format!("sed '{edit}' {f} > t; rm {f}; mv t {f}"),
            8 => format!("sed '{edit}' {f} > ../t; mv ../t {f}"),
            9 => format!("cp {f} t; sed -i '{edit}' t; mv t {f}"),
            10 => format!("mv {f} t; sed '{edit}' t > {f}; rm t"),
            11 => format!(": >> {f}; touch {f}"),
            12 => format!("cat {f} > ../t; echo x > {f}; cat ../t > {f}"),
            13 => format!("rm {f}"),
            14 => format!("mv {f} {new}"),
            15 => format!("[ -e {folder}/{base} ] || mv {f} {folder}"),
            16 => format!("mv {folder} {new}"),
            17 => format!(
                "[ -e {other}/{} ] || [[ {other}/ == {folder}/* ]] || mv {folder} {other}",
                folder.rsplit('/').next().unwrap()
            ),
            18 => format!("mkdir {new}; mv -T {folder} {new}"),
            19 => format!("ln {f} t; rm {f}; mv t {f}"),
            20 => format!(
                "mv {folder} {new}; find {new} -maxdepth 1 -type f | head -n 1 | \
                 xargs -r sed -i '{edit}'; mv {new} {folder}"
            ),
            _ => format!("{GIT} git diff --quiet || {{ git stash -q && git stash pop -q; }}"),
        }
    }

    /// Three agents and the editor at work, one at a time. Every line is there
    /// once and starts with the first letter of who wrote it (`0` = nobody).
    /// Returns how many files were shared, and how many of those a reject
    /// could take apart; `None` when the tests themselves are being traced.
    async fn play(seed: u64) -> Option<(usize, usize)> {
        let mut dice = Dice(seed);
        let w = super::ws();
        for name in ["f", "g", "d/f", "d/g", "e/h"] {
            w.write(name, &(1..=5).map(|n| format!("0-{name}-{n}\n")).collect::<String>());
        }
        commit(&w, ".");
        let j = journal(&w);
        editor(&w, &j);
        let names = ["a", "b", "c"];
        let mut agents = Vec::new();
        for name in names {
            agents.push(start(&w, &j, name, name).await?);
        }

        let mut story = format!("seed {seed}\n");
        for n in 0..12 {
            let [files, folders] = listed(&w);
            if files.is_empty() || folders.is_empty() {
                break;
            }
            let who = dice.pick(7) % 4;
            let f = dice.of(&files);
            let mut lines: Vec<String> = w.read(f).unwrap().lines().map(str::to_string).collect();
            let at = dice.pick(lines.len() + 1);
            let line = format!("{}-{n}", ["a", "b", "c", "editor"][who]);
            if who == 3 {
                story += &format!("editor: {f}: {line} at {at}\n");
                lines.insert(at, line);
                save_in_editor(&w, f, &(lines.join("\n") + "\n"));
                continue;
            }
            let edit = match (dice.pick(4), lines.len()) {
                (0, len) if at < len => format!("{}d", at + 1),
                (1, len) if at < len => format!("{}c\\{line}", at + 1),
                (_, len) if at < len => format!("{}i\\{line}", at + 1),
                (_, 0) => String::new(),
                _ => format!("$a\\{line}"),
            };
            let script = command(&mut dice, f, &edit, &format!("n{n}"), &folders);
            story += &format!("{}: {script}\n", names[who]);
            let script = format!("set -e; {script}");
            let mut cmd = tokio::process::Command::new("bash");
            cmd.arg("-c").arg(&script).current_dir(&w.root);
            agents[who].writer.trace_command(&mut cmd);
            assert!(cmd.status().await.unwrap().success(), "{story}");
        }
        let mut lines: Vec<(i64, String)> = Vec::new();
        for r in j.snapshot(0).writers {
            for line in r.trace {
                if let TraceLine::Touch { at_ns, key, before, from, dir, .. } = line {
                    let before = format!("{before:?}").chars().take(12).collect::<String>();
                    lines.push((at_ns, format!("{} {key} dir {dir} {before} {from:?}", r.info.id)));
                }
            }
        }
        lines.sort();
        let root = crate::write_claims::claim_key(&w.root) + "/";
        story.extend(lines.iter().map(|(_, l)| l.replace(&root, "") + "\n"));
        let states: Vec<_> = agents.iter().map(|a| a.writer.trace_state()).collect();
        assert!(states.iter().all(|s| *s == TraceState::Complete), "{states:?}\n{story}");
        let sets: Vec<_> = agents.into_iter().map(|a| a.end(&w)).collect();

        let [files, _] = listed(&w);
        let (mut shared, mut taken_apart) = (0, 0);
        for (own, set) in names.iter().zip(&sets) {
            let is_own = |l: &&str| l.starts_with(&format!("{own}-"));
            for f in &files {
                let text = w.read(f).unwrap();
                if text.lines().any(|l| is_own(&l)) {
                    assert!(rels(set).contains(&f.as_str()), "{own} is not shown {f}:\n{text}\n{story}");
                }
            }
            for c in &set.files {
                let text = w.read(&c.rel);
                let all: Vec<&str> = text.iter().flat_map(|t| t.lines()).collect();
                let others: Vec<&str> =
                    all.iter().copied().filter(|l| !is_own(l) && !l.starts_with('0')).collect();
                let told = || format!("{own}, {}: {all:?}\n{:?}\n{story}", c.rel, c.steps);
                if c.shared_with.is_empty() {
                    assert!(others.is_empty(), "taken for its own: {}", told());
                    continue;
                }
                shared += 1;
                for row in labelled_rows(&w.cap, c).into_iter().flatten() {
                    if row.change != authors::RowChange::Added || row.text.starts_with('0') {
                        continue;
                    }
                    let who = match row.author {
                        Some(Author::Own) => own.to_string(),
                        Some(Author::Other(label)) => {
                            label.trim_start_matches("chat '").trim_end_matches('\'').to_string()
                        }
                        None => String::new(),
                    };
                    let wrote = row.text.split('-').next().unwrap();
                    assert_eq!(who, wrote, "{:?}: {}", row.text, told());
                }
                if revert_file(&w.cap, c, false).unwrap() != RevertOutcome::Reverted {
                    continue;
                }
                taken_apart += 1;
                let left = w.read(&c.rel).unwrap_or_default();
                let left: Vec<&str> = left.lines().collect();
                assert!(!left.iter().any(is_own), "still there: {left:?}, {}", told());
                assert!(others.iter().all(|l| left.contains(l)), "lost: {left:?}, {}", told());
                match &text {
                    Some(text) => w.write(&c.rel, text),
                    None => std::fs::remove_file(w.root.join(&c.rel)).unwrap(),
                }
            }
        }
        Some((shared, taken_apart))
    }

    #[tokio::test]
    #[ignore = "half a minute on eight cores; for changes to what is traced or how a \
                file's past is worked out"]
    async fn real_commands_in_any_order() {
        let (mut shared, mut taken_apart) = (0, 0);
        let first: u64 = std::env::var("SEED").map_or(1, |s| s.parse().unwrap());
        for start in (first..first + 800).step_by(8) {
            for (s, t) in futures::future::join_all((start..start + 8).map(play)).await.iter().flatten() {
                shared += s;
                taken_apart += t;
            }
        }
        println!("{taken_apart} of {shared} shared files could be taken apart");
        assert!(taken_apart > 500);
    }

    /// The user (with `how` = "two agents", another agent) and one agent
    /// change, move and remove files, and use old names again. Every line is
    /// there once and starts with who wrote it (`0` = nobody). Returns what is
    /// wrong with the review.
    async fn play_with_the_user(seed: u64, how: &str, ignored: bool) -> Vec<String> {
        let traced = ["traced", "two agents"].contains(&how);
        let mut dice = Dice(seed);
        let w = super::ws();
        // Lines that every file begins with, as many files do.
        let head: String = ["", "#1\n", "#1\n#2\n#3\n"][(seed % 3) as usize].into();
        let mut old = vec!["f", "g", "d/f", "d/g", "e/h"];
        let mut names = vec!["f", "g", "h", "i", "d", "e", "d/f", "d/g", "e/h", "e/f"];
        if ignored {
            w.write(".gitignore", "out/\n");
            old.push("out/r");
            names.extend(["out/r", "out/s", "out"]);
        }
        for name in old {
            let own = (1..=3).map(|n| format!("0-{name}-{n}\n"));
            w.write(name, &(head.clone() + &own.collect::<String>()));
        }
        if ignored {
            // The files are older than the turn.
            tokio::time::sleep(std::time::Duration::from_millis(2_100)).await;
        }
        let j = journal(&w);
        editor(&w, &j);
        let known = if traced { "traced" } else { how };
        let Some((here, a)) = begin(&w, &j, known, &w.scope()).await else { return vec![] };
        let b = match how {
            "two agents" => start(&w, &j, "opus-2", "b").await,
            _ => None,
        };
        let before = all_lines(&w);
        // Each line that is gone, by the user or not, and the file it was in.
        let mut gone_by: BTreeMap<String, (bool, String)> = BTreeMap::new();
        // What the user wrote or removed last: without a trace that is all theirs.
        let mut saved: BTreeSet<String> = BTreeSet::new();
        // A file with one of these texts is as the user left it.
        let mut their_texts: BTreeSet<String> = BTreeSet::new();
        // Of each file that the user renamed, its first name.
        let mut first_names: BTreeMap<String, String> = BTreeMap::new();
        // Names that the user removed a file from.
        let mut removed: BTreeSet<String> = BTreeSet::new();
        // Those of them that the user gave to another file, as long as no agent
        // touched that.
        let mut given_again: BTreeSet<String> = BTreeSet::new();
        // Lines that need not be known as those of who wrote them.
        let mut counts_as_other: BTreeSet<String> = BTreeSet::new();
        // Those of a file that is another one since it was written again, where
        // nothing tells that: without a trace, or in the ignored folder.
        let mut made_again: BTreeSet<String> = BTreeSet::new();
        let mut story = format!("{how}, seed {seed}\n");
        for n in 0..3 + dice.pick(6) {
            let [files, folders] = listed(&w);
            let free: Vec<String> = names
                .iter()
                .filter(|name| !w.root.join(name).exists())
                .filter(|name| name.rsplit_once('/').is_none_or(|(folder, _)| w.root.join(folder).is_dir()))
                .map(|name| name.to_string())
                .collect();
            if files.is_empty() || free.is_empty() {
                break;
            }
            let by_user = dice.pick(2) == 0;
            let (f, new) = (dice.of(&files).to_string(), dice.of(&free).to_string());
            let folder = folders.get(dice.pick(folders.len() + 1));
            let text = w.read(&f).unwrap();
            let mut lines: Vec<&str> = text.lines().collect();
            let mine = format!("{}-{n}", if by_user { "u" } else { "a" });
            let at = dice.pick(lines.len() + 1);
            match dice.pick(3) {
                0 if at < lines.len() => drop(lines.remove(at)),
                1 if at < lines.len() => lines[at] = &mine,
                _ => lines.insert(at, &mine),
            }
            let edited: String = lines.iter().map(|line| format!("{line}\n")).collect();
            let made = format!("{head}{mine}\n");
            let there = places_of_lines(&w);
            // The file tree never puts a file in the place of another one.
            let taken = Some(dice.of(&files)).filter(|to| (!by_user || b.is_some()) && **to != f);
            let act = match (dice.pick(9), folder) {
                (0 | 1, _) => format!("mv {f} {new}"),
                (8, _) if taken.is_some() => {
                    // What another one wrote in it counts as text of who moved it.
                    let theirs = text.lines().filter(|l| l.starts_with(if by_user { "a-" } else { "u-" }));
                    counts_as_other.extend(theirs.map(str::to_string));
                    format!("mv {f} {}", taken.unwrap())
                }
                (2, Some(folder)) if !new.starts_with(folder.as_str()) => format!("mv {folder} {new}"),
                (3, _) => format!("rm {f}"),
                (4, Some(folder)) if by_user || dice.pick(2) == 0 => format!("rm -r {folder}"),
                (5 | 6, _) => format!("printf '{}' > {new}", made.replace('\n', "\\n")),
                _ => {
                    let text = edited.replace('\n', "\\n");
                    match (seed + n as u64) % 3 {
                        // Beside the old one, which goes first.
                        0 => format!("printf '{text}' > {f}.new; rm {f}; mv {f}.new {f}"),
                        _ => format!("printf '{text}' > {f}"),
                    }
                }
            };
            story += &format!("{}: {act}\n", if by_user { "user" } else { "agent" });
            let words: Vec<&str> = act.split(' ').collect();
            let last = words[words.len() - 1];
            let in_editor = by_user && b.is_none();
            // The agents' traces do not name what they do in there.
            let is_in = |name: &str| is_under(name, "out");
            let moved_in_there = words[0] == "mv" && is_in(words[1]) && is_in(last);
            if !in_editor && moved_in_there {
                counts_as_other.extend(text.lines().filter(|l| !l.starts_with("0-")).map(str::to_string));
            }
            if act.contains("; mv ") && !in_editor && (!traced || is_in(last)) {
                let unlisted = text.lines().filter(|line| line.starts_with("0-out"));
                made_again.extend(unlisted.map(str::to_string));
            }
            let agent = if by_user { b.as_ref() } else { Some(&a).filter(|_| traced) };
            match (by_user, words[0]) {
                _ if agent.is_some() => agent.unwrap().run(&w, &act).await,
                (true, "mv") => user_does(&w, &format!("rename {} {}", words[1], words[2])),
                (true, "rm") => user_does(&w, &format!("remove {last}")),
                (true, _) if last == new => save_in_editor(&w, &new, &made),
                (true, _) => save_in_editor(&w, &f, &edited),
                (false, _) => sh(&w, &act),
            }
            let is_edit = words[0] == "printf" && last == f;
            their_texts.extend(Some(edited).filter(|_| by_user && !traced && is_edit));
            let now = all_lines(&w);
            let gone = there.into_iter().filter(|(line, _)| !now.contains(line));
            // What an agent does in the ignored folder is in no review, but that
            // it removed a file which the user had moved there.
            // What was there when the turn began is not known at all.
            let is_told = |line: &str, f: &str| {
                let is_known = !is_under(f, "out") || (words[0] == "rm" && how != "two agents");
                is_known && !line.starts_with("0-out")
            };
            gone_by.extend(gone.map(|(line, f)| {
                let excused = by_user || !is_told(&line, &f);
                (line, (excused, f))
            }));
            if !by_user && is_under(last, "out") {
                counts_as_other.insert(mine.clone());
            }
            gone_by.retain(|line, _| !now.contains(line) && !line.starts_with('#'));
            let mut touched: BTreeSet<String> = files.iter().filter(|f| is_under(f, last)).cloned().collect();
            touched.insert(last.to_string());
            if words[0] == "mv" {
                let moved = |path: &String| match is_under(path, words[1]) {
                    true => format!("{last}{}", &path[words[1].len()..]),
                    false => path.clone(),
                };
                if files.iter().any(|f| f == last) {
                    // What an agent did in the file before that is not told.
                    for (_, (theirs, _)) in gone_by.iter_mut().filter(|(_, (_, f))| by_user && f == words[1]) {
                        *theirs = true;
                    }
                    // What had the name is gone.
                    saved.remove(last);
                    first_names.remove(last);
                }
                if by_user {
                    // The user saved the file, and then it is gone from there.
                    removed.extend(saved.iter().filter(|f| is_under(f, words[1])).cloned());
                }
                saved = saved.iter().map(moved).collect();
                match by_user {
                    true => {
                        let new = files.iter().filter(|f| is_under(f, words[1])).map(moved);
                        given_again.extend(new.filter(|f| removed.contains(f)));
                    }
                    false => given_again.retain(|f| !is_under(f, words[1]) && f != last),
                }
                gone_by.values_mut().for_each(|(_, f)| *f = moved(f));
                for f in files.iter().filter(|f| by_user && is_under(f, words[1])) {
                    let first = first_names.remove(f).unwrap_or(f.clone());
                    first_names.insert(moved(f), first);
                }
            } else if by_user {
                removed.extend(touched.iter().filter(|_| words[0] == "rm").cloned());
                for (line, (by_user, f)) in gone_by.iter_mut().filter(|_| !traced) {
                    *by_user |= touched.contains(f) && !line.starts_with(&format!("0-{f}-"));
                }
                let first = touched.iter().filter_map(|f| first_names.remove(f));
                saved.extend(first.collect::<Vec<_>>());
                saved.extend(touched);
            } else {
                saved.retain(|path| !touched.contains(path));
                given_again.retain(|path| !touched.contains(path));
            }
        }
        // Also when an agent's file has been there since, and is gone again.
        let still_gone = |f: &str| removed.contains(f) && !w.root.join(f).is_file();
        let gone: BTreeSet<String> = removed.iter().filter(|f| still_gone(f)).cloned().collect();
        let theirs = |f: &str| !traced && (saved.contains(f) || gone.contains(f));
        // Also when the agent had put another file there before that.
        let is_theirs = |line: &str| {
            let by_user = gone_by.get(line).is_some_and(|(by_user, f)| *by_user || theirs(f));
            let was_removed = |f: &str| theirs(f) || !traced && given_again.contains(f);
            by_user || line.split('-').nth(1).is_some_and(was_removed)
        };
        let set = a.end(&here);
        let files: Vec<String> = set.files.iter().map(in_short).collect();
        story += &format!("review: {files:?}, left out: {:?}\n", left_out(&set));

        let mut wrong = Vec::new();
        let mut say = |what: String| wrong.push(what);
        let text = |side: Option<&BlobRef>| match side.and_then(|b| b.sha256.as_deref()) {
            Some(hash) => String::from_utf8(here.cap.store().get(hash).unwrap()).unwrap(),
            None => String::new(),
        };
        let versions = set.files.iter().flat_map(|c| {
            c.steps.iter().map(|s| s.after.as_ref()).chain([c.before.as_ref()])
        });
        let shown: String = versions.map(text).collect();
        // Then only that several had a part in the file is known.
        let as_a_whole = |f: &str| {
            let shared = |c: &FileChange| !c.shared_with.is_empty() && c.steps.is_empty();
            set.files.iter().any(|c| c.rel == f && shared(c))
        };
        // Another file in the same place of the ignored folder counts as the one
        // that was there when it has the lines that every file begins with.
        let has_likeness = |f: &str| is_under(f, "out") && w.read(f).is_some_and(|t| t.contains('#'));
        for (line, (_, f)) in gone_by.iter().filter(|(line, _)| before.contains(*line)) {
            let is_excused = is_theirs(line) || as_a_whole(f) || has_likeness(f);
            if !is_excused && !shown.lines().any(|l| l == line) {
                say(format!("{line} is gone and not told"));
            }
        }
        for f in &listed(&w)[0] {
            let text = w.read(f).unwrap();
            let has = |by: &str| text.lines().any(|l| l.starts_with(by) && !counts_as_other.contains(l));
            let theirs = theirs(f) || their_texts.contains(&text);
            let is_listed = !is_under(f, "out");
            if is_listed && has("a-") && !theirs && !rels(&set).contains(&f.as_str()) {
                say(format!("{f} is not shown"));
            }
            let own = set.files.iter().any(|c| c.rel == *f && c.shared_with.is_empty());
            if traced && own && has("u-") {
                say(format!("{f} counts as the agent's alone"));
            }
        }
        let now = all_lines(&w);
        // New files first: one of them can be in the place of a folder.
        let mut refused = String::new();
        for new in [true, false] {
            for c in set.files.iter().filter(|c| c.before.is_none() == new) {
                match revert_file(&here.cap, c, false) {
                    Ok(RevertOutcome::Reverted | RevertOutcome::AlreadyAtBefore) => {}
                    _ => refused += &text(c.before.as_ref()),
                }
            }
        }
        let left = all_lines(&w);
        // Without a trace a reject takes back everything in the file.
        let kept: BTreeSet<String> = match traced {
            true => {
                let own = |l: &&String| l.starts_with("a-") || counts_as_other.contains(*l);
                now.iter().filter(|l| !own(l)).cloned().collect()
            }
            false => before.iter().filter(|l| !is_theirs(l)).cloned().collect(),
        };
        let is_known = |line: &&String| !line.starts_with('#') && !made_again.contains(*line);
        for line in kept.iter().filter(|line| !left.contains(*line)).filter(is_known) {
            // The review says why it cannot bring a file back, and still has
            // what the file held.
            let refused = refused.lines().any(|l| l == line);
            if !refused || (traced && now.contains(line)) {
                say(format!("{line} is lost after the reject"));
            }
        }
        if !wrong.is_empty() {
            wrong.push(story);
        }
        wrong
    }

    /// How many of the scenes from the seed `first` on are wrong. Prints `show`
    /// of them.
    async fn wrong_scenes(first: u64, scenes: u64, show: usize, ignored: bool) -> usize {
        let mut all_wrong = 0;
        let at_once = if ignored { 80 } else { 8 };
        for how in ["traced", "two agents", "untraced", "attribution off"] {
            let mut wrong = Vec::new();
            for start in (first..first + scenes).step_by(at_once) {
                let all = start..start + at_once as u64;
                let all = all.map(|seed| play_with_the_user(seed, how, ignored));
                wrong.extend(futures::future::join_all(all).await.into_iter().filter(|w| !w.is_empty()));
            }
            println!("{how}: {} of {scenes} scenes are wrong", wrong.len());
            wrong.iter().take(show).for_each(|w| println!("{}", w.join("\n")));
            all_wrong += wrong.len();
        }
        all_wrong
    }

    #[tokio::test]
    async fn no_review_and_no_reject_loses_what_was_there_before() {
        assert_eq!(wrong_scenes(1, 40, 3, false).await, 0);
    }

    /// `IGNORED=1`: files also go into an ignored folder and come out of it.
    #[tokio::test]
    #[ignore = "20 s; for changes to how the names that a file had are followed"]
    async fn the_user_and_an_agent_in_any_order() {
        let env = |name: &str, or: u64| std::env::var(name).map_or(or, |s| s.parse().unwrap());
        let ignored = env("IGNORED", 0) == 1;
        assert_eq!(wrong_scenes(env("SEED", 1), env("SCENES", 800), 6, ignored).await, 0);
    }

    #[tokio::test]
    async fn an_incomplete_trace_falls_back_to_the_claims() {
        for asked in [true, false] {
            let w = ws();
            w.write("claimed.txt", "v1\n");
            let j = journal(&w);
            // An earlier turn of the conversation, with something still running.
            let _before = open(&w, &j, "opus-1", "a0");
            let cli = j
                .register("cli-u1", WriterKind::SwarmAgent, CLI, vec![w.root.clone()])
                .unwrap();
            let a = open(&w, &j, "opus-1", "a1");
            if asked {
                assert!(!a.writer.start_tracing_from(Path::new("/bin/false"), &w.scope()));
            }
            w.write("nobody.txt", "who?\n");
            w.write("claimed.txt", "theirs\n");
            cli.record(&FileWrite::unknown(w.root.join("claimed.txt")));
            let set = a.end(&w);

            assert_eq!(rels(&set), ["nobody.txt"], "what nobody claims stays");
            assert_eq!(file(&set, "nobody.txt").maybe_from, [CLI], "not the conversation itself");
            assert_eq!(left_out(&set), [("claimed.txt", CLI)]);
            let [warning] = &set.warnings[..] else { panic!("{:?}", set.warnings) };
            assert!(warning.contains("⚠shared"), "{warning}");
            assert_eq!(warning.contains("were not all traced: the write tracer"), asked, "{warning}");
        }
    }

    /// Each time all that is in the folder gets another name.
    #[test]
    fn a_folder_that_goes_into_a_new_one_again_and_again_is_followed() {
        let w = ws();
        w.write("d/f.txt", "in\n");
        let j = journal(&w);
        let a = open(&w, &j, "opus-1", "a1");
        assert!(a.writer.start_tracing_in_thread(&w.scope()));
        a.writer.trace_in_process();
        const TIMES: usize = 40;
        for i in 0..TIMES {
            let (d, t) = (w.root.join("d"), w.root.join(format!("t{i}")));
            std::fs::create_dir(&t).unwrap();
            for (from, to) in [(&d, &t.join("d")), (&t, &d)] {
                a.writer.record_move(from, to, || std::fs::rename(from, to)).unwrap();
            }
        }
        let there = format!("d/{}f.txt", "d/".repeat(TIMES));
        a.writer.record_before(&w.root.join(&there));
        w.write(&there, "in\nnew\n");
        let set = a.end(&w);

        assert_eq!(set.warnings, Vec::<String>::new());
        assert_eq!(rels(&set), [there.as_str(), "d/f.txt"]);
        assert!(set.left_out.is_empty(), "{:?}", left_out(&set));
        assert!(set.files.iter().all(|c| c.shared_with.is_empty()));
    }

    /// The names that a file can have had are too many to look at them all.
    #[test]
    fn a_history_that_takes_too_long_falls_back_to_the_claims() {
        let mut w = ws();
        w.write("d/f.txt", "in\n");
        w.write("claimed.txt", "v1\n");
        let j = journal(&w);
        let cli =
            j.register("cli-u1", WriterKind::SwarmAgent, CLI, vec![w.root.clone()]).unwrap();
        let a = open(&w, &j, "opus-1", "a1");
        assert!(a.writer.start_tracing_in_thread(&w.scope()));
        a.writer.trace_in_process();
        // These fail, and the trace does not say so.
        for i in 0..40 {
            let (from, to) = (w.root.join("d"), w.root.join(format!("d/x{i}")));
            a.writer.record_move(&from, &to, || Ok(())).unwrap();
        }
        w.write("d/f.txt", "who?\n");
        w.write("claimed.txt", "theirs\n");
        cli.record(&FileWrite::unknown(w.root.join("claimed.txt")));
        let limit = Duration::from_millis(200);
        Arc::get_mut(&mut w.cap).unwrap().attribution_time = limit;
        let begun = Instant::now();
        let set = a.end(&w);

        assert!(begun.elapsed() < 20 * limit, "{:?}", begun.elapsed());
        assert_eq!(rels(&set), ["d/f.txt"], "what nobody claims stays");
        assert_eq!(file(&set, "d/f.txt").maybe_from, [CLI]);
        assert_eq!(left_out(&set), [("claimed.txt", CLI)]);
        let [too_long, shared] = &set.warnings[..] else { panic!("{:?}", set.warnings) };
        assert!(too_long.contains("took too long"), "{too_long}");
        assert!(shared.contains("⚠shared") && !shared.contains("not all traced"), "{shared}");
    }
}
