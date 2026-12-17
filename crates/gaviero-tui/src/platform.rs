//! Platform-specific terminal workarounds, centralized.
//!
//! Every Windows/ConPTY quirk the TUI must work around lives here (or, for
//! the paste-burst coalescer, is documented here and implemented next to its
//! only consumer in [`crate::event`]). Keeping the workarounds in one module
//! makes the platform surface auditable: `main.rs`, `keymap.rs`, and the
//! panels call small named helpers instead of scattering `cfg` blocks.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::io::Write;

/// VT mouse-mode sequences (normal + button-drag tracking, SGR encoding).
/// crossterm's `EnableMouseCapture` on Windows only sets the WinAPI console
/// mode (`is_ansi_code_supported` is hardwired to `false`); under Windows
/// Terminal/ConPTY that never reaches the hosting terminal, which then keeps
/// its own native drag-selection — a full-window-width highlight that ignores
/// panel boundaries — instead of forwarding mouse events to the app. Writing
/// the sequences explicitly makes ConPTY pass the request through.
///
/// Under a multiplexer these sequences reach the mux, not the host terminal.
/// psmux forwards drags to alt-screen panes only when its own client-side
/// drag-selection is disabled: `set -g mouse-selection off` (default is on).
/// With it on, the psmux client swallows every left-drag after the initial
/// press and paints its own unclamped highlight — the same full-window
/// symptom — and no gaviero-side sequence can override that.
///
/// **No `?1003h` (any-motion tracking) — deliberately omitted.** Gaviero never
/// needed per-motion reports to *function*; they fed one cosmetic consumer,
/// markdown-preview link hover (`app::editing::update_preview_hover`: a
/// status-bar hint plus an underline). Windows pays a far higher price for them
/// than Unix does. ConPTY re-encodes the reports the host terminal sends into
/// **key** records and drops the ESC introducer, so under Windows Terminal /
/// psmux a report stream surfaces as the literal text `[<35;106;53M` typed into
/// the focused pane — the pane's shell echoes it, filling the console
/// (`event::is_mouse_report_run` swallows those runs at the input boundary).
/// Any-motion made that a per-pointer-move flood rather than a per-click
/// oddity, so the request is dropped at the source.
///
/// This does **not** make the input-boundary filter redundant: press/release
/// (`?1000h`) and drag (`?1002h`) reports are re-encoded and leak the same way.
/// Dropping `?1003h` removes the volume, not the leak.
///
/// Cost on Windows: `MouseEventKind::Moved` no longer arrives, so preview link
/// hover stops following bare pointer motion. It is not dead, though —
/// `handle_mouse` records the pointer on *every* mouse event, so the hint is
/// re-derived from that position by `scroll_preview_lines` and refreshed by the
/// next wheel/click/drag; only the motion-following is lost. Unix keeps full
/// hover: crossterm's own `EnableMouseCapture` writes `?1003h` there, where
/// reports decode into `Event::Mouse` instead of leaking as keystrokes.
/// `?1015h` (urxvt encoding) stays omitted too: SGR (`?1006h`) is enough.
///
/// **Ask only, never route.** gaviero consumes these events itself; it has no
/// pane-side mouse forwarding (nothing under `gaviero_core::terminal` encodes a
/// report).
#[cfg(windows)]
const ENABLE_VT_MOUSE: &str = "\x1b[?1000h\x1b[?1002h\x1b[?1006h";
/// `?1003l` is still written even though this build never enables it: exiting
/// must clear any-motion tracking left on by an older gaviero (or by any other
/// program sharing the terminal), never strand it enabled.
#[cfg(windows)]
const DISABLE_VT_MOUSE: &str = "\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[?1000l";

/// Alternate scroll mode (DECSET 1007) off / on. Windows Terminal turns it
/// on by default, and in the alternate screen it wins over zoom: with mouse
/// reporting off, its `ControlInteractivity::MouseWheel` sends the wheel to
/// the app as Up/Down keys whenever alternate scroll applies, and only
/// zooms on Ctrl+wheel when it does not. So the zoom window turns it off too
/// and restores WT's default after.
#[cfg(windows)]
const DISABLE_ALT_SCROLL: &str = "\x1b[?1007l";
#[cfg(windows)]
const ENABLE_ALT_SCROLL: &str = "\x1b[?1007h";

/// Ask the hosting terminal to forward mouse events (Windows-only VT write;
/// no-op elsewhere, where crossterm's `EnableMouseCapture` already emits the
/// sequences). Must run after `EnterAlternateScreen`/`EnableMouseCapture`.
///
/// Called once at startup AND re-asserted while running (throttled Tick +
/// host focus-gain / resize — `App::maybe_reassert_vt_mouse`): a multiplexer
/// keeps its own per-pane record of these modes (psmux gates click/drag
/// forwarding on `pane_wants_mouse`, which prefers DECSET 1000/1002) and
/// can lose it without any signal to gaviero when ConPTY strips or resets
/// the private modes. Re-writing is idempotent.
///
/// Two layers can kill selection under psmux; this keep-alive only covers
/// the pane layer:
/// 1. **Pane** — ConPTY drops DECSET 1000/1049h from the output pipe so
///    psmux's vt100 parser loses `mouse_protocol_mode`. Gaviero's reassert
///    tries to restore it; psmux also falls back to a last-row TUI
///    heuristic (must not require cursor-at-bottom — gaviero's caret sits
///    mid-pane).
/// 2. **Client** — Windows Terminal drops the *psmux client's* mouse
///    registration (keys fine, mouse dead). Fixed in psmux by
///    `send_mouse_keepalive` on a 30s / resize cadence for *all* input
///    modes (not only SSH). Detach/reattach or resize recovers on older
///    psmux builds.
#[cfg(windows)]
pub fn enable_vt_mouse_passthrough(w: &mut impl Write) -> std::io::Result<()> {
    w.write_all(ENABLE_VT_MOUSE.as_bytes())?;
    w.flush()
}

#[cfg(not(windows))]
pub fn enable_vt_mouse_passthrough(_w: &mut impl Write) -> std::io::Result<()> {
    Ok(())
}

