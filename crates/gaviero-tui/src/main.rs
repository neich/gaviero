mod app;
mod editor;
mod event;
mod keymap;
mod notify;
mod panels;
mod pictures;
mod platform;
mod session_host;
mod setup;
mod supervisor;
mod theme;
mod thinking;
mod widgets;

use anyhow::{Context, Result};
use clap::Parser;
use crossterm::{
    event::{
        DisableFocusChange, DisableMouseCapture, EnableFocusChange, EnableMouseCapture,
        MouseEventKind,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use app::App;
use event::EventLoop;

const CHAT_STREAM_RENDER_INTERVAL: Duration = Duration::from_millis(100);
const CHAT_SPINNER_RENDER_INTERVAL: Duration = Duration::from_millis(500);

/// Set by scripts/deploy.sh and the release workflow; None in a plain cargo build.
pub(crate) const BUILD: Option<&str> = option_env!("GAVIERO_BUILD");

#[derive(Parser)]
#[command(
    name = "gaviero",
    version,
    about = "Terminal code editor for AI agent orchestration"
)]
struct Cli {
    /// Path to open (directory or .gaviero-workspace file)
    #[arg(default_value = ".")]
    path: PathBuf,

    /// Open PATH as a multi-folder workspace. Reuses the
    /// `*.gaviero-workspace` file already in PATH, or asks which sub-folders
    /// to include and writes `<dirname>.gaviero-workspace`.
    #[arg(long)]
    workspace: bool,

    /// Open PATH as a plain folder even when it holds a
    /// `*.gaviero-workspace` file, without asking.
    #[arg(long, conflicts_with = "workspace")]
    folder: bool,

    /// Run a session host: several gaviero sessions in this terminal,
    /// switched with Alt+Left/Right (Alt+Shift+Left/Right or Alt+J/K moves a tab,
    /// Alt+N opens one, Alt+Q closes one, Ctrl+Q quits all and reopens
    /// them next time).
    /// With PATH, opens only PATH; without, reopens the last set.
    #[arg(long, conflicts_with_all = ["workspace", "folder"])]
    sessions: bool,

    /// Choose the folder to open in a folder browser first; PATH is where
    /// browsing starts. The session host's SSH tabs run this on the remote.
    #[arg(long, conflicts_with_all = ["sessions", "workspace", "folder"])]
    pick: bool,
}

/// The arguments a `--pick` launch continues with once `picked` was chosen:
/// every flag but `--pick`, and `picked` as the only path.
fn rewrite_pick_args(args: &[std::ffi::OsString], picked: &Path) -> Vec<std::ffi::OsString> {
    let mut out: Vec<std::ffi::OsString> = args
        .iter()
        .filter(|a| *a != "--pick" && a.to_string_lossy().starts_with('-'))
        .cloned()
        .collect();
    out.push(picked.as_os_str().to_owned());
    out
}

/// C1: synchronous yes/no prompt on stdin/stderr asking the user to
/// consent to the typed-stores migration. Runs before raw mode is
/// enabled so plain stdin works. Returns `Ok(true)` on consent.
///
/// Inputs are interpreted permissively:
/// - `y`, `yes`, blank line on a TTY default → consent
/// - `n`, `no`, anything else → decline
/// - EOF (e.g., `</dev/null`) → decline (treat headless TUI invocation
///   as "no consent" rather than silently migrating).
fn prompt_c1_consent(proposals: &[gaviero_core::memory::C1MigrationProposal]) -> Result<bool> {
    use std::io::{BufRead, Write};

    let mut stderr = std::io::stderr().lock();
    writeln!(
        stderr,
        "\nGaviero's memory schema is upgrading to typed stores (C1)."
    )?;
    writeln!(
        stderr,
        "This is a one-time, load-bearing migration. A backup of each affected"
    )?;
    writeln!(
        stderr,
        "memory.db will be taken automatically before the migration runs."
    )?;
    writeln!(stderr)?;
    writeln!(stderr, "Affected databases:")?;
    for p in proposals {
        writeln!(
            stderr,
            "  - {}  (v{} → v{})",
            p.db_path.display(),
            p.current_version,
            p.target_version
        )?;
        writeln!(stderr, "    backup → {}", p.proposed_backup_path.display())?;
    }
    writeln!(stderr)?;
    write!(stderr, "Continue? [y/N] ")?;
    stderr.flush()?;
    drop(stderr);

    let stdin = std::io::stdin();
    let mut line = String::new();
    let n = stdin.lock().read_line(&mut line)?;
    if n == 0 {
        // EOF — treat as decline.
        return Ok(false);
    }
    let answer = line.trim().to_ascii_lowercase();
    Ok(matches!(answer.as_str(), "y" | "yes"))
}

