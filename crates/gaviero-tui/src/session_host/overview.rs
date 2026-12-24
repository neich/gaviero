//! The pinned Overview tab: always the first tab of the session host, never
//! closed or moved, reached with Alt+Left/Right (they wrap through it) or
//! Alt+Home. It shows core's `overview::Board` — every gaviero project on
//! the machine: a "needs you" strip (waits, reviews, failed runs, finishes
//! not seen yet), then one card per project (live state, recent activity,
//! where the user stands).
//!
//! The board is built on a background thread ([`spawn_refresh`]) every
//! [`REFRESH_EVERY`] and on request, and arrives as `HostEvent::Overview`;
//! drawing ([`render`]) only reads it. Navigation, jumps and seen marks are
//! pure functions here so the host's glue stays thin.
//!
//! **Summaries.** A card shows its project's recent work in plain language:
//! one line per segment — the latest stretch of work since a `/reset`, plus
//! up to four earlier ones from the 48 h before it, from any conversation —
//! each naming its conversation, merged with the swarm and CLI runs of that
//! window. A model writes them (core `overview::summary`, default
//! `claude:sonnet`) on a thread of their own ([`spawn_summarizer`]), only
//! while the Overview is on screen, once per segment and new turns; each
//! arrives as `HostEvent::OverviewSummary`. Until then, and when a project
//! turns them off, the card keeps its literal activity lines.
//!
//! `s` opens the summary view of the selected row's project: each segment's
//! summary, with core's `overview::Recap` details for it (turns, decisions,
//! open questions, next steps) folded under Space, built once by the board
//! thread when asked and delivered as `HostEvent::OverviewRecap`.
//!
//! `f` opens the follow-ups view of the selected row's project: the user's
//! pinned items (core `overview::FollowUpsFile`, at most five, each put into
//! every new chat of the project), then the agents' open questions. `p`
//! pins or unpins, `d` closes a pin or dismisses a question, `x` says an
//! agent's "done" claim is wrong. Only the host writes the file
//! ([`OverviewAction::FollowUp`]).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc as std_mpsc;
use std::time::Duration;

use chrono::TimeZone;
use gaviero_core::history::TurnStatus;
use gaviero_core::overview::{
    ActivityKind, ActivityLine, Board, FollowUp, FollowUpEdit, NeedsKind, NeedsYou, OverviewCache,
    OverviewInputs, ProjectCard, ProjectSummary, Recap, SegmentRecap, SummaryConfig, SummaryItem,
    SummaryJob, SummaryState, SummaryStore, WINDOW_MS,
};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use tokio::sync::mpsc::UnboundedSender;

use super::Chord;
use crate::widgets::tabs::{TabBadge, TabBadges};

/// How often the board is rebuilt without being asked.
pub(crate) const REFRESH_EVERY: Duration = Duration::from_secs(2);
/// The tab's label.
pub(crate) const LABEL: &str = "Overview";
/// Activity lines a collapsed card shows.
const COLLAPSED_ACTIVITY: usize = 3;

const AMBER: Color = Color::Rgb(204, 204, 0);
const BLUE: Color = Color::Rgb(51, 136, 255);
const GREEN: Color = Color::Rgb(0, 204, 0);
const DIM: Color = Color::Rgb(157, 165, 180);
const TEXT: Color = Color::Rgb(220, 223, 228);
const HEAD: Color = Color::Rgb(229, 192, 123);
const SELECTED_BG: Color = Color::Rgb(55, 60, 70);

/// Where the user is on the tab bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Place {
    Overview,
    Tab(usize),
}

/// Alt+Left (`forward == false`) / Alt+Right from `place` over `n` session
/// tabs: the Overview sits before the first tab and after the last.
pub(crate) fn step(place: Place, n: usize, forward: bool) -> Place {
    if n == 0 {
        return Place::Overview;
    }
    match (place, forward) {
        (Place::Overview, true) => Place::Tab(0),
        (Place::Overview, false) => Place::Tab(n - 1),
        (Place::Tab(i), true) if i + 1 >= n => Place::Overview,
        (Place::Tab(i), true) => Place::Tab(i + 1),
        (Place::Tab(0), false) => Place::Overview,
        (Place::Tab(i), false) => Place::Tab(i - 1),
    }
}

/// The tab-bar index of a place: the Overview is index 0.
pub(crate) fn bar_index(place: Place) -> usize {
    match place {
        Place::Overview => 0,
        Place::Tab(i) => i + 1,
    }
}

/// The place drawn at tab-bar index `index`.
pub(crate) fn place_at(index: usize) -> Place {
    match index {
        0 => Place::Overview,
        i => Place::Tab(i - 1),
    }
}

/// Chords that do nothing while the Overview is current: it is never moved,
/// closed or renamed.
pub(crate) fn blocked_on_overview(chord: Chord) -> bool {
    matches!(
        chord,
        Chord::MoveLeft | Chord::MoveRight | Chord::Close | Chord::Rename
    )
}

/// A key the Overview acts on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OverviewKey {
    Up,
    Down,
    PageUp,
    PageDown,
    Top,
    Bottom,
    Enter,
    Expand,
    Dismiss,
    Note,
    Refresh,
    /// `s`: open (or close) the summary view.
    Recap,
    /// Esc: leave the summary or follow-ups view.
    Back,
    /// `f`: open (or close) the follow-ups view.
    FollowUps,
    /// `p`: pin a question, or unpin a pinned item (follow-ups view).
    Pin,
    /// `x`: an agent's "done" claim on a pinned item is wrong.
    NotDone,
}

/// What the host does after an Overview key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum OverviewAction {
    None,
    Jump,
    Dismiss,
    Note,
    Refresh,
    /// The summary view opened: ask for its recap, and put its project's
    /// summaries first.
    Recap,
    /// `r` in the summary view: rebuild its recap and retry failed
    /// summaries now.
    RecapRebuild,
    /// Change a project's follow-ups file, then refresh.
    FollowUp { card_dir: PathBuf, edit: FollowUpEdit },
}

/// Rows a page key moves the follow-ups selection by.
const FOLLOW_UP_PAGE: usize = 5;

/// The follow-ups view of one project, while it is open. Its rows are read
/// from the board's card with `key` each time.
#[derive(Debug)]
pub(crate) struct FollowUpsView {
    pub key: PathBuf,
    pub name: String,
    pub card_dir: PathBuf,
    pub selected: usize,
}

/// One row of the follow-ups view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FollowUpRow {
    Pinned(FollowUp),
    Question(String),
}

/// Lines a page key scrolls the recap view by.
const RECAP_PAGE: usize = 10;

/// The summary view of one project, while it is open.
#[derive(Debug)]
pub(crate) struct RecapView {
    pub key: PathBuf,
    pub name: String,
    pub state_root: PathBuf,
    /// `None` until the refresh thread delivers it.
    pub recap: Option<Recap>,
    /// First drawn line; clamped when drawn.
    pub scroll: usize,
    /// Space: each segment's turns, decisions and next steps are shown.
    pub details: bool,
    /// The card's swarm and CLI runs when the view opened; those inside the
    /// segments' window are listed.
    pub runs: Vec<ActivityLine>,
}

/// One selectable row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Row {
    Need(usize),
    Card(usize),
}

/// A session-host SSH tab, shown as a host-only line (its gaviero runs on
/// another machine, so only the tab's badge state is known here).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RemoteTab {
    pub label: String,
    pub state: &'static str,
}

#[derive(Debug, Default)]
pub(crate) struct OverviewTab {
    pub board: Option<Board>,
    pub selected: usize,
    /// Expanded cards, by key.
    pub expanded: Vec<PathBuf>,
    /// The summary view, while open: drawn instead of the board.
    pub recap: Option<RecapView>,
    /// Each project's latest summary, by card key.
    pub summaries: HashMap<PathBuf, ProjectSummary>,
    /// The follow-ups view, while open: drawn instead of the board.
    pub follow_ups: Option<FollowUpsView>,
}

impl OverviewTab {
    /// A recap for the open view's project; any other is stale and dropped.
    pub(crate) fn set_recap(&mut self, recap: Recap) {
        if let Some(view) = self.recap.as_mut().filter(|v| v.key == recap.card_key) {
            view.recap = Some(recap);
        }
    }

    /// A project's newest summary.
    pub(crate) fn set_summary(&mut self, summary: ProjectSummary) {
        self.summaries.insert(summary.card_key.clone(), summary);
    }

    /// Enter while the recap view is open: the project it shows — its card
    /// on the current board, else open its target. `None` when no recap
    /// view is open.
    pub(crate) fn jump_for_recap(&self, tabs: &[TabInfo]) -> Option<Jump> {
        let view = self.recap.as_ref()?;
        let card = self
            .board
            .as_ref()
            .and_then(|b| b.cards.iter().find(|c| c.key == view.key));
        Some(match card {
            Some(card) => jump_for_card(card, tabs),
            None => Jump::Open(view.key.clone()),
        })
    }

    /// Keys while the recap view is open: scroll, leave, rebuild, jump.
    fn on_recap_key(&mut self, key: OverviewKey) -> OverviewAction {
        let Some(view) = self.recap.as_mut() else {
            return OverviewAction::None;
        };
        match key {
            OverviewKey::Up => view.scroll = view.scroll.saturating_sub(1),
            OverviewKey::Down => view.scroll = view.scroll.saturating_add(1),
            OverviewKey::PageUp => view.scroll = view.scroll.saturating_sub(RECAP_PAGE),
            OverviewKey::PageDown => view.scroll = view.scroll.saturating_add(RECAP_PAGE),
            OverviewKey::Top => view.scroll = 0,
            OverviewKey::Bottom => view.scroll = usize::MAX,
            OverviewKey::Back | OverviewKey::Recap => self.recap = None,
            OverviewKey::Refresh => return OverviewAction::RecapRebuild,
            OverviewKey::Enter => return OverviewAction::Jump,
            OverviewKey::Expand => view.details = !view.details,
            OverviewKey::Dismiss
            | OverviewKey::Note
            | OverviewKey::FollowUps
            | OverviewKey::Pin
            | OverviewKey::NotDone => {}
        }
        OverviewAction::None
    }

    /// The follow-ups view's rows: pinned items first, then the card's open
    /// questions. Empty when no view is open or its card left the board.
    pub(crate) fn follow_up_rows(&self) -> Vec<FollowUpRow> {
        let Some(view) = &self.follow_ups else {
            return Vec::new();
        };
        let Some(card) = self
            .board
            .as_ref()
            .and_then(|b| b.cards.iter().find(|c| c.key == view.key))
        else {
            return Vec::new();
        };
        card.follow_ups
            .iter()
            .cloned()
            .map(FollowUpRow::Pinned)
            .chain(card.standing.open_questions.iter().cloned().map(FollowUpRow::Question))
            .collect()
    }

    /// Keys while the follow-ups view is open.
    fn on_follow_ups_key(&mut self, key: OverviewKey) -> OverviewAction {
        let rows = self.follow_up_rows();
        let Some(view) = self.follow_ups.as_mut() else {
            return OverviewAction::None;
        };
        let last = rows.len().saturating_sub(1);
        let row = rows.get(view.selected).cloned();
        let edit = |edit: FollowUpEdit| OverviewAction::FollowUp {
            card_dir: view.card_dir.clone(),
            edit,
        };
        match key {
            OverviewKey::Up => view.selected = view.selected.saturating_sub(1),
            OverviewKey::Down => view.selected = (view.selected + 1).min(last),
            OverviewKey::PageUp => view.selected = view.selected.saturating_sub(FOLLOW_UP_PAGE),
            OverviewKey::PageDown => view.selected = (view.selected + FOLLOW_UP_PAGE).min(last),
            OverviewKey::Top => view.selected = 0,
            OverviewKey::Bottom => view.selected = last,
            OverviewKey::Pin => {
                return match row {
                    Some(FollowUpRow::Question(text)) => edit(FollowUpEdit::Pin { text }),
                    Some(FollowUpRow::Pinned(f)) => edit(FollowUpEdit::Unpin { id: f.id }),
                    None => OverviewAction::None,
                };
            }
            OverviewKey::Dismiss => {
                return match row {
                    Some(FollowUpRow::Question(text)) => edit(FollowUpEdit::Dismiss { text }),
                    Some(FollowUpRow::Pinned(f)) => edit(FollowUpEdit::Close { id: f.id }),
                    None => OverviewAction::None,
                };
            }
            OverviewKey::NotDone => {
                return match row {
                    Some(FollowUpRow::Pinned(f)) if f.done_claimed => {
                        edit(FollowUpEdit::NotDone { id: f.id })
                    }
                    _ => OverviewAction::None,
                };
            }
            OverviewKey::Refresh => return OverviewAction::Refresh,
            OverviewKey::Back | OverviewKey::FollowUps => self.follow_ups = None,
            OverviewKey::Enter | OverviewKey::Expand | OverviewKey::Recap | OverviewKey::Note => {}
        }
        OverviewAction::None
    }

    pub(crate) fn rows(&self) -> Vec<Row> {
        let Some(board) = &self.board else {
            return Vec::new();
        };
        (0..board.needs_you.len())
            .map(Row::Need)
            .chain((0..board.cards.len()).map(Row::Card))
            .collect()
    }

