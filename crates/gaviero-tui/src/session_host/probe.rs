//! Input probe: a tiny crossterm app that prints one line per input event.
//!
//! Test-only plumbing for `tests/session_host_*.rs`, reached when
//! `GAVIERO_INPUT_PROBE` is set. It sets the terminal up the way the real
//! TUI does (raw mode, alternate screen, mouse capture, VT mouse
//! passthrough), so what it prints is what gaviero itself would receive
//! through a pseudo console. Ctrl+Q exits; Ctrl+B / Ctrl+D report work in
//! progress / none in the status title; Ctrl+E reports work in progress
//! that ends by itself [`WORK_LASTS`] later.
//!
//! As a fake `ssh` for SSH tabs (`GAVIERO_SSH` pointing at this binary):
//! `GAVIERO_PROBE_ARGS` names a file that receives its arguments, one per
//! line; Ctrl+K exits with 255 (a lost connection), Ctrl+O reports the
//! folder `/srv/my proj` (OSC 7) and Ctrl+Y copies `probe-copy` (OSC 52).
//!
//! For the host's launch-answer memory: the probe prints the launch state
//! the host seeded as one `LAUNCH <lines joined by |>` line at startup, and
//! Ctrl+L writes `GAVIERO_PROBE_LAUNCH` there and reports OSC 7 (the host
//! harvests the answer when a child reports ready).
//!
//! With `GAVIERO_PROBE_PICTURE` set it prints `PICTURES <GAVIERO_PICTURES>`
//! at startup and, unless that is 0, shows a picture the way gaviero does.

use crate::pictures::kitty;
use crossterm::event::{
    EnableFocusChange, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers,
};
use crossterm::execute;
use crossterm::terminal::{EnterAlternateScreen, enable_raw_mode};
use std::io::Write;
use std::time::Duration;

/// How long the work Ctrl+E reports lasts.
const WORK_LASTS: Duration = Duration::from_secs(2);

pub(crate) fn run_probe() -> anyhow::Result<()> {
    if let Some(file) = std::env::var_os("GAVIERO_PROBE_ARGS") {
        let args: Vec<String> = std::env::args().skip(1).collect();
        std::fs::write(file, args.join("\n"))?;
    }
    enable_raw_mode()?;
    let mut stdout = std::io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture, EnableFocusChange)?;
    crate::platform::enable_vt_mouse_passthrough(&mut stdout)?;
    stdout.write_all(b"\x1b]2;probe-ready\x07")?;
    show_launch_state(&mut stdout)?;
    if std::env::var_os("GAVIERO_PROBE_PICTURE").is_some() {
        show_picture(&mut stdout)?;
    }
    stdout.flush()?;

    let result = probe_loop(&mut stdout);
    let restored = crate::restore_terminal();
    result?;
    restored?;
    Ok(())
}

/// A picture in two pieces, as a program drawing one can be cut off by its
/// pseudo-terminal, then a command the host must not pass on, then a row of
/// the picture's cells.
fn show_picture(stdout: &mut impl Write) -> std::io::Result<()> {
    let value = std::env::var(crate::pictures::PICTURES_ENV).unwrap_or_default();
    write!(stdout, "PICTURES {value}\r\n")?;
    let Some(slot) = value.parse().ok().filter(|&slot: &u8| slot > 0) else {
        return Ok(());
    };
    const CELLS: u16 = 8;
    let id = kitty::slot_range(slot).0;
    // Two chunks of something that starts like a PNG.
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.resize(5000, 0);
    let sent = kitty::transmit(id, CELLS, 1, &png);
    let (first, second) = sent.split_at(sent.len() / 2);
    for piece in [first, second] {
        stdout.write_all(piece)?;
        stdout.flush()?;
        std::thread::sleep(Duration::from_millis(50));
    }
    // "/etc/passwd"
    write!(
        stdout,
        "\x1b_Ga=T,U=1,q=2,f=100,t=f,i={id},c={CELLS},r=1,m=0;L2V0Yy9wYXNzd2Q=\x1b\\"
    )?;
    let [_, r, g, b] = id.to_be_bytes();
    write!(stdout, "\x1b[38;2;{r};{g};{b}m")?;
    for col in &kitty::DIACRITICS[..usize::from(CELLS)] {
        write!(stdout, "{}{}{col}", kitty::PLACEHOLDER, kitty::DIACRITICS[0])?;
    }
    stdout.write_all(b"\x1b[0m\r\n")
}

