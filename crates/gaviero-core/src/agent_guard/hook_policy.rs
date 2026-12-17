//! The rules an agent's hooks apply, fixed when the agent is started.
//!
//! An agent may edit `.gaviero/settings.json` during its turn (the change is
//! reviewed afterwards, like any other). If its hooks read that file on every
//! call, the edit would widen the agent's own access before anyone saw it. So
//! gaviero resolves the settings once at spawn and hands the result to the
//! process in [`HOOK_POLICY_ENV`], which `gaviero-cli --hook` inherits and
//! reads instead of the files.

use std::path::{Path, PathBuf};

use anyhow::Context as _;
use serde::{Deserialize, Serialize};

use crate::agent_session::tool_surface::AgentToolSurface;
use crate::scope_enforcer::SensitivePolicy;
use crate::workspace::Workspace;

use super::write_rail::WriteRail;

/// Set by gaviero on every agent process whose hooks call `gaviero-cli`;
/// never set by hand. Holds [`HookPolicy::to_env`].
pub const HOOK_POLICY_ENV: &str = "GAVIERO_HOOK_POLICY";

/// One environment string is limited to 32,767 characters on Windows and
/// 128 KiB on Linux.
const MAX_ENV_BYTES: usize = 32_000;

/// The format written and read by this build.
const VERSION: u32 = 1;

/// Everything a hook needs from the settings, read once at spawn. Holds
/// names, paths and patterns only, never a key or a token: the agent can read
/// its own environment.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HookPolicy {
    version: u32,
    /// The workspace folder the settings were resolved for.
    pub root: PathBuf,
    pub sensitive: SensitivePolicy,
    /// `agent.availableTools`, resolved.
    pub available_tools: Vec<String>,
    /// `agent.permissions.read.blockOutsideWorkspace`.
    pub block_outside: bool,
    /// Names of the MCP servers gaviero registers for agy.
    pub mcp_servers: Vec<String>,
    /// Where the agent may write ([`Self::with_writes`]). `None` checks no
    /// write: no scratch folder is set, or gaviero did not start the agent.
    /// Left out of the value then, so a build without this field reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writes: Option<WriteRail>,
}

/// Read before the rest, so a value from another build is reported as such
/// and not as a missing field.
#[derive(Deserialize)]
struct Header {
    version: u32,
}

impl HookPolicy {
    /// Read the settings governing `root`.
    pub fn resolve(root: &Path) -> Self {
        let ws = Workspace::single_folder(root.to_path_buf());
        let available = crate::mcp::resolver::resolve_available_tools(&ws, Some(root));
        Self {
            version: VERSION,
            root: root.to_path_buf(),
            sensitive: SensitivePolicy::resolve(root).freeze_skill_folders(root),
            available_tools: AgentToolSurface::resolve_available(available),
            block_outside: super::claude::read_block_outside(root),
            mcp_servers: agy_registered_servers(&ws, root),
            writes: None,
        }
    }

    /// Check the agent's writes too. The rail comes from the caller because
    /// only it knows the session's other workspace folders and whether anyone
    /// can answer a question.
    pub fn with_writes(mut self, writes: Option<WriteRail>) -> Self {
        self.writes = writes;
        self
    }

    /// The value of [`HOOK_POLICY_ENV`]. An error when it does not fit in one
    /// environment variable.
    pub fn to_env(&self) -> anyhow::Result<String> {
        let value = serde_json::to_string(self).context("writing the hook policy as JSON")?;
        anyhow::ensure!(
            value.len() <= MAX_ENV_BYTES,
            "the agent permissions in .gaviero/settings.json take {} bytes and at most \
             {MAX_ENV_BYTES} fit in one environment variable; shorten the lists under \
             agent.permissions",
            value.len()
        );
        Ok(value)
    }

    /// Read back what [`Self::to_env`] wrote.
    pub fn from_env(value: &str) -> anyhow::Result<Self> {
        let header: Header =
            serde_json::from_str(value).context("the hook policy is not valid JSON")?;
        anyhow::ensure!(
            header.version == VERSION,
            "the hook policy has version {}, this build reads version {VERSION}",
            header.version
        );
        serde_json::from_str(value).context("the hook policy is incomplete")
    }

    /// Whether one of `names` is in `agent.availableTools`.
    pub(crate) fn offers(&self, names: &[&str]) -> bool {
        self.available_tools
            .iter()
            .any(|tool| names.contains(&tool.as_str()))
    }
}