    /// A new board; the selection stays on the same item when it still
    /// exists, else on the same position.
    pub(crate) fn set_board(&mut self, board: Board) {
        let keep = self.selected_key();
        self.board = Some(board);
        let rows = self.rows();
        if let Some(key) = keep
            && let Some(i) = rows.iter().position(|r| self.row_key(*r).as_ref() == Some(&key))
        {
            self.selected = i;
        }
        self.selected = self.selected.min(rows.len().saturating_sub(1));
        let follow_up_rows = self.follow_up_rows().len();
        if let Some(view) = self.follow_ups.as_mut() {
            view.selected = view.selected.min(follow_up_rows.saturating_sub(1));
        }
    }

    fn row_key(&self, row: Row) -> Option<String> {
        let board = self.board.as_ref()?;
        match row {
            Row::Need(i) => board.needs_you.get(i).map(|n| format!("need {}", n.item_key)),
            Row::Card(i) => board
                .cards
                .get(i)
                .map(|c| format!("card {}", c.key.display())),
        }
    }

    fn selected_key(&self) -> Option<String> {
        self.rows()
            .get(self.selected)
            .and_then(|r| self.row_key(*r))
    }

    pub(crate) fn selected_row(&self) -> Option<Row> {
        self.rows().get(self.selected).copied()
    }

    pub(crate) fn selected_need(&self) -> Option<&NeedsYou> {
        match self.selected_row()? {
            Row::Need(i) => self.board.as_ref()?.needs_you.get(i),
            Row::Card(_) => None,
        }
    }

    pub(crate) fn selected_card(&self) -> Option<&ProjectCard> {
        let board = self.board.as_ref()?;
        match self.selected_row()? {
            Row::Card(i) => board.cards.get(i),
            Row::Need(i) => {
                let key = &board.needs_you.get(i)?.card_key;
                board.cards.iter().find(|c| &c.key == key)
            }
        }
    }

    pub(crate) fn on_key(&mut self, key: OverviewKey) -> OverviewAction {
        if self.follow_ups.is_some() {
            return self.on_follow_ups_key(key);
        }
        if self.recap.is_some() {
            return self.on_recap_key(key);
        }
        let n = self.rows().len();
        let last = n.saturating_sub(1);
        match key {
            OverviewKey::Up => self.selected = self.selected.saturating_sub(1),
            OverviewKey::Down => self.selected = (self.selected + 1).min(last),
            OverviewKey::PageUp => self.selected = self.selected.saturating_sub(5),
            OverviewKey::PageDown => self.selected = (self.selected + 5).min(last),
            OverviewKey::Top => self.selected = 0,
            OverviewKey::Bottom => self.selected = last,
            OverviewKey::Expand => {
                if let Some(key) = self.selected_card().map(|c| c.key.clone()) {
                    if let Some(i) = self.expanded.iter().position(|k| *k == key) {
                        self.expanded.remove(i);
                    } else {
                        self.expanded.push(key);
                    }
                }
            }
            OverviewKey::Enter => return OverviewAction::Jump,
            OverviewKey::Dismiss => return OverviewAction::Dismiss,
            OverviewKey::Note => return OverviewAction::Note,
            OverviewKey::Refresh => return OverviewAction::Refresh,
            OverviewKey::Recap => {
                let Some(card) = self.selected_card() else {
                    return OverviewAction::None;
                };
                self.recap = Some(RecapView {
                    key: card.key.clone(),
                    name: card.name.clone(),
                    state_root: card.state_root.clone(),
                    recap: None,
                    scroll: 0,
                    details: false,
                    runs: card
                        .activity
                        .iter()
                        .filter(|a| a.kind != ActivityKind::Turn)
                        .cloned()
                        .collect(),
                });
                return OverviewAction::Recap;
            }
            OverviewKey::FollowUps => {
                if let Some(card) = self.selected_card() {
                    self.follow_ups = Some(FollowUpsView {
                        key: card.key.clone(),
                        name: card.name.clone(),
                        card_dir: card.card_dir.clone(),
                        selected: 0,
                    });
                }
            }
            OverviewKey::Back | OverviewKey::Pin | OverviewKey::NotDone => {}
        }
        OverviewAction::None
    }

    /// The tab's two count badges: waits and failures (amber), then reviews
    /// and finishes (blue). A digit each, `+` above nine.
    pub(crate) fn badges(&self) -> TabBadges {
        let Some(board) = &self.board else {
            return [None, None];
        };
        let alerts = board.needs_you.iter().filter(|n| n.kind.is_alert()).count();
        let others = board.needs_you.len() - alerts;
        let badge = |n: usize, colour| {
            (n > 0).then(|| TabBadge {
                letter: count_char(n),
                colour,
            })
        };
        [badge(alerts, AMBER), badge(others, BLUE)]
    }
}

fn count_char(n: usize) -> char {
    if n > 9 {
        '+'
    } else {
        char::from_digit(n as u32, 10).unwrap_or('+')
    }
}

/// A session tab as the jump logic sees it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TabInfo {
    /// The child's pid (a local gaviero or a shell).
    pub pid: Option<u32>,
    /// A local gaviero tab's target, canonical.
    pub local: Option<PathBuf>,
    pub shell: bool,
}

/// Where Enter takes the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Jump {
    /// Make tab `index` current; for a conversation, focus it there.
    Tab { index: usize, conv: Option<String> },
    /// The project is not open: open it in a new tab.
    Open(PathBuf),
    /// Its gaviero runs in another terminal.
    Elsewhere(u32),
    /// A run with no tab to go to: show what is known about it.
    Details(String),
    Nothing,
}

/// Enter on a "needs you" item. `parents(pid)` lists a process's ancestors
/// (`platform::parent_pids`).
pub(crate) fn jump_for_need(
    need: &NeedsYou,
    card: Option<&ProjectCard>,
    tabs: &[TabInfo],
    parents: impl Fn(u32) -> Vec<u32>,
) -> Jump {
    if need.run_id.is_some() && need.conv_id.is_none() {
        // A `gaviero-cli` run: the shell tab it runs in, when one of the
        // shells is its ancestor.
        if let Some(pid) = need.pid {
            let chain = parents(pid);
            if let Some(index) = tabs
                .iter()
                .position(|t| t.shell && t.pid.is_some_and(|p| chain.contains(&p)))
            {
                return Jump::Tab { index, conv: None };
            }
            return Jump::Details(need.run_id.clone().unwrap_or_default());
        }
        return card.map_or(Jump::Nothing, |c| jump_for_card(c, tabs));
    }
    if let Some(pid) = need.pid
        && let Some(index) = tabs.iter().position(|t| t.pid == Some(pid))
    {
        return Jump::Tab {
            index,
            conv: need.conv_id.clone(),
        };
    }
    match card {
        Some(c) => jump_for_card(c, tabs),
        None => Jump::Nothing,
    }
}

/// Enter on a project card.
pub(crate) fn jump_for_card(card: &ProjectCard, tabs: &[TabInfo]) -> Jump {
    if let Some(index) = tabs.iter().position(|t| {
        t.pid
            .is_some_and(|p| card.live.instances.iter().any(|i| i.pid == p))
    }) {
        return Jump::Tab { index, conv: None };
    }
    if let Some(index) = tabs
        .iter()
        .position(|t| t.local.as_deref() == Some(card.key.as_path()))
    {
        return Jump::Tab { index, conv: None };
    }
    if let Some(instance) = card.live.instances.first() {
        return Jump::Elsewhere(instance.pid);
    }
    Jump::Open(card.key.clone())
}

/// Mark as seen, at `now_ms`, every dismissable item of the card `card_key`
/// (the user is on its tab). True when a mark changed.
pub(crate) fn stamp_card_seen(
    seen: &mut BTreeMap<String, i64>,
    board: &Board,
    card_key: &Path,
    now_ms: i64,
) -> bool {
    let mut changed = false;
    for need in board
        .needs_you
        .iter()
        .filter(|n| n.card_key == card_key && n.kind.is_dismissable())
    {
        seen.insert(need.item_key.clone(), now_ms);
        changed = true;
    }
    changed
}

/// Forget marks older than the board's window.
pub(crate) fn prune_seen(seen: &mut BTreeMap<String, i64>, now_ms: i64) {
    seen.retain(|_, at| now_ms - *at <= WINDOW_MS);
}

/// What one build reads from the host.
#[derive(Clone, Debug, Default)]
pub(crate) struct RefreshRequest {
    pub targets: Vec<PathBuf>,
    pub seen: BTreeMap<String, i64>,
    pub seen_since_ms: i64,
}

/// What the host asks the refresh thread for.
#[derive(Clone, Debug)]
pub(crate) enum OverviewRequest {
    /// Rebuild the board with these inputs (kept for the periodic rebuilds).
    Board(RefreshRequest),
    /// Build one project's recap (core `overview::build_recap`).
    Recap {
        key: PathBuf,
        name: String,
        state_root: PathBuf,
    },
}

/// The board-building thread: rebuilds on every board request and every
/// [`REFRESH_EVERY`], with the last request's inputs, and sends each board
/// to the host loop; builds a recap on each recap request, without a board.
/// After a board, every card whose chat activity moved is handed to the
/// summary thread (`summaries`). Stops when the host drops its sender.
pub(crate) fn spawn_refresh(
    tx: UnboundedSender<super::HostEvent>,
    summaries: Option<std_mpsc::Sender<SummaryRequest>>,
) -> Option<std_mpsc::Sender<OverviewRequest>> {
    let (req_tx, req_rx) = std_mpsc::channel::<OverviewRequest>();
    std::thread::Builder::new()
        .name("gaviero-overview".into())
        .spawn(move || {
            let mut cache = OverviewCache::new();
            let mut last = RefreshRequest::default();
            let status_dir = gaviero_core::instance_status::StatusDir::machine_default();
            let runs = gaviero_core::swarm::live_run::CliRunStore::machine_default();
            let mut marks: HashMap<PathBuf, i64> = HashMap::new();
            loop {
                let mut recaps: Vec<(PathBuf, String, PathBuf)> = Vec::new();
                let mut board = true;
                match req_rx.recv_timeout(REFRESH_EVERY) {
                    Ok(OverviewRequest::Board(req)) => last = req,
                    Ok(OverviewRequest::Recap { key, name, state_root }) => {
                        recaps.push((key, name, state_root));
                        board = false;
                    }
                    Err(std_mpsc::RecvTimeoutError::Timeout) => {}
                    Err(std_mpsc::RecvTimeoutError::Disconnected) => return,
                }
                while let Ok(req) = req_rx.try_recv() {
                    match req {
                        OverviewRequest::Board(req) => {
                            last = req;
                            board = true;
                        }
                        OverviewRequest::Recap { key, name, state_root } => {
                            recaps.push((key, name, state_root));
                        }
                    }
                }
                for (key, name, state_root) in recaps {
                    let now = gaviero_core::instance_status::now_ms();
                    let recap = gaviero_core::overview::build_recap(&key, &name, &state_root, now);
                    if tx.send(super::HostEvent::OverviewRecap(Box::new(recap))).is_err() {
                        return;
                    }
                }
                if !board {
                    continue;
                }
                let now = gaviero_core::instance_status::now_ms();
                let inputs = OverviewInputs {
                    beacons: status_dir.as_ref().map(|d| d.list(now)).unwrap_or_default(),
                    cli_runs: runs.as_ref().map(|r| r.list()).unwrap_or_default(),
                    targets: last.targets.clone(),
                    seen: last.seen.clone(),
                    seen_since_ms: last.seen_since_ms,
                };
                let board = cache.build(&inputs, now);
                if let Some(summaries) = &summaries {
                    for request in summary_requests(&board, &mut marks) {
                        let _ = summaries.send(request);
                    }
                }
                if tx.send(super::HostEvent::Overview(Box::new(board))).is_err() {
                    return;
                }
            }
        })
        .ok()?;
    Some(req_tx)
}

/// A card's chat activity mark: its newest turn's time. It moves when a
/// turn starts or ends, so the summary is re-planned then and only then
/// (a live card's `last_activity_ms` moves on every build).
fn chat_mark(card: &ProjectCard) -> i64 {
    card.activity
        .iter()
        .filter(|a| a.kind == ActivityKind::Turn)
        .map(|a| a.at_ms)
        .max()
        .unwrap_or(0)
}

/// A summary request for every card first seen, or whose [`chat_mark`]
/// moved since `marks`.
fn summary_requests(board: &Board, marks: &mut HashMap<PathBuf, i64>) -> Vec<SummaryRequest> {
    let mut out = Vec::new();
    for card in &board.cards {
        let mark = chat_mark(card);
        if marks.get(&card.key) == Some(&mark) {
            continue;
        }
        marks.insert(card.key.clone(), mark);
        out.push(SummaryRequest::Project {
            key: card.key.clone(),
            name: card.name.clone(),
            state_root: card.state_root.clone(),
            focus: false,
            force: false,
        });
    }
    out
}

// ── Summaries ───────────────────────────────────────────────────

/// What the summary thread is asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SummaryRequest {
    /// Whether the Overview is on screen: model calls are made only while
    /// it is.
    Visible(bool),
    /// Compare a project's segments with the cache, send its summary and
    /// queue the model calls that are due. `focus`: its summary view is
    /// open, so its calls go first. `force`: retry failed segments now.
    Project {
        key: PathBuf,
        name: String,
        state_root: PathBuf,
        focus: bool,
        force: bool,
    },
}

