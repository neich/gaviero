//! `Bash` tool — run a shell command confined to the workspace root (Unit 12).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};

use super::{Tool, ToolCtx, ToolOutcome};
use crate::agent_guard::write_rail::{self, WriteRail};
use crate::agent_session::tool_agent::policy::{ToolPolicy, command_reads};
use crate::observer::AcpObserver;
use crate::turn_check::{Group, own_session};
use crate::write_claims::ClaimWriter;

pub struct BashTool;

/// Stands in for [`ToolCtx::observer`] where nobody can answer. The trait's
/// default allows every question; this one drops them, which denies.
struct NobodyToAsk;

impl AcpObserver for NobodyToAsk {
    fn on_stream_chunk(&self, _: &str) {}
    fn on_tool_call_started(&self, _: &str) {}
    fn on_streaming_status(&self, _: &str) {}
    fn on_message_complete(&self, _: &str, _: &str) {}
    fn on_proposal_deferred(&self, _: &Path, _: Option<&str>, _: &str) {}
    fn on_permission_request(
        &self,
        _: &str,
        _: &str,
        _: &Value,
        _: tokio::sync::oneshot::Sender<crate::observer::PermissionDecision>,
    ) {
    }
}

#[async_trait::async_trait]
impl Tool for BashTool {
    fn name(&self) -> &str {
        "Bash"
    }

    fn schema(&self) -> Value {
        schema(&ToolPolicy::default())
    }

    fn schema_in(&self, ctx: &ToolCtx) -> Value {
        schema(&ctx.policy)
    }

    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOutcome {
        let Some(command) = args.get("command").and_then(|v| v.as_str()) else {
            return ToolOutcome::error("missing required argument 'command'");
        };
        if command.trim().is_empty() {
            return ToolOutcome::error("command must not be empty");
        }
        let longest = longest_timeout(&ctx.policy);
        let asked = match asked_timeout(&args) {
            Ok(asked) => asked,
            Err(e) => return ToolOutcome::error(e),
        };
        let timeout = asked.unwrap_or(ctx.policy.timeout).min(longest);
        let lowered = asked.filter(|asked| *asked > longest).map(|_| {
            format!("\n[the timeout was lowered to the longest one: {} ms]", longest.as_millis())
        });

        let observer: &dyn AcpObserver = match &ctx.observer {
            Some(o) => o.as_ref(),
            None => &NobodyToAsk,
        };

        // The read and write rails apply to the shell too: `cat .env` must not
        // get around the Read tool's refusal just because `cat` is
        // allowlisted, nor `cp a /tmp` around the Write tool's.
        let checked = {
            let command = command.to_string();
            let root = ctx.workspace_root.clone();
            let additional_roots = ctx.additional_roots.clone();
            let sensitive = ctx.sensitive.clone();
            let ask = !ctx.auto_approve;
            // They may list folders on disk.
            tokio::task::spawn_blocking(move || {
                let reads = command_reads(&command, &root, &sensitive, &root);
                let writes = WriteRail::from_policy(&sensitive, &root, &additional_roots, ask);
                let outside = writes.as_ref().and_then(|w| w.command_refusal(&command, &root));
                let temp_env = writes.map(|w| w.temp_env()).unwrap_or_default();
                (reads, outside, temp_env)
            })
            .await
        };
        let (reads, outside, temp_env) = match checked {
            Ok(checked) => checked,
            Err(e) => return ToolOutcome::error(format!("Blocked: could not check it: {e}")),
        };
        if let Some(reason) = reads.refusal {
            return ToolOutcome::error(format!("Blocked: {reason}"));
        }

        let mut approved = ctx.auto_approve;
        if let Some(reason) = outside
            && ctx.policy.deny_reason(command).is_none()
        {
            if ctx.auto_approve {
                return ToolOutcome::error(format!("Blocked: {reason}"));
            }
            let input = json!({ "command": command });
            if let Err(e) = write_rail::ask_user(observer, &reason, command, &input).await {
                return ToolOutcome::error(e);
            }
            // The question named the whole command.
            approved = true;
        }

        if let Err(e) = ctx
            .policy
            .gate_bash_with(command, approved, reads.unclear.is_none(), observer)
            .await
        {
            return ToolOutcome::error(e);
        }

        if args.get("run_in_background").and_then(|v| v.as_bool()) == Some(true) {
            let started = ctx.background.start(
                command,
                &ctx.workspace_root,
                &temp_env,
                ctx.claims.as_deref(),
            );
            return match started {
                Ok(id) => ToolOutcome::ok(format!(
                    "{id} runs in the background. It is stopped when your turn ends, so wait \
                     for it with BashOutput (wait_secs) when it has to finish."
                )),
                Err(e) => ToolOutcome::error(e),
            };
        }

        let ended = run_command(
            command,
            &ctx.workspace_root,
            &temp_env,
            timeout,
            ctx.policy.output_cap,
            ctx.claims.as_deref(),
        )
        .await;
        let mut outcome = match ended {
            Ok(out) => ToolOutcome::ok(out),
            Err(CommandError::TimedOut) => {
                let mut text = format!(
                    "command timed out after {}s and was stopped, with everything it started",
                    timeout.as_secs_f32()
                );
                if timeout < longest {
                    text.push_str(&format!(
                        ". Give it a longer `timeout` (up to {} ms), or start it with \
                         `run_in_background`",
                        longest.as_millis()
                    ));
                }
                ToolOutcome::error(text)
            }
            Err(CommandError::Failed(e)) => ToolOutcome::error(e),
        };
        outcome.content.push_str(lowered.as_deref().unwrap_or_default());
        outcome
    }
}