/// Counterpart of [`enable_vt_mouse_passthrough`]; called from every
/// terminal-restore path.
#[cfg(windows)]
pub fn disable_vt_mouse_passthrough(w: &mut impl Write) -> std::io::Result<()> {
    w.write_all(DISABLE_VT_MOUSE.as_bytes())?;
    w.flush()
}

#[cfg(not(windows))]
pub fn disable_vt_mouse_passthrough(_w: &mut impl Write) -> std::io::Result<()> {
    Ok(())
}

/// Whether a mouse event is the host terminal's font-zoom gesture
/// (Ctrl+wheel up/down).
///
/// While an app has mouse reporting on, Windows Terminal (and xterm-style
/// terminals in general) send the wheel to the app *instead of* zooming — WT
/// only zooms when it is not forwarding VT mouse input, and Shift (its usual
/// bypass) turns Ctrl+wheel into the opacity gesture. No VT sequence can
/// change the host's font size, so the only way to give the gesture back is to
/// stop reporting the mouse for a moment: see [`suspend_mouse_reporting`] and
/// `App::begin_zoom_passthrough`.
///
/// The wheel event may come without its Ctrl modifier (see
/// [`ctrl_key_held`]), so on Windows a Ctrl key held right now counts too.
pub fn is_terminal_zoom_gesture(mouse: &crossterm::event::MouseEvent) -> bool {
    use crossterm::event::MouseEventKind;
    matches!(
        mouse.kind,
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
    ) && (mouse.modifiers.contains(KeyModifiers::CONTROL) || ctrl_key_held())
}

/// Stop the host terminal from reporting the mouse, so it handles the wheel
/// (Ctrl+wheel zoom) itself. Undone by [`resume_mouse_reporting`].
///
/// Windows: the VT disable set, the same bytes as the exit path — the WinAPI
/// console mouse mode never reaches the host terminal, so it is left alone —
/// plus alternate scroll off, without which Windows Terminal turns the wheel
/// into arrow keys instead of zooming ([`DISABLE_ALT_SCROLL`]).
/// Unix: crossterm's `DisableMouseCapture`, which writes the VT sequences.
pub fn suspend_mouse_reporting(w: &mut impl Write) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        w.write_all(DISABLE_ALT_SCROLL.as_bytes())?;
        disable_vt_mouse_passthrough(w)
    }
    #[cfg(not(windows))]
    {
        crossterm::execute!(w, crossterm::event::DisableMouseCapture)
    }
}

/// Exit path: put alternate scroll back to Windows Terminal's default (on),
/// in case gaviero ends inside a zoom window ([`suspend_mouse_reporting`]
/// turned it off). No-op off Windows, where gaviero never touches it.
pub fn restore_alt_scroll(w: &mut impl Write) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        w.write_all(ENABLE_ALT_SCROLL.as_bytes())?;
        w.flush()
    }
    #[cfg(not(windows))]
    {
        let _ = w;
        Ok(())
    }
}

/// Counterpart of [`suspend_mouse_reporting`].
pub fn resume_mouse_reporting(w: &mut impl Write) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        w.write_all(ENABLE_ALT_SCROLL.as_bytes())?;
        enable_vt_mouse_passthrough(w)
    }
    #[cfg(not(windows))]
    {
        crossterm::execute!(w, crossterm::event::EnableMouseCapture)
    }
}

/// Install a Windows console-control handler that turns Ctrl+C / Ctrl+Break
/// *signals* back into key events instead of letting them terminate the TUI.
///
/// With crossterm raw mode active (`ENABLE_PROCESSED_INPUT` cleared), Ctrl+C
/// arrives as an ordinary key event and the keymap gives it its in-app
/// meaning (cancel a streaming chat turn / copy). But that mode lives on the
/// *console*, which is shared with every attached process; if something
/// flips it back to processed mode behind our back, conhost instead
/// broadcasts a `CTRL_C_EVENT` — and a handler-less process is terminated on
/// the spot ("Ctrl+C killed gaviero mid-prompt", W1). Ctrl+Break is
/// delivered as a control event *regardless* of raw mode, so it was always
/// fatal. Agent subprocess trees are detached from the console at the spawn
/// layer (`CREATE_NO_WINDOW`, `gaviero_core::util::spawn`); this handler is
/// the safety net for anything that still stomps the mode (direct `git`
/// spawns, credential prompts).
///
/// The handler swallows both events and re-injects a synthetic Ctrl+C key
/// press into the unified event channel, so the gesture keeps its exact
/// keymap semantics on whichever path Windows chose. No dedup is needed:
/// with processed input off no control event is generated, and with it on
/// the keystroke never enters the input buffer — exactly one path fires.
/// Close / logoff / shutdown fall through to the default handler so closing
/// the window still exits.
///
/// Registration failure is logged and ignored — running without the net is
/// the status quo, not a startup-abort condition.
#[cfg(windows)]
pub fn install_console_ctrl_forwarder(tx: tokio::sync::mpsc::UnboundedSender<crate::event::Event>) {
    use windows_sys::Win32::Foundation::TRUE;
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;

    let _ = console_ctrl::TX.set(tx);
    let ok = unsafe { SetConsoleCtrlHandler(Some(console_ctrl::forward_ctrl_events), TRUE) };
    if ok == 0 {
        tracing::warn!(
            "SetConsoleCtrlHandler failed ({}) — Ctrl+C on a cooked console will kill the TUI",
            std::io::Error::last_os_error()
        );
    }
}

#[cfg(not(windows))]
pub fn install_console_ctrl_forwarder(
    _tx: tokio::sync::mpsc::UnboundedSender<crate::event::Event>,
) {
}