/// The launch state the host seeded, on one line (`|` for a line break).
fn show_launch_state(stdout: &mut impl Write) -> std::io::Result<()> {
    let Some(path) = std::env::var_os("GAVIERO_LAUNCH_STATE") else {
        return Ok(());
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return Ok(());
    };
    write!(stdout, "LAUNCH {}\r\n", one_line(&text))
}

/// `text` as one screen line, so a multi-line launch answer stays readable
/// in the host's screen and in a test's assertion.
fn one_line(text: &str) -> String {
    text.replace("\r\n", "|").replace('\n', "|")
}

fn probe_loop(stdout: &mut std::io::Stdout) -> anyhow::Result<()> {
    loop {
        let line = match crossterm::event::read()? {
            Event::Key(k) => {
                let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
                if k.code == KeyCode::Char('q') && ctrl {
                    return Ok(());
                }
                // Ctrl+B / Ctrl+D: report work in progress / none, the way
                // a session reports it to the host (its status title).
                if ctrl && k.code == KeyCode::Char('b') {
                    stdout.write_all(b"\x1b]2;gaviero-session:busy:agent,terminal\x07")?;
                    "STATUS busy".to_string()
                } else if ctrl && k.code == KeyCode::Char('e') && k.kind == KeyEventKind::Press {
                    // Press only: one timer per tap.
                    stdout.write_all(b"\x1b]2;gaviero-session:busy:agent,terminal\x07")?;
                    std::thread::spawn(|| {
                        std::thread::sleep(WORK_LASTS);
                        let mut out = std::io::stdout().lock();
                        let _ = out.write_all(
                            b"\x1b]2;gaviero-session:idle\x07STATUS idle (later)\r\n",
                        );
                        let _ = out.flush();
                    });
                    "STATUS busy".to_string()
                } else if ctrl && k.code == KeyCode::Char('k') {
                    // A dropped SSH connection: ssh exits with 255.
                    let _ = crate::restore_terminal();
                    std::process::exit(255);
                } else if ctrl && k.code == KeyCode::Char('o') {
                    stdout.write_all(b"\x1b]7;file:///srv/my%20proj\x07")?;
                    "STATUS osc7".to_string()
                } else if ctrl && k.code == KeyCode::Char('l') {
                    // A launch answer, as `main` writes it when the user
                    // chose between a workspace and its folder; then report
                    // ready (OSC 7), which makes the host keep the answer.
                    let answer = std::env::var("GAVIERO_PROBE_LAUNCH").unwrap_or_default();
                    if let Some(path) = std::env::var_os("GAVIERO_LAUNCH_STATE") {
                        std::fs::write(path, &answer)?;
                    }
                    stdout.write_all(b"\x1b]7;file:///probe/ready\x07")?;
                    format!("LAUNCH {}", one_line(&answer))
                } else if ctrl && k.code == KeyCode::Char('y') {
                    use base64::Engine;
                    let data = base64::engine::general_purpose::STANDARD.encode("probe-copy");
                    write!(stdout, "\x1b]52;c;{data}\x07")?;
                    "STATUS osc52".to_string()
                } else if ctrl && k.code == KeyCode::Char('d') {
                    stdout.write_all(b"\x1b]2;gaviero-session:idle\x07")?;
                    "STATUS idle".to_string()
                } else {
                    format!("KEY {:?} {:?} {:?}", k.code, k.modifiers, k.kind)
                }
            }
            Event::Mouse(m) => {
                format!("MOUSE {:?} {} {} {:?}", m.kind, m.column, m.row, m.modifiers)
            }
            Event::Resize(cols, rows) => format!("RESIZE {cols} {rows}"),
            Event::Paste(text) => format!("PASTE {text:?}"),
            Event::FocusGained => "FOCUS gained".to_string(),
            Event::FocusLost => "FOCUS lost".to_string(),
        };
        stdout.write_all(line.as_bytes())?;
        stdout.write_all(b"\r\n")?;
        stdout.flush()?;
    }
}