/// The summary thread's state: which projects it knows, what is queued,
/// and what it already tried.
pub(crate) struct SummaryWorker {
    store: SummaryStore,
    visible: bool,
    focus: Option<PathBuf>,
    /// Card key → (name, state root).
    projects: HashMap<PathBuf, (String, PathBuf)>,
    queue: Vec<SummaryJob>,
    /// (card, segment id, content key) already sent to the model by this
    /// thread: never again unless forced, so a cache that cannot be written
    /// cannot loop.
    attempted: HashSet<(PathBuf, String, String)>,
}

impl SummaryWorker {
    pub(crate) fn new(store: SummaryStore) -> Self {
        Self {
            store,
            visible: false,
            focus: None,
            projects: HashMap::new(),
            queue: Vec::new(),
            attempted: HashSet::new(),
        }
    }

    pub(crate) fn store(&self) -> &SummaryStore {
        &self.store
    }

    /// A model call is due now.
    pub(crate) fn can_run(&self) -> bool {
        self.visible && !self.queue.is_empty()
    }

    /// Take one request; a project request returns its summary to show.
    pub(crate) fn handle(&mut self, request: SummaryRequest, now_ms: i64) -> Option<ProjectSummary> {
        match request {
            SummaryRequest::Visible(visible) => {
                self.visible = visible;
                None
            }
            SummaryRequest::Project {
                key,
                name,
                state_root,
                focus,
                force,
            } => {
                if focus {
                    self.focus = Some(key.clone());
                }
                if force {
                    self.attempted.retain(|(card, _, _)| *card != key);
                }
                self.projects.insert(key.clone(), (name, state_root));
                self.plan(&key, force, now_ms)
            }
        }
    }

    fn plan(&mut self, key: &Path, force: bool, now_ms: i64) -> Option<ProjectSummary> {
        let (name, state_root) = self.projects.get(key)?.clone();
        let config = SummaryConfig::for_project(&state_root);
        let (summary, jobs) = gaviero_core::overview::summary::plan_summary(
            &self.store,
            key,
            &name,
            &state_root,
            &config,
            now_ms,
            force,
        );
        self.queue.retain(|j| j.card_key != key);
        let attempted = &self.attempted;
        self.queue.extend(jobs.into_iter().filter(|j| {
            !attempted.contains(&(j.card_key.clone(), j.id.clone(), j.content_key.clone()))
        }));
        Some(summary)
    }

    /// The next model call, while the Overview is on screen: the focused
    /// project's newest segment, else the newest segment of any project.
    pub(crate) fn next_job(&mut self) -> Option<SummaryJob> {
        if !self.visible {
            return None;
        }
        let pick = self
            .queue
            .iter()
            .enumerate()
            .max_by_key(|(_, j)| (Some(&j.card_key) == self.focus.as_ref(), j.end_ms))
            .map(|(i, _)| i)?;
        let job = self.queue.remove(pick);
        self.attempted
            .insert((job.card_key.clone(), job.id.clone(), job.content_key.clone()));
        Some(job)
    }

    /// Store a call's result and return the project's summary afresh.
    pub(crate) fn finish(
        &mut self,
        job: &SummaryJob,
        result: Result<(String, String), String>,
        now_ms: i64,
    ) -> Option<ProjectSummary> {
        if let Err(e) = gaviero_core::overview::summary::record_summary(&self.store, job, result, now_ms) {
            tracing::warn!("overview summary cache: {e:#}");
        }
        self.plan(&job.card_key, false, now_ms)
    }
}

/// The summary thread: plans each requested project against the cache and
/// sends its summary at once (`HostEvent::OverviewSummary`); while the
/// Overview is on screen, makes the queued model calls one at a time
/// ([`SummaryWorker::next_job`]) and sends each project's summary again as
/// its segments land. None when there is no data folder for the cache.
/// Stops when every sender is dropped.
pub(crate) fn spawn_summarizer(
    tx: UnboundedSender<super::HostEvent>,
) -> Option<std_mpsc::Sender<SummaryRequest>> {
    let store = SummaryStore::machine_default()?;
    let (req_tx, req_rx) = std_mpsc::channel::<SummaryRequest>();
    std::thread::Builder::new()
        .name("gaviero-overview-summary".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(runtime) => runtime,
                Err(e) => {
                    tracing::warn!("overview summaries: no runtime: {e}");
                    return;
                }
            };
            let mut worker = SummaryWorker::new(store);
            let send = |summary: Option<ProjectSummary>| match summary {
                Some(s) => tx.send(super::HostEvent::OverviewSummary(Box::new(s))).is_ok(),
                None => true,
            };
            loop {
                let first = if worker.can_run() {
                    match req_rx.try_recv() {
                        Ok(request) => Some(request),
                        Err(std_mpsc::TryRecvError::Empty) => None,
                        Err(std_mpsc::TryRecvError::Disconnected) => return,
                    }
                } else {
                    match req_rx.recv() {
                        Ok(request) => Some(request),
                        Err(_) => return,
                    }
                };
                let pending = first.into_iter().chain(std::iter::from_fn(|| req_rx.try_recv().ok()));
                for request in pending.collect::<Vec<_>>() {
                    let now = gaviero_core::instance_status::now_ms();
                    if !send(worker.handle(request, now)) {
                        return;
                    }
                }
                let Some(job) = worker.next_job() else {
                    continue;
                };
                let cwd = worker.store().dir().to_path_buf();
                let result = runtime
                    .block_on(gaviero_core::overview::summary::summarize(&job, &cwd))
                    .map_err(|e| format!("{e:#}"));
                if let Err(error) = &result {
                    tracing::warn!(segment = %job.id, model = %job.model, "overview summary failed: {error}");
                }
                let now = gaviero_core::instance_status::now_ms();
                if !send(worker.finish(&job, result, now)) {
                    return;
                }
            }
        })
        .ok()?;
    Some(req_tx)
}

// ── Drawing ─────────────────────────────────────────────────────

type Segment = (String, Style);

struct DrawLine {
    segments: Vec<Segment>,
    row: Option<usize>,
}

fn line(segments: Vec<Segment>, row: Option<usize>) -> DrawLine {
    DrawLine { segments, row }
}

fn plain(text: impl Into<String>, style: Style) -> Segment {
    (text.into(), style)
}

/// `now`, `5m`, `3h`, `2d`.
fn age(now_ms: i64, at_ms: i64) -> String {
    let secs = ((now_ms - at_ms) / 1000).max(0);
    match secs {
        0..=59 => "now".to_string(),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86_399 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86_400),
    }
}

fn clock(at_ms: i64) -> String {
    chrono::Local
        .timestamp_millis_opt(at_ms)
        .single()
        .map(|t| t.format("%H:%M").to_string())
        .unwrap_or_else(|| "--:--".to_string())
}

fn need_style(kind: NeedsKind) -> Style {
    Style::default().fg(if kind.is_alert() { AMBER } else { BLUE })
}

fn activity_text(a: &ActivityLine) -> String {
    let what = match a.kind {
        ActivityKind::Turn => format!("chat '{}'", a.title),
        ActivityKind::SwarmRun => format!("swarm '{}'", a.title),
        ActivityKind::CliRun => format!("cli '{}'", a.title),
    };
    let folder = a.folder.as_deref().map(|f| format!("[{f}] ")).unwrap_or_default();
    let mut out = format!("{} {folder}{what} — {}", clock(a.at_ms), a.summary);
    if a.files > 0 {
        out.push_str(&format!(" · {} file{}", a.files, if a.files == 1 { "" } else { "s" }));
        if a.kept + a.reverted > 0 {
            out.push_str(&format!(" ({} kept, {} reverted)", a.kept, a.reverted));
        }
    }
    if a.kind != ActivityKind::Turn || a.outcome != "complete" {
        out.push_str(&format!(" · {}", a.outcome));
    }
    if let Some(cost) = a.cost_usd.filter(|c| *c > 0.0) {
        out.push_str(&format!(" · ${cost:.2}"));
    }
    out
}

/// `14:05`, or `Sat 14:05` when `at_ms` is not on `day_of_ms`'s local date.
fn clock_on(at_ms: i64, day_of_ms: i64) -> String {
    let local = |ms: i64| chrono::Local.timestamp_millis_opt(ms).single();
    match (local(at_ms), local(day_of_ms)) {
        (Some(at), Some(day)) if at.date_naive() != day.date_naive() => at.format("%a %H:%M").to_string(),
        _ => clock(at_ms),
    }
}

/// A segment's time span: `14:05–15:30` today, `Sat 14:05–Sun 09:10`
/// across days, one time when it starts and ends in the same minute.
fn span(start_ms: i64, end_ms: i64, now_ms: i64) -> String {
    let start = clock_on(start_ms, now_ms);
    let end = clock_on(end_ms, start_ms);
    if clock(start_ms) == clock(end_ms) && !end.contains(' ') {
        start
    } else {
        format!("{start}–{end}")
    }
}

/// A summary item's card line: what the model wrote, else (dim) the
/// newest note or prompt with why there is no summary yet.
fn summary_item_line(item: &SummaryItem, now_ms: i64) -> Segment {
    let head = format!("    {} · '{}' — ", span(item.start_ms, item.end_ms, now_ms), item.title);
    match &item.state {
        SummaryState::Ready(s) => plain(format!("{head}{}", s.headline), Style::default().fg(TEXT)),
        SummaryState::Outdated(s) => plain(format!("{head}{} ↻", s.headline), Style::default().fg(TEXT)),
        SummaryState::Pending => plain(format!("{head}{} …", item.fallback), Style::default().fg(DIM)),
        SummaryState::Failed(_) => {
            plain(format!("{head}{} (no summary)", item.fallback), Style::default().fg(DIM))
        }
        SummaryState::Off => plain(format!("{head}{}", item.fallback), Style::default().fg(DIM)),
    }
}

/// A card's lines from its summary, newest first: one per segment, and the
/// card's swarm and CLI runs since the oldest segment began.
fn summary_card_lines(card: &ProjectCard, summary: &ProjectSummary, now_ms: i64) -> Vec<Segment> {
    let since = summary.since_ms().unwrap_or(i64::MAX);
    let mut lines: Vec<(i64, Segment)> = summary
        .items
        .iter()
        .map(|item| (item.end_ms, summary_item_line(item, now_ms)))
        .collect();
    lines.extend(
        card.activity
            .iter()
            .filter(|a| a.kind != ActivityKind::Turn && a.at_ms >= since)
            .map(|a| (a.at_ms, plain(format!("    {}", activity_text(a)), Style::default().fg(DIM)))),
    );
    lines.sort_by(|a, b| b.0.cmp(&a.0));
    lines.into_iter().map(|(_, line)| line).collect()
}

fn card_lines(
    card: &ProjectCard,
    summary: Option<&ProjectSummary>,
    row: usize,
    expanded: bool,
    now_ms: i64,
    out: &mut Vec<DrawLine>,
) {
    let live = &card.live;
    let mut head = vec![plain(format!("▸ {}", card.name), Style::default().fg(TEXT).add_modifier(Modifier::BOLD))];
    let mut state = |text: String, colour: Color| head.push(plain(format!("  {text}"), Style::default().fg(colour)));
    if live.working > 0 {
        state(format!("● {} working", live.working), GREEN);
    }
    if live.waiting > 0 {
        state(format!("◆ {} waiting", live.waiting), AMBER);
    }
    if live.review > 0 {
        state(format!("✓ {} review", live.review), BLUE);
    }
    if let Some(swarm) = &live.swarm {
        state(format!("⟳ swarm {}/{}", swarm.done, swarm.total), GREEN);
    }
    if live.runs_running > 0 {
        state(format!("⟳ {} cli run{}", live.runs_running, if live.runs_running == 1 { "" } else { "s" }), GREEN);
    }
    if !live.is_live() {
        state(format!("idle · {}", age(now_ms, card.last_activity_ms)), DIM);
    }
    let today = &card.today;
    if today.turns + today.runs > 0 {
        let mut t = format!("  · today {} turn{}", today.turns, if today.turns == 1 { "" } else { "s" });
        if today.runs > 0 {
            t.push_str(&format!(", {} run{}", today.runs, if today.runs == 1 { "" } else { "s" }));
        }
        if today.cost_usd > 0.0 {
            t.push_str(&format!(" ${:.2}", today.cost_usd));
        }
        head.push(plain(t, Style::default().fg(DIM)));
    }
    out.push(line(head, Some(row)));

    // The model's summary when the project has one, else the literal
    // activity lines.
    let body: Vec<Segment> = match summary.filter(|s| s.enabled && !s.items.is_empty()) {
        Some(summary) => summary_card_lines(card, summary, now_ms),
        None => card
            .activity
            .iter()
            .map(|a| plain(format!("    {}", activity_text(a)), Style::default().fg(DIM)))
            .collect(),
    };
    let shown = if expanded { body.len() } else { COLLAPSED_ACTIVITY };
    for segment in body.into_iter().take(shown) {
        out.push(line(vec![segment], Some(row)));
    }
    let standing = &card.standing;
    let stand = standing
        .note
        .clone()
        .or_else(|| standing.thread.as_ref().map(|(t, _, _)| t.clone()));
    let questions = standing.open_questions.len();
    let pinned = card.follow_ups.len();
    if stand.is_some() || questions > 0 || pinned > 0 {
        let mut text = format!("    → {}", stand.unwrap_or_else(|| "(no summary yet)".to_string()));
        if !expanded {
            let done = card.follow_ups.iter().filter(|f| f.done_claimed).count();
            let mut counts: Vec<String> = Vec::new();
            if pinned > 0 {
                counts.push(format!("{pinned} pinned"));
            }
            if done > 0 {
                counts.push(format!("{done} done?"));
            }
            if questions > 0 {
                counts.push(format!("{questions} open question{}", if questions == 1 { "" } else { "s" }));
            }
            if !counts.is_empty() {
                text.push_str(&format!("  (+{})", counts.join(", ")));
            }
        }
        out.push(line(vec![plain(text, Style::default().fg(HEAD))], Some(row)));
    }
    if expanded {
        for f in &card.follow_ups {
            out.push(line(vec![plain(format!("      ★ {}", pinned_text(f)), Style::default().fg(TEXT))], Some(row)));
        }
        for q in &standing.open_questions {
            out.push(line(vec![plain(format!("      ? {q}"), Style::default().fg(TEXT))], Some(row)));
        }
    }
}