/// Supervisor side (`supervisor::supervise`): swallow Ctrl+C / Ctrl+Break
/// console events so they cannot terminate the parent while its TUI child
/// owns the keyboard. A handler function rather than
/// `SetConsoleCtrlHandler(NULL, TRUE)`, whose ignore flag would be inherited
/// by the child and disable its own forwarder. Close / logoff / shutdown fall
/// through, so closing the pane still ends both processes.
#[cfg(windows)]
pub fn ignore_console_interrupts() {
    use windows_sys::Win32::Foundation::{BOOL, FALSE, TRUE};
    use windows_sys::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, SetConsoleCtrlHandler,
    };

    unsafe extern "system" fn swallow(ctrl_type: u32) -> BOOL {
        if ctrl_type == CTRL_C_EVENT || ctrl_type == CTRL_BREAK_EVENT {
            TRUE
        } else {
            FALSE
        }
    }

    let ok = unsafe { SetConsoleCtrlHandler(Some(swallow), TRUE) };
    if ok == 0 {
        eprintln!(
            "gaviero: SetConsoleCtrlHandler failed ({}); Ctrl+C may end the supervisor",
            std::io::Error::last_os_error()
        );
    }
}

/// Unix: raw mode keeps Ctrl+C from ever becoming SIGINT while the TUI runs.
#[cfg(not(windows))]
pub fn ignore_console_interrupts() {}

/// Set once the terminal is gone or SIGTERM arrived ([`hang_up`]).
static HUNG_UP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The TUI's event channel, once its event loop can save and leave
/// ([`install_hangup_forwarder`]).
#[cfg(unix)]
static HANG_UP_TX: std::sync::OnceLock<tokio::sync::mpsc::UnboundedSender<crate::event::Event>> =
    std::sync::OnceLock::new();

/// The terminal gaviero runs in ([`watch_terminal`]).
#[cfg(unix)]
static TERMINAL: std::sync::OnceLock<std::os::fd::RawFd> = std::sync::OnceLock::new();

/// How long gaviero may take to save its session and exit once its terminal
/// is gone; the kernel ends it then ([`hang_up`]).
#[cfg(unix)]
const HANG_UP_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// The terminal hung up or the process was asked to terminate: drawing will
/// fail from now on, and the TUI should only save and leave.
pub fn hung_up() -> bool {
    HUNG_UP.load(std::sync::atomic::Ordering::Relaxed)
}

/// [`hung_up`] for a write to the terminal that just failed: asks the
/// terminal itself, because the write can fail a moment before the hang-up is
/// noticed, and the session must be saved then too.
pub fn terminal_lost() -> bool {
    #[cfg(unix)]
    if !hung_up() && TERMINAL.get().is_some_and(|&fd| poll_terminal(fd, 0) == Terminal::Gone) {
        hang_up("the terminal is gone");
    }
    hung_up()
}

/// Leave, whatever state gaviero is in: no process may outlive its terminal
/// (a closed SSH connection would leave it running on the remote machine).
/// With an event loop running, it quits through the normal save path
/// ([`crate::event::Event::HangUp`]) within [`HANG_UP_GRACE`]. Before that (a
/// launch prompt, the folder browser) and in the session host, which saves
/// its state as it changes, there is nothing to save: the process ends now.
#[cfg(unix)]
fn hang_up(why: &str) {
    if HUNG_UP.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let Some(tx) = HANG_UP_TX.get() else {
        // SAFETY: ends the process; no handler or destructor runs.
        unsafe { libc::_exit(1) }
    };
    // The deadline is the kernel's, so nothing in this process can hold it
    // up: not a blocked event loop, nor a background job the async runtime
    // waits for when it shuts down.
    // SAFETY: plain calls; nothing else here uses SIGALRM.
    unsafe {
        libc::signal(libc::SIGALRM, libc::SIG_DFL);
        libc::alarm(HANG_UP_GRACE.as_secs() as libc::c_uint);
    }
    tracing::info!("{why}: quitting through the normal exit path");
    let _ = tx.send(crate::event::Event::HangUp);
}

/// What [`poll_terminal`] found.
#[cfg(unix)]
#[derive(PartialEq)]
enum Terminal {
    There,
    Gone,
    /// The system cannot poll this terminal (macOS: `/dev/tty`).
    Unknown,
}

/// Whether the terminal `fd` is still there, waiting up to `wait_ms` for it
/// to go. Reads nothing from it.
#[cfg(unix)]
fn poll_terminal(fd: std::os::fd::RawFd, wait_ms: i32) -> Terminal {
    // No events asked for: only a hang-up or an error is reported.
    let mut poll = libc::pollfd { fd, events: 0, revents: 0 };
    // SAFETY: one valid pollfd.
    if unsafe { libc::poll(&mut poll, 1, wait_ms) } <= 0 {
        Terminal::There
    } else if poll.revents & (libc::POLLHUP | libc::POLLERR) != 0 {
        Terminal::Gone
    } else {
        Terminal::Unknown
    }
}

/// Unix: from the first moment on, notice by itself that the terminal is gone
/// and leave ([`hang_up`]). SIGHUP normally says so too, but it goes to the
/// session leader and the foreground group only, and a parent may have left
/// it ignored. Called first thing in `main`, whatever this process becomes.
#[cfg(unix)]
pub fn watch_terminal() {
    use std::io::IsTerminal;
    use std::os::fd::IntoRawFd;
    // The terminal crossterm reads: stdin, else the controlling terminal.
    let fd = if std::io::stdin().is_terminal() {
        libc::STDIN_FILENO
    } else if let Ok(tty) = std::fs::File::open("/dev/tty") {
        tty.into_raw_fd()
    } else {
        return;
    };
    let _ = TERMINAL.set(fd);
    let spawned = std::thread::Builder::new()
        .name("terminal-watch".into())
        .spawn(move || {
            loop {
                match poll_terminal(fd, 1000) {
                    Terminal::There => {}
                    Terminal::Gone => return hang_up("the terminal is gone"),
                    Terminal::Unknown => return,
                }
            }
        });
    if let Err(e) = spawned {
        eprintln!("gaviero: could not watch the terminal: {e}");
    }
}

/// Windows: closing the console ends every process attached to it.
#[cfg(not(unix))]
pub fn watch_terminal() {}

