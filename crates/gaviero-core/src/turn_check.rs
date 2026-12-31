//! A check after a chat turn: one command the user sets
//! (`turnReview.checkCommand`), run on the files the turn left behind.
//!
//! The command is the user's own. It runs with the user's rights, outside
//! any agent sandbox, in a session of its own without a terminal: it cannot
//! ask a question or draw over the TUI, and everything it started is killed
//! when it takes too long or nobody waits for it any more.

#[cfg(unix)]
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio_util::sync::CancellationToken;

use crate::workspace::{Workspace, settings};

/// `turnReview.checkTimeoutSecs` when it is not set or not a positive number.
pub const DEFAULT_TIMEOUT_SECS: u64 = 300;

/// How much of the output's end is kept: test runners and compilers name what
/// failed last.
pub const MAX_OUTPUT_BYTES: usize = 8 * 1024;

/// How long to wait for the rest of the output once the command has ended: a
/// process it left behind may hold the pipe open for ever.
const OUTPUT_GRACE: Duration = Duration::from_secs(1);

/// What to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckSpec {
    pub command: String,
    pub root: PathBuf,
    pub timeout: Duration,
}

impl CheckSpec {
    /// The check set for `root`, or `None` when there is none (the default).
    pub fn from_settings(workspace: &Workspace, root: &Path) -> Option<Self> {
        let command = workspace
            .resolve_setting(settings::TURN_REVIEW_CHECK_COMMAND, Some(root))
            .as_str()?
            .trim()
            .to_string();
        if command.is_empty() {
            return None;
        }
        let secs = workspace
            .resolve_setting(settings::TURN_REVIEW_CHECK_TIMEOUT_SECS, Some(root))
            .as_u64()
            .filter(|secs| *secs > 0)
            .unwrap_or(DEFAULT_TIMEOUT_SECS);
        Some(Self {
            command,
            root: root.to_path_buf(),
            timeout: Duration::from_secs(secs),
        })
    }
}

/// How a check ended. Saved with the turn's pending review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckResult {
    pub command: String,
    pub passed: bool,
    /// `exit status: 1`, `timed out after 300 s`, `could not start: …`.
    pub status: String,
    /// The end of stdout and stderr together, secrets redacted.
    pub output: String,
    pub duration_ms: u64,
}

/// Run `spec` to its end. `None` when `cancel` fired first; then, after a
/// timeout, and when the returned future is dropped, every process the
/// command started is killed (Unix; elsewhere only the shell is).
pub async fn run_check(spec: &CheckSpec, cancel: &CancellationToken) -> Option<CheckResult> {
    let started = Instant::now();
    let output = Arc::new(Mutex::new(OutputEnd::default()));
    let result = |passed: bool, status: String| {
        let text = output.lock().unwrap_or_else(|e| e.into_inner()).text();
        CheckResult {
            command: spec.command.clone(),
            passed,
            status,
            output: crate::secret_scan::redact(&text).0,
            duration_ms: started.elapsed().as_millis() as u64,
        }
    };

    let mut cmd = crate::util::spawn::shell_command_lenient(&spec.command);
    cmd.current_dir(&spec.root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    own_session(&mut cmd);
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => return Some(result(false, format!("could not start: {e}"))),
    };
    // Declared after `child`, so on every early way out it goes first, while
    // the shell's id still names the group.
    let group = Group::of(&child);
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let ended = {
        let read = async {
            tokio::join!(read_into(stdout, &output), read_into(stderr, &output));
        };
        let run = async {
            tokio::pin!(read);
            tokio::select! {
                status = child.wait() => {
                    let _ = tokio::time::timeout(OUTPUT_GRACE, &mut read).await;
                    status
                }
                () = &mut read => child.wait().await,
            }
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => return None,
            status = run => Some(status),
            () = tokio::time::sleep(spec.timeout) => None,
        }
    };
    Some(match ended {
        Some(status) => {
            group.ended();
            match status {
                Ok(status) => result(status.success(), status.to_string()),
                Err(e) => result(false, format!("could not wait for it: {e}")),
            }
        }
        None => {
            drop(group);
            let _ = child.wait().await;
            result(false, format!("timed out after {} s", spec.timeout.as_secs_f32()))
        }
    })
}

