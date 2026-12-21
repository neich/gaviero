use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Wire protocol version. Deliberately unrelated to any plan-document
/// version: this is the first protocol ever on the wire, so it starts at
/// major 1 (Plan A V3 §0.1 item 1). Minor 1 (Plan C V1 §4) is additive:
/// `hello.machine`, capability strings, optional
/// `request_messages.before_seq`, and the `GET /v1/instances` resource.
/// Minor 2 is additive: the turn-review frames, `snapshot.open_turn_reviews`,
/// and two error codes. Minor 3 is additive: the `file_browser` capability
/// with the `list_directory` / `read_file` client frames. Minor 4 is
/// additive: the `permission_turn_grant` capability, optional
/// `permission_request.mcp_server` and `permission_decision.grant`. Minor 5
/// is additive: optional `TurnReviewFile.folder` and
/// `turn_review_action.folder` (no capability — a client groups by `folder`
/// when files carry it, and echoes it only then). Minor 6 is additive: the
/// `permission_grants` capability, optional `permission_request.grants`, and
/// three more `PermissionGrant` values (`tool_session`,
/// `mcp_server_session`, `turn_all`) — the desktop's `a` / `A` / `p` keys.
/// Minor 7 is additive: the `shell_history` capability and optional
/// `request_terminals.history`. Minor 8 is additive: the `skill_completions`
/// capability and the `request_skill_completions` client frame. Minor 9 is
/// additive: optional `InstanceInfo.last_activity_at` in `GET /v1/instances`.
/// Minor 10 is additive: the `swarm_activity` capability and the
/// `request_swarm` client frame. Minor 11 is additive: the `cli_runs`
/// capability and the `GET /v1/cli-runs` / `GET /v1/cli-runs/<id>`
/// resources. Minor 12 is additive: optional `InstanceInfo.status`
/// (`InstanceStatusDigest`: counts plus one headline) in `GET /v1/instances`.
/// Minor 13 is additive: the `typed_answers` capability and optional
/// `permission_decision.typed_answers`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProtocolVersion {
    pub major: u16,
    pub minor: u16,
}

pub const PROTOCOL_VERSION: ProtocolVersion = ProtocolVersion { major: 1, minor: 13 };

/// `hello.capabilities` entries this server version advertises (Plan C §4.1).
pub mod capability {
    /// `request_messages.before_seq` may be omitted to fetch the newest page.
    pub const LATEST_PAGE: &str = "latest_page";
    /// `GET /v1/instances` is served on this listener.
    pub const INSTANCES: &str = "instances";
    /// `request_file_completions` lists workspace paths for `@` references.
    pub const FILE_COMPLETIONS: &str = "file_completions";
    /// 1.2: turn-review frames and `turn_review_action`.
    pub const TURN_REVIEW: &str = "turn_review";
    /// 1.3: `list_directory` / `read_file` browse the workspace read-only.
    pub const FILE_BROWSER: &str = "file_browser";
    /// 1.4: `permission_decision.grant = mcp_server_turn` allows every call
    /// to the request's `mcp_server` for the rest of the current prompt.
    pub const PERMISSION_TURN_GRANT: &str = "permission_turn_grant";
    /// 1.6: `permission_request.grants` lists every grant the request accepts
    /// (the desktop's `a` / `A` / `p` answers plus `mcp_server_turn`).
    pub const PERMISSION_GRANTS: &str = "permission_grants";
    /// 1.7: `request_terminals.history` returns the selected tab's recent
    /// shell-history commands.
    pub const SHELL_HISTORY: &str = "shell_history";
    /// 1.8: `request_skill_completions` lists catalog skills for a `$skill`
    /// invocation.
    pub const SKILL_COMPLETIONS: &str = "skill_completions";
    /// 1.10: `request_swarm` reads the SWARM panel's run — its agents, their
    /// state, and one agent's output. Read-only.
    pub const SWARM_ACTIVITY: &str = "swarm_activity";
    /// 1.11: `GET /v1/cli-runs` lists the machine's `gaviero-cli` runs and
    /// `GET /v1/cli-runs/<id>` reads one, in the `request_swarm` shape.
    /// Read-only.
    pub const CLI_RUNS: &str = "cli_runs";
    /// 1.13: every `AskUserQuestion` accepts the user's own answer per
    /// question in `permission_decision.typed_answers`, as the desktop's
    /// "type your own answer" row does.
    pub const TYPED_ANSWERS: &str = "typed_answers";
}

/// Why a peer's version is unacceptable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VersionError {
    /// Different major: incompatible envelopes or semantics. Server rejects.
    MajorMismatch { ours: u16, theirs: u16 },
}

impl ProtocolVersion {
    /// Server-side acceptance check: same major required; a client minor
    /// less than or equal to ours is fine (we simply never emit the newer
    /// optional content); a *higher* client minor is also accepted — minor
    /// additions are ignorable by construction.
    pub fn check_compatible(&self, theirs: &ProtocolVersion) -> Result<(), VersionError> {
        if self.major != theirs.major {
            return Err(VersionError::MajorMismatch {
                ours: self.major,
                theirs: theirs.major,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_major_accepts_any_minor() {
        let ours = PROTOCOL_VERSION;
        assert!(
            ours.check_compatible(&ProtocolVersion { major: 1, minor: 0 })
                .is_ok()
        );
        assert!(
            ours.check_compatible(&ProtocolVersion { major: 1, minor: 11 })
                .is_ok()
        );
    }

    #[test]
    fn different_major_rejected() {
        let ours = PROTOCOL_VERSION;
        assert_eq!(
            ours.check_compatible(&ProtocolVersion { major: 2, minor: 0 }),
            Err(VersionError::MajorMismatch { ours: 1, theirs: 2 })
        );
    }
}
