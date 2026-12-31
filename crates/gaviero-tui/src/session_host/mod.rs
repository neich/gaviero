//! Session host (`gaviero --sessions`): several gaviero sessions in one
//! terminal, each an unmodified `gaviero` child in a pseudo-terminal, plus
//! plain shell tabs (`shell`).

pub(crate) mod clipboard;
pub(crate) mod encode;
pub(crate) mod input_term;
pub(crate) mod keys;
pub(crate) mod osc7;
pub(crate) mod overview;
pub(crate) mod picker;
#[cfg(windows)]
pub(crate) mod input_windows;
pub(crate) mod probe;
pub(crate) mod rename;
pub(crate) mod render;
pub(crate) mod restart;
pub(crate) mod session;
pub(crate) mod shell;
pub(crate) mod state;
pub(crate) mod target;

use crate::pictures::kitty;
use anyhow::Context;
use crossterm::event::{
    EnableMouseCapture, Event, KeyEvent, KeyEventKind, KeyModifiers, MouseButton,
    MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{EnterAlternateScreen, enable_raw_mode};
use encode::MouseTranslator;
use session::Session;
use std::ffi::OsString;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use target::Target;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

/// Set on every session child: the child knows it runs under a host (status
/// title, quit-all control file), and a nested `--sessions` refuses to start.
pub(crate) const HOST_ENV: &str = "GAVIERO_SESSION_HOST";

/// Set on every session child: a file the host writes `quit` into to ask
/// the child to quit through its normal path (quit all).
pub(crate) const CONTROL_ENV: &str = "GAVIERO_SESSION_CONTROL";

/// Set on every session child of a supervised host: the host restarts the
/// child onto a new build (with every other tab, once all are idle), so the
/// child never acts on a new build itself (`app/restart.rs`).
pub(crate) const HOST_RESTARTS_ENV: &str = "GAVIERO_SESSION_HOST_RESTARTS";

/// Everything the host loop reacts to, on one channel.
#[derive(Debug)]
pub(crate) enum HostEvent {
    /// Bytes a session's child wrote.
    Output { id: u64, bytes: Vec<u8> },
    /// A session's output ended. `code` is filled in from the child itself.
    Exited { id: u64, code: Option<u32> },
    /// A raw console key record (Windows).
    #[cfg(windows)]
    Key(encode::KeyRecord),
    /// A raw console mouse record (Windows).
    #[cfg(windows)]
    Mouse(encode::MouseRecord),
    /// The host terminal changed size.
    Resize,
    /// A crossterm event (Unix input path).
    #[cfg_attr(windows, allow(dead_code))]
    Term(crossterm::event::Event),
    /// Restart a session that asked for it too soon after starting.
    Relaunch { id: u64 },
    /// A new Overview board from its refresh thread.
    Overview(Box<gaviero_core::overview::Board>),
    /// A project recap the Overview asked for (`s`).
    OverviewRecap(Box<gaviero_core::overview::Recap>),
    /// A project's summary from the Overview's summary thread.
    OverviewSummary(Box<gaviero_core::overview::ProjectSummary>),
}

/// What `gaviero --sessions` was asked to open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HostLaunch {
    /// No path: reopen the sessions open when the host last ended.
    Reopen,
    /// Open only this path.
    Path(PathBuf),
}

/// `None` when `args` (without the program name) do not ask for a session
/// host; otherwise what to open, or why the arguments are invalid.
pub(crate) fn sessions_requested(args: &[OsString]) -> Option<Result<HostLaunch, String>> {
    if !args.iter().any(|a| a == "--sessions") {
        return None;
    }
    let mut paths = Vec::new();
    for arg in args.iter().filter(|a| *a != "--sessions") {
        if arg.to_string_lossy().starts_with('-') {
            return Some(Err(format!(
                "--sessions takes only an optional PATH, not {}",
                arg.to_string_lossy()
            )));
        }
        paths.push(PathBuf::from(arg));
    }
    Some(match paths.len() {
        0 => Ok(HostLaunch::Reopen),
        1 => Ok(HostLaunch::Path(paths.remove(0))),
        _ => Err("--sessions takes at most one PATH".to_string()),
    })
}

/// Shown when another session host already runs: every `gaviero --sessions`
/// reopens the same saved tabs, so a second host would run each session
/// twice.
pub(crate) const ALREADY_RUNNING: &str = "gaviero: warning: a session host (gaviero --sessions) is already running in another terminal.\n\
     Switch to that terminal (Alt+N opens a new tab there), or quit it with Ctrl+Q first.\n\
     Refusing to start a second one.";

/// Claim the one session host this user may run. `Ok(lock)`: keep it for
/// the life of the process (`None` when the lock could not be tried; the
/// host then starts anyway, as it did before). `Err`: another host holds it.
pub(crate) fn claim_instance() -> Result<Option<state::InstanceLock>, ()> {
    let Some(state) = state::state_path() else {
        return Ok(None);
    };
    match state::lock_instance(&state) {
        Ok(Some(lock)) => Ok(Some(lock)),
        Ok(None) => Err(()),
        Err(e) => {
            eprintln!(
                "gaviero: could not check for another session host ({}): {e}",
                state::lock_path(&state).display()
            );
            Ok(None)
        }
    }
}

/// A key the host keeps for itself instead of forwarding ([`keys::chord`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Chord {
    /// Alt+Left: previous session.
    Prev,
    /// Alt+Right: next session.
    Next,
    /// Alt+Shift+Left or Alt+J: move the current tab one place left.
    MoveLeft,
    /// Alt+Shift+Right or Alt+K: move the current tab one place right.
    MoveRight,
    /// Alt+N: open the new-session picker.
    New,
    /// Alt+T: open a shell tab in the current tab's folder.
    NewShell,
    /// Ctrl+Alt+R: rename the active tab (locks the name permanently).
    Rename,
    /// Alt+Q: close the active tab and end its session (asks first).
    Close,
    /// Ctrl+Q: quit the host, keeping every tab for the next start (asks
    /// first). A session never sees Ctrl+Q, so it never quits on its own.
    QuitAll,
    /// Alt+Home: the pinned Overview tab, or back to the tab left for it.
    Overview,
}

/// A question the host asks before it ends work in progress.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Confirm {
    /// Close the tab of session `id` (Alt+Q or its close button).
    Close { id: u64 },
    /// Quit the host (Ctrl+Q).
    Quit,
}

/// Renders are coalesced to at most one per this interval.
const RENDER_EVERY: Duration = Duration::from_millis(16);
/// How often every child is checked for having exited. A pseudo console
/// does not always end its output when its child exits.
const EXIT_POLL_EVERY: Duration = Duration::from_millis(250);
/// How long a session asked to exit gets before the host kills it.
const EXIT_GRACE: Duration = Duration::from_secs(3);
/// `ssh`'s exit code for its own failures — a lost or refused connection —
/// as opposed to the remote command's exit code, which it passes through.
const SSH_CONNECTION_LOST: u32 = 255;
/// How long a disconnected SSH tab waits before it tries to connect again by
/// itself, after the drop and after every failed try.
const RECONNECT_EVERY: Duration = Duration::from_secs(5 * 60);
/// Test hook: [`RECONNECT_EVERY`] in milliseconds.
const RECONNECT_ENV: &str = "GAVIERO_SSH_RECONNECT_MS";
/// How long a bar message stays up.
const MESSAGE_FOR: Duration = Duration::from_secs(5);

pub(crate) struct Host {
    sessions: Vec<Session>,
    active: usize,
    next_id: u64,
    #[cfg_attr(not(windows), allow(dead_code))]
    mouse: MouseTranslator,
    /// Keys whose key-down the host took: their key-up is not forwarded.
    swallow_keyups: Vec<u16>,
    /// Key records → child input (text as UTF-8, the rest win32-input-mode).
    #[cfg_attr(not(windows), allow(dead_code))]
    keys: encode::KeyEncoder,
    /// The close guard, while it asks.
    confirm: Option<Confirm>,
    /// The host is quitting: every session was asked to exit, and those
    /// still running at this deadline are killed.
    quit_deadline: Option<Instant>,
    /// Closed sessions still being ended in the background; the host waits
    /// for them before it exits, so a closing session can save its state.
    ending: Vec<std::thread::JoinHandle<()>>,
    message: Option<(String, Instant)>,
    rows: u16,
    cols: u16,
    state_dir: PathBuf,
    tx: UnboundedSender<HostEvent>,
    /// Something visible changed since the last render.
    dirty: bool,
    /// Recents and the open set, saved to `state_path` after every change.
    state: state::HostState,
    state_path: Option<PathBuf>,
    /// The new-session picker, while open (Alt+N).
    picker: Option<picker::Picker>,
    /// The tab-rename popup, while open (Ctrl+Alt+R).
    rename: Option<rename::RenameDialog>,
    /// Where relative paths typed in the picker are resolved.
    cwd: PathBuf,
    /// Restart-on-new-build for the host and all its tabs.
    restart: restart::HostRestart,
    /// Mouse reporting is off while the outer terminal zooms its font.
    zoom: ZoomWindow,
    /// The pinned Overview tab is current. `active` then still names the
    /// session tab the user came from (Alt+Home goes back to it).
    on_overview: bool,
    /// The Overview tab's board and selection.
    overview: overview::OverviewTab,
    /// The Overview's note popup: the card's folder and the dialog.
    note: Option<(PathBuf, rename::RenameDialog)>,
    /// Requests to the Overview's refresh thread.
    overview_tx: Option<std::sync::mpsc::Sender<overview::OverviewRequest>>,
    /// The Overview's summary thread.
    summary_tx: Option<std::sync::mpsc::Sender<overview::SummaryRequest>>,
    /// Whether the summary thread was last told the Overview is on screen.
    summary_visible: bool,
    /// The host's terminal shows pictures, so its tabs may too.
    pictures: bool,
    /// The size of a cell in pixels, `(0, 0)` when not known or `pictures`
    /// is off.
    cell_px: (u16, u16),
    /// The tabs' picture commands, not written to the terminal yet.
    picture_out: Vec<u8>,
    /// How long a disconnected SSH tab waits between tries to reconnect.
    reconnect_every: Duration,
}

/// [`RECONNECT_EVERY`], unless the test hook [`RECONNECT_ENV`] says otherwise.
fn reconnect_every() -> Duration {
    std::env::var(RECONNECT_ENV)
        .ok()
        .and_then(|ms| ms.parse::<u64>().ok())
        .map_or(RECONNECT_EVERY, Duration::from_millis)
}

/// The command that deletes the pictures of every tab a host can have.
fn every_picture_deleted() -> Vec<u8> {
    kitty::delete_range(0x01_0000, 0xFF_FFFF)
}

/// The lowest picture slot no session holds: 1 to 255, as slot 0 belongs to
/// a gaviero outside any host.
fn lowest_free_slot(taken: &[u8]) -> Option<u8> {
    (1..=u8::MAX).find(|slot| !taken.contains(slot))
}

/// The time mouse reporting stays off so the outer terminal can take
/// Ctrl+wheel as its font zoom (`Host::begin_zoom`). The host owns the one
/// window every tab is drawn in, so one zoom applies to all of them; a tab's
/// own gaviero never sees the gesture.
#[derive(Default)]
struct ZoomWindow {
    until: Option<Instant>,
}

impl ZoomWindow {
    fn length() -> Duration {
        Duration::from_millis(crate::theme::ZOOM_PASSTHROUGH_MS)
    }