/// Restore the host terminal to a sane state. Called on every exit path:
/// normal exit (where the error is reported), `?` early returns, and panics
/// (where it is ignored). Every step is attempted even if an earlier one
/// fails; the first error is returned.
fn restore_terminal() -> std::io::Result<()> {
    let mut stdout = std::io::stdout();
    let raw = disable_raw_mode();
    // Before leaving the alternate screen: kitty keeps a flag stack per screen.
    let keys = platform::disable_key_disambiguation(&mut stdout);
    let vt_mouse = platform::disable_vt_mouse_passthrough(&mut stdout);
    let _ = platform::restore_alt_scroll(&mut stdout);
    let modes = execute!(
        stdout,
        LeaveAlternateScreen,
        DisableMouseCapture,
        DisableFocusChange,
        crossterm::cursor::Show
    );
    let paste = platform::set_bracketed_paste(&mut stdout, false);
    raw.and(keys).and(vt_mouse).and(modes).and(paste)
}

/// Coalesces expensive Agent Chat streaming redraws while leaving state
/// updates immediate. Keyboard, mouse (except pointer-move), resize, terminal,
/// review, and lifecycle events still repaint immediately; only visible active
/// chat stream output and spinner-only ticks are budgeted. `MouseEventKind::Moved`
/// is skipped here and requests a paint only when preview link hover changes —
/// a Unix-only path since Windows stopped requesting any-motion tracking.
struct RenderScheduler {
    last_chat_render: Instant,
    pending_chat_render: bool,
}

impl RenderScheduler {
    fn new() -> Self {
        Self {
            last_chat_render: Instant::now()
                .checked_sub(CHAT_STREAM_RENDER_INTERVAL)
                .unwrap_or_else(Instant::now),
            pending_chat_render: false,
        }
    }

    fn should_render(&mut self, event: &event::Event, app: &App) -> bool {
        match event {
            event::Event::StreamChunk { conv_id, .. }
            | event::Event::ToolCallStarted { conv_id, .. }
            | event::Event::StreamingStatus { conv_id, .. }
            | event::Event::BackgroundTaskStarted { conv_id, .. }
            | event::Event::BackgroundTaskFinished { conv_id, .. } => {
                self.should_render_chat_stream_event(conv_id, app)
            }
            event::Event::Tick => self.should_render_tick(app),
            event::Event::Mouse(m) if matches!(m.kind, MouseEventKind::Moved) => false,
            _ => true,
        }
    }

    fn should_render_chat_stream_event(&mut self, conv_id: &str, app: &App) -> bool {
        if !app.agent_chat_visible() || !app.is_active_chat_conversation(conv_id) {
            return false;
        }

        if self.last_chat_render.elapsed() >= CHAT_STREAM_RENDER_INTERVAL {
            true
        } else {
            self.pending_chat_render = true;
            false
        }
    }

    fn should_render_tick(&mut self, app: &App) -> bool {
        if !app.active_agent_chat_stream_visible() {
            self.pending_chat_render = false;
            return false;
        }

        if self.pending_chat_render
            && self.last_chat_render.elapsed() >= CHAT_STREAM_RENDER_INTERVAL
        {
            return true;
        }

        self.last_chat_render.elapsed() >= CHAT_SPINNER_RENDER_INTERVAL
    }

    fn record_render(&mut self, app: &App) {
        if app.agent_chat_visible() {
            self.last_chat_render = Instant::now();
            self.pending_chat_render = false;
        }
    }
}

/// Overrides where `gaviero.log` (and a session host's
/// `gaviero-sessions.log`) is written. A session host sets it on its local
/// tabs, so a host with its own state file keeps its tabs' log beside its own
/// (`session_host::host_log_dir`).
pub(crate) const LOG_DIR_ENV: &str = "GAVIERO_LOG_DIR";

/// The folder `gaviero.log` goes to: `GAVIERO_LOG_DIR` when set, else
/// `<cache dir>/gaviero`.
pub(crate) fn log_dir() -> PathBuf {
    std::env::var_os(LOG_DIR_ENV)
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(default_log_dir)
}

/// `<cache dir>/gaviero`, the log folder when nothing overrides it.
fn default_log_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("gaviero")
}

/// RAII guard that restores the terminal when dropped — covers `?` returns
/// and normal scope exit.
struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = restore_terminal();
    }
}

