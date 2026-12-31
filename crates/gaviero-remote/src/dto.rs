//! Remote-owned wire DTOs (PROTOCOL.md §DTOs). Never serialize
//! `gaviero-core` domain types directly — the projection layer converts.
//!
//! Serialization rules: snake_case everywhere; optional fields are omitted
//! when absent (never `null`), with the single envelope-level exception
//! documented in [`crate::envelope`].

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::version::ProtocolVersion;

// ── Handshake ────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceInfo {
    /// Hex workspace identity (first 16 lowercase hex chars of the
    /// canonical-root SHA-256). Never an absolute path.
    pub id: String,
    /// The root's folder name, unique among the workspaces that started a
    /// sidecar on this machine: a name another workspace shares gains the
    /// nearest parent folder that tells them apart (`gaviero (git)`).
    pub display_name: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Limits {
    pub max_frame_bytes: u64,
    pub max_prompt_bytes: u64,
    pub command_rate_per_second: u32,
}

/// The machine an instance runs on (1.1). `host` is the machine name the
/// certificate covers (`<machine>.<relay host>`); `directory_url` is this
/// instance's `https://<route>/v1/instances`, which lists the whole machine.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MachineInfo {
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory_url: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Hello {
    pub protocol_version: ProtocolVersion,
    pub instance_id: String,
    pub tui_version: String,
    pub workspace: WorkspaceInfo,
    /// Frozen shape, empty in 1.0; 1.1 advertises `latest_page` and
    /// `instances` (`crate::version::capability`). Clients ignore unknown
    /// entries.
    pub capabilities: Vec<String>,
    pub confirm_required: Vec<String>,
    pub allowed_slash_commands: Vec<String>,
    pub limits: Limits,
    /// 1.1: absent from a 1.0 server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<MachineInfo>,
}

// ── Instance directory (1.1, `GET /v1/instances`) ────────────────

/// One running instance as listed by the machine registry. Never carries
/// an absolute path or a token; conversation content only in
/// `status.headline` (≤ 80 chars, secret-scanned, path-scrubbed) — Plan C
/// invariant 14 as narrowed in 1.12.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct InstanceInfo {
    pub instance_id: String,
    pub workspace: WorkspaceInfo,
    /// `wss://<host>:<port>/v1/ws`
    pub url: String,
    pub port: u16,
    pub tui_version: String,
    /// RFC 3339.
    pub started_at: String,
    /// A mobile client is currently attached; connecting will replace it.
    pub client_connected: bool,
    /// 1.9: RFC 3339 time of the instance's last attention-worthy event — a
    /// prompt sent, a permission request or question, a turn review, or a
    /// turn ending. Absent until the first one since the instance started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_activity_at: Option<String>,
    /// 1.12: what the instance is doing, for the phone's instance row.
    /// Absent until the desktop reports it (and from older servers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<InstanceStatusDigest>,
}

/// 1.12: an instance's state at a glance — conversation counts and one
/// headline line.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InstanceStatusDigest {
    /// Conversations working (streaming, or background agents running).
    #[serde(default)]
    pub working: u32,
    /// Conversations waiting for the user: a permission or a question.
    #[serde(default)]
    pub waiting: u32,
    /// Turn reviews pending.
    #[serde(default)]
    pub review: u32,
    /// One line: the oldest wait or review with its conversation title,
    /// else where the user stands (their note, else the agent's latest
    /// thread). At most 80 characters, secret-scanned, absolute paths
    /// reduced to their last component.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headline: Option<String>,
}