    /// Open (or push out) the window; true when reporting must be turned off
    /// now, i.e. the window was not already open.
    fn begin(&mut self, now: Instant) -> bool {
        let opened = self.until.is_none();
        self.until = Some(now + Self::length());
        opened
    }

    /// A zoom step resizes the grid: while open, keep the window open.
    fn extend(&mut self, now: Instant) {
        if self.until.is_some() {
            self.until = Some(now + Self::length());
        }
    }

    /// Close the window once it has passed; true when reporting must be
    /// turned back on now.
    fn end_due(&mut self, now: Instant) -> bool {
        if self.until.is_some_and(|until| now >= until) {
            self.until = None;
            return true;
        }
        false
    }
}

impl Host {
    fn new(
        rows: u16,
        cols: u16,
        state_dir: PathBuf,
        tx: UnboundedSender<HostEvent>,
        state: state::HostState,
        state_path: Option<PathBuf>,
    ) -> Self {
        Host {
            state,
            state_path,
            sessions: Vec::new(),
            active: 0,
            next_id: 1,
            mouse: MouseTranslator::default(),
            swallow_keyups: Vec::new(),
            keys: encode::KeyEncoder::default(),
            confirm: None,
            quit_deadline: None,
            ending: Vec::new(),
            message: None,
            rows,
            cols,
            state_dir,
            tx,
            dirty: true,
            picker: None,
            rename: None,
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            restart: restart::HostRestart::new(),
            zoom: ZoomWindow::default(),
            on_overview: false,
            overview: overview::OverviewTab::default(),
            note: None,
            overview_tx: None,
            summary_tx: None,
            summary_visible: false,
            pictures: false,
            cell_px: (0, 0),
            picture_out: Vec::new(),
            reconnect_every: reconnect_every(),
        }
    }

    /// The host's terminal shows pictures (`pictures::support`).
    fn turn_pictures_on(&mut self) {
        self.pictures = true;
        self.refresh_cell_px();
        self.picture_out.extend(every_picture_deleted());
    }

    fn refresh_cell_px(&mut self) {
        if self.pictures {
            self.cell_px = crossterm::terminal::window_size()
                .ok()
                .and_then(|s| crate::pictures::cell_px_of(s.columns, s.rows, s.width, s.height))
                .unwrap_or_default();
        }
    }

    /// The picture slot for a new session on `target`.
    fn free_slot(&self, target: &Target) -> Option<u8> {
        if !self.pictures || target.is_shell() {
            return None;
        }
        let taken: Vec<u8> = self.sessions.iter().filter_map(|s| s.slot).collect();
        lowest_free_slot(&taken)
    }

    /// The session that had `slot` ended: its pictures go.
    fn delete_pictures_of(&mut self, slot: Option<u8>) {
        if let Some((lo, hi)) = slot.map(kitty::slot_range) {
            self.picture_out.extend(kitty::delete_range(lo, hi));
        }
    }

    /// Start the Overview's refresh thread and ask for the first board.
    fn start_overview(&mut self) {
        if self.state.overview_since.is_none() {
            self.state.overview_since = Some(gaviero_core::instance_status::now_ms());
            self.save_state();
        }
        self.summary_tx = overview::spawn_summarizer(self.tx.clone());
        self.overview_tx = overview::spawn_refresh(self.tx.clone(), self.summary_tx.clone());
        self.refresh_overview();
        self.sync_summary_visible();
    }

    /// Tell the summary thread when the Overview comes on or leaves the
    /// screen: model calls run only while it is shown.
    fn sync_summary_visible(&mut self) {
        let visible = self.place() == overview::Place::Overview;
        if visible == self.summary_visible {
            return;
        }
        self.summary_visible = visible;
        if let Some(tx) = &self.summary_tx {
            let _ = tx.send(overview::SummaryRequest::Visible(visible));
        }
    }

    /// Ask the refresh thread for a new board with the host's current
    /// targets (open local tabs, then recents) and seen marks.
    fn refresh_overview(&mut self) {
        let Some(tx) = &self.overview_tx else {
            return;
        };
        let mut targets: Vec<PathBuf> = Vec::new();
        let locals = self
            .sessions
            .iter()
            .map(|s| &s.target)
            .chain(self.state.recent.iter());
        for target in locals {
            if let Target::Local(path) = target
                && !targets.contains(path)
            {
                targets.push(path.clone());
            }
        }
        let now = gaviero_core::instance_status::now_ms();
        overview::prune_seen(&mut self.state.overview_seen, now);
        let _ = tx.send(overview::OverviewRequest::Board(overview::RefreshRequest {
            targets,
            seen: self.state.overview_seen.clone(),
            seen_since_ms: self.state.overview_since.unwrap_or(0),
        }));
    }

    /// Ask the refresh thread for the open summary view's project recap,
    /// and the summary thread to put that project first (`force`: retry
    /// its failed summaries now).
    fn request_recap(&mut self, force: bool) {
        let Some(view) = &self.overview.recap else {
            return;
        };
        if let Some(tx) = &self.overview_tx {
            let _ = tx.send(overview::OverviewRequest::Recap {
                key: view.key.clone(),
                name: view.name.clone(),
                state_root: view.state_root.clone(),
            });
        }
        if let Some(tx) = &self.summary_tx {
            let _ = tx.send(overview::SummaryRequest::Project {
                key: view.key.clone(),
                name: view.name.clone(),
                state_root: view.state_root.clone(),
                focus: true,
                force,
            });
        }
    }

    /// Where the user is on the tab bar.
    pub(crate) fn place(&self) -> overview::Place {
        if self.on_overview || self.sessions.is_empty() {
            overview::Place::Overview
        } else {
            overview::Place::Tab(self.active)
        }
    }

    fn go_to(&mut self, place: overview::Place) {
        match place {
            overview::Place::Overview => self.show_overview(),
            overview::Place::Tab(i) => self.switch_to(i),
        }
    }

    /// Make the Overview current. The session tab left behind has been seen,
    /// as with any tab switch.
    fn show_overview(&mut self) {
        if self.on_overview {
            return;
        }
        if let Some(left) = self.sessions.get_mut(self.active) {
            left.agent_done_unseen = false;
            left.shell_done_unseen = false;
        }
        self.on_overview = true;
        self.dirty = true;
        self.refresh_overview();
    }

    /// The user is on tab `i`: its project's finished items are seen.
    fn stamp_overview_seen(&mut self, i: usize) {
        let Some(Target::Local(path)) = self.sessions.get(i).map(|s| s.target.clone()) else {
            return;
        };
        let key = canonical_target(&path);
        let now = gaviero_core::instance_status::now_ms();
        let changed = self
            .overview
            .board
            .as_ref()
            .is_some_and(|board| overview::stamp_card_seen(&mut self.state.overview_seen, board, &key, now));
        if changed {
            self.save_state();
        }
        self.refresh_overview();
    }

    fn overview_key(&mut self, key: overview::OverviewKey) {
        self.dirty = true;
        // The recap view scrolls in drawn rows, which depend on the size: a
        // resize since the last key may have moved the bottom.
        let (cols, rows) = (self.cols, self.session_rows());
        self.overview.clamp_recap_scroll(cols, rows);
        let action = self.overview.on_key(key);
        self.overview.clamp_recap_scroll(cols, rows);
        match action {
            overview::OverviewAction::None => {}
            overview::OverviewAction::Jump => self.overview_enter(),
            overview::OverviewAction::Refresh => self.refresh_overview(),
            overview::OverviewAction::Recap => self.request_recap(false),
            overview::OverviewAction::RecapRebuild => self.request_recap(true),
            overview::OverviewAction::FollowUp { card_dir, edit } => {
                let now = gaviero_core::instance_status::now_ms();
                if let Err(e) = gaviero_core::overview::edit_follow_ups(&card_dir, &edit, now) {
                    self.notify(format!("follow-ups: {e:#}"));
                }
                self.refresh_overview();
            }
            overview::OverviewAction::Dismiss => {
                let Some(need) = self.overview.selected_need().cloned() else {
                    return;
                };
                if !need.kind.is_dismissable() {
                    self.notify("answer it in its tab: only finished and failed items are dismissed".to_string());
                    return;
                }
                let now = gaviero_core::instance_status::now_ms();
                self.state.overview_seen.insert(need.item_key, now);
                self.save_state();
                self.refresh_overview();
            }
            overview::OverviewAction::Note => {
                let Some(card) = self.overview.selected_card() else {
                    return;
                };
                let current = card.standing.note.clone().unwrap_or_default();
                self.note = Some((card.card_dir.clone(), rename::RenameDialog::for_note(&current)));
            }
        }
    }

    /// A key for the open note popup; Enter writes the note.
    fn note_key(&mut self, key: rename::RenameKey) {
        let Some((_, dialog)) = self.note.as_mut() else {
            return;
        };
        self.dirty = true;
        match dialog.on_key(key) {
            rename::RenameOutcome::Stay => {}
            rename::RenameOutcome::Close => self.note = None,
            rename::RenameOutcome::Apply(text) => {
                let Some((dir, _)) = self.note.take() else {
                    return;
                };
                if let Err(e) = gaviero_core::overview::write_note(&dir, &text) {
                    self.notify(format!("could not save the note: {e}"));
                }
                self.refresh_overview();
            }
        }
    }

    /// Enter on the Overview: go where the selected item or card lives.
    fn overview_enter(&mut self) {
        let tabs: Vec<overview::TabInfo> = self
            .sessions
            .iter()
            .map(|s| overview::TabInfo {
                pid: s.pid(),
                local: match &s.target {
                    Target::Local(p) => Some(canonical_target(p)),
                    _ => None,
                },
                shell: s.shell.is_some(),
            })
            .collect();
        let project = match &self.overview.recap {
            Some(view) => view.name.clone(),
            None => self
                .overview
                .selected_card()
                .map(|c| c.name.clone())
                .unwrap_or_default(),
        };
        // The recap view goes to the project it shows, whatever the board's
        // selection has become under it.
        let jump = if let Some(jump) = self.overview.jump_for_recap(&tabs) {
            jump
        } else {
            match self.overview.selected_row() {
            Some(overview::Row::Need(_)) => match self.overview.selected_need() {
                Some(need) => overview::jump_for_need(
                    need,
                    self.overview.selected_card(),
                    &tabs,
                    crate::platform::parent_pids,
                ),
                None => overview::Jump::Nothing,
            },
            Some(overview::Row::Card(_)) => self
                .overview
                .selected_card()
                .map_or(overview::Jump::Nothing, |c| overview::jump_for_card(c, &tabs)),
            None => overview::Jump::Nothing,
            }
        };
        match jump {
            overview::Jump::Tab { index, conv } => {
                self.switch_to(index);
                if let Some(conv) = conv
                    && let Some(s) = self.sessions.get(index)
                    && matches!(s.target, Target::Local(_))
                    && let Err(e) = std::fs::write(&s.control, format!("focus {conv}"))
                {
                    tracing::warn!(id = s.id, "could not ask the session to focus a conversation: {e}");
                }
            }
            overview::Jump::Open(path) => {
                let target = Target::Local(path);
                if let Err(e) = self.open(target.clone()) {
                    tracing::error!(target = %target.display(), "opening the session failed: {e:#}");
                    self.notify(format!("could not open {}: {e}", target.display()));
                }
            }
            overview::Jump::Elsewhere(pid) => {
                self.notify(format!("{project} runs in another terminal (pid {pid})"));
            }
            overview::Jump::Details(run_id) => {
                let line = self.overview.board.as_ref().and_then(|b| {
                    b.cards
                        .iter()
                        .flat_map(|c| c.activity.iter())
                        .find(|a| a.run_id.as_deref() == Some(run_id.as_str()))
                        .map(|a| format!("'{}' · {} · {}", a.title, a.outcome, a.summary))
                });
                self.notify(line.unwrap_or_else(|| format!("run {run_id}")));
            }
            overview::Jump::Nothing => {}
        }
    }