/// A pinned item's text, marked when an agent says it is done.
fn pinned_text(f: &FollowUp) -> String {
    if f.done_claimed {
        format!("{} — done?", f.text)
    } else {
        f.text.clone()
    }
}

fn lines(tab: &OverviewTab, remote: &[RemoteTab]) -> Vec<DrawLine> {
    let mut out = Vec::new();
    let Some(board) = &tab.board else {
        out.push(line(vec![plain(" Reading projects…", Style::default().fg(DIM))], None));
        return out;
    };
    let now = board.built_ms;
    out.push(line(
        vec![
            plain(" Overview", Style::default().fg(HEAD).add_modifier(Modifier::BOLD)),
            plain(
                format!(
                    " · {} project{} · updated {}",
                    board.cards.len(),
                    if board.cards.len() == 1 { "" } else { "s" },
                    clock(now)
                ),
                Style::default().fg(DIM),
            ),
        ],
        None,
    ));
    out.push(line(Vec::new(), None));
    let mut row = 0usize;
    if !board.needs_you.is_empty() {
        out.push(line(
            vec![plain(format!(" NEEDS YOU ({})", board.needs_you.len()), Style::default().fg(AMBER).add_modifier(Modifier::BOLD))],
            None,
        ));
        for need in &board.needs_you {
            let mark = if need.kind.is_alert() { "⚠" } else { "✓" };
            out.push(line(
                vec![
                    plain(format!("  {mark} {:<15}", need.kind.label()), need_style(need.kind)),
                    plain(format!(" {} · {}", need.project, need.title), Style::default().fg(TEXT)),
                    plain(format!(" · {}", age(now, need.since_ms)), Style::default().fg(DIM)),
                ],
                Some(row),
            ));
            row += 1;
        }
        out.push(line(Vec::new(), None));
    }
    out.push(line(vec![plain(" PROJECTS", Style::default().fg(HEAD).add_modifier(Modifier::BOLD))], None));
    if board.cards.is_empty() {
        out.push(line(
            vec![plain("  No gaviero activity on this machine in the last 7 days.", Style::default().fg(DIM))],
            None,
        ));
    }
    for card in &board.cards {
        let expanded = tab.expanded.contains(&card.key);
        card_lines(card, tab.summaries.get(&card.key), row, expanded, now, &mut out);
        out.push(line(Vec::new(), None));
        row += 1;
    }
    if !remote.is_empty() {
        out.push(line(vec![plain(" SSH TABS", Style::default().fg(HEAD).add_modifier(Modifier::BOLD))], None));
        for r in remote {
            out.push(line(
                vec![plain(format!("  {} · {}", r.label, r.state), Style::default().fg(DIM))],
                None,
            ));
        }
    }
    out
}

// ── Recap view ──────────────────────────────────────────────────

/// One logical recap line: drawn at `indent`, `marker` first, `text`
/// word-wrapped under itself (hanging indent).
struct RecapLine {
    indent: usize,
    marker: String,
    text: String,
    style: Style,
}

fn rl(indent: usize, marker: &str, text: impl Into<String>, style: Style) -> RecapLine {
    RecapLine {
        indent,
        marker: marker.to_string(),
        text: text.into(),
        style,
    }
}

fn plural(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

fn files_text(files: usize, kept: usize, reverted: usize) -> Option<String> {
    if files == 0 {
        return None;
    }
    let mut out = plural(files, "file");
    if kept + reverted > 0 {
        out.push_str(&format!(" ({kept} kept, {reverted} reverted)"));
    } else {
        out.push_str(" (not reviewed)");
    }
    Some(out)
}

/// What the model wrote about a segment, or why there is nothing yet.
fn summary_paragraph(item: Option<&SummaryItem>, out: &mut Vec<RecapLine>) {
    let text = Style::default().fg(TEXT);
    let dim = Style::default().fg(DIM);
    let Some(item) = item else {
        return;
    };
    match &item.state {
        SummaryState::Ready(s) | SummaryState::Outdated(s) => {
            let body = if s.summary.is_empty() { &s.headline } else { &s.summary };
            out.push(rl(3, "", body.clone(), text));
            if matches!(item.state, SummaryState::Outdated(_)) {
                out.push(rl(3, "↻ ", "newer turns are being summarised", dim));
            }
        }
        SummaryState::Pending => {
            let mut line = "being summarised".to_string();
            if !item.fallback.is_empty() {
                line.push_str(&format!(" — latest: {}", item.fallback));
            }
            out.push(rl(3, "… ", line, dim));
        }
        SummaryState::Failed(error) => {
            out.push(rl(3, "! ", format!("no summary: {error} (r retries)"), Style::default().fg(AMBER)));
        }
        SummaryState::Off => {}
    }
    if let Some(error) = item.error.as_ref().filter(|_| item.state.summary().is_some()) {
        out.push(rl(3, "! ", format!("last update failed: {error}"), dim));
    }
}

fn segment_recap_lines(
    c: &SegmentRecap,
    item: Option<&SummaryItem>,
    details: bool,
    now_ms: i64,
    out: &mut Vec<RecapLine>,
) {
    let text = Style::default().fg(TEXT);
    let dim = Style::default().fg(DIM);
    let head = Style::default().fg(HEAD);
    let n = c.turns.len();
    let span = match c.reset_at_ms {
        Some(at) => format!("{} since /reset at {}", plural(n + c.omitted, "turn"), clock_on(at, now_ms)),
        None => format!("no /reset recorded · {} from {}", plural(n + c.omitted, "turn"), clock_on(c.start_ms, now_ms)),
    };
    let mut title = format!("'{}' · ", c.title);
    if !c.model.is_empty() {
        title.push_str(&format!("{} · ", c.model));
    }
    let when = match age(now_ms, c.last_ms) {
        a if a == "now" => "just now".to_string(),
        a => format!("{a} ago"),
    };
    title.push_str(&format!("{span} · {when}"));
    out.push(rl(1, "▸ ", title, text.add_modifier(Modifier::BOLD)));
    summary_paragraph(item, out);
    if c.follow_up.is_empty() {
        out.push(rl(3, "✓ ", "no follow-up described", Style::default().fg(GREEN)));
    } else {
        out.push(rl(3, "◆ ", format!("more work described: {}", c.follow_up.join(" · ")), Style::default().fg(AMBER)));
    }
    if !details {
        return;
    }

    out.push(rl(3, "", "Done", head));
    if c.omitted > 0 {
        out.push(rl(5, "", format!("… {} earlier", plural(c.omitted, "turn")), dim));
    }
    for t in &c.turns {
        let prompt = if t.prompt.is_empty() { "(no prompt)" } else { t.prompt.as_str() };
        out.push(rl(5, &format!("{} › ", clock(t.at_ms)), prompt, text));
        let mut detail: Vec<String> = Vec::new();
        if let Some(thread) = &t.thread {
            detail.push(thread.clone());
        }
        if let Some(files) = files_text(t.files, t.kept, t.reverted) {
            detail.push(files);
        }
        if t.status != TurnStatus::Complete {
            detail.push(t.status.label().to_string());
        }
        if !detail.is_empty() {
            out.push(rl(11, "= ", detail.join(" · "), dim));
        }
    }

    let mut section = |label: &str, marker: &str, items: Vec<String>, style: Style| {
        if items.is_empty() {
            return;
        }
        out.push(rl(3, "", label, head));
        for item in items {
            out.push(rl(5, marker, item, style));
        }
    };
    section("Decisions", "• ", c.decisions.clone(), text);
    section(
        "Notes",
        "• ",
        c.notes.iter().map(|(kind, t)| format!("[{kind}] {t}")).collect(),
        dim,
    );
    section("Open questions", "? ", c.open_questions.clone(), text);
    if let Some(d) = &c.latest {
        section("Next / actions", "→ ", d.next.clone(), text);
        section("Commands", "$ ", d.commands.clone(), text);
        section("Status", "! ", d.status.clone(), Style::default().fg(AMBER));
        section("Last response ends", "", d.closing.clone(), dim);
    }
}

fn recap_lines(view: &RecapView, summary: Option<&ProjectSummary>) -> Vec<RecapLine> {
    let dim = Style::default().fg(DIM);
    let mut out = vec![
        rl(1, "", format!("Summary · {}", view.name), Style::default().fg(HEAD).add_modifier(Modifier::BOLD)),
    ];
    let Some(recap) = &view.recap else {
        out.push(rl(1, "", "Reading HISTORY…", dim));
        return out;
    };
    let mut about = format!("built {}", clock(recap.built_ms));
    match summary {
        Some(s) if !s.enabled => about.push_str(" · model summaries are off here (overview.summary.enabled)"),
        Some(s) => {
            about.push_str(&format!(" · summaries by {}", s.model));
            let pending = s.pending();
            if pending > 0 {
                about.push_str(&format!(" · {} being written", pending));
            }
        }
        None => {}
    }
    out.push(rl(1, "", about, dim));
    out.push(rl(
        1,
        "",
        "The latest work since a /reset, and up to 4 earlier stretches from the 48 h before it.",
        dim,
    ));
    out.push(rl(0, "", "", Style::default()));
    if recap.segments.is_empty() {
        out.push(rl(2, "", "No chat turns in this project's HISTORY in the last 7 days.", dim));
    }
    for c in &recap.segments {
        let item = summary.and_then(|s| s.items.iter().find(|i| i.id == c.id));
        segment_recap_lines(c, item, view.details, recap.built_ms, &mut out);
        out.push(rl(0, "", "", Style::default()));
    }
    if let Some(since) = recap.segments.iter().map(|s| s.start_ms).min() {
        let runs: Vec<&ActivityLine> = view.runs.iter().filter(|a| a.at_ms >= since).collect();
        if !runs.is_empty() {
            out.push(rl(1, "", format!("Runs since {}", clock_on(since, recap.built_ms)), Style::default().fg(HEAD)));
            for a in runs {
                out.push(rl(3, "", activity_text(a), dim));
            }
            out.push(rl(0, "", "", Style::default()));
        }
        if !view.details {
            out.push(rl(1, "", "Space shows each stretch's turns, decisions and next steps.", dim));
        }
    }
    out
}

/// The longest prefix of `s` that fits in `room` columns (at least one
/// char, so a too-narrow column still advances), and the rest.
fn split_at_width(s: &str, room: usize) -> (&str, &str) {
    use unicode_width::UnicodeWidthChar;
    let mut width = 0;
    for (i, ch) in s.char_indices() {
        width += ch.width().unwrap_or(0);
        if width > room && i > 0 {
            return s.split_at(i);
        }
    }
    (s, "")
}

/// `line` as drawn rows `width` columns wide.
fn wrap_recap_line(line: &RecapLine, width: usize) -> Vec<String> {
    use unicode_width::UnicodeWidthStr;
    let lead = format!("{}{}", " ".repeat(line.indent), line.marker);
    let hang = " ".repeat(lead.width());
    let room = width.saturating_sub(hang.width()).max(1);
    let mut rows: Vec<String> = Vec::new();
    let mut prefix = lead.clone();
    let mut cur = String::new();
    for word in line.text.split(' ').filter(|w| !w.is_empty()) {
        let mut word = word;
        if !cur.is_empty() && cur.width() + 1 + word.width() > room {
            rows.push(format!("{prefix}{cur}"));
            prefix = hang.clone();
            cur.clear();
        }
        while cur.is_empty() && word.width() > room {
            let (head, rest) = split_at_width(word, room);
            rows.push(format!("{prefix}{head}"));
            prefix = hang.clone();
            word = rest;
        }
        if word.is_empty() {
            continue;
        }
        if !cur.is_empty() {
            cur.push(' ');
        }
        cur.push_str(word);
    }
    if !cur.is_empty() || rows.is_empty() {
        rows.push(format!("{prefix}{cur}"));
    }
    rows
}

fn recap_rows(view: &RecapView, summary: Option<&ProjectSummary>, width: usize) -> Vec<(String, Style)> {
    recap_lines(view, summary)
        .iter()
        .flat_map(|l| {
            wrap_recap_line(l, width)
                .into_iter()
                .map(move |row| (row, l.style))
        })
        .collect()
}

impl OverviewTab {
    /// Keep the recap view's scroll within what a `width` × `height` body
    /// draws (less the key footer), so ↑ after End moves at once.
    pub(crate) fn clamp_recap_scroll(&mut self, width: u16, height: u16) {
        let footer = footer_height(self, width as usize, height as usize);
        let Some(view) = self.recap.as_mut() else {
            return;
        };
        let rows = recap_rows(view, self.summaries.get(&view.key), width as usize).len();
        view.scroll = view.scroll.min(rows.saturating_sub(height as usize - footer));
    }
}

fn render_recap(view: &RecapView, summary: Option<&ProjectSummary>, area: Rect, buf: &mut Buffer) {
    let rows = recap_rows(view, summary, area.width as usize);
    let height = area.height as usize;
    let start = view.scroll.min(rows.len().saturating_sub(height));
    for (y, (text, style)) in rows.iter().skip(start).take(height).enumerate() {
        buf.set_stringn(area.x, area.y + y as u16, text, area.width as usize, *style);
    }
}

// ── Follow-ups view ─────────────────────────────────────────────

/// The follow-ups view as drawn lines `width` columns wide; every drawn
/// line of row `i` carries `Some(i)`.
fn follow_up_lines(tab: &OverviewTab, view: &FollowUpsView, width: usize) -> Vec<DrawLine> {
    let mut out = vec![
        line(
            vec![
                plain(format!(" {}", view.name), Style::default().fg(HEAD).add_modifier(Modifier::BOLD)),
                plain(" · follow-ups", Style::default().fg(DIM)),
            ],
            None,
        ),
        line(Vec::new(), None),
    ];
    let rows = tab.follow_up_rows();
    if rows.is_empty() {
        out.push(line(
            vec![plain("  No pinned follow-ups or open questions.", Style::default().fg(DIM))],
            None,
        ));
        return out;
    }
    for (i, row) in rows.iter().enumerate() {
        let logical = match row {
            FollowUpRow::Pinned(f) => rl(2, "★ ", pinned_text(f), Style::default().fg(HEAD)),
            FollowUpRow::Question(q) => rl(2, "? ", q.clone(), Style::default().fg(TEXT)),
        };
        for drawn in wrap_recap_line(&logical, width) {
            out.push(line(vec![plain(drawn, logical.style)], Some(i)));
        }
    }
    out
}

/// Draw `all` into `area`, highlighting the lines of row `selected` and
/// scrolling so its last line is in view.
fn draw_lines(all: &[DrawLine], selected: Option<usize>, area: Rect, buf: &mut Buffer) {
    use unicode_width::UnicodeWidthStr;
    let height = area.height as usize;
    let chosen: Vec<usize> = all
        .iter()
        .enumerate()
        .filter(|(_, l)| selected.is_some() && l.row == selected)
        .map(|(i, _)| i)
        .collect();
    let start = match (chosen.first(), chosen.last()) {
        (Some(_), Some(last)) if *last >= height => last + 1 - height,
        _ => 0,
    };
    for (y, draw) in all.iter().skip(start).take(height).enumerate() {
        let y = area.y + y as u16;
        let is_selected = selected.is_some() && draw.row == selected;
        if is_selected {
            for x in area.x..area.right() {
                buf[(x, y)].set_style(Style::default().bg(SELECTED_BG));
            }
        }
        let mut x = area.x;
        for (text, style) in &draw.segments {
            if x >= area.right() {
                break;
            }
            let room = (area.right() - x) as usize;
            let style = if is_selected { style.bg(SELECTED_BG) } else { *style };
            buf.set_stringn(x, y, text, room, style);
            x = x.saturating_add(text.as_str().width() as u16);
        }
    }
}

// ── Key footer ──────────────────────────────────────────────────

/// The board's keys, in the footer's order.
const BOARD_KEYS: &[(&str, &str)] = &[
    ("↑↓/jk", "select"),
    ("PgUp/PgDn", "page"),
    ("Home/End", "first/last"),
    ("Enter", "go to it"),
    ("Space", "expand"),
    ("s", "summary"),
    ("d", "dismiss"),
    ("n", "note"),
    ("f", "follow-ups"),
    ("r", "refresh"),
    ("Alt+←→", "tabs"),
    ("Alt+Home", "last tab"),
];

/// The follow-ups view's keys.
const FOLLOW_UP_KEYS: &[(&str, &str)] = &[
    ("↑↓/jk", "select"),
    ("p", "pin/unpin"),
    ("d", "done/dismiss"),
    ("x", "not done"),
    ("r", "refresh"),
    ("Esc/f", "back"),
    ("Alt+←→", "tabs"),
    ("Alt+Home", "last tab"),
];

/// The summary view's keys.
const RECAP_KEYS: &[(&str, &str)] = &[
    ("↑↓/jk", "scroll"),
    ("PgUp/PgDn", "page"),
    ("Home/End", "top/bottom"),
    ("Space", "details"),
    ("Enter", "go to it"),
    ("r", "refresh"),
    ("Esc/s", "back"),
    ("Alt+←→", "tabs"),
    ("Alt+Home", "last tab"),
];

const FOOTER_BG: Color = Color::Rgb(40, 44, 52);
/// The footer wraps onto at most this many rows; keys past them are left out
/// (at 60 columns every key still fits in three).
const MAX_FOOTER_ROWS: usize = 3;
/// Rows the content keeps: a body that cannot spare the footer as well has
/// none.
const MIN_CONTENT_ROWS: usize = 4;

fn footer_keys(tab: &OverviewTab) -> &'static [(&'static str, &'static str)] {
    if tab.follow_ups.is_some() {
        FOLLOW_UP_KEYS
    } else if tab.recap.is_some() {
        RECAP_KEYS
    } else {
        BOARD_KEYS
    }
}

