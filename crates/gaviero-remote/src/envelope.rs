//! Envelopes and frames (PROTOCOL.md §Envelopes, §Client frames, §Server
//! frames). `type` + `payload` are adjacently tagged; unknown frame types
//! are surfaced as [`ClientDecode::UnknownType`] / [`ServerDecode::UnknownType`]
//! so peers can ignore (client) or answer `unknown_type` (server) instead
//! of crashing — the minor-version forward-compat contract.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::dto::*;
use crate::version::ProtocolVersion;

// ── Client frames ────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum ClientFrame {
    ClientHello(ClientHello),
    SendPrompt(SendPrompt),
    Slash(Slash),
    PermissionDecision(PermissionDecision),
    ReviewAction(ReviewAction),
    NewConversation {},
    SwitchConversation(SwitchConversation),
    RenameConversation(RenameConversation),
    ResetConversation(ResetConversation),
    Interrupt(Interrupt),
    RequestSnapshot {},
    RequestMessages(RequestMessages),
    RequestProposal(RequestProposal),
    RequestTerminals(RequestTerminals),
    TerminalInput(TerminalInput),
    RequestFileCompletions(RequestFileCompletions),
    /// 1.3 (`file_browser`): list one workspace directory.
    ListDirectory(ListDirectory),
    /// 1.3 (`file_browser`): read one workspace file as UTF-8.
    ReadFile(ReadFile),
    /// 1.2 (`turn_review`).
    TurnReviewAction(TurnReviewAction),
    /// 1.8 (`skill_completions`): catalog skills for a `$skill` invocation.
    RequestSkillCompletions(RequestSkillCompletions),
    /// 1.10 (`swarm_activity`): the SWARM panel's run and one agent's output.
    RequestSwarm(RequestSwarm),
}

impl ClientFrame {
    /// Every wire `type` string this version understands.
    pub const TYPE_NAMES: &'static [&'static str] = &[
        "client_hello",
        "send_prompt",
        "slash",
        "permission_decision",
        "review_action",
        "new_conversation",
        "switch_conversation",
        "rename_conversation",
        "reset_conversation",
        "interrupt",
        "request_snapshot",
        "request_messages",
        "request_proposal",
        "request_terminals",
        "terminal_input",
        "request_file_completions",
        "list_directory",
        "read_file",
        "turn_review_action",
        "request_skill_completions",
        "request_swarm",
    ];
}