    /// An SSH tab as the Overview lists it.
    pub(crate) fn remote_tabs(&self) -> Vec<overview::RemoteTab> {
        self.sessions
            .iter()
            .filter(|s| s.target.is_ssh())
            .map(|s| overview::RemoteTab {
                label: s.label.clone(),
                state: if s.disconnected {
                    "disconnected"
                } else if s.activity.waiting {
                    "agent waiting"
                } else if s.activity.agent {
                    "agent running"
                } else if s.activity.review {
                    "review pending"
                } else {
                    "idle"
                },
            })
            .collect()
    }

    /// A Ctrl+wheel reached the host: mouse reporting is on, so the outer
    /// terminal forwarded its zoom gesture instead of zooming. Turn reporting
    /// off for `theme::ZOOM_PASSTHROUGH_MS` so the next notches zoom the font
    /// of the whole window — every tab at once. Taken before anything else
    /// (dialogs, the tab bar, a disconnected tab) and never forwarded.
    fn begin_zoom(&mut self) {
        if self.zoom.begin(Instant::now()) {
            tracing::info!("zoom: Ctrl+wheel, mouse reporting paused");
            let _ = crate::platform::suspend_mouse_reporting(&mut std::io::stdout());
        }
    }

    /// Loop: once the zoom window has passed, turn mouse reporting back on.
    fn maybe_end_zoom(&mut self) {
        if self.zoom.end_due(Instant::now()) {
            tracing::info!("zoom: mouse reporting resumed");
            let _ = crate::platform::resume_mouse_reporting(&mut std::io::stdout());
        }
    }

    /// A question, the rename popup or the picker owns the keyboard.
    fn modal_open(&self) -> bool {
        self.confirm.is_some() || self.rename.is_some() || self.picker.is_some() || self.note.is_some()
    }

    fn open_rename(&mut self) {
        let Some(s) = self.active_session() else {
            return;
        };
        self.rename = Some(rename::RenameDialog::new(s.id, &s.label));
        self.dirty = true;
    }

    /// Apply a key to the open rename popup; Enter locks the new name on the
    /// tab and persists it.
    fn rename_key(&mut self, key: rename::RenameKey) {
        let Some(dialog) = self.rename.as_mut() else {
            return;
        };
        let tab_id = dialog.tab_id;
        self.dirty = true;
        match dialog.on_key(key) {
            rename::RenameOutcome::Stay => {}
            rename::RenameOutcome::Close => self.rename = None,
            rename::RenameOutcome::Apply(name) => {
                self.rename = None;
                self.apply_rename(tab_id, name);
            }
        }
    }

    /// Lock `name` on session `tab_id`: once renamed by the user, its label
    /// never changes automatically again.
    fn apply_rename(&mut self, tab_id: u64, name: String) {
        let Some(i) = self.index_of(tab_id) else {
            return;
        };
        self.sessions[i].label = name;
        self.sessions[i].custom_label = true;
        if !self.quitting() {
            self.sync_open_names();
            self.save_state();
        }
        self.dirty = true;
    }

    /// Keep `state.names` in step with every currently open renamed tab.
    fn sync_open_names(&mut self) {
        let entries: Vec<(&Target, &str)> = self
            .sessions
            .iter()
            .filter(|s| s.custom_label)
            .map(|s| (&s.target, s.label.as_str()))
            .collect();
        self.state.set_names(&entries);
    }

    fn open_picker(&mut self) {
        let ssh_hosts = dirs::home_dir()
            .map(|home| picker::ssh_config_hosts(&home.join(".ssh").join("config")))
            .unwrap_or_default();
        self.picker = Some(picker::Picker::new_with_ssh(
            self.state.recent.clone(),
            ssh_hosts,
            &self.cwd,
        ));
        self.dirty = true;
    }

    /// Apply a key to the open picker; Enter on a valid path opens it.
    fn picker_key(&mut self, key: picker::PickerKey) {
        let Some(p) = self.picker.as_mut() else {
            return;
        };
        self.dirty = true;
        match p.on_key(key, &self.cwd) {
            picker::PickerOutcome::Stay => {}
            picker::PickerOutcome::Close => self.picker = None,
            picker::PickerOutcome::Open(target) => {
                self.picker = None;
                if let Err(e) = self.open(target.clone()) {
                    tracing::error!(target = %target.display(), "opening the session failed: {e:#}");
                    self.notify(format!("could not open {}: {e}", target.display()));
                }
            }
        }
    }

    /// Alt+T: a shell tab in the current tab's folder.
    fn open_shell_here(&mut self) {
        let target = Target::Shell(shell_start_dir(
            self.active_session().map(|s| &s.target),
            &self.cwd,
        ));
        if let Err(e) = self.open(target.clone()) {
            tracing::error!(target = %target.display(), "opening the shell failed: {e:#}");
            self.notify(format!("could not open a shell: {e}"));
        }
    }

    /// Rows available to a session: everything under the tab bar.
    fn session_rows(&self) -> u16 {
        self.rows.saturating_sub(1)
    }

    /// Start a session for `target` in a new tab and make it active.
    fn open(&mut self, target: Target) -> anyhow::Result<()> {
        self.open_with(target, None, None)
    }

    /// [`Host::open`], with the tab's launch-state file seeded from `launch`
    /// (what a restarting host recorded for it) or, on a normal start, from
    /// the answer the host remembered for this target last time, so a folder
    /// holding a workspace file is not asked about again, and with an optional
    /// `custom_name` restored verbatim (locked against automatic changes).
    fn open_with(
        &mut self,
        target: Target,
        launch: Option<&str>,
        custom_name: Option<String>,
    ) -> anyhow::Result<()> {
        let (label, custom_label) = match custom_name {
            Some(name) => (name, true),
            None => {
                let taken: Vec<String> = self.sessions.iter().map(|s| s.label.clone()).collect();
                (session::label_for(&target, &taken), false)
            }
        };
        let id = self.next_id;
        self.next_id += 1;
        let launch = launch
            .map(str::to_string)
            .or_else(|| self.state.launch_choice(&target).map(str::to_string));
        if let Some(text) = &launch {
            let file = session::launch_state_path(&self.state_dir, id);
            if let Err(e) = std::fs::write(&file, text) {
                tracing::warn!(id, "could not restore the launch choice: {e}");
            }
        }
        let program = self.gaviero_override(&target);
        let mut s = session::spawn(
            id,
            &target,
            label,
            self.session_rows(),
            self.cols,
            &self.state_dir,
            self.tx.clone(),
            self.restart.supervised(),
            program.as_deref(),
            self.free_slot(&target),
            self.cell_px,
        )?;
        s.custom_label = custom_label;
        tracing::info!(id, target = %target.display(), "session opened");
        self.sessions.push(s);
        self.switch_to(self.sessions.len() - 1);
        self.state.note_opened(&target);
        self.sync_open_names();
        self.save_state();
        Ok(())
    }

    fn save_state(&mut self) {
        let Some(path) = &self.state_path else {
            return;
        };
        // `sshHosts` is edited by hand, possibly while the host runs: keep
        // whatever the file holds now rather than an older copy.
        self.state.ssh_hosts = state::load(path).ssh_hosts;
        if let Err(e) = state::save(path, &self.state) {
            tracing::warn!("saving {}: {e}", path.display());
        }
    }

    /// Where gaviero is on an SSH target's machine, when the state file says
    /// (`sshHosts.<host>.gaviero`); read fresh, so a hand edit applies to
    /// the next connection.
    fn gaviero_override(&self, target: &Target) -> Option<String> {
        let host = target.host()?;
        let path = self.state_path.as_ref()?;
        state::load(path).ssh_hosts.get(host)?.gaviero.clone()
    }

    fn index_of(&self, id: u64) -> Option<usize> {
        self.sessions.iter().position(|s| s.id == id)
    }

    /// Make tab `i` current. The tab being left has been seen, so its
    /// "finished" marks clear. The tab made current keeps its agent one
    /// until it is left, but not its shell one: a finished command's output
    /// is on screen with the prompt back, so a lingering `S` would read as a
    /// command still running.
    fn switch_to(&mut self, i: usize) {
        if i >= self.sessions.len() {
            return;
        }
        // Coming from the Overview, the previous tab was not in view.
        if i != self.active
            && !self.on_overview
            && let Some(left) = self.sessions.get_mut(self.active)
        {
            left.agent_done_unseen = false;
            left.shell_done_unseen = false;
        }
        self.active = i;
        self.on_overview = false;
        self.sessions[i].shell_done_unseen = false;
        self.dirty = true;
        self.stamp_overview_seen(i);
    }

    fn notify(&mut self, text: String) {
        self.message = Some((text, Instant::now()));
        self.dirty = true;
    }

    /// The message shown at the right of the tab bar.
    pub(crate) fn bar_notice(&self) -> Option<String> {
        self.message.as_ref().map(|(text, _)| text.clone())
    }

    /// The close guard's title and lines, while it asks.
    pub(crate) fn confirm_popup(&self) -> Option<(String, Vec<String>)> {
        match self.confirm? {
            Confirm::Close { id } => {
                let s = &self.sessions[self.index_of(id)?];
                let mut lines = vec![format!("{} has work in progress:", s.label)];
                lines.extend(s.work.iter().map(|w| format!("  • {w}")));
                lines.push(String::new());
                lines.push("Closing ends it now; that work is lost.".to_string());
                lines.push("y close · any other key cancel".to_string());
                Some((format!(" Close {}? ", s.label), lines))
            }
            Confirm::Quit => {
                let mut lines = vec!["Work in progress:".to_string()];
                lines.extend(
                    self.sessions
                        .iter()
                        .filter(|s| !s.work.is_empty())
                        .map(|s| format!("  • {}: {}", s.label, s.work.join(", "))),
                );
                lines.push(String::new());
                lines.push("Every tab reopens next start, but this work is lost.".to_string());
                lines.push("y quit · any other key cancel".to_string());
                Some((" Quit gaviero? ".to_string(), lines))
            }
        }
    }

