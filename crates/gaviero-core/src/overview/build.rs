//! Building the [`Board`] from the machine's records.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use chrono::TimeZone;

use super::history_tail::{HistoryTail, TurnDigest};
use super::{
    ActivityKind, ActivityLine, Board, FollowUp, InstanceRef, LiveSummary, MAX_ACTIVITY,
    MAX_QUESTIONS, NeedsKind, NeedsYou, OverviewInputs, ProjectCard, Standing, Today, WINDOW_MS,
    card_dir_for, is_workspace_file, item_key_conv, item_key_run, read_follow_ups, read_note,
};
use crate::history::{HISTORY_DIR, HISTORY_FILENAME};
use crate::instance_status::{ConvState, InstanceStatus, Liveness};
use crate::swarm::live_run::LiveRun;
use crate::swarm::run_history::{RunHistory, RunOutcome, SwarmRunRecord};
use crate::turn_capture::PendingReview;
use crate::workspace::Workspace;

/// Owns the HISTORY tails between builds, so each build reads only what
/// was appended. One per refresh thread; holds no lock.
#[derive(Debug, Default)]
pub struct OverviewCache {
    tails: HashMap<PathBuf, HistoryTail>,
}

struct Seed<'a> {
    key: PathBuf,
    name: String,
    state_root: PathBuf,
    roots: Vec<PathBuf>,
    beacons: Vec<&'a (InstanceStatus, Liveness)>,
    runs: Vec<&'a LiveRun>,
}