/// Unix: turn SIGHUP (the terminal went away — an SSH tab closed or its
/// connection dropped) and SIGTERM into [`crate::event::Event::HangUp`], so
/// the TUI quits through its normal exit path and saves its session instead
/// of dying on the default signal action. From here on [`watch_terminal`]
/// leaves that way too. Must run inside the tokio runtime.
#[cfg(unix)]
pub fn install_hangup_forwarder(tx: tokio::sync::mpsc::UnboundedSender<crate::event::Event>) {
    use tokio::signal::unix::{SignalKind, signal};
    let _ = HANG_UP_TX.set(tx);
    let mut hangup = match signal(SignalKind::hangup()) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("could not watch for SIGHUP: {e}");
            return;
        }
    };
    let mut terminate = match signal(SignalKind::terminate()) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("could not watch for SIGTERM: {e}");
            return;
        }
    };
    tokio::spawn(async move {
        tokio::select! {
            _ = hangup.recv() => hang_up("SIGHUP"),
            _ = terminate.recv() => hang_up("SIGTERM"),
        }
    });
}

/// Windows: a closed console arrives as `CTRL_CLOSE_EVENT` instead (see
/// [`install_console_ctrl_forwarder`]); nothing to install.
#[cfg(not(unix))]
pub fn install_hangup_forwarder(_tx: tokio::sync::mpsc::UnboundedSender<crate::event::Event>) {}

#[cfg(windows)]
mod console_ctrl {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::sync::OnceLock;
    use windows_sys::Win32::Foundation::{BOOL, FALSE, TRUE};
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT};

    pub(super) static TX: OnceLock<tokio::sync::mpsc::UnboundedSender<crate::event::Event>> =
        OnceLock::new();

    /// Runs on a console-spawned thread — must stay signal-handler-simple:
    /// one lock-free channel send, no I/O, no allocation-heavy work.
    pub(super) unsafe extern "system" fn forward_ctrl_events(ctrl_type: u32) -> BOOL {
        if ctrl_type == CTRL_C_EVENT || ctrl_type == CTRL_BREAK_EVENT {
            if let Some(tx) = TX.get() {
                let key = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
                let _ = tx.send(crate::event::Event::Key(key));
            }
            TRUE
        } else {
            FALSE
        }
    }
}

/// Re-assert the WinAPI console *input* modes the TUI depends on: raw mode
/// (Ctrl+C as key event, no line buffering/echo) and mouse reporting. Same
/// insurance pattern as the VT keep-alive above, one layer down — the input
/// mode is shared with every process attached to the console, and a child
/// that flips it (cooked `ReadConsole`, git terminal prompts) reverts it for
/// gaviero too, with no signal. Agent trees are already console-detached at
/// spawn; this heals stomps from the remaining attached helpers so Ctrl+C
/// returns to the key-event path within one reassert interval (the ctrl
/// handler covers the gap).
///
/// Both crossterm 0.29 calls are verified idempotent on Windows:
/// `enable_raw_mode` is a stateless read-modify-write, and
/// `EnableMouseCapture`'s WinAPI path snapshots the pre-TUI mode only once
/// (CAS-guarded), so repeated calls cannot corrupt the exit restore. No-op
/// off Windows, where the pty is not shared this way.
#[cfg(windows)]
pub fn reassert_console_input_modes(w: &mut impl Write) -> std::io::Result<()> {
    crossterm::terminal::enable_raw_mode()?;
    // WinAPI-only under the hood (`is_ansi_code_supported` hardwired false
    // for input modes): writes nothing to `w`, so no mux interference.
    crossterm::execute!(w, crossterm::event::EnableMouseCapture)
}

#[cfg(not(windows))]
pub fn reassert_console_input_modes(_w: &mut impl Write) -> std::io::Result<()> {
    Ok(())
}

/// Enable/disable host-terminal bracketed paste.
///
/// **Unix:** crossterm's `EnableBracketedPaste` both writes `?2004h` and makes
/// the event source surface real `Event::Paste` values.
///
/// **Windows:** crossterm's console event source can never emit `Event::Paste`
/// (Key/Mouse/Resize/Focus only), and its `EnableBracketedPaste` WinAPI
/// fallback returns `Unsupported` on legacy consoles — so we write the VT
/// sequences ourselves (same pattern as [`enable_vt_mouse_passthrough`]).
/// Windows Terminal then emits `ESC[200~…ESC[201~` on Ctrl+V; for an
/// image-only clipboard the payload is empty, and
/// `event::read_crossterm_batch` turns that into `Event::Paste("")` so the
/// chat path can attach the clipboard image (parity with Linux).
#[cfg(windows)]
const ENABLE_BRACKETED_PASTE: &str = "\x1b[?2004h";
#[cfg(windows)]
const DISABLE_BRACKETED_PASTE: &str = "\x1b[?2004l";

pub fn set_bracketed_paste(w: &mut impl Write, enable: bool) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        let seq = if enable {
            ENABLE_BRACKETED_PASTE
        } else {
            DISABLE_BRACKETED_PASTE
        };
        w.write_all(seq.as_bytes())?;
        w.flush()
    }
    #[cfg(not(windows))]
    {
        use crossterm::event::{DisableBracketedPaste, EnableBracketedPaste};
        if enable {
            crossterm::execute!(w, EnableBracketedPaste)
        } else {
            crossterm::execute!(w, DisableBracketedPaste)
        }
    }
}

/// Rising edge of physical Ctrl+V (Win32 `GetAsyncKeyState`), independent of
/// whether Windows Terminal consumed the chord for its own paste.
///
/// WT intercepts Ctrl+V before ConPTY: text clipboards become a key burst (or
/// bracketed paste), but an image-only clipboard often produces **no** input
/// events at all — so the keymap never sees `Action::Paste`. Polling the
/// hardware key state lets the chat tick attach the clipboard image after a
/// short grace period when nothing else arrived. Always `false` off Windows.
#[cfg(windows)]
pub fn take_ctrl_v_press_edge() -> bool {
    use std::sync::atomic::{AtomicBool, Ordering};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;

    const VK_CONTROL: i32 = 0x11;
    const VK_V: i32 = 0x56;

    static WAS_DOWN: AtomicBool = AtomicBool::new(false);

    // High bit set ⇒ key currently down.
    let ctrl = (unsafe { GetAsyncKeyState(VK_CONTROL) } as u16) & 0x8000 != 0;
    let v = (unsafe { GetAsyncKeyState(VK_V) } as u16) & 0x8000 != 0;
    let down = ctrl && v;
    let was = WAS_DOWN.swap(down, Ordering::SeqCst);
    down && !was
}

