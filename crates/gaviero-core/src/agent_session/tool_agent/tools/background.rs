//! Commands that run on while the model does something else: what `Bash` with
//! `run_in_background` starts, and `BashOutput` and `KillShell`, which are
//! offered together with it.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Child;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::bash::{start_shell, truncate_output};
use super::{Tool, ToolCtx, ToolOutcome};
use crate::turn_check::Group;
use crate::write_claims::ClaimWriter;

/// How many commands may run at the same time.
const MAX_RUNNING: usize = 8;

/// How much output of a command waits to be read.
const MAX_UNREAD: usize = 1024 * 1024;

/// The longest that one `BashOutput` waits, in seconds.
const MAX_WAIT_SECS: f64 = 600.0;

/// How often a command is asked whether it has ended.
const ASK_EVERY: Duration = Duration::from_millis(20);

/// How long to wait for the rest of the output once the shell has ended: a
/// process it left behind may hold the pipe open.
const OUTPUT_GRACE: Duration = Duration::from_secs(1);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// The background commands of one turn. The turn ends them with
/// [`Self::stop_all`]; dropping this ends them too, for a turn that is dropped
/// half-way. Outside Unix, where there are no process groups, only the shells
/// end.
#[derive(Default)]
pub struct BackgroundCommands {
    commands: Mutex<Vec<Arc<BackgroundCommand>>>,
}