/// The longest `timeout` that a call may ask for, unless the settings allow
/// every command more.
const MAX_TIMEOUT: Duration = Duration::from_secs(600);

fn longest_timeout(policy: &ToolPolicy) -> Duration {
    policy.timeout.max(MAX_TIMEOUT)
}

/// The `timeout` argument, when there is one.
fn asked_timeout(args: &Value) -> Result<Option<Duration>, String> {
    match args.get("timeout") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_f64()
            .filter(|ms| *ms >= 1.0)
            .map(|ms| Some(Duration::from_millis(ms as u64)))
            .ok_or_else(|| format!("'timeout' is a number of milliseconds above 0, not {value}")),
    }
}

fn schema(policy: &ToolPolicy) -> Value {
    let timeout = format!(
        "Milliseconds until the command is stopped (optional; {} when not given, at most {}).",
        policy.timeout.as_millis(),
        longest_timeout(policy).as_millis()
    );
    json!({
        "type": "function",
        "function": {
            "name": "Bash",
            "description": "Run a shell command in the workspace root. stdout and stderr are combined. Long output is truncated.",
            "parameters": {
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Shell command to execute." },
                    "description": { "type": "string", "description": "Short human-readable summary of what the command does (for logs)." },
                    "timeout": { "type": "integer", "description": timeout },
                    "run_in_background": { "type": "boolean", "description": "Go on without waiting for the command (optional), for a server or something slow. The answer is an id for BashOutput, which waits for it and returns what it wrote, and for KillShell. The command has no timeout, but is stopped when your turn ends." }
                },
                "required": ["command"]
            }
        }
    })
}

/// Why a command has no output to show.
pub(crate) enum CommandError {
    TimedOut,
    Failed(String),
}

