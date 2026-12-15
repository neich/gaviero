//! `gaviero-cli --hook agy:pre-tool-use` run as agy runs it: the event on
//! stdin, the rules gaviero fixed when it started the agent in the
//! environment.

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

use gaviero_core::agent_guard::hook::HOOK_ROOT_ENV;
use gaviero_core::agent_guard::hook_policy::{HOOK_POLICY_ENV, HookPolicy};
use serde_json::{Value, json};

fn write_settings(root: &Path, settings: &Value) {
    std::fs::create_dir_all(root.join(".gaviero")).unwrap();
    std::fs::write(root.join(".gaviero/settings.json"), settings.to_string()).unwrap();
}

/// The hook's answer to agy reading `.env` in `root`.
fn read_env_file(root: &Path, policy: Option<&str>) -> Value {
    let event = json!({
        "hookEventName": "PreToolUse",
        "toolCall": {"name": "read_file", "args": {"Path": ".env"}},
        "cwd": root.to_string_lossy(),
        "workspacePaths": [root.to_string_lossy()],
    });
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_gaviero-cli"));
    // A test run started from inside an agent has that agent's values.
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GAVIERO_") {
            cmd.env_remove(key);
        }
    }
    cmd.env(HOOK_ROOT_ENV, root);
    if let Some(policy) = policy {
        cmd.env(HOOK_POLICY_ENV, policy);
    }
    let mut child = cmd
        .args(["--hook", "agy:pre-tool-use"])
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(event.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{}: {stderr}", output.status);
    serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout:?} {stderr}"))
}

/// The last row of the hook's audit log.
fn last_audit(root: &Path) -> Value {
    let log = std::fs::read_to_string(root.join(".gaviero/egress/hooks.ndjson")).unwrap();
    serde_json::from_str(log.lines().last().unwrap()).unwrap()
}

#[test]
fn the_hook_applies_the_rules_from_when_the_agent_started() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join(".env"), "NAME=value\n").unwrap();
    write_settings(root, &json!({"agent": {"availableTools": ["Read"]}}));
    let policy = HookPolicy::resolve(root).to_env().unwrap();
    assert_eq!(read_env_file(root, Some(&policy))["decision"], "deny");

    // The agent lets itself read `.env`.
    write_settings(
        root,
        &json!({"agent": {
            "availableTools": ["Read"],
            "permissions": {"sensitivePaths": {"allow": [".env"]}},
        }}),
    );
    let answer = read_env_file(root, Some(&policy));
    assert_eq!(answer["decision"], "deny", "{answer}");
    assert!(answer["reason"].as_str().unwrap().contains("sensitive file"), "{answer}");

    // An agent started without the variable is checked by the file.
    let answer = read_env_file(root, None);
    assert_eq!(answer["decision"], "allow", "{answer}");
}

#[test]
fn rules_that_cannot_be_read_refuse_every_call() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_settings(
        root,
        &json!({"agent": {
            "availableTools": ["Read"],
            "permissions": {"sensitivePaths": {"allow": [".env"]}},
        }}),
    );
    let whole = HookPolicy::resolve(root).to_env().unwrap();
    assert_eq!(read_env_file(root, Some(&whole))["decision"], "allow");

    let cut_short = whole.strip_suffix('}').unwrap();
    for broken in ["", "not json", cut_short, r#"{"version":2}"#] {
        let answer = read_env_file(root, Some(broken));
        assert_eq!(answer["decision"], "deny", "{broken:?}: {answer}");
        assert!(answer["reason"].as_str().unwrap().contains("same build"), "{answer}");
        let audit = last_audit(root);
        assert_eq!(audit["decision"], "deny", "{audit}");
        assert!(audit["reason"].as_str().unwrap().contains(HOOK_POLICY_ENV), "{audit}");
    }
}
