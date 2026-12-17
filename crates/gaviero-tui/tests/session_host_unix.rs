//! The Unix session host in a real pseudo-terminal, with an input probe as
//! its one tab. In a terminal that speaks the kitty keyboard protocol the
//! host asks for it, forwards each key as the legacy bytes a gaviero tab
//! reads (Shift+Enter as Alt+Enter, its chat newline), and gives the flags
//! back when it quits. A terminal without the protocol gets nothing pushed.
#![cfg(unix)]

#[allow(dead_code)]
mod common;
#[allow(dead_code)]
#[path = "../src/pictures/kitty.rs"]
mod kitty;
#[allow(dead_code)]
#[path = "../src/pictures/testkit.rs"]
mod testkit;

use common::{Answers, Pty, count};
use std::ffi::OsStr;
use std::path::Path;
use std::time::Duration;

/// Push of disambiguate (1) + report alternate keys (4).
const PUSH: &[u8] = b"\x1b[>5u";
/// crossterm's pop of one entry.
const POP: &[u8] = b"\x1b[<1u";
/// Leaving the alternate screen.
const LEAVE_ALT: &[u8] = b"\x1b[?1049l";

/// A host on `dir` in a terminal answering `answers`, its tab a probe.
fn host(root: &Path, dir: &Path, answers: Answers) -> Pty {
    let state = root.join("state.json");
    let pty = Pty::spawn_answering(
        &[OsStr::new("--sessions"), dir.as_os_str()],
        &[
            ("GAVIERO_INPUT_PROBE", OsStr::new("1")),
            ("GAVIERO_SESSION_HOST_STATE", state.as_os_str()),
        ],
        root,
        answers,
    );
    pty.wait_for("the tab", |_, _| pty.row(0).contains("alpha-a"));
    pty
}

fn rfind(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).rposition(|w| w == needle)
}

#[test]
fn kitty_keys_reach_a_gaviero_tab_as_legacy_vt() {
    let root = tempfile::tempdir().unwrap();
    let a = root.path().join("alpha-a");
    std::fs::create_dir(&a).unwrap();
    let mut pty = host(root.path(), &a, Answers::Kitty);
    assert_eq!(count(&pty.raw(), PUSH), 1, "the host pushes its flags once");

    // What the keyboard sends under the protocol, and what the tab reads.
    let keys = [
        // Shift+Enter: the chat newline, sent as Alt+Enter.
        ("\x1b[13;2u", "KEY Enter KeyModifiers(ALT) Press"),
        // Ctrl+[ is Esc.
        ("\x1b[91;5u", "KEY Esc KeyModifiers(0x0) Press"),
        // Ctrl+Space is NUL.
        ("\x1b[32;5u", "KEY Char(' ') KeyModifiers(CONTROL) Press"),
        // Alt+Shift+1 with the shifted key reported: Alt+!.
        ("\x1b[49:33;4u", "KEY Char('!') KeyModifiers(ALT) Press"),
        // Alt+Shift+A without it: still ESC A.
        ("\x1b[97;4u", "KEY Char('A') KeyModifiers(SHIFT | ALT) Press"),
        // Alt+-: back from a followed link.
        ("\x1b[45;3u", "KEY Char('-') KeyModifiers(ALT) Press"),
        // Ctrl+R, and plain Enter keeps its legacy byte.
        ("\x1b[114;5u", "KEY Char('r') KeyModifiers(CONTROL) Press"),
        ("\r", "KEY Enter KeyModifiers(0x0) Press"),
    ];
    for (sent, seen) in keys {
        pty.send(sent);
        pty.wait_text(seen);
    }

    // Ctrl+Q is the host's; on the way out it pops the flags, before it
    // leaves the alternate screen.
    pty.send("\x1b[113;5u");
    let code = pty.wait_exit(Duration::from_secs(10));
    assert_eq!(code, Some(0), "screen:\n{}", pty.contents());
    let raw = pty.raw();
    assert_eq!(count(&raw, POP), 1);
    assert!(rfind(&raw, POP) < rfind(&raw, LEAVE_ALT), "popped after leaving the alternate screen");
}