#[cfg(not(windows))]
pub fn take_ctrl_v_press_edge() -> bool {
    false
}

/// Whether a Ctrl key is physically down right now (Win32
/// `GetAsyncKeyState`). Always `false` off Windows.
///
/// Windows Terminal forwards Ctrl+wheel to an app with mouse reporting on,
/// but the wheel record that reaches the app can arrive without Ctrl in its
/// `dwControlKeyState` (seen live under `gaviero --sessions`; a plain ConPTY
/// keeps the SGR Ctrl bit — `tests/session_host_transport.rs` — so the loss
/// is upstream of it). The zoom gesture checks the keyboard itself.
#[cfg(windows)]
pub fn ctrl_key_held() -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    const VK_CONTROL: i32 = 0x11;
    // High bit set ⇒ key currently down.
    (unsafe { GetAsyncKeyState(VK_CONTROL) } as u16) & 0x8000 != 0
}

#[cfg(not(windows))]
pub fn ctrl_key_held() -> bool {
    false
}

/// How long to wait after a physical Ctrl+V for the terminal to deliver a
/// paste/key burst before falling back to a direct clipboard-image attach.
pub const CTRL_V_IMAGE_FALLBACK_MS: u64 = 50;

/// Set while [`enable_key_disambiguation`] has the kitty flags pushed, so the
/// restore path pops exactly what was pushed.
static KEYS_DISAMBIGUATED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The kitty keyboard flags gaviero asks for when it reads the keys itself.
pub const EDITOR_KEY_FLAGS: crossterm::event::KeyboardEnhancementFlags =
    crossterm::event::KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES;

/// The Unix session host's flags: [`EDITOR_KEY_FLAGS`] plus the shifted
/// character on Alt+Shift / Ctrl+Shift keys. The host re-encodes every key as
/// legacy VT for its tabs, and without it Alt+Shift+1 arrives as Alt+Shift
/// and `1` — the layout's `!` is lost, and the tab would get Alt+1.
pub const HOST_KEY_FLAGS: crossterm::event::KeyboardEnhancementFlags = EDITOR_KEY_FLAGS
    .union(crossterm::event::KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS);

/// Launch-terminal normalization, Unix side: ask the terminal to report the
/// keys its legacy encoding cannot tell apart — Shift+Enter and Ctrl+Enter
/// (a bare `\r`, i.e. Enter), Esc vs an Alt prefix — with the kitty keyboard
/// protocol's *disambiguate* flag (`flags`: [`EDITOR_KEY_FLAGS`] or
/// [`HOST_KEY_FLAGS`]), when the terminal answers the protocol query (kitty,
/// foot, WezTerm, Ghostty, Alacritty ≥ 0.13, Konsole 26.08 with its profile's
/// "Kitty keyboard protocol" option, Windows Terminal ≥ 1.25 through SSH).
/// Text, Enter, Tab and Backspace keep their legacy bytes, and no key-up /
/// repeat events are asked for. Terminals that do not answer (VTE, xterm,
/// tmux) keep legacy keys; Alt+Enter and Ctrl+J insert the chat newline
/// there. A session-host tab asks nothing: the host is its terminal, whose
/// emulator has no kitty protocol. The Unix host asks the outer terminal
/// itself and sends Shift+Enter on as Alt+Enter
/// (`session_host::keys::vt_override`).
///
/// Windows: nothing to do — keys arrive as console records with every
/// modifier, and crossterm cannot push the flags there. Call after
/// `EnterAlternateScreen` (kitty keeps one flag stack per screen) and before
/// the input reader starts (the query reads the reply from stdin).
pub fn enable_key_disambiguation(
    w: &mut impl Write,
    flags: crossterm::event::KeyboardEnhancementFlags,
) -> std::io::Result<()> {
    if !cfg!(unix) || std::env::var_os(crate::session_host::HOST_ENV).is_some() {
        return Ok(());
    }
    let supported = crossterm::terminal::supports_keyboard_enhancement();
    tracing::info!("keyboard: kitty protocol query → {supported:?}");
    if !wants_disambiguation(supported) {
        return Ok(());
    }
    crossterm::execute!(w, crossterm::event::PushKeyboardEnhancementFlags(flags))?;
    KEYS_DISAMBIGUATED.store(true, std::sync::atomic::Ordering::SeqCst);
    Ok(())
}

/// Counterpart of [`enable_key_disambiguation`]; called from every
/// terminal-restore path, before leaving the alternate screen.
pub fn disable_key_disambiguation(w: &mut impl Write) -> std::io::Result<()> {
    if KEYS_DISAMBIGUATED.swap(false, std::sync::atomic::Ordering::SeqCst) {
        crossterm::execute!(w, crossterm::event::PopKeyboardEnhancementFlags)?;
    }
    Ok(())
}

/// Only a terminal that answered the protocol query gets the flags; an
/// error (no answer within crossterm's timeout) counts as no.
fn wants_disambiguation(supported: std::io::Result<bool>) -> bool {
    matches!(supported, Ok(true))
}

/// Why raw mode could not start, for the error message: on Windows, Git
/// Bash's mintty without a pseudo console hands gaviero pipes instead of a
/// console (crossterm-rs/crossterm#580), so no key could ever be read.
pub fn raw_mode_failure_hint() -> &'static str {
    let mintty = std::env::var_os("MSYSTEM").is_some()
        || std::env::var("TERM_PROGRAM").is_ok_and(|p| p.eq_ignore_ascii_case("mintty"));
    if cfg!(windows) && mintty {
        "enabling raw mode (Git Bash/mintty without a pseudo console gives gaviero no console: \
         run it from Windows Terminal, or with `winpty gaviero`, or set MSYS=enable_pcon)"
    } else {
        "enabling raw mode"
    }
}