/// Give the command a session of its own: no terminal to prompt on or write
/// to, and a process group that can be killed as a whole.
#[cfg(unix)]
pub(crate) fn own_session(cmd: &mut tokio::process::Command) {
    // SAFETY: `setsid` is async-signal-safe and touches no memory.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(not(unix))]
pub(crate) fn own_session(_cmd: &mut tokio::process::Command) {}

/// The process group of a command started with [`own_session`], killed when
/// dropped, and when this process exits: a Ctrl+C in the terminal does not
/// reach a session of its own, and `exit` drops nothing. Only a signal that
/// ends this process at once leaves the group behind.
pub(crate) struct Group(Option<u32>);

impl Group {
    /// The group that `shell` leads.
    pub(crate) fn of(shell: &tokio::process::Child) -> Self {
        let id = shell.id();
        #[cfg(unix)]
        if let Some(id) = id {
            static AT_EXIT: std::sync::Once = std::sync::Once::new();
            // SAFETY: the handler takes a lock and makes system calls.
            AT_EXIT.call_once(|| unsafe {
                libc::atexit(end_groups);
            });
            match groups().as_mut() {
                Some(groups) => {
                    groups.insert(id);
                }
                None => kill_group(id),
            }
        }
        Self(id)
    }

    /// Leave the group alone: its shell has been waited for, so the id may be
    /// used again.
    pub(crate) fn ended(mut self) {
        self.forget();
    }

    fn forget(&mut self) -> Option<u32> {
        let id = self.0.take()?;
        #[cfg(unix)]
        if let Some(groups) = groups().as_mut() {
            groups.remove(&id);
        }
        Some(id)
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        if let Some(id) = self.forget() {
            kill_group(id);
        }
    }
}

/// The groups that still run, `None` once this process exits.
#[cfg(unix)]
fn groups() -> std::sync::MutexGuard<'static, Option<BTreeSet<u32>>> {
    static GROUPS: Mutex<Option<BTreeSet<u32>>> = Mutex::new(Some(BTreeSet::new()));
    GROUPS.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(unix)]
extern "C" fn end_groups() {
    for id in groups().take().into_iter().flatten() {
        kill_group(id);
    }
}

#[cfg(unix)]
fn kill_group(id: u32) {
    // SAFETY: a plain system call; the group exists as long as its leader has
    // not been waited for, which the owner of the `Group` guarantees.
    unsafe {
        libc::killpg(id as libc::pid_t, libc::SIGKILL);
    }
}

#[cfg(not(unix))]
fn kill_group(_id: u32) {}

async fn read_into(stream: Option<impl AsyncRead + Unpin>, output: &Mutex<OutputEnd>) {
    let Some(mut stream) = stream else {
        return;
    };
    let mut chunk = [0u8; 4096];
    while let Ok(n) = stream.read(&mut chunk).await {
        if n == 0 {
            return;
        }
        output
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(&chunk[..n]);
    }
}

/// The end of a stream of any length.
#[derive(Default)]
struct OutputEnd {
    bytes: Vec<u8>,
    cut: bool,
}

impl OutputEnd {
    fn push(&mut self, chunk: &[u8]) {
        self.bytes.extend_from_slice(chunk);
        if self.bytes.len() > 4 * MAX_OUTPUT_BYTES {
            self.bytes.drain(..self.bytes.len() - 2 * MAX_OUTPUT_BYTES);
            self.cut = true;
        }
    }