/// A host on `dir` in a terminal of type `term`, its tabs probes that show a
/// picture.
fn picture_host(root: &Path, dir: &Path, term: &str) -> Pty {
    let state = root.join("state.json");
    // `env -u`: whether pictures show is the test's to say, not the gaviero
    // tab's it may run in.
    let pty = Pty::spawn_exe(
        Path::new("/usr/bin/env"),
        &[
            OsStr::new("-u"),
            OsStr::new("GAVIERO_PICTURES"),
            OsStr::new(env!("CARGO_BIN_EXE_gaviero")),
            OsStr::new("--sessions"),
            dir.as_os_str(),
        ],
        &[
            ("TERM", OsStr::new(term)),
            ("GAVIERO_NO_SUPERVISOR", OsStr::new("1")),
            ("GAVIERO_INPUT_PROBE", OsStr::new("1")),
            ("GAVIERO_PROBE_PICTURE", OsStr::new("1")),
            ("GAVIERO_SESSION_HOST_STATE", state.as_os_str()),
        ],
        root,
    );
    pty.wait_for("the tab", |_, _| pty.row(0).contains("alpha-a"));
    pty
}

/// The pictures a kitty terminal shows for what the host wrote so far.
fn pictures(pty: &Pty) -> Result<Vec<testkit::Shown>, String> {
    testkit::read_screen(&pty.raw(), common::ROWS, common::COLS)
}