fn main() -> Result<()> {
    // Before anything else, and whatever this process becomes: no gaviero
    // may keep running once its terminal is gone.
    platform::watch_terminal();

    // Session host (`gaviero --sessions`): a separate program sharing this
    // binary. Checked first — before the probe below, so a host started with
    // `GAVIERO_INPUT_PROBE` stays a host and only its children become
    // probes, and before the supervisor, which the host replaces.
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if let Some(launch) = session_host::sessions_requested(&args) {
        let launch = match launch {
            Ok(launch) => launch,
            Err(msg) => {
                eprintln!("gaviero: {msg}");
                std::process::exit(2);
            }
        };
        // Nested host refusal: every session child carries
        // `GAVIERO_SESSION_HOST` (`session_host::HOST_ENV`).
        if std::env::var_os(session_host::HOST_ENV).is_some() {
            eprintln!("gaviero: --sessions cannot run inside a session host");
            std::process::exit(2);
        }
        // One session host per user (per state file): every host reopens
        // the same saved tabs, so a second one — e.g. a shell profile that
        // runs `gaviero --sessions` in each new terminal — would run every
        // session twice. The process the user started takes the lock and
        // keeps it across restarts onto a new build; its supervised host
        // child (`HOST_RESTART_ENV`) runs under it and skips the check.
        let _instance = if supervisor::host_restart_record().is_none() {
            match session_host::claim_instance() {
                Ok(lock) => lock,
                Err(()) => {
                    eprintln!("{}", session_host::ALREADY_RUNNING);
                    std::process::exit(1);
                }
            }
        } else {
            None
        };
        // Restart-on-new-build for the host itself: the process a user
        // starts supervises the real host and relaunches it, with the same
        // tabs, after a deploy.
        if let Some(code) = supervisor::supervise_host() {
            std::process::exit(code);
        }
        std::process::exit(session_host::run(launch));
    }

    // Test-only plumbing for `tests/session_host_*.rs`: with
    // `GAVIERO_INPUT_PROBE` set, the binary is an input probe that prints
    // every event it receives (`session_host::probe`) instead of the TUI.
    if std::env::var_os("GAVIERO_INPUT_PROBE").is_some() {
        return session_host::probe::run_probe();
    }

    // `--pick`: choose the folder first, then carry on as if it had been
    // given. Before the supervisor, which then runs the child on the chosen
    // path, so a restart onto a new build never shows the browser again.
    let mut args = args;
    if args.iter().any(|a| a == "--pick") {
        let start = match args.iter().find(|a| !a.to_string_lossy().starts_with('-')) {
            Some(path) => PathBuf::from(path),
            None => std::env::current_dir().context("reading the current directory")?,
        };
        match session_host::picker::run_standalone(&start) {
            Ok(Some(picked)) => args = rewrite_pick_args(&args, &picked),
            Ok(None) => std::process::exit(0),
            Err(e) => {
                eprintln!("gaviero: {e:#}");
                std::process::exit(1);
            }
        }
    }

    // Restart-on-new-build: the process a user starts supervises the real
    // TUI and relaunches it in place after a deploy (`supervisor`). It runs
    // before the runtime, logging, or argument parsing — the child does all
    // of that.
    if let Some(code) = supervisor::supervise(&args) {
        std::process::exit(code);
    }

    let cli = Cli::parse_from(std::iter::once(std::ffi::OsString::from("gaviero")).chain(args));
    let restart = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting the async runtime")?
        .block_on(run(cli))
    {
        Ok(restart) => restart,
        // A session-host tab closed while still at a launch prompt: nothing
        // was opened, so there is nothing to save or report.
        Err(e) if e.is::<setup::HostClosed>() => {
            tracing::info!("the session host closed this tab at a launch prompt");
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    if restart {
        std::process::exit(supervisor::RESTART_EXIT_CODE);
    }
    Ok(())
}

/// A plain directory launch (`gaviero <dir>`, no `--workspace` / `--folder`)
/// whose directory holds a `.gaviero-workspace` file: ask whether to open
/// that workspace instead. Opening the folder splits memory, code graph and
/// settings from the workspace's, so it should be a choice, not an accident.
/// Returns the workspace file to open, or `None` for the plain folder.
///
/// A restart under the supervisor reuses the earlier answer. Without a TTY
/// the folder opens as asked, with a warning in the log.
fn folder_launch_workspace(path: &Path) -> Result<Option<PathBuf>> {
    use setup::FolderLaunch;
    let Some(file) = setup::existing_workspace_file(path) else {
        return Ok(None);
    };
    let choice = match supervisor::recall_launch_choice(path) {
        Some(choice) => choice,
        None if std::io::stdin().is_terminal() => {
            let choice = setup::ask_folder_launch(path, &file)?;
            supervisor::remember_launch_choice(path, &choice);
            choice
        }
        None => {
            tracing::warn!(
                "{} holds {}; opening it as a plain folder (no TTY to ask). \
                 Memory, code graph and settings are separate from the workspace's.",
                path.display(),
                file.display()
            );
            FolderLaunch::Folder
        }
    };
    Ok(match choice {
        FolderLaunch::Workspace(file) => Some(file),
        FolderLaunch::Folder => None,
    })
}

/// The TUI itself. Returns true when it quit to restart into a newly
/// installed build.
async fn run(cli: Cli) -> Result<bool> {
    // Write tracing output to a log file (stderr is hidden in TUI mode)
    let log_dir = log_dir();
    std::fs::create_dir_all(&log_dir).context("creating log directory")?;
    let log_file =
        std::fs::File::create(log_dir.join("gaviero.log")).context("creating log file")?;
    tracing_subscriber::fmt()
        .with_writer(std::sync::Mutex::new(log_file))
        // Default stays DEBUG; GAVIERO_LOG (EnvFilter syntax) overrides it.
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("GAVIERO_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("debug")),
        )
        .init();

    // `--sessions` is documented here for `--help` only: `main` hands it to
    // the session host before this point.
    if cli.sessions {
        anyhow::bail!("--sessions is handled by the session host");
    }

    // Simplify away Windows' `\\?\` verbatim prefix — this path becomes
    // the workspace root and flows into shell cwds, prompts, and configs.
    let path = gaviero_core::util::fs::canonicalize_simplified(&cli.path)
        .with_context(|| format!("resolving path: {}", cli.path.display()))?;

    // Launch dispatch. An explicit `*.gaviero-workspace` argument always wins.
    // `--workspace` on a directory reuses the workspace file already inside it.
    // The setup screen runs before the editor while the target is
    // unconfigured — a folder without `.gaviero/settings.json`, a workspace
    // file without one beside it, or `--workspace` with no workspace file
    // yet: it writes the settings chosen there, or opens an editor-only session.
    let is_workspace_file = path
        .extension()
        .is_some_and(|ext| ext == "gaviero-workspace");

    let mut workspace_file: Option<PathBuf> = if is_workspace_file {
        Some(path.clone())
    } else if cli.workspace {
        setup::existing_workspace_file(&path)
    } else if cli.folder {
        None
    } else {
        folder_launch_workspace(&path)?
    };
    let launch_mode = setup::LaunchMode::for_launch(workspace_file.as_deref(), cli.workspace);
    // Editor-only: explorer, find, editor and terminal; no agents, memory,
    // code graph, MCP or remote, and no settings written.
    let mut editor_only = false;

    // Skip the setup screen without a TTY (piped stdin, CI): it needs raw
    // mode, and built-in defaults still give a working session.
    if setup::needs_setup(&path, &launch_mode) && std::io::stdin().is_terminal() {
        let outcome = setup::run(&path, launch_mode)?;
        workspace_file = outcome.workspace_file;
        editor_only = outcome.editor_only;
    }

    // What a session host is told this session opened (OSC 7): the
    // workspace file when one was chosen, else the folder.
    let reported_path: PathBuf = workspace_file.clone().unwrap_or_else(|| path.clone());

    let workspace = match &workspace_file {
        Some(file) => gaviero_core::workspace::Workspace::load(file)?,
        None => gaviero_core::workspace::Workspace::single_folder(path),
    };

    // Cursor has no flag to switch its instruction files off; its only bypass
    // is `.cursorignore`. Sync it before the first agent can spawn, whichever
    // setup path this launch took.
    let mut cursorignore_changed = Vec::new();
    if !editor_only {
        let roots: Vec<std::path::PathBuf> = workspace
            .roots()
            .iter()
            .map(|r| r.to_path_buf())
            .collect();
        cursorignore_changed = gaviero_core::instructions::sync_cursorignore_roots(&roots);
        for changed in &cursorignore_changed {
            tracing::info!(".cursorignore synced for {}", changed.display());
        }
    }

    // C1: prompt the user for consent on a pending typed-stores
    // migration BEFORE entering raw mode. If the user declines, exit
    // cleanly without taking the snapshot or migrating. The plan's
    // anti-pattern explicitly forbids silent migration here — a yes/no
    // stdin prompt is the minimum non-silent surface.
    if !editor_only {
        let workspace_root = workspace
            .roots()
            .first()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        let pending = gaviero_core::memory::MemoryStores::probe_pending_c1_migrations(
            &workspace_root,
            &workspace,
        )
        .context("probing for pending C1 typed-stores migration")?;
        if !pending.is_empty() && !prompt_c1_consent(&pending)? {
            eprintln!(
                "Aborted. Memory schema upgrade declined; \
                 Gaviero will not start until the upgrade is accepted \
                 or the affected memory.db files are removed."
            );
            return Ok(false);
        }
    }

    // Install panic hook BEFORE entering raw mode so that any panic
    // (including inside ratatui, crossterm, or our own code) restores
    // the terminal before printing the panic message.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // A picture job's panic is caught: that picture fails, nothing else.
        if pictures::running_job() {
            tracing::error!("picture job: {info}");
            return;
        }
        let _ = restore_terminal();
        default_hook(info);
    }));

    // Terminal setup
    enable_raw_mode().context(platform::raw_mode_failure_hint())?;
    let mut stdout = std::io::stdout();
    execute!(
        stdout,
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableFocusChange
    )
    .context("entering alternate screen")?;
    // Bracketed paste and VT mouse passthrough are platform-dependent —
    // see `platform` for why each is gated the way it is.
    platform::set_bracketed_paste(&mut stdout, true).context("enabling bracketed paste")?;
    platform::enable_vt_mouse_passthrough(&mut stdout).context("enabling VT mouse passthrough")?;
    // Unix terminals that speak the kitty keyboard protocol report
    // Shift+Enter apart from Enter. Before the input reader starts: the
    // query reads its answer from stdin.
    platform::enable_key_disambiguation(&mut stdout, platform::EDITOR_KEY_FLAGS)
        .context("asking for unambiguous keys")?;

    // RAII guard: if anything below returns Err via `?`, the terminal
    // is still restored when `_guard` is dropped.
    let _guard = TerminalGuard;

    let backend = ratatui::backend::CrosstermBackend::new(stdout);
    let mut terminal = ratatui::Terminal::new(backend).context("creating terminal")?;

    // Event loop setup
    let mut event_loop = EventLoop::new();
    let event_tx = event_loop.tx();
    let mut event_rx = event_loop.take_rx();

    // Windows: console CTRL_C/CTRL_BREAK events must never terminate the
    // TUI — swallow them and re-route into the normal key path (see
    // `platform::install_console_ctrl_forwarder`). No-op elsewhere.
    platform::install_console_ctrl_forwarder(event_loop.tx());
    // Unix: SIGHUP (the terminal went away) and SIGTERM quit through the
    // save path below instead of killing the process. No-op elsewhere.
    platform::install_hangup_forwarder(event_loop.tx());

    // Spawn background event producers
    event_loop.spawn_crossterm_reader();
    event_loop.spawn_tick_timer();
    let roots = workspace.roots();
    // Drop file-watcher events under `target/`, `.git/`, `node_modules/`,
    // gaviero's own `.gaviero/worktrees/`, and anything matching the
    // user's `files.exclude`. Without this filter a single `cargo test`
    // floods notify with thousands of events and the main loop wedges
    // inside synchronous file-tree + git-status refresh.
    let watcher_excludes = app::parse_exclude_patterns(&workspace, None);
    let mut watch_paths: Vec<PathBuf> = roots.iter().map(|p| p.to_path_buf()).collect();
    // Global and workspace-level skills (the latter beside the workspace
    // file, outside the member folders). Either `skills/` may not exist yet:
    // then its `.gaviero/` is watched, so creating it later still triggers a
    // catalog rebuild.
    for skills_dir in [
        gaviero_core::skills::SkillCatalog::global_skills_dir(),
        workspace.workspace_skills_dir(),
    ] {
        if let Some(watch) = skills_watch_path(&skills_dir)
            && !roots.iter().any(|r| watch.starts_with(r))
            && !watch_paths.contains(&watch)
        {
            watch_paths.push(watch);
        }
    }
    let watch_refs: Vec<&std::path::Path> = watch_paths.iter().map(|p| p.as_path()).collect();
    let _file_watcher = event_loop
        .spawn_file_watcher(&watch_refs, watcher_excludes)
        .ok();

    let memory_root = workspace.roots().first().map(|p| p.to_path_buf());
    // B1: pick up `memory.embedder.model` so workspace settings drive
    // the embedder choice. Empty/unknown → nomic.
    let embedder_name = workspace
        .resolve_setting(
            gaviero_core::workspace::settings::MEMORY_EMBEDDER_MODEL,
            memory_root.as_deref(),
        )
        .as_str()
        .unwrap_or("")
        .to_string();

    // Snapshot the workspace for the memory bootstrap before App takes
    // ownership — the registry needs the folder list to register
    // per-folder DBs.
    let workspace_for_memory = workspace.clone();

    // Application state
    let mut app = App::new(workspace, event_tx);
    if editor_only {
        app.enter_editor_only();
    }

    // Wire the terminal manager's bounded event channel into the TUI's unified channel
    let terminal_rx = app.terminal_manager.take_event_rx();
    event_loop.spawn_terminal_bridge(terminal_rx);

    // Before the session is restored: its tabs may be pictures.
    app.pictures = pictures::Pictures::detect();
    if app.pictures.on() {
        let roots: Vec<PathBuf> = app.workspace.roots().iter().map(|p| p.to_path_buf()).collect();
        let scratch = roots
            .split_first()
            .map(|(first, others)| gaviero_core::agent_guard::scratch_folders_for(first, others))
            .unwrap_or_default();
        app.pictures.set_allowed(roots.into_iter().chain(scratch).collect());
        // Pictures a gaviero that crashed left behind.
        app.pictures.clear_terminal();
    }

    app.restore_session();
    // A restored session may have the side panel open or focused.
    app.enforce_editor_only();
    app.show_settings_errors();

    if !editor_only {
        start_agent_services(
            &mut app,
            &event_loop,
            workspace_for_memory,
            memory_root,
            embedder_name,
            cursorignore_changed,
        );
    }
    // Every TUI, editor-only and outside a session host included, publishes
    // its status for the session host's Overview tab.
    app.start_status_beacon(&reported_path);

    // Main loop — drain all pending events before each render to reduce latency.
    // Without draining, each event triggers a full redraw; during streaming bursts
    // this means the MessageComplete event sits behind many intermediate events,
    // each causing an unnecessary render. Draining processes them all at once,
    // so the UI jumps straight to the final state.
    //
    // Render is gated on `needs_render`: chat stream events update state
    // immediately, but expensive Agent Chat repainting is coalesced to a small
    // budget. Most non-chat events still draw immediately.
    let mut render_scheduler = RenderScheduler::new();
    let mut needs_render = true;
    // Under a session host only (`GAVIERO_SESSION_HOST`, set by
    // `gaviero --sessions` on its children): report this session's status in
    // the window title so the host can mark its tab.
    let mut session_status: Option<String> = None;
    if std::env::var_os(session_host::HOST_ENV).is_some() {
        let status = app.session_host_status();
        let reported = write_session_path(&mut terminal, &reported_path)
            .and_then(|()| write_session_status(&mut terminal, &status));
        if let Err(e) = reported
            && !platform::terminal_lost()
        {
            return Err(e.into());
        }
        session_status = Some(status);
    }
    // Writes to the terminal fail once it has hung up
    // (`platform::terminal_lost`): then the loop just ends, so the session is
    // still saved below.
    loop {
        if platform::hung_up() {
            break;
        }
        if app.needs_full_redraw {
            if let Err(e) = terminal.clear() {
                if platform::terminal_lost() {
                    break;
                }
                return Err(e.into());
            }
            app.needs_full_redraw = false;
            needs_render = true;
        }
        if needs_render {
            if let Err(e) = draw_frame(&mut terminal, &mut app) {
                if platform::terminal_lost() {
                    break;
                }
                return Err(e.into());
            }
            render_scheduler.record_render(&app);
            needs_render = false;
        }
        // After every event, ticks included: a shell command counts as
        // waiting for input only after it has been quiet for a while, with
        // no event of its own to mark the moment.
        if let Some(last) = &session_status {
            let status = app.session_host_status();
            if status != *last {
                if let Err(e) = write_session_status(&mut terminal, &status) {
                    if platform::terminal_lost() {
                        break;
                    }
                    return Err(e.into());
                }
                session_status = Some(status);
            }
        }
        // Handed to the beacon's own thread, and only when it changed.
        app.publish_status();

        // Block until at least one event arrives
        if let Some(event) = event_rx.recv().await {
            if render_scheduler.should_render(&event, &app) {
                needs_render = true;
            }
            app.handle_event(event);
            if app.take_needs_immediate_render() {
                needs_render = true;
            }
        }

        // Drain any additional events that arrived while we were rendering/handling.
        // Cap at 64 to avoid starving the renderer if events come faster than we
        // can process them (e.g., rapid file-watcher events).
        for _ in 0..64 {
            match event_rx.try_recv() {
                Ok(event) => {
                    if render_scheduler.should_render(&event, &app) {
                        needs_render = true;
                    }
                    app.handle_event(event);
                    if app.take_needs_immediate_render() {
                        needs_render = true;
                    }
                }
                Err(_) => break,
            }
        }

        // Pictures the last frame wanted, made off this thread.
        for job in app.pictures.take_jobs(Instant::now()) {
            let tx = app.event_tx.clone();
            tokio::task::spawn_blocking(move || {
                let _ = tx.send(job.run());
            });
        }

        if app.should_quit {
            break;
        }
    }

    // Tell the remote client we're going away (close 4007) before the
    // socket dies with the process.
    if let Some(handle) = app.remote.handle.take() {
        let _ = handle.try_send(gaviero_remote::server::HubInput::Shutdown);
    }

    // Save session state before exit. Panel widths/heights and the chat
    // composer (input height + unsent draft) ride along in the same
    // `state.json` write (see `app/session.rs`).
    app.save_session();
    // Land queued turn-review saves/archives, or a finished review would
    // reopen as pending next launch.
    app.turn_capture.flush();
    app.end_status_beacon();
    tracing::info!("exit: session state saved");

    // The terminal is gone: nothing to restore, and trying would only fail.
    if platform::hung_up() {
        return Ok(false);
    }

    // The pictures would stay in the terminal's memory otherwise.
    app.pictures.clear_terminal();
    let _ = write_pictures(&mut terminal, &app);

    // Explicit call so errors are reported on the happy path (the guard will
    // run it again, but that's harmless — the calls are idempotent).
    restore_terminal().context("restoring terminal")?;
    terminal.show_cursor().context("showing cursor")?;

    Ok(app.restart_requested())
}