    fn expire_message(&mut self) {
        if self
            .message
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() >= MESSAGE_FOR)
        {
            self.message = None;
            self.dirty = true;
        }
    }

    fn active_session(&self) -> Option<&Session> {
        self.sessions.get(self.active)
    }

    /// The user's input (keys, a paste, mouse reports) to the active tab.
    fn send_active(&mut self, bytes: Vec<u8>) {
        if let Some(s) = self.sessions.get_mut(self.active) {
            s.send_input(bytes);
        }
    }

    /// The active tab is a shell tab.
    fn active_shell(&self) -> bool {
        self.active_session().is_some_and(|s| s.shell.is_some())
    }

    /// The active tab is a shell tab with a mouse selection or a scrollbar
    /// drag under way: the pointer over the tab bar then still belongs to it.
    fn shell_selecting(&self) -> bool {
        self.active_session()
            .is_some_and(|s| s.shell.is_some() && (s.selection.dragging || s.scrollbar_drag))
    }

    /// A mouse event over the active shell tab's screen (`shell::mouse`):
    /// `reports` are its SGR reports, sent only when the program running
    /// asked for mouse input; the wheel otherwise scrolls the tab's history
    /// and the left button selects text, copied when it comes up. `row` is
    /// the screen row, `None` over the tab bar (a selection dragged there).
    /// The column right of the screen is the history scrollbar
    /// (`shell::scrollbar_mouse`): press or drag there shows the history at
    /// that row.
    fn shell_mouse(&mut self, pointer: shell::Pointer, row: Option<u16>, col: u16, reports: Vec<String>) {
        let Some(s) = self.sessions.get_mut(self.active) else {
            return;
        };
        let on_bar = row.is_some() && col >= s.parser.screen().size().1;
        match shell::scrollbar_mouse(pointer, on_bar, s.scrollbar_drag) {
            Some(shell::BarMouse::Jump) => {
                if !s.scrollbar_drag {
                    s.selection.clear();
                    s.scrollbar_drag = true;
                }
                s.scroll_to_track_row(row.unwrap_or(0));
                self.dirty = true;
                return;
            }
            Some(shell::BarMouse::End) => {
                s.scrollbar_drag = false;
                return;
            }
            // A press elsewhere: any drag whose release was lost is over.
            None if pointer == shell::Pointer::Press => s.scrollbar_drag = false,
            None => {}
        }
        match shell::mouse(s.parser.screen(), pointer, s.selection.dragging) {
            shell::ShellMouse::Forward => {
                for report in reports {
                    s.send_input(report.into_bytes());
                }
            }
            shell::ShellMouse::Scroll { up } => {
                s.scroll_history(up);
                self.dirty = true;
            }
            shell::ShellMouse::Keys(bytes) => s.send_input(bytes),
            shell::ShellMouse::SelectStart => {
                if let Some(row) = row {
                    s.select_start(row, col);
                    self.dirty = true;
                }
            }
            shell::ShellMouse::SelectExtend => {
                s.select_extend(row, col);
                self.dirty = true;
            }
            shell::ShellMouse::SelectEnd => {
                if let Some(text) = s.select_end() {
                    clipboard::set_text(&text);
                }
                self.dirty = true;
            }
            shell::ShellMouse::Drop => {}
        }
    }

    fn handle(&mut self, event: HostEvent) {
        if is_input(&event) {
            self.restart.note_input();
        }
        match event {
            HostEvent::Output { id, bytes } => self.on_output(id, &bytes),
            HostEvent::Exited { id, code } => {
                tracing::debug!(id, ?code, "session output ended");
                self.poll_exits();
            }
            #[cfg(windows)]
            HostEvent::Key(r) => self.on_key(r),
            #[cfg(windows)]
            HostEvent::Mouse(m) => self.on_mouse(m),
            HostEvent::Resize => self.on_resize(),
            HostEvent::Term(e) => self.on_term(e),
            HostEvent::Relaunch { id } => {
                if let Some(i) = self.index_of(id)
                    && self.sessions[i].restart_pending
                {
                    self.relaunch(i);
                }
            }
            HostEvent::Overview(board) => {
                self.overview.set_board(*board);
                self.dirty = true;
            }
            HostEvent::OverviewRecap(recap) => {
                self.overview.set_recap(*recap);
                self.overview.clamp_recap_scroll(self.cols, self.session_rows());
                self.dirty = true;
            }
            HostEvent::OverviewSummary(summary) => {
                self.overview.set_summary(*summary);
                self.overview.clamp_recap_scroll(self.cols, self.session_rows());
                self.dirty = true;
            }
        }
        self.sync_focus();
        self.sync_summary_visible();
    }

    /// After every event, whatever changed the current tab (a switch, a
    /// close, a new tab, a reorder, a relaunch): the shown tab has focus,
    /// every other one has not (`Session::sync_focus`).
    fn sync_focus(&mut self) {
        // On the Overview no session is shown: none has focus.
        let active = if self.on_overview { usize::MAX } else { self.active };
        for (i, s) in self.sessions.iter_mut().enumerate() {
            s.sync_focus(i == active);
        }
    }

    fn on_output(&mut self, id: u64, bytes: &[u8]) {
        let Some(i) = self.index_of(id) else {
            return;
        };
        let before = self.sessions[i].activity;
        // A background tab's pictures too: it draws its screen when it is
        // made current, but sends a picture only once.
        let pictures = self.sessions[i].feed(bytes);
        self.picture_out.extend(pictures);
        if let Some(path) = self.sessions[i].take_reported_path() {
            self.sessions[i].focus_ready = true;
            // The child reports right before its event loop, after any
            // launch question was answered: keep that answer for next time.
            self.remember_launch_choice(i);
            self.adopt_reported_path(i, path);
        }
        if let Some(dir) = self.sessions[i].take_shell_cwd() {
            self.follow_shell_cwd(i, dir);
        }
        self.note_activity(i, before);
        if i == self.active && !self.on_overview {
            self.dirty = true;
        }
    }

    /// Tab `i`'s activity was `before` and may have changed: work that
    /// ended in a background tab is marked finished until the user has made
    /// the tab current and left it again; any change in the current tab,
    /// which is in view, means its earlier finish has been seen.
    fn note_activity(&mut self, i: usize, before: session::Activity) {
        let active = i == self.active && !self.on_overview;
        let s = &mut self.sessions[i];
        if s.activity == before {
            return;
        }
        if active {
            s.agent_done_unseen = false;
            s.shell_done_unseen = false;
        } else {
            let (agent, shell) = session::finished(before, s.activity);
            s.agent_done_unseen |= agent;
            s.shell_done_unseen |= shell;
        }
        self.dirty = true;
    }

    /// Loop: a shell tab's "waits for the user" guess turns on after a quiet
    /// time with no output at all, so every shell tab is looked at again.
    fn refresh_shells(&mut self) {
        for i in 0..self.sessions.len() {
            if self.sessions[i].shell.is_none() {
                continue;
            }
            let before = self.sessions[i].activity;
            self.sessions[i].refresh_shell_activity();
            self.note_activity(i, before);
        }
    }

    /// A shell tab changed folder (`cd`): it is named after the new one (unless
    /// the user renamed it) and reopens there next time.
    fn follow_shell_cwd(&mut self, i: usize, dir: PathBuf) {
        let new = Target::Shell(dir);
        if self.sessions[i].target == new {
            return;
        }
        let auto_label = (!self.sessions[i].custom_label).then(|| {
            let taken: Vec<String> = self
                .sessions
                .iter()
                .enumerate()
                .filter(|(j, _)| *j != i)
                .map(|(_, s)| s.label.clone())
                .collect();
            session::label_for(&new, &taken)
        });
        let s = &mut self.sessions[i];
        if let Some(label) = auto_label {
            s.label = label;
        }
        s.target = new;
        if !self.quitting() {
            let tabs: Vec<Target> = self.sessions.iter().map(|s| s.target.clone()).collect();
            self.state.set_open(&tabs);
            self.sync_open_names();
            self.save_state();
        }
        self.dirty = true;
    }

    /// A local tab's launch answer, once the child has written it: saved in
    /// the host state so the next host reopens the target the same way
    /// instead of asking again.
    fn remember_launch_choice(&mut self, i: usize) {
        let Some((target, text)) = launch_choice_of(&self.sessions[i]) else {
            return;
        };
        if self.state.remember_launch(&target, text) {
            self.save_state();
        }
    }

    /// An SSH tab's remote gaviero reported the folder it opened (picked on
    /// the remote, or the workspace file chosen there): the tab is named
    /// after it (unless the user renamed it) and remembered as that target,
    /// so reopening goes straight there. Local tabs already know their path
    /// and ignore reports.
    fn adopt_reported_path(&mut self, i: usize, path: String) {
        let Target::Ssh { host, path: known } = &self.sessions[i].target else {
            return;
        };
        if known.as_deref() == Some(path.as_str()) {
            return;
        }
        let old = self.sessions[i].target.clone();
        let new = Target::Ssh {
            host: host.clone(),
            path: Some(path),
        };
        let auto_label = (!self.sessions[i].custom_label).then(|| {
            let taken: Vec<String> = self
                .sessions
                .iter()
                .enumerate()
                .filter(|(j, _)| *j != i)
                .map(|(_, s)| s.label.clone())
                .collect();
            session::label_for(&new, &taken)
        });
        let s = &mut self.sessions[i];
        if let Some(label) = auto_label {
            s.label = label;
        }
        s.target = new.clone();
        tracing::info!(id = s.id, target = %new.display(), "SSH session reported its folder");
        self.state.replace_open(&old, &new);
        self.state.note_opened(&new);
        if !self.quitting() {
            self.sync_open_names();
        }
        self.save_state();
        self.dirty = true;
    }

    /// Handle every session whose child has exited.
    fn poll_exits(&mut self) {
        for i in (0..self.sessions.len()).rev() {
            if self.sessions[i].restart_pending || self.sessions[i].disconnected {
                continue;
            }
            if let Some(code) = self.sessions[i].exit_code() {
                self.on_exit(i, code);
            }
        }
    }

    fn on_exit(&mut self, i: usize, code: u32) {
        if code == SSH_CONNECTION_LOST && self.sessions[i].target.is_ssh() && !self.quitting() {
            let every = self.reconnect_every;
            let s = &mut self.sessions[i];
            s.disconnected = true;
            s.reconnect_at = Some(Instant::now() + every);
            s.work.clear();
            s.unsaved = false;
            s.activity = session::Activity::default();
            let label = s.label.clone();
            let wait = render::countdown(every);
            if s.auto_reconnected {
                tracing::info!(id = s.id, "SSH host still unreachable");
                self.notify(format!("{label}: still unreachable, next try in {wait}"));
            } else {
                tracing::info!(id = s.id, "SSH connection lost");
                self.notify(format!("{label}: connection lost, reconnecting in {wait}"));
            }
            return;
        }
        // A shell's exit code is the user's (`exit 75`), never a restart.
        if code == crate::supervisor::RESTART_EXIT_CODE as u32
            && !self.sessions[i].target.is_shell()
            && !self.quitting()
        {
            let s = &mut self.sessions[i];
            if s.started.elapsed() < crate::supervisor::MIN_RUN {
                // Same back-off as the supervisor: a build that asks for a
                // restart right away must not spin the tab.
                s.restart_pending = true;
                let (id, tx) = (s.id, self.tx.clone());
                tokio::spawn(async move {
                    tokio::time::sleep(crate::supervisor::RESTART_BACKOFF).await;
                    let _ = tx.send(HostEvent::Relaunch { id });
                });
            } else {
                self.relaunch(i);
            }
            return;
        }
        self.close_tab(i, Some(code));
    }

    /// Start the session at `i` again, in the same tab with the same id.
    fn relaunch(&mut self, i: usize) {
        let (id, target, label, custom_label, slot) = {
            let s = &self.sessions[i];
            (s.id, s.target.clone(), s.label.clone(), s.custom_label, s.slot)
        };
        let program = self.gaviero_override(&target);
        match session::spawn(
            id,
            &target,
            label.clone(),
            self.session_rows(),
            self.cols,
            &self.state_dir,
            self.tx.clone(),
            self.restart.supervised(),
            program.as_deref(),
            slot,
            self.cell_px,
        ) {
            Ok(mut fresh) => {
                fresh.custom_label = custom_label;
                tracing::info!(id, "session restarted onto a new build");
                self.delete_pictures_of(slot);
                let old = std::mem::replace(&mut self.sessions[i], fresh);
                retire(old);
                self.notify(format!("{label} restarted onto a new build"));
            }
            Err(e) => {
                tracing::error!(id, "restarting the session failed: {e:#}");
                self.close_tab(i, None);
                self.notify(format!("{label} could not restart: {e}"));
            }
        }
    }

    /// Reconnect every disconnected SSH tab whose next try is due. While the
    /// shown tab waits for one, redraw it so its countdown moves.
    fn auto_reconnect(&mut self) {
        if self.quitting() {
            return;
        }
        let now = Instant::now();
        // `reconnect` replaces the session in place: the indices hold.
        for i in 0..self.sessions.len() {
            let s = &self.sessions[i];
            if s.disconnected && s.reconnect_at.is_some_and(|at| now >= at) {
                self.reconnect(i, true);
            }
        }
        if !self.on_overview && self.active_disconnected() {
            self.dirty = true;
        }
    }

    /// Connect a disconnected SSH tab again, in the same tab: on Enter, or
    /// by itself (`automatic`, [`Self::auto_reconnect`]). The remote gaviero
    /// restores the session it saved when the link dropped.
    fn reconnect(&mut self, i: usize, automatic: bool) {
        let (id, target, label, custom_label, slot) = {
            let s = &self.sessions[i];
            (s.id, s.target.clone(), s.label.clone(), s.custom_label, s.slot)
        };
        let program = self.gaviero_override(&target);
        match session::spawn(
            id,
            &target,
            label.clone(),
            self.session_rows(),
            self.cols,
            &self.state_dir,
            self.tx.clone(),
            self.restart.supervised(),
            program.as_deref(),
            slot,
            self.cell_px,
        ) {
            Ok(mut fresh) => {
                fresh.custom_label = custom_label;
                fresh.auto_reconnected = automatic;
                tracing::info!(id, automatic, "reconnecting the SSH session");
                self.delete_pictures_of(slot);
                let old = std::mem::replace(&mut self.sessions[i], fresh);
                retire(old);
                self.dirty = true;
                self.notify(format!("{label}: reconnecting"));
            }
            Err(e) => {
                tracing::error!(id, "reconnecting failed: {e:#}");
                // Still disconnected: try again after another interval.
                self.sessions[i].reconnect_at = Some(Instant::now() + self.reconnect_every);
                self.dirty = true;
                self.notify(format!("{label} could not reconnect: {e}"));
            }
        }
    }

    /// Ctrl+V in an SSH tab: the remote gaviero would read the remote
    /// machine's clipboard, so paste this machine's text instead (as a
    /// bracketed paste when the remote asked for one). Images do not cross,
    /// so with no text the tab bar says so instead of nothing happening.
    fn paste_local_clipboard(&mut self) {
        let Some(text) = clipboard::get_text().filter(|t| !t.is_empty()) else {
            self.notify("Nothing to paste: only text reaches an SSH tab".to_string());
            return;
        };
        if let Some(s) = self.sessions.get_mut(self.active) {
            let bracketed = s.parser.screen().bracketed_paste();
            s.send_input(crate::panels::terminal::paste_bytes(bracketed, &text));
        }
    }

    /// The active tab is an SSH tab whose connection was lost.
    fn active_disconnected(&self) -> bool {
        self.active_session().is_some_and(|s| s.disconnected)
    }

    /// Remove the tab at `i` and return its session. The open set forgets
    /// it unless the host is quitting. When the current tab goes, the one
    /// before it becomes current.
    fn remove_tab(&mut self, i: usize) -> Session {
        let old = self.sessions.remove(i);
        self.delete_pictures_of(old.slot);
        // A guard or rename popup targeting this tab has nothing left to act on.
        if self.confirm == Some(Confirm::Close { id: old.id }) {
            self.confirm = None;
        }
        if self.rename.as_ref().is_some_and(|r| r.tab_id == old.id) {
            self.rename = None;
        }
        // The launch answer survives the tab in the host state, so
        // reopening the target keeps the same mode; only the per-run file
        // goes.
        if let Some((target, text)) = launch_choice_of(&old) {
            self.state.remember_launch(&target, text);
        }
        let _ = std::fs::remove_file(&old.launch_state);
        // Another tab on the same target (two shells in one folder) keeps
        // it open.
        if !self.sessions.iter().any(|s| s.target == old.target) {
            self.state.note_tab_ended(&old.target, self.quitting());
        }
        if !self.quitting() {
            self.sync_open_names();
        }
        self.save_state();
        self.active = previous_active(self.active, i, self.sessions.len());
        let active = self.active;
        self.switch_to(active);
        self.dirty = true;
        old
    }

    /// The tab at `i` whose child has ended with `code`.
    fn close_tab(&mut self, i: usize, code: Option<u32>) {
        let old = self.remove_tab(i);
        tracing::info!(id = old.id, ?code, "session closed");
        if let Some(code) = code
            && !self.quitting()
        {
            self.notify(format!("{} exited (code {code})", old.label));
        }
        retire(old);
    }

    /// Alt+Q or the tab's close button: the tab goes now; its child is asked
    /// to exit (saving its session state, no question) and killed if it is
    /// still running after `EXIT_GRACE`.
    fn close_session(&mut self, i: usize) {
        if i >= self.sessions.len() {
            return;
        }
        let old = self.remove_tab(i);
        tracing::info!(id = old.id, "session closed by the user");
        if matches!(old.target, Target::Local(_))
            && let Err(e) = std::fs::write(&old.control, "exit")
        {
            tracing::warn!(id = old.id, "could not ask the session to exit: {e}");
        }
        self.notify(format!("closed {}", old.label));
        self.refresh_overview();
        self.ending.retain(|h| !h.is_finished());
        let grace = close_grace(&old.target);
        if let Some(handle) = end_session(old, grace) {
            self.ending.push(handle);
        }
    }

    pub(crate) fn quitting(&self) -> bool {
        self.quit_deadline.is_some()
    }

    /// Restart-on-new-build: once a new build is installed and nothing is in
    /// the way, record the tabs and quit with the restart code (supervised),
    /// or say a restart by hand is needed (not supervised).
    fn check_new_build(&mut self) {
        if self.quitting() {
            return;
        }
        let tabs: Vec<restart::TabWork<'_>> = self
            .sessions
            .iter()
            .map(|s| restart::TabWork {
                label: &s.label,
                work: &s.work,
            })
            .collect();
        let modal_open = self.modal_open();
        let step = self
            .restart
            .check(Instant::now(), |since_input| {
                restart::blocker(&tabs, modal_open, since_input)
            });
        match step {
            restart::Step::Nothing => {}
            restart::Step::Notify(text) => self.notify(text),
            restart::Step::Restart => self.restart_host(),
        }
    }

    /// Record every tab for the next host, then quit like Ctrl+Q does.
    fn restart_host(&mut self) {
        let Some(path) = self.restart.record.clone() else {
            return;
        };
        let record = restart::RestartRecord {
            tabs: self
                .sessions
                .iter()
                .map(|s| restart::RestartTab {
                    path: s.target.clone(),
                    // Launch answers belong to local tabs; an SSH tab's
                    // remote gaviero keeps its own, and a shell has none.
                    launch: match s.target {
                        Target::Local(_) => std::fs::read_to_string(&s.launch_state).ok(),
                        Target::Ssh { .. } | Target::Shell(_) => None,
                    },
                    name: s.custom_label.then(|| s.label.clone()),
                })
                .collect(),
            active: self.active,
            overview_current: self.on_overview,
        };
        if let Err(e) = restart::save_record(&path, &record) {
            tracing::error!("could not record the tabs for a restart: {e}");
            self.restart.give_up();
            self.notify(format!(
                "New gaviero build installed, but the tabs could not be saved for a restart ({e}); restart by hand"
            ));
            return;
        }
        tracing::info!(tabs = record.tabs.len(), "new build installed and every tab idle: restarting the host");
        self.restart.requested = true;
        self.quit_host();
    }

    /// The host quits: every tab is kept for the next start and every child
    /// is asked to exit; `finish_quit` kills those left at the deadline.
    fn quit_host(&mut self) {
        tracing::info!(sessions = self.sessions.len(), "quitting the host");
        self.quit_deadline = Some(Instant::now() + EXIT_GRACE);
        self.dirty = true;
        // Every open tab keeps its launch answer (in `open` and `recent`);
        // answers for targets the host has not seen for a while go.
        self.sync_open_names();
        self.state.prune_launches();
        self.save_state();
        for s in &mut self.sessions {
            if !matches!(s.target, Target::Local(_)) {
                // No control file reaches the remote: ending `ssh` hangs up
                // the remote gaviero, which saves and exits (SIGHUP). A
                // shell has nothing to save.
                s.kill();
            } else if let Err(e) = std::fs::write(&s.control, "exit") {
                tracing::warn!(id = s.id, "could not ask the session to exit: {e}");
            }
        }
    }

    /// While quitting: kill every session still running once the deadline
    /// passes. True when the host is done.
    fn finish_quit(&mut self) -> bool {
        let Some(deadline) = self.quit_deadline else {
            return false;
        };
        if self.sessions.is_empty() {
            return true;
        }
        if Instant::now() < deadline {
            return false;
        }
        for mut s in self.sessions.drain(..) {
            tracing::warn!(id = s.id, "session did not exit in time: killed");
            s.kill();
            retire(s);
        }
        true
    }

    fn run_chord(&mut self, chord: Chord) {
        let n = self.sessions.len();
        if self.on_overview && overview::blocked_on_overview(chord) {
            if chord == Chord::Close {
                self.notify("Overview can't be closed".to_string());
            }
            return;
        }
        match chord {
            // The pinned Overview sits before the first tab and after the
            // last, so these wrap through it.
            Chord::Prev | Chord::Next => {
                let to = overview::step(self.place(), n, chord == Chord::Next);
                self.go_to(to);
            }
            Chord::Overview if self.on_overview && n > 0 => self.switch_to(self.active.min(n - 1)),
            Chord::Overview => self.show_overview(),
            Chord::MoveLeft => self.move_active(-1),
            Chord::MoveRight => self.move_active(1),
            Chord::New if !self.quitting() => self.open_picker(),
            Chord::New => {}
            Chord::NewShell if !self.quitting() => self.open_shell_here(),
            Chord::NewShell => {}
            Chord::Rename if !self.quitting() => self.open_rename(),
            Chord::Rename => {}
            Chord::Close => self.request_close(self.active),
            Chord::QuitAll if !self.quitting() => self.request_quit(),
            Chord::QuitAll => {}
        }
    }

    /// Alt+Shift+Left/Right or Alt+J/K: the current tab trades places with its
    /// neighbour and stays current; nothing happens at either end. The new
    /// order is saved, so the next start reopens the tabs in it.
    fn move_active(&mut self, step: isize) {
        if self.quitting() {
            return;
        }
        let Some(to) = moved_index(self.active, step, self.sessions.len()) else {
            return;
        };
        self.sessions.swap(self.active, to);
        self.active = to;
        self.dirty = true;
        let order: Vec<Target> = self.sessions.iter().map(|s| s.target.clone()).collect();
        self.state.reorder_open(&order);
        self.save_state();
    }

    /// A left click on the tab bar: the close button closes its tab,
    /// anywhere else on a tab switches to it.
    fn click_tab_bar(&mut self, col: u16) {
        if let Some(overview::Place::Tab(i)) = self.close_at(col).map(overview::place_at) {
            self.request_close(i);
        } else if let Some(place) = self.tab_at(col).map(overview::place_at) {
            self.go_to(place);
        }
    }

    /// Close the tab at `i`, asking first when its session has work in
    /// progress (an agent, swarm or shell command running, unsaved files).
    fn request_close(&mut self, i: usize) {
        let Some(s) = self.sessions.get(i) else {
            return;
        };
        if s.work.is_empty() {
            self.close_session(i);
        } else {
            self.confirm = Some(Confirm::Close { id: s.id });
            self.dirty = true;
        }
    }

    /// Quit the host, asking first when any session has work in progress.
    fn request_quit(&mut self) {
        if self.sessions.iter().all(|s| s.work.is_empty()) {
            self.quit_host();
        } else {
            self.confirm = Some(Confirm::Quit);
            self.dirty = true;
        }
    }

    /// The answer to the close guard.
    fn answer_confirm(&mut self, yes: bool) {
        let Some(confirm) = self.confirm.take() else {
            return;
        };
        self.dirty = true;
        if !yes {
            return;
        }
        match confirm {
            Confirm::Close { id } => {
                if let Some(i) = self.index_of(id) {
                    self.close_session(i);
                }
            }
            Confirm::Quit => self.quit_host(),
        }
    }

    /// What the host state looks like to [`keys::route`].
    fn key_view(&self, key: &keys::HostKey) -> keys::HostView {
        keys::HostView {
            confirm_open: self.confirm.is_some(),
            rename_open: self.rename.is_some() || self.note.is_some(),
            picker_open: self.picker.is_some(),
            active_disconnected: !self.on_overview && self.active_disconnected(),
            active_ssh: !self.on_overview && self.active_session().is_some_and(|s| s.target.is_ssh()),
            keyup_swallowed: !key.down && key.vk != 0 && self.swallow_keyups.contains(&key.vk),
            overview_current: self.on_overview,
        }
    }

    /// The one key decision, for both input paths: run what [`keys::route`]
    /// decides. True when the key goes on to the active session, which the
    /// caller then encodes for its child.
    fn take_key(&mut self, key: &keys::HostKey) -> bool {
        use keys::HostRoute;
        let route = keys::route(&self.key_view(key), key);
        if route.takes_key() && key.down && key.vk != 0 && !self.swallow_keyups.contains(&key.vk) {
            self.swallow_keyups.push(key.vk);
        }
        match route {
            HostRoute::Forward => return true,
            HostRoute::Drop => {}
            HostRoute::SwallowKeyUp => self.swallow_keyups.retain(|vk| *vk != key.vk),
            HostRoute::Confirm(yes) => self.answer_confirm(yes),
            HostRoute::Rename(k) if self.note.is_some() => self.note_key(k),
            HostRoute::Rename(k) => self.rename_key(k),
            HostRoute::Overview(k) => self.overview_key(k),
            HostRoute::Picker(k) => self.picker_key(k),
            HostRoute::Chord(chord) => self.run_chord(chord),
            HostRoute::Reconnect => self.reconnect(self.active, false),
            HostRoute::PasteLocalClipboard => self.paste_local_clipboard(),
        }
        false
    }

    /// Windows input path: a console key record. Decided by [`take_key`];
    /// forwarded as the record itself (win32-input-mode), except that an SSH
    /// tab's child reads VT (`encode::ssh_key_record`).
    #[cfg(windows)]
    fn on_key(&mut self, r: encode::KeyRecord) {
        if !self.take_key(&keys::HostKey::from_record(&r)) {
            return;
        }
        let ssh = self.active_session().is_some_and(|s| s.target.is_ssh());
        let bytes = self.keys.encode(&if ssh { encode::ssh_key_record(&r) } else { r });
        if !bytes.is_empty() {
            self.send_active(bytes);
        }
    }

    #[cfg(windows)]
    fn on_mouse(&mut self, m: encode::MouseRecord) {
        if encode::is_zoom_gesture(&m, crate::platform::ctrl_key_held) {
            self.begin_zoom();
            return;
        }
        if self.modal_open() {
            return;
        }
        let selecting = self.shell_selecting() && !self.on_overview;
        if m.row == 0 && !selecting {
            let press = m.flags == 0 && m.buttons & 1 != 0;
            if press {
                self.click_tab_bar(m.col);
            }
            return;
        }
        if self.on_overview {
            return;
        }
        if self.active_disconnected() {
            return;
        }
        // Translated even when not sent, so the button state stays right.
        let reports = self.mouse.translate(&m, 1);
        if self.active_shell() {
            let pointer = record_pointer(&m, selecting);
            self.shell_mouse(pointer, m.row.checked_sub(1), m.col, reports);
            return;
        }
        for report in reports {
            self.send_active(report.into_bytes());
        }
    }

    /// The tab-bar index under column `col` (0 is the Overview).
    fn tab_at(&self, col: u16) -> Option<usize> {
        let titles = render::tab_titles(self);
        let badges = render::tab_badges(self);
        render::tab_bar(self, &titles, &badges).tab_at_x(col, 0)
    }

    /// The tab whose close button is at column `col` of the tab bar.
    fn close_at(&self, col: u16) -> Option<usize> {
        let titles = render::tab_titles(self);
        let badges = render::tab_badges(self);
        render::tab_bar(self, &titles, &badges).close_at_x(col, 0)
    }

    fn on_resize(&mut self) {
        // A zoom step changes the grid: the user is still zooming.
        self.zoom.extend(Instant::now());
        if let Ok((cols, rows)) = crossterm::terminal::size() {
            self.rows = rows;
            self.cols = cols;
        }
        self.refresh_cell_px();
        let (rows, cols) = (self.session_rows(), self.cols);
        for s in &mut self.sessions {
            s.resize(rows, cols, self.cell_px);
        }
        self.dirty = true;
    }

    /// Unix input path: crossterm events, re-encoded as VT bytes.
    fn on_term(&mut self, event: Event) {
        match event {
            // Unix reports no key-ups (no keyboard enhancement is asked for);
            // drop any anyway, the child reads VT.
            Event::Key(k) if k.kind != KeyEventKind::Release => self.on_term_key(k),
            Event::Mouse(m) => self.on_term_mouse(m),
            Event::Paste(text) => {
                if self.confirm.is_none()
                    && let Some(rename) = &mut self.rename
                {
                    rename.paste(&text);
                    self.dirty = true;
                    return;
                }
                if self.confirm.is_none()
                    && let Some((_, note)) = &mut self.note
                {
                    note.paste(&text);
                    self.dirty = true;
                    return;
                }
                if self.on_overview {
                    return;
                }
                let view = keys::HostView {
                    confirm_open: self.confirm.is_some(),
                    rename_open: self.rename.is_some(),
                    picker_open: self.picker.is_some(),
                    active_disconnected: self.active_disconnected(),
                    ..keys::HostView::default()
                };
                if keys::paste_goes_to_session(&view)
                    && let Some(s) = self.sessions.get_mut(self.active)
                {
                    let bracketed = s.parser.screen().bracketed_paste();
                    s.send_input(crate::panels::terminal::paste_bytes(bracketed, &text));
                }
            }
            _ => {}
        }
    }

    /// Unix input path: a crossterm key event. Decided by [`take_key`];
    /// forwarded as VT bytes, with Shift+Enter / Alt+Enter kept apart from
    /// Enter for gaviero ([`keys::vt_override`]); a shell gets what a plain
    /// terminal sends.
    fn on_term_key(&mut self, k: KeyEvent) {
        if !self.take_key(&keys::HostKey::from_event(&k)) {
            return;
        }
        let Some(s) = self.active_session() else {
            return;
        };
        let bytes = match keys::vt_override(&k).filter(|_| s.shell.is_none()) {
            Some(bytes) => bytes.to_vec(),
            None => {
                let app_cursor = s.parser.screen().application_cursor();
                crate::panels::terminal::key_event_to_bytes(&k, app_cursor)
            }
        };
        if !bytes.is_empty() {
            self.send_active(bytes);
        }
    }

    fn on_term_mouse(&mut self, m: MouseEvent) {
        if crate::platform::is_terminal_zoom_gesture(&m) {
            self.begin_zoom();
            return;
        }
        if self.modal_open() {
            return;
        }
        if m.row == 0 && (self.on_overview || !self.shell_selecting()) {
            if m.kind == MouseEventKind::Down(MouseButton::Left) {
                self.click_tab_bar(m.column);
            }
            return;
        }
        if self.on_overview {
            // The wheel moves the selection; nothing reaches a session.
            match m.kind {
                MouseEventKind::ScrollUp => self.overview_key(overview::OverviewKey::Up),
                MouseEventKind::ScrollDown => self.overview_key(overview::OverviewKey::Down),
                _ => {}
            }
            return;
        }
        if self.active_disconnected() {
            return;
        }
        let report = term_mouse_report(&m, 1);
        if self.active_shell() {
            let pointer = term_pointer(&m);
            self.shell_mouse(pointer, m.row.checked_sub(1), m.column, report.into_iter().collect());
            return;
        }
        if let Some(report) = report {
            self.send_active(report.into_bytes());
        }
    }
}