/// Wait until the one picture on the screen is whole and has id `id`.
fn wait_picture(pty: &Pty, id: u32) -> testkit::Shown {
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        // An error may be a command still on its way.
        let seen = pictures(pty);
        if let Ok([shown]) = seen.as_deref()
            && shown.id == id
            && shown.cells == 8
        {
            return shown.clone();
        }
        assert!(std::time::Instant::now() < deadline, "{seen:?}; screen:\n{}", pty.contents());
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn pictures_reach_a_kitty_terminal_from_a_tab() {
    let root = tempfile::tempdir().unwrap();
    let a = root.path().join("alpha-a");
    std::fs::create_dir(&a).unwrap();
    let mut pty = picture_host(root.path(), &a, "xterm-kitty");
    pty.wait_text("PICTURES 1");

    let shown = wait_picture(&pty, 0x1_0001);
    assert_eq!((shown.cols, shown.rows), (8, 1));
    assert!(shown.top_left.0 > 0, "below the tab bar: {shown:?}");
    let raw = pty.raw();
    assert_eq!(count(&raw, b"a=T,"), 1, "one picture got through");
    assert_eq!(count(&raw, b"t=f"), 0, "the forbidden command did not");

    pty.send("\x11");
    let code = pty.wait_exit(Duration::from_secs(10));
    assert_eq!(code, Some(0), "screen:\n{}", pty.contents());
    let raw = pty.raw();
    let gone = kitty::delete_range(0x1_0000, 0xFF_FFFF);
    assert_eq!(count(&raw, &gone), 2, "at the host's start and end");
    assert!(rfind(&raw, &gone) < rfind(&raw, LEAVE_ALT));
}

#[test]
fn no_pictures_outside_kitty() {
    let root = tempfile::tempdir().unwrap();
    let a = root.path().join("alpha-a");
    std::fs::create_dir(&a).unwrap();
    let mut pty = picture_host(root.path(), &a, "xterm-256color");
    pty.wait_text("PICTURES 0");

    // The tab is up and drawn: nothing of a picture has been written.
    pty.send("x");
    pty.wait_text("KEY Char('x')");
    pty.send("\x11");
    let code = pty.wait_exit(Duration::from_secs(10));
    assert_eq!(code, Some(0), "screen:\n{}", pty.contents());
    assert_eq!(count(&pty.raw(), b"\x1b_G"), 0);
}

#[test]
fn closing_a_tab_deletes_its_pictures() {
    let root = tempfile::tempdir().unwrap();
    let (a, b) = (root.path().join("alpha-a"), root.path().join("beta-b"));
    std::fs::create_dir(&a).unwrap();
    std::fs::create_dir(&b).unwrap();
    let mut pty = picture_host(root.path(), &a, "xterm-kitty");
    wait_picture(&pty, 0x1_0001);

    // Alt+N: a second tab, with ids of its own.
    let open_second = |pty: &mut Pty| {
        pty.send("\x1bn");
        pty.wait_text(" New session ");
        pty.send(&b.display().to_string());
        pty.send("\r");
        pty.wait_for("both tabs", |_, _| pty.row(0).contains("beta-b"));
        wait_picture(pty, 0x2_0001);
    };
    open_second(&mut pty);
    let (lo, hi) = kitty::slot_range(2);
    let gone = kitty::delete_range(lo, hi);
    assert_eq!(count(&pty.raw(), &gone), 0);

    // Alt+Q closes it; the first tab's picture is back, still in place.
    pty.send("\x1bq");
    pty.wait_for("one tab", |_, _| !pty.row(0).contains("beta-b"));
    wait_picture(&pty, 0x1_0001);
    assert_eq!(count(&pty.raw(), &gone), 1);

    // The next tab gets its slot.
    open_second(&mut pty);
    pty.send("\x11");
    let code = pty.wait_exit(Duration::from_secs(10));
    assert_eq!(code, Some(0), "screen:\n{}", pty.contents());
}

/// The host's "finished" badge colour (`session_host/render.rs`).
const DONE: vt100::Color = vt100::Color::Rgb(51, 136, 255);
/// The badges' letters (`session_host/render.rs`).
const AGENT: &str = "A";
const SHELL: &str = "S";

/// The badges after `label` on the tab bar, as [agent, shell]: (letter, its
/// cell's background) each, a blank letter when not shown. Each shown badge
/// is a blank, then its letter on the badge colour, agent first, and the tab
/// is only as wide as the badges it shows — so a cell after the label is a
/// badge only when it holds a badge letter (otherwise the trailing pad, the
/// separator or the next tab).
fn circles(pty: &Pty, label: &str) -> [(String, vt100::Color); 2] {
    let bar = pty.row(0);
    let at = bar.find(label).expect("label on the tab bar");
    let end = (bar[..at].chars().count() + label.chars().count()) as u16;
    let mut shown = [(String::new(), vt100::Color::Default), (String::new(), vt100::Color::Default)];
    for col in [end + 1, end + 3] {
        let (letter, bg) = pty.cell(0, col);
        let slot = match letter.trim() {
            AGENT => 0,
            SHELL => 1,
            _ => break,
        };
        shown[slot] = (letter.trim().to_string(), bg);
    }
    shown
}

/// Work that ended out of view marks the tab finished. Coming back, the
/// agent's mark stays until the tab is left, but the shell's clears at once:
/// the command's output is in view and its prompt back.
#[test]
fn a_finished_shell_mark_clears_when_its_tab_is_made_current() {
    let root = tempfile::tempdir().unwrap();
    let a = root.path().join("alpha-a");
    let b = root.path().join("beta-b");
    std::fs::create_dir(&a).unwrap();
    std::fs::create_dir(&b).unwrap();
    let mut pty = host(root.path(), &a, Answers::Legacy);
    // Alt+N, B's path, Enter: B opens as the current tab.
    pty.send("\x1bn");
    pty.wait_text(" New session ");
    pty.send(&b.display().to_string());
    pty.send("\r");
    pty.wait_for("both tabs", |_, _| pty.row(0).contains("beta-b"));

    // B runs an agent and a shell command (the probe's Ctrl+E) that end
    // while A is current: both of B's circles turn to finished.
    pty.send("\x05");
    pty.wait_text("STATUS busy");
    pty.send("\x1b[1;3D");
    pty.wait_for("B's finished circles", |_, _| {
        circles(&pty, "beta-b") == [(AGENT.to_string(), DONE), (SHELL.to_string(), DONE)]
    });

    // Back to B: the agent's mark is kept, the shell's is gone.
    pty.send("\x1b[1;3C");
    pty.wait_for("B current, shell mark cleared", |s, _| {
        let [agent, shell] = circles(&pty, "beta-b");
        s.contains("STATUS idle (later)") && agent == (AGENT.to_string(), DONE) && shell.0.is_empty()
    });

    pty.send("\x11");
    let code = pty.wait_exit(Duration::from_secs(10));
    assert_eq!(code, Some(0), "screen:\n{}", pty.contents());
}

/// The selection background (`panels::terminal::selection_style`).
const SELECTED: vt100::Color = vt100::Color::Rgb(97, 175, 239);

/// Row `row` of a shell tab without its last column, the history
/// scrollbar's: what the shell itself shows there, trailing blanks trimmed.
fn shell_row(pty: &Pty, row: u16) -> String {
    let mut text = pty.row(row);
    if text.chars().count() == common::COLS as usize {
        text.pop();
    }
    text.trim_end().to_string()
}

/// A shell tab keeps its last column for the history scrollbar: the shell
/// gets one column less than the host. Its thumb sits at the bottom while
/// the live screen shows; a press on the bar's top row shows the oldest
/// history, and dragging to its bottom row comes back to the live screen.
#[test]
fn a_shell_tab_scrollbar_jumps_through_its_history() {
    let root = tempfile::tempdir().unwrap();
    let a = root.path().join("alpha-a");
    std::fs::create_dir(&a).unwrap();
    let state = root.path().join("state.json");
    let mut pty = Pty::spawn_answering(
        &[OsStr::new("--sessions"), a.as_os_str()],
        &[
            ("GAVIERO_INPUT_PROBE", OsStr::new("1")),
            ("GAVIERO_SESSION_HOST_STATE", state.as_os_str()),
            ("SHELL", OsStr::new("/bin/sh")),
            ("PS1", OsStr::new("$ ")),
        ],
        root.path(),
        Answers::Legacy,
    );
    pty.wait_for("the tab", |_, _| pty.row(0).contains("alpha-a"));
    pty.send("\x1bt");
    pty.wait_for("the shell tab", |_, _| pty.row(0).contains(">_"));

    // The shell's size: every row under the tab bar, one column short.
    let (rows, cols) = (common::ROWS - 1, common::COLS - 1);
    pty.send("stty size\r");
    pty.wait_for("the size", |_, _| (1..common::ROWS).any(|r| shell_row(&pty, r) == format!("{rows} {cols}")));

    pty.send("seq 1 200\r");
    let last = common::ROWS - 1;
    pty.wait_for("the output and its prompt", |_, _| {
        shell_row(&pty, last) == "$" && shell_row(&pty, last - 1) == "200"
    });
    let bar = common::COLS - 1;
    assert_eq!(pty.cell(last, bar).0, "█", "live screen: thumb at the bottom\n{}", pty.contents());
    assert_eq!(pty.cell(1, bar).0, "│", "\n{}", pty.contents());

    // Press on the bar's top row (SGR, 1-based): the oldest line, the
    // history mark beside it, the thumb at the top.
    pty.send(&format!("\x1b[<0;{};2M", common::COLS));
    pty.wait_for("the oldest history", |_, _| {
        let top = shell_row(&pty, 1);
        top.starts_with("$ stty size") && top.contains("↑")
    });
    assert_eq!(pty.cell(1, bar).0, "█", "\n{}", pty.contents());

    // Drag to the bar's bottom row and let go: the live screen again.
    pty.send(&format!("\x1b[<32;{};{}M", common::COLS, common::ROWS));
    pty.wait_for("the live screen", |s, _| !s.contains("↑") && shell_row(&pty, last - 1) == "200");
    pty.send(&format!("\x1b[<0;{};{}m", common::COLS, common::ROWS));
    assert_eq!(pty.cell(last, bar).0, "█", "\n{}", pty.contents());

    // A drag carried onto the tab bar shows the top and ends there when the
    // button comes up: the tab bar takes the next click (the gaviero tab).
    pty.send(&format!("\x1b[<0;{};{}M", common::COLS, common::ROWS));
    pty.send(&format!("\x1b[<32;{};1M", common::COLS));
    pty.wait_for("the oldest history again", |_, _| shell_row(&pty, 1).starts_with("$ stty size"));
    pty.send(&format!("\x1b[<0;{};1m", common::COLS));
    let tab_bar = pty.row(0);
    let tab_x = tab_bar[..tab_bar.find("alpha-a").unwrap()].chars().count() + 1;
    pty.send(&format!("\x1b[<0;{tab_x};1M\x1b[<0;{tab_x};1m"));
    pty.wait_for("the gaviero tab", |s, _| !s.contains("seq 1 200"));

    pty.send("\x11");
    let code = pty.wait_exit(Duration::from_secs(10));
    assert_eq!(code, Some(0), "screen:\n{}", pty.contents());
}

/// A shell at its prompt takes no mouse: dragging over its output selects
/// that text (drawn in the selection colours) and the release copies it.
/// `/bin/sh` is an unknown shell, so it runs without integration and
/// without the user's profile.
#[test]
fn dragging_over_a_shell_tab_selects_and_copies_its_text() {
    let root = tempfile::tempdir().unwrap();
    let a = root.path().join("alpha-a");
    std::fs::create_dir(&a).unwrap();
    let clip = root.path().join("clipboard.txt");
    let state = root.path().join("state.json");
    let mut pty = Pty::spawn_answering(
        &[OsStr::new("--sessions"), a.as_os_str()],
        &[
            ("GAVIERO_INPUT_PROBE", OsStr::new("1")),
            ("GAVIERO_SESSION_HOST_STATE", state.as_os_str()),
            ("GAVIERO_SESSION_HOST_CLIPBOARD", clip.as_os_str()),
            ("SHELL", OsStr::new("/bin/sh")),
            ("PS1", OsStr::new("$ ")),
        ],
        root.path(),
        Answers::Legacy,
    );
    pty.wait_for("the tab", |_, _| pty.row(0).contains("alpha-a"));

    // Alt+T: a shell tab; its command's output on a line of its own.
    pty.send("\x1bt");
    pty.wait_for("the shell tab", |_, _| pty.row(0).contains(">_"));
    pty.send("echo hello-select\r");
    let output_row = || (1..common::ROWS).find(|&r| shell_row(&pty, r) == "hello-select");
    pty.wait_for("the output", |_, _| output_row().is_some());
    let row = output_row().unwrap();

    // Press on its first cell, drag to just past its last, release (SGR,
    // 1-based): the twelve characters are copied.
    let y = row + 1;
    pty.send(&format!("\x1b[<0;1;{y}M\x1b[<32;13;{y}M"));
    pty.wait_for("the highlight", |_, _| {
        pty.cell(row, 0).1 == SELECTED && pty.cell(row, 11).1 == SELECTED && pty.cell(row, 12).1 != SELECTED
    });
    pty.send(&format!("\x1b[<0;13;{y}m"));
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while std::fs::read_to_string(&clip).unwrap_or_default() != "hello-select" {
        assert!(std::time::Instant::now() < deadline, "clipboard: {:?}", std::fs::read_to_string(&clip));
        std::thread::sleep(Duration::from_millis(50));
    }

    // Typing clears the highlight.
    pty.send("x");
    pty.wait_for("the highlight gone", |_, _| pty.cell(row, 0).1 != SELECTED);

    pty.send("\x11");
    let code = pty.wait_exit(Duration::from_secs(10));
    assert_eq!(code, Some(0), "screen:\n{}", pty.contents());
}

/// The pinned Overview tab is drawn first; Alt+Home shows it (keys there go
/// to the Overview, never to the tab) and Alt+Home again goes back.
#[test]
fn alt_home_shows_overview_and_returns() {
    let root = tempfile::tempdir().unwrap();
    let a = root.path().join("alpha-a");
    std::fs::create_dir(&a).unwrap();
    let state = root.path().join("state.json");
    let status = root.path().join("status");
    let runs = root.path().join("cli-runs");
    let mut pty = Pty::spawn_answering(
        &[OsStr::new("--sessions"), a.as_os_str()],
        &[
            ("GAVIERO_INPUT_PROBE", OsStr::new("1")),
            ("GAVIERO_SESSION_HOST_STATE", state.as_os_str()),
            ("GAVIERO_STATUS_DIR", status.as_os_str()),
            ("GAVIERO_CLI_RUNS_DIR", runs.as_os_str()),
        ],
        root.path(),
        Answers::Legacy,
    );
    pty.wait_for("the tabs", |_, _| {
        let bar = pty.row(0);
        bar.contains("Overview") && bar.contains("alpha-a") && bar.find("Overview") < bar.find("alpha-a")
    });

    // Alt+Home (xterm: ESC [ 1 ; 3 H): the Overview's board.
    pty.send("\x1b[1;3H");
    pty.wait_for("the board", |s, _| s.contains("PROJECTS"));
    // A plain key there is the Overview's, not the tab's.
    pty.send("z");
    // Alt+Home again: back to the tab, which never saw the key.
    pty.send("\x1b[1;3H");
    pty.wait_for("back on the tab", |s, _| !s.contains("PROJECTS"));
    assert!(!pty.contents().contains("KEY Char('z')"), "leaked:\n{}", pty.contents());
    pty.send("y");
    pty.wait_text("KEY Char('y')");

    pty.send("\x11");
    let code = pty.wait_exit(Duration::from_secs(10));
    assert_eq!(code, Some(0), "screen:\n{}", pty.contents());
}

#[test]
fn a_terminal_without_the_protocol_gets_no_flags() {
    let root = tempfile::tempdir().unwrap();
    let a = root.path().join("alpha-a");
    std::fs::create_dir(&a).unwrap();
    let mut pty = host(root.path(), &a, Answers::Legacy);
    assert_eq!(count(&pty.raw(), b"\x1b[?u"), 1, "the host asks");

    pty.send("\x1bx");
    pty.wait_text("KEY Char('x') KeyModifiers(ALT) Press");
    pty.send("\x11");
    let code = pty.wait_exit(Duration::from_secs(10));
    assert_eq!(code, Some(0), "screen:\n{}", pty.contents());
    let raw = pty.raw();
    assert_eq!(count(&raw, b"\x1b[>"), 0, "nothing pushed");
    assert_eq!(count(&raw, POP), 0, "nothing popped");
}

/// Ctrl+Alt+R opens the rename popup (in both legacy VT and kitty-protocol
/// terminals), Esc cancels without leaking keys, Enter locks the name so
/// another tab with the same folder name does not disturb it, and quitting
/// and reopening keeps the custom name.
#[test]
fn ctrl_alt_r_renames_a_tab_and_keeps_the_name_across_reopen() {
    let root = tempfile::tempdir().unwrap();
    let a = root.path().join("alpha-a");
    let clash = root.path().join("Backend");
    std::fs::create_dir(&a).unwrap();
    std::fs::create_dir(&clash).unwrap();
    let state = root.path().join("state.json");

    let mut pty = Pty::spawn_answering(
        &[OsStr::new("--sessions"), a.as_os_str()],
        &[
            ("GAVIERO_INPUT_PROBE", OsStr::new("1")),
            ("GAVIERO_SESSION_HOST_STATE", state.as_os_str()),
        ],
        root.path(),
        Answers::Legacy,
    );
    pty.wait_for("the tab", |_, _| pty.row(0).contains("alpha-a"));

    // Legacy VT Ctrl+Alt+R (ESC + 0x12): Esc cancels and leaks nothing.
    pty.send("\x1b\x12");
    pty.wait_text(" Rename tab ");
    pty.send("Discard");
    pty.send("\x1b");
    pty.wait_for("popup closed", |s, _| !s.contains(" Rename tab "));
    assert!(pty.row(0).contains("alpha-a"), "row 0: {}", pty.row(0));
    assert!(!pty.contents().contains("KEY"), "leaked to probe:\n{}", pty.contents());

    // Rename to "Backend" (initial label is pre-selected, so typing replaces it).
    pty.send("\x1b\x12");
    pty.wait_text(" Rename tab ");
    pty.send("Backend\r");
    pty.wait_for("renamed tab", |s, _| {
        !s.contains(" Rename tab ") && pty.row(0).contains("Backend") && !pty.row(0).contains("alpha-a")
    });
    assert!(!pty.contents().contains("KEY"), "leaked to probe:\n{}", pty.contents());

    // Opening a folder literally named "Backend" numbers the new tab, never the renamed one.
    pty.send("\x1bn");
    pty.wait_text(" New session ");
    pty.send(&clash.display().to_string());
    pty.send("\r");
    pty.wait_for("both tabs", |_, _| {
        let bar = pty.row(0);
        bar.contains(" x Backend ") && bar.contains("Backend (2)")
    });

    // Ctrl+Q quits and keeps both tabs plus the custom name.
    pty.send("\x11");
    assert_eq!(pty.wait_exit(Duration::from_secs(10)), Some(0));
    drop(pty);

    // Reopen under kitty protocol: "Backend" is restored and Ctrl+Alt+R (\x1b[114;7u) renames again.
    let mut pty = Pty::spawn_answering(
        &[OsStr::new("--sessions")],
        &[
            ("GAVIERO_INPUT_PROBE", OsStr::new("1")),
            ("GAVIERO_SESSION_HOST_STATE", state.as_os_str()),
        ],
        root.path(),
        Answers::Kitty,
    );
    pty.wait_for("reopened tabs", |_, _| {
        let bar = pty.row(0);
        bar.contains(" x Backend ") && bar.contains("Backend (2)")
    });

    // Switch back to the first tab ("Backend") and rename via kitty Ctrl+Alt+R.
    pty.send("\x1b[1;3D");
    pty.send("\x1b[114;7u");
    pty.wait_text(" Rename tab ");
    pty.send("Core\r");
    pty.wait_for("renamed via kitty", |s, _| {
        !s.contains(" Rename tab ") && pty.row(0).contains(" x Core ")
    });

    pty.send("\x1b[113;5u");
    assert_eq!(pty.wait_exit(Duration::from_secs(10)), Some(0));
}

/// A renamed shell tab never reverts when the shell changes folder (OSC 7)
/// and reopens with its custom name in the new folder.
#[test]
fn a_renamed_shell_tab_keeps_its_name_across_cd_and_reopen() {
    let root = tempfile::tempdir().unwrap();
    let a = root.path().join("alpha-a");
    let sub = a.join("sub-dir");
    std::fs::create_dir_all(&sub).unwrap();
    let state = root.path().join("state.json");
    let envs = [
        ("GAVIERO_INPUT_PROBE", OsStr::new("1")),
        ("GAVIERO_SESSION_HOST_STATE", state.as_os_str()),
        ("SHELL", OsStr::new("/bin/sh")),
        ("PS1", OsStr::new("$ ")),
    ];

    let mut pty = Pty::spawn_answering(
        &[OsStr::new("--sessions"), a.as_os_str()],
        &envs,
        root.path(),
        Answers::Legacy,
    );
    pty.wait_for("alpha tab", |_, _| pty.row(0).contains("alpha-a"));

    // Open a shell tab (Alt+T) and rename it to "Logs".
    pty.send("\x1bt");
    pty.wait_for("shell tab", |_, _| pty.row(0).contains(">_ alpha-a"));
    pty.send("\x1b\x12");
    pty.wait_text(" Rename tab ");
    pty.send("Logs\r");
    pty.wait_for("renamed shell tab", |s, _| {
        !s.contains(" Rename tab ") && pty.row(0).contains("Logs") && !pty.row(0).contains(">_")
    });

    // Change directory and report OSC 7 as shell integration does.
    pty.send("cd sub-dir && printf '\\033]7;file://localhost%s\\007done-cd\\n' \"$PWD\"\r");
    pty.wait_text("done-cd");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let text = std::fs::read_to_string(&state).unwrap_or_default();
        if text.contains("sub-dir") && text.contains("\"Logs\"") {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "state.json:\n{text}");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(pty.row(0).contains("Logs"), "row 0: {}", pty.row(0));
    assert!(!pty.row(0).contains("sub-dir"), "row 0: {}", pty.row(0));

    // Quit and reopen: shell tab reopens in sub-dir, still named "Logs".
    pty.send("\x11");
    assert_eq!(pty.wait_exit(Duration::from_secs(10)), Some(0));
    drop(pty);

    let mut pty = Pty::spawn_answering(&[OsStr::new("--sessions")], &envs, root.path(), Answers::Legacy);
    pty.wait_for("reopened renamed shell", |_, _| {
        let bar = pty.row(0);
        bar.contains("alpha-a") && bar.contains("Logs") && !bar.contains("sub-dir")
    });
    pty.send("\x11");
    assert_eq!(pty.wait_exit(Duration::from_secs(10)), Some(0));
}

/// A renamed SSH tab keeps its name when the remote reports its picked folder
/// (OSC 7), when the connection drops and reconnects, and across reopen.
#[test]
fn a_renamed_ssh_tab_keeps_its_name_across_osc7_and_reconnect() {
    let root = tempfile::tempdir().unwrap();
    let a = root.path().join("alpha-a");
    std::fs::create_dir(&a).unwrap();
    let state = root.path().join("state.json");
    let args_file = root.path().join("ssh-args.txt");
    let envs = [
        ("GAVIERO_INPUT_PROBE", OsStr::new("1")),
        ("GAVIERO_SESSION_HOST_STATE", state.as_os_str()),
        ("GAVIERO_SSH", OsStr::new(env!("CARGO_BIN_EXE_gaviero"))),
        ("GAVIERO_PROBE_ARGS", args_file.as_os_str()),
    ];

    let mut pty = Pty::spawn_answering(
        &[OsStr::new("--sessions"), a.as_os_str()],
        &envs,
        root.path(),
        Answers::Legacy,
    );
    pty.wait_for("alpha tab", |_, _| pty.row(0).contains("alpha-a"));

    // Alt+N -> Ctrl+T (SSH) -> "testhost" -> Enter.
    pty.send("\x1bn");
    pty.wait_text("Ctrl+T: switch");
    pty.send("\x14");
    pty.wait_text("host or host:/path");
    pty.send("testhost\r");
    pty.wait_for("SSH tab", |_, _| pty.row(0).contains("testhost:~"));

    // Rename SSH tab to "Prod" before remote picks its folder.
    pty.send("\x1b\x12");
    pty.wait_text(" Rename tab ");
    pty.send("Prod\r");
    pty.wait_for("renamed SSH tab", |s, _| {
        !s.contains(" Rename tab ") && pty.row(0).contains("Prod") && !pty.row(0).contains("testhost")
    });

    // Probe reports OSC 7 /srv/my proj (Ctrl+O): target updates, name stays "Prod".
    pty.send("\x0f");
    pty.wait_text("STATUS osc7");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let text = std::fs::read_to_string(&state).unwrap_or_default();
        if text.contains("ssh://testhost/srv/my proj") && text.contains("\"Prod\"") {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "state.json:\n{text}");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(pty.row(0).contains("Prod"), "row 0: {}", pty.row(0));
    assert!(!pty.row(0).contains("my proj"), "row 0: {}", pty.row(0));

    // Connection drops (Ctrl+K -> exit 255) and Enter reconnects: still "Prod".
    let _ = std::fs::remove_file(&args_file);
    pty.send("\x0b");
    pty.wait_text("Enter reconnect");
    assert!(pty.row(0).contains("Prod"), "row 0: {}", pty.row(0));
    pty.send("\r");
    pty.wait_for("reconnected", |s, _| !s.contains("Enter reconnect"));
    // Another OSC 7 after reconnect still leaves "Prod" untouched.
    pty.send("\x0f");
    pty.wait_text("STATUS osc7");
    assert!(pty.row(0).contains("Prod"), "row 0: {}", pty.row(0));
    assert!(!pty.row(0).contains("my proj"), "row 0: {}", pty.row(0));

    pty.send("\x11");
    assert_eq!(pty.wait_exit(Duration::from_secs(10)), Some(0));
}

/// A dropped SSH connection comes back by itself once the reconnect interval
/// is over (5 minutes; 1.5 s here, through `GAVIERO_SSH_RECONNECT_MS`), the
/// box counting down meanwhile, and a drop right after such a reconnect
/// schedules the next try.
#[test]
fn a_lost_ssh_connection_reconnects_by_itself() {
    let root = tempfile::tempdir().unwrap();
    let a = root.path().join("alpha-a");
    std::fs::create_dir(&a).unwrap();
    let state = root.path().join("state.json");
    let args_file = root.path().join("ssh-args.txt");
    let envs = [
        ("GAVIERO_INPUT_PROBE", OsStr::new("1")),
        ("GAVIERO_SESSION_HOST_STATE", state.as_os_str()),
        ("GAVIERO_SSH", OsStr::new(env!("CARGO_BIN_EXE_gaviero"))),
        ("GAVIERO_PROBE_ARGS", args_file.as_os_str()),
        ("GAVIERO_SSH_RECONNECT_MS", OsStr::new("1500")),
    ];

    let mut pty = Pty::spawn_answering(
        &[OsStr::new("--sessions"), a.as_os_str()],
        &envs,
        root.path(),
        Answers::Legacy,
    );
    pty.wait_for("alpha tab", |_, _| pty.row(0).contains("alpha-a"));

    // Alt+N -> Ctrl+T (SSH) -> "testhost:/srv/proj" -> Enter.
    pty.send("\x1bn");
    pty.wait_text("Ctrl+T: switch");
    pty.send("\x14");
    pty.wait_text("host or host:/path");
    pty.send("testhost:/srv/proj\r");
    pty.wait_for("SSH tab", |_, _| pty.row(0).contains("testhost:proj"));
    pty.wait_for("the fake ssh", |_, _| args_file.exists());

    // ssh exits with 255: the box says when the next try is.
    std::fs::remove_file(&args_file).unwrap();
    pty.send("\x0b");
    pty.wait_text("Next try in 0:0");
    let screen = pty.contents();
    assert!(screen.contains("Disconnected"), "screen:\n{screen}");
    assert!(screen.contains("Enter reconnect now"), "screen:\n{screen}");

    // No key: ssh starts again by itself and the box goes away.
    pty.wait_for("the automatic reconnect", |_, _| args_file.exists());
    pty.wait_for("the reconnected tab", |s, _| !s.contains("Disconnected"));
    assert!(pty.row(0).contains("testhost:proj"), "row 0: {}", pty.row(0));

    // Lost again right away: still unreachable, and it tries again.
    std::fs::remove_file(&args_file).unwrap();
    pty.send("\x0b");
    pty.wait_text("still unreachable, next try in");
    pty.wait_for("the second automatic reconnect", |_, _| args_file.exists());
    pty.wait_for("the reconnected tab", |s, _| !s.contains("Disconnected"));

    pty.send("\x11");
    assert_eq!(pty.wait_exit(Duration::from_secs(10)), Some(0));
}
