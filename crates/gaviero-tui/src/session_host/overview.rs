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
//! `s` opens the recap view of the selected row's project: core's
//! `overview::Recap` (the turns since each conversation's last `/reset`,
//! decisions, open questions, next steps), built once by the same thread
//! when asked and delivered as `HostEvent::OverviewRecap`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc as std_mpsc;
use std::time::Duration;

use chrono::TimeZone;
use gaviero_core::history::TurnStatus;
use gaviero_core::overview::{
    ActivityKind, ActivityLine, Board, ConvRecap, NeedsKind, NeedsYou, OverviewCache,
    OverviewInputs, ProjectCard, Recap, WINDOW_MS,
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
    /// `s`: open (or close) the recap view.
    Recap,
    /// Esc: leave the recap view.
    Back,
}

/// What the host does after an Overview key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum OverviewAction {
    None,
    Jump,
    Dismiss,
    Note,
    Refresh,
    /// Ask the refresh thread for the open recap view's recap.
    Recap,
}

/// Lines a page key scrolls the recap view by.
const RECAP_PAGE: usize = 10;

/// The recap of one project, while its view is open.
#[derive(Debug)]
pub(crate) struct RecapView {
    pub key: PathBuf,
    pub name: String,
    pub state_root: PathBuf,
    /// `None` until the refresh thread delivers it.
    pub recap: Option<Recap>,
    /// First drawn line; clamped when drawn.
    pub scroll: usize,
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
    /// The recap view, while open: drawn instead of the board.
    pub recap: Option<RecapView>,
}