impl BackgroundCommands {
    /// Start `command` and return its id.
    pub(super) fn start(
        &self,
        command: &str,
        workspace_root: &Path,
        temp_env: &[(&'static str, PathBuf)],
        claims: Option<&ClaimWriter>,
    ) -> Result<String, String> {
        let running = lock(&self.commands).iter().filter(|c| c.state() == State::Running).count();
        if running >= MAX_RUNNING {
            return Err(format!(
                "{running} commands run in the background already, and more are not allowed. \
                 Wait for one with BashOutput or stop one with KillShell"
            ));
        }
        let mut shell = start_shell(command, workspace_root, temp_env, claims)?;
        let unread = Arc::new(Mutex::new(Unread::default()));
        let reader = tokio::spawn({
            let (stdout, stderr) = (shell.stdout.take(), shell.stderr.take());
            let unread = unread.clone();
            async move {
                tokio::join!(read_into(stdout, &unread), read_into(stderr, &unread));
            }
        });
        let mut commands = lock(&self.commands);
        let started = Arc::new(BackgroundCommand {
            id: format!("bash_{}", commands.len() + 1),
            command: command.to_string(),
            shell: Mutex::new(Some((Group::of(&shell), shell))),
            unread,
            state: watch::Sender::new(State::Running),
        });
        tokio::spawn(note_the_end(Arc::downgrade(&started), reader));
        let id = started.id.clone();
        commands.push(started);
        Ok(id)
    }

    /// The command that the argument `bash_id` names.
    fn named_in(&self, args: &Value) -> Result<Arc<BackgroundCommand>, String> {
        let Some(id) = args.get("bash_id").and_then(|v| v.as_str()) else {
            return Err("missing required argument 'bash_id'".into());
        };
        let commands = lock(&self.commands);
        commands.iter().find(|c| c.id == id).cloned().ok_or_else(|| {
            let ids: Vec<&str> = commands.iter().map(|c| c.id.as_str()).collect();
            match ids.as_slice() {
                [] => format!("there is no command '{id}': none was started in this turn"),
                ids => format!("there is no command '{id}', only {}", ids.join(", ")),
            }
        })
    }

    /// End every command and what the ended ones left behind, and wait until
    /// none of it writes any more. Returns the commands that still ran.
    pub(crate) async fn stop_all(&self) -> Vec<String> {
        let commands = std::mem::take(&mut *lock(&self.commands));
        // All of them first: this may be dropped while it waits.
        let killed: Vec<_> =
            commands.iter().filter_map(|c| Some((c.command.clone(), c.kill()?))).collect();
        let mut stopped = Vec::new();
        for (command, (shell, was_running)) in killed {
            wait_until_gone(shell).await;
            if was_running {
                stopped.push(command);
            }
        }
        stopped
    }
}

impl Drop for BackgroundCommands {
    fn drop(&mut self) {
        for command in lock(&self.commands).iter() {
            // Dropping the shell leaves it to tokio to collect it.
            command.kill();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Running,
    /// With its exit code, -1 when a signal ended it.
    Ended(i32),
    /// By `KillShell`.
    Stopped,
}

struct BackgroundCommand {
    /// What the model calls it.
    id: String,
    command: String,
    /// `None` once it was killed. Until then the shell is not waited for, also
    /// when it has ended: its id names the group of everything it started, and
    /// would be free for another process.
    shell: Mutex<Option<(Group, Child)>>,
    unread: Arc<Mutex<Unread>>,
    state: watch::Sender<State>,
}

impl BackgroundCommand {
    fn state(&self) -> State {
        *self.state.borrow()
    }

    fn set_state(&self, new: State) {
        self.state.send_if_modified(|state| {
            let running = *state == State::Running;
            if running {
                *state = new;
            }
            running
        });
    }

    /// End everything the command started. Returns the shell, which still has
    /// to be waited for, and whether it ran until now.
    fn kill(&self) -> Option<(Child, bool)> {
        let (group, mut shell) = lock(&self.shell).take()?;
        let ended = exit_code(&mut shell);
        drop(group);
        let _ = shell.start_kill();
        self.set_state(ended.map_or(State::Stopped, State::Ended));
        Some((shell, ended.is_none()))
    }

    /// What it wrote since the last time, after a line that says how it is.
    fn report(&self, output_cap: usize) -> String {
        // In this order: at the end all output is there.
        let state = self.state();
        let output = lock(&self.unread).take(state == State::Running);
        let state = match state {
            State::Running => "running".to_string(),
            State::Ended(code) => format!("exit code: {code}"),
            State::Stopped => "stopped".to_string(),
        };
        if output.is_empty() {
            return format!("{state}\n(no new output)");
        }
        format!("{state}\n{}", truncate_output(&output, output_cap))
    }
}

/// Waits until the shell has ended by itself, then for its last output.
async fn note_the_end(command: Weak<BackgroundCommand>, mut reader: JoinHandle<()>) {
    let code = loop {
        tokio::time::sleep(ASK_EVERY).await;
        let Some(command) = command.upgrade() else {
            return;
        };
        let mut shell = lock(&command.shell);
        match shell.as_mut().map(|(_, shell)| exit_code(shell)) {
            // It was killed.
            None => return,
            Some(Some(code)) => break code,
            Some(None) => {}
        }
    };
    let _ = tokio::time::timeout(OUTPUT_GRACE, &mut reader).await;
    if let Some(command) = command.upgrade() {
        command.set_state(State::Ended(code));
    }
}

/// The exit code of a shell that has ended, which is not waited for by asking.
#[cfg(unix)]
fn exit_code(shell: &mut Child) -> Option<i32> {
    let id = shell.id()?;
    // SAFETY: the call fills in `info`, which is plain data, and its fields
    // are read only for a child that has ended.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let how = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
        if libc::waitid(libc::P_PID, id, &mut info, how) != 0 {
            return Some(-1);
        }
        match info.si_pid() {
            0 => None,
            _ if info.si_code == libc::CLD_EXITED => Some(info.si_status()),
            _ => Some(-1),
        }
    }
}

#[cfg(not(unix))]
fn exit_code(shell: &mut Child) -> Option<i32> {
    match shell.try_wait() {
        Ok(None) => None,
        Ok(Some(status)) => Some(status.code().unwrap_or(-1)),
        Err(_) => Some(-1),
    }
}

/// Wait for a killed shell and for everything of its group: a process can
/// still finish the write it was in.
async fn wait_until_gone(mut shell: Child) {
    let group = shell.id();
    let _ = shell.wait().await;
    #[cfg(unix)]
    if let Some(group) = group {
        // Not for ever: a process that nobody collects stays in its group.
        for _ in 0..100 {
            // SAFETY: a plain system call; signal 0 only asks for the group.
            if unsafe { libc::killpg(group as libc::pid_t, 0) } != 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    #[cfg(not(unix))]
    let _ = group;
}

/// The output that `BashOutput` has not returned yet, stdout and stderr as
/// they came.
#[derive(Default)]
struct Unread {
    bytes: VecDeque<u8>,
    /// How much was dropped at the start.
    dropped: usize,
}

impl Unread {
    fn push(&mut self, chunk: &[u8]) {
        self.bytes.extend(chunk);
        let over = self.bytes.len().saturating_sub(MAX_UNREAD);
        self.bytes.drain(..over);
        self.dropped += over;
    }

    /// All of it. With `more` to come, a character that is not complete yet
    /// is left for the next time.
    fn take(&mut self, more: bool) -> String {
        let mut bytes = Vec::from(std::mem::take(&mut self.bytes));
        if more {
            self.bytes = bytes.split_off(complete_chars(&bytes)).into();
        }
        let text = String::from_utf8_lossy(&bytes);
        match std::mem::take(&mut self.dropped) {
            0 => text.into_owned(),
            dropped => format!("[the first {dropped} bytes were dropped]\n{text}"),
        }
    }
}

/// The length of `bytes` without a character at the end whose last bytes are
/// missing.
fn complete_chars(bytes: &[u8]) -> usize {
    let len = bytes.len();
    for back in 1..=len.min(3) {
        let size = match bytes[len - back] {
            0x00..=0x7F => return len,
            0x80..=0xBF => continue,
            0xC0..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xFF => 4,
        };
        return if size > back { len - back } else { len };
    }
    len
}

async fn read_into(stream: Option<impl AsyncRead + Unpin>, unread: &Mutex<Unread>) {
    let Some(mut stream) = stream else {
        return;
    };
    let mut chunk = [0u8; 8192];
    while let Ok(n @ 1..) = stream.read(&mut chunk).await {
        lock(unread).push(&chunk[..n]);
    }
}

/// `BashOutput`: what a background command wrote, and whether it still runs.
pub struct BashOutputTool;

#[async_trait::async_trait]
impl Tool for BashOutputTool {
    fn name(&self) -> &str {
        "BashOutput"
    }

    fn schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "BashOutput",
                "description": "What a command started with Bash and run_in_background wrote since the last call, and whether it still runs or its exit code. With wait_secs the call returns when the command ends or the time is over: use that instead of calling again and again.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "bash_id": { "type": "string", "description": "The id that Bash returned." },
                        "wait_secs": { "type": "integer", "description": "How long to wait for the end of the command, 0 (the default) to 600 seconds." }
                    },
                    "required": ["bash_id"]
                }
            }
        })
    }

    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOutcome {
        let wait = match args.get("wait_secs") {
            None | Some(Value::Null) => 0.0,
            Some(secs) => match secs.as_f64().filter(|secs| *secs >= 0.0) {
                Some(secs) => secs.min(MAX_WAIT_SECS),
                None => {
                    return ToolOutcome::error(format!(
                        "'wait_secs' is a number of seconds, not {secs}"
                    ));
                }
            },
        };
        let command = match ctx.background.named_in(&args) {
            Ok(command) => command,
            Err(e) => return ToolOutcome::error(e),
        };
        let mut state = command.state.subscribe();
        let ended = state.wait_for(|state| *state != State::Running);
        let _ = tokio::time::timeout(Duration::from_secs_f64(wait), ended).await;
        ToolOutcome::ok(command.report(ctx.policy.output_cap))
    }
}