impl Drop for Host {
    /// A host that stops with sessions still open (an error) takes their
    /// children with it rather than leaving them without a terminal.
    fn drop(&mut self) {
        for s in &mut self.sessions {
            s.kill();
        }
    }
}

/// The SGR report for a crossterm mouse event, rows shifted up by
/// `row_offset`; `None` for bare motion and rows above the offset.
fn term_mouse_report(m: &MouseEvent, row_offset: u16) -> Option<String> {
    if m.row < row_offset {
        return None;
    }
    let button = |b: MouseButton| match b {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
    };
    let (code, press) = match m.kind {
        MouseEventKind::Down(b) => (button(b), true),
        MouseEventKind::Up(b) => (button(b), false),
        MouseEventKind::Drag(b) => (button(b) + 32, true),
        MouseEventKind::ScrollUp => (64, true),
        MouseEventKind::ScrollDown => (65, true),
        MouseEventKind::ScrollLeft => (66, true),
        MouseEventKind::ScrollRight => (67, true),
        MouseEventKind::Moved => return None,
    };
    let mut mods = 0;
    if m.modifiers.contains(KeyModifiers::SHIFT) {
        mods += 4;
    }
    if m.modifiers.contains(KeyModifiers::ALT) {
        mods += 8;
    }
    if m.modifiers.contains(KeyModifiers::CONTROL) {
        mods += 16;
    }
    Some(encode::sgr_mouse(
        code + mods,
        m.column,
        m.row - row_offset,
        press,
    ))
}