/// Draw one frame, sending the pictures that became ready before it.
pub(crate) fn draw_frame<W: std::io::Write>(
    terminal: &mut ratatui::Terminal<ratatui::backend::CrosstermBackend<W>>,
    app: &mut App,
) -> std::io::Result<()> {
    app.pictures.begin_frame();
    write_pictures(terminal, app)?;
    terminal.draw(|frame| app.render(frame))?;
    Ok(())
}

/// Write the picture commands that are due to the terminal.
fn write_pictures<W: std::io::Write>(
    terminal: &mut ratatui::Terminal<ratatui::backend::CrosstermBackend<W>>,
    app: &App,
) -> std::io::Result<()> {
    use std::io::Write as _;
    let bytes = app.pictures.take_outbox();
    if bytes.is_empty() {
        return Ok(());
    }
    let backend = terminal.backend_mut();
    backend.write_all(&bytes)?;
    backend.flush()
}

/// Session host status title: `gaviero-session:<idle|busy|attention>`
/// (OSC 2), parsed by `session_host::session::parse_status`. Written only
/// when `GAVIERO_SESSION_HOST` is set.
fn write_session_status(
    terminal: &mut ratatui::Terminal<ratatui::backend::CrosstermBackend<std::io::Stdout>>,
    status: &str,
) -> std::io::Result<()> {
    use std::io::Write;
    let backend = terminal.backend_mut();
    write!(backend, "\x1b]2;gaviero-session:{status}\x07")?;
    backend.flush()
}