/// Input normalization: every key event the TUI reads passes through here
/// once, in `event.rs`, before any decision (`app::key_route`). It irons out
/// what the terminal gaviero runs in does to keys, so nothing downstream
/// checks for it again.
///
/// **Windows — AltGr.** crossterm reports AltGr as CONTROL|ALT with the
/// character the layout already resolved (Spanish AltGr+2 = '@';
/// crossterm-rs/crossterm#820), which reads as a Ctrl+Alt shortcut. A
/// printable character that is not an ASCII letter or digit cannot be a
/// shortcut, so it becomes plain text; Ctrl+Alt+letter / digit stays a chord
/// (AltGr+q on a layout with nothing there is indistinguishable from it).
/// The session host decides AltGr by the same rule (`session_host::keys`,
/// `encode::KeyEncoder`). Off Windows the terminal already sends AltGr as
/// text, and Ctrl+Alt+symbol is a real chord: no change.
pub fn normalize_key(key: KeyEvent) -> KeyEvent {
    if cfg!(windows) { altgr_as_text(key) } else { key }
}

/// The AltGr rule of [`normalize_key`], on every platform (for tests).
pub(crate) fn altgr_as_text(mut key: KeyEvent) -> KeyEvent {
    let ctrl_alt = KeyModifiers::CONTROL | KeyModifiers::ALT;
    if let KeyCode::Char(c) = key.code
        && key.modifiers.contains(ctrl_alt)
        && !c.is_ascii_alphanumeric()
        && !c.is_control()
    {
        key.modifiers -= ctrl_alt;
    }
    key
}

/// [`normalize_key`] for a whole crossterm event.
pub fn normalize_event(event: crossterm::event::Event) -> crossterm::event::Event {
    match event {
        crossterm::event::Event::Key(k) => crossterm::event::Event::Key(normalize_key(k)),
        other => other,
    }
}

/// Open `http:`, `https:`, or `mailto:` in the OS default handler.
///
/// Refuses control characters and non-web schemes so a crafted markdown dest
/// cannot be handed to the shell. Fire-and-forget: the child is reaped on a
/// detached thread so it does not linger as a zombie.
pub fn open_external(url: &str) -> std::io::Result<()> {
    if !is_safe_external_url(url) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refused external URL",
        ));
    }
    spawn_external(url.as_ref())
}

/// Open the file at `path` in the program the desktop has for it.
pub fn open_document(path: &std::path::Path) -> std::io::Result<()> {
    let path = std::path::absolute(path)?;
    #[cfg(windows)]
    let path = std::path::PathBuf::from(strip_verbatim_prefix(&path.to_string_lossy()).as_ref());
    hand_to_desktop(&path)
}

#[cfg(not(test))]
fn hand_to_desktop(path: &std::path::Path) -> std::io::Result<()> {
    spawn_external(path.as_os_str())
}

/// Tests open nothing: they only note what would be ([`handed_to_desktop`]).
#[cfg(test)]
fn hand_to_desktop(path: &std::path::Path) -> std::io::Result<()> {
    HANDED_TO_DESKTOP.with_borrow_mut(|handed| handed.push(path.to_path_buf()));
    Ok(())
}

#[cfg(test)]
thread_local! {
    static HANDED_TO_DESKTOP: std::cell::RefCell<Vec<std::path::PathBuf>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// The files this thread's test has opened with [`open_document`].
#[cfg(test)]
pub(crate) fn handed_to_desktop() -> Vec<std::path::PathBuf> {
    HANDED_TO_DESKTOP.with_borrow(|handed| handed.clone())
}

fn is_safe_external_url(url: &str) -> bool {
    if url.is_empty() || url.len() > 2048 {
        return false;
    }
    if url.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return false;
    }
    let lower = url.to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://") || lower.starts_with("mailto:")
}

/// `target`: a URL or a file's full path.
#[cfg(windows)]
fn spawn_external(target: &std::ffi::OsStr) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let file: Vec<u16> = target
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let op: Vec<u16> = std::ffi::OsStr::new("open")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let rc = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            op.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if (rc as isize) > 32 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(target_os = "macos")]
fn spawn_external(target: &std::ffi::OsStr) -> std::io::Result<()> {
    spawn_detached("open", &[target])
}

#[cfg(all(unix, not(target_os = "macos")))]
fn spawn_external(target: &std::ffi::OsStr) -> std::io::Result<()> {
    spawn_detached("xdg-open", &[target])
}

#[cfg(not(any(windows, unix)))]
fn spawn_external(_target: &std::ffi::OsStr) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "no URL handler on this platform",
    ))
}

/// Show `path` selected in the OS file manager (Explorer, Finder, or the
/// freedesktop file manager), so the user can open it with an external app.
///
/// Fire-and-forget: the call never waits on the file manager. On Linux the
/// file manager is asked over D-Bus (`org.freedesktop.FileManager1.ShowItems`)
/// on a detached thread; when nothing answers, the parent folder is opened
/// with `xdg-open` instead, without a selection.
pub fn reveal_in_file_manager(path: &std::path::Path) -> std::io::Result<()> {
    let path = std::path::absolute(path)?;
    if !path.exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "file no longer exists",
        ));
    }
    spawn_reveal(&path)
}

/// Explorer does not understand `\\?\` verbatim paths (what `canonicalize`
/// returns on Windows): `\\?\C:\x` → `C:\x`, `\\?\UNC\srv\x` → `\\srv\x`.
#[cfg_attr(not(windows), allow(dead_code))]
fn strip_verbatim_prefix(path: &str) -> std::borrow::Cow<'_, str> {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}").into()
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        rest.into()
    } else {
        path.into()
    }
}

#[cfg(windows)]
fn spawn_reveal(path: &std::path::Path) -> std::io::Result<()> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    let text = path.to_string_lossy();
    let target = strip_verbatim_prefix(&text);
    // `/select,"<path>"` must reach Explorer verbatim: the standard argument
    // quoting turns it into `"/select,<path>"`, which Explorer misreads when
    // the path has spaces or commas. A Windows path cannot contain `"`.
    Command::new("explorer.exe")
        .raw_arg(format!("/select,\"{target}\""))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        // Explorer's exit code means nothing (it is 1 on success).
        .map(drop)
}