/// Body of `GET /v1/instances`. Only instances with a fresh heartbeat are
/// listed, so "listed" means "running".
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct InstanceDirectory {
    pub protocol_version: ProtocolVersion,
    pub host: String,
    /// RFC 3339.
    pub generated_at: String,
    pub instances: Vec<InstanceInfo>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ClientHello {
    pub protocol_version: ProtocolVersion,
    pub client_name: String,
    pub client_version: String,
}

// ── Conversations ────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ContextPressure {
    pub used_tokens: u64,
    pub max_tokens: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ConversationSummary {
    pub conv_id: String,
    pub conv_revision: u64,
    pub title: String,
    /// Full `provider:model` spec.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    pub is_streaming: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_pressure: Option<ContextPressure>,
    pub auto_approve: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_message_preview: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ConversationState {
    pub summary: ConversationSummary,
    /// At most the latest 100 messages / 512 KiB encoded.
    pub messages: Vec<Message>,
    /// When `messages` is empty this echoes the requested cursor.
    pub oldest_seq: u64,
    pub has_older_messages: bool,
}

// ── Messages and highlighting ────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
    System,
}

/// All offsets are UTF-8 byte offsets into `Message.content`, ends
/// exclusive; spans are absolute (not block-relative). See PROTOCOL.md
/// §Highlighting offsets.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Span {
    pub start_byte: u64,
    pub end_byte: u64,
    /// Semantic tree-sitter capture name (`keyword`, `string`, …).
    pub class: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CodeBlock {
    /// Range of the entire fenced block, fences included.
    pub start_byte: u64,
    pub end_byte: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// True ⇒ block over 256 KiB: no spans, render plain.
    pub truncated: bool,
    pub spans: Vec<Span>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Message {
    /// Monotonic per-conversation id. Survives /compact and /reset.
    /// NOT the envelope `seq`.
    pub seq: u64,
    pub role: Role,
    pub content: String,
    /// True ⇒ `content` is the head of a >128 KiB message.
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_bytes: Option<u64>,
    pub tool_calls: Vec<String>,
    pub code_blocks: Vec<CodeBlock>,
}

// ── Permissions ──────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AskOption {
    pub label: String,
    pub description: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AskQuestion {
    pub question: String,
    pub header: String,
    pub multi_select: bool,
    pub options: Vec<AskOption>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Ask {
    pub questions: Vec<AskQuestion>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PermissionRequest {
    pub conv_id: String,
    pub request_id: String,
    pub tool_name: String,
    pub description: String,
    /// Display-only. The client never sends tool input back.
    pub input: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask: Option<Ask>,
    /// 1.4: MCP server the tool belongs to, present only when the request
    /// can be answered with `grant: mcp_server_turn`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_server: Option<String>,
    /// 1.6 (`permission_grants`): every `grant` this request accepts with an
    /// allow, in the desktop's display order. Absent ⇒ none (or an older
    /// server). Never offered on an `ask` request.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub grants: Vec<PermissionGrant>,
}

/// Standing grant attached to an allow (1.4, `permission_turn_grant`;
/// the session and `turn_all` values since 1.6, `permission_grants`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PermissionGrant {
    /// 1.6: this tool, for the rest of the conversation (desktop `a`).
    ToolSession,
    /// 1.6: every tool of the request's `mcp_server`, for the rest of the
    /// conversation (desktop `A`).
    McpServerSession,
    /// Every tool of the request's `mcp_server`, until the conversation's
    /// next prompt is dispatched.
    McpServerTurn,
    /// 1.6: every later request of the conversation — shell and `acp`
    /// prompts included, questions and egress `Network` asks excepted —
    /// until its next prompt is dispatched (desktop `p`).
    TurnAll,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PermissionOutcome {
    Allowed,
    Denied,
    Superseded,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AnsweredBy {
    Desktop,
    Remote,
    System,
}

// ── Proposals ────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HunkType {
    Added,
    Removed,
    Modified,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HunkStatus {
    Pending,
    Accepted,
    Rejected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProposalStatus {
    Pending,
    PartiallyAccepted,
    Accepted,
    Rejected,
    Superseded,
}

/// 0-indexed line numbers, display-only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LineRange {
    pub start_line: u64,
    pub end_line: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Hunk {
    /// Position in the gate's `structural_hunks` at proposal creation;
    /// stable for the proposal lifetime; echoed by `review_action`.
    pub index: u32,
    pub original_range: LineRange,
    pub proposed_range: LineRange,
    pub original_text: String,
    pub proposed_text: String,
    /// True ⇒ text elided (over 64 KiB per side). Still reviewable: the
    /// server assembles from its own copy.
    pub truncated: bool,
    pub hunk_type: HunkType,
    pub description: String,
    pub status: HunkStatus,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Proposal {
    pub proposal_id: u64,
    pub proposal_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conv_id: Option<String>,
    pub source: String,
    /// Workspace-relative.
    pub path: String,
    pub status: ProposalStatus,
    pub is_deletion: bool,
    pub conflicts_with: Vec<u64>,
    pub hunks: Vec<Hunk>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct HunkSummary {
    pub index: u32,
    pub hunk_type: HunkType,
    pub description: String,
    pub status: HunkStatus,
}

/// Snapshot form: never carries hunk text.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ProposalSummary {
    pub proposal_id: u64,
    pub proposal_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conv_id: Option<String>,
    pub source: String,
    pub path: String,
    pub status: ProposalStatus,
    pub is_deletion: bool,
    pub conflicts_with: Vec<u64>,
    pub hunk_count: u32,
    pub added_lines: u64,
    pub removed_lines: u64,
    pub hunks: Vec<HunkSummary>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProposalOutcome {
    Accepted,
    PartiallyAccepted,
    Rejected,
}

// ── Settings, usage ──────────────────────────────────────────────

/// Explicit allow-list DTO — never raw workspace settings. Additions are
/// minor-version bumps and must be added to the A4 field-level test.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RemoteSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<String>,
}

/// Mirrors core's `TokenUsage` field-for-field (remote-owned copy).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub cache_read_input_tokens: u64,
    pub output_tokens: u64,
}

// ── Command plumbing ─────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CommandStatus {
    /// Terminal: validated and started; outcome arrives as lifecycle
    /// events keyed by ids in `result`. Never followed by `completed`.
    Accepted,
    Completed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidPayload,
    UnknownType,
    UnknownConversation,
    UnknownRequest,
    UnknownProposal,
    InvalidHunk,
    StaleRequest,
    StaleProposal,
    StaleConversation,
    ConversationStreaming,
    SlashNotAllowed,
    ConfirmRequired,
    TooLarge,
    RateLimited,
    DuplicateCommand,
    InternalError,
    // 1.2: `send_prompt` on a conversation whose previous turn's file changes
    // await review. (Plain comments: doc comments would turn the schema's
    // string `enum` into a `oneOf`.)
    TurnReviewPending,
    // 1.2: `turn_review_action` names no pending review (finalized already,
    // possibly by the desktop).
    UnknownTurnReview,
}

// ── Turn review (1.2) ────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TurnFileChange {
    Added,
    Modified,
    Deleted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TurnFileDecision {
    /// Not decided yet.
    Pending,
    /// Accepted: the agent's version stays.
    Keep,
    /// Rejected: back to the pre-prompt version (already applied on disk).
    /// What others changed in the file stays when the desktop knows which
    /// lines are theirs.
    Revert,
    /// Some hunks reverted. The desktop no longer produces it (its review
    /// is whole-file only); kept so 1.2 clients that know it still decode.
    RevertHunks,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TurnOutcome {
    Completed,
    Cancelled,
    Failed,
}

/// One file a turn changed on disk.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TurnReviewFile {
    /// Workspace-folder-relative, `/`-separated.
    pub path: String,
    /// 1.5: the workspace folder the file belongs to, as a display label
    /// unique within the review. Clients group files by it; `(folder, path)`
    /// names one file when two folders change the same `path`. Omitted by
    /// older servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    pub change: TurnFileChange,
    pub decision: TurnFileDecision,
    /// False when the pre-turn content was not stored: keep is the only option.
    pub revertible: bool,
    pub binary: bool,
    /// Turn ids whose window overlapped this turn and changed the same path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overlap_with: Vec<String>,
}

/// A turn whose file changes await the mandatory review.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TurnReview {
    pub turn_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conv_id: Option<String>,
    pub outcome: TurnOutcome,
    pub files: Vec<TurnReviewFile>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TurnReviewActionKind {
    KeepFile,
    RevertFile,
    KeepAll,
    RevertAll,
    Finalize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReviewActionKind {
    AcceptHunk,
    RejectHunk,
    AcceptAll,
    RejectAll,
    Finalize,
}
