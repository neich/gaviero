//! What an SSH tab's remote gaviero does, run locally on Unix in a real
//! pseudo-terminal: `gaviero --pick` browses to a folder and opens it,
//! reports that folder to the session host with OSC 7, and a hang-up
//! (SIGHUP — the SSH connection or tab went away) still saves the session and
//! leaves no gaviero running.
#![cfg(unix)]

#[allow(dead_code)]
mod common;

use common::Pty;
use std::ffi::OsStr;
use std::path::Path;
use std::time::{Duration, Instant};

/// `file://` + the path with every byte outside `A-Z a-z 0-9 - . _ ~ /`
/// percent-encoded, as gaviero writes it (`session_host::osc7`).
fn file_url(path: &Path) -> String {
    let mut url = String::from("file://");
    for &b in path.to_str().unwrap().as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/') {
            url.push(b as char);
        } else {
            url.push_str(&format!("%{b:02X}"));
        }
    }
    url
}

#[test]
fn pick_reports_the_folder_and_hangup_saves() {
    let root = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(root.path()).unwrap();
    let dir = |name: &str| {
        let p = root.join(name);
        std::fs::create_dir_all(&p).unwrap();
        p
    };
    let (home, cache, data, config, groot) =
        (dir("home"), dir("cache"), dir("data"), dir("config"), dir("groot"));
    let project = home.join("proj a");
    std::fs::create_dir(&project).unwrap();

    let mut pty = Pty::spawn(
        &[OsStr::new("--pick"), home.as_os_str()],
        &[
            ("HOME", home.as_os_str()),
            ("XDG_CACHE_HOME", cache.as_os_str()),
            ("XDG_DATA_HOME", data.as_os_str()),
            ("XDG_CONFIG_HOME", config.as_os_str()),
            ("GAVIERO_ROOT", groot.as_os_str()),
            ("GAVIERO_SESSION_HOST", OsStr::new("1")),
        ],
        &home,
    );

    // 1. The folder browser comes first; type the folder and open it.
    pty.wait_text("New session");
    pty.send(&format!("{}/", project.display()));
    pty.wait_text("proj a/");
    pty.send("\r");

    // 2. The folder is new to gaviero: the first-run screen; editor only.
    pty.wait_text("Editor only");
    pty.send("\r");

    // 3. Under a session host it reports its status and the opened folder.
    let want = file_url(&project);
    pty.wait_for("status title and folder report", |_, title| {
        title.is_some_and(|t| t.starts_with("gaviero-session:"))
            && pty.osc7().as_deref() == Some(want.as_str())
    });

    // 4. The terminal hangs up: gaviero saves its session and exits.
    let pid = pty.pid().expect("gaviero's pid");
    let status = std::process::Command::new("kill")
        .args(["-HUP", &pid.to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    let code = pty.wait_exit(Duration::from_secs(10));
    assert!(code.is_some(), "gaviero kept running after SIGHUP");
    let log = std::fs::read_to_string(cache.join("gaviero").join("gaviero.log")).unwrap();
    assert!(
        log.contains("exit: session state saved"),
        "the session was not saved on hang-up; log tail:\n{}",
        log.lines().rev().take(20).collect::<Vec<_>>().join("\n")
    );
}

/// A gaviero on a pseudo-terminal this test can really take away, the way
/// `sshd` does when its connection ends. ([`Pty`] cannot: its reader thread
/// keeps the terminal open.)
struct RemoteSide {
    /// The terminal `sshd` holds; its only copy, so dropping it hangs up.
    master: std::fs::File,
    child: std::process::Child,
    output: Vec<u8>,
    root: tempfile::TempDir,
    project: std::path::PathBuf,
}

impl RemoteSide {
    /// Start gaviero, supervised as on a real remote, with SIGHUP ignored
    /// (`ignore_hangup`) or not, and choose "Editor only".
    fn start(ignore_hangup: bool) -> RemoteSide {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::unix::process::CommandExt;

        let root = tempfile::tempdir().unwrap();
        let project = std::fs::canonicalize(root.path()).unwrap().join("project");
        std::fs::create_dir(&project).unwrap();

        let (mut master, mut slave) = (-1, -1);
        let mut size = libc::winsize { ws_row: 30, ws_col: 100, ws_xpixel: 0, ws_ypixel: 0 };
        // SAFETY: both descriptors are new and owned here from now on.
        let (master, slave) = unsafe {
            let made = libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &raw mut size,
            );
            assert_eq!(made, 0, "openpty");
            libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(master, libc::F_SETFL, libc::O_NONBLOCK);
            libc::fcntl(slave, libc::F_SETFD, libc::FD_CLOEXEC);
            (std::fs::File::from_raw_fd(master), OwnedFd::from_raw_fd(slave))
        };

        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_gaviero"));
        cmd.arg(&project).current_dir(&project);
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("GAVIERO") {
                cmd.env_remove(key);
            }
        }
        for key in [
            "HOME",
            "XDG_CACHE_HOME",
            "XDG_DATA_HOME",
            "XDG_CONFIG_HOME",
            "GAVIERO_ROOT",
            "GAVIERO_STATUS_DIR",
            "GAVIERO_CLI_RUNS_DIR",
            "GAVIERO_OVERVIEW_DIR",
            "GAVIERO_CLAIMS_DIR",
            "GAVIERO_LOG_DIR",
        ] {
            let dir = root.path().join(key.to_lowercase());
            std::fs::create_dir(&dir).unwrap();
            cmd.env(key, dir);
        }
        cmd.env("GAVIERO_SESSION_HOST", "1").env("TERM", "xterm-256color");
        cmd.stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(slave.try_clone().unwrap());
        let tty = slave.as_raw_fd();
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            cmd.pre_exec(move || {
                // A session of its own on that terminal, as under sshd.
                if libc::setsid() < 0 || libc::ioctl(tty, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if ignore_hangup {
                    libc::signal(libc::SIGHUP, libc::SIG_IGN);
                }
                Ok(())
            });
        }
        let child = cmd.spawn().unwrap();
        drop(slave);

        let mut side = RemoteSide { master, child, output: Vec::new(), root, project };
        side.wait_output("ditor only");
        std::io::Write::write_all(&mut side.master, b"\r").unwrap();
        // Written right before the event loop starts.
        side.wait_output("gaviero-session:");
        side
    }

    /// Take in what gaviero wrote since the last call.
    fn read(&mut self) {
        let mut buf = [0u8; 65536];
        while let Ok(n @ 1..) = std::io::Read::read(&mut self.master, &mut buf) {
            self.output.extend_from_slice(&buf[..n]);
        }
    }

    fn wait_output(&mut self, needle: &str) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while common::count(&self.output, needle.as_bytes()) == 0 {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {needle}:\n{}",
                String::from_utf8_lossy(&self.output)
            );
            self.read();
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The gaviero processes still running on this test's project: the
    /// supervisor and the TUI.
    fn running(&mut self) -> Vec<String> {
        let _ = self.child.try_wait();
        let ps = std::process::Command::new("ps")
            .args(["-A", "-ww", "-o", "pid=,stat=,args="])
            .output()
            .unwrap();
        let project = self.project.to_str().unwrap();
        String::from_utf8_lossy(&ps.stdout)
            .lines()
            .filter(|l| l.trim_end().ends_with(project))
            .map(str::to_string)
            .collect()
    }

    /// The connection ends: every gaviero must go, with its session saved.
    fn hang_up_and_check(mut self) {
        assert_eq!(self.running().len(), 2, "supervisor and TUI: {:?}", self.running());
        // Take the terminal away: `/dev/null` in place of its only holder.
        self.master = std::fs::File::open("/dev/null").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self.running().is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        let left = self.running();
        let log = self.root.path().join("gaviero_log_dir").join("gaviero.log");
        let log = std::fs::read_to_string(log).unwrap();
        assert!(left.is_empty(), "still running after the terminal went away: {left:#?}");
        assert!(log.contains("exit: session state saved"), "the session was not saved");
    }
}