/// Decide a pending turn review from the phone. Actions are absolute (never
/// toggles), so a retried command is harmless. Per-hunk decisions are
/// desktop-only.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TurnReviewAction {
    pub turn_id: String,
    pub action: TurnReviewActionKind,
    /// Required for `keep_file` / `revert_file`: a `TurnReviewFile.path`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// 1.5, with `path`: that file's `TurnReviewFile.folder`, so the same
    /// `path` in two workspace folders names one file. Send it whenever the
    /// file carried one; without it the server picks the first file with
    /// `path`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SendPrompt {
    pub conv_id: String,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Slash {
    pub conv_id: String,
    pub line: String,
    /// Must be true for commands listed in `hello.confirm_required`.
    pub confirmed: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PermissionDecision {
    pub request_id: String,
    pub allow: bool,
    /// Per question, selected option indices. Only valid for
    /// `AskUserQuestion` permissions; never a tool-input document.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answers: Option<Vec<Vec<u32>>>,
    /// 1.13 (`typed_answers`): per question, the answer the user typed
    /// instead of (single select) or beside (multi select) the options; an
    /// empty or blank entry means none. Requires `answers`, one entry per
    /// question. Size-limited, control-character filtered, and placed only
    /// as that question's answer text — never a tool-input document.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub typed_answers: Option<Vec<String>>,
    /// Free text on deny; size-limited, control-character filtered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// 1.4 (`permission_turn_grant`): with `allow`, also answer later
    /// requests covered by the grant without asking. Only valid when the
    /// request offers it: `mcp_server_turn` needs `mcp_server`; since 1.6
    /// (`permission_grants`) any value listed in `permission_request.grants`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<PermissionGrant>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ReviewAction {
    pub proposal_id: u64,
    pub proposal_revision: u64,
    pub action: ReviewActionKind,
    /// Required for `accept_hunk` / `reject_hunk`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hunk_index: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SwitchConversation {
    pub conv_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RenameConversation {
    pub conv_id: String,
    pub conv_revision: u64,
    pub title: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ResetConversation {
    pub conv_id: String,
    pub conv_revision: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Interrupt {
    pub conv_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RequestMessages {
    pub conv_id: String,
    /// Optional since 1.1 (`latest_page`): absent ⇒ the newest page, as if
    /// `u64::MAX` had been sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_seq: Option<u64>,
    /// Clamped server-side to 1–200.
    pub limit: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RequestProposal {
    pub proposal_id: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RequestTerminals {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_id: Option<u64>,
    /// 1.7 (`shell_history`): also return up to this many of the selected
    /// tab's most recent distinct shell-history commands as `history`.
    /// Clamped server-side to 1–500.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TerminalInput {
    pub terminal_id: u64,
    /// UTF-8 input, including terminal control keys. Limited to 4096 bytes.
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RequestFileCompletions {
    /// Text typed after `@`, without the `@`. Limited to 1024 bytes.
    pub query: String,
    /// Clamped server-side to 1–50; absent ⇒ 10.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RequestSkillCompletions {
    /// Skill-name prefix typed after `$`, without the `$`. Limited to 1024
    /// bytes. Empty lists every skill.
    pub query: String,
    /// Clamped server-side to 1–50; absent ⇒ 10.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// Read the SWARM panel's run (1.10, `swarm_activity`). Polled; never moves
/// the desktop's selection.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RequestSwarm {
    /// Agent whose output to return. Absent, or no longer in the run ⇒ the
    /// agent selected on the desktop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// `output.token` from the previous reply. When the chosen agent's output
    /// has not changed since, the reply carries `output.unchanged: true` and
    /// no lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_token: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ListDirectory {
    /// Explorer display path (`<root-label>/<rel>`). Omitted or empty lists
    /// the workspace roots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ReadFile {
    /// Explorer display path of a regular file.
    pub path: String,
}

// ── Server frames ────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum ServerFrame {
    Hello(Hello),
    Snapshot(Snapshot),
    ConversationStateChanged(ConversationStateChanged),
    ConversationRemoved(ConversationRemoved),
    MessagePage(MessagePage),
    StreamChunk(StreamChunk),
    StreamingStatus(StreamingStatus),
    StreamingEnded(StreamingEnded),
    ToolCallStarted(ToolCallStarted),
    MessageComplete(MessageComplete),
    PermissionRequest(PermissionRequest),
    PermissionClosed(PermissionClosed),
    ProposalCreated(ProposalEvent),
    ProposalUpdated(ProposalEvent),
    ProposalDetail(ProposalEvent),
    ProposalFinalized(ProposalFinalized),
    TokenUsage(TokenUsageEvent),
    CostUpdate(CostUpdate),
    CommandResult(CommandResult),
    CommandError(CommandError),
    /// 1.2 (`turn_review`): a review opened (upsert by `turn_id`).
    TurnReviewPending(TurnReviewEvent),
    /// 1.2: decisions or overlap marks changed (upsert by `turn_id`).
    TurnReviewUpdated(TurnReviewEvent),
    /// 1.2: the review was finalized; the conversation is unblocked.
    TurnReviewResolved(TurnReviewResolved),
}

impl ServerFrame {
    /// Every wire `type` string this version emits.
    pub const TYPE_NAMES: &'static [&'static str] = &[
        "hello",
        "snapshot",
        "conversation_state_changed",
        "conversation_removed",
        "message_page",
        "stream_chunk",
        "streaming_status",
        "streaming_ended",
        "tool_call_started",
        "message_complete",
        "permission_request",
        "permission_closed",
        "proposal_created",
        "proposal_updated",
        "proposal_detail",
        "proposal_finalized",
        "token_usage",
        "cost_update",
        "command_result",
        "command_error",
        "turn_review_pending",
        "turn_review_updated",
        "turn_review_resolved",
    ];
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Snapshot {
    pub revision: u64,
    pub conversations: Vec<ConversationSummary>,
    pub active_id: String,
    pub active_conversation: ConversationState,
    pub open_permissions: Vec<PermissionRequest>,
    pub open_proposals: Vec<ProposalSummary>,
    pub settings: RemoteSettings,
    /// 1.2 (`turn_review`): reviews awaiting a decision, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_turn_reviews: Vec<TurnReview>,
}

/// Payload of `turn_review_pending` / `turn_review_updated`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TurnReviewEvent {
    pub review: TurnReview,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TurnReviewResolved {
    pub turn_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conv_id: Option<String>,
    pub kept: u32,
    pub reverted: u32,
    /// `path: reason` for decisions that could not be applied.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ConversationStateChanged {
    pub conversation: ConversationSummary,
    pub active_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ConversationRemoved {
    pub conv_id: String,
    pub active_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MessagePage {
    pub conv_id: String,
    /// Newest-first request semantics; page capped at 512 KiB.
    pub messages: Vec<Message>,
    /// When `messages` is empty this echoes the requested cursor.
    pub oldest_seq: u64,
    pub has_older_messages: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct StreamChunk {
    pub conv_id: String,
    pub turn_id: String,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct StreamingStatus {
    pub conv_id: String,
    pub turn_id: String,
    /// Free-form display string.
    pub status: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct StreamingEnded {
    pub conv_id: String,
    pub turn_id: String,
    pub cancelled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub proposal_count: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ToolCallStarted {
    pub conv_id: String,
    pub turn_id: String,
    pub tool_name: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MessageComplete {
    pub conv_id: String,
    pub message: Message,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PermissionClosed {
    pub conv_id: String,
    pub request_id: String,
    pub outcome: PermissionOutcome,
    pub answered_by: AnsweredBy,
}

/// Shared payload of `proposal_created` / `proposal_updated` /
/// `proposal_detail` — one shape, three lifecycle meanings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ProposalEvent {
    pub proposal: Proposal,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ProposalFinalized {
    pub proposal_id: u64,
    pub path: String,
    pub outcome: ProposalOutcome,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TokenUsageEvent {
    pub conv_id: String,
    pub turn_id: String,
    pub usage: TokenUsage,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CostUpdate {
    pub conv_id: String,
    pub turn_id: String,
    pub usd: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CommandResult {
    pub command_id: String,
    pub status: CommandStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CommandError {
    pub command_id: String,
    pub code: ErrorCode,
    pub message: String,
}

// ── Envelopes ────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ClientEnvelope {
    pub version: ProtocolVersion,
    /// Always present on the wire. `None` (serialized as literal `null`)
    /// exactly on `client_hello` — the only frame sent before the server's
    /// `hello` delivers the id. Every later frame echoes it.
    pub instance_id: Option<String>,
    /// Client-generated, unique per command. The server deduplicates
    /// repeats within a bounded recent-ID cache.
    pub command_id: String,
    #[serde(flatten)]
    pub frame: ClientFrame,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ServerEnvelope {
    pub version: ProtocolVersion,
    pub instance_id: String,
    /// Monotonic per `instance_id`, assigned at emission, continues across
    /// socket generations. A gap ⇒ `request_snapshot`.
    pub seq: u64,
    /// Global snapshot generation. Staleness display only — never a
    /// command precondition.
    pub revision: u64,
    #[serde(flatten)]
    pub frame: ServerFrame,
}

// ── Forward-compatible decoding ──────────────────────────────────

/// Envelope skeleton used to classify frames that fail full decoding.
#[derive(Debug, Deserialize)]
struct RawFrame {
    #[serde(rename = "type")]
    frame_type: String,
    #[serde(default)]
    command_id: Option<String>,
}

/// Result of decoding a frame received *by the client*.
#[derive(Debug)]
pub enum ServerDecode {
    Frame(Box<ServerEnvelope>),
    /// A frame type this version does not know. Ignore it (log a warning);
    /// this is how minor-version additions stay compatible.
    UnknownType {
        frame_type: String,
    },
}

/// Result of decoding a frame received *by the server*.
#[derive(Debug)]
pub enum ClientDecode {
    Frame(Box<ClientEnvelope>),
    /// Unknown command type: answer `command_error { unknown_type }` using
    /// the envelope's `command_id` when it parsed.
    UnknownType {
        frame_type: String,
        command_id: Option<String>,
    },
}

pub fn decode_server_frame(json: &str) -> Result<ServerDecode, serde_json::Error> {
    match serde_json::from_str::<ServerEnvelope>(json) {
        Ok(env) => Ok(ServerDecode::Frame(Box::new(env))),
        Err(err) => {
            if let Ok(raw) = serde_json::from_str::<RawFrame>(json)
                && !ServerFrame::TYPE_NAMES.contains(&raw.frame_type.as_str())
            {
                return Ok(ServerDecode::UnknownType {
                    frame_type: raw.frame_type,
                });
            }
            Err(err)
        }
    }
}

pub fn decode_client_frame(json: &str) -> Result<ClientDecode, serde_json::Error> {
    match serde_json::from_str::<ClientEnvelope>(json) {
        Ok(env) => Ok(ClientDecode::Frame(Box::new(env))),
        Err(err) => {
            if let Ok(raw) = serde_json::from_str::<RawFrame>(json)
                && !ClientFrame::TYPE_NAMES.contains(&raw.frame_type.as_str())
            {
                return Ok(ClientDecode::UnknownType {
                    frame_type: raw.frame_type,
                    command_id: raw.command_id,
                });
            }
            Err(err)
        }
    }
}