/// A crossterm mouse event as a shell tab reads it (`shell::mouse`).
fn term_pointer(m: &MouseEvent) -> shell::Pointer {
    match m.kind {
        MouseEventKind::ScrollUp => shell::Pointer::Wheel { up: true },
        MouseEventKind::ScrollDown => shell::Pointer::Wheel { up: false },
        MouseEventKind::Down(MouseButton::Left) => shell::Pointer::Press,
        MouseEventKind::Drag(MouseButton::Left) => shell::Pointer::Drag,
        MouseEventKind::Up(MouseButton::Left) => shell::Pointer::Release,
        _ => shell::Pointer::Other,
    }
}

/// A console mouse record as a shell tab reads it (`shell::mouse`).
/// Windows reports the button *state*, so `left_held` says whether the left
/// button was down before: the host's own selection drag, the only time it
/// needs to know.
#[cfg_attr(not(windows), allow(dead_code))]
fn record_pointer(m: &encode::MouseRecord, left_held: bool) -> shell::Pointer {
    if let Some(up) = encode::wheel_up(m) {
        return shell::Pointer::Wheel { up };
    }
    if encode::is_any_wheel(m) {
        return shell::Pointer::Other;
    }
    let left = m.buttons & 1 != 0;
    match (left_held, left) {
        (false, true) if !encode::is_move(m) => shell::Pointer::Press,
        (true, true) if encode::is_move(m) => shell::Pointer::Drag,
        (true, false) => shell::Pointer::Release,
        _ => shell::Pointer::Other,
    }
}