    /// At most [`MAX_OUTPUT_BYTES`] of the end, from the start of a line where
    /// there is one, saying so when something was left out.
    fn text(&self) -> String {
        let all = String::from_utf8_lossy(&self.bytes);
        let from = all.ceil_char_boundary(all.len().saturating_sub(MAX_OUTPUT_BYTES));
        if from == 0 && !self.cut {
            return all.into_owned();
        }
        let end = &all[from..];
        let end = match end.split_once('\n') {
            Some((_, whole_lines)) if !whole_lines.trim().is_empty() => whole_lines,
            _ => end,
        };
        format!("… (only the end of the output)\n{end}")
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn spec(root: &Path, command: &str, timeout_ms: u64) -> CheckSpec {
        CheckSpec {
            command: command.into(),
            root: root.to_path_buf(),
            timeout: Duration::from_millis(timeout_ms),
        }
    }

    async fn run(root: &Path, command: &str) -> CheckResult {
        run_check(&spec(root, command, 20_000), &CancellationToken::new())
            .await
            .expect("not cancelled")
    }

    /// Starts a second process, writes its id to `pid` and waits for it.
    const WITH_CHILD: &str = "echo started; sleep 60 & echo $! > pid.tmp; mv pid.tmp pid; wait";

    async fn child_pid(root: &Path) -> i32 {
        for _ in 0..500 {
            if let Ok(text) = std::fs::read_to_string(root.join("pid")) {
                return text.trim().parse().unwrap();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the command never started its child");
    }

    /// Whether process `pid` still runs (a killed one may stay a zombie for a
    /// moment: its new parent collects it).
    fn runs(pid: i32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .is_ok_and(|stat| !stat.contains(") Z "))
    }

    async fn assert_gone(pid: i32) {
        for _ in 0..500 {
            if !runs(pid) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("process {pid} is still running");
    }

    #[tokio::test]
    async fn a_passing_check_reports_its_output_and_runs_in_its_folder() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("here.txt"), "").unwrap();
        // `cat` ends at once: there is nothing to read from.
        let r = run(dir.path(), "cat; ls; echo problem >&2").await;
        assert!(r.passed, "{r:?}");
        assert_eq!(r.status, "exit status: 0");
        assert!(r.output.contains("here.txt") && r.output.contains("problem"), "{r:?}");
        assert_eq!(r.command, "cat; ls; echo problem >&2");
    }

    #[tokio::test]
    async fn a_failing_check_reports_its_status() {
        let dir = tempfile::tempdir().unwrap();
        let r = run(dir.path(), "echo broken; exit 3").await;
        assert!(!r.passed);
        assert_eq!((r.status.as_str(), r.output.as_str()), ("exit status: 3", "broken\n"));
    }

    #[tokio::test]
    async fn a_check_that_cannot_start_fails() {
        let dir = tempfile::tempdir().unwrap();
        let r = run(&dir.path().join("gone"), "true").await;
        assert!(!r.passed);
        assert!(r.status.starts_with("could not start: "), "{r:?}");
    }

    #[tokio::test]
    async fn a_timeout_fails_the_check_and_kills_what_it_started() {
        let dir = tempfile::tempdir().unwrap();
        let r = run_check(&spec(dir.path(), WITH_CHILD, 1_000), &CancellationToken::new())
            .await
            .unwrap();
        assert!(!r.passed);
        assert_eq!((r.status.as_str(), r.output.as_str()), ("timed out after 1 s", "started\n"));
        assert_gone(child_pid(dir.path()).await).await;
    }

    #[tokio::test]
    async fn a_cancelled_check_has_no_result_and_leaves_nothing_running() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let spec = spec(dir.path(), WITH_CHILD, 60_000);
        let (result, pid) = tokio::join!(run_check(&spec, &cancel), async {
            let pid = child_pid(dir.path()).await;
            cancel.cancel();
            pid
        });
        assert_eq!(result, None);
        assert_gone(pid).await;
    }

    /// Quitting drops the task that waits for the check.
    #[tokio::test]
    async fn a_dropped_check_leaves_nothing_running() {
        let dir = tempfile::tempdir().unwrap();
        let spec = spec(dir.path(), WITH_CHILD, 60_000);
        let task = tokio::spawn(async move { run_check(&spec, &CancellationToken::new()).await });
        let pid = child_pid(dir.path()).await;
        assert!(runs(pid));
        task.abort();
        assert_gone(pid).await;
    }

    #[tokio::test]
    async fn a_process_left_behind_does_not_hold_the_result() {
        let dir = tempfile::tempdir().unwrap();
        let started = Instant::now();
        let r = run(dir.path(), "echo done; sleep 15 & echo $! > pid; exit 0").await;
        assert!(r.passed);
        assert_eq!(r.output, "done\n");
        assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
        let pid = child_pid(dir.path()).await;
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }

    #[tokio::test]
    async fn a_long_output_keeps_its_end() {
        let dir = tempfile::tempdir().unwrap();
        let r = run(dir.path(), "seq 1 30000 | sed 's/$/ é/'; exit 1").await;
        assert!(r.output.starts_with("… (only the end of the output)\n"), "{}", &r.output[..60]);
        assert!(r.output.ends_with("\n29999 é\n30000 é\n"));
        assert!(r.output.len() <= MAX_OUTPUT_BYTES + 64, "{}", r.output.len());
        // Whole lines only.
        let first = r.output.lines().nth(1).unwrap();
        let number: u32 = first.strip_suffix(" é").unwrap().parse().unwrap();
        assert!(number > 20_000, "{first}");
    }

    #[test]
    fn one_endless_line_is_cut_at_a_character() {
        let mut end = OutputEnd::default();
        end.push("é".repeat(MAX_OUTPUT_BYTES).as_bytes());
        let text = end.text();
        assert!(text.len() <= MAX_OUTPUT_BYTES + 64);
        assert!(text.ends_with('é') && !text.contains('\u{fffd}'), "{}", &text[..60]);
    }

    #[test]
    fn there_is_no_check_until_the_user_sets_one() {
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join(".gaviero/settings.json");
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        let read = |body: &str| {
            std::fs::write(&settings, body).unwrap();
            let ws = Workspace::single_folder(dir.path().to_path_buf());
            CheckSpec::from_settings(&ws, dir.path())
        };
        assert_eq!(read("{}"), None);
        assert_eq!(read(r#"{"turnReview":{"checkCommand":"  "}}"#), None);
        assert_eq!(
            read(r#"{"turnReview":{"checkCommand":"cargo test","checkTimeoutSecs":20}}"#),
            Some(spec(dir.path(), "cargo test", 20_000))
        );
        for bad in ["0", "-5", "\"soon\""] {
            let body =
                format!(r#"{{"turnReview":{{"checkCommand":"make","checkTimeoutSecs":{bad}}}}}"#);
            let secs = read(&body).unwrap().timeout.as_secs();
            assert_eq!(secs, DEFAULT_TIMEOUT_SECS, "{bad}");
        }
    }
}