impl OverviewCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Bytes the last build read from HISTORY files, summed.
    pub fn last_read(&self) -> u64 {
        self.tails.values().map(|t| t.last_read).sum()
    }

    pub fn build(&mut self, inputs: &OverviewInputs, now_ms: i64) -> Board {
        let now_secs = now_ms / 1000;
        let mut seeds: Vec<Seed<'_>> = Vec::new();
        let mut index: HashMap<PathBuf, usize> = HashMap::new();

        for beacon in &inputs.beacons {
            let (status, live) = beacon;
            if status.target.as_os_str().is_empty()
                || !(live.is_running() || now_ms - status.updated_ms <= WINDOW_MS)
            {
                continue;
            }
            let key = canonical(&status.target);
            let i = *index.entry(key.clone()).or_insert_with(|| {
                seeds.push(Seed {
                    key: key.clone(),
                    name: status.name.clone(),
                    state_root: canonical(&status.state_root),
                    roots: status.roots.iter().map(|r| canonical(r)).collect(),
                    beacons: Vec::new(),
                    runs: Vec::new(),
                });
                seeds.len() - 1
            });
            seeds[i].beacons.push(beacon);
        }
        for target in &inputs.targets {
            let key = canonical(target);
            if index.contains_key(&key) {
                continue;
            }
            if let Some(seed) = resolve_target(&key) {
                index.insert(key, seeds.len());
                seeds.push(seed);
            }
        }
        for run in &inputs.cli_runs {
            let Some(ws) = &run.workspace else { continue };
            let running = run.state(now_secs) == "running";
            if !running && now_ms - run.updated_at * 1000 > WINDOW_MS {
                continue;
            }
            let key = canonical(ws);
            let i = match index.get(&key) {
                Some(i) => *i,
                None => {
                    let root = run.root.clone().unwrap_or_else(|| card_dir_for(&key));
                    let seed = resolve_target(&key).unwrap_or_else(|| Seed {
                        key: key.clone(),
                        name: display_name(&key),
                        state_root: root.clone(),
                        roots: vec![root],
                        beacons: Vec::new(),
                        runs: Vec::new(),
                    });
                    index.insert(key, seeds.len());
                    seeds.push(seed);
                    seeds.len() - 1
                }
            };
            seeds[i].runs.push(run);
        }

        let mut used: HashSet<PathBuf> = HashSet::new();
        let mut cards: Vec<ProjectCard> = seeds
            .into_iter()
            .filter_map(|seed| self.card(seed, inputs, now_ms, &mut used))
            .collect();
        self.tails.retain(|path, _| used.contains(path));
        // Open projects first, each group by its newest turn response: a
        // live card's `last_activity_ms` is `now`, so it cannot order them.
        cards.sort_by(|a, b| {
            b.live
                .is_live()
                .cmp(&a.live.is_live())
                .then_with(|| b.last_response_ms.cmp(&a.last_response_ms))
                .then_with(|| b.last_activity_ms.cmp(&a.last_activity_ms))
                .then_with(|| a.name.cmp(&b.name))
        });
        let mut needs_you: Vec<NeedsYou> = cards.iter().flat_map(|c| c.needs_you.clone()).collect();
        needs_you.sort_by_key(|n| n.since_ms);
        Board {
            needs_you,
            cards,
            built_ms: now_ms,
        }
    }

    fn card(
        &mut self,
        seed: Seed<'_>,
        inputs: &OverviewInputs,
        now_ms: i64,
        used: &mut HashSet<PathBuf>,
    ) -> Option<ProjectCard> {
        let now_secs = now_ms / 1000;
        let in_window = |ms: i64| ms > 0 && now_ms - ms <= WINDOW_MS;
        let seen = |key: &str| {
            inputs
                .seen
                .get(key)
                .copied()
                .unwrap_or(i64::MIN)
                .max(inputs.seen_since_ms)
        };
        let card_dir = card_dir_for(&seed.key);
        let running: Vec<&InstanceStatus> = seed
            .beacons
            .iter()
            .filter(|(_, l)| l.is_running())
            .map(|(s, _)| s)
            .collect();

        // Live.
        let mut live = LiveSummary::default();
        for (status, liveness) in &seed.beacons {
            if !liveness.is_running() {
                continue;
            }
            live.instances.push(InstanceRef {
                pid: status.pid,
                in_session_host: status.in_session_host,
                stale: *liveness == Liveness::Stale,
            });
            for conv in &status.conversations {
                match conv.state {
                    ConvState::Working => live.working += 1,
                    ConvState::WaitingPermission | ConvState::WaitingQuestion => live.waiting += 1,
                    ConvState::Review => live.review += 1,
                    ConvState::Idle => {}
                }
            }
            if let Some(swarm) = status.swarm.as_ref().filter(|s| s.running) {
                live.swarm.get_or_insert_with(|| swarm.clone());
            }
        }
        live.runs_running = seed
            .runs
            .iter()
            .filter(|r| r.state(now_secs) == "running")
            .count();

        // History.
        let hist_path = seed.state_root.join(HISTORY_DIR).join(HISTORY_FILENAME);
        used.insert(hist_path.clone());
        let tail = self
            .tails
            .entry(hist_path.clone())
            .or_insert_with(|| HistoryTail::new(&hist_path));
        tail.refresh();
        let turns: Vec<TurnDigest> = tail
            .turns()
            .into_iter()
            .filter(|t| in_window(t.at_ms()))
            .cloned()
            .collect();
        let titles: HashMap<&str, &str> = turns
            .iter()
            .filter_map(|t| Some((t.conv_id.as_deref()?, t.conv_title.as_deref()?)))
            .collect();

        // SWARM panel runs, per member folder.
        let multi = seed.roots.len() > 1;
        let swarm_runs: Vec<(Option<String>, SwarmRunRecord)> = seed
            .roots
            .iter()
            .flat_map(|root| {
                let tag = multi.then(|| display_name(root));
                RunHistory::for_folder(root)
                    .list()
                    .into_iter()
                    .filter(|r| in_window(swarm_at_ms(r)))
                    .map(move |r| (tag.clone(), r))
            })
            .collect();

        // Needs you.
        let mut needs: Vec<NeedsYou> = Vec::new();
        let mut push = |kind, item_key: String, conv_id: Option<String>, run_id: Option<String>, pid, title: String, since_ms| {
            needs.push(NeedsYou {
                kind,
                item_key,
                card_key: seed.key.clone(),
                project: seed.name.clone(),
                conv_id,
                run_id,
                pid,
                title,
                since_ms,
            });
        };
        for status in &running {
            for conv in &status.conversations {
                let key = item_key_conv(&seed.key, &conv.id);
                let title = if conv.title.is_empty() { "chat".to_string() } else { conv.title.clone() };
                let kind = match conv.state {
                    ConvState::WaitingPermission => Some((NeedsKind::WaitingPermission, conv.state_since_ms)),
                    ConvState::WaitingQuestion => Some((NeedsKind::WaitingQuestion, conv.state_since_ms)),
                    ConvState::Review => Some((NeedsKind::Review, conv.state_since_ms)),
                    ConvState::Idle => conv
                        .last_turn_end_ms
                        .filter(|end| *end > seen(&key))
                        .map(|end| (NeedsKind::Finished, end)),
                    ConvState::Working => None,
                };
                if let Some((kind, since)) = kind {
                    push(kind, key, Some(conv.id.clone()), None, Some(status.pid), title, since);
                }
            }
        }
        if running.is_empty() {
            // Reviews persist and reopen at startup: still blockers when
            // the project is closed.
            for review in pending_reviews(&seed.state_root) {
                let conv_id = review.set.conv_id.clone();
                let title = conv_id
                    .as_deref()
                    .and_then(|c| titles.get(c).copied())
                    .unwrap_or("turn review")
                    .to_string();
                let key = item_key_conv(&seed.key, conv_id.as_deref().unwrap_or(&review.set.turn_id));
                push(NeedsKind::Review, key, conv_id, None, None, title, review.set.ended_at_ms);
            }
        }
        for run in &seed.runs {
            let key = item_key_run(&run.id);
            let at = run.updated_at * 1000;
            let kind = match run.state(now_secs) {
                "running" => None,
                "interrupted" => Some(NeedsKind::RunInterrupted),
                "completed" => Some(NeedsKind::Finished),
                _ => Some(NeedsKind::RunFailed),
            };
            if let Some(kind) = kind.filter(|_| at > seen(&key)) {
                push(kind, key, None, Some(run.id.clone()), Some(run.pid), run.script.clone(), at);
            }
        }
        let swarm_live = running
            .iter()
            .any(|s| s.swarm.as_ref().is_some_and(|w| w.running));
        for (_, run) in &swarm_runs {
            let key = item_key_run(&run.id);
            let at = swarm_at_ms(run);
            let kind = match run.outcome {
                RunOutcome::Running if !swarm_live && running.is_empty() => Some(NeedsKind::RunInterrupted),
                RunOutcome::Running | RunOutcome::Stopped => None,
                RunOutcome::Completed => Some(NeedsKind::Finished),
                RunOutcome::CompletedWithFailures | RunOutcome::Failed => Some(NeedsKind::RunFailed),
            };
            if let Some(kind) = kind.filter(|_| at > seen(&key)) {
                push(kind, key, None, Some(run.id.clone()), None, run.script_label.clone(), at);
            }
        }
        needs.sort_by_key(|n| n.since_ms);

        // Activity.
        let mut activity: Vec<ActivityLine> = Vec::new();
        for t in &turns {
            activity.push(ActivityLine {
                at_ms: t.at_ms(),
                kind: ActivityKind::Turn,
                folder: None,
                title: t.conv_title.clone().unwrap_or_else(|| "chat".to_string()),
                summary: t.thread.clone().unwrap_or_else(|| t.prompt_preview.clone()),
                files: t.files,
                kept: t.kept,
                reverted: t.reverted,
                outcome: t.status.label().to_string(),
                cost_usd: None,
                conv_id: t.conv_id.clone(),
                run_id: None,
            });
        }
        for (tag, run) in &swarm_runs {
            activity.push(ActivityLine {
                at_ms: swarm_at_ms(run),
                kind: ActivityKind::SwarmRun,
                folder: tag.clone(),
                title: run.script_label.clone(),
                summary: if run.message.is_empty() {
                    format!("{}/{} agents", run.completed_count(), run.agents.len())
                } else {
                    run.message.clone()
                },
                files: run.agents.iter().map(|a| a.modified_files.len()).sum(),
                kept: 0,
                reverted: 0,
                outcome: run.outcome.label().to_string(),
                cost_usd: Some(run.cost_usd),
                conv_id: None,
                run_id: Some(run.id.clone()),
            });
        }
        for run in &seed.runs {
            let done = run
                .agents
                .iter()
                .filter(|a| matches!(a.status, crate::swarm::models::AgentStatus::Completed))
                .count();
            activity.push(ActivityLine {
                at_ms: run.updated_at * 1000,
                kind: ActivityKind::CliRun,
                folder: multi.then(|| run.folder.clone()),
                title: run.script.clone(),
                summary: if run.message.is_empty() {
                    format!("{} · {done}/{} agents", run.phase, run.agents.len())
                } else {
                    run.message.clone()
                },
                files: run.agents.iter().map(|a| a.modified_files.len()).sum(),
                kept: 0,
                reverted: 0,
                outcome: run.state(now_secs).to_string(),
                cost_usd: Some(run.cost_usd),
                conv_id: None,
                run_id: Some(run.id.clone()),
            });
        }
        activity.sort_by(|a, b| b.at_ms.cmp(&a.at_ms));
        activity.truncate(MAX_ACTIVITY);

        // Where I stand.
        let thread = turns
            .iter()
            .filter(|t| t.thread.is_some())
            .max_by_key(|t| t.at_ms())
            .map(|t| {
                (
                    t.thread.clone().unwrap_or_default(),
                    t.conv_title.clone().unwrap_or_else(|| "chat".to_string()),
                    t.at_ms(),
                )
            });
        let mut newest_per_conv: HashMap<&str, &TurnDigest> = HashMap::new();
        for t in turns.iter().filter(|t| t.annotated) {
            let conv = t.conv_id.as_deref().unwrap_or(&t.turn_id);
            match newest_per_conv.get(conv) {
                Some(prev) if prev.at_ms() >= t.at_ms() => {}
                _ => {
                    newest_per_conv.insert(conv, t);
                }
            }
        }
        let mut latest: Vec<&TurnDigest> = newest_per_conv.into_values().collect();
        latest.sort_by(|a, b| b.at_ms().cmp(&a.at_ms()));
        // Pinned and dismissed questions are not open questions any more.
        let follow_ups_file = read_follow_ups(&card_dir).unwrap_or_default();
        let settled: HashSet<&str> = follow_ups_file
            .pinned
            .iter()
            .map(|p| p.text.as_str())
            .chain(follow_ups_file.dismissed.iter().map(|d| d.text.as_str()))
            .collect();
        let mut open_questions: Vec<String> = Vec::new();
        for t in latest {
            for q in &t.open_questions {
                if !settled.contains(q.as_str()) && !open_questions.contains(q) {
                    open_questions.push(q.clone());
                }
            }
        }
        open_questions.truncate(MAX_QUESTIONS);
        // An agent can only claim a pin is done, from a turn newer than the
        // pin and the user's last "not done".
        let follow_ups: Vec<FollowUp> = follow_ups_file
            .pinned
            .iter()
            .map(|p| FollowUp {
                id: p.id.clone(),
                text: p.text.clone(),
                done_claimed: turns.iter().any(|t| {
                    t.at_ms() > p.claim_floor_ms() && t.follow_ups_done.iter().any(|d| d == &p.id)
                }),
            })
            .collect();
        let standing = Standing {
            note: read_note(&card_dir),
            thread,
            open_questions,
        };

        // Today (local date).
        let today_date = chrono::Local::now().date_naive();
        let is_today = |ms: i64| {
            chrono::Local
                .timestamp_millis_opt(ms)
                .single()
                .map(|d| d.date_naive())
                == Some(today_date)
        };
        let mut today = Today {
            turns: turns.iter().filter(|t| is_today(t.started_ms)).count(),
            ..Today::default()
        };
        for (_, run) in swarm_runs.iter().filter(|(_, r)| is_today(r.started_at * 1000)) {
            today.runs += 1;
            today.cost_usd += run.cost_usd;
        }
        for run in seed.runs.iter().filter(|r| is_today(r.started_at * 1000)) {
            today.runs += 1;
            today.cost_usd += run.cost_usd;
        }

        let mut last_activity_ms = activity.first().map(|a| a.at_ms).unwrap_or(0);
        for (status, _) in &seed.beacons {
            last_activity_ms = last_activity_ms.max(status.ended_ms.unwrap_or(0));
        }
        if live.is_live() {
            last_activity_ms = now_ms;
        }
        // A running turn has no response yet: only ended turns count. The
        // beacons cover a turn whose `turn_end` is not in HISTORY yet.
        let mut last_response_ms = turns.iter().filter_map(|t| t.ended_ms).max().unwrap_or(0);
        for (status, _) in &seed.beacons {
            for conv in &status.conversations {
                last_response_ms = last_response_ms.max(conv.last_turn_end_ms.unwrap_or(0));
            }
        }
        if !live.is_live() && needs.is_empty() && !in_window(last_activity_ms) {
            return None;
        }
        Some(ProjectCard {
            key: seed.key,
            name: seed.name,
            card_dir,
            state_root: seed.state_root,
            roots: seed.roots,
            live,
            needs_you: needs,
            activity,
            standing,
            today,
            last_activity_ms,
            last_response_ms,
            follow_ups,
        })
    }
}

