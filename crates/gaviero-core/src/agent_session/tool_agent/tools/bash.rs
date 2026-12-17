//! `Bash` tool — run a shell command confined to the workspace root (Unit 12).

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::process::Command;

use super::{Tool, ToolCtx, ToolOutcome};
use crate::agent_guard::write_rail::{self, WriteRail};
use crate::agent_session::tool_agent::policy::command_reads;

pub struct BashTool;

#[async_trait::async_trait]
impl Tool for BashTool {
    fn name(&self) -> &str {
        "Bash"
    }

    fn schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "Bash",
                "description": "Run a shell command in the workspace root. stdout and stderr are combined. Long output is truncated.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": { "type": "string", "description": "Shell command to execute." },
                        "description": { "type": "string", "description": "Short human-readable summary of what the command does (for logs)." }
                    },
                    "required": ["command"]
                }
            }
        })
    }

    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOutcome {
        let Some(command) = args.get("command").and_then(|v| v.as_str()) else {
            return ToolOutcome::error("missing required argument 'command'");
        };
        if command.trim().is_empty() {
            return ToolOutcome::error("command must not be empty");
        }

        let observer = match &ctx.observer {
            Some(o) => o.as_ref(),
            None => return ToolOutcome::error("Bash tool is not configured (missing observer)"),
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

        match run_command(
            command,
            &ctx.workspace_root,
            &temp_env,
            ctx.policy.timeout,
            ctx.policy.output_cap,
        )
        .await
        {
            Ok(out) => ToolOutcome::ok(out),
            Err(e) => ToolOutcome::error(e),
        }
    }
}

/// Execute `command` via `bash -c` with `cwd` confined to `workspace_root`
/// and `temp_env` ([`WriteRail::temp_env`]) in its environment.
///
/// The tool's LLM-facing contract is POSIX semantics — on Windows this
/// means Git Bash, and its absence is a hard error rather than a
/// silent cmd/PowerShell fallback (Tier W1 / PR-4, W-D5).
pub(crate) async fn run_command(
    command: &str,
    workspace_root: &Path,
    temp_env: &[(&'static str, PathBuf)],
    timeout: Duration,
    output_cap: usize,
) -> Result<String, String> {
    let mut cmd = build_bash_command(command)?;
    let child = cmd
        .current_dir(workspace_root)
        .envs(temp_env.iter().map(|(name, folder)| (name, folder)))
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("failed to spawn bash: {e}"))?;

    let wait = async {
        let output = child
            .wait_with_output()
            .await
            .map_err(|e| format!("waiting for command: {e}"))?;
        Ok(output)
    };

    let output = match tokio::time::timeout(timeout, wait).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return Err(e),
        Err(_) => return Err(format!("command timed out after {}s", timeout.as_secs())),
    };

    let mut combined = String::new();
    combined.push_str(&String::from_utf8_lossy(&output.stdout));
    combined.push_str(&String::from_utf8_lossy(&output.stderr));

    let code = output.status.code().unwrap_or(-1);
    let body = truncate_output(&combined, output_cap);
    Ok(format!("exit code: {code}\n{body}"))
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
fn truncate_output(text: &str, cap: usize) -> String {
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
    let tail_start = text
        .char_indices()
        .map(|(i, _)| i)
        .rev()
        .find(|&i| text.len() - i <= half)
        .unwrap_or(text.len());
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
    use crate::agent_session::tool_agent::policy::{NoopObserver, ScriptingObserver, ToolPolicy};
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

    #[tokio::test]
    async fn timeout_kills_sleep() {
        let dir = tempdir().unwrap();
        let mut ctx = bash_ctx(dir.path(), true);
        ctx.policy.timeout = Duration::from_millis(200);
        let out = BashTool.run(json!({ "command": "sleep 5" }), &ctx).await;
        assert!(out.is_error);
        assert!(out.content.contains("timed out"));
    }

    #[tokio::test]
    async fn output_truncation() {
        let long = "x".repeat(40_000);
        let t = truncate_output(&long, 30 * 1024);
        assert!(t.len() < long.len());
        assert!(t.contains("truncated"));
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
