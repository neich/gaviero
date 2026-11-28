use super::*;

fn status(name: &str) -> InstanceStatus {
    InstanceStatus::new(
        PathBuf::from(format!("/w/{name}")),
        PathBuf::from(format!("/w/{name}")),
        vec![PathBuf::from(format!("/w/{name}"))],
        name.to_string(),
    )
}

fn only_file(dir: &Path) -> InstanceStatus {
    let listed = StatusDir::at(dir).list(now_ms());
    assert_eq!(listed.len(), 1, "{listed:?}");
    listed.into_iter().next().unwrap().0
}

#[test]
fn clock_stamps_state_changes_and_turn_ends() {
    let mut clock = ConvStateClock::new();
    assert_eq!(clock.observe("c1", ConvState::Idle, 100), (100, None));
    // Same state: the first stamp stays.
    assert_eq!(clock.observe("c1", ConvState::Idle, 150), (100, None));
    assert_eq!(clock.observe("c1", ConvState::Working, 200), (200, None));
    assert_eq!(clock.observe("c1", ConvState::WaitingPermission, 250), (250, None));
    // Leaving the turn for idle or review ends it.
    assert_eq!(clock.observe("c1", ConvState::Review, 300), (300, Some(300)));
    assert_eq!(clock.observe("c1", ConvState::Idle, 400), (400, Some(300)));
    assert_eq!(clock.observe("c1", ConvState::Working, 500), (500, Some(300)));
    assert_eq!(clock.observe("c1", ConvState::Idle, 600), (600, Some(600)));
    clock.retain(&[]);
    assert_eq!(clock.observe("c1", ConvState::Idle, 700), (700, None));
}

#[test]
fn beacon_round_trips_and_skips_unchanged_writes() {
    let dir = tempfile::tempdir().unwrap();
    let first = status("alpha");
    let mut beacon =
        StatusBeacon::start_with(StatusDir::at(dir.path()), first.clone(), Duration::from_secs(3600));
    // Identical content: no write.
    beacon.publish(first.clone());
    let mut changed = first.clone();
    changed.conversations.push(ConvStatus {
        id: "c1".into(),
        title: "Refactor".into(),
        state: ConvState::Working,
        state_since_ms: 5,
        last_turn_end_ms: None,
        background_agents: 0,
    });
    beacon.publish(changed.clone());
    // Start + changed + end.
    assert_eq!(beacon.finish(), 3);
    let back = only_file(dir.path());
    assert_eq!(back.conversations, changed.conversations);
    assert_eq!(back.pid, first.pid);
    assert_eq!(back.started_ms, first.started_ms);
    assert_eq!(back.target, PathBuf::from("/w/alpha"));
}

#[test]
fn beacon_heartbeat_rewrites_after_interval() {
    let dir = tempfile::tempdir().unwrap();
    let mut beacon =
        StatusBeacon::start_with(StatusDir::at(dir.path()), status("beat"), Duration::from_millis(40));
    std::thread::sleep(Duration::from_millis(200));
    // Start + at least two heartbeats + end.
    let writes = beacon.finish();
    assert!(writes >= 4, "writes = {writes}");
}

#[test]
fn beacon_end_marks_ended_and_keeps_file() {
    let dir = tempfile::tempdir().unwrap();
    let mut beacon =
        StatusBeacon::start_with(StatusDir::at(dir.path()), status("end"), Duration::from_secs(3600));
    beacon.end();
    beacon.end();
    let back = only_file(dir.path());
    assert!(back.ended_ms.is_some());
    assert_eq!(back.liveness(now_ms()), Liveness::Ended);
    drop(beacon);
    assert_eq!(StatusDir::at(dir.path()).list(now_ms()).len(), 1);
}

#[test]
fn liveness_live_stale_ended_crashed() {
    let now = now_ms();
    let mut s = status("l");
    s.updated_ms = now;
    assert_eq!(s.liveness(now), Liveness::Live);
    s.updated_ms = now - STALE_AFTER_MS - 1;
    assert_eq!(s.liveness(now), Liveness::Stale);
    assert!(Liveness::Stale.is_running());
    s.pid = 0;
    assert_eq!(s.liveness(now), Liveness::Crashed);
    assert!(!Liveness::Crashed.is_running());
    s.ended_ms = Some(now);
    assert_eq!(s.liveness(now), Liveness::Ended);
}

#[test]
fn malformed_status_files_are_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let sd = StatusDir::at(dir.path());
    sd.write(&status("good")).unwrap();
    std::fs::write(dir.path().join("tui-1-2.json"), "{ not json").unwrap();
    std::fs::write(dir.path().join("other.json"), "{}").unwrap();
    let listed = sd.list(now_ms());
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].0.name, "good");
}

#[test]
fn gc_removes_only_old_ended_or_crashed() {
    let dir = tempfile::tempdir().unwrap();
    let sd = StatusDir::at(dir.path());
    let now = now_ms();
    let old = now - RETAIN_MS - 1;

    let mut old_ended = status("old-ended");
    old_ended.started_ms = 1;
    old_ended.ended_ms = Some(old);
    old_ended.updated_ms = old;
    let mut old_crashed = status("old-crashed");
    old_crashed.pid = 0;
    old_crashed.started_ms = 2;
    old_crashed.updated_ms = old;
    let mut recent_ended = status("recent-ended");
    recent_ended.started_ms = 3;
    recent_ended.ended_ms = Some(now);
    recent_ended.updated_ms = now;
    // Running (this pid) but silent for longer than the window: kept.
    let mut old_running = status("old-running");
    old_running.started_ms = 4;
    old_running.updated_ms = old;

    for s in [&old_ended, &old_crashed, &recent_ended, &old_running] {
        sd.write(s).unwrap();
    }
    assert_eq!(sd.gc(now), 2);
    let mut names: Vec<String> = sd.list(now).into_iter().map(|(s, _)| s.name).collect();
    names.sort();
    assert_eq!(names, vec!["old-running".to_string(), "recent-ended".to_string()]);
}