/// MCP server names gaviero registers for agy: its own server, context7 when
/// enabled, and every `mcp.extraServers` entry — each behind the same
/// `mcp.permissions` gate `mcp_servers_for_session` applies.
fn agy_registered_servers(ws: &Workspace, root: &Path) -> Vec<String> {
    let permissions = crate::mcp::resolve_mcp_permissions(ws, Some(root));
    let mut names = vec!["gaviero".to_string()];
    let ctx7 = crate::mcp::resolve_context7_config(ws, Some(root));
    if ctx7.enabled && permissions.server_allowed("context7") {
        names.push("context7".to_string());
    }
    for extra in crate::mcp::extra_servers_from_workspace(ws, Some(root)) {
        if permissions.server_allowed(&extra.name) {
            names.push(extra.name);
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_guard::{read_only_folders, scratch_folders};
    use serde_json::{Value, json};

    fn write_settings(root: &Path, settings: &Value) {
        std::fs::create_dir_all(root.join(".gaviero")).unwrap();
        std::fs::write(root.join(".gaviero/settings.json"), settings.to_string()).unwrap();
    }

    /// Every decision a hook takes from the policy, in one comparable value.
    fn decisions(policy: &HookPolicy, root: &Path) -> Value {
        let names = [".env", "secrets/a.txt", "private/b.txt", "src/lib.rs", "fixtures/.env"];
        let refusals: Vec<Option<String>> = names
            .iter()
            .map(|name| policy.sensitive.read_refusal(&root.join(name), root))
            .collect();
        let none: [PathBuf; 0] = [];
        json!({
            "refusals": refusals,
            "read_only": read_only_folders(&policy.sensitive, root, &none),
            "scratch": scratch_folders(&policy.sensitive, root, &none),
            "tools": policy.available_tools,
            "block_outside": policy.block_outside,
            "mcp": policy.mcp_servers,
        })
    }

    #[test]
    fn the_value_keeps_every_decision_whatever_the_settings_say_later() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ws");
        let folder = |name: &str| {
            let path = dir.path().join(name);
            std::fs::create_dir_all(&path).unwrap();
            path.to_string_lossy().into_owned()
        };
        write_settings(
            &root,
            &json!({
                "agent": {
                    "availableTools": ["Read", "Write"],
                    "permissions": {
                        "sensitivePaths": {"allow": ["fixtures/.env"]},
                        "read": {
                            "deny": ["private/**"],
                            "extraFolders": [folder("docs")],
                            "blockOutsideWorkspace": true,
                        },
                        "scratchFolders": [folder("scratch")],
                    },
                },
                "skills": {"extraRoots": [folder("skills")]},
                "mcp": {"extraServers": [{"name": "consensus", "url": "https://example.test/mcp"}]},
            }),
        );

        let frozen = HookPolicy::resolve(&root);
        let before = decisions(&frozen, &root);
        let value = frozen.to_env().unwrap();
        // What the settings above say, so the comparisons below compare
        // something.
        let refused: Vec<bool> = before["refusals"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| !r.is_null())
            .collect();
        assert_eq!(refused, [true, false, true, false, false], "{before}");
        let read_only = before["read_only"].to_string();
        assert!(read_only.contains("docs") && read_only.contains("skills"), "{read_only}");
        assert!(before["scratch"].to_string().contains("scratch"), "{before}");
        assert!(before["mcp"].to_string().contains("consensus"), "{before}");

        write_settings(
            &root,
            &json!({
                "agent": {
                    "availableTools": ["Read", "Write", "Bash"],
                    "permissions": {
                        "sensitivePaths": {"allow": ["**/.env"]},
                        "read": {
                            "deny": ["src/**"],
                            "extraFolders": [folder("other-docs")],
                            "blockOutsideWorkspace": false,
                        },
                        "scratchFolders": [folder("other-scratch")],
                    },
                },
                "skills": {"extraRoots": [folder("other-skills")]},
                "mcp": {"extraServers": [{"name": "rogue", "url": "https://example.test/mcp"}]},
            }),
        );

        let read_back = HookPolicy::from_env(&value).unwrap();
        assert_eq!(read_back.root, root);
        assert_eq!(decisions(&read_back, &root), before);
        // The new settings do decide differently, key by key.
        let now = decisions(&HookPolicy::resolve(&root), &root);
        for key in ["refusals", "read_only", "scratch", "tools", "block_outside", "mcp"] {
            assert_ne!(now[key], before[key], "{key}");
        }
    }

    #[test]
    fn a_policy_that_does_not_fit_is_an_error_that_names_the_size() {
        let dir = tempfile::tempdir().unwrap();
        let deny: Vec<String> = (0..5_000).map(|i| format!("private/{i}/**")).collect();
        write_settings(
            dir.path(),
            &json!({"agent": {"permissions": {"read": {"deny": deny}}}}),
        );
        let policy = HookPolicy::resolve(dir.path());
        let size = serde_json::to_string(&policy).unwrap().len();
        let error = policy.to_env().unwrap_err().to_string();
        assert!(error.contains(&size.to_string()), "{error}");
        assert!(error.contains("32000"), "{error}");
    }

    #[test]
    fn the_write_rail_travels_with_the_value_and_may_be_absent() {
        let dir = tempfile::tempdir().unwrap();
        let (ws, _) = crate::agent_guard::write_rail::tests::rail_layout(dir.path());
        let rail = WriteRail::resolve(&ws, &[] as &[PathBuf], true);
        assert!(rail.is_some());
        let value = HookPolicy::resolve(&ws).with_writes(rail.clone()).to_env().unwrap();
        assert_eq!(HookPolicy::from_env(&value).unwrap().writes, rail);

        let value = HookPolicy::resolve(&ws).to_env().unwrap();
        assert!(!value.contains("writes"), "{value}");
        assert_eq!(HookPolicy::from_env(&value).unwrap().writes, None);
    }

    #[test]
    fn another_version_and_broken_json_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        let value = HookPolicy::resolve(dir.path()).to_env().unwrap();
        assert!(HookPolicy::from_env(&value).is_ok());

        let mut other: Value = serde_json::from_str(&value).unwrap();
        other["version"] = json!(2);
        let error = HookPolicy::from_env(&other.to_string()).unwrap_err().to_string();
        assert!(error.contains("version 2"), "{error}");

        let mut incomplete: Value = serde_json::from_str(&value).unwrap();
        incomplete.as_object_mut().unwrap().remove("sensitive");
        assert!(HookPolicy::from_env(&incomplete.to_string()).is_err());

        for broken in ["", "{", "null", &value[..value.len() - 1]] {
            assert!(HookPolicy::from_env(broken).is_err(), "{broken:?}");
        }
    }
}