/// A local target as the Overview keys it: canonical, verbatim prefix
/// stripped (`gaviero_core::overview`).
fn canonical_target(path: &std::path::Path) -> PathBuf {
    std::fs::canonicalize(path)
        .map(|p| gaviero_core::util::fs::simplify_path(&p))
        .unwrap_or_else(|_| path.to_path_buf())
}

/// Keyboard and mouse events: the user is working in the host.
fn is_input(event: &HostEvent) -> bool {
    match event {
        #[cfg(windows)]
        HostEvent::Key(_) | HostEvent::Mouse(_) => true,
        HostEvent::Term(e) => matches!(e, Event::Key(_) | Event::Mouse(_) | Event::Paste(_)),
        _ => false,
    }
}

/// A local session's launch answer (the text of its launch-state file), when
/// the child has written one. SSH tabs keep their answer on the remote.
fn launch_choice_of(s: &Session) -> Option<(Target, String)> {
    if !matches!(s.target, Target::Local(_)) {
        return None;
    }
    let text = std::fs::read_to_string(&s.launch_state).ok()?;
    (!text.trim().is_empty()).then(|| (s.target.clone(), text))
}

/// Where the tab at `active` goes when moved by `step` among `len` tabs;
/// `None` past either end (no wrap).
fn moved_index(active: usize, step: isize, len: usize) -> Option<usize> {
    let to = active.checked_add_signed(step)?;
    (to < len && to != active).then_some(to)
}

/// The current tab after removing tab `removed`, `len` tabs left: the one
/// before a removed current tab, otherwise the same session as before.
fn previous_active(active: usize, removed: usize, len: usize) -> usize {
    let active = if removed <= active {
        active.saturating_sub(1)
    } else {
        active
    };
    active.min(len.saturating_sub(1))
}

/// How long a closed tab's child gets to exit on its own before it is
/// killed. A local gaviero was asked to exit through its control file; an
/// SSH tab has no such channel, and ending `ssh` at once is what tells the
/// remote gaviero to save and exit (it gets SIGHUP). A shell has nothing to
/// save: a command it ran was confirmed by the close guard.
fn close_grace(target: &Target) -> Duration {
    match target {
        Target::Local(_) => EXIT_GRACE,
        Target::Ssh { .. } | Target::Shell(_) => Duration::ZERO,
    }
}

/// Where Alt+T starts a shell: the current tab's folder — a gaviero tab's
/// folder (a workspace file's own folder), a shell tab's working directory
/// — else, with an SSH tab or none, the folder the host was started in.
fn shell_start_dir(active: Option<&Target>, host_cwd: &std::path::Path) -> PathBuf {
    let dir = match active {
        Some(Target::Local(path)) if path.is_dir() => Some(path.clone()),
        Some(Target::Local(path)) => path.parent().map(PathBuf::from),
        Some(Target::Shell(dir)) => Some(dir.clone()),
        Some(Target::Ssh { .. }) | None => None,
    };
    dir.filter(|d| d.is_dir())
        .unwrap_or_else(|| host_cwd.to_path_buf())
}