#[cfg(target_os = "macos")]
fn spawn_reveal(path: &std::path::Path) -> std::io::Result<()> {
    use std::process::{Command, Stdio};
    let mut child = Command::new("open")
        .arg("-R")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn spawn_reveal(path: &std::path::Path) -> std::io::Result<()> {
    use std::process::{Command, Stdio};

    let uri = file_uri(path);
    let parent = path
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| std::path::PathBuf::from("/"));
    std::thread::spawn(move || {
        let shown = Command::new("dbus-send")
            .args([
                "--session",
                "--print-reply",
                "--reply-timeout=3000",
                "--dest=org.freedesktop.FileManager1",
                "--type=method_call",
                "/org/freedesktop/FileManager1",
                "org.freedesktop.FileManager1.ShowItems",
            ])
            .arg(format!("array:string:{uri}"))
            .arg("string:")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !shown {
            let _ = Command::new("xdg-open")
                .arg(&parent)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    });
    Ok(())
}

#[cfg(not(any(windows, unix)))]
fn spawn_reveal(_path: &std::path::Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "no file manager on this platform",
    ))
}

/// `file://` URI for an absolute Unix path. Every byte outside the RFC 3986
/// unreserved set (and `/`) is percent-encoded — commas included, because
/// `dbus-send` splits `array:string:` items on them.
#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
fn file_uri(path: &std::path::Path) -> String {
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    };
    #[cfg(not(unix))]
    let bytes = path.to_string_lossy().replace('\\', "/").into_bytes();

    let mut uri = String::from("file://");
    for b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'.' | b'_' | b'~') {
            uri.push(b as char);
        } else {
            uri.push_str(&format!("%{b:02X}"));
        }
    }
    uri
}

/// The filesystem roots a folder browser offers at the top: every mounted
/// drive (`C:\`, `D:\`, …) on Windows, `/` elsewhere. Asks the OS for the
/// drive bitmask instead of probing each letter, so a disconnected network
/// drive cannot stall the caller.
#[cfg(windows)]
pub fn filesystem_roots() -> Vec<std::path::PathBuf> {
    let mask = unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() };
    (0..26u8)
        .filter(|i| mask & (1 << i) != 0)
        .map(|i| std::path::PathBuf::from(format!("{}:\\", (b'A' + i) as char)))
        .collect()
}

#[cfg(not(windows))]
pub fn filesystem_roots() -> Vec<std::path::PathBuf> {
    vec![std::path::PathBuf::from("/")]
}