fn swarm_at_ms(run: &SwarmRunRecord) -> i64 {
    run.ended_at.unwrap_or(run.started_at) * 1000
}

fn pending_reviews(state_root: &Path) -> Vec<PendingReview> {
    let dir = state_root.join(".gaviero").join("turns").join("pending");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<PendingReview> = entries
        .flatten()
        .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("json"))
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .filter_map(|text| serde_json::from_str(&text).ok())
        .collect();
    out.sort_by_key(|r| r.set.ended_at_ms);
    out
}

/// A host target as a card seed: a `.gaviero-workspace` file's folders, or
/// a folder. None when it no longer exists.
fn resolve_target<'a>(key: &Path) -> Option<Seed<'a>> {
    if is_workspace_file(key) {
        let workspace = Workspace::load(key).ok()?;
        let base = key.parent().unwrap_or(Path::new("."));
        let roots: Vec<PathBuf> = workspace
            .roots()
            .iter()
            .map(|r| if r.is_absolute() { canonical(r) } else { canonical(&base.join(r)) })
            .collect();
        let state_root = roots.first()?.clone();
        Some(Seed {
            key: key.to_path_buf(),
            name: key
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default(),
            state_root,
            roots,
            beacons: Vec::new(),
            runs: Vec::new(),
        })
    } else if key.is_dir() {
        Some(Seed {
            key: key.to_path_buf(),
            name: display_name(key),
            state_root: key.to_path_buf(),
            roots: vec![key.to_path_buf()],
            beacons: Vec::new(),
            runs: Vec::new(),
        })
    } else {
        None
    }
}

fn display_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| path.display().to_string())
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path)
        .map(|p| crate::util::fs::simplify_path(&p))
        .unwrap_or_else(|_| path.to_path_buf())
}