/// `KillShell`: ends a background command.
pub struct KillShellTool;

#[async_trait::async_trait]
impl Tool for KillShellTool {
    fn name(&self) -> &str {
        "KillShell"
    }

    fn schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "KillShell",
                "description": "Stop a command that Bash started with run_in_background, and everything it started.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "bash_id": { "type": "string", "description": "The id that Bash returned." }
                    },
                    "required": ["bash_id"]
                }
            }
        })
    }

    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOutcome {
        let command = match ctx.background.named_in(&args) {
            Ok(command) => command,
            Err(e) => return ToolOutcome::error(e),
        };
        let id = &command.id;
        if let Some((shell, was_running)) = command.kill() {
            wait_until_gone(shell).await;
            if was_running {
                return ToolOutcome::ok(format!("{id} was stopped"));
            }
        }
        ToolOutcome::ok(match command.state() {
            State::Ended(code) => format!("{id} had already ended (exit code: {code})"),
            _ => format!("{id} had already been stopped"),
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::bash::BashTool;
    use super::*;
    use crate::agent_session::tool_agent::policy::ToolPolicy;

    fn ctx(root: &Path) -> ToolCtx {
        ToolCtx {
            workspace_root: root.to_path_buf(),
            additional_roots: vec![],
            scope: Default::default(),
            snapshot: None,
            policy: ToolPolicy::default(),
            auto_approve: true,
            observer: None,
            sensitive: Default::default(),
            claims: None,
            background: Default::default(),
        }
    }

    /// Starts `command` in the background.
    async fn start(command: &str, ctx: &ToolCtx) -> ToolOutcome {
        BashTool.run(json!({ "command": command, "run_in_background": true }), ctx).await
    }

    async fn output(id: &str, wait_secs: u64, ctx: &ToolCtx) -> String {
        let args = json!({ "bash_id": id, "wait_secs": wait_secs });
        BashOutputTool.run(args, ctx).await.content
    }

    /// Writes to `ticks` every 50 ms, for ever.
    const TICKS: &str = "while :; do echo x >> ticks; sleep 0.05; done";

    fn ticks(root: &Path) -> u64 {
        std::fs::metadata(root.join("ticks")).map_or(0, |m| m.len())
    }

    async fn until_it_ticks(root: &Path) {
        let before = ticks(root);
        for _ in 0..500 {
            if ticks(root) > before {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("it writes nothing");
    }

    async fn assert_it_is_quiet(root: &Path) {
        let now = ticks(root);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(ticks(root), now);
    }

    #[tokio::test]
    async fn it_answers_at_once_and_its_output_comes_in_parts() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        let command = "echo one; while [ ! -e go ]; do sleep 0.02; done; echo two >&2; exit 3";
        let answer = start(command, &ctx).await;
        assert!(!answer.is_error && answer.content.contains("bash_1"), "{}", answer.content);

        let mut first = output("bash_1", 0, &ctx).await;
        while first == "running\n(no new output)" {
            first = output("bash_1", 0, &ctx).await;
        }
        assert_eq!(first, "running\none\n");
        assert_eq!(output("bash_1", 1, &ctx).await, "running\n(no new output)");
        std::fs::write(dir.path().join("go"), "").unwrap();
        let start_of_wait = std::time::Instant::now();
        assert_eq!(output("bash_1", 600, &ctx).await, "exit code: 3\ntwo\n");
        assert!(start_of_wait.elapsed() < Duration::from_secs(10));
        assert_eq!(output("bash_1", 600, &ctx).await, "exit code: 3\n(no new output)");

        assert!(start("kill -9 $$", &ctx).await.content.contains("bash_2"));
        assert_eq!(output("bash_2", 600, &ctx).await, "exit code: -1\n(no new output)");
        // Both have ended, so nothing had to be stopped.
        assert!(ctx.background.stop_all().await.is_empty());
    }

    #[tokio::test]
    async fn nothing_writes_after_a_stop_or_a_drop() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        start(TICKS, &ctx).await;
        until_it_ticks(dir.path()).await;
        assert_eq!(ctx.background.stop_all().await, [TICKS]);
        assert_it_is_quiet(dir.path()).await;

        // The shell has ended here, and what it left behind goes on.
        let left = format!("({TICKS}) > /dev/null 2>&1 &");
        assert!(start(&left, &ctx).await.content.contains("bash_1"));
        assert!(output("bash_1", 600, &ctx).await.starts_with("exit code: 0"));
        until_it_ticks(dir.path()).await;
        assert!(ctx.background.stop_all().await.is_empty());
        assert_it_is_quiet(dir.path()).await;

        // The same twice, but dropped.
        start(TICKS, &ctx).await;
        start(&left, &ctx).await;
        assert!(output("bash_2", 600, &ctx).await.starts_with("exit code: 0"));
        until_it_ticks(dir.path()).await;
        drop(ctx);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_it_is_quiet(dir.path()).await;
    }

    #[tokio::test]
    async fn kill_shell_ends_what_the_command_started() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        start(&format!("echo hi; ({TICKS}) & wait"), &ctx).await;
        until_it_ticks(dir.path()).await;
        let kill = async || KillShellTool.run(json!({ "bash_id": "bash_1" }), &ctx).await.content;
        assert_eq!(kill().await, "bash_1 was stopped");
        assert_it_is_quiet(dir.path()).await;
        assert_eq!(output("bash_1", 600, &ctx).await, "stopped\nhi\n");
        assert_eq!(kill().await, "bash_1 had already been stopped");

        start("true", &ctx).await;
        output("bash_2", 600, &ctx).await;
        let ended = KillShellTool.run(json!({ "bash_id": "bash_2" }), &ctx).await;
        assert_eq!(ended.content, "bash_2 had already ended (exit code: 0)");
        assert!(ctx.background.stop_all().await.is_empty());
    }

    #[tokio::test]
    async fn an_unknown_id_and_a_ninth_command_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        for tool in [&BashOutputTool as &dyn Tool, &KillShellTool] {
            let out = tool.run(json!({ "bash_id": "bash_1" }), &ctx).await;
            assert!(out.is_error && out.content.contains("none was started"), "{}", out.content);
            assert!(tool.run(json!({}), &ctx).await.content.contains("'bash_id'"));
        }
        for _ in 0..MAX_RUNNING {
            assert!(!start("sleep 60", &ctx).await.is_error);
        }
        let ninth = start("touch ninth", &ctx).await;
        assert!(ninth.is_error && ninth.content.contains("8 commands"), "{}", ninth.content);
        assert!(!dir.path().join("ninth").exists());
        let out = output("bash_9", 0, &ctx).await;
        assert!(out.ends_with("only bash_1, bash_2, bash_3, bash_4, bash_5, bash_6, bash_7, bash_8"));
        let wrong = json!({ "bash_id": "bash_1", "wait_secs": "10" });
        assert!(BashOutputTool.run(wrong, &ctx).await.content.contains("number of seconds"));

        // One less, one more.
        KillShellTool.run(json!({ "bash_id": "bash_3" }), &ctx).await;
        assert!(start("sleep 60", &ctx).await.content.contains("bash_9"));
        assert_eq!(ctx.background.stop_all().await.len(), MAX_RUNNING);
    }

    /// What is refused without `run_in_background` is refused with it, for
    /// the same reason.
    #[tokio::test]
    async fn the_rules_are_those_of_any_command() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".env"), "SECRET=1").unwrap();
        for (command, auto_approve, why) in [
            ("sudo id", true, "sudo"),
            ("cat .env", true, "Blocked"),
            // Nobody can be asked.
            ("touch made", false, "permission denied"),
        ] {
            let ctx = ToolCtx { auto_approve, ..ctx(dir.path()) };
            let refused = start(command, &ctx).await;
            assert!(refused.is_error && refused.content.contains(why), "{}", refused.content);
            let in_front = BashTool.run(json!({ "command": command }), &ctx).await;
            assert_eq!(refused.content, in_front.content);
            assert!(output("bash_1", 0, &ctx).await.contains("none was started"));
        }
        assert!(!dir.path().join("made").exists());
    }

    #[tokio::test]
    async fn long_output_loses_its_start_and_is_cut_like_that_of_bash() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        start("head -c 2000000 /dev/zero | tr '\\0' x; echo; echo the end", &ctx).await;
        let out = output("bash_1", 600, &ctx).await;
        let dropped = 2_000_000 + 1 + 8 - MAX_UNREAD;
        assert!(out.starts_with(&format!("exit code: 0\n[the first {dropped} bytes were dropped]")));
        assert!(out.contains("bytes truncated") && out.ends_with("x\nthe end\n"));
        assert!(out.len() < ctx.policy.output_cap + 200, "{}", out.len());
    }

    #[test]
    fn a_character_is_never_split_between_two_parts() {
        let text = "añ日🦀b";
        for cut in 0..=text.len() {
            let mut unread = Unread::default();
            unread.push(&text.as_bytes()[..cut]);
            let first = unread.take(true);
            assert!(text.starts_with(&first), "{cut}: {first}");
            unread.push(&text.as_bytes()[cut..]);
            assert_eq!(first + &unread.take(false), text, "{cut}");
        }
        // What never becomes a character is not kept back for ever.
        let mut unread = Unread::default();
        unread.push(b"a\xF0");
        assert_eq!((unread.take(true), unread.take(false)), ("a".into(), "\u{fffd}".into()));
    }
}