/// The footer at `width`: `key label` pairs two spaces apart, wrapped onto
/// at most [`MAX_FOOTER_ROWS`] rows.
fn footer_rows(keys: &[(&str, &str)], width: usize) -> Vec<Vec<Segment>> {
    use unicode_width::UnicodeWidthStr;
    let key_style = Style::default().fg(HEAD).bg(FOOTER_BG).add_modifier(Modifier::BOLD);
    let label_style = Style::default().fg(DIM).bg(FOOTER_BG);
    let mut rows: Vec<Vec<Segment>> = Vec::new();
    let mut cur: Vec<Segment> = Vec::new();
    let mut used = 0;
    for (key, label) in keys {
        let w = key.width() + 1 + label.width();
        if !cur.is_empty() && used + 2 + w > width {
            rows.push(std::mem::take(&mut cur));
            used = 0;
            if rows.len() == MAX_FOOTER_ROWS {
                return rows;
            }
        }
        let gap = if cur.is_empty() { 1 } else { 2 };
        cur.push(plain(" ".repeat(gap), label_style));
        cur.push(plain(*key, key_style));
        cur.push(plain(format!(" {label}"), label_style));
        used += gap + w;
    }
    if !cur.is_empty() {
        rows.push(cur);
    }
    rows
}

/// Rows the footer takes in a `width` × `height` body: none unless
/// [`MIN_CONTENT_ROWS`] are left above it.
fn footer_height(tab: &OverviewTab, width: usize, height: usize) -> usize {
    let rows = footer_rows(footer_keys(tab), width).len();
    if height < rows + MIN_CONTENT_ROWS { 0 } else { rows }
}

fn draw_footer(rows: &[Vec<Segment>], area: Rect, buf: &mut Buffer) {
    use unicode_width::UnicodeWidthStr;
    for (i, segments) in rows.iter().enumerate().take(area.height as usize) {
        let y = area.y + i as u16;
        for x in area.x..area.right() {
            buf[(x, y)].set_style(Style::default().bg(FOOTER_BG));
        }
        let mut x = area.x;
        for (text, style) in segments {
            if x >= area.right() {
                break;
            }
            buf.set_stringn(x, y, text, (area.right() - x) as usize, *style);
            x = x.saturating_add(text.as_str().width() as u16);
        }
    }
}

/// Draw the Overview into `area` (the body under the tab bar): the board, or
/// an open follow-ups or recap view instead, above a footer of the keys that
/// work there. The selected row is highlighted and kept in view.
pub(crate) fn render(tab: &OverviewTab, remote: &[RemoteTab], area: Rect, buf: &mut Buffer) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let footer = footer_height(tab, area.width as usize, area.height as usize) as u16;
    if footer > 0 {
        let rows = footer_rows(footer_keys(tab), area.width as usize);
        let at = Rect {
            y: area.bottom() - footer,
            height: footer,
            ..area
        };
        draw_footer(&rows, at, buf);
    }
    let area = Rect {
        height: area.height - footer,
        ..area
    };
    if let Some(view) = &tab.follow_ups {
        let all = follow_up_lines(tab, view, area.width as usize);
        draw_lines(&all, Some(view.selected), area, buf);
        return;
    }
    if let Some(view) = &tab.recap {
        render_recap(view, tab.summaries.get(&view.key), area, buf);
        return;
    }
    let all = lines(tab, remote);
    draw_lines(&all, tab.board.is_some().then_some(tab.selected), area, buf);
}

#[cfg(test)]
mod tests {
    use super::*;
    use gaviero_core::overview::{InstanceRef, LiveSummary, Standing, Today};

    fn need(kind: NeedsKind, card: &str, conv: Option<&str>, run: Option<&str>, pid: Option<u32>, since: i64) -> NeedsYou {
        NeedsYou {
            kind,
            item_key: format!("k-{card}-{since}"),
            card_key: PathBuf::from(card),
            project: card.trim_start_matches('/').to_string(),
            conv_id: conv.map(str::to_string),
            run_id: run.map(str::to_string),
            pid,
            title: "Refactor parser".into(),
            since_ms: since,
        }
    }

    fn card(key: &str, pids: &[u32]) -> ProjectCard {
        ProjectCard {
            key: PathBuf::from(key),
            name: key.trim_start_matches('/').to_string(),
            card_dir: PathBuf::from(key),
            state_root: PathBuf::from(key),
            roots: vec![PathBuf::from(key)],
            live: LiveSummary {
                instances: pids
                    .iter()
                    .map(|p| InstanceRef { pid: *p, in_session_host: true, stale: false })
                    .collect(),
                working: pids.len(),
                ..LiveSummary::default()
            },
            needs_you: Vec::new(),
            activity: vec![ActivityLine {
                at_ms: 1_000,
                kind: ActivityKind::Turn,
                folder: None,
                title: "Parser".into(),
                summary: "Refactoring the lexer".into(),
                files: 3,
                kept: 2,
                reverted: 1,
                outcome: "complete".into(),
                cost_usd: None,
                conv_id: Some("c1".into()),
                run_id: None,
            }],
            standing: Standing {
                note: Some("next: finish the lexer".into()),
                thread: None,
                open_questions: vec!["Keep the old API?".into()],
            },
            today: Today { turns: 2, runs: 1, cost_usd: 0.5 },
            last_activity_ms: 1_000,
            last_response_ms: 1_000,
            follow_ups: Vec::new(),
        }
    }

    fn board(needs: Vec<NeedsYou>, cards: Vec<ProjectCard>) -> Board {
        Board { needs_you: needs, cards, built_ms: 100_000 }
    }