/// End a closed session off the host loop: give its child `grace` to exit
/// on its own (it was asked to), then kill it.
fn end_session(mut session: Session, grace: Duration) -> Option<std::thread::JoinHandle<()>> {
    let spawned = std::thread::Builder::new()
        .name("session-end".into())
        .spawn(move || {
            let deadline = Instant::now() + grace;
            while session.exit_code().is_none() {
                if Instant::now() >= deadline {
                    tracing::warn!(id = session.id, "closed session did not exit in time: killed");
                    session.kill();
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = std::fs::remove_file(&session.control);
            drop(session);
        });
    spawned
        .map_err(|e| tracing::warn!("could not end a session in the background: {e}"))
        .ok()
}

/// Wait (bounded) for sessions still being ended: one closed with the last
/// tab may still be saving its state.
fn wait_for_ending(ending: Vec<std::thread::JoinHandle<()>>) {
    let deadline = Instant::now() + EXIT_GRACE + Duration::from_secs(1);
    while ending.iter().any(|h| !h.is_finished()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Drop a finished session off the host loop: closing a pseudo console can
/// wait for its output to drain.
fn retire(session: Session) {
    let _ = std::fs::remove_file(&session.control);
    let spawned = std::thread::Builder::new()
        .name("session-retire".into())
        .spawn(move || drop(session));
    if let Err(e) = spawned {
        tracing::warn!("could not close a session in the background: {e}");
    }
}

/// Start the host's input reader for this platform.
fn spawn_input_reader(tx: UnboundedSender<HostEvent>) {
    #[cfg(windows)]
    input_windows::spawn_console_reader(tx);
    #[cfg(not(windows))]
    input_term::spawn_crossterm_reader(tx);
}

/// What the host opens at startup: the given path, or the sessions still
/// open when the host last ended (local ones that still exist, and every
/// SSH one), else the current directory.
fn initial_paths(launch: &HostLaunch, saved: &state::HostState) -> Result<Vec<Target>, String> {
    let cwd = || {
        std::env::current_dir()
            .map(|p| vec![Target::Local(p)])
            .map_err(|e| format!("reading the current directory: {e}"))
    };
    match launch {
        HostLaunch::Path(p) => gaviero_core::util::fs::canonicalize_simplified(p)
            .map(|p| vec![Target::Local(p)])
            .map_err(|e| format!("resolving path {}: {e}", p.display())),
        HostLaunch::Reopen => {
            let open: Vec<Target> = saved
                .open
                .iter()
                .filter(|p| state::still_openable(p))
                .cloned()
                .collect();
            if open.is_empty() { cwd() } else { Ok(open) }
        }
    }
}

/// The folder this host writes `gaviero-sessions.log` to, also passed to its
/// local tabs (`LOG_DIR_ENV`) for their `gaviero.log`. A host on its own state
/// file (`GAVIERO_SESSION_HOST_STATE`) logs beside that file: one host per
/// state file ([`claim_instance`]) makes that one host per log, so a second
/// host — a test, a demo recording — never truncates a running host's logs.
/// Otherwise `GAVIERO_LOG_DIR`, else the default cache folder.
pub(crate) fn host_log_dir() -> PathBuf {
    log_dir_for(state::state_override().as_deref(), crate::log_dir)
}

/// [`host_log_dir`] for a state-file override (`state`) and the log folder
/// used without one (`fallback`).
fn log_dir_for(state: Option<&std::path::Path>, fallback: impl FnOnce() -> PathBuf) -> PathBuf {
    state
        .and_then(|state| state.parent())
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(fallback)
}

/// Log to `gaviero-sessions.log` in [`host_log_dir`]; children log to
/// `gaviero.log` there.
fn init_logging() {
    let log_dir = host_log_dir();
    let _ = std::fs::create_dir_all(&log_dir);
    let Ok(log_file) = std::fs::File::create(log_dir.join("gaviero-sessions.log")) else {
        return;
    };
    tracing_subscriber::fmt()
        .with_writer(std::sync::Mutex::new(log_file))
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("GAVIERO_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("debug")),
        )
        .init();
}

/// Run the session host; returns the process exit code.
pub(crate) fn run(launch: HostLaunch) -> i32 {
    init_logging();
    let state_path = state::state_path();
    let mut saved = state_path.as_deref().map(state::load).unwrap_or_default();
    // After a restart onto a new build: the tabs the previous host had,
    // whatever this host was launched with.
    let restarted = crate::supervisor::host_restart_record()
        .and_then(|path| restart::take_record(&path));
    let initial = match restarted {
        Some(record) => record,
        None => match initial_paths(&launch, &saved) {
            Ok(paths) => restart::RestartRecord {
                tabs: paths
                    .into_iter()
                    .map(|path| {
                        let name = saved.name_for(&path).map(str::to_string);
                        restart::RestartTab {
                            path,
                            launch: None,
                            name,
                        }
                    })
                    .collect(),
                active: usize::MAX,
                overview_current: false,
            },
            Err(msg) => {
                eprintln!("gaviero: {msg}");
                return 2;
            }
        },
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("gaviero: starting the async runtime: {e}");
            return 1;
        }
    };
    let state_dir = dirs::cache_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("gaviero")
        .join(format!("session-host-{}", std::process::id()));
    if let Err(e) = std::fs::create_dir_all(&state_dir) {
        eprintln!("gaviero: creating {}: {e}", state_dir.display());
        return 1;
    }
    // The open set and its custom names are rebuilt from the tabs this run
    // actually opens.
    saved.open.clear();
    saved.names.clear();
    let result = runtime.block_on(host_loop(initial, state_dir.clone(), saved, state_path));
    // Sessions retired on background threads may still be closing.
    runtime.shutdown_timeout(Duration::from_secs(2));
    let _ = std::fs::remove_dir_all(&state_dir);
    match result {
        Ok(code) => code,
        Err(e) => {
            let _ = crate::restore_terminal();
            tracing::error!("session host failed: {e:#}");
            eprintln!("gaviero: {e:#}");
            1
        }
    }
}

/// Write picture commands to the host's terminal.
fn write_pictures(out: &mut impl std::io::Write, commands: &[u8]) -> std::io::Result<()> {
    if commands.is_empty() {
        return Ok(());
    }
    out.write_all(commands)?;
    out.flush()
}

/// Runs the host until it ends; the exit code (the restart code when it
/// ends to restart onto a new build). `initial.active` is the tab to make
/// current after a restart, `usize::MAX` on a normal start (the last tab
/// opened stays current).
async fn host_loop(
    initial: restart::RestartRecord,
    state_dir: PathBuf,
    saved: state::HostState,
    state_path: Option<PathBuf>,
) -> anyhow::Result<i32> {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = crate::restore_terminal();
        default_hook(info);
    }));

    enable_raw_mode().context("enabling raw mode")?;
    let mut stdout = std::io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)
        .context("entering alternate screen")?;
    crate::platform::set_bracketed_paste(&mut stdout, true).context("enabling bracketed paste")?;
    crate::platform::enable_vt_mouse_passthrough(&mut stdout)
        .context("enabling VT mouse passthrough")?;
    // The sessions own the keyboard; Ctrl+C must never end the host.
    crate::platform::ignore_console_interrupts();
    let _guard = crate::TerminalGuard;
    // Unix: a terminal that speaks the kitty keyboard protocol tells the
    // host Shift+Enter apart from Enter, which the tabs then get as Alt+Enter
    // (`keys::vt_override`). Before the input reader starts: the query reads
    // its answer from stdin. The guard pops the flags on every exit path.
    crate::platform::enable_key_disambiguation(&mut stdout, crate::platform::HOST_KEY_FLAGS)
        .context("asking for unambiguous keys")?;
    let mut terminal = ratatui::Terminal::new(ratatui::backend::CrosstermBackend::new(stdout))
        .context("creating terminal")?;

    let (tx, mut rx) = unbounded_channel();
    spawn_input_reader(tx.clone());
    let (cols, rows) = crossterm::terminal::size().context("reading the terminal size")?;
    let mut host = Host::new(rows, cols, state_dir, tx, saved, state_path);
    if crate::pictures::support_here().is_some() {
        host.turn_pictures_on();
    }
    host.start_overview();
    let mut last_error = None;
    let restarted = initial.active != usize::MAX;
    for tab in initial.tabs {
        if let Err(e) = host.open_with(tab.path.clone(), tab.launch.as_deref(), tab.name) {
            tracing::error!(target = %tab.path.display(), "opening the session failed: {e:#}");
            host.notify(format!("could not open {}: {e}", tab.path.display()));
            last_error = Some(e);
        }
    }
    if host.sessions.is_empty() {
        return Err(last_error.unwrap_or_else(|| anyhow::anyhow!("no session to open")));
    }
    if restarted {
        host.switch_to(initial.active.min(host.sessions.len() - 1));
        if initial.overview_current {
            host.show_overview();
        }
        if last_error.is_none() {
            host.notify("restarted onto a new build".to_string());
        }
    }

    let mut tick = tokio::time::interval(RENDER_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_render: Option<Instant> = None;
    let mut last_poll = Instant::now();
    loop {
        // Before the draw: its cells show what these send.
        let pictures = std::mem::take(&mut host.picture_out);
        write_pictures(terminal.backend_mut(), &pictures).context("sending pictures")?;
        if host.dirty && last_render.is_none_or(|at| at.elapsed() >= RENDER_EVERY) {
            terminal
                .draw(|frame| render::draw(&host, frame))
                .context("drawing")?;
            host.dirty = false;
            last_render = Some(Instant::now());
        }
        tokio::select! {
            event = rx.recv() => {
                if let Some(event) = event {
                    host.handle(event);
                    for _ in 0..64 {
                        match rx.try_recv() {
                            Ok(event) => host.handle(event),
                            Err(_) => break,
                        }
                    }
                }
            }
            _ = tick.tick() => {}
        }
        host.maybe_end_zoom();
        if last_poll.elapsed() >= EXIT_POLL_EVERY {
            host.poll_exits();
            host.auto_reconnect();
            host.refresh_shells();
            host.expire_message();
            host.check_new_build();
            last_poll = Instant::now();
        }
        if host.finish_quit() || host.sessions.is_empty() {
            break;
        }
    }
    if host.pictures {
        let _ = write_pictures(terminal.backend_mut(), &every_picture_deleted());
    }
    drop(terminal);
    crate::restore_terminal().context("restoring terminal")?;
    wait_for_ending(std::mem::take(&mut host.ending));
    Ok(if host.restart.requested {
        crate::supervisor::RESTART_EXIT_CODE
    } else {
        0
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    #[test]
    fn the_lowest_free_slot_is_used() {
        assert_eq!(lowest_free_slot(&[]), Some(1));
        assert_eq!(lowest_free_slot(&[1, 2, 4]), Some(3));
        assert_eq!(lowest_free_slot(&[3, 2]), Some(1));
        let all: Vec<u8> = (1..=255).collect();
        assert_eq!(lowest_free_slot(&all), None);
        assert_eq!(lowest_free_slot(&all[..254]), Some(255));

        // A shell tab gets none, nor does any tab of a host whose terminal
        // shows no pictures.
        let (tx, _rx) = unbounded_channel();
        let state = state::HostState::default();
        let mut host = Host::new(24, 80, PathBuf::new(), tx, state, None);
        let local = Target::Local(PathBuf::from("/x"));
        assert_eq!(host.free_slot(&local), None);
        assert!(host.picture_out.is_empty());
        host.pictures = true;
        assert_eq!(host.free_slot(&local), Some(1));
        assert_eq!(host.free_slot(&Target::Shell(PathBuf::from("/x"))), None);
        host.delete_pictures_of(None);
        assert!(host.picture_out.is_empty());
        host.delete_pictures_of(Some(2));
        assert_eq!(host.picture_out, b"\x1b_Ga=d,d=R,x=131073,y=196607,q=2\x1b\\");
    }

    #[test]
    fn zoom_window_suspends_once_extends_on_resize_and_resumes_after() {
        let len = ZoomWindow::length();
        let t0 = Instant::now();
        let mut z = ZoomWindow::default();
        // A resize with no window open does not open one.
        z.extend(t0);
        assert!(!z.end_due(t0 + len * 2));
        // The first gesture turns reporting off; later ones only push out.
        assert!(z.begin(t0));
        assert!(!z.begin(t0 + len / 2));
        assert!(!z.end_due(t0 + len));
        // A zoom step (resize) keeps it open past the gesture's deadline.
        z.extend(t0 + len);
        assert!(!z.end_due(t0 + len + len / 2));
        assert!(z.end_due(t0 + len * 2));
        // Closed: nothing more to resume.
        assert!(!z.end_due(t0 + len * 3));
    }

    #[test]
    fn console_records_read_as_shell_pointer_events() {
        use shell::Pointer;
        let rec = |buttons: u32, flags: u32| encode::MouseRecord {
            col: 3,
            row: 4,
            buttons,
            ctrl_state: 0,
            flags,
        };
        // Left down (flags 0, or 2 = double click), moved while held, up.
        assert_eq!(record_pointer(&rec(1, 0), false), Pointer::Press);
        assert_eq!(record_pointer(&rec(1, 2), false), Pointer::Press);
        assert_eq!(record_pointer(&rec(1, 1), true), Pointer::Drag);
        assert_eq!(record_pointer(&rec(0, 0), true), Pointer::Release);
        // Not selecting: a held move or a release is nothing to the shell.
        assert_eq!(record_pointer(&rec(1, 1), false), Pointer::Other);
        assert_eq!(record_pointer(&rec(0, 0), false), Pointer::Other);
        // Bare motion, other buttons, a horizontal wheel.
        assert_eq!(record_pointer(&rec(0, 1), false), Pointer::Other);
        assert_eq!(record_pointer(&rec(2, 0), false), Pointer::Other);
        assert_eq!(record_pointer(&rec(120 << 16, 8), false), Pointer::Other);
        // A wheel notch, held button or not.
        assert_eq!(record_pointer(&rec(120 << 16, 4), true), Pointer::Wheel { up: true });
        assert_eq!(
            record_pointer(&rec((-120i16 as u16 as u32) << 16, 4), false),
            Pointer::Wheel { up: false }
        );
    }

    #[test]
    fn crossterm_events_read_as_shell_pointer_events() {
        use shell::Pointer;
        let ev = |kind| MouseEvent {
            kind,
            column: 1,
            row: 2,
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(term_pointer(&ev(MouseEventKind::Down(MouseButton::Left))), Pointer::Press);
        assert_eq!(term_pointer(&ev(MouseEventKind::Drag(MouseButton::Left))), Pointer::Drag);
        assert_eq!(term_pointer(&ev(MouseEventKind::Up(MouseButton::Left))), Pointer::Release);
        assert_eq!(term_pointer(&ev(MouseEventKind::ScrollUp)), Pointer::Wheel { up: true });
        assert_eq!(term_pointer(&ev(MouseEventKind::Down(MouseButton::Right))), Pointer::Other);
        assert_eq!(term_pointer(&ev(MouseEventKind::Moved)), Pointer::Other);
    }

    #[test]
    fn ssh_tabs_are_ended_at_once_and_local_ones_get_the_grace() {
        assert_eq!(close_grace(&Target::Local(PathBuf::from("a"))), EXIT_GRACE);
        let ssh = Target::Ssh {
            host: "vps".into(),
            path: None,
        };
        assert_eq!(close_grace(&ssh), Duration::ZERO);
        assert_eq!(close_grace(&Target::Shell(PathBuf::from("a"))), Duration::ZERO);
    }

    #[test]
    fn a_new_shell_starts_in_the_current_tabs_folder() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("proj");
        std::fs::create_dir(&proj).unwrap();
        let ws = proj.join("team.gaviero-workspace");
        std::fs::write(&ws, "{}").unwrap();
        let host_cwd = dir.path();
        let start = |t: Option<Target>| shell_start_dir(t.as_ref(), host_cwd);
        assert_eq!(start(Some(Target::Local(proj.clone()))), proj);
        // A workspace file: its folder.
        assert_eq!(start(Some(Target::Local(ws))), proj);
        // A shell tab: where it is now.
        assert_eq!(start(Some(Target::Shell(proj.clone()))), proj);
        // An SSH tab, no tab, or a folder gone: where the host started.
        let ssh = Target::Ssh { host: "vps".into(), path: Some("/srv".into()) };
        assert_eq!(start(Some(ssh)), host_cwd);
        assert_eq!(start(None), host_cwd);
        assert_eq!(start(Some(Target::Local(dir.path().join("gone")))), host_cwd);
    }

    #[test]
    fn sessions_alone_reopens() {
        assert_eq!(
            sessions_requested(&args(&["--sessions"])),
            Some(Ok(HostLaunch::Reopen))
        );
    }

    #[test]
    fn sessions_with_a_path_on_either_side() {
        let want = Some(Ok(HostLaunch::Path(PathBuf::from("C:\\x"))));
        assert_eq!(sessions_requested(&args(&["--sessions", "C:\\x"])), want);
        assert_eq!(sessions_requested(&args(&["C:\\x", "--sessions"])), want);
    }

    #[test]
    fn sessions_rejects_other_flags_and_extra_paths() {
        assert!(matches!(
            sessions_requested(&args(&["--sessions", "--folder"])),
            Some(Err(_))
        ));
        assert!(matches!(
            sessions_requested(&args(&["--sessions", "a", "b"])),
            Some(Err(_))
        ));
    }

    #[test]
    fn a_moved_tab_stops_at_either_end() {
        assert_eq!(moved_index(1, -1, 3), Some(0));
        assert_eq!(moved_index(1, 1, 3), Some(2));
        assert_eq!(moved_index(0, -1, 3), None);
        assert_eq!(moved_index(2, 1, 3), None);
        assert_eq!(moved_index(0, 1, 1), None);
    }

    #[test]
    fn crossterm_mouse_reports() {
        let mouse = |kind, row| MouseEvent {
            kind,
            column: 9,
            row,
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(
            term_mouse_report(&mouse(MouseEventKind::Down(MouseButton::Left), 5), 1),
            Some("\x1b[<0;10;5M".to_string())
        );
        assert_eq!(
            term_mouse_report(&mouse(MouseEventKind::ScrollDown, 5), 1),
            Some("\x1b[<65;10;5M".to_string())
        );
        assert_eq!(
            term_mouse_report(&mouse(MouseEventKind::Down(MouseButton::Left), 0), 1),
            None
        );
        assert_eq!(term_mouse_report(&mouse(MouseEventKind::Moved, 5), 1), None);
    }

    #[test]
    fn closing_the_current_tab_selects_the_one_before_it() {
        // Tabs 0..=3, current 2, close 2: tab 1 is current.
        assert_eq!(previous_active(2, 2, 3), 1);
        // Closing the first tab while it is current: the new first one.
        assert_eq!(previous_active(0, 0, 2), 0);
        // Closing a tab before the current one keeps the same session.
        assert_eq!(previous_active(2, 0, 3), 1);
        // Closing a tab after the current one changes nothing.
        assert_eq!(previous_active(1, 3, 3), 1);
        // The last tab gone.
        assert_eq!(previous_active(0, 0, 0), 0);
    }

    #[test]
    fn a_host_on_its_own_state_file_logs_beside_it() {
        let fallback = || PathBuf::from("default-logs");
        let folder = PathBuf::from(if cfg!(windows) { "C:\\demo\\out" } else { "/demo/out" });
        assert_eq!(log_dir_for(Some(&folder.join("session-host.json")), fallback), folder);
        // No override, or a bare file name with no folder: the usual folder.
        assert_eq!(log_dir_for(None, fallback), PathBuf::from("default-logs"));
        assert_eq!(
            log_dir_for(Some(Path::new("session-host.json")), fallback),
            PathBuf::from("default-logs")
        );
    }

    #[test]
    fn no_sessions_flag_is_not_a_host() {
        assert_eq!(sessions_requested(&args(&["a"])), None);
        assert_eq!(sessions_requested(&args(&[])), None);
    }
}