impl OverviewTab {
    /// A recap for the open view's project; any other is stale and dropped.
    pub(crate) fn set_recap(&mut self, recap: Recap) {
        if let Some(view) = self.recap.as_mut().filter(|v| v.key == recap.card_key) {
            view.recap = Some(recap);
        }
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
            OverviewKey::Refresh => return OverviewAction::Recap,
            OverviewKey::Enter => return OverviewAction::Jump,
            OverviewKey::Expand | OverviewKey::Dismiss | OverviewKey::Note => {}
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
                });
                return OverviewAction::Recap;
            }
            OverviewKey::Back => {}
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
/// Stops when the host drops its sender.
pub(crate) fn spawn_refresh(
    tx: UnboundedSender<super::HostEvent>,
) -> Option<std_mpsc::Sender<OverviewRequest>> {
    let (req_tx, req_rx) = std_mpsc::channel::<OverviewRequest>();
    std::thread::Builder::new()
        .name("gaviero-overview".into())
        .spawn(move || {
            let mut cache = OverviewCache::new();
            let mut last = RefreshRequest::default();
            let status_dir = gaviero_core::instance_status::StatusDir::machine_default();
            let runs = gaviero_core::swarm::live_run::CliRunStore::machine_default();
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
                if tx.send(super::HostEvent::Overview(Box::new(board))).is_err() {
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

fn card_lines(card: &ProjectCard, row: usize, expanded: bool, now_ms: i64, out: &mut Vec<DrawLine>) {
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

    let shown = if expanded { card.activity.len() } else { COLLAPSED_ACTIVITY };
    for a in card.activity.iter().take(shown) {
        out.push(line(vec![plain(format!("    {}", activity_text(a)), Style::default().fg(DIM))], Some(row)));
    }
    let standing = &card.standing;
    let stand = standing
        .note
        .clone()
        .or_else(|| standing.thread.as_ref().map(|(t, _, _)| t.clone()));
    let questions = standing.open_questions.len();
    if stand.is_some() || questions > 0 {
        let mut text = format!("    → {}", stand.unwrap_or_else(|| "(no summary yet)".to_string()));
        if questions > 0 && !expanded {
            text.push_str(&format!("  (+{questions} open question{})", if questions == 1 { "" } else { "s" }));
        }
        out.push(line(vec![plain(text, Style::default().fg(HEAD))], Some(row)));
    }
    if expanded {
        for q in &standing.open_questions {
            out.push(line(vec![plain(format!("      ? {q}"), Style::default().fg(TEXT))], Some(row)));
        }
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
        card_lines(card, row, expanded, now, &mut out);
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

fn conv_recap_lines(c: &ConvRecap, now_ms: i64, out: &mut Vec<RecapLine>) {
    let text = Style::default().fg(TEXT);
    let dim = Style::default().fg(DIM);
    let head = Style::default().fg(HEAD);
    let n = c.turns.len();
    let span = match c.reset_at_ms {
        Some(at) => format!("{} since /reset at {}", plural(n + c.omitted, "turn"), clock(at)),
        None => format!("no /reset recorded · last {}", plural(n + c.omitted, "turn")),
    };
    let mut title = format!("{} · ", c.title);
    if !c.model.is_empty() {
        title.push_str(&format!("{} · ", c.model));
    }
    let when = match age(now_ms, c.last_ms) {
        a if a == "now" => "just now".to_string(),
        a => format!("{a} ago"),
    };
    title.push_str(&format!("{span} · {when}"));
    out.push(rl(1, "▸ ", title, text.add_modifier(Modifier::BOLD)));
    if c.follow_up.is_empty() {
        out.push(rl(3, "✓ ", "no follow-up described", Style::default().fg(GREEN)));
    } else {
        out.push(rl(3, "◆ ", format!("more work described: {}", c.follow_up.join(" · ")), Style::default().fg(AMBER)));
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

fn recap_lines(view: &RecapView) -> Vec<RecapLine> {
    let mut out = vec![
        rl(1, "", format!("Recap · {}", view.name), Style::default().fg(HEAD).add_modifier(Modifier::BOLD)),
    ];
    let Some(recap) = &view.recap else {
        out.push(rl(1, "", "Reading HISTORY…", Style::default().fg(DIM)));
        return out;
    };
    out.push(rl(
        1,
        "",
        format!("built {} · the turns since each chat's last /reset", clock(recap.built_ms)),
        Style::default().fg(DIM),
    ));
    out.push(rl(0, "", "", Style::default()));
    if recap.conversations.is_empty() {
        out.push(rl(
            2,
            "",
            "No chat turns in this project's HISTORY in the last 7 days.",
            Style::default().fg(DIM),
        ));
    }
    for c in &recap.conversations {
        conv_recap_lines(c, recap.built_ms, &mut out);
        out.push(rl(0, "", "", Style::default()));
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

fn recap_rows(view: &RecapView, width: usize) -> Vec<(String, Style)> {
    recap_lines(view)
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
        let rows = recap_rows(view, width as usize).len();
        view.scroll = view.scroll.min(rows.saturating_sub(height as usize - footer));
    }
}

fn render_recap(view: &RecapView, area: Rect, buf: &mut Buffer) {
    let rows = recap_rows(view, area.width as usize);
    let height = area.height as usize;
    let start = view.scroll.min(rows.len().saturating_sub(height));
    for (y, (text, style)) in rows.iter().skip(start).take(height).enumerate() {
        buf.set_stringn(area.x, area.y + y as u16, text, area.width as usize, *style);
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
    ("s", "recap"),
    ("d", "dismiss"),
    ("n", "note"),
    ("r", "refresh"),
    ("Alt+←→", "tabs"),
    ("Alt+Home", "last tab"),
];

/// The recap view's keys.
const RECAP_KEYS: &[(&str, &str)] = &[
    ("↑↓/jk", "scroll"),
    ("PgUp/PgDn", "page"),
    ("Home/End", "top/bottom"),
    ("Enter", "go to it"),
    ("r", "rebuild"),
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
    if tab.recap.is_some() { RECAP_KEYS } else { BOARD_KEYS }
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
/// an open recap view instead, above a footer of the keys that work there.
/// The board's selected row is highlighted and kept in view.
pub(crate) fn render(tab: &OverviewTab, remote: &[RemoteTab], area: Rect, buf: &mut Buffer) {
    use unicode_width::UnicodeWidthStr;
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
    if let Some(view) = &tab.recap {
        render_recap(view, area, buf);
        return;
    }
    let all = lines(tab, remote);
    let height = area.height as usize;
    let selected: Vec<usize> = all
        .iter()
        .enumerate()
        .filter(|(_, l)| l.row == Some(tab.selected) && tab.board.is_some())
        .map(|(i, _)| i)
        .collect();
    let start = match (selected.first(), selected.last()) {
        (Some(_), Some(last)) if *last >= height => last + 1 - height,
        _ => 0,
    };
    for (y, draw) in all.iter().skip(start).take(height).enumerate() {
        let y = area.y + y as u16;
        let is_selected = draw.row == Some(tab.selected) && tab.board.is_some();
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
            conversations: vec![ConvRecap {
                conv_id: "c1".into(),
                title: "Parser".into(),
                model: "claude:opus".into(),
                reset_at_ms: Some(80_000),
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
        // Board keys do nothing; r rebuilds, Enter jumps, the selection stays.
        assert_eq!(tab.on_key(OverviewKey::Expand), OverviewAction::None);
        assert!(tab.expanded.is_empty());
        assert_eq!(tab.on_key(OverviewKey::Dismiss), OverviewAction::None);
        assert_eq!(tab.on_key(OverviewKey::Refresh), OverviewAction::Recap);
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
        let mut buf = Buffer::empty(area);
        render(&tab, &[], area, &mut buf);
        let text = screen(&buf);
        for needle in [
            "Recap · beta",
            "▸ Parser · claude:opus · 2 turns since /reset at",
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
        tab.set_recap(Recap { card_key: PathBuf::from("/beta"), name: "beta".into(), built_ms: 1, conversations: vec![] });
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
        for key in ["↑↓/jk select", "Enter go to it", "Space expand", "s recap", "d dismiss", "n note", "r refresh", "Alt+Home last tab"] {
            assert!(last.contains(key), "{key:?} missing in footer {last:?}");
        }
        assert!(!rows[28].contains("Enter go to it"), "one row is enough at 200 columns");
        assert!(rows[0].contains("Overview · 2 projects · updated") && !rows[0].contains("select"), "{:?}", rows[0]);

        // The recap view has its own keys.
        tab.on_key(OverviewKey::Recap);
        tab.set_recap(recap_for("/alpha", 2));
        let last = rows_of(&tab, Rect::new(0, 0, 200, 30)).pop().unwrap();
        for key in ["↑↓/jk scroll", "Home/End top/bottom", "r rebuild", "Esc/s back"] {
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
}