    fn screen(buf: &Buffer) -> String {
        let area = buf.area;
        (area.y..area.bottom())
            .map(|y| {
                (area.x..area.right())
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn prev_next_wrap_through_overview() {
        assert_eq!(step(Place::Overview, 3, true), Place::Tab(0));
        assert_eq!(step(Place::Overview, 3, false), Place::Tab(2));
        assert_eq!(step(Place::Tab(2), 3, true), Place::Overview);
        assert_eq!(step(Place::Tab(0), 3, false), Place::Overview);
        assert_eq!(step(Place::Tab(1), 3, true), Place::Tab(2));
        assert_eq!(step(Place::Tab(1), 3, false), Place::Tab(0));
        assert_eq!(step(Place::Tab(0), 1, true), Place::Overview);
        assert_eq!(step(Place::Overview, 0, true), Place::Overview);
        for p in [Place::Overview, Place::Tab(0), Place::Tab(4)] {
            assert_eq!(place_at(bar_index(p)), p);
        }
    }

    #[test]
    fn overview_cannot_close_or_move() {
        for chord in [Chord::MoveLeft, Chord::MoveRight, Chord::Close, Chord::Rename] {
            assert!(blocked_on_overview(chord), "{chord:?}");
        }
        for chord in [Chord::Prev, Chord::Next, Chord::New, Chord::NewShell, Chord::QuitAll, Chord::Overview] {
            assert!(!blocked_on_overview(chord), "{chord:?}");
        }
        // The tab bar draws it first: index 0.
        assert_eq!(bar_index(Place::Overview), 0);
    }

    #[test]
    fn seen_marks_stamp_on_switch_and_prune() {
        let b = board(
            vec![
                need(NeedsKind::Finished, "/a", Some("c1"), None, Some(1), 10),
                need(NeedsKind::WaitingPermission, "/a", Some("c2"), None, Some(1), 20),
                need(NeedsKind::RunFailed, "/b", None, Some("r1"), Some(2), 30),
            ],
            vec![],
        );
        let mut seen = BTreeMap::new();
        assert!(stamp_card_seen(&mut seen, &b, Path::new("/a"), 500));
        // Only the dismissable item of card /a: a wait is resolved by answering.
        assert_eq!(seen.len(), 1);
        assert_eq!(seen.get("k-/a-10"), Some(&500));
        assert!(!stamp_card_seen(&mut seen, &b, Path::new("/c"), 500));
        seen.insert("old".into(), 1);
        prune_seen(&mut seen, WINDOW_MS + 100);
        assert!(!seen.contains_key("old"));
        assert!(seen.contains_key("k-/a-10"));
    }

    #[test]
    fn enter_picks_tab_by_child_pid_or_opens_or_reports() {
        let tabs = vec![
            TabInfo { pid: Some(11), local: Some(PathBuf::from("/a")), shell: false },
            TabInfo { pid: Some(22), local: None, shell: true },
            TabInfo { pid: Some(33), local: Some(PathBuf::from("/b")), shell: false },
        ];
        let none = |_| Vec::new();
        // A conversation in a tab's gaviero: that tab, focused on it.
        let n = need(NeedsKind::WaitingQuestion, "/a", Some("c1"), None, Some(11), 1);
        assert_eq!(
            jump_for_need(&n, Some(&card("/a", &[11])), &tabs, none),
            Jump::Tab { index: 0, conv: Some("c1".into()) }
        );
        // A gaviero in another terminal.
        let n = need(NeedsKind::WaitingQuestion, "/x", Some("c1"), None, Some(99), 1);
        assert_eq!(jump_for_need(&n, Some(&card("/x", &[99])), &tabs, none), Jump::Elsewhere(99));
        // A closed project: open it.
        assert_eq!(jump_for_card(&card("/closed", &[]), &tabs), Jump::Open(PathBuf::from("/closed")));
        // A card whose tab is open but whose gaviero runs elsewhere too: the tab.
        assert_eq!(jump_for_card(&card("/b", &[]), &tabs), Jump::Tab { index: 2, conv: None });
        // A CLI run started from the shell tab (pid 22 is an ancestor).
        let n = need(NeedsKind::Finished, "/a", None, Some("r1"), Some(500), 1);
        assert_eq!(
            jump_for_need(&n, None, &tabs, |pid| if pid == 500 { vec![400, 22, 1] } else { vec![] }),
            Jump::Tab { index: 1, conv: None }
        );
        // ... or from elsewhere: its details.
        assert_eq!(jump_for_need(&n, None, &tabs, none), Jump::Details("r1".into()));
    }

    #[test]
    fn overview_renders_strip_and_cards() {
        let mut tab = OverviewTab::default();
        tab.set_board(board(
            vec![need(NeedsKind::WaitingQuestion, "/alpha", Some("c1"), None, Some(1), 40_000)],
            vec![card("/alpha", &[1]), card("/beta", &[])],
        ));
        let area = Rect::new(0, 0, 160, 30);
        let mut buf = Buffer::empty(area);
        render(&tab, &[RemoteTab { label: "prod:~/app".into(), state: "agent running" }], area, &mut buf);
        let text = screen(&buf);
        assert!(text.contains("NEEDS YOU (1)"), "{text}");
        assert!(text.contains("question"), "{text}");
        assert!(text.contains("alpha · Refactor parser"), "{text}");
        assert!(text.contains("▸ alpha"), "{text}");
        assert!(text.contains("● 1 working"), "{text}");
        assert!(text.contains("today 2 turns, 1 run $0.50"), "{text}");
        assert!(text.contains("chat 'Parser' — Refactoring the lexer · 3 files (2 kept, 1 reverted)"), "{text}");
        assert!(text.contains("→ next: finish the lexer  (+1 open question)"), "{text}");
        assert!(text.contains("SSH TABS"), "{text}");
        // Expanding the selected card lists its questions.
        tab.selected = 1;
        tab.on_key(OverviewKey::Expand);
        let mut buf = Buffer::empty(area);
        render(&tab, &[], area, &mut buf);
        assert!(screen(&buf).contains("? Keep the old API?"));
        // Before the first build.
        let empty = OverviewTab::default();
        let mut buf = Buffer::empty(area);
        render(&empty, &[], area, &mut buf);
        assert!(screen(&buf).contains("Reading projects"));
    }

    fn recap_for(key: &str, turns: usize) -> Recap {
        let turn = |i: usize| gaviero_core::overview::TurnRecap {
            at_ms: 90_000 + i as i64,
            status: if i == 0 { TurnStatus::Cancelled } else { TurnStatus::Complete },
            prompt: format!("refactor the lexer {i}"),
            thread: (i > 0).then(|| "Refactoring the lexer".to_string()),
            files: if i > 0 { 3 } else { 0 },
            kept: if i > 0 { 2 } else { 0 },
            reverted: if i > 0 { 1 } else { 0 },
        };
        Recap {
            card_key: PathBuf::from(key),
            name: key.trim_start_matches('/').to_string(),
            built_ms: 100_000,
            segments: vec![SegmentRecap {
                id: "c1/t0".into(),
                conv_id: "c1".into(),
                title: "Parser".into(),
                model: "claude:opus".into(),
                reset_at_ms: Some(80_000),
                start_ms: 80_000,
                omitted: 0,
                turns: (0..turns).map(turn).collect(),
                decisions: vec![
                    "use logos".into(),
                    "keep the token enum flat so that the parser can match on it without boxing".into(),
                ],
                notes: vec![("gotcha".into(), "tabs are 4 wide".into())],
                open_questions: vec!["Keep the old API?".into()],
                latest: Some(gaviero_core::overview::ResponseDigest {
                    next: vec!["run the Windows build".into()],
                    commands: vec!["cargo test".into()],
                    status: vec!["Blocked at step 4".into()],
                    closing: vec!["That is all for now.".into()],
                }),
                follow_up: vec!["1 open question".into(), "1 next step".into()],
                last_ms: 95_000,
            }],
        }
    }

    #[test]
    fn recap_view_opens_scrolls_and_closes() {
        let mut tab = OverviewTab::default();
        tab.set_board(board(vec![], vec![card("/alpha", &[1]), card("/beta", &[])]));
        tab.selected = 1;
        assert_eq!(tab.on_key(OverviewKey::Recap), OverviewAction::Recap);
        let view = tab.recap.as_ref().expect("open");
        assert_eq!(view.key, PathBuf::from("/beta"));
        assert_eq!(view.state_root, PathBuf::from("/beta"));
        assert!(view.recap.is_none());
        // Another project's recap is stale; this one's lands.
        tab.set_recap(recap_for("/alpha", 2));
        assert!(tab.recap.as_ref().unwrap().recap.is_none());
        tab.set_recap(recap_for("/beta", 12));
        assert!(tab.recap.as_ref().unwrap().recap.is_some());
        // Scrolling stays within what an 80 × 10 body draws.
        tab.recap.as_mut().unwrap().details = true;
        let scroll = |tab: &OverviewTab| tab.recap.as_ref().unwrap().scroll;
        tab.on_key(OverviewKey::Bottom);
        tab.clamp_recap_scroll(80, 10);
        let bottom = scroll(&tab);
        assert!(bottom > 10, "{bottom}");
        tab.on_key(OverviewKey::Up);
        tab.clamp_recap_scroll(80, 10);
        assert_eq!(scroll(&tab), bottom - 1);
        tab.on_key(OverviewKey::PageUp);
        assert_eq!(scroll(&tab), bottom - 1 - RECAP_PAGE);
        tab.on_key(OverviewKey::Top);
        assert_eq!(scroll(&tab), 0);
        // Space folds the details in and out (cards stay as they are); board
        // keys do nothing; r rebuilds, Enter jumps, the selection stays.
        assert_eq!(tab.on_key(OverviewKey::Expand), OverviewAction::None);
        assert!(!tab.recap.as_ref().unwrap().details);
        assert!(tab.expanded.is_empty());
        assert_eq!(tab.on_key(OverviewKey::Expand), OverviewAction::None);
        assert!(tab.recap.as_ref().unwrap().details);
        assert_eq!(tab.on_key(OverviewKey::Dismiss), OverviewAction::None);
        assert_eq!(tab.on_key(OverviewKey::Refresh), OverviewAction::RecapRebuild);
        assert_eq!(tab.on_key(OverviewKey::Enter), OverviewAction::Jump);
        assert_eq!(tab.selected, 1);
        // Enter goes to the project shown, even when the board under it
        // changed (here /beta's row moved and /alpha sits at index 1).
        let tabs = vec![TabInfo { pid: Some(7), local: Some(PathBuf::from("/beta")), shell: false }];
        tab.set_board(board(vec![], vec![card("/gamma", &[]), card("/alpha", &[]), card("/beta", &[])]));
        tab.selected = 1;
        assert_eq!(tab.jump_for_recap(&tabs), Some(Jump::Tab { index: 0, conv: None }));
        // Gone from the board: open it.
        tab.set_board(board(vec![], vec![card("/alpha", &[])]));
        assert_eq!(tab.jump_for_recap(&tabs), Some(Jump::Open(PathBuf::from("/beta"))));
        // Esc, or s again, goes back to the board.
        assert_eq!(tab.on_key(OverviewKey::Back), OverviewAction::None);
        assert!(tab.recap.is_none());
        assert_eq!(tab.jump_for_recap(&tabs), None);
        tab.on_key(OverviewKey::Recap);
        tab.on_key(OverviewKey::Recap);
        assert!(tab.recap.is_none());
        // On the board Esc does nothing, and with no card there is no recap.
        assert_eq!(tab.on_key(OverviewKey::Back), OverviewAction::None);
        let mut empty = OverviewTab::default();
        assert_eq!(empty.on_key(OverviewKey::Recap), OverviewAction::None);
        assert!(empty.recap.is_none());
    }

    #[test]
    fn recap_view_renders_sections() {
        let mut tab = OverviewTab::default();
        tab.set_board(board(vec![], vec![card("/beta", &[])]));
        tab.on_key(OverviewKey::Recap);
        let area = Rect::new(0, 0, 100, 40);
        let mut buf = Buffer::empty(area);
        render(&tab, &[], area, &mut buf);
        assert!(screen(&buf).contains("Reading HISTORY…"));

        tab.set_recap(recap_for("/beta", 2));
        // Folded: the segment and its follow-up, no details yet.
        let mut buf = Buffer::empty(area);
        render(&tab, &[], area, &mut buf);
        let text = screen(&buf);
        assert!(text.contains("Summary · beta"), "{text}");
        assert!(text.contains("▸ 'Parser' · claude:opus · 2 turns since /reset at"), "{text}");
        assert!(text.contains("◆ more work described"), "{text}");
        assert!(text.contains("Space shows each stretch's turns"), "{text}");
        assert!(!text.contains("• use logos"), "{text}");
        tab.on_key(OverviewKey::Expand);
        let mut buf = Buffer::empty(area);
        render(&tab, &[], area, &mut buf);
        let text = screen(&buf);
        for needle in [
            "Summary · beta",
            "▸ 'Parser' · claude:opus · 2 turns since /reset at",
            "◆ more work described: 1 open question · 1 next step",
            "Done",
            "› refactor the lexer 0",
            "= cancelled",
            "= Refactoring the lexer · 3 files (2 kept, 1 reverted)",
            "Decisions",
            "• use logos",
            "• [gotcha] tabs are 4 wide",
            "? Keep the old API?",
            "→ run the Windows build",
            "$ cargo test",
            "! Blocked at step 4",
            "Last response ends",
            "That is all for now.",
        ] {
            assert!(text.contains(needle), "{needle:?} missing in\n{text}");
        }
        // The board is not drawn under it.
        assert!(!text.contains("PROJECTS"), "{text}");

        // Narrow: a long item wraps under its own text (hanging indent).
        let narrow = Rect::new(0, 0, 40, 60);
        let mut buf = Buffer::empty(narrow);
        render(&tab, &[], narrow, &mut buf);
        let rows: Vec<String> = screen(&buf).lines().map(str::to_string).collect();
        let at = rows
            .iter()
            .position(|r| r.contains("• keep the token enum"))
            .expect("wrapped decision");
        assert!(rows[at + 1].starts_with("       ") && !rows[at + 1].trim().is_empty(), "{:?}", &rows[at..at + 2]);

        // Nothing to recap.
        tab.set_recap(Recap { card_key: PathBuf::from("/beta"), name: "beta".into(), built_ms: 1, segments: vec![] });
        let mut buf = Buffer::empty(area);
        render(&tab, &[], area, &mut buf);
        assert!(screen(&buf).contains("No chat turns in this project's HISTORY"));
    }

    #[test]
    fn footer_lists_the_keys_at_the_bottom() {
        use unicode_width::UnicodeWidthStr;
        let rows_of = |tab: &OverviewTab, area: Rect| -> Vec<String> {
            let mut buf = Buffer::empty(area);
            render(tab, &[], area, &mut buf);
            screen(&buf).lines().map(|l| l.trim_end().to_string()).collect()
        };
        let mut tab = OverviewTab::default();
        tab.set_board(board(vec![], vec![card("/alpha", &[1]), card("/beta", &[])]));

        // Wide: one footer row, on the last line; the header has no hints.
        let rows = rows_of(&tab, Rect::new(0, 0, 200, 30));
        let last = rows.last().unwrap();
        for key in ["↑↓/jk select", "Enter go to it", "Space expand", "s summary", "d dismiss", "n note", "r refresh", "Alt+Home last tab"] {
            assert!(last.contains(key), "{key:?} missing in footer {last:?}");
        }
        assert!(!rows[28].contains("Enter go to it"), "one row is enough at 200 columns");
        assert!(rows[0].contains("Overview · 2 projects · updated") && !rows[0].contains("select"), "{:?}", rows[0]);

        // The recap view has its own keys.
        tab.on_key(OverviewKey::Recap);
        tab.set_recap(recap_for("/alpha", 2));
        let last = rows_of(&tab, Rect::new(0, 0, 200, 30)).pop().unwrap();
        for key in ["↑↓/jk scroll", "Home/End top/bottom", "Space details", "r refresh", "Esc/s back"] {
            assert!(last.contains(key), "{key:?} missing in recap footer {last:?}");
        }
        assert!(!last.contains("dismiss"), "{last:?}");
        tab.on_key(OverviewKey::Back);

        // Narrow: every key still listed, on three rows no wider than the body.
        let rows = rows_of(&tab, Rect::new(0, 0, 60, 20));
        let footer = rows[17..].join("\n");
        for (key, label) in BOARD_KEYS {
            assert!(footer.contains(&format!("{key} {label}")), "{key:?} missing in {footer}");
        }
        assert!(!rows[16].contains("select"), "the footer is 3 rows: {:?}", &rows[16..]);
        assert!(rows[17..].iter().all(|r| r.width() <= 60));

        // Too short to spare the rows: the content only.
        let rows = rows_of(&tab, Rect::new(0, 0, 200, 4));
        assert!(rows.iter().all(|r| !r.contains("go to it")), "{rows:?}");

        // The selected card stays in view above the footer.
        let cards: Vec<ProjectCard> = (0..8).map(|i| card(&format!("/p{i}"), &[])).collect();
        tab.set_board(board(vec![], cards));
        tab.on_key(OverviewKey::Bottom);
        let rows = rows_of(&tab, Rect::new(0, 0, 60, 12));
        let at = rows.iter().position(|r| r.contains("▸ p7")).expect("selected card drawn");
        assert!(at < 9, "card at row {at} is under the footer: {rows:?}");
    }

    /// `/beta` with two pins (the first claimed done) and one question.
    fn pinned_card(key: &str) -> ProjectCard {
        let mut c = card(key, &[]);
        c.follow_ups = vec![
            FollowUp { id: "f1".into(), text: "Finish the lexer".into(), done_claimed: true },
            FollowUp { id: "f2".into(), text: "Release notes for 0.2".into(), done_claimed: false },
        ];
        c
    }

    #[test]
    fn follow_ups_view_lists_pins_then_questions() {
        let mut tab = OverviewTab::default();
        tab.set_board(board(vec![], vec![card("/alpha", &[1]), pinned_card("/beta")]));
        tab.selected = 1;
        assert_eq!(tab.on_key(OverviewKey::FollowUps), OverviewAction::None);
        let view = tab.follow_ups.as_ref().expect("open");
        assert_eq!((view.key.as_path(), view.card_dir.as_path()), (Path::new("/beta"), Path::new("/beta")));
        let area = Rect::new(0, 0, 80, 20);
        let mut buf = Buffer::empty(area);
        render(&tab, &[], area, &mut buf);
        let text = screen(&buf);
        assert!(text.contains("beta · follow-ups"), "{text}");
        let at = |needle: &str| text.find(needle).unwrap_or_else(|| panic!("{needle:?} missing in\n{text}"));
        assert!(at("★ Finish the lexer — done?") < at("★ Release notes for 0.2"));
        assert!(at("★ Release notes for 0.2") < at("? Keep the old API?"));
        assert!(!text.contains("PROJECTS"), "the board is not drawn under it: {text}");

        // A long item wraps under its own text.
        let mut long = pinned_card("/beta");
        long.follow_ups[1].text = "decide whether the parser keeps comments as trivia tokens or drops them".into();
        tab.set_board(board(vec![], vec![card("/alpha", &[1]), long]));
        let narrow = Rect::new(0, 0, 40, 20);
        let mut buf = Buffer::empty(narrow);
        render(&tab, &[], narrow, &mut buf);
        let rows: Vec<String> = screen(&buf).lines().map(str::to_string).collect();
        let at = rows.iter().position(|r| r.contains("★ decide whether")).expect("wrapped pin");
        assert!(rows[at + 1].starts_with("    ") && !rows[at + 1].trim().is_empty(), "{:?}", &rows[at..at + 2]);

        // The selection is clamped when rows go away.
        tab.on_key(OverviewKey::Bottom);
        assert_eq!(tab.follow_ups.as_ref().unwrap().selected, 2);
        let mut fewer = card("/beta", &[]);
        fewer.standing.open_questions.clear();
        tab.set_board(board(vec![], vec![card("/alpha", &[1]), fewer]));
        assert_eq!(tab.follow_ups.as_ref().unwrap().selected, 0);
        // Nothing pinned and no questions, or the card gone: one dim line.
        let mut buf = Buffer::empty(area);
        render(&tab, &[], area, &mut buf);
        assert!(screen(&buf).contains("No pinned follow-ups or open questions."));
        tab.set_board(board(vec![], vec![card("/alpha", &[1])]));
        let mut buf = Buffer::empty(area);
        render(&tab, &[], area, &mut buf);
        assert!(screen(&buf).contains("No pinned follow-ups or open questions."));
    }

    #[test]
    fn follow_ups_view_keys() {
        let mut tab = OverviewTab::default();
        tab.set_board(board(vec![], vec![pinned_card("/beta")]));
        // On the board p and x do nothing; f opens the view.
        assert_eq!(tab.on_key(OverviewKey::Pin), OverviewAction::None);
        assert_eq!(tab.on_key(OverviewKey::NotDone), OverviewAction::None);
        assert!(tab.follow_ups.is_none());
        tab.on_key(OverviewKey::FollowUps);
        let dir = PathBuf::from("/beta");
        let act = |edit: FollowUpEdit| OverviewAction::FollowUp { card_dir: dir.clone(), edit };

        // Row 0: the pin an agent claims is done.
        assert_eq!(tab.on_key(OverviewKey::Pin), act(FollowUpEdit::Unpin { id: "f1".into() }));
        assert_eq!(tab.on_key(OverviewKey::Dismiss), act(FollowUpEdit::Close { id: "f1".into() }));
        assert_eq!(tab.on_key(OverviewKey::NotDone), act(FollowUpEdit::NotDone { id: "f1".into() }));
        // Row 1: a pin with no claim; x does nothing.
        tab.on_key(OverviewKey::Down);
        assert_eq!(tab.on_key(OverviewKey::NotDone), OverviewAction::None);
        assert_eq!(tab.on_key(OverviewKey::Pin), act(FollowUpEdit::Unpin { id: "f2".into() }));
        // Row 2: an open question.
        tab.on_key(OverviewKey::Down);
        let q = "Keep the old API?".to_string();
        assert_eq!(tab.on_key(OverviewKey::Pin), act(FollowUpEdit::Pin { text: q.clone() }));
        assert_eq!(tab.on_key(OverviewKey::Dismiss), act(FollowUpEdit::Dismiss { text: q }));
        assert_eq!(tab.on_key(OverviewKey::NotDone), OverviewAction::None);
        // Selection keys stay within the rows.
        tab.on_key(OverviewKey::Down);
        assert_eq!(tab.follow_ups.as_ref().unwrap().selected, 2);
        tab.on_key(OverviewKey::PageUp);
        assert_eq!(tab.follow_ups.as_ref().unwrap().selected, 0);
        tab.on_key(OverviewKey::PageDown);
        assert_eq!(tab.follow_ups.as_ref().unwrap().selected, 2);
        tab.on_key(OverviewKey::Top);
        assert_eq!(tab.follow_ups.as_ref().unwrap().selected, 0);
        tab.on_key(OverviewKey::Bottom);
        assert_eq!(tab.follow_ups.as_ref().unwrap().selected, 2);
        tab.on_key(OverviewKey::Up);
        assert_eq!(tab.follow_ups.as_ref().unwrap().selected, 1);
        // r refreshes; Enter, Space, s and n do nothing and keep the view.
        assert_eq!(tab.on_key(OverviewKey::Refresh), OverviewAction::Refresh);
        for key in [OverviewKey::Enter, OverviewKey::Expand, OverviewKey::Recap, OverviewKey::Note] {
            assert_eq!(tab.on_key(key), OverviewAction::None, "{key:?}");
        }
        assert!(tab.follow_ups.is_some() && tab.recap.is_none() && tab.expanded.is_empty());
        // Esc, or f again, goes back to the board.
        tab.on_key(OverviewKey::Back);
        assert!(tab.follow_ups.is_none());
        tab.on_key(OverviewKey::FollowUps);
        tab.on_key(OverviewKey::FollowUps);
        assert!(tab.follow_ups.is_none());
        // In the summary view f, p and x do nothing.
        tab.on_key(OverviewKey::Recap);
        for key in [OverviewKey::FollowUps, OverviewKey::Pin, OverviewKey::NotDone] {
            assert_eq!(tab.on_key(key), OverviewAction::None, "{key:?}");
        }
        assert!(tab.recap.is_some() && tab.follow_ups.is_none());
        // With no card, f opens nothing.
        let mut empty = OverviewTab::default();
        empty.on_key(OverviewKey::FollowUps);
        assert!(empty.follow_ups.is_none());
    }

    #[test]
    fn card_line_counts_pins() {
        let area = Rect::new(0, 0, 160, 30);
        let draw = |tab: &OverviewTab| {
            let mut buf = Buffer::empty(area);
            render(tab, &[], area, &mut buf);
            screen(&buf)
        };
        // Nothing pinned: the line is unchanged.
        let mut tab = OverviewTab::default();
        tab.set_board(board(vec![], vec![card("/alpha", &[])]));
        let text = draw(&tab);
        assert!(
            text.lines().any(|l| l.trim_end() == "    → next: finish the lexer  (+1 open question)"),
            "{text}"
        );
        // Pins, a done claim and a question; zero counts are left out.
        tab.set_board(board(vec![], vec![pinned_card("/alpha")]));
        assert!(draw(&tab).contains("→ next: finish the lexer  (+2 pinned, 1 done?, 1 open question)"));
        let mut no_claim = pinned_card("/alpha");
        no_claim.follow_ups[0].done_claimed = false;
        no_claim.standing.open_questions.clear();
        tab.set_board(board(vec![], vec![no_claim]));
        assert!(draw(&tab).contains("→ next: finish the lexer  (+2 pinned)"));
        // Only pins: the line still shows.
        let mut only = pinned_card("/alpha");
        only.standing = Standing::default();
        only.follow_ups.truncate(1);
        tab.set_board(board(vec![], vec![only]));
        assert!(draw(&tab).contains("→ (no summary yet)  (+1 pinned, 1 done?)"));
        // Expanded: pinned lines before question lines.
        tab.set_board(board(vec![], vec![pinned_card("/alpha")]));
        tab.on_key(OverviewKey::Expand);
        let text = draw(&tab);
        let at = |needle: &str| text.find(needle).unwrap_or_else(|| panic!("{needle:?} missing in\n{text}"));
        assert!(at("★ Finish the lexer — done?") < at("★ Release notes for 0.2"));
        assert!(at("★ Release notes for 0.2") < at("? Keep the old API?"));
        assert!(!text.contains("(+2 pinned"), "{text}");
    }

    #[test]
    fn footer_lists_follow_ups_key() {
        use unicode_width::UnicodeWidthStr;
        let rows_of = |tab: &OverviewTab, area: Rect| -> Vec<String> {
            let mut buf = Buffer::empty(area);
            render(tab, &[], area, &mut buf);
            screen(&buf).lines().map(|l| l.trim_end().to_string()).collect()
        };
        let note = BOARD_KEYS.iter().position(|k| *k == ("n", "note")).unwrap();
        assert_eq!(BOARD_KEYS[note + 1], ("f", "follow-ups"));
        let mut tab = OverviewTab::default();
        tab.set_board(board(vec![], vec![pinned_card("/alpha")]));
        // Every board key, f included, on three rows at 60 columns.
        let rows = rows_of(&tab, Rect::new(0, 0, 60, 20));
        let footer = rows[17..].join("\n");
        for (key, label) in BOARD_KEYS {
            assert!(footer.contains(&format!("{key} {label}")), "{key:?} missing in {footer}");
        }
        assert!(!rows[16].contains("select"), "the footer is 3 rows: {:?}", &rows[16..]);
        assert!(rows[17..].iter().all(|r| r.width() <= 60));
        // The view has its own keys.
        tab.on_key(OverviewKey::FollowUps);
        let rows = rows_of(&tab, Rect::new(0, 0, 60, 20));
        let footer = rows[17..].join("\n");
        for (key, label) in FOLLOW_UP_KEYS {
            assert!(footer.contains(&format!("{key} {label}")), "{key:?} missing in {footer}");
        }
        assert!(!footer.contains("summary"), "{footer}");
    }

    #[test]
    fn overview_badges_count_digits() {
        let mut tab = OverviewTab::default();
        assert_eq!(tab.badges(), [None, None]);
        tab.set_board(board(vec![], vec![]));
        assert_eq!(tab.badges(), [None, None]);
        tab.set_board(board(
            vec![
                need(NeedsKind::WaitingPermission, "/a", None, None, None, 1),
                need(NeedsKind::Review, "/a", None, None, None, 2),
                need(NeedsKind::Finished, "/a", None, None, None, 3),
            ],
            vec![],
        ));
        let [alert, other] = tab.badges();
        assert_eq!(alert.map(|b| b.letter), Some('1'));
        assert_eq!(other.map(|b| b.letter), Some('2'));
        let many: Vec<NeedsYou> = (0..12)
            .map(|i| need(NeedsKind::RunFailed, "/a", None, None, None, i))
            .collect();
        tab.set_board(board(many, vec![]));
        assert_eq!(tab.badges()[0].map(|b| b.letter), Some('+'));
        assert_eq!(tab.badges()[1], None);
    }

    // ── Summaries ───────────────────────────────────────────────

    use gaviero_core::overview::SegmentSummary;

    fn written(headline: &str, summary: &str) -> SegmentSummary {
        SegmentSummary {
            headline: headline.into(),
            summary: summary.into(),
            model: "claude:sonnet".into(),
            built_ms: 1,
        }
    }

    fn item(id: &str, title: &str, start: i64, end: i64, state: SummaryState) -> SummaryItem {
        SummaryItem {
            id: id.into(),
            conv_id: id.split('/').next().unwrap_or("").into(),
            title: title.into(),
            reset: true,
            start_ms: start,
            end_ms: end,
            turns: 2,
            fallback: format!("latest note of {title}"),
            state,
            error: None,
        }
    }

    fn summary_of(key: &str, items: Vec<SummaryItem>) -> ProjectSummary {
        ProjectSummary {
            card_key: PathBuf::from(key),
            enabled: true,
            model: "claude:sonnet".into(),
            items,
            built_ms: 100_000,
        }
    }

    fn run_line(at: i64, title: &str) -> ActivityLine {
        ActivityLine {
            at_ms: at,
            kind: ActivityKind::SwarmRun,
            folder: None,
            title: title.into(),
            summary: "3/3 agents".into(),
            files: 2,
            kept: 0,
            reverted: 0,
            outcome: "completed".into(),
            cost_usd: None,
            conv_id: None,
            run_id: Some(format!("run-{title}")),
        }
    }

    #[test]
    fn a_card_shows_its_summary_by_conversation_with_its_runs() {
        let mut c = card("/beta", &[]);
        c.activity.push(run_line(70_000, "lint-all"));
        c.activity.push(run_line(10_000, "too-old"));
        let mut tab = OverviewTab::default();
        tab.set_board(board(vec![], vec![c]));
        let draw = |tab: &OverviewTab| {
            let area = Rect::new(0, 0, 140, 30);
            let mut buf = Buffer::empty(area);
            render(tab, &[], area, &mut buf);
            screen(&buf)
        };
        // No summary yet: the literal activity lines.
        assert!(draw(&tab).contains("chat 'Parser' — Refactoring the lexer"));

        tab.set_summary(summary_of(
            "/beta",
            vec![
                item("c2/t5", "Docs", 80_000, 95_000, SummaryState::Outdated(written("Rewrote the README", "x"))),
                item("c1/t3", "Parser", 60_000, 75_000, SummaryState::Ready(written("Added the lexer", "x"))),
                item("c1/t0", "Parser", 40_000, 55_000, SummaryState::Pending),
                item("c3/t0", "Infra", 30_000, 50_000, SummaryState::Failed("not signed in".into())),
            ],
        ));
        let text = draw(&tab);
        // Collapsed: the three newest lines, each naming its conversation;
        // the run inside the window takes its place by time.
        assert!(text.contains("'Docs' — Rewrote the README ↻"), "{text}");
        assert!(text.contains("'Parser' — Added the lexer"), "{text}");
        assert!(text.contains("swarm 'lint-all'"), "{text}");
        assert!(!text.contains("latest note of Parser"), "{text}");
        assert!(!text.contains("chat 'Parser' — Refactoring"), "{text}");
        let rows: Vec<&str> = text.lines().collect();
        let at = |needle: &str| rows.iter().position(|r| r.contains(needle)).unwrap();
        assert!(at("'Docs'") < at("Added the lexer") && at("Added the lexer") < at("lint-all"), "{text}");
        // Expanded: all of them; a run older than the oldest segment is not.
        tab.on_key(OverviewKey::Expand);
        let text = draw(&tab);
        assert!(text.contains("'Parser' — latest note of Parser …"), "{text}");
        assert!(text.contains("'Infra' — latest note of Infra (no summary)"), "{text}");
        assert!(!text.contains("too-old"), "{text}");
        // Summaries off for the project: back to the activity lines.
        let mut off = summary_of("/beta", vec![item("c1/t3", "Parser", 1, 2, SummaryState::Off)]);
        off.enabled = false;
        tab.set_summary(off);
        assert!(draw(&tab).contains("chat 'Parser' — Refactoring the lexer"));
    }

    #[test]
    fn spans_show_the_day_only_when_it_is_not_today() {
        use chrono::{Local, TimeZone};
        let ms = |d: u32, h: u32, m: u32| Local.with_ymd_and_hms(2026, 11, d, h, m, 0).single().unwrap().timestamp_millis();
        let now = ms(30, 18, 0);
        assert_eq!(span(ms(30, 14, 5), ms(30, 15, 30), now), "14:05–15:30");
        assert_eq!(span(ms(30, 14, 5), ms(30, 14, 5), now), "14:05");
        assert_eq!(span(ms(28, 14, 5), ms(28, 15, 30), now), "Sat 14:05–15:30");
        assert_eq!(span(ms(28, 14, 5), ms(29, 9, 10), now), "Sat 14:05–Sun 09:10");
    }

    #[test]
    fn the_summary_view_shows_each_segment_in_plain_language() {
        let mut tab = OverviewTab::default();
        tab.set_board(board(vec![], vec![card("/beta", &[])]));
        tab.on_key(OverviewKey::Recap);
        let mut recap = recap_for("/beta", 2);
        let mut older = recap.segments[0].clone();
        older.id = "c9/t0".into();
        older.title = "Infra".into();
        recap.segments.push(older);
        tab.set_recap(recap);
        let draw = |tab: &OverviewTab| {
            let area = Rect::new(0, 0, 120, 60);
            let mut buf = Buffer::empty(area);
            render(tab, &[], area, &mut buf);
            screen(&buf)
        };
        // Before any summary arrives: the deterministic view.
        assert!(draw(&tab).contains("▸ 'Parser'"));
        tab.set_summary(summary_of(
            "/beta",
            vec![
                item("c1/t0", "Parser", 80_000, 95_000, SummaryState::Ready(written("Added the lexer", "You added a lexer to the parser and chose logos."))),
                item("c9/t0", "Infra", 10_000, 20_000, SummaryState::Pending),
            ],
        ));
        let text = draw(&tab);
        for needle in [
            "summaries by claude:sonnet · 1 being written",
            "You added a lexer to the parser and chose logos.",
            "▸ 'Infra'",
            "… being summarised — latest: latest note of Infra",
        ] {
            assert!(text.contains(needle), "{needle:?} missing in\n{text}");
        }
        let rows: Vec<&str> = text.lines().collect();
        let at = |needle: &str| rows.iter().position(|r| r.contains(needle)).unwrap();
        assert!(at("▸ 'Parser'") < at("You added a lexer") && at("You added a lexer") < at("▸ 'Infra'"));
        // A failure says why, and how to retry.
        let mut failed = item("c9/t0", "Infra", 10_000, 20_000, SummaryState::Failed("not signed in".into()));
        failed.error = Some("not signed in".into());
        tab.set_summary(summary_of("/beta", vec![failed]));
        assert!(draw(&tab).contains("! no summary: not signed in (r retries)"));
        // Off for the project: said once, at the top.
        let mut off = summary_of("/beta", vec![]);
        off.enabled = false;
        tab.set_summary(off);
        assert!(draw(&tab).contains("model summaries are off here (overview.summary.enabled)"));
    }

    #[test]
    fn the_board_asks_for_a_summary_when_chat_activity_moves() {
        let mut marks = HashMap::new();
        let mut b = board(vec![], vec![card("/alpha", &[1]), card("/beta", &[])]);
        let keys = |reqs: Vec<SummaryRequest>| -> Vec<PathBuf> {
            reqs.into_iter()
                .map(|r| match r {
                    SummaryRequest::Project { key, focus, force, .. } => {
                        assert!(!focus && !force);
                        key
                    }
                    other => panic!("{other:?}"),
                })
                .collect()
        };
        assert_eq!(keys(summary_requests(&b, &mut marks)), vec![PathBuf::from("/alpha"), PathBuf::from("/beta")]);
        // Nothing moved (a live card's last activity does, every build).
        b.cards[0].last_activity_ms += 2_000;
        b.cards[1].activity.push(run_line(5_000, "lint"));
        assert!(summary_requests(&b, &mut marks).is_empty());
        // A turn ended on /beta.
        b.cards[1].activity[0].at_ms = 9_000;
        assert_eq!(keys(summary_requests(&b, &mut marks)), vec![PathBuf::from("/beta")]);
    }

    /// One project whose HISTORY holds one finished turn in conversation
    /// `conv`, ended at `at_ms`.
    fn project_with_turn(conv: &str, at_ms: i64) -> tempfile::TempDir {
        use gaviero_core::history::{HistoryKind, HistoryRecord, TurnEnd, TurnStart};
        let dir = tempfile::tempdir().unwrap();
        let ts = |ms: i64| chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms).unwrap().to_rfc3339();
        let record = |seq: u32, ms: i64, payload: HistoryKind| {
            let mut line = serde_json::to_string(&HistoryRecord {
                v: 1,
                ts: ts(ms),
                conv_id: Some(conv.into()),
                turn_id: Some(format!("{conv}-t1")),
                seq,
                payload,
            })
            .unwrap();
            line.push('\n');
            line
        };
        let mut end = TurnEnd::new(false, None, 0);
        end.assistant_excerpt = Some("Done.".into());
        let start = HistoryKind::TurnStart(TurnStart {
            provider: "claude".into(),
            model: "claude:opus".into(),
            conv_title: Some(format!("title {conv}")),
            workspace_root: "/w".into(),
            prompt: "do it".into(),
            prompt_bytes: 5,
            prompt_truncated: false,
            input_tokens_est: None,
            estimator: None,
            after_reset: true,
            model_resolved: None,
            harness: None,
            queue_item: None,
            skills: Vec::new(),
        });
        let text = record(0, at_ms - 1_000, start) + &record(1, at_ms, HistoryKind::TurnEnd(end));
        let path = dir.path().join(".gaviero").join("history").join("turns.ndjson");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
        dir
    }

    fn project_request(dir: &Path, focus: bool, force: bool) -> SummaryRequest {
        SummaryRequest::Project {
            key: dir.to_path_buf(),
            name: "proj".into(),
            state_root: dir.to_path_buf(),
            focus,
            force,
        }
    }

    #[test]
    fn the_worker_calls_the_model_only_on_screen_focus_first_and_once() {
        let now = gaviero_core::instance_status::now_ms();
        let older = project_with_turn("a", now - 60_000);
        let newer = project_with_turn("b", now - 10_000);
        let cache = tempfile::tempdir().unwrap();
        let mut worker = SummaryWorker::new(SummaryStore::at(cache.path().to_path_buf()));
        let first = worker.handle(project_request(older.path(), false, false), now).unwrap();
        assert_eq!(first.items.len(), 1);
        assert_eq!(first.items[0].state, SummaryState::Pending);
        assert_eq!(first.items[0].title, "title a");
        worker.handle(project_request(newer.path(), false, false), now);
        // Off screen: nothing runs.
        assert!(!worker.can_run());
        assert!(worker.next_job().is_none());
        assert!(worker.handle(SummaryRequest::Visible(true), now).is_none());
        assert!(worker.can_run());
        // The summary view of the older project is open: it goes first.
        worker.handle(project_request(older.path(), true, false), now);
        let job = worker.next_job().unwrap();
        assert_eq!(job.card_key, older.path());
        let done = worker.finish(&job, Ok(("Did it".into(), "All done.".into())), now).unwrap();
        assert!(matches!(&done.items[0].state, SummaryState::Ready(s) if s.headline == "Did it"));
        // Then the other project; its failure is not retried by itself.
        let job = worker.next_job().unwrap();
        assert_eq!(job.card_key, newer.path());
        let failed = worker.finish(&job, Err("not signed in".into()), now).unwrap();
        assert_eq!(failed.items[0].state, SummaryState::Failed("not signed in".into()));
        assert!(worker.next_job().is_none());
        worker.handle(project_request(newer.path(), false, false), now);
        assert!(worker.next_job().is_none());
        // `r` in its summary view forces a retry.
        worker.handle(project_request(newer.path(), true, true), now);
        assert_eq!(worker.next_job().map(|j| j.card_key), Some(newer.path().to_path_buf()));
        // Leaving the Overview stops the calls.
        worker.handle(project_request(newer.path(), false, true), now);
        worker.handle(SummaryRequest::Visible(false), now);
        assert!(worker.next_job().is_none());
    }

    #[test]
    fn a_cache_that_cannot_be_written_does_not_loop() {
        let now = gaviero_core::instance_status::now_ms();
        let project = project_with_turn("a", now - 10_000);
        let blocked = tempfile::NamedTempFile::new().unwrap();
        // The store's folder is a file: every save fails.
        let mut worker = SummaryWorker::new(SummaryStore::at(blocked.path().to_path_buf()));
        worker.handle(SummaryRequest::Visible(true), now);
        worker.handle(project_request(project.path(), false, false), now);
        let job = worker.next_job().unwrap();
        let after = worker.finish(&job, Ok(("h".into(), "s".into())), now).unwrap();
        assert_eq!(after.items[0].state, SummaryState::Pending);
        assert!(worker.next_job().is_none(), "the same segment was offered again");
    }
}