#[cfg(unix)]
fn spawn_detached(bin: &str, args: &[&std::ffi::OsStr]) -> std::io::Result<()> {
    use std::process::{Command, Stdio};
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// The ancestors of process `pid`, nearest first, read from
/// `/proc/<pid>/stat` (Linux). Empty on other systems: the session host's
/// Overview then shows a `gaviero-cli` run's details instead of finding the
/// shell tab that started it.
pub(crate) fn parent_pids(pid: u32) -> Vec<u32> {
    #[cfg(target_os = "linux")]
    {
        let mut out = Vec::new();
        let mut current = pid;
        for _ in 0..64 {
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{current}/stat")) else {
                break;
            };
            // `pid (comm) state ppid …`; comm may itself hold spaces and
            // parentheses, so read after the last `)`.
            let Some(ppid) = stat
                .rfind(')')
                .and_then(|i| stat[i + 1..].split_whitespace().nth(1))
                .and_then(|s| s.parse::<u32>().ok())
            else {
                break;
            };
            if ppid == 0 || out.contains(&ppid) {
                break;
            }
            out.push(ppid);
            current = ppid;
        }
        out
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn parent_pids_finds_this_process_parent() {
        let chain = parent_pids(std::process::id());
        assert_eq!(chain.first(), Some(&std::os::unix::process::parent_id()));
        assert!(!chain.contains(&std::process::id()));
        assert!(parent_pids(0).is_empty() || parent_pids(0).len() < 64);
    }

    /// The re-assert path (`App::maybe_reassert_vt_mouse`) depends on this
    /// write being the full enable set and nothing else — a disable byte
    /// here would turn the keep-alive into a mouse kill switch. The exact set
    /// is pinned because `?1003h` (any-motion) must stay out: it is what
    /// ConPTY re-encoded into the `[<35;106;53M` keystroke flood.
    #[cfg(windows)]
    #[test]
    fn vt_mouse_passthrough_writes_only_enable_sequences_without_any_motion() {
        let mut out: Vec<u8> = Vec::new();
        enable_vt_mouse_passthrough(&mut out).unwrap();
        assert_eq!(out, b"\x1b[?1000h\x1b[?1002h\x1b[?1006h".to_vec());
        assert!(!out.contains(&b'l'), "no DECRST (mode-off) bytes");
        assert!(
            !String::from_utf8_lossy(&out).contains("1003"),
            "any-motion tracking must not be requested on Windows"
        );
    }

    /// The disable half must still turn any-motion tracking off: this build
    /// never enables `?1003h`, but an older gaviero (or another program in the
    /// same terminal) may have left it on.
    #[cfg(windows)]
    #[test]
    fn vt_mouse_teardown_clears_any_motion_tracking() {
        let mut out: Vec<u8> = Vec::new();
        disable_vt_mouse_passthrough(&mut out).unwrap();
        assert_eq!(
            out,
            b"\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[?1000l".to_vec()
        );
    }

    /// Ctrl+wheel (either direction) is the zoom gesture; a plain or
    /// Shift wheel, and Ctrl+click, are not.
    #[test]
    fn zoom_gesture_is_ctrl_wheel_only() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let ev = |kind, modifiers| MouseEvent {
            kind,
            column: 3,
            row: 4,
            modifiers,
        };
        assert!(is_terminal_zoom_gesture(&ev(
            MouseEventKind::ScrollUp,
            KeyModifiers::CONTROL
        )));
        assert!(is_terminal_zoom_gesture(&ev(
            MouseEventKind::ScrollDown,
            KeyModifiers::CONTROL
        )));
        assert!(!is_terminal_zoom_gesture(&ev(
            MouseEventKind::ScrollDown,
            KeyModifiers::empty()
        )));
        assert!(!is_terminal_zoom_gesture(&ev(
            MouseEventKind::ScrollUp,
            KeyModifiers::SHIFT
        )));
        assert!(!is_terminal_zoom_gesture(&ev(
            MouseEventKind::Down(MouseButton::Left),
            KeyModifiers::CONTROL
        )));
    }

    /// Suspending and resuming write exactly the exit and keep-alive sets, so
    /// a resume can never turn on any-motion tracking.
    #[cfg(windows)]
    #[test]
    fn zoom_suspend_and_resume_reuse_the_vt_mouse_sets() {
        let mut off: Vec<u8> = Vec::new();
        suspend_mouse_reporting(&mut off).unwrap();
        assert_eq!(off, format!("\x1b[?1007l{DISABLE_VT_MOUSE}").as_bytes());
        let mut on: Vec<u8> = Vec::new();
        resume_mouse_reporting(&mut on).unwrap();
        assert_eq!(on, format!("\x1b[?1007h{ENABLE_VT_MOUSE}").as_bytes());
    }

    /// Windows image paste depends on us advertising `?2004h` so Windows
    /// Terminal emits empty `ESC[200~ESC[201~` for an image-only clipboard.
    #[cfg(windows)]
    #[test]
    fn bracketed_paste_writes_vt_enable_and_disable() {
        let mut on: Vec<u8> = Vec::new();
        set_bracketed_paste(&mut on, true).unwrap();
        assert_eq!(on, b"\x1b[?2004h".to_vec());
        let mut off: Vec<u8> = Vec::new();
        set_bracketed_paste(&mut off, false).unwrap();
        assert_eq!(off, b"\x1b[?2004l".to_vec());
    }

    /// The handler must swallow Ctrl+C/Ctrl+Break (return TRUE — anything
    /// else lets the OS default handler terminate the process) and re-inject
    /// them as a synthetic Ctrl+C key event; close/logoff/shutdown must fall
    /// through (FALSE) so closing the window still exits.
    #[cfg(windows)]
    #[test]
    fn ctrl_forwarder_swallows_ctrl_c_and_reinjects_key_event() {
        use windows_sys::Win32::System::Console::{CTRL_C_EVENT, CTRL_CLOSE_EVENT};

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = super::console_ctrl::TX.set(tx);

        let handled = unsafe { super::console_ctrl::forward_ctrl_events(CTRL_C_EVENT) };
        assert_eq!(handled, 1, "Ctrl+C must be swallowed, not left fatal");
        match rx.try_recv() {
            Ok(crate::event::Event::Key(k)) => {
                assert_eq!(k.code, KeyCode::Char('c'));
                assert!(k.modifiers.contains(KeyModifiers::CONTROL));
            }
            other => panic!("expected synthetic Ctrl+C key event, got {other:?}"),
        }

        let close = unsafe { super::console_ctrl::forward_ctrl_events(CTRL_CLOSE_EVENT) };
        assert_eq!(close, 0, "window close must reach the default handler");
        assert!(rx.try_recv().is_err(), "close must not synthesize a key");
    }

    #[test]
    fn altgr_symbols_become_text_and_ctrl_alt_letters_stay_chords() {
        let ctrl_alt = KeyModifiers::CONTROL | KeyModifiers::ALT;
        for c in ['@', '~', '\\', '€', '{', 'ł'] {
            let key = altgr_as_text(KeyEvent::new(KeyCode::Char(c), ctrl_alt));
            assert_eq!(key, KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE), "{c}");
        }
        // Shift survives (AltGr+Shift symbols).
        let shifted = altgr_as_text(KeyEvent::new(KeyCode::Char('|'), ctrl_alt | KeyModifiers::SHIFT));
        assert_eq!(shifted.modifiers, KeyModifiers::SHIFT);
        // Ctrl+Alt+letter / digit, plain Ctrl, plain Alt and non-chars are chords.
        for key in [
            KeyEvent::new(KeyCode::Char('q'), ctrl_alt),
            KeyEvent::new(KeyCode::Char('2'), ctrl_alt),
            KeyEvent::new(KeyCode::Char('@'), KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Char('.'), KeyModifiers::ALT),
            KeyEvent::new(KeyCode::Left, ctrl_alt),
        ] {
            assert_eq!(altgr_as_text(key), key, "{key:?}");
        }
    }

    #[test]
    fn only_a_terminal_that_answers_gets_the_kitty_flags() {
        assert!(wants_disambiguation(Ok(true)));
        assert!(!wants_disambiguation(Ok(false)));
        assert!(!wants_disambiguation(Err(std::io::Error::other("timeout"))));
    }

    #[test]
    fn nothing_was_pushed_so_nothing_is_popped() {
        let mut out = Vec::new();
        disable_key_disambiguation(&mut out).unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn normalization_is_the_altgr_rule_on_windows_only() {
        let key = KeyEvent::new(KeyCode::Char('@'), KeyModifiers::CONTROL | KeyModifiers::ALT);
        let expected = if cfg!(windows) { altgr_as_text(key) } else { key };
        assert_eq!(normalize_key(key), expected);
    }

    #[test]
    fn open_external_refuses_unsafe_destinations() {
        assert!(!is_safe_external_url("javascript:alert(1)"));
        assert!(!is_safe_external_url("https://example.com/\n"));
        assert!(!is_safe_external_url("file:///etc/passwd"));
        assert!(!is_safe_external_url(""));
        assert!(is_safe_external_url("https://example.com/x"));
        assert!(is_safe_external_url("http://example.com"));
        assert!(is_safe_external_url("mailto:a@b.c"));
        let err = open_external("javascript:alert(1)").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn verbatim_prefix_is_stripped_for_explorer() {
        assert_eq!(strip_verbatim_prefix(r"\\?\C:\a b\x.png"), r"C:\a b\x.png");
        assert_eq!(strip_verbatim_prefix(r"\\?\UNC\srv\share\x"), r"\\srv\share\x");
        assert_eq!(strip_verbatim_prefix(r"C:\plain"), r"C:\plain");
    }

    #[cfg(unix)]
    #[test]
    fn file_uri_escapes_spaces_commas_and_non_ascii() {
        let uri = file_uri(std::path::Path::new("/home/u/a b,c/ñ.pdf"));
        assert_eq!(uri, "file:///home/u/a%20b%2Cc/%C3%B1.pdf");
    }

    #[test]
    fn reveal_refuses_a_missing_file() {
        let err = reveal_in_file_manager(std::path::Path::new("definitely/not/here.bin"))
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }
}