/// Session host folder report: the opened folder or workspace file as an
/// OSC 7 `file://` URL, once at startup (`session_host::osc7`). An SSH tab
/// learns from it which remote folder was picked. Written only when
/// `GAVIERO_SESSION_HOST` is set.
fn write_session_path(
    terminal: &mut ratatui::Terminal<ratatui::backend::CrosstermBackend<std::io::Stdout>>,
    path: &Path,
) -> std::io::Result<()> {
    use std::io::Write;
    let url = session_host::osc7::encode_file_url(&path.to_string_lossy());
    let backend = terminal.backend_mut();
    write!(backend, "\x1b]7;{url}\x07")?;
    backend.flush()
}

/// What to watch for a `.gaviero/skills` directory: the directory itself,
/// else its `.gaviero/` parent so the directory's later creation is seen,
/// else nothing.
fn skills_watch_path(skills_dir: &std::path::Path) -> Option<PathBuf> {
    if skills_dir.is_dir() {
        return Some(skills_dir.to_path_buf());
    }
    skills_dir
        .parent()
        .filter(|p| p.is_dir())
        .map(std::path::Path::to_path_buf)
}

/// Agent-side startup, skipped in an editor-only session: the Cursor hook
/// file, the egress proxy, the memory bootstrap (which brings up the MCP
/// server and provider configs on `MemoryReady`), the live code graph and
/// the remote sidecar.
fn start_agent_services(
    app: &mut App,
    event_loop: &EventLoop,
    workspace_for_memory: gaviero_core::workspace::Workspace,
    memory_root: Option<PathBuf>,
    embedder_name: String,
    cursorignore_changed: Vec<PathBuf>,
) {
    // The `editor` write-claim writer: host writes (saves, review reverts,
    // config synthesis) are published so other processes' turn reviews leave
    // them out too. Lives as long as the turn capture.
    if let Some(journal) = &app.claims_journal {
        let started_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
            .unwrap_or(0);
        match journal.register(
            &format!("editor-{}-{started_ns}", std::process::id()),
            gaviero_core::write_claims::WriterKind::Host,
            "editor",
            app.workspace.roots().iter().map(|p| p.to_path_buf()).collect(),
        ) {
            Ok(writer) => app.turn_capture.set_host_writer(writer),
            Err(e) => tracing::warn!(error = %e, "write claims: editor writer unavailable"),
        }
    }

    // Written before there was a writer to record it with.
    for path in cursorignore_changed {
        app.turn_capture.record_host_state(&path);
    }

    // Cursor's read policy lives in `.cursor/hooks.json`, agy's in
    // `.agents/hooks.json` (plus the `.gaviero/skills` entry in
    // `.agents/skills.json`). Written here and again before each turn that
    // needs them, always as host writes that never land in TURN REVIEW; the
    // per-spawn calls in the Cursor and agy sessions are then no-ops.
    {
        let folders: Vec<PathBuf> = app.workspace.folders().iter().map(|f| f.path.clone()).collect();
        crate::app::write_hook_files(&app.turn_capture, &folders, (true, true));
    }

    // Egress proxy (`agent.network.mode`, default `log`): every agent spawn
    // and in-process HTTP client is routed through it from here on.
    {
        let root = app
            .workspace
            .folders()
            .first()
            .map(|f| f.path.clone())
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        crate::app::egress::install(&app, &root, event_loop.tx());
    }

    // User-level Claude allow rules pre-approve file/shell access and so
    // bypass gaviero's prompts; `.gaviero/settings.json` deny rules still win.
    if let Some(home) = dirs::home_dir() {
        let overlaps = gaviero_core::agent_guard::claude::user_allow_overlaps(&home);
        if !overlaps.is_empty() {
            app.chat_state.add_system_message(&format!(
                "Claude user settings pre-approve: {} — these bypass gaviero's prompts \
                 (deny rules from .gaviero/settings.json still apply).",
                overlaps.join(", ")
            ));
        }
    }

    // Spawn background memory initialization (non-blocking).
    // Constructs the multi-DB registry: global + workspace + lazy
    // per-folder stores keyed by every folder listed in the workspace.
    {
        let tx = event_loop.tx();
        let ws = workspace_for_memory;
        tokio::task::spawn(async move {
            let init_result = tokio::task::spawn_blocking(move || match memory_root {
                Some(root) => gaviero_core::memory::init_workspace_stores_with_embedder_name(
                    &root,
                    &ws,
                    &embedder_name,
                ),
                None => {
                    // No workspace root → fall back to a single-store
                    // registry pointing at the legacy default DB. This
                    // path is hit when the TUI is invoked with no
                    // folder argument; rare but supported.
                    gaviero_core::memory::init_with_embedder_name(None, &embedder_name)
                        .map(gaviero_core::memory::MemoryStores::from_single_store)
                }
            })
            .await;
            match init_result {
                Ok(Ok(stores)) => {
                    let _ = tx.send(event::Event::MemoryReady(stores));
                }
                Ok(Err(e)) => {
                    // Shown in the chat (and logged by the handler): an
                    // unknown `memory.embedder.model` lands here.
                    let _ = tx.send(event::Event::MessageComplete {
                        conv_id: String::new(),
                        role: "system".to_string(),
                        content: format!("Memory unavailable: {e:#}"),
                    });
                }
                Err(e) => {
                    tracing::warn!("Memory initialization panicked: {}", e);
                }
            }
        });
    }

    // Start every folder's live code graph (a background writer thread per
    // folder; its first job is the startup scan). Non-blocking.
    app.graph_services.start_all();

    // Remote sidecar (Plan A A6, Plan C §2.2). Enabled by default; host
    // detection, certificate provisioning, and binding run in a background
    // task that reports through `Event::RemoteStarted` /
    // `Event::RemoteUnavailable` — startup never waits for it (invariant
    // 13). A failure disables the sidecar, never the TUI; `/remote` shows
    // the same diagnostics on demand.
    tokio::spawn(crate::app::remote_setup::bootstrap(
        app.workspace.clone(),
        event_loop.tx(),
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn os(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    #[test]
    fn rewrite_pick_args_replaces_the_start_folder_with_the_pick() {
        let picked = Path::new("/x");
        assert_eq!(rewrite_pick_args(&os(&["--pick", "/start"]), picked), os(&["/x"]));
        assert_eq!(rewrite_pick_args(&os(&["--pick"]), picked), os(&["/x"]));
        assert_eq!(
            rewrite_pick_args(&os(&["/start", "--pick", "--folder"]), picked),
            os(&["--folder", "/x"])
        );
    }

    #[test]
    fn rewritten_pick_args_parse_without_pick() {
        let args = rewrite_pick_args(&os(&["--pick", "/start"]), Path::new("/x"));
        let cli = Cli::parse_from(std::iter::once(OsString::from("gaviero")).chain(args));
        assert!(!cli.pick);
        assert_eq!(cli.path, PathBuf::from("/x"));
    }
}