impl Drop for RemoteSide {
    /// A failed test must not leave what it caught running.
    fn drop(&mut self) {
        for line in self.running() {
            if let Some(pid) = line.split_whitespace().next() {
                let _ = std::process::Command::new("kill").args(["-9", pid]).status();
            }
        }
        let _ = self.child.wait();
    }
}

/// Sending SIGHUP is not enough to test this: crossterm's reader gets stuck
/// only when the terminal itself is gone.
#[test]
fn no_gaviero_outlives_its_terminal() {
    RemoteSide::start(false).hang_up_and_check();
}

/// The same when a parent left SIGHUP ignored.
#[test]
fn no_gaviero_outlives_its_terminal_with_sighup_ignored() {
    RemoteSide::start(true).hang_up_and_check();
}

/// `sshd` checks whether a silent client is still there (its
/// `ClientAliveInterval`) only while there is no output to send: a gaviero
/// that writes every few seconds would never be ended when the network goes.
#[test]
fn an_idle_gaviero_leaves_its_terminal_quiet() {
    let mut side = RemoteSide::start(false);
    std::thread::sleep(Duration::from_secs(3));
    side.read();
    let seen = side.output.len();
    std::thread::sleep(Duration::from_secs(5));
    side.read();
    let wrote = String::from_utf8_lossy(&side.output[seen..]);
    assert!(wrote.is_empty(), "written while idle: {wrote:?}");
}