/// Execute `command` ([`start_shell`]) and wait for it. A timeout, and dropping
/// the future, end every process it started (Unix; elsewhere only the shell).
pub(crate) async fn run_command(
    command: &str,
    workspace_root: &Path,
    temp_env: &[(&'static str, PathBuf)],
    timeout: Duration,
    output_cap: usize,
    claims: Option<&ClaimWriter>,
) -> Result<String, CommandError> {
    let mut child =
        start_shell(command, workspace_root, temp_env, claims).map_err(CommandError::Failed)?;
    // Declared after `child`, so a drop ends the group first, while the
    // shell's id still names it.
    let group = Group::of(&child);
    let mut stdout = child.stdout.take().expect("piped");
    let mut stderr = child.stderr.take().expect("piped");

    let (mut out, mut err) = (Vec::new(), Vec::new());
    let run = async {
        // The shell is waited for last: a process it left behind can hold the
        // output open until the timeout, and has to be ended then.
        tokio::try_join!(stdout.read_to_end(&mut out), stderr.read_to_end(&mut err))?;
        child.wait().await
    };
    let status = match tokio::time::timeout(timeout, run).await {
        Ok(Ok(status)) => status,
        Ok(Err(e)) => return Err(CommandError::Failed(format!("waiting for command: {e}"))),
        Err(_) => {
            drop(group);
            let _ = child.kill().await;
            return Err(CommandError::TimedOut);
        }
    };
    group.ended();

    let mut combined = String::new();
    combined.push_str(&String::from_utf8_lossy(&out));
    combined.push_str(&String::from_utf8_lossy(&err));

    let code = status.code().unwrap_or(-1);
    let body = truncate_output(&combined, output_cap);
    Ok(format!("exit code: {code}\n{body}"))
}

/// Start `command` via `bash -c` with `cwd` confined to `workspace_root` and
/// `temp_env` ([`WriteRail::temp_env`]) in its environment, in a session of
/// its own: [`Group`] ends it with everything it started. It has no input.
///
/// The tool's LLM-facing contract is POSIX semantics — on Windows this
/// means Git Bash, and its absence is a hard error rather than a
/// silent cmd/PowerShell fallback (Tier W1 / PR-4, W-D5).
///
/// `claims` traces what the command writes.
pub(super) fn start_shell(
    command: &str,
    workspace_root: &Path,
    temp_env: &[(&'static str, PathBuf)],
    claims: Option<&ClaimWriter>,
) -> Result<Child, String> {
    let mut cmd = build_bash_command(command)?;
    cmd.current_dir(workspace_root)
        .envs(temp_env.iter().map(|(name, folder)| (name, folder)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    own_session(&mut cmd);
    if let Some(writer) = claims {
        writer.trace_command(&mut cmd);
    }
    cmd.spawn().map_err(|e| format!("failed to spawn bash: {e}"))
}

/// Build the `bash -c <command>` invocation. Unix: system `bash`.
/// Windows: Git Bash (`GAVIERO_GIT_BASH_PATH` → PATH → Program Files),
/// hard error when absent — the tool is *named* Bash and promises
/// POSIX semantics to the model.
fn build_bash_command(command: &str) -> Result<Command, String> {
    #[cfg(not(windows))]
    {
        let mut cmd = Command::new("bash");
        cmd.arg("-c").arg(command);
        Ok(cmd)
    }
    #[cfg(windows)]
    {
        let bash = crate::util::spawn::find_git_bash().ok_or_else(|| {
            "Bash tool requires Git Bash on Windows; install Git for Windows \
             or set GAVIERO_GIT_BASH_PATH"
                .to_string()
        })?;
        let mut cmd = Command::new(bash);
        cmd.arg("-c").arg(command);
        crate::util::spawn::isolate_console(&mut cmd);
        Ok(cmd)
    }
}

/// Keep head + tail when `text` exceeds `cap` bytes (UTF-8 safe on char boundaries).
pub(super) fn truncate_output(text: &str, cap: usize) -> String {
    if text.len() <= cap {
        return text.to_string();
    }
    let half = cap / 2;
    let head_end = text
        .char_indices()
        .map(|(i, _)| i)
        .take_while(|&i| i < half)
        .last()
        .unwrap_or(0);
    let tail_start = text.ceil_char_boundary(text.len() - half);
    format!(
        "{}\n... [{} bytes truncated] ...\n{}",
        &text[..head_end],
        text.len().saturating_sub(cap),
        &text[tail_start..]
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_session::tool_agent::policy::{NoopObserver, ScriptingObserver};
    use crate::agent_session::tool_agent::snapshot::TurnSnapshot;
    use crate::types::FileScope;
    use std::sync::Arc;
    use tempfile::tempdir;
    use tokio::sync::Mutex;

    fn bash_ctx(root: &Path, auto_approve: bool) -> ToolCtx {
        ToolCtx {
            workspace_root: root.to_path_buf(),
            additional_roots: vec![],
            scope: FileScope::default(),
            snapshot: Some(Arc::new(Mutex::new(TurnSnapshot::new()))),
            policy: ToolPolicy::default(),
            auto_approve,
            observer: Some(Arc::new(NoopObserver)),
            sensitive: crate::scope_enforcer::SensitivePolicy::default(),
            claims: None,
            background: Default::default(),
        }
    }

    #[tokio::test]
    async fn echo_and_ls_succeed() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), "x").unwrap();
        let ctx = bash_ctx(dir.path(), true);
        let out = BashTool.run(json!({ "command": "echo hello" }), &ctx).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("hello"));
        assert!(out.content.contains("exit code: 0"));

        let out = BashTool.run(json!({ "command": "ls f.txt" }), &ctx).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("f.txt"));
    }

    /// Runs `command` with the default allowlist; the prompts it caused.
    async fn prompts_for(command: &str, approved: bool) -> Vec<String> {
        let dir = tempdir().unwrap();
        let observer = Arc::new(ScriptingObserver {
            allow: true,
            prompted: std::sync::Mutex::new(vec![]),
        });
        let mut ctx = bash_ctx(dir.path(), false);
        ctx.observer = Some(observer.clone());
        if approved {
            ctx.policy.approved_tools = vec!["Bash".into()];
        }
        let out = BashTool.run(json!({ "command": command }), &ctx).await;
        assert!(!out.is_error, "{}", out.content);
        let prompted = observer.prompted.lock().unwrap();
        prompted.clone()
    }

    #[tokio::test]
    async fn a_command_whose_names_are_unclear_asks() {
        // Every part is on the allowlist, but there are too many names.
        let many = format!("echo{}", " a".repeat(5_000));
        assert!(ToolPolicy::default().matches_allowlist(&many));
        for command in ["echo $NOT_SET_ANYWHERE", &many] {
            assert_eq!(prompts_for(command, false).await.len(), 1);
            // `Bash` in `agent.approvedTools` runs without asking.
            assert!(prompts_for(command, true).await.is_empty());
        }
        assert!(prompts_for("echo a", false).await.is_empty());
    }

    #[tokio::test]
    async fn a_protected_file_under_another_name_is_blocked() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join(".env"), "SECRET=1").unwrap();
        let ctx = bash_ctx(dir.path(), true);
        for command in ["cat .env", "cat .env*", "F=.env; cat $F"] {
            let out = BashTool.run(json!({ "command": command }), &ctx).await;
            assert!(out.is_error, "{command}: {}", out.content);
            assert!(out.content.contains("Blocked: "), "{}", out.content);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn writes_outside_the_workspace_ask_or_are_blocked() {
        let dir = tempdir().unwrap();
        let (ws, scratch) = write_rail::tests::rail_layout(dir.path());
        let run = async |command: &str, auto_approve: bool, allow: bool| {
            let observer = Arc::new(ScriptingObserver {
                allow,
                prompted: std::sync::Mutex::new(vec![]),
            });
            let mut ctx = bash_ctx(&ws, auto_approve);
            ctx.observer = Some(observer.clone());
            ctx.policy.approved_tools = vec!["Bash".into()];
            ctx.sensitive = crate::scope_enforcer::SensitivePolicy::resolve(&ws);
            let out = BashTool.run(json!({ "command": command }), &ctx).await;
            let prompted = observer.prompted.lock().unwrap().clone();
            (out, prompted)
        };
        let outside = dir.path().join("other/a");

        // `/autoapprove` answers no questions, so the agent is sent elsewhere.
        let (out, prompted) = run("touch ../other/a", true, true).await;
        assert!(out.is_error && out.content.contains("Blocked: "), "{}", out.content);
        assert!(out.content.contains(&scratch.display().to_string()), "{}", out.content);
        assert!(prompted.is_empty() && !outside.exists());

        let (out, prompted) = run("touch ../other/a", false, false).await;
        assert!(out.is_error && out.content.contains("did not allow"), "{}", out.content);
        assert_eq!(prompted.len(), 1);
        assert!(prompted[0].starts_with(write_rail::OUTSIDE_WRITE_TOOL_NAME), "{prompted:?}");
        assert!(!outside.exists());

        // Allowed: one question, although the shell itself would ask too.
        let (out, prompted) = run("touch ../other/a", false, true).await;
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(prompted.len(), 1);
        assert!(outside.exists());

        // The denylist still wins, without a question.
        let (out, prompted) = run("sudo touch ../other/b", false, true).await;
        assert!(out.is_error && prompted.is_empty(), "{}", out.content);

        // Scratch is free, and temporary files land there.
        let command = format!("touch {}/a && mktemp", scratch.display());
        let (out, prompted) = run(&command, false, false).await;
        assert!(!out.is_error && prompted.is_empty(), "{}", out.content);
        let temp = scratch.join("tmp").display().to_string();
        assert!(out.content.contains(&temp), "{}", out.content);
    }

    /// A swarm agent has no observer: what needs no question runs, and what
    /// would ask is refused instead of being allowed by default.
    #[tokio::test]
    async fn without_an_observer_a_question_is_a_refusal() {
        let dir = tempdir().unwrap();
        let run = async |command: &str, auto_approve: bool| {
            let mut ctx = bash_ctx(dir.path(), auto_approve);
            ctx.observer = None;
            BashTool.run(json!({ "command": command }), &ctx).await
        };
        assert!(!ToolPolicy::default().matches_allowlist("touch made"));

        let out = run("touch made", false).await;
        assert!(out.is_error && out.content.contains("permission denied"), "{}", out.content);
        assert!(!dir.path().join("made").exists());

        let out = run("echo hello", false).await;
        assert!(!out.is_error && out.content.contains("hello"), "{}", out.content);

        let out = run("touch made", true).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(dir.path().join("made").exists());

        // Auto-approve does not lift the denylist.
        let out = run("sudo id", true).await;
        assert!(out.is_error && out.content.contains("sudo"), "{}", out.content);
    }

    #[tokio::test]
    async fn timeout_kills_sleep() {
        let dir = tempdir().unwrap();
        let mut ctx = bash_ctx(dir.path(), true);
        ctx.policy.timeout = Duration::from_millis(200);
        let out = BashTool.run(json!({ "command": "sleep 5" }), &ctx).await;
        assert!(out.is_error);
        assert!(out.content.contains("timed out"));
    }

    /// Whether a process runs that has `arg` as an argument.
    #[cfg(target_os = "linux")]
    fn runs(arg: &str) -> bool {
        std::fs::read_dir("/proc").unwrap().flatten().any(|process| {
            std::fs::read(process.path().join("cmdline"))
                .is_ok_and(|line| line.split(|b| *b == 0).any(|a| a == arg.as_bytes()))
        })
    }

    #[cfg(target_os = "linux")]
    async fn until(what: &str, done: impl Fn() -> bool) {
        for _ in 0..500 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("never happened: {what}");
    }

    /// The shell waits for a second process, which is what has to end too.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_timeout_ends_what_the_command_started() {
        let dir = tempdir().unwrap();
        let ctx = bash_ctx(dir.path(), true);
        let seconds = format!("30.{}1", std::process::id());
        let command = format!("sleep {seconds} & wait");
        let (out, ()) = tokio::join!(
            BashTool.run(json!({ "command": command, "timeout": 700 }), &ctx),
            until("it started", || runs(&seconds)),
        );
        assert!(out.is_error);
        assert!(out.content.contains("timed out after 0.7s"), "{}", out.content);
        assert!(out.content.contains("(up to 600000 ms)"), "{}", out.content);
        assert!(out.content.contains("run_in_background"), "{}", out.content);
        until("it ended", || !runs(&seconds)).await;
    }

    /// What a cancelled turn does.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_dropped_call_ends_what_the_command_started() {
        let dir = tempdir().unwrap();
        let ctx = bash_ctx(dir.path(), true);
        let seconds = format!("30.{}2", std::process::id());
        let command = format!("sleep {seconds} & wait");
        tokio::select! {
            out = BashTool.run(json!({ "command": command }), &ctx) => panic!("{}", out.content),
            () = until("it started", || runs(&seconds)) => {}
        }
        until("it ended", || !runs(&seconds)).await;
    }

    /// `exit` drops nothing, and it is what ends `gaviero-cli` after a Ctrl+C,
    /// a SIGTERM or when its terminal is closed, but not under `nohup`. The
    /// test runs itself again as the process that exits.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_exit_ends_what_the_commands_started() {
        const SECONDS: &str = "AN_EXIT_ENDS_WHAT_THE_COMMANDS_STARTED";
        const SIGNAL: &str = "AN_EXIT_AFTER_THIS_SIGNAL";
        const EXIT_CODE: i32 = 77;
        let name = concat!(module_path!(), "::an_exit_ends_what_the_commands_started");
        let both_run = |seconds: &str| [3, 4].map(|n| runs(&format!("{seconds}{n}")));

        if let Ok(seconds) = std::env::var(SECONDS) {
            crate::util::spawn::install_cli_interrupt_handler();
            let dir = tempdir().unwrap();
            let ctx = bash_ctx(dir.path(), true);
            let command = |n: u32| format!("sleep {seconds}{n} & wait");
            let start = json!({ "command": command(3), "run_in_background": true });
            assert!(!BashTool.run(start, &ctx).await.is_error);
            tokio::select! {
                out = BashTool.run(json!({ "command": command(4) }), &ctx) => panic!("{}", out.content),
                () = async {
                    until("both started", || both_run(&seconds) == [true; 2]).await;
                    if let Ok(signal) = std::env::var(SIGNAL) {
                        // SAFETY: a plain system call.
                        unsafe { libc::kill(libc::getpid(), signal.parse().unwrap()) };
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                    std::process::exit(EXIT_CODE);
                } => {}
            }
        }

        let ends = async |case: u32, signal: Option<i32>, nohup: bool, exit_code: i32| {
            let seconds = format!("30.{}{case}", std::process::id());
            let mut process = Command::new(std::env::current_exe().unwrap());
            process
                .args([name.split_once("::").unwrap().1, "--exact"])
                .env(SECONDS, &seconds)
                .envs(signal.map(|signal| (SIGNAL, signal.to_string())));
            if nohup {
                // SAFETY: `signal` may be called between fork and exec.
                unsafe {
                    process.pre_exec(|| {
                        libc::signal(libc::SIGHUP, libc::SIG_IGN);
                        Ok(())
                    });
                }
            }
            let exits = process.output().await.unwrap();
            assert_eq!(exits.status.code(), Some(exit_code), "case {case}: {exits:?}");
            until("both ended", || both_run(&seconds) == [false; 2]).await;
        };
        tokio::join!(
            ends(0, None, false, EXIT_CODE),
            ends(1, Some(libc::SIGINT), false, 130),
            ends(2, Some(libc::SIGTERM), false, 143),
            ends(3, Some(libc::SIGHUP), false, 129),
            ends(4, Some(libc::SIGHUP), true, EXIT_CODE),
        );
    }

    #[tokio::test]
    async fn a_timeout_over_the_limit_is_lowered_and_that_is_said() {
        let dir = tempdir().unwrap();
        let mut ctx = bash_ctx(dir.path(), true);
        let said = |ms: u64| format!("exit code: 0\nhi\n\n[the timeout was lowered to the longest one: {ms} ms]");
        let run = async |ctx: &ToolCtx, timeout: Value| {
            BashTool.run(json!({ "command": "echo hi", "timeout": timeout }), ctx).await.content
        };
        assert_eq!(run(&ctx, json!(600_001)).await, said(600_000));
        for fine in [json!(600_000), json!(5_000.5), Value::Null] {
            assert_eq!(run(&ctx, fine).await, "exit code: 0\nhi\n");
        }
        for wrong in [json!(0), json!(-1), json!("1000")] {
            assert!(run(&ctx, wrong).await.contains("number of milliseconds"));
        }
        let numbers = |ctx: &ToolCtx| {
            let schema = BashTool.schema_in(ctx);
            schema["function"]["parameters"]["properties"]["timeout"]["description"].to_string()
        };
        assert!(numbers(&ctx).contains("120000 when not given, at most 600000"));

        // The settings can give every command more than that.
        ctx.policy.timeout = Duration::from_secs(900);
        assert_eq!(run(&ctx, json!(2_000_000)).await, said(900_000));
        assert!(numbers(&ctx).contains("900000 when not given, at most 900000"));
    }

    #[tokio::test]
    async fn output_truncation() {
        let long = "x".repeat(40_000);
        let t = truncate_output(&long, 30 * 1024);
        assert!(t.len() < long.len());
        assert!(t.contains("truncated"));
    }

    /// What failed stands at the end.
    #[test]
    fn a_long_output_keeps_its_start_and_its_end() {
        let long = format!("{}{}", "a".repeat(100), "ñ".repeat(100));
        let cut = truncate_output(&long, 21);
        let (start, end) = cut.split_once("\n... [279 bytes truncated] ...\n").unwrap();
        assert_eq!((start, end), ("aaaaaaaaa", "ñññññ"));
    }

    #[tokio::test]
    async fn denylist_blocks_without_auto_approve_bypass() {
        let dir = tempdir().unwrap();
        let ctx = bash_ctx(dir.path(), true);
        let out = BashTool.run(json!({ "command": "sudo id" }), &ctx).await;
        assert!(out.is_error);
        assert!(out.content.contains("sudo"));
    }
}
