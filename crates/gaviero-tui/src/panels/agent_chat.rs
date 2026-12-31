//! Agent chat panel — conversation history + input for provider-backed interaction.

use ratatui::{
    buffer::Buffer as RataBuf,
    layout::Rect,
    style::{Color, Modifier, Style},
    widgets::{Block, Borders, Widget},
};

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Instant;

use unicode_width::UnicodeWidthChar;
use unicode_width::UnicodeWidthStr;

use gaviero_core::agent_guard::write_rail::OUTSIDE_WRITE_TOOL_NAME;
use gaviero_core::swarm::backend::shared::LLAMACPP_ANY_MODEL;

use crate::app::collapse_file_blocks;
use crate::pictures::Pictures;
use crate::theme;
use crate::theme::Theme;
use crate::widgets::render_utils::write_text;
use crate::widgets::prompt_input;
pub use crate::widgets::prompt_input::{
    AutocompleteMode, FileAutocomplete, match_file_paths, match_skills,
};
use crate::widgets::text_input::TextInput;

const CHAT_RENDER_TRACE_ENV: &str = "GAVIERO_CHAT_RENDER_TRACE";
const CHAT_RENDER_TRACE_MS_ENV: &str = "GAVIERO_CHAT_RENDER_TRACE_MS";
const DEFAULT_CHAT_RENDER_TRACE_MS: u128 = 16;

// ── Data types ──────────────────────────────────────────────────

/// Clickable close control for one attachment badge.
#[derive(Debug, Clone)]
pub struct AttachmentCloseHit {
    /// Inclusive start column of the `x` glyph.
    pub x: u16,
    /// Row of the attachment bar.
    pub y: u16,
    /// Index into [`AgentChatState::attachments`] at render time.
    pub index: usize,
}

/// Type of file attachment.
#[derive(Debug, Clone, PartialEq)]
pub enum AttachmentKind {
    /// Text/code file — contents included in prompt context.
    Text,
    /// Image file — passed to providers that support file attachments.
    Image,
}

/// A file attached to the next chat message.
#[derive(Debug, Clone)]
pub struct Attachment {
    /// Absolute path to the file on disk.
    pub path: PathBuf,
    /// Display name (filename component).
    pub display_name: String,
    /// Type of attachment.
    pub kind: AttachmentKind,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ChatRole {
    User,
    Assistant,
    System,
}

#[derive(Debug, Clone)]
pub struct ChatMessage {
    /// Monotonic per-conversation identity (Plan A §2.6), assigned from
    /// `Conversation::next_message_seq` when the message is pushed. NOT
    /// reset by `/compact` or `/reset` — surviving messages keep their
    /// `seq`, so a stale remote cursor resolves to an empty range instead
    /// of different content. Distinct from the wire envelope's `seq`.
    pub seq: u64,
    pub role: ChatRole,
    pub content: String,
    pub tool_calls: Vec<String>,
    /// Wall-clock time the message entered the transcript, as Unix seconds.
    /// Persisted through `StoredMessage.timestamp`, so it survives restart.
    ///
    /// For an assistant message this is when the *first* stream chunk landed
    /// (`append_stream_chunk_to` creates the message and then appends into it),
    /// i.e. when the answer started rather than when it finished. Either way
    /// it is monotonic within a conversation, which is what makes it usable
    /// as an ordering signal.
    ///
    /// `0` means "unknown" — records written before timestamps were stored
    /// deserialize to it via `#[serde(default)]`, and the renderer omits the
    /// stamp entirely rather than claiming 1970.
    pub timestamp: u64,
    /// The user marked this message's exchange to carry over on `/handoff`
    /// (browse mode: Space). Kept per message, toggled per exchange.
    pub kept: bool,
    /// Long tool-call markers the user opened (`MarkerFold::ordinal`s): a
    /// click on the marker, or browse mode's →. View state only: not saved,
    /// so every marker starts closed after a restart.
    pub open_markers: BTreeSet<usize>,
    /// The turn this prompt started, `None` for every other message and for
    /// prompts saved before it was kept. Finds the turn's tool calls in the
    /// chat's transcript ([`AgentChatState::context_turn_ids_at`]).
    pub turn_id: Option<String>,
}

fn chat_render_trace_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var(CHAT_RENDER_TRACE_ENV)
            .map(|value| {
                let value = value.trim();
                !value.is_empty()
                    && value != "0"
                    && !value.eq_ignore_ascii_case("false")
                    && !value.eq_ignore_ascii_case("off")
            })
            .unwrap_or(false)
    })
}

fn chat_render_trace_threshold_ms() -> u128 {
    static THRESHOLD_MS: OnceLock<u128> = OnceLock::new();
    *THRESHOLD_MS.get_or_init(|| {
        std::env::var(CHAT_RENDER_TRACE_MS_ENV)
            .ok()
            .and_then(|value| value.trim().parse::<u128>().ok())
            .unwrap_or(DEFAULT_CHAT_RENDER_TRACE_MS)
    })
}

// ── Chat state ──────────────────────────────────────────────────
/// Word-wrap `text` to `width` columns, prefixing the first row with
/// `first_indent` and every continuation row with `cont_indent`.
///
/// Overlay rows are written straight into the buffer, so each returned row
/// already carries its indent and fits inside `width` columns.
fn wrap_indented(text: &str, width: usize, first_indent: &str, cont_indent: &str) -> Vec<String> {
    let indent_w = UnicodeWidthStr::width(cont_indent).max(UnicodeWidthStr::width(first_indent));
    let body_w = width.saturating_sub(indent_w).max(1);
    crate::widgets::render_utils::word_wrap(text, body_w)
        .into_iter()
        .enumerate()
        .map(|(i, line)| {
            let indent = if i == 0 { first_indent } else { cont_indent };
            format!("{indent}{line}")
        })
        .collect()
}

/// Process-unique id for a pending permission (Plan A §2.2): the remote
/// client answers by `request_id`, and first-writer-wins races are decided
/// by whether the id still names a parked request.
fn next_request_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("req-{millis:x}-{n:x}")
}

/// Tool names that say what *kind* of action is asked, not what it does:
/// `Bash` runs any command (Claude, Codex, the in-process loop), `acp` is
/// every `dsh:` prompt and [`OUTSIDE_WRITE_TOOL_NAME`] any place on disk. A
/// session grant on one of them would be a blanket yes, so they are asked
/// every time.
const SESSION_UNGRANTABLE_TOOLS: &[&str] = &["Bash", "acp", OUTSIDE_WRITE_TOOL_NAME];

fn session_grantable(tool_name: &str) -> bool {
    !SESSION_UNGRANTABLE_TOOLS.contains(&tool_name)
}

/// Server segment of a Claude-style `mcp__<server>__<tool>` name.
pub fn mcp_server_of(tool_name: &str) -> Option<&str> {
    let (server, tool) = tool_name.strip_prefix("mcp__")?.split_once("__")?;
    (!server.is_empty() && !tool.is_empty()).then_some(server)
}

/// Whether `rules` (see [`Conversation::session_allowed_tools`]) cover
/// `tool_name`. A rule ending in `*` matches by prefix, anything else exactly.
pub fn session_rules_allow(rules: &[String], tool_name: &str) -> bool {
    session_grantable(tool_name)
        && rules.iter().any(|rule| match rule.strip_suffix('*') {
            Some(prefix) => tool_name.starts_with(prefix),
            None => rule == tool_name,
        })
}

/// Tool name the egress gateway raises its asks under
/// ([`crate::app::egress`]). Network policy belongs to
/// `agent.network.allow` in settings, so "allow all for this prompt" leaves
/// those asks in place.
const EGRESS_TOOL_NAME: &str = "Network";

/// Whether a `p` grant (see [`Conversation::turn_allow_all`]) answers a
/// request for `tool_name`. Not for a write outside the workspace and the
/// scratch folders: turn review does not show such a file, so each one is
/// the user's call.
pub fn turn_allow_all_covers(tool_name: &str) -> bool {
    tool_name != EGRESS_TOOL_NAME && tool_name != OUTSIDE_WRITE_TOOL_NAME
}

/// A pending permission request from the agent subprocess.
/// Held in `Conversation::pending_permission` while the user decides.
pub struct PendingPermission {
    /// Stable id the remote protocol addresses this request by. The first
    /// valid local or remote answer takes the oneshot sender and wins.
    pub request_id: String,
    pub tool_name: String,
    pub description: String,
    /// Original tool input (needed to echo `updatedInput` on allow, and to
    /// drive the AskUserQuestion multi-choice UI).
    pub input: serde_json::Value,
    /// Send allow/deny (with optional updated input for AskUserQuestion).
    pub respond: tokio::sync::oneshot::Sender<gaviero_core::observer::PermissionDecision>,
    /// Interactive multi-choice state, detected from the input's `questions[]`
    /// array. `None` for plain y/n tools.
    pub ask: Option<AskUserQuestionState>,
    /// First visible body row of the overlay (PgUp/PgDn). The request text is
    /// word-wrapped, so a long question or command can still outgrow the
    /// overlay even after it auto-grows.
    pub scroll: usize,
}

impl PendingPermission {
    pub fn new(
        tool_name: String,
        description: String,
        input: serde_json::Value,
        respond: tokio::sync::oneshot::Sender<gaviero_core::observer::PermissionDecision>,
    ) -> Self {
        // Shape, not name. `AskUserQuestionState::from_input` already validates
        // the `questions[]` array and returns `None` for anything else, so the
        // overlay is selected by the input the host actually received. This is
        // what lets the in-process loop's ask tool (Phase 4) reuse this overlay
        // unchanged — and what stops a future rename on either side from
        // silently downgrading a multiple-choice question to a y/n prompt.
        let ask = AskUserQuestionState::from_input(&input);
        Self {
            request_id: next_request_id(),
            tool_name,
            description,
            input,
            respond,
            ask,
            scroll: 0,
        }
    }

    /// Whether this parked request is a multi-choice question rather than a
    /// plain allow/deny. Derived from the input shape (see [`Self::new`]).
    pub fn is_ask_user_question(&self) -> bool {
        self.ask.is_some()
    }

    /// The rule `a` (`server_wide = false`) or `A` grants for the session,
    /// or `None` when this request can't be granted that way — questions
    /// need an answer each time, and `A` needs an `mcp__<server>__` name.
    pub fn session_rule(&self, server_wide: bool) -> Option<String> {
        if self.is_ask_user_question() || !session_grantable(&self.tool_name) {
            return None;
        }
        if server_wide {
            mcp_server_of(&self.tool_name).map(|server| format!("mcp__{server}__*"))
        } else {
            Some(self.tool_name.clone())
        }
    }

    /// Whether `p` ("allow all for this prompt") is offered on this request.
    pub fn turn_allow_all_offered(&self) -> bool {
        !self.is_ask_user_question() && turn_allow_all_covers(&self.tool_name)
    }

    /// Word-wrapped body rows of the overlay: `(text, is_selected_option)`.
    /// `width` is the overlay's total column count; the header and key-hint
    /// rows are not included.
    pub fn overlay_rows(&self, width: usize) -> Vec<(String, bool)> {
        match self.ask.as_ref() {
            Some(ask) => ask.body_rows(width),
            None => wrap_indented(&self.description, width, " ", " ")
                .into_iter()
                .map(|line| (line, false))
                .collect(),
        }
    }
}

/// One multiple-choice question from Claude's `AskUserQuestion` tool.
#[derive(Debug, Clone)]
pub struct AskQuestion {
    pub question: String,
    pub header: String,
    pub multi_select: bool,
    pub options: Vec<(String, String)>, // (label, description)
}

/// Stands for the caret inside a typed answer while overlay rows are wrapped.
/// It is never typed (private use) and is one column wide, so wrapping keeps
/// the caret where it is drawn; [`AgentChatState::render_overlay_body`]
/// paints it as a highlighted blank.
const ASK_CARET: char = '\u{E000}';

/// UI state while answering an `AskUserQuestion` prompt.
///
/// Every question gets one more row after the agent's options: the user's
/// own answer (`custom`). Its index in `selected` is `options.len()`, and
/// it counts as an answer only when its text is not blank.
#[derive(Debug, Clone)]
pub struct AskUserQuestionState {
    pub questions: Vec<AskQuestion>,
    /// Selected option indices per question (multi-select uses a bitset via
    /// Vec). `options.len()` stands for the typed answer.
    pub selected: Vec<Vec<usize>>,
    pub focus_q: usize,
    /// The answer typed for each question.
    pub custom: Vec<TextInput>,
    /// The focused question's typed answer has the keyboard.
    pub typing: bool,
}

impl AskUserQuestionState {
    pub fn from_input(input: &serde_json::Value) -> Option<Self> {
        let arr = input.get("questions")?.as_array()?;
        if arr.is_empty() {
            return None;
        }
        let mut questions = Vec::new();
        for q in arr {
            let question = q.get("question")?.as_str()?.to_string();
            let header = q
                .get("header")
                .and_then(|h| h.as_str())
                .unwrap_or("")
                .to_string();
            let multi_select = q
                .get("multiSelect")
                .and_then(|m| m.as_bool())
                .unwrap_or(false);
            let options = q
                .get("options")
                .and_then(|o| o.as_array())
                .map(|opts| {
                    opts.iter()
                        .filter_map(|o| {
                            Some((
                                o.get("label")?.as_str()?.to_string(),
                                o.get("description")
                                    .and_then(|d| d.as_str())
                                    .unwrap_or("")
                                    .to_string(),
                            ))
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if options.is_empty() {
                continue;
            }
            questions.push(AskQuestion {
                question,
                header,
                multi_select,
                options,
            });
        }
        if questions.is_empty() {
            return None;
        }
        let selected = vec![Vec::new(); questions.len()];
        let custom = vec![TextInput::new(); questions.len()];
        Some(Self {
            questions,
            selected,
            focus_q: 0,
            custom,
            typing: false,
        })
    }

    /// Option number (1-based) of the typed-answer row of the focused question.
    pub fn custom_number(&self) -> usize {
        self.questions
            .get(self.focus_q)
            .map_or(1, |q| q.options.len() + 1)
    }

    fn custom_text(&self, qi: usize) -> Option<&str> {
        let q = self.questions.get(qi)?;
        if !self.selected.get(qi)?.contains(&q.options.len()) {
            return None;
        }
        let text = self.custom.get(qi)?.text.trim();
        (!text.is_empty()).then_some(text)
    }

    /// Word-wrapped rows for the focused question: `(text, is_selected)`.
    /// Continuation rows hang under the text they belong to.
    pub fn body_rows(&self, width: usize) -> Vec<(String, bool)> {
        let mut rows = Vec::new();
        let Some(q) = self.questions.get(self.focus_q) else {
            return rows;
        };
        let title = if q.header.is_empty() {
            format!("{}. {}", self.focus_q + 1, q.question)
        } else {
            format!("{}. [{}] {}", self.focus_q + 1, q.header, q.question)
        };
        rows.extend(
            wrap_indented(&title, width, " ", "    ")
                .into_iter()
                .map(|line| (line, false)),
        );
        for (oi, (label, desc)) in q.options.iter().enumerate() {
            let marked = self.selected[self.focus_q].contains(&oi);
            let mark = if marked { "●" } else { "○" };
            let text = if desc.is_empty() {
                format!("{mark} {}. {label}", oi + 1)
            } else {
                format!("{mark} {}. {label} — {desc}", oi + 1)
            };
            rows.extend(
                wrap_indented(&text, width, "  ", "       ")
                    .into_iter()
                    .map(|line| (line, marked)),
            );
        }
        // The user's own answer, always offered after the agent's options.
        let own = q.options.len();
        let marked = self.selected[self.focus_q].contains(&own);
        let mark = if marked { "●" } else { "○" };
        let input = &self.custom[self.focus_q];
        let text = if self.typing {
            let mut typed = input.text.clone();
            typed.insert(input.cursor_byte_offset(), ASK_CARET);
            format!("{mark} {}. {typed}", own + 1)
        } else if input.text.trim().is_empty() {
            format!("{mark} {}. Type your own answer", own + 1)
        } else {
            format!("{mark} {}. {}", own + 1, input.text)
        };
        rows.extend(
            wrap_indented(&text, width, "  ", "       ")
                .into_iter()
                .map(|line| (line, marked)),
        );
        rows
    }

    /// Toggle option `opt_idx` of the focused question. The index after the
    /// agent's options is the typed answer: it is selected (never toggled
    /// off) and takes the keyboard.
    pub fn toggle_option(&mut self, opt_idx: usize) {
        let Some(q) = self.questions.get(self.focus_q) else {
            return;
        };
        if opt_idx > q.options.len() {
            return;
        }
        let multi_select = q.multi_select;
        let own = opt_idx == q.options.len();
        let sel = &mut self.selected[self.focus_q];
        if own {
            if !multi_select {
                sel.clear();
            }
            if !sel.contains(&opt_idx) {
                sel.push(opt_idx);
            }
            self.typing = true;
        } else if multi_select {
            if let Some(pos) = sel.iter().position(|&i| i == opt_idx) {
                sel.remove(pos);
            } else {
                sel.push(opt_idx);
            }
        } else {
            *sel = vec![opt_idx];
        }
    }

    /// Give the keyboard back to the option keys. A blank typed answer is
    /// no answer, so its row is unselected.
    pub fn stop_typing(&mut self) {
        self.typing = false;
        let Some(q) = self.questions.get(self.focus_q) else {
            return;
        };
        let own = q.options.len();
        if self.custom[self.focus_q].text.trim().is_empty() {
            self.selected[self.focus_q].retain(|&i| i != own);
        }
    }

    /// The typed answer of the focused question, while it has the keyboard.
    pub fn typing_input(&mut self) -> Option<&mut TextInput> {
        if !self.typing {
            return None;
        }
        self.custom.get_mut(self.focus_q)
    }

    /// Whether question `qi` has an answer: an agent option, or a typed
    /// answer that is not blank.
    pub fn is_answered(&self, qi: usize) -> bool {
        let Some(q) = self.questions.get(qi) else {
            return false;
        };
        self.selected[qi].iter().any(|&i| i < q.options.len()) || self.custom_text(qi).is_some()
    }

    pub fn all_answered(&self) -> bool {
        (0..self.questions.len()).all(|qi| self.is_answered(qi))
    }

    /// Focus the first question without an answer, looking after the
    /// focused one first. False when every question has one.
    pub fn focus_next_unanswered(&mut self) -> bool {
        let n = self.questions.len();
        let next = (1..=n)
            .map(|step| (self.focus_q + step) % n)
            .find(|&qi| !self.is_answered(qi));
        match next {
            Some(qi) => {
                self.focus_q = qi;
                true
            }
            None => false,
        }
    }

    /// Build the `answers` map Claude expects (question text → label). A
    /// typed answer goes in as written, after any selected labels — the same
    /// value Claude Code's own "Other" answer gives.
    pub fn answers_map(&self) -> serde_json::Map<String, serde_json::Value> {
        let mut answers = serde_json::Map::new();
        for (qi, q) in self.questions.iter().enumerate() {
            let labels: Vec<String> = self.selected[qi]
                .iter()
                .filter_map(|&oi| q.options.get(oi).map(|(l, _)| l.clone()))
                .chain(self.custom_text(qi).map(str::to_string))
                .collect();
            let value = if q.multi_select {
                serde_json::Value::String(labels.join(", "))
            } else {
                serde_json::Value::String(labels.first().cloned().unwrap_or_default())
            };
            answers.insert(q.question.clone(), value);
        }
        answers
    }
}

/// A remote answer to an `AskUserQuestion` (§5.3): per question, the picked
/// option indices and, since protocol 1.13, the answer typed instead of or
/// beside them (blank = none).
#[derive(Clone, Copy, Debug)]
pub struct RemoteAskAnswers<'a> {
    pub selected: &'a [Vec<u32>],
    pub typed: Option<&'a [String]>,
}

#[cfg(test)]
impl<'a> RemoteAskAnswers<'a> {
    /// Option indices only — a client before 1.13.
    pub fn options(selected: &'a [Vec<u32>]) -> Self {
        Self {
            selected,
            typed: None,
        }
    }
}

/// Data for the `permission_closed` projection after an answer.
#[derive(Debug, Clone)]
pub struct PermissionClosedInfo {
    pub conv_id: String,
    pub request_id: String,
    pub allowed: bool,
}

/// Why a permission answer was refused (the request stays parked on
/// `Invalid`; `NoPending` means the id no longer names a live request —
/// the other side answered first).
#[derive(Debug, Clone)]
pub enum PermissionAnswerError {
    NoPending,
    Invalid(String),
}

/// Who issued a slash command. Policy and desktop-only UI affordances
/// branch on this; mutation semantics never do (Plan A §2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlashOrigin {
    Desktop,
    Remote,
}

impl std::fmt::Debug for PendingPermission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingPermission")
            .field("tool_name", &self.tool_name)
            .field("description", &self.description)
            .field("ask", &self.ask.is_some())
            .finish_non_exhaustive()
    }
}

/// Whether the next first-turn dispatch should re-inline the visible chat
/// transcript into the spilled prompt.
///
/// `is_first_turn` (from `SessionLedger::is_first_turn`) gates *bootstrap
/// context* — graph + memory blocks the agent needs because Claude has no
/// server-side session yet. That signal alone used to also gate transcript
/// inlining, which is what made `/reset` ineffective: the cached
/// `claude_session_id` got dropped, but the next turn cheerfully re-sent
/// every prior user/assistant turn, defeating the user's intent. This flag
/// splits the two concerns:
///
/// * `Auto` — default. Inline the transcript when it's a first turn (e.g.
///   on app launch or after rehydrate-from-disk where `--resume` may not
///   work yet).
/// * `Suppress` — skip transcript inlining on the next first turn, even
///   when bootstrap context is needed. Set by `/reset` and `/clear`.
///   Cleared back to `Auto` once a provider turn completes (Claude/Cursor
///   SystemInit, and `MessageComplete` for `deepseek:` / `dsh:` which never
///   emit SystemInit) so subsequent resets behave the same way. Pre-reset
///   turns stay out of replay via [`Conversation::replay_from_seq`].
/// * `Force` — reserved for callers that always want the transcript in;
///   not wired up today, but the explicit variant keeps the semantics
///   readable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TranscriptInlineMode {
    #[default]
    Auto,
    Suppress,
    /// Reserved variant: callers that want to *guarantee* transcript
    /// inlining regardless of `is_first_turn`. No call site sets this
    /// today; the variant exists so the read site in `side_panel.rs`
    /// has a stable shape and a future "include transcript anyway" toggle
    /// is a one-line change rather than a refactor.
    #[allow(dead_code)]
    Force,
}

/// One conversation (tab) in the chat panel.
#[derive(Debug)]
pub struct Conversation {
    pub id: String,
    /// Per-entity freshness token (Plan A §4.8): bumped whenever
    /// summary-visible state changes (title, model/effort/namespace,
    /// auto-approve, streaming transitions). `rename_conversation` /
    /// `reset_conversation` remote commands must present the current value.
    pub conv_revision: u64,
    /// Next `ChatMessage.seq` to assign — monotonic for the life of the
    /// conversation, never reset by `/compact` or `/reset` (§2.6).
    pub next_message_seq: u64,
    /// The newest line of [`AgentChatState::add_note_at`], or the record of a
    /// turn's background tasks. A system message that ends the turn does not
    /// replace it.
    kept_seq: Option<u64>,
    /// The user message that opened the turn. A command sent while the reply
    /// is written opens none.
    turn_seq: u64,
    pub title: String,
    pub messages: Vec<ChatMessage>,
    /// Per-conversation model override (None = use global default).
    pub model_override: Option<String>,
    /// Per-conversation effort level override (None = use global default).
    pub effort_override: Option<String>,
    /// Per-conversation memory namespace override (None = use workspace default).
    pub namespace_override: Option<String>,
    /// Whether this conversation is currently streaming a response.
    pub is_streaming: bool,
    /// Current activity description shown during streaming (e.g. "Thinking...", "Reading src/main.rs").
    pub streaming_status: String,
    /// When streaming started, for elapsed time display.
    pub streaming_started_at: Option<Instant>,
    /// Provider Task/Agent subagents still running after the parent
    /// turn emitted `result`. Shown in the chat transcript; also keeps
    /// the prompt locked via [`AgentChatState::active_conv_busy`].
    pub background_agents: Vec<BackgroundAgent>,
    /// Persistent auto-approve for this conversation (toggled via `/autoapprove`).
    pub auto_approve: bool,
    /// Pending permission request waiting for user approval (y/n).
    pub pending_permission: Option<PendingPermission>,
    /// Tool rules the user granted with `a` / `A` on a permission prompt —
    /// an exact tool name, or `mcp__<server>__*` for a whole MCP server.
    /// Matching requests are answered without parking. In memory only, like
    /// `auto_approve`; kept across `/reset`, cleared by `/permissions clear`.
    pub session_allowed_tools: Vec<String>,
    /// Same rule shape as `session_allowed_tools`, granted for the rest of
    /// the current prompt only (the remote "allow this MCP server" answer).
    /// Cleared when the next prompt is dispatched and by `/permissions clear`.
    pub turn_allowed_tools: Vec<String>,
    /// `p` on a permission prompt: answer every later request of the current
    /// prompt with allow — `Bash` and `acp` included, unlike the rules above.
    /// Questions still ask (they need answers), and so do egress `Network`
    /// asks (settings-owned network policy). Same lifetime as
    /// `turn_allowed_tools`.
    pub turn_allow_all: bool,
    /// Turn id assigned when the user message is dispatched. The same id
    /// ties prompt-time injection manifests to the completion extractor.
    pub pending_turn_id: Option<String>,
    /// Module path captured at dispatch time for scoped memory writes.
    pub pending_module_path: Option<String>,
    /// Workspace folder root the planner used for this dispatched turn —
    /// derived from the active buffer's path when one is open. The
    /// controller reads this back to hash `repo_id` against the same
    /// folder, so memory reads (planner) and writes (post-turn) land in
    /// the same per-folder DB. `None` means the active buffer was outside
    /// every workspace folder (or no buffer was open) and the primary
    /// workspace root was used.
    pub pending_focused_folder: Option<std::path::PathBuf>,
    /// One-shot flag toggled by `/workspace`. When `true`, the next
    /// dispatched turn ignores the focused folder and falls back to the
    /// workspace-wide default scope (`app.graph_workspace_root`). The
    /// flag self-clears after `send_chat_message` consumes it. Useful when
    /// the user knows the prompt is genuinely cross-folder and the
    /// active-buffer heuristic would narrow incorrectly.
    pub workspace_wide_next: bool,
    /// One-shot flag toggled by `/lite`. When `true`, the next dispatched
    /// turn skips outline, memory, and impact; keeps `<repo_topology>`.
    /// Self-clears after `send_chat_message` consumes it.
    pub lite_next: bool,
    /// One-shot flag toggled by `/no-inject`. Suppresses every bootstrap
    /// layer on the next dispatch (including topology).
    pub no_inject_next: bool,
    /// Accumulated per-layer arms from `/inject <layer>` before the next
    /// send. Merged across multiple `/inject` calls; consumed on dispatch.
    pub inject_arms_next: gaviero_core::context_planner::BootstrapArms,
    /// Per-conversation override of `agent.context.bootstrap` from settings.
    pub context_mode_override: Option<gaviero_core::context_planner::BootstrapMode>,
    /// Claude's session id, captured from the first turn's `SystemInit` event.
    /// Subsequent turns pass this back via `--resume <id>` so Claude keeps
    /// conversation memory server-side and we don't re-send history.
    pub claude_session_id: Option<String>,
    /// Per-conversation planner ledger (V9 §4 `SessionLedger`).
    ///
    /// **Lazily initialized** on the first send: the model isn't known until
    /// the user sends, and the `ProviderProfile` factory needs the model.
    /// Cleared on `reset_conversation` along with `claude_session_id`.
    /// M4 persists this across restarts via `pending_persisted_ledger`.
    pub session_ledger: Option<gaviero_core::context_planner::SessionLedger>,
    /// M4: on restore from disk, the persisted ledger lands here. The
    /// first send rehydrates [`session_ledger`] by calling
    /// `SessionLedger::from_persisted` with the current `ProviderProfile`,
    /// then runs `invalidate_if_fingerprint_changed` to drop the handle
    /// if the model/toolset has changed since the save. Consumed (taken)
    /// once rehydration runs.
    pub pending_persisted_ledger: Option<gaviero_core::context_planner::ledger::PersistedLedger>,
    /// Controls whether the visible chat transcript is re-inlined into the
    /// next first-turn prompt. See [`TranscriptInlineMode`].
    pub transcript_inline_mode: TranscriptInlineMode,
    /// Inclusive lower bound on [`ChatMessage::seq`] for host-side replay.
    /// `/reset` sets this to [`Self::next_message_seq`] so the visible
    /// pre-reset transcript stays in the panel but is never re-inlined —
    /// required for `deepseek:` (StatelessReplay) and `dsh:` (fresh ACP
    /// `session/new` each chat turn) after `Suppress` flips back to `Auto`.
    pub replay_from_seq: u64,
    /// Latest server-reported token usage for this conversation (Claude
    /// `result.usage` today). Updated once per turn from
    /// `Event::TurnTokenUsage`. `None` before the first turn completes,
    /// or for providers that don't surface usage.
    pub last_token_usage: Option<gaviero_core::acp::protocol::TokenUsage>,
    /// Accumulated API cost for the last turn (`Event::TurnCostUpdate`).
    pub last_turn_cost_usd: f64,
    /// Gaviero bootstrap measured on the last send (`TurnBootstrapMeasured`):
    /// topology, graph outline, memory block, `@file` refs. Zero on follow-up
    /// turns that skip bootstrap.
    pub last_bootstrap_tokens: usize,
    /// Bootstrap arms that produced [`last_bootstrap_tokens`].
    pub last_bootstrap_arms: gaviero_core::context_planner::BootstrapArms,
    /// Memory injection size from the last `ChatMemoryInjected` event.
    pub last_memory_injection_tokens: usize,
    /// What `/handoff` carried into the fresh provider session (the kept
    /// exchanges, rendered). Sent with the prompt whenever the planner would
    /// re-inline the transcript; cleared by `/reset`.
    pub carried_context: Option<String>,
    /// `/add-dir` grants: absolute folders outside the workspace this
    /// conversation's agent may read (read-only). Passed to every provider
    /// session as `AgentOptions::session_read_folders`; persisted with the
    /// conversation; kept across `/reset`, `/clear` and `/handoff`, removed
    /// only by `/remove-dir`.
    pub session_read_folders: Vec<std::path::PathBuf>,
    /// `/reset` (also `/clear`, `/handoff`) happened since the last turn
    /// started: the next turn's HISTORY `turn_start` carries `after_reset`,
    /// where the Overview recap's "since the last reset" begins. One-shot,
    /// taken by [`Self::take_reset_mark`]; not persisted.
    pub reset_mark: bool,
}

impl Conversation {
    /// Whether a reset happened since the last turn started; clears it.
    pub fn take_reset_mark(&mut self) -> bool {
        std::mem::take(&mut self.reset_mark)
    }

    /// Fresh conversation with a caller-supplied id and title.
    ///
    /// The single construction path for conversations that do not come from
    /// disk — `new_conversation` generates the id, journal replay reuses the
    /// id the crashed session had so a later save lines up with the journal
    /// instead of forking a duplicate.
    pub fn new(id: String, title: String) -> Self {
        Self {
            id,
            conv_revision: 1,
            next_message_seq: 1,
            kept_seq: None,
            turn_seq: 0,
            title,
            messages: Vec::new(),
            model_override: None,
            effort_override: None,
            namespace_override: None,
            is_streaming: false,
            streaming_status: String::new(),
            streaming_started_at: None,
            background_agents: Vec::new(),
            auto_approve: false,
            pending_permission: None,
            session_allowed_tools: Vec::new(),
            turn_allowed_tools: Vec::new(),
            turn_allow_all: false,
            pending_turn_id: None,
            pending_module_path: None,
            pending_focused_folder: None,
            workspace_wide_next: false,
            lite_next: false,
            no_inject_next: false,
            inject_arms_next: gaviero_core::context_planner::BootstrapArms::none(),
            context_mode_override: None,
            claude_session_id: None,
            session_ledger: None,
            pending_persisted_ledger: None,
            transcript_inline_mode: TranscriptInlineMode::Auto,
            replay_from_seq: 0,
            last_token_usage: None,
            last_turn_cost_usd: 0.0,
            last_bootstrap_tokens: 0,
            last_bootstrap_arms: gaviero_core::context_planner::BootstrapArms::none(),
            last_memory_injection_tokens: 0,
            carried_context: None,
            session_read_folders: Vec::new(),
            reset_mark: false,
        }
    }

    /// Claude/Cursor restore `Auto` from SystemInit. `deepseek:` and `dsh:`
    /// never emit that event, so the first completed post-reset turn is what
    /// re-arms follow-up replay (still gated by [`Self::replay_from_seq`]).
    pub fn restore_transcript_inline(&mut self) {
        if self.transcript_inline_mode == TranscriptInlineMode::Suppress {
            self.transcript_inline_mode = TranscriptInlineMode::Auto;
        }
    }

    /// Push a message, assigning its monotonic `seq` (§2.6). The single
    /// construction path for live messages — direct `ChatMessage {}`
    /// literals outside restore/compact keep-list handling are a bug.
    pub fn push_message(&mut self, role: ChatRole, content: String, tool_calls: Vec<String>) {
        self.push_message_at(
            role,
            content,
            tool_calls,
            gaviero_core::session_state::now_unix(),
        );
    }

    /// Push a message carrying an explicit `timestamp` (Unix seconds) instead
    /// of stamping it "now". Used by journal replay, where the prompt was
    /// actually issued before the crash — stamping it at replay time would
    /// date every recovered prompt to the restart.
    pub fn push_message_at(
        &mut self,
        role: ChatRole,
        content: String,
        tool_calls: Vec<String>,
        timestamp: u64,
    ) {
        let seq = self.next_message_seq;
        self.next_message_seq += 1;
        self.messages.push(ChatMessage {
            seq,
            role,
            content,
            tool_calls,
            timestamp,
            kept: false,
            open_markers: BTreeSet::new(),
            turn_id: None,
        });
    }

    /// The reply being written. Notes and commands that came meanwhile stand
    /// below it: a second bubble would repeat its text once the reply is
    /// finished.
    fn open_reply(&mut self) -> Option<&mut ChatMessage> {
        let turn_seq = self.turn_seq;
        self.messages
            .iter_mut()
            .rfind(|m| m.role == ChatRole::Assistant)
            .filter(|m| m.seq > turn_seq)
    }

    /// Bump the per-entity freshness token after a summary-visible change
    /// (§4.8). Callers that project `conversation_state_changed` read the
    /// bumped value in the same transition.
    pub fn bump_revision(&mut self) {
        self.conv_revision += 1;
    }

    pub fn has_running_background_agents(&self) -> bool {
        self.background_agents.iter().any(|a| !a.finished)
    }

    /// [`Self::replay_from_seq`] as an index into `messages`, for saving:
    /// restore renumbers `seq` from 1, so the seq itself would not survive.
    /// `None` when replay starts at the first message.
    pub fn replay_from_index(&self) -> Option<usize> {
        self.messages
            .iter()
            .position(|m| m.seq >= self.replay_from_seq)
            .or((self.replay_from_seq > 0).then_some(self.messages.len()))
            .filter(|&i| i > 0)
    }

    /// Message indices of the exchange that holds message `i`: from the
    /// user prompt that opened it up to (not including) the next prompt.
    /// Messages before the first prompt form their own exchange.
    fn exchange_range(&self, i: usize) -> std::ops::Range<usize> {
        let start = self.messages[..=i]
            .iter()
            .rposition(|m| m.role == ChatRole::User)
            .unwrap_or(0);
        let end = self.messages[i + 1..]
            .iter()
            .position(|m| m.role == ChatRole::User)
            .map_or(self.messages.len(), |p| i + 1 + p);
        start..end
    }

    /// Mark or unmark the whole exchange holding message `i` for
    /// `/handoff`. Only its prompt and answers carry; system notes never
    /// do. Returns the new state, `None` when `i` is out of range.
    pub fn toggle_keep_exchange(&mut self, i: usize) -> Option<bool> {
        if i >= self.messages.len() {
            return None;
        }
        let range = self.exchange_range(i);
        let carries = |m: &ChatMessage| m.role != ChatRole::System;
        let keep = !self.messages[range.clone()]
            .iter()
            .filter(|m| carries(m))
            .any(|m| m.kept);
        for m in self.messages[range].iter_mut().filter(|m| carries(m)) {
            m.kept = keep;
        }
        self.bump_revision();
        Some(keep)
    }

    /// The kept exchanges, oldest first: `(prompt, answers)` per exchange.
    fn kept_exchanges(&self) -> Vec<(Option<&str>, Vec<&str>)> {
        let mut out: Vec<(Option<&str>, Vec<&str>)> = Vec::new();
        let mut open = false;
        for m in &self.messages {
            match m.role {
                ChatRole::User => {
                    open = m.kept;
                    if open {
                        out.push((Some(m.content.as_str()), Vec::new()));
                    }
                }
                ChatRole::Assistant if m.kept => {
                    if !open {
                        out.push((None, Vec::new()));
                        open = true;
                    }
                    if let Some(last) = out.last_mut() {
                        last.1.push(m.content.as_str());
                    }
                }
                _ => {}
            }
        }
        out
    }

    /// Render the kept exchanges verbatim — never truncated, unlike host
    /// replay (2,000 chars per message) — as the block `/handoff` carries.
    /// `None` when nothing is kept.
    pub fn render_kept_exchanges(&self) -> Option<(String, usize)> {
        let exchanges = self.kept_exchanges();
        if exchanges.is_empty() {
            return None;
        }
        let mut body = String::from(
            "<carried_context>\nThe user carried these exchanges over from earlier in this \
             conversation; everything else from it was left out on purpose.\n",
        );
        for (n, (prompt, answers)) in exchanges.iter().enumerate() {
            body.push_str(&format!("\n<exchange n=\"{}\">\n", n + 1));
            if let Some(prompt) = prompt {
                body.push_str(&format!("<user>\n{}\n</user>\n", prompt.trim()));
            }
            for answer in answers {
                body.push_str(&format!("<assistant>\n{}\n</assistant>\n", answer.trim()));
            }
            body.push_str("</exchange>\n");
        }
        body.push_str("</carried_context>");
        Some((body, exchanges.len()))
    }

    /// End every still-running background task with `status` (the host
    /// stopped the turn, e.g. on cancel) so the summary says so.
    pub fn stop_background_agents(&mut self, status: &str, reason: &str) {
        let now = std::time::Instant::now();
        for agent in self.background_agents.iter_mut().filter(|a| !a.finished) {
            agent.finished = true;
            agent.status = status.to_string();
            agent.summary = reason.to_string();
            agent.finished_at = Some(now);
        }
    }

    /// Clear the turn's background tasks, leaving a System message that
    /// lists each one and how it ended — the live list disappears with the
    /// turn, so this is the record of what ran in the background.
    fn close_background_agents(&mut self) {
        if self.background_agents.is_empty() {
            return;
        }
        self.stop_background_agents("stopped", "still running when the turn ended");
        let lines: Vec<String> = self
            .background_agents
            .drain(..)
            .map(|a| a.display_line())
            .collect();
        let header = if lines.len() == 1 {
            "Background task this turn:".to_string()
        } else {
            format!("Background tasks this turn ({}):", lines.len())
        };
        self.push_message(
            ChatRole::System,
            format!("{header}\n{}", lines.join("\n")),
            Vec::new(),
        );
        self.kept_seq = self.messages.last().map(|m| m.seq);
    }
}

/// One background task (provider subagent or background shell command)
/// attached to a conversation's running turn.
#[derive(Debug, Clone)]
pub struct BackgroundAgent {
    pub id: String,
    pub description: String,
    pub finished: bool,
    /// How it ended (`completed`, `failed`, `killed`, `stopped`,
    /// `cancelled`, `detached`, …); empty while running.
    pub status: String,
    /// The provider's summary or the reason it was stopped.
    pub summary: String,
    pub started_at: std::time::Instant,
    pub finished_at: Option<std::time::Instant>,
}

impl BackgroundAgent {
    fn elapsed(&self) -> std::time::Duration {
        self.finished_at
            .unwrap_or_else(std::time::Instant::now)
            .duration_since(self.started_at)
    }

    /// `• search papers (12s)` while running, `✓ search papers — completed
    /// (42s)` / `✗ … — killed: parent process exited (3s)` once ended.
    pub fn display_line(&self) -> String {
        let elapsed = format_elapsed(self.elapsed());
        if !self.finished {
            return format!("• {} ({elapsed})", self.description);
        }
        let mark = if self.status == "completed" {
            "✓"
        } else {
            "✗"
        };
        let status = if self.status.is_empty() {
            "finished"
        } else {
            self.status.as_str()
        };
        let reason = self.summary.lines().next().unwrap_or("").trim();
        if reason.is_empty() || self.status == "completed" {
            format!("{mark} {} — {status} ({elapsed})", self.description)
        } else {
            let mut reason: String = reason.chars().take(120).collect();
            if self.summary.chars().count() > 120 {
                reason.push('…');
            }
            format!(
                "{mark} {} — {status}: {reason} ({elapsed})",
                self.description
            )
        }
    }
}

fn format_elapsed(d: std::time::Duration) -> String {
    let secs = d.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m{}s", secs / 60, secs % 60)
    }
}

/// Context-window pressure shown in the status bar and `/context`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextBarSource {
    /// `last_token_usage.prefix_tokens()` from the provider (Claude/Cursor).
    ProviderPrefix,
    /// Transcript + last bootstrap + hidden provider overhead (Codex exec, pre-result).
    CompositeEstimate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextPressure {
    pub tokens: usize,
    pub pct: usize,
    pub source: ContextBarSource,
    pub transcript_tokens: usize,
    pub bootstrap_tokens: usize,
    pub hidden_overhead_tokens: usize,
}

impl ContextPressure {
    pub fn is_approximate(self) -> bool {
        self.source == ContextBarSource::CompositeEstimate
    }
}

/// Global agent settings read from workspace settings.
#[derive(Debug, Clone)]
pub struct AgentSettings {
    pub model: String,
    pub effort: String,
    pub max_tokens: u32,
    pub ollama_base_url: String,
    /// The namespace to write memories to.
    pub write_namespace: String,
    /// Namespaces to search when reading (always includes write_namespace).
    pub read_namespaces: Vec<String>,
    /// Token budget for graph-based source-code context injection. 0 disables graph context.
    pub graph_budget_tokens: usize,
    /// PUSH→PULL Phase 1 thin-anchor outline budget for strong providers
    /// (`agent.anchorBudgetTokens`). The default first turn injects an outline
    /// at this budget and lets the model pull bodies via the MCP tools.
    pub anchor_budget_tokens: usize,
    /// Default chat bootstrap mode (`agent.context.bootstrap`).
    pub bootstrap_mode: gaviero_core::context_planner::BootstrapMode,
    /// PUSH→PULL Phase 4 tier override (`agent.bootstrapTier`). Empty = derive
    /// the tier from provider capabilities; `"strong"` / `"smalllocal"` force it.
    pub bootstrap_tier_override: String,
}

impl Default for AgentSettings {
    fn default() -> Self {
        Self {
            model: "claude:sonnet".to_string(),
            effort: "off".to_string(),
            max_tokens: 16384,
            ollama_base_url: "http://localhost:11434".to_string(),
            write_namespace: "default".to_string(),
            read_namespaces: vec!["default".to_string()],
            graph_budget_tokens: 12_000,
            anchor_budget_tokens: 1_200,
            bootstrap_mode: gaviero_core::context_planner::BootstrapMode::Auto,
            bootstrap_tier_override: String::new(),
        }
    }
}

/// One transcript row: styled segments, the index of the message it belongs
/// to (`None` for separators and the busy indicator), and how copy turns the
/// row back into text.
type TranscriptLine = (
    Vec<crate::panels::chat_markdown::StyledSegment>,
    Option<usize>,
    crate::panels::chat_markdown::RowCopy,
);

/// A row's plain text, as mouse selection and copy see it.
fn line_text(segments: &[crate::panels::chat_markdown::StyledSegment]) -> String {
    segments.iter().map(|s| s.text.as_str()).collect()
}

/// The active conversation's transcript, laid out once per message.
///
/// Laying out every message on every frame cost ~30 ms for a 760-message
/// conversation (markdown + wrap), ~140 ms once the CPU throttles, and the
/// panel repaints on every keystroke. A message is laid out again only when
/// something its layout reads changes: role, `kept`, timestamp, content, its
/// open tool-call markers, or the panel width. A change to message `k`
/// re-lays out `k..`; streaming only ever touches the last message.
#[derive(Default)]
struct ChatLineCache {
    conv_id: String,
    width: usize,
    /// Per laid-out message, in transcript order.
    entries: Vec<CachedMessage>,
    /// Rows that come from messages; the busy indicator is appended after
    /// these each frame and cut off again by the next sync.
    message_lines: usize,
    lines: Vec<TranscriptLine>,
    /// `Pictures::epoch` and `Pictures::generation` it was laid out at.
    picture_epoch: u64,
    picture_generation: u64,
}

/// What a message's layout was built from, and where its rows start.
struct CachedMessage {
    role: ChatRole,
    kept: bool,
    timestamp: u64,
    /// A copy, so a change is caught by comparison (a memcmp per frame) rather
    /// than by trusting every mutation site to bump a revision.
    content: String,
    open_markers: BTreeSet<usize>,
    start: usize,
    /// One of its pictures was still being made.
    waiting: bool,
}

impl CachedMessage {
    fn matches(&self, msg: &ChatMessage) -> bool {
        self.role == msg.role
            && self.kept == msg.kept
            && self.timestamp == msg.timestamp
            && self.content == msg.content
            && self.open_markers == msg.open_markers
    }
}

impl std::fmt::Debug for ChatLineCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChatLineCache")
            .field("conv_id", &self.conv_id)
            .field("width", &self.width)
            .field("messages", &self.entries.len())
            .field("lines", &self.lines.len())
            .finish()
    }
}

#[derive(Debug)]
pub struct AgentChatState {
    /// All conversations for this workspace.
    pub conversations: Vec<Conversation>,
    /// Index of the active conversation.
    pub active_conv: usize,

    pub text_input: TextInput,
    /// User-resized input area height (0 = auto-size from content).
    pub input_area_rows: u16,
    /// `(rows, draft)` last written to session state. The tick loop flushes
    /// when the live composer diverges, so a crash can still restore them.
    composer_persisted: (u16, String),
    /// When the live composer first diverged from [`Self::composer_persisted`].
    composer_dirty_since: Option<std::time::Instant>,
    pub scroll_offset: usize,
    /// When true, the next render pass will snap scroll to the bottom.
    pub scroll_pinned_to_bottom: bool,
    /// Current position in history (None = new input, Some(idx) = browsing user messages).
    pub history_index: Option<usize>,
    /// Stashed current input when browsing history.
    pub history_stash: String,
    /// When true, the input field is editing the conversation title instead of a chat message.
    pub renaming: bool,
    pub autocomplete: FileAutocomplete,
    /// Files attached to the next message.
    pub attachments: Vec<Attachment>,
    /// Screen hit regions for attachment-bar close (`x`) buttons, rebuilt
    /// each render. Absolute terminal coordinates.
    pub attachment_close_hits: Vec<AttachmentCloseHit>,

    /// Global agent settings (from workspace config).
    pub agent_settings: AgentSettings,

    /// When true, user is browsing messages to copy content.
    pub browse_mode: bool,
    /// Index of the currently highlighted message (into active conversation's messages).
    pub browsed_msg: usize,
    /// Cached model options discovered from provider tooling (lazily populated).
    cli_model_options: Option<Vec<String>>,
    /// Tick counter for spinner animation (incremented on each Event::Tick while streaming).
    pub tick_count: u64,

    /// Cached rendered line texts (set during render) for mouse text selection.
    /// Each entry is (text, message_index) where message_index groups lines from the same message.
    pub rendered_lines_cache: Vec<(String, Option<usize>)>,
    /// Styled rows behind `rendered_lines_cache`, laid out incrementally.
    line_cache: ChatLineCache,
    /// Cached conversation area rect (set during render).
    pub conv_area_cache: Option<Rect>,
    /// Cached prompt-input area rect (set during render) for mouse wheel hit-testing.
    pub input_area_cache: Option<Rect>,
    /// Text selection anchor: (rendered_line_index, char_index).
    pub text_sel_anchor: Option<(usize, usize)>,
    /// Text selection end: (rendered_line_index, char_index).
    pub text_sel_end: Option<(usize, usize)>,
    /// Whether mouse is currently dragging to select chat text.
    pub chat_dragging: bool,
    /// Destination of the transcript link under the mouse pointer, painted
    /// with the hover style (set from mouse motion, cleared on scroll).
    pub hovered_href: Option<String>,
    /// Whether mouse is dragging a selection inside the prompt input.
    pub input_dragging: bool,
    /// Sticky column for Up/Down inside the prompt: `(cursor, column)` recorded
    /// when the cursor moved vertically. The cursor index is part of the key, so
    /// any other movement (typing, arrows) invalidates the goal by itself.
    input_goal_col: Option<(usize, usize)>,
    /// Keyboard cursor line index into rendered_lines_cache, for Shift+Arrow selection.
    pub chat_output_kb_cursor: Option<usize>,
    /// When true, the user has manually scrolled during streaming, so auto-scroll is paused.
    pub user_scrolled_during_stream: bool,
    /// When true, the next prompt will be sent with `--dangerously-skip-permissions`.
    /// Toggled with Alt+Y. Resets to false after the message is sent.
    pub auto_approve_next: bool,
    /// Context windows the providers reported, keyed by model spec
    /// (`claude:opus` → 1,000,000). Every chat on that model uses it, ahead
    /// of the static per-provider table.
    reported_context_windows: std::collections::HashMap<String, usize>,
}

impl AgentChatState {
    pub fn new() -> Self {
        let conv = Conversation {
            id: gaviero_core::session_state::new_conversation_id(),
            conv_revision: 1,
            next_message_seq: 1,
            kept_seq: None,
            turn_seq: 0,
            title: "New Chat".to_string(),
            messages: Vec::new(),
            model_override: None,
            effort_override: None,
            namespace_override: None,
            is_streaming: false,
            streaming_status: String::new(),
            streaming_started_at: None,
            background_agents: Vec::new(),
            auto_approve: false,
            pending_permission: None,
            session_allowed_tools: Vec::new(),
            turn_allowed_tools: Vec::new(),
            turn_allow_all: false,
            pending_turn_id: None,
            pending_module_path: None,
            pending_focused_folder: None,
            workspace_wide_next: false,
            lite_next: false,
            no_inject_next: false,
            inject_arms_next: gaviero_core::context_planner::BootstrapArms::none(),
            context_mode_override: None,
            claude_session_id: None,
            session_ledger: None,
            pending_persisted_ledger: None,
            transcript_inline_mode: TranscriptInlineMode::Auto,
            replay_from_seq: 0,
            last_token_usage: None,
            last_turn_cost_usd: 0.0,
            last_bootstrap_tokens: 0,
            last_bootstrap_arms: gaviero_core::context_planner::BootstrapArms::none(),
            last_memory_injection_tokens: 0,
            carried_context: None,
            session_read_folders: Vec::new(),
            reset_mark: false,
        };
        Self {
            conversations: vec![conv],
            active_conv: 0,
            text_input: TextInput::new(),
            input_area_rows: 0,
            composer_persisted: (0, String::new()),
            composer_dirty_since: None,
            scroll_offset: 0,
            scroll_pinned_to_bottom: false,
            history_index: None,
            history_stash: String::new(),
            autocomplete: FileAutocomplete::new(),
            attachments: Vec::new(),
            attachment_close_hits: Vec::new(),
            renaming: false,
            agent_settings: AgentSettings::default(),
            browse_mode: false,
            browsed_msg: 0,
            cli_model_options: None,
            tick_count: 0,
            rendered_lines_cache: Vec::new(),
            line_cache: ChatLineCache::default(),
            conv_area_cache: None,
            input_area_cache: None,
            text_sel_anchor: None,
            text_sel_end: None,
            chat_dragging: false,
            hovered_href: None,
            input_dragging: false,
            input_goal_col: None,
            chat_output_kb_cursor: None,
            user_scrolled_during_stream: false,
            auto_approve_next: false,
            reported_context_windows: std::collections::HashMap::new(),
        }
    }

    /// Get model options from provider tooling (cached after first call).
    pub(crate) fn model_options(&mut self) -> &[String] {
        if self.cli_model_options.is_none() {
            let mut options = gaviero_core::acp::session::discover_model_options();
            // Always offer the canonical Claude aliases, even when the CLI is
            // absent or its `--help` text drifts and discovery comes back
            // empty. Merged (not replacing) so discovered full model names
            // still surface.
            for alias in gaviero_core::swarm::backend::shared::CLAUDE_MODEL_ALIASES {
                let spec = format!("claude:{alias}");
                if !options.iter().any(|opt| opt == &spec) {
                    options.push(spec);
                }
            }
            // The installed CLI's catalog, or the static list if it can't be asked.
            for spec in gaviero_core::acp::session::discover_codex_model_options() {
                if !options.iter().any(|opt| opt == &spec) {
                    options.push(spec);
                }
            }
            for cursor_model in gaviero_core::acp::session::discover_cursor_model_options() {
                if !options.iter().any(|opt| opt == &cursor_model) {
                    options.push(cursor_model);
                }
            }
            // agy lists its catalog only inside an ACP session (a short
            // handshake, no model call); its default model when it can't be asked.
            for agy_model in
                gaviero_core::agent_session::agent_client_protocol::agy::discover_agy_model_options()
            {
                if !options.iter().any(|opt| opt == &agy_model) {
                    options.push(agy_model);
                }
            }
            for deepseek_model in gaviero_core::swarm::backend::shared::DEEPSEEK_API_MODELS {
                let spec = format!("deepseek:{deepseek_model}");
                if !options.iter().any(|opt| opt == &spec) {
                    options.push(spec);
                }
                let dsh = format!("dsh:{deepseek_model}");
                if !options.iter().any(|opt| opt == &dsh) {
                    options.push(dsh);
                }
            }
            let ollama_example = "ollama:qwen2.5-coder:7b".to_string();
            if !options.iter().any(|opt| opt == &ollama_example) {
                options.push(ollama_example);
            }
            // Until the server has said what it offers
            // ([`Self::set_llamacpp_models`]).
            let llamacpp_example = LLAMACPP_ANY_MODEL.to_string();
            if !options.iter().any(|opt| opt == &llamacpp_example) {
                options.push(llamacpp_example);
            }
            self.cli_model_options = Some(options);
        }
        self.cli_model_options.as_deref().unwrap_or(&[])
    }

    /// Put `specs`, the models of the user's llama.cpp server, in the place of
    /// the `llamacpp:` entries known so far, also in a `/model` list that is
    /// open. Empty: they are not known (any more).
    pub(crate) fn set_llamacpp_models(&mut self, mut specs: Vec<String>) {
        if specs.is_empty() {
            specs.push(LLAMACPP_ANY_MODEL.to_string());
        }
        let mut options = self.model_options().to_vec();
        options.retain(|spec| !spec.starts_with("llamacpp:"));
        options.extend(specs);
        self.update_model_autocomplete_matches(&options);
        self.cli_model_options = Some(options);
    }

    /// The list [`Self::model_options`] gives, without asking any provider.
    #[cfg(test)]
    pub(crate) fn preset_model_options(&mut self, specs: &[&str]) {
        self.cli_model_options = Some(specs.iter().map(|spec| spec.to_string()).collect());
    }

    /// Active conversation accessor guarded by the state invariant:
    /// `active_conv` must always point to an existing conversation.
    pub fn active_conversation(&self) -> &Conversation {
        self.conversations
            .get(self.active_conv)
            .expect("active_conv out of bounds; invariant broken (no active conversation at index)")
    }

    /// Mutable active conversation accessor guarded by the same invariant.
    pub fn active_conversation_mut(&mut self) -> &mut Conversation {
        self.conversations
            .get_mut(self.active_conv)
            .expect("active_conv out of bounds; invariant broken (no active conversation at index)")
    }

    /// ID of the active conversation.
    pub fn active_conversation_id(&self) -> &str {
        &self.active_conversation().id
    }

    /// Is the active conversation currently streaming?
    pub fn active_conv_streaming(&self) -> bool {
        self.active_conversation().is_streaming
    }

    /// Streaming or waiting on background Task/Agent subagents.
    /// Used to lock the prompt so a second user turn cannot race the first.
    pub fn active_conv_busy(&self) -> bool {
        let conv = self.active_conversation();
        conv.is_streaming || conv.has_running_background_agents()
    }

    /// Is the active conversation waiting for a permission decision?
    pub fn active_conv_pending_permission(&self) -> bool {
        self.active_conversation().pending_permission.is_some()
    }

    /// Store a pending permission request on the named conversation.
    pub fn set_pending_permission(&mut self, conv_id: &str, perm: PendingPermission) {
        if let Some(idx) = self.find_conv_idx(conv_id) {
            self.conversations[idx].pending_permission = Some(perm);
        }
    }

    /// Whether conversation `idx` already granted `tool_name` for the
    /// session or for the current prompt. Never true for an
    /// `AskUserQuestion`-shaped input — a question needs its answers, not a
    /// standing yes.
    pub fn session_allows_at(
        &self,
        idx: usize,
        tool_name: &str,
        input: &serde_json::Value,
    ) -> bool {
        self.conversations.get(idx).is_some_and(|conv| {
            AskUserQuestionState::from_input(input).is_none()
                && ((conv.turn_allow_all && turn_allow_all_covers(tool_name))
                    || session_rules_allow(&conv.session_allowed_tools, tool_name)
                    || session_rules_allow(&conv.turn_allowed_tools, tool_name))
        })
    }

    /// `p` on the active conversation's pending request: allow every later
    /// request until the next prompt is dispatched. Returns `false` (and
    /// grants nothing) when the request doesn't offer it. Answering the
    /// request stays with the caller, through the shared reducer.
    pub fn grant_active_permission_for_turn_all(&mut self) -> bool {
        let conv = self.active_conversation_mut();
        let offered = conv
            .pending_permission
            .as_ref()
            .is_some_and(PendingPermission::turn_allow_all_offered);
        if offered {
            conv.turn_allow_all = true;
        }
        offered
    }

    /// The `mcp__<server>__*` rule a turn grant on conversation `idx`'s
    /// pending request would add, or `None` when that request is not an
    /// MCP tool call that can be granted server-wide.
    pub fn turn_grant_rule_at(&self, idx: usize) -> Option<String> {
        self.conversations
            .get(idx)?
            .pending_permission
            .as_ref()?
            .session_rule(true)
    }

    /// Record `rule` for the rest of conversation `idx`'s current prompt.
    pub fn grant_for_turn_at(&mut self, idx: usize, rule: String) {
        if let Some(conv) = self.conversations.get_mut(idx)
            && !conv.turn_allowed_tools.contains(&rule)
        {
            conv.turn_allowed_tools.push(rule);
        }
    }

    /// Record `rule` for the rest of conversation `idx`'s session (the
    /// remote `a` / `A` answer).
    pub fn grant_for_session_at(&mut self, idx: usize, rule: String) {
        if let Some(conv) = self.conversations.get_mut(idx)
            && !conv.session_allowed_tools.contains(&rule)
        {
            conv.session_allowed_tools.push(rule);
        }
    }

    /// Allow every later request of conversation `idx` until its next
    /// prompt (the remote `p` answer). The caller checks
    /// [`PendingPermission::turn_allow_all_offered`] first.
    pub fn grant_turn_all_at(&mut self, idx: usize) {
        if let Some(conv) = self.conversations.get_mut(idx) {
            conv.turn_allow_all = true;
        }
    }

    /// Record the `a` / `A` grant for the active conversation's pending
    /// request and return the rule, or `None` when it can't be granted for
    /// the session. Answering the request stays with the caller, through
    /// the shared reducer.
    pub fn grant_active_permission_for_session(&mut self, server_wide: bool) -> Option<String> {
        let conv = self.active_conversation_mut();
        let rule = conv
            .pending_permission
            .as_ref()?
            .session_rule(server_wide)?;
        if !conv.session_allowed_tools.contains(&rule) {
            conv.session_allowed_tools.push(rule.clone());
        }
        Some(rule)
    }

    // NOTE: there is deliberately no `respond_active_permission` helper.
    // Answering must also project `permission_closed`, so the only desktop
    // entry point is `app::remote::desktop_answer_active_permission`, which
    // wraps `respond_permission_at` and emits the frame (invariant 3: one
    // implementation of each mutation's semantics).

    /// Conversation index holding the pending permission with `request_id`.
    pub fn find_permission_conv(&self, request_id: &str) -> Option<usize> {
        self.conversations.iter().position(|c| {
            c.pending_permission
                .as_ref()
                .is_some_and(|p| p.request_id == request_id)
        })
    }

    /// Answer the pending permission on conversation `idx` and clear it.
    ///
    /// `answers` is the remote path's per-question selected option indices
    /// and typed answers (§5.3): validated against the parked
    /// `AskUserQuestion`, then the tool input is rebuilt through the SAME
    /// `answers_map` path the desktop uses — remote and desktop produce
    /// byte-identical `updated_input`. A permission decision can never carry
    /// a different tool input than the one displayed. `None` uses the ask
    /// state's current UI selections (desktop path).
    pub fn respond_permission_at(
        &mut self,
        idx: usize,
        allow: bool,
        answers: Option<RemoteAskAnswers<'_>>,
        deny_message: Option<&str>,
    ) -> Result<PermissionClosedInfo, PermissionAnswerError> {
        let Some(conv) = self.conversations.get_mut(idx) else {
            return Err(PermissionAnswerError::NoPending);
        };
        let Some(perm) = conv.pending_permission.as_mut() else {
            return Err(PermissionAnswerError::NoPending);
        };

        // §5.3 validation happens BEFORE the request is consumed, so an
        // invalid remote answer leaves the request parked for a retry.
        if allow {
            match (perm.ask.as_mut(), answers) {
                (None, Some(_)) => {
                    return Err(PermissionAnswerError::Invalid(
                        "answers are only valid for AskUserQuestion permissions".into(),
                    ));
                }
                (Some(ask), Some(RemoteAskAnswers { selected: answers, typed })) => {
                    if answers.len() != ask.questions.len() {
                        return Err(PermissionAnswerError::Invalid(format!(
                            "expected {} answer group(s), got {}",
                            ask.questions.len(),
                            answers.len()
                        )));
                    }
                    if let Some(typed) = typed
                        && typed.len() != ask.questions.len()
                    {
                        return Err(PermissionAnswerError::Invalid(format!(
                            "expected {} typed answer(s), got {}",
                            ask.questions.len(),
                            typed.len()
                        )));
                    }
                    // The typed answer of question `qi`, when it is not blank.
                    let typed_at = |qi: usize| {
                        typed
                            .and_then(|t| t.get(qi))
                            .map(|text| text.trim())
                            .filter(|text| !text.is_empty())
                    };
                    for (qi, (question, selection)) in
                        ask.questions.iter().zip(answers.iter()).enumerate()
                    {
                        if selection
                            .iter()
                            .any(|&i| i as usize >= question.options.len())
                        {
                            return Err(PermissionAnswerError::Invalid(format!(
                                "answer index out of range for question {}",
                                qi + 1
                            )));
                        }
                        // A typed answer counts as one selection, as the
                        // desktop's "type your own answer" row does.
                        let count = selection.len() + usize::from(typed_at(qi).is_some());
                        if !question.multi_select && count != 1 {
                            return Err(PermissionAnswerError::Invalid(format!(
                                "question {} requires exactly one selection",
                                qi + 1
                            )));
                        }
                        if count == 0 {
                            return Err(PermissionAnswerError::Invalid(format!(
                                "question {} has no selection",
                                qi + 1
                            )));
                        }
                    }
                    ask.typing = false;
                    for (qi, provided) in answers.iter().enumerate() {
                        let mut sel: Vec<usize> = provided.iter().map(|&i| i as usize).collect();
                        if let Some(text) = typed_at(qi) {
                            sel.push(ask.questions[qi].options.len());
                            ask.custom[qi] = TextInput::with_text(text.to_string());
                        }
                        ask.selected[qi] = sel;
                    }
                }
                (Some(ask), None) => {
                    if !ask.all_answered() {
                        return Err(PermissionAnswerError::Invalid(
                            "not every question has a selection".into(),
                        ));
                    }
                }
                (None, None) => {}
            }
        }

        let perm = conv
            .pending_permission
            .take()
            .expect("pending permission checked above");
        let decision = if allow {
            if let Some(ask) = perm.ask.as_ref() {
                let mut updated = perm.input.clone();
                if let Some(obj) = updated.as_object_mut() {
                    obj.insert(
                        "answers".into(),
                        serde_json::Value::Object(ask.answers_map()),
                    );
                }
                gaviero_core::observer::PermissionDecision::Allow {
                    updated_input: Some(updated),
                }
            } else {
                gaviero_core::observer::PermissionDecision::Allow {
                    updated_input: Some(perm.input.clone()),
                }
            }
        } else {
            gaviero_core::observer::PermissionDecision::deny_with_message(
                deny_message.unwrap_or("Denied by user"),
            )
        };
        let _ = perm.respond.send(decision);
        Ok(PermissionClosedInfo {
            conv_id: conv.id.clone(),
            request_id: perm.request_id,
            allowed: allow,
        })
    }

    /// Whether every `AskUserQuestion` question has a selection — the
    /// desktop Enter gate before answering through the shared reducer.
    pub fn active_ask_is_answered(&self) -> bool {
        self.active_conversation()
            .pending_permission
            .as_ref()
            .and_then(|p| p.ask.as_ref())
            .map(|a| a.all_answered())
            .unwrap_or(false)
    }

    /// Toggle an option on the focused AskUserQuestion (1-based digit).
    pub fn ask_toggle_option(&mut self, digit: u8) -> bool {
        let conv = self.active_conversation_mut();
        let Some(perm) = conv.pending_permission.as_mut() else {
            return false;
        };
        let Some(ask) = perm.ask.as_mut() else {
            return false;
        };
        if digit == 0 {
            return false;
        }
        ask.toggle_option((digit - 1) as usize);
        true
    }

    fn active_ask_mut(&mut self) -> Option<&mut AskUserQuestionState> {
        self.active_conversation_mut()
            .pending_permission
            .as_mut()?
            .ask
            .as_mut()
    }

    /// Whether the focused question's typed answer has the keyboard.
    pub fn ask_is_typing(&self) -> bool {
        self.active_conversation()
            .pending_permission
            .as_ref()
            .and_then(|p| p.ask.as_ref())
            .is_some_and(|a| a.typing)
    }

    /// The typed answer being edited, if one has the keyboard.
    pub fn ask_typing_input(&mut self) -> Option<&mut TextInput> {
        self.active_ask_mut()?.typing_input()
    }

    /// Insert pasted text into the typed answer being edited. Line breaks
    /// become spaces: the answer is one line. False when no answer is being
    /// typed (the paste goes to the prompt box as before).
    pub fn ask_typing_insert_str(&mut self, text: &str) -> bool {
        let Some(input) = self.ask_typing_input() else {
            return false;
        };
        let one_line: String = text
            .replace("\r\n", " ")
            .chars()
            .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
            .collect();
        input.insert_str(&one_line);
        true
    }

    pub fn ask_stop_typing(&mut self) {
        if let Some(ask) = self.active_ask_mut() {
            ask.stop_typing();
        }
    }

    /// Focus the next question without an answer (see
    /// [`AskUserQuestionState::focus_next_unanswered`]).
    pub fn ask_focus_next_unanswered(&mut self) -> bool {
        let Some(perm) = self.active_conversation_mut().pending_permission.as_mut() else {
            return false;
        };
        let Some(ask) = perm.ask.as_mut() else {
            return false;
        };
        let moved = ask.focus_next_unanswered();
        if moved {
            perm.scroll = 0;
        }
        moved
    }

    pub fn ask_next_question(&mut self) {
        let Some(perm) = self.active_conversation_mut().pending_permission.as_mut() else {
            return;
        };
        let Some(ask) = perm.ask.as_mut() else {
            return;
        };
        ask.stop_typing();
        if ask.focus_q + 1 >= ask.questions.len() {
            return;
        }
        ask.focus_q += 1;
        perm.scroll = 0;
    }

    pub fn ask_prev_question(&mut self) {
        let Some(perm) = self.active_conversation_mut().pending_permission.as_mut() else {
            return;
        };
        let Some(ask) = perm.ask.as_mut() else {
            return;
        };
        ask.stop_typing();
        if ask.focus_q == 0 {
            return;
        }
        ask.focus_q -= 1;
        perm.scroll = 0;
    }

    /// Scroll the pending request overlay by `delta` rows (PgUp/PgDn).
    /// `width` is the overlay's column count — the render pass clamps again
    /// against the rows it can actually paint.
    pub fn scroll_pending_permission(&mut self, delta: isize, width: usize) {
        let Some(perm) = self.active_conversation_mut().pending_permission.as_mut() else {
            return;
        };
        let max = perm.overlay_rows(width).len().saturating_sub(1);
        perm.scroll = perm.scroll.saturating_add_signed(delta).min(max);
    }

    /// Rows the pending request overlay wants: header + wrapped body + hints.
    /// `None` when no request is pending.
    fn pending_overlay_height(&self, width: u16) -> Option<u16> {
        let perm = self.conversations[self.active_conv]
            .pending_permission
            .as_ref()?;
        let body = u16::try_from(perm.overlay_rows(width as usize).len()).unwrap_or(u16::MAX);
        Some(body.saturating_add(2))
    }

    /// Toggle the one-shot auto-approve flag for the next prompt (Alt+Y).
    pub fn toggle_auto_approve(&mut self) {
        self.auto_approve_next = !self.auto_approve_next;
    }

    /// Whether auto-approve is effective (persistent conversation flag OR one-shot).
    pub fn effective_auto_approve(&self) -> bool {
        self.active_conversation().auto_approve || self.auto_approve_next
    }

    /// Get the effective model for the active conversation.
    pub fn effective_model(&self) -> &str {
        self.active_conversation()
            .model_override
            .as_deref()
            .unwrap_or(&self.agent_settings.model)
    }

    /// Get the effective effort level for the active conversation.
    pub fn effective_effort(&self) -> &str {
        self.active_conversation()
            .effort_override
            .as_deref()
            .unwrap_or(&self.agent_settings.effort)
    }

    pub fn effective_bootstrap_mode(&self) -> gaviero_core::context_planner::BootstrapMode {
        self.active_conversation()
            .context_mode_override
            .unwrap_or(self.agent_settings.bootstrap_mode)
    }

    // ── Indexed effective-setting accessors (shared reducers, §2.2) ────

    pub fn effective_model_at(&self, idx: usize) -> &str {
        self.conversations[idx]
            .model_override
            .as_deref()
            .unwrap_or(&self.agent_settings.model)
    }

    pub fn effective_effort_at(&self, idx: usize) -> &str {
        self.conversations[idx]
            .effort_override
            .as_deref()
            .unwrap_or(&self.agent_settings.effort)
    }

    pub fn effective_write_namespace_at(&self, idx: usize) -> &str {
        self.conversations[idx]
            .namespace_override
            .as_deref()
            .unwrap_or(&self.agent_settings.write_namespace)
    }

    pub fn effective_bootstrap_mode_at(
        &self,
        idx: usize,
    ) -> gaviero_core::context_planner::BootstrapMode {
        self.conversations[idx]
            .context_mode_override
            .unwrap_or(self.agent_settings.bootstrap_mode)
    }

    /// Budget-only bootstrap estimate for slash commands that lack workspace cache access.
    pub fn fallback_bootstrap_estimate_context(
        &self,
    ) -> gaviero_core::context_planner::BootstrapEstimateContext {
        let conv = self.active_conversation();
        gaviero_core::context_planner::BootstrapEstimateContext {
            budgets: gaviero_core::context_planner::BootstrapBudgets {
                topology: 600,
                outline: self.agent_settings.graph_budget_tokens,
                anchor: self.agent_settings.anchor_budget_tokens,
                memory: 1_000,
                impact: self.agent_settings.graph_budget_tokens.min(4_000),
                impact_summary: 150,
            },
            hints: gaviero_core::context_planner::BootstrapEstimateHints {
                memory_tokens: if conv.last_memory_injection_tokens > 0 {
                    Some(conv.last_memory_injection_tokens)
                } else {
                    None
                },
                ..Default::default()
            },
        }
    }

    fn format_bootstrap_layers(arms: gaviero_core::context_planner::BootstrapArms) -> String {
        let mut parts = Vec::new();
        if arms.topology {
            parts.push("topology");
        }
        if arms.outline {
            parts.push("outline");
        }
        if arms.memory {
            parts.push("memory");
        }
        if arms.impact {
            parts.push("impact");
        }
        if parts.is_empty() {
            "none".to_string()
        } else {
            parts.join(", ")
        }
    }

    fn conversation_is_first_turn(conv: &Conversation) -> bool {
        conv.session_ledger
            .as_ref()
            .map(|l| l.is_first_turn())
            .unwrap_or(true)
    }

    fn has_pending_bootstrap_override(conv: &Conversation) -> bool {
        conv.lite_next
            || conv.no_inject_next
            || (conv.inject_arms_next.explicit && conv.inject_arms_next.any_layer())
    }

    /// Bootstrap arms that will apply on the next dispatched prompt.
    pub fn resolve_next_bootstrap_arms(&self) -> gaviero_core::context_planner::BootstrapArms {
        let conv = self.active_conversation();
        let one_shot = if conv.lite_next {
            Some(gaviero_core::context_planner::BootstrapOneShot::Lite)
        } else if conv.no_inject_next {
            Some(gaviero_core::context_planner::BootstrapOneShot::NoInject)
        } else {
            None
        };
        gaviero_core::context_planner::resolve_chat_bootstrap_arms(
            self.effective_bootstrap_mode(),
            Self::conversation_is_first_turn(conv),
            one_shot,
            conv.inject_arms_next,
        )
    }

    fn projected_bootstrap_tokens(
        &self,
        ctx: &gaviero_core::context_planner::BootstrapEstimateContext,
    ) -> usize {
        let conv = self.active_conversation();
        let next_arms = self.resolve_next_bootstrap_arms();
        if next_arms == conv.last_bootstrap_arms && conv.last_bootstrap_tokens > 0 {
            return conv.last_bootstrap_tokens;
        }
        let projected = gaviero_core::context_planner::estimate_bootstrap_tokens(
            next_arms,
            &ctx.budgets,
            &ctx.hints,
        );
        // Between dispatch and provider `TurnTokenUsage`, `is_first_turn` may
        // already be false while prefix is still unknown — don't drop the
        // measured bootstrap from the composite bar in that window.
        if projected == 0
            && conv.last_bootstrap_tokens > 0
            && conv.last_bootstrap_arms.any_layer()
            && (conv.is_streaming || conv.last_token_usage.is_none())
        {
            return conv.last_bootstrap_tokens;
        }
        projected
    }

    fn pending_bootstrap_summary(&self) -> String {
        let conv = self.active_conversation();
        let mut lines = Vec::new();
        if conv.lite_next {
            lines.push("armed: /lite (topology only)".to_string());
        }
        if conv.no_inject_next {
            lines.push("armed: /no-inject (suppress all)".to_string());
        }
        if conv.inject_arms_next.explicit && conv.inject_arms_next.any_layer() {
            lines.push(format!(
                "armed: /inject ({})",
                Self::format_bootstrap_layers(conv.inject_arms_next)
            ));
        }
        if lines.is_empty() {
            "armed: none".to_string()
        } else {
            lines.join("; ")
        }
    }

    /// Per-layer projected bootstrap token ceilings for the next send.
    fn format_bootstrap_layer_breakdown(
        arms: gaviero_core::context_planner::BootstrapArms,
        budgets: &gaviero_core::context_planner::BootstrapBudgets,
        hints: &gaviero_core::context_planner::BootstrapEstimateHints,
    ) -> String {
        if !arms.any_layer() {
            return "  (none)".to_string();
        }

        let mut lines = Vec::new();
        if arms.topology {
            let projected = hints
                .topology_chars
                .map(|c| c.div_ceil(4).min(budgets.topology))
                .unwrap_or(budgets.topology);
            lines.push(format!(
                "  topology: ≈{} tok (ceiling {})",
                projected, budgets.topology
            ));
        }
        if arms.outline {
            // PUSH→PULL Phase 1: the default first turn uses the thin anchor;
            // an explicit /inject outline|all uses the full push. Mirror
            // estimate_bootstrap_tokens so the breakdown total stays consistent.
            let (projected, ceiling) = if arms.explicit {
                (
                    hints.outline_tokens.unwrap_or(budgets.outline),
                    budgets.outline,
                )
            } else {
                (budgets.anchor, budgets.anchor)
            };
            lines.push(format!(
                "  outline: ≈{} tok (ceiling {})",
                projected, ceiling
            ));
        }
        if arms.memory {
            let projected = hints.memory_tokens.unwrap_or(budgets.memory);
            lines.push(format!(
                "  memory: ≈{} tok (ceiling {})",
                projected, budgets.memory
            ));
        }
        if arms.impact {
            let projected = hints
                .impact_chars
                .map(|c| c.div_ceil(4).min(budgets.impact))
                .unwrap_or(budgets.impact);
            lines.push(format!(
                "  impact: ≈{} tok (ceiling {})",
                projected, budgets.impact
            ));
        }
        let total = gaviero_core::context_planner::estimate_bootstrap_tokens(arms, budgets, hints);
        lines.push(format!("  total bootstrap: ≈{} tok", total));
        lines.join("\n")
    }

    /// User-facing summary after `/reset`: what the next first turn will inject.
    fn reset_post_bootstrap_message(
        &self,
        estimate_ctx: &gaviero_core::context_planner::BootstrapEstimateContext,
    ) -> String {
        let arms = self.resolve_next_bootstrap_arms();
        let breakdown = Self::format_bootstrap_layer_breakdown(
            arms,
            &estimate_ctx.budgets,
            &estimate_ctx.hints,
        );
        let bootstrap_total = gaviero_core::context_planner::estimate_bootstrap_tokens(
            arms,
            &estimate_ctx.budgets,
            &estimate_ctx.hints,
        );
        let model = self.effective_model();
        let hidden = hidden_provider_overhead_tokens(model);
        let composite = bootstrap_total.saturating_add(hidden);

        let mut msg = format!(
            "Context cleared. Chat history stays in the panel but won't be re-sent.\n\
             Next send is a first turn — server session starts fresh.\n\n\
             Projected bootstrap injection:\n{breakdown}"
        );

        if arms.any_layer() && (arms.outline || arms.memory || arms.impact) {
            msg.push_str(
                "\n\nTip: /lite drops outline + memory + impact (keeps topology only) \
                 for the next send. /lite survives /reset if armed first.",
            );
        }
        if model.starts_with("cursor:") {
            msg.push_str(&format!(
                "\n\nCursor composite estimate: ~{composite} tok \
                 (~{bootstrap_total} bootstrap + ~{hidden} system/tools allowance)."
            ));
        }
        msg
    }

    /// Process slash commands in input. Returns true if a command was handled.
    ///
    /// A leading `//` (double slash) is the explicit "send raw to agent"
    /// marker — used for Claude Code skills like `//init` or custom commands
    /// in `~/.claude/commands/`. The marker is stripped before forwarding
    /// so the agent sees the canonical single-slash form.
    ///
    /// Single-slash unknown commands still produce a local "Unknown command"
    /// error so typos don't silently leak to the agent.
    pub fn process_slash_command(&mut self) -> bool {
        let input = self.text_input.text.trim().to_string();
        if !input.starts_with('/') {
            return false;
        }

        // Explicit pass-through: `//foo bar` → forward `/foo bar` verbatim.
        if let Some(rest) = input.strip_prefix("//") {
            let forwarded = format!("/{}", rest);
            self.text_input.text = forwarded;
            self.text_input.cursor = self.text_input.char_count();
            return false;
        }

        // `/compact` on a provider that compacts natively becomes that
        // provider's own command, sent as the turn's prompt.
        let idx = self.active_conv;
        if let Some(arg) = compact_command_arg(&input)
            && let CompactAction::Native(prompt) = self.compact_action_at(idx, arg)
        {
            self.text_input.text = prompt;
            self.text_input.cursor = self.text_input.char_count();
            return false;
        }

        // Clear the draft up-front (every handled arm used to do this at
        // its end); `/rename`'s bare form re-fills it via `start_rename`.
        self.text_input.text.clear();
        self.text_input.cursor = 0;
        self.apply_slash_line(idx, &input, SlashOrigin::Desktop)
    }

    /// What `/compact [arg]` does for the conversation at `idx`. Claude
    /// compacts its own server-side session when sent `/compact` (verified
    /// on Claude Code 2.1.289 over gaviero's stream-json transport); every
    /// provider gaviero replays the transcript to is compacted by trimming
    /// that transcript.
    pub fn compact_action_at(&self, idx: usize, arg: &str) -> CompactAction {
        let Some(conv) = self.conversations.get(idx) else {
            return CompactAction::TrimReplay;
        };
        let model = self.effective_model_at(idx);
        let provider = model.split_once(':').map(|(p, _)| p).unwrap_or("claude");
        let live_session = conv
            .session_ledger
            .as_ref()
            .is_some_and(|l| !l.is_first_turn());
        match provider {
            "claude" if conv.claude_session_id.is_some() => {
                // A bare number is the transcript-trim count; text is extra
                // guidance for the summary.
                let extra = if arg.is_empty() || arg.parse::<usize>().is_ok() {
                    String::new()
                } else {
                    format!(" {arg}")
                };
                CompactAction::Native(format!("/compact {COMPACT_INSTRUCTIONS}{extra}"))
            }
            "cursor" if live_session => CompactAction::Unsupported(
                "Cursor keeps this conversation on its side and summarizes it itself; \
                 /compact cannot shrink it yet. /reset starts a fresh Cursor session.",
            ),
            _ => CompactAction::TrimReplay,
        }
    }

    /// Shared slash reducer (Plan A §2.2): one implementation of each
    /// command's semantics, applied to the conversation at `idx`. Desktop
    /// keyboard input and `Event::RemoteCommand` both land here. `origin`
    /// exists only for policy and desktop-only UI affordances (interactive
    /// rename) — never to fork a mutation.
    pub fn apply_slash_line(&mut self, idx: usize, input: &str, origin: SlashOrigin) -> bool {
        if idx >= self.conversations.len() {
            return false;
        }
        let parts: Vec<&str> = input.splitn(2, ' ').collect();
        let cmd = parts[0];
        let arg = parts.get(1).map(|s| s.trim()).unwrap_or("");

        // /rename is a pure UI op (mutates the tab title) and must never
        // appear in the transcript — otherwise add_user_message would
        // auto-title a fresh conversation to the slash command text and
        // mangle the rename target.
        if cmd != "/rename" {
            self.add_user_message_at(idx, input);
        }

        match cmd {
            "/model" => {
                if arg.is_empty() {
                    let current = self.effective_model_at(idx).to_string();
                    let options = self.model_options().to_vec();
                    let list = if options.is_empty() {
                        "claude:fable, claude:sonnet, claude:opus, claude:haiku, \
                         claude:opusplan, claude:sonnet[1m], claude:opus[1m], \
                         claude:claude-fable-5-2, claude:claude-opus-5-6, \
                         claude:claude-sonnet-5-6, claude:claude-opus-5-5, \
                         codex:gpt-6.1-sol, codex:gpt-6-astra, codex:gpt-6-sol, \
                         codex:gpt-6-luna, codex:gpt-5.6-sol, codex:gpt-6.1-terra, \
                         codex:gpt-5.6-terra, codex:gpt-5.6-luna, codex:gpt-5.5, \
                         cursor:composer-2.5, cursor:grok-4.7-high, \
                         agy:gemini-4-carbon-medium, \
                         ollama:qwen2.5-coder:7b"
                            .to_string()
                    } else {
                        options.join(", ")
                    };
                    self.add_system_message_at(
                        idx,
                        &format!(
                            "Current model: {}\nAvailable: {}\nUsage: /model <provider:model>\n\
                         Specs require a provider prefix: `claude:`, `codex:`, `cursor:`, \
                         `deepseek:`, `dsh:`, `agy:`, `llamacpp:`, `ollama:`, or `local:`.",
                            current, list
                        ),
                    );
                } else {
                    let model = normalize_model_spec(arg);
                    if let Err(err) =
                        gaviero_core::swarm::backend::shared::validate_model_spec(&model)
                    {
                        self.add_system_message_at(idx, &format!("Invalid model spec: {err:#}"));
                    } else {
                        use gaviero_core::swarm::backend::effort::{effort_problem, fit_effort};
                        let wanted = self.effective_effort_at(idx).to_string();
                        let mut message = format!("Model set to: {model}");
                        // Keep the pair valid: the new model may lack this level.
                        if let Some(problem) = effort_problem(&model, &wanted) {
                            let fitted = fit_effort(&model, &wanted);
                            self.conversations[idx].effort_override = Some(fitted.to_string());
                            message.push_str(&format!("\nEffort changed to `{fitted}`: {problem}"));
                        }
                        self.conversations[idx].model_override = Some(model.clone());
                        self.conversations[idx].bump_revision();
                        self.add_system_message_at(idx, &message);
                    }
                }
                true
            }
            "/thinking" | "/effort" => {
                if arg.is_empty() {
                    let model = self.effective_model_at(idx);
                    let message = format!(
                        "Effort level: {}.\n\
                         Usage: /effort <level>\n\
                         {model}: {}\n\
                         `off`/`auto` omit the reasoning hint entirely.",
                        self.effective_effort_at(idx),
                        gaviero_core::swarm::backend::effort::effort_summary(model),
                    );
                    self.add_system_message_at(idx, &message);
                } else {
                    let level = match arg {
                        "off" | "0" | "none" => "off",
                        "auto" => "auto",
                        "low" | "l" => "low",
                        "medium" | "med" | "m" => "medium",
                        "minimal" => "minimal",
                        "high" | "h" => "high",
                        "xhigh" | "xh" => "xhigh",
                        "max" => "max",
                        "ultra" | "u" => "ultra",
                        _ => {
                            self.add_system_message_at(
                                idx,
                                &format!(
                                    "Invalid effort level. Use: {}",
                                    gaviero_core::swarm::backend::effort::known_effort_names()
                                ),
                            );
                            return true;
                        }
                    };
                    if let Some(problem) = gaviero_core::swarm::backend::effort::effort_problem(
                        self.effective_model_at(idx),
                        level,
                    ) {
                        self.add_system_message_at(idx, &format!("Effort not changed: {problem}"));
                        return true;
                    }
                    self.conversations[idx].effort_override = Some(level.to_string());
                    self.conversations[idx].bump_revision();
                    self.add_system_message_at(idx, &format!("Effort level set to: {level}"));
                }
                true
            }
            "/compact" => {
                match self.compact_action_at(idx, arg) {
                    CompactAction::TrimReplay => {}
                    CompactAction::Native(_) => {
                        // Desktop and remote both send the native prompt as a
                        // turn before reaching this reducer.
                        self.add_system_message_at(
                            idx,
                            "Send /compact from the prompt to compact this conversation.",
                        );
                        return true;
                    }
                    CompactAction::Unsupported(why) => {
                        self.add_system_message_at(idx, why);
                        return true;
                    }
                }
                let keep = if arg.is_empty() {
                    theme::DEFAULT_COMPACT_KEEP
                } else {
                    arg.parse::<usize>().unwrap_or(theme::DEFAULT_COMPACT_KEEP)
                };
                let conv = &mut self.conversations[idx];
                let total = conv.messages.len();
                if total <= keep {
                    self.add_system_message_at(
                        idx,
                        &format!("Nothing to compact ({} messages, keeping {})", total, keep),
                    );
                } else {
                    let removed = total - keep;
                    // Summarize removed messages into a single system note.
                    // The summary is a NEW message with a new seq (§2.6);
                    // kept messages retain theirs, so remote cursors into
                    // the removed range resolve to "no such range".
                    let summary = format!("[{} earlier messages compacted]", removed);
                    let kept: Vec<ChatMessage> = conv.messages.split_off(total - keep);
                    conv.messages.clear();
                    let summary_seq = conv.next_message_seq;
                    conv.next_message_seq += 1;
                    conv.messages.push(ChatMessage {
                        seq: summary_seq,
                        role: ChatRole::System,
                        content: summary,
                        tool_calls: Vec::new(),
                        timestamp: gaviero_core::session_state::now_unix(),
                        kept: false,
                        open_markers: BTreeSet::new(),
                        turn_id: None,
                    });
                    conv.messages.extend(kept);

                    // The context estimate reads the ACTIVE conversation's
                    // draft/usage state; skip the percentage for a
                    // background target rather than report wrong numbers.
                    if idx == self.active_conv {
                        let (_tokens, pct) =
                            self.estimate_context(&self.fallback_bootstrap_estimate_context());
                        self.add_system_message_at(
                            idx,
                            &format!(
                                "Compacted: removed {} messages, kept {}. Context: ~{}% of limit",
                                removed, keep, pct
                            ),
                        );
                    } else {
                        self.add_system_message_at(
                            idx,
                            &format!("Compacted: removed {} messages, kept {}.", removed, keep),
                        );
                    }
                }
                true
            }
            "/context" => {
                if let Some(mode_arg) = arg.strip_prefix("mode") {
                    let mode_str = mode_arg.trim();
                    let conv = &mut self.conversations[idx];
                    if mode_str.is_empty() {
                        self.add_system_message_at(
                            idx,
                            &format!(
                                "Bootstrap mode: {} (workspace default: {})\n\
                             Usage: /context mode auto|minimal|manual|none\n\
                             /context mode reset — clear per-conversation override",
                                self.effective_bootstrap_mode_at(idx).as_str(),
                                self.agent_settings.bootstrap_mode.as_str(),
                            ),
                        );
                    } else if mode_str == "reset" {
                        conv.context_mode_override = None;
                        self.add_system_message_at(
                            idx,
                            &format!(
                                "Bootstrap mode reset to workspace default: {}",
                                self.agent_settings.bootstrap_mode.as_str()
                            ),
                        );
                    } else if let Some(mode) =
                        gaviero_core::context_planner::BootstrapMode::parse(mode_str)
                    {
                        conv.context_mode_override = Some(mode);
                        self.add_system_message_at(
                            idx,
                            &format!(
                                "Bootstrap mode set to: {} (this conversation)",
                                mode.as_str()
                            ),
                        );
                    } else {
                        self.add_system_message_at(
                            idx,
                            "Invalid mode. Use: auto, minimal, manual, none, or reset",
                        );
                    }
                    return true;
                }

                if idx != self.active_conv {
                    // The rich report below reads active-conversation draft
                    // and estimate state; give a background target an
                    // honest per-conversation subset instead.
                    let conv = &self.conversations[idx];
                    let mut msg = format!(
                        "Model: {} — context limit {} tokens",
                        self.effective_model_at(idx),
                        self.context_limit_tokens_for(self.effective_model_at(idx)),
                    );
                    if let Some(u) = &conv.last_token_usage {
                        msg.push_str(&format!(
                            "\nProvider usage (last turn): prefix {} | output {}",
                            u.prefix_tokens(),
                            u.output_tokens
                        ));
                    }
                    self.add_system_message_at(idx, &msg);
                    return true;
                }

                let limit = self.context_limit_tokens();
                let estimate_ctx = self.fallback_bootstrap_estimate_context();
                let pressure = self.context_pressure(&estimate_ctx);
                let (input_words, output_words) = self.count_transcript_words();
                let source_label = match pressure.source {
                    ContextBarSource::ProviderPrefix => "provider prefix (authoritative)",
                    ContextBarSource::CompositeEstimate => "composite estimate",
                };
                let mode = self.effective_bootstrap_mode();
                let pending = self.pending_bootstrap_summary();
                let next_arms = self.resolve_next_bootstrap_arms();
                let layer_breakdown = Self::format_bootstrap_layer_breakdown(
                    next_arms,
                    &estimate_ctx.budgets,
                    &estimate_ctx.hints,
                );
                let conv = self.active_conversation();
                let mut msg = format!(
                    "Status bar: {} tokens — {} (~{}% of {} limit)\n\
                     Composite parts:\n  transcript: {} tok (visible chat × 1.3)\n  \
                     bootstrap: {} tok (projected next injection)\n  \
                     hidden overhead: {} tok (provider system/tools allowance)\n\
                     Transcript words: {} input | {} output\n\n\
                     Bootstrap policy:\n  mode: {} (workspace default: {})\n  {}\n\n\
                     Next-send bootstrap breakdown:\n{layer_breakdown}",
                    pressure.tokens,
                    source_label,
                    pressure.pct,
                    limit,
                    pressure.transcript_tokens,
                    pressure.bootstrap_tokens,
                    pressure.hidden_overhead_tokens,
                    input_words,
                    output_words,
                    mode.as_str(),
                    self.agent_settings.bootstrap_mode.as_str(),
                    pending,
                );
                if conv.last_bootstrap_tokens > 0 {
                    msg.push_str(&format!(
                        "\n\nLast measured bootstrap (prior send): {} tok ({})",
                        conv.last_bootstrap_tokens,
                        Self::format_bootstrap_layers(conv.last_bootstrap_arms),
                    ));
                }
                if self.effective_model().starts_with("codex:") {
                    msg.push_str(
                        "\n  codex exec replays history client-side; use /inject memory \
                         or /inject all on later turns when mode is manual.",
                    );
                }
                if let Some(u) = self
                    .conversations
                    .get(self.active_conv)
                    .and_then(|c| c.last_token_usage.as_ref())
                {
                    let prefix = u.prefix_tokens() as usize;
                    let total =
                        u.input_tokens + u.cache_creation_input_tokens + u.cache_read_input_tokens;
                    let cache_hit_pct = (u.cache_read_input_tokens * 100)
                        .checked_div(total)
                        .map_or(0, |pct| pct as usize);
                    msg.push_str(&format!(
                        "\n\nProvider usage (last turn):\n  prefix: {} | output: {}\n  \
                         input: {} | cache_creation: {} | cache_read: {} | cache hit: {}%",
                        prefix,
                        u.output_tokens,
                        u.input_tokens,
                        u.cache_creation_input_tokens,
                        u.cache_read_input_tokens,
                        cache_hit_pct,
                    ));
                }
                self.add_system_message(&msg);
                true
            }
            "/inject" => {
                let conv = &mut self.conversations[idx];
                let layer = arg.to_ascii_lowercase();
                if layer.is_empty() {
                    self.add_system_message_at(
                        idx,
                        "Inject bootstrap layers on the next prompt:\n\
                         /inject memory    — <project_memory>\n\
                         /inject outline   — <repo_outline> (alias: graph)\n\
                         /inject topology  — <repo_topology>\n\
                         /inject impact    — buffer-seeded impact slice\n\
                         /inject all       — all layers (works on follow-up turns)\n\
                         Layers merge if you run multiple /inject commands before sending.\n\
                         /no-inject        — suppress all bootstrap on next prompt",
                    );
                } else if layer == "all" {
                    conv.inject_arms_next = gaviero_core::context_planner::BootstrapArms {
                        explicit: true,
                        ..gaviero_core::context_planner::BootstrapArms::all()
                    };
                    self.add_system_message_at(
                        idx,
                        "Inject all: ARMED for next prompt (topology, outline, memory, impact).",
                    );
                } else {
                    let known = match layer.as_str() {
                        "memory" => {
                            conv.inject_arms_next.memory = true;
                            true
                        }
                        "outline" | "graph" => {
                            conv.inject_arms_next.outline = true;
                            true
                        }
                        "topology" => {
                            conv.inject_arms_next.topology = true;
                            true
                        }
                        "impact" => {
                            conv.inject_arms_next.impact = true;
                            true
                        }
                        _ => false,
                    };
                    if known {
                        let layers = {
                            conv.inject_arms_next.explicit = true;
                            Self::format_bootstrap_layers(conv.inject_arms_next)
                        };
                        self.add_system_message_at(
                            idx,
                            &format!("Inject armed for next prompt: {layers}"),
                        );
                    } else {
                        self.add_system_message_at(
                            idx,
                            "Unknown layer. Use: memory, outline, topology, impact, or all",
                        );
                    }
                }
                true
            }
            "/no-inject" => {
                let conv = &mut self.conversations[idx];
                conv.no_inject_next = !conv.no_inject_next;
                let msg = if conv.no_inject_next {
                    "No-inject: ARMED for next prompt — suppresses all bootstrap layers \
                     (including topology). Run /no-inject again to cancel."
                } else {
                    "No-inject: cleared."
                };
                self.add_system_message_at(idx, msg);
                true
            }
            "/reset" | "/clear" => {
                self.reset_conversation_at(idx);
                true
            }
            "/keep" => {
                let conv = &mut self.conversations[idx];
                if arg == "clear" {
                    for m in conv.messages.iter_mut() {
                        m.kept = false;
                    }
                    conv.bump_revision();
                    self.add_system_message_at(idx, "Cleared every kept exchange.");
                    return true;
                }
                let listing = match conv.render_kept_exchanges() {
                    Some((block, n)) => {
                        let previews: Vec<String> = conv
                            .kept_exchanges()
                            .iter()
                            .enumerate()
                            .map(|(i, (prompt, answers))| {
                                let text = prompt.or(answers.first().copied()).unwrap_or("");
                                let line = text.lines().next().unwrap_or("").trim();
                                let mut preview: String = line.chars().take(80).collect();
                                if line.chars().count() > 80 {
                                    preview.push('…');
                                }
                                format!("{}. {preview}", i + 1)
                            })
                            .collect();
                        format!(
                            "Kept {n} exchange{} (~{} tokens):\n{}\n\n/handoff carries them into a \
                             fresh session here; /handoff to <tab|new> carries them into another \
                             tab. /keep clear unmarks them all.",
                            if n == 1 { "" } else { "s" },
                            words_to_tokens(count_words(&block)),
                            previews.join("\n")
                        )
                    }
                    None => "Nothing kept yet.".to_string(),
                };
                self.add_system_message_at(
                    idx,
                    &format!(
                        "{listing}\nMark exchanges in browse mode: Ctrl+C (with nothing \
                         selected), ↑/↓ to an exchange, Space to keep or unkeep it."
                    ),
                );
                true
            }
            "/handoff" => {
                let Some((block, n)) = self.conversations[idx].render_kept_exchanges() else {
                    self.add_system_message_at(
                        idx,
                        "Nothing to hand off: mark the exchanges to keep first (browse mode: \
                         Ctrl+C with nothing selected, ↑/↓, Space). /keep lists them.",
                    );
                    return true;
                };
                let tokens = words_to_tokens(count_words(&block));
                // `/handoff`, `/handoff <target>`, and `/handoff to <target>`
                // are the same command — `to` is an optional keyword, and the
                // target may itself contain spaces (a title).
                let spec = match arg.split_once(char::is_whitespace) {
                    Some((head, rest)) if head.eq_ignore_ascii_case("to") => rest.trim(),
                    _ if arg.eq_ignore_ascii_case("to") => {
                        self.add_system_message_at(idx, HANDOFF_USAGE);
                        return true;
                    }
                    _ => arg,
                };
                let target = if spec.is_empty() {
                    HandoffTarget::Tab(idx)
                } else {
                    match self.resolve_handoff_target(spec) {
                        Ok(target) => target,
                        Err(message) => {
                            self.add_system_message_at(idx, &message);
                            return true;
                        }
                    }
                };
                let target_idx = match target {
                    HandoffTarget::Tab(target_idx) => target_idx,
                    HandoffTarget::New => {
                        self.new_conversation();
                        self.active_conv
                    }
                };

                // In place: this tab drops its session and the next prompt
                // carries the block. Also the target of an explicit
                // self-reference (`/handoff to 1` on tab 1).
                if target_idx == idx {
                    self.reset_conversation_at(idx);
                    self.conversations[idx].carried_context = Some(block);
                    self.add_system_message_at(
                        idx,
                        &format!(
                            "── Handoff ── The next prompt starts a fresh session that carries only \
                             the {n} kept exchange{} (~{tokens} tokens), verbatim. Everything above \
                             stays visible but is no longer sent.",
                            if n == 1 { "" } else { "s" }
                        ),
                    );
                    return true;
                }

                // Cross-tab: the target's session is replaced, so it must not
                // be mid-turn — a streaming reply, a background task, or a
                // parked permission belongs to the session being dropped.
                let busy = {
                    let conv = &self.conversations[target_idx];
                    conv.is_streaming
                        || conv.has_running_background_agents()
                        || conv.pending_permission.is_some()
                };
                if busy {
                    self.add_system_message_at(
                        idx,
                        &format!(
                            "Tab {} is mid-turn — finish or cancel it before handing off into it.",
                            target_idx + 1
                        ),
                    );
                    return true;
                }

                // A brand-new tab has no session to drop; an existing one
                // does, so only it takes the reset (and its reset note).
                if !self.conversations[target_idx].messages.is_empty() {
                    self.reset_conversation_at(target_idx);
                }
                self.conversations[target_idx].carried_context = Some(block);
                let source_title = self.conversations[idx].title.clone();
                let target_title = self.conversations[target_idx].title.clone();
                let plural = if n == 1 { "" } else { "s" };
                // Target note first: on the desktop the source note is the
                // one that scrolls into view (the command was typed there).
                self.add_system_message_at(
                    target_idx,
                    &format!(
                        "── Handoff ← from tab {} ({source_title}) ── The {n} kept exchange{plural} \
                         (~{tokens} tokens) from that session ride along with your next prompt, \
                         verbatim. Anything this tab held before is no longer sent.",
                        idx + 1
                    ),
                );
                self.add_system_message_at(
                    idx,
                    &format!(
                        "── Handoff → tab {} ({target_title}) ── That tab starts a fresh session \
                         carrying only the {n} kept exchange{plural} (~{tokens} tokens), verbatim; \
                         the block goes out with its next prompt. This tab is unchanged and the \
                         kept marks stay.",
                        target_idx + 1
                    ),
                );
                true
            }
            "/rename" => {
                if arg.is_empty() {
                    match origin {
                        SlashOrigin::Desktop => {
                            // Bare /rename → interactive rename (same as F2).
                            self.start_rename();
                        }
                        SlashOrigin::Remote => {
                            // Interactive rename is a desktop focus
                            // affordance; remote must not open it.
                            self.add_system_message_at(idx, "Usage: /rename <new title>");
                        }
                    }
                } else {
                    let old = self.conversations[idx].title.clone();
                    self.conversations[idx].title = arg.to_string();
                    self.conversations[idx].bump_revision();
                    self.add_system_message_at(
                        idx,
                        &format!("Renamed conversation: \"{}\" → \"{}\"", old, arg),
                    );
                }
                true
            }
            "/namespace" | "/ns" => {
                if arg.is_empty() {
                    let write = self.effective_write_namespace_at(idx).to_string();
                    let mut read = vec![write.clone()];
                    for ns in &self.agent_settings.read_namespaces {
                        if !read.contains(ns) {
                            read.push(ns.clone());
                        }
                    }
                    let read_str = read
                        .iter()
                        .map(|ns| {
                            if *ns == write {
                                format!("{} (write)", ns)
                            } else {
                                ns.clone()
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    self.add_system_message_at(
                        idx,
                        &format!(
                            "Write namespace: {}\nRead namespaces: [{}]",
                            write, read_str
                        ),
                    );
                } else {
                    self.conversations[idx].namespace_override = Some(arg.to_string());
                    self.conversations[idx].bump_revision();
                    self.add_system_message_at(
                        idx,
                        &format!("Write namespace set to: {} (for this conversation)", arg),
                    );
                }
                true
            }
            "/autoapprove" | "/yolo" => {
                let conv = &mut self.conversations[idx];
                conv.auto_approve = !conv.auto_approve;
                conv.bump_revision();
                let state = if conv.auto_approve { "ON" } else { "OFF" };
                self.add_system_message_at(
                    idx,
                    &format!("Auto-approve: {} for this conversation", state),
                );
                true
            }
            "/permissions" => {
                let conv = &mut self.conversations[idx];
                let list = |rules: &[String]| {
                    rules
                        .iter()
                        .map(|rule| format!("  {rule}"))
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                let msg = match arg {
                    "" if conv.session_allowed_tools.is_empty()
                        && conv.turn_allowed_tools.is_empty()
                        && !conv.turn_allow_all =>
                    {
                        "No tools allowed for this session. Press `a` on a permission \
                         prompt to allow that tool, `A` to allow its whole MCP server, \
                         or `p` to allow everything until the next prompt."
                            .to_string()
                    }
                    "" => {
                        let mut sections = Vec::new();
                        if conv.turn_allow_all {
                            sections.push(
                                "Every permission is allowed until the next prompt \
                                 (questions and network asks still ask)."
                                    .to_string(),
                            );
                        }
                        if !conv.session_allowed_tools.is_empty() {
                            sections.push(format!(
                                "Allowed for this session (no prompt):\n{}",
                                list(&conv.session_allowed_tools)
                            ));
                        }
                        if !conv.turn_allowed_tools.is_empty() {
                            sections.push(format!(
                                "Allowed until the next prompt:\n{}",
                                list(&conv.turn_allowed_tools)
                            ));
                        }
                        format!("{}\n\n/permissions clear revokes them.", sections.join("\n\n"))
                    }
                    "clear" => {
                        let n = conv.session_allowed_tools.len()
                            + conv.turn_allowed_tools.len()
                            + usize::from(conv.turn_allow_all);
                        conv.session_allowed_tools.clear();
                        conv.turn_allowed_tools.clear();
                        conv.turn_allow_all = false;
                        format!("Revoked {n} session permission(s); those tools will ask again.")
                    }
                    _ => "Usage: /permissions [clear]".to_string(),
                };
                self.add_system_message_at(idx, &msg);
                true
            }
            "/workspace" | "/ws" => {
                // Per-turn one-shot. Mirrors `auto_approve_next`: toggling
                // the flag arms the next dispatched turn to use workspace-
                // wide planner scope, then `send_chat_message` clears it.
                // Calling `/workspace` again before sending toggles back
                // off, so the user can change their mind without a separate
                // command.
                let conv = &mut self.conversations[idx];
                conv.workspace_wide_next = !conv.workspace_wide_next;
                let msg = if conv.workspace_wide_next {
                    "Workspace-wide scope: ARMED for next prompt. \
                     The planner will ignore the focused buffer's folder and use \
                     the workspace primary scope. (Run /workspace again to cancel.)"
                } else {
                    "Workspace-wide scope: cleared. Next prompt will use the \
                     focused folder default again."
                };
                self.add_system_message_at(idx, msg);
                true
            }
            "/lite" | "/minimal" => {
                // Per-turn one-shot. Same toggle pattern as `/workspace`:
                // arms the next dispatched turn to skip every bootstrap
                // context block (graph, memory, impact). Self-clears on
                // dispatch. Use this to shrink token spend; Cursor first
                // turns that exceed the OS argv budget now spill to a
                // tempfile instead of failing (see cursor_argv_limit).
                let conv = &mut self.conversations[idx];
                conv.lite_next = !conv.lite_next;
                let msg = if conv.lite_next {
                    "Minimal context: ARMED for next prompt. \
                     Skips ranked graph (<repo_outline>), memory \
                     (<project_memory>), and impact on the first turn; \
                     keeps shallow folder map (<repo_topology>). \
                     (Run /lite again to cancel.)"
                } else {
                    "Minimal context: cleared. Next prompt will include \
                     full bootstrap context normally."
                };
                self.add_system_message_at(idx, msg);
                true
            }
            "/help" => {
                self.add_system_message_at(idx,
                    "Available commands:\n\n\
                     Conversation:\n\
                     /model <provider:model>  — Set model. Examples: claude:fable, claude:sonnet, claude:opus, claude:haiku, claude:opusplan, claude:sonnet[1m], claude:opus[1m], codex:<model>, deepseek:deepseek-flash, dsh:deepseek-flash, agy:<model>, llamacpp:<model>, ollama:<model>\n\
                     /effort <level>          — Set effort/reasoning level for Claude, Codex, and dsh (off, auto, low, medium, high, xhigh, max, ultra; agy: effort is part of the model id). Alias: /thinking\n\
                     /namespace <name>        — Set memory namespace (or show current). Alias: /ns\n\
                     /autoapprove             — Toggle auto-approve for this conversation. Alias: /yolo\n\
                     /permissions [clear]     — List (or revoke) tools allowed for this session with `a` / `A` on a permission prompt\n\
                     /workspace               — Arm workspace-wide planner scope for the next prompt only (multi-folder workspaces). Default scope follows the active buffer's folder; use this when the prompt genuinely spans folders. Alias: /ws\n\
                     /lite                    — Arm minimal-context for the next prompt: skips <repo_outline>, <project_memory>, and impact; keeps <repo_topology>. Alias: /minimal\n\
                     /inject <layer|all>      — Arm bootstrap layers for the next prompt (memory, outline, topology, impact, all)\n\
                     /no-inject               — Arm zero bootstrap on the next prompt\n\
                     /context                 — Show context usage + bootstrap policy\n\
                     /context mode <mode>     — Set bootstrap mode for this conversation (auto|minimal|manual|none)\n\
                     /rename [new title]      — Rename the active conversation tab (bare form starts interactive rename, same as F2)\n\
                     /reset                   — Clear agent context (keeps visible chat history). Alias: /clear\n\
                     /add-dir [path]          — Let the agent read a folder outside the workspace (read-only; survives /reset, /clear and /handoff); bare form lists the granted folders, numbered (desktop only)\n\
                     /remove-dir [N]          — Remove the Nth /add-dir folder; bare form removes them all (desktop only)\n\
                     /keep [clear]            — List (or unmark) the exchanges marked to keep. Mark them in browse mode: Ctrl+C with nothing selected, ↑/↓, Space\n\
                     /handoff [to <tab|new>]  — Start a fresh session carrying only the kept exchanges, verbatim (detours left out). Default: this tab. `to <n|title>` seeds another tab (this one is left untouched), `to new` opens one\n\
                     /compact [text|N]        — Claude: compact the session natively (optional extra guidance). Other providers: keep the last N messages of the replayed transcript (default 6)\n\n\
                     Files & scripts:\n\
                     /attach <path>           — Attach a file (text or image)\n\
                     /attach                  — List current attachments\n\
                     /detach <name|all>       — Remove attachment(s) (Tab completes names)\n\n\
                     Scripts:\n\
                     Alt+w opens the SWARM panel: pick a script from .gaviero/dsl and follow its agents\n\n\
                     Memory:\n\
                     /remember <text>         — Store a memory at the default scope\n\
                     /remember-here <text>    — Store at run scope (dies with session)\n\
                     /remember-module <text>  — Store at module scope (current file's dir)\n\
                     /remember-workspace <text>\n                              — Store at workspace scope\n\
                     /remember-global <text>  — Store at global scope\n\
                     /consolidate-session     — Run end-of-session consolidator over the active conversation\n                              (also on tab close / idle with memory.session.consolidateOnClose / idleTimeoutSec)\n\
                     /consolidate history [n] — List recent consolidator runs and whether they were rolled back\n\
                     /consolidate rollback <batch_id>\n                              — Undo a consolidator run's memory changes\n\
                     /sleep [--dry-run]       — Trigger the sleeptime maintenance pass\n\
                     /reembed                 — Re-embed every memory under the configured embedder (takes a backup first)\n\
                     /forget <query>          — Soft-delete records matching a fuzzy query (never history)\n\
                     /forget-scope <path>     — Soft-delete every row at a scope (e.g. workspace, repo:<id>)\n\
                     /forget-type <type>      — Soft-delete by type (factual|procedural|decision|pattern|gotcha|...)\n\
                     /forget-source <source>  — Soft-delete by source (user_remember|llm_extracted|llm_consolidated|...)\n\
                     \u{00a0}\u{00a0}(append --dry-run to preview, --yes to confirm, --reason \"<text>\" to annotate the audit)\n\
                     /forget-history <id>     — Preview a history row\n\
                     /forget-history --confirm <id> [REDACT <reason>]\n                              — Redact a history row (one-way; tombstone replaces the transcript)\n\
                     /restore <deletion-id>   — Replay a soft-deleted row through the dedup pipeline\n\
                     /restore --since <N minutes|N hours|N days>\n                              — Replay every soft-deletion in the window\n\n\
                     Remote:\n\
                     /settings [layer]        — Open a settings layer in an editor tab: global (default; $GAVIERO_ROOT/.gaviero/settings.json, shared by every gaviero instance, violet tab), workspace, repo. Keys another layer overrides are struck out; keys overriding a broader layer are amber\n\
                     /remote                  — Pairing QR, relay route, port, token fingerprint\n\
                     /remote hide             — Clear the pairing QR from this transcript\n\
                     /remote rotate           — Invalidate the pairing token\n\n\
                     MCP:\n\
                     /mcp                     — Reach record, endpoint, transport, exposed tools\n\
                     /mcp probe               — How to run the CLI reach probe\n\n\
                     Help:\n\
                     /help                    — Show this help\n\n\
                     Pass-through to agent:\n\
                     //<command>              — Forward `/<command>` verbatim to the agent\n\
                     \u{00a0}\u{00a0}(use this for Claude Code skills like `//init`, or commands\n\
                     \u{00a0}\u{00a0}defined in ~/.claude/commands/)\n\n\
                     Keyboard shortcuts:\n\
                     F2                       — Rename active conversation tab\n\
                     Ctrl+T                   — New conversation tab\n\
                     Ctrl+C                   — Cancel streaming / enter browse mode\n\
                     Ctrl+V                   — Paste text, or attach clipboard image\n\
                     Alt+V                    — Same (use if Ctrl+V is swallowed by the terminal)\n\
                     Alt+Enter                — Insert newline in input\n\
                     PageUp / PageDown        — Scroll prompt input when it overflows, else chat history\n\
                     Esc                      — Clear input / return to editor\n\n\
                     Use @filename to reference workspace files in your prompt.\n\
                     Use /attach to attach files from outside the workspace.",
                );
                true
            }
            _ => {
                self.add_system_message_at(
                    idx,
                    &format!(
                        "Unknown command: {}. Type /help for available commands. \
                     Prefix with `//` to send a slash command directly to the agent \
                     (e.g. `//init` for Claude Code skills).",
                        cmd
                    ),
                );
                true
            }
        }
    }

    /// Context-window pressure for the status bar and `/context`.
    ///
    /// ## Provider paths
    ///
    /// | Provider | Authoritative source | Notes |
    /// |----------|---------------------|-------|
    /// | `claude:` | `TokenUsage::prefix_tokens()` after each turn | Last API iteration's `input + cache_creation + cache_read` (not the billing sum). |
    /// | `cursor:` | `input_tokens` from `result` event | No prompt-cache breakdown today; `prefix_tokens()` == `input_tokens`. |
    /// | `codex:` | Composite only | `codex exec` emits no token counts; estimate replays transcript client-side. |
    /// | `ollama:` / `local:` | Composite only | Chat path does not surface `prompt_eval_count` yet. |
    ///
    /// ## Composite estimate (no authoritative prefix yet)
    ///
    /// `transcript` (visible chat × 1.3, plus draft input) + `projected bootstrap`
    /// (from `/lite` / `/inject` arms + cache hints) + `hidden overhead`
    /// (flat provider allowance for system prompt, tool schemas, auto-loaded docs).
    ///
    /// When a resumed session has `/inject` or `/lite` armed, projected bootstrap
    /// is added on top of the provider prefix (delta for the upcoming send).
    pub fn context_pressure(
        &self,
        estimate_ctx: &gaviero_core::context_planner::BootstrapEstimateContext,
    ) -> ContextPressure {
        let conv = &self.conversations[self.active_conv];
        let limit = self.context_limit_tokens();
        let transcript_tokens = self.transcript_token_estimate();
        let bootstrap_tokens = self.projected_bootstrap_tokens(estimate_ctx);
        let hidden_overhead_tokens = hidden_provider_overhead_tokens(self.effective_model());

        let composite = transcript_tokens
            .saturating_add(bootstrap_tokens)
            .saturating_add(hidden_overhead_tokens);

        let (tokens, source) = if let Some(u) = &conv.last_token_usage {
            let prefix = u.prefix_tokens() as usize;
            if prefix > 0 {
                if Self::has_pending_bootstrap_override(conv) && bootstrap_tokens > 0 {
                    // Resumed sessions omit armed bootstrap until the next send
                    // (e.g. codex `/inject memory` on a follow-up turn).
                    (
                        prefix.saturating_add(bootstrap_tokens),
                        ContextBarSource::CompositeEstimate,
                    )
                } else {
                    (prefix, ContextBarSource::ProviderPrefix)
                }
            } else {
                (composite, ContextBarSource::CompositeEstimate)
            }
        } else {
            (composite, ContextBarSource::CompositeEstimate)
        };

        let pct = (tokens * 100)
            .checked_div(limit)
            .map_or(0, |pct| pct.min(100));

        ContextPressure {
            tokens,
            pct,
            source,
            transcript_tokens,
            bootstrap_tokens,
            hidden_overhead_tokens,
        }
    }

    /// Back-compat tuple for call sites that only need tokens + percent.
    pub fn estimate_context(
        &self,
        estimate_ctx: &gaviero_core::context_planner::BootstrapEstimateContext,
    ) -> (usize, usize) {
        let p = self.context_pressure(estimate_ctx);
        (p.tokens, p.pct)
    }

    fn transcript_token_estimate(&self) -> usize {
        let (input_words, output_words) = self.count_transcript_words();
        let draft_words = if self.renaming {
            0
        } else {
            count_words(self.text_input.text.trim())
        };
        // `/handoff`'s carried exchanges go out with the next prompt while
        // the planner would re-inline the transcript (same gate as dispatch).
        let conv = &self.conversations[self.active_conv];
        let carried_words = match conv.carried_context.as_deref() {
            Some(carried)
                if conv
                    .session_ledger
                    .as_ref()
                    .is_none_or(|l| l.is_first_turn()) =>
            {
                count_words(carried)
            }
            _ => 0,
        };
        words_to_tokens(
            input_words
                .saturating_add(output_words)
                .saturating_add(draft_words)
                .saturating_add(carried_words),
        )
    }

    /// Word counts for the active conversation's visible transcript,
    /// split by role. User-role content counts as input; assistant-role
    /// content plus its tool-call payloads count as output. System
    /// messages (slash-command echoes, error banners) are panel chatter
    /// and aren't re-sent to the model, so they're excluded.
    ///
    /// After `/reset` (`TranscriptInlineMode::Suppress`) the transcript
    /// remains visible but isn't re-inlined into the next prompt — this
    /// mirrors that and returns `(0, 0)` so the indicator tracks what
    /// will actually be sent.
    pub fn count_transcript_words(&self) -> (usize, usize) {
        let conv = &self.conversations[self.active_conv];
        if conv.transcript_inline_mode == TranscriptInlineMode::Suppress {
            return (0, 0);
        }
        let mut input = 0usize;
        let mut output = 0usize;
        for msg in conv
            .messages
            .iter()
            .filter(|m| m.seq >= conv.replay_from_seq)
        {
            match msg.role {
                ChatRole::User => input += count_words(&msg.content),
                ChatRole::Assistant => {
                    // Tool names are already inlined in `content` as `[tool]`
                    // markers — do not count `tool_calls` again.
                    output += count_words(&msg.content);
                }
                ChatRole::System => {}
            }
        }
        (input, output)
    }

    /// Context window size in tokens for the effective model.
    pub fn context_limit_tokens(&self) -> usize {
        self.context_limit_tokens_for(self.effective_model())
    }

    /// Context window size for an explicit model spec: the window the
    /// provider reported for it, else the static profile.
    pub fn context_limit_tokens_for(&self, model: &str) -> usize {
        if let Some(&reported) = self.reported_context_windows.get(model) {
            return reported;
        }
        // Trailing `[1m]` (e.g. `claude:sonnet[1m]`, `claude:claude-opus-4-7[1m]`)
        // selects the 1M-token extended context variant — see Claude Code
        // model-config docs. Strip the suffix before matching the base alias.
        if model.ends_with("[1m]") {
            return 1_000_000;
        }
        // Same table the planner and replay bound use (`ProviderProfile`),
        // so the bar and the sessions agree (dsh / DeepSeek: 128k).
        gaviero_core::context_planner::build_provider_profile(
            &gaviero_core::context_planner::ModelSpec::parse(model),
            &gaviero_core::context_planner::RuntimeConfig::default(),
        )
        .max_context_tokens
        .unwrap_or(200_000)
    }

    /// Remember the window the provider reported for `conv_id`'s model
    /// (Claude: 1,000,000 for Opus 5.5, where the static guess said 200k).
    pub fn record_context_window(&mut self, conv_id: &str, tokens: u64) {
        let Some(idx) = self.find_conv_idx(conv_id) else {
            return;
        };
        if tokens == 0 {
            return;
        }
        let model = self.effective_model_at(idx).to_string();
        let tokens = usize::try_from(tokens).unwrap_or(usize::MAX);
        if self.reported_context_windows.insert(model, tokens) != Some(tokens) {
            self.conversations[idx].bump_revision();
        }
    }

    /// The provider compacted `conv_id`'s context: say so in the chat — an
    /// automatic compaction is otherwise invisible — and move the context
    /// bar to the compacted size.
    pub fn context_compacted_to(
        &mut self,
        conv_id: &str,
        trigger: &str,
        pre_tokens: Option<u64>,
        post_tokens: Option<u64>,
    ) {
        let Some(idx) = self.find_conv_idx(conv_id) else {
            return;
        };
        let how = if trigger == "auto" {
            "automatically, near its context limit"
        } else {
            "on request"
        };
        let sizes = match (pre_tokens, post_tokens) {
            (Some(pre), Some(post)) => format!(
                ": {} → {} tokens",
                gaviero_core::history::grouped_count(pre),
                gaviero_core::history::grouped_count(post)
            ),
            _ => String::new(),
        };
        if let Some(post) = post_tokens {
            self.conversations[idx].last_token_usage =
                Some(gaviero_core::acp::protocol::TokenUsage {
                    input_tokens: post,
                    ..Default::default()
                });
        }
        self.add_system_message_at(
            idx,
            &format!("The agent compacted this conversation {how}{sizes}."),
        );
        self.conversations[idx].bump_revision();
    }

    pub fn add_system_message(&mut self, content: &str) {
        let idx = self.active_conv;
        self.add_system_message_at(idx, content);
    }

    /// System message on a specific conversation (remote reducers target
    /// non-active tabs).
    pub fn add_system_message_at(&mut self, idx: usize, content: &str) {
        let Some(conv) = self.conversations.get_mut(idx) else {
            return;
        };
        conv.push_message(ChatRole::System, content.to_string(), Vec::new());
        if idx == self.active_conv {
            self.scroll_to_bottom();
        }
    }

    /// A system message that stays, whatever the turn says after it.
    pub fn add_note_at(&mut self, idx: usize, content: &str) {
        self.add_system_message_at(idx, content);
        if let Some(conv) = self.conversations.get_mut(idx) {
            conv.kept_seq = conv.messages.last().map(|m| m.seq);
        }
    }

    // ── Active conversation helpers ─────────────────────────────

    fn messages(&self) -> &Vec<ChatMessage> {
        &self.active_conversation().messages
    }

    // NOTE: no `messages_mut`. Mutating the message list must go through
    // `Conversation::push_message` so every message gets its monotonic
    // `seq` (§2.6); a raw `&mut Vec<ChatMessage>` made it easy to push one
    // without an id.

    /// Create a new conversation and switch to it.
    /// Start renaming the active conversation. Puts current title into the input field.
    pub fn start_rename(&mut self) {
        let title = self.active_conversation().title.clone();
        self.text_input.text = title;
        self.text_input.cursor = self.text_input.char_count();
        self.renaming = true;
    }

    /// Confirm the rename — apply input as the new title.
    pub fn confirm_rename(&mut self) {
        let new_title = self.text_input.text.trim().to_string();
        if !new_title.is_empty() {
            self.active_conversation_mut().title = new_title;
        }
        self.text_input.text.clear();
        self.text_input.cursor = 0;
        self.renaming = false;
    }

    /// Cancel the rename — restore input field.
    pub fn cancel_rename(&mut self) {
        self.text_input.text.clear();
        self.text_input.cursor = 0;
        self.renaming = false;
    }

    pub fn new_conversation(&mut self) {
        let conv = Conversation::new(
            gaviero_core::session_state::new_conversation_id(),
            "New Chat".to_string(),
        );
        self.conversations.push(conv);
        self.active_conv = self.conversations.len() - 1;
        self.scroll_offset = 0;
        self.text_input.text.clear();
        self.text_input.cursor = 0;
    }

    /// Reset the agent context: drop the session + planner ledger so the next
    /// turn bootstraps fresh. Visible chat history, attachments, scroll, and
    /// input are preserved. Indexed because `/reset` can arrive from the
    /// phone for a conversation that is not the active tab (shared reducer,
    /// §2.2).
    pub fn reset_conversation_at(&mut self, idx: usize) {
        let Some(conv) = self.conversations.get_mut(idx) else {
            return;
        };
        conv.claude_session_id = None;
        conv.session_ledger = None;
        conv.pending_persisted_ledger = None;
        // A plain reset drops whatever an earlier `/handoff` carried;
        // `/handoff` sets its block again right after resetting.
        conv.carried_context = None;
        // `/add-dir` grants deliberately survive `/reset`, `/clear` and
        // `/handoff` (all three come through here): only `/remove-dir`
        // drops them.
        // Host-side replay watermark: visible pre-reset turns stay in the
        // panel but must not re-enter `Turn.replay_history` once
        // `transcript_inline_mode` returns to `Auto`. `deepseek:` keeps
        // `is_first_turn` true (no SystemInit), so without this the next
        // Auto dispatch would restuff the whole transcript.
        conv.replay_from_seq = conv.next_message_seq;
        conv.pending_turn_id = None;
        conv.pending_module_path = None;
        conv.pending_focused_folder = None;
        // T1: the server-side session is being dropped — the stored usage
        // belongs to that session, not the next one. Clear it so the
        // indicator falls back to the char estimate until the first
        // post-reset turn reports fresh numbers.
        conv.last_token_usage = None;
        conv.last_bootstrap_tokens = 0;
        conv.last_bootstrap_arms = gaviero_core::context_planner::BootstrapArms::none();
        conv.last_memory_injection_tokens = 0;
        // NOTE: `lite_next` / `no_inject_next` / `inject_arms_next` are
        // deliberately NOT cleared here. They are forward-looking one-shot
        // arms for the *next* dispatch, orthogonal to dropping past session
        // state — exactly like `workspace_wide_next`, which reset already
        // leaves alone. Clearing them was a footgun: `/reset` re-arms a
        // fresh first turn whose full bootstrap (`<repo_outline>` + impact
        // + memory) is large, and `/lite` is the documented token-saving
        // hatch (see the `/lite` handler). Wiping `lite_next` on `/reset`
        // meant arming `/lite` then `/reset` silently disarmed that hatch.
        // Suppress the visible transcript on the next first-turn dispatch.
        // Bootstrap context (graph + memory) still flows; only the
        // re-inlining of prior user/assistant turns is skipped, matching
        // the user-facing meaning of "/reset". Claude/Cursor flip this back
        // to `Auto` on SystemInit; `deepseek:` / `dsh:` flip it on the first
        // post-reset `MessageComplete`. Pre-reset turns stay excluded from
        // replay via `replay_from_seq` either way.
        conv.transcript_inline_mode = TranscriptInlineMode::Suppress;
        // HISTORY marks the next turn as the first after a reset.
        conv.reset_mark = true;
        conv.bump_revision();
        if idx == self.active_conv {
            self.text_input.text.clear();
            self.text_input.cursor = 0;
            let estimate_ctx = self.fallback_bootstrap_estimate_context();
            let msg = self.reset_post_bootstrap_message(&estimate_ctx);
            self.add_system_message(&msg);
        } else {
            // The bootstrap breakdown reads active-conversation estimate
            // state; a background reset gets the plain confirmation.
            self.add_system_message_at(idx, "Context reset — next turn bootstraps fresh.");
        }
    }

    /// Claude/Cursor restore `Auto` from SystemInit. `deepseek:` and `dsh:`
    /// never emit that event, so the first completed post-reset turn is what
    /// re-arms follow-up replay (still gated by [`Conversation::replay_from_seq`]).
    pub fn restore_transcript_inline_at(&mut self, idx: usize) {
        let Some(conv) = self.conversations.get_mut(idx) else {
            return;
        };
        conv.restore_transcript_inline();
    }

    /// Close the active conversation. If it's the last one, replace it with a fresh one.
    pub fn close_conversation(&mut self) {
        if self.conversations.len() <= 1 {
            self.conversations.clear();
            self.active_conv = 0;
            self.new_conversation();
            return;
        }
        self.conversations.remove(self.active_conv);
        if self.active_conv >= self.conversations.len() {
            self.active_conv = self.conversations.len() - 1;
        }
        self.scroll_offset = 0;
        self.scroll_pinned_to_bottom = true;
        self.text_input.text.clear();
        self.text_input.cursor = 0;
    }

    /// Close the conversation at `idx`. Closing one that is not active leaves
    /// the active one, its scroll and its typed prompt alone.
    pub fn close_conversation_at(&mut self, idx: usize) {
        if idx == self.active_conv {
            self.close_conversation();
        } else if idx < self.conversations.len() {
            self.conversations.remove(idx);
            if idx < self.active_conv {
                self.active_conv -= 1;
            }
        }
    }

    /// Hit-test chat conversation tabs. Returns `Some(index)` for a tab click,
    /// or `Some(self.conversations.len())` for the "+" button.
    pub fn conv_tab_at_x(&self, click_x: u16, area_x: u16) -> Option<usize> {
        let mut x = area_x;
        for (i, conv) in self.conversations.iter().enumerate() {
            let is_active = i == self.active_conv;
            let title: String = conv.title.chars().take(15).collect();
            let label_len = if is_active {
                format!(" [{}] ", title).len() as u16
            } else {
                format!("  {}  ", title).len() as u16
            };
            let tab_width = label_len + 1; // +1 for separator │
            if click_x >= x && click_x < x + tab_width {
                return Some(i);
            }
            x += tab_width;
        }
        // Check "+" button (space + '+')
        if click_x >= x && click_x < x + 2 {
            return Some(self.conversations.len());
        }
        None
    }

    /// Switch to conversation by index.
    pub fn switch_conversation(&mut self, idx: usize) {
        if idx < self.conversations.len() {
            self.active_conv = idx;
            self.scroll_pinned_to_bottom = true; // scroll to bottom
        }
    }

    /// Cycle to the next conversation.
    pub fn next_conversation(&mut self) {
        if !self.conversations.is_empty() {
            self.active_conv = (self.active_conv + 1) % self.conversations.len();
            self.scroll_pinned_to_bottom = true;
            self.history_index = None;
            self.history_stash.clear();
        }
    }

    /// Cycle to the previous conversation.
    pub fn prev_conversation(&mut self) {
        if !self.conversations.is_empty() {
            self.active_conv = if self.active_conv == 0 {
                self.conversations.len() - 1
            } else {
                self.active_conv - 1
            };
            self.scroll_pinned_to_bottom = true;
            self.history_index = None;
            self.history_stash.clear();
        }
    }

    // ── /handoff targets ────────────────────────────────────────

    /// `1: title, 2: title` — what `/handoff to` accepts, for error messages.
    fn handoff_tab_list(&self) -> String {
        self.conversations
            .iter()
            .enumerate()
            .map(|(i, c)| format!("{}: {}", i + 1, c.title))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Resolve `/handoff`'s target spec: `new` / `+`, a 1-based tab
    /// position (the status bar's `Chat n/N`), or a tab title — exact
    /// match first, then a unique case-insensitive substring. Errors carry
    /// a user-facing message so the command arm just prints them.
    fn resolve_handoff_target(&self, spec: &str) -> Result<HandoffTarget, String> {
        let spec = spec.trim();
        if spec.eq_ignore_ascii_case("new") || spec == "+" {
            return Ok(HandoffTarget::New);
        }
        if let Ok(n) = spec.parse::<usize>() {
            if n >= 1 && n <= self.conversations.len() {
                return Ok(HandoffTarget::Tab(n - 1));
            }
            return Err(format!(
                "No tab {n}: this session has {} tab{}. Tabs: {}",
                self.conversations.len(),
                if self.conversations.len() == 1 { "" } else { "s" },
                self.handoff_tab_list()
            ));
        }
        let needle = spec.to_ascii_lowercase();
        let exact: Vec<usize> = self
            .conversations
            .iter()
            .enumerate()
            .filter(|(_, c)| c.title.to_ascii_lowercase() == needle)
            .map(|(i, _)| i)
            .collect();
        let matches: Vec<usize> = if exact.is_empty() {
            self.conversations
                .iter()
                .enumerate()
                .filter(|(_, c)| c.title.to_ascii_lowercase().contains(&needle))
                .map(|(i, _)| i)
                .collect()
        } else {
            exact
        };
        match matches.as_slice() {
            [only] => Ok(HandoffTarget::Tab(*only)),
            [] => Err(format!(
                "No tab matches \"{spec}\". Tabs: {}",
                self.handoff_tab_list()
            )),
            many => Err(format!(
                "\"{spec}\" matches {} tabs ({}) — use the tab number instead.",
                many.len(),
                many.iter()
                    .map(|&i| format!("{}: {}", i + 1, self.conversations[i].title))
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    }

    /// Messages for multi-turn context, for the shared prompt-dispatch
    /// core (§2.2). Indexed because a remote prompt can target a
    /// conversation that is not the active tab.
    pub fn context_messages_at(&self, idx: usize) -> Vec<(&str, &str)> {
        self.replayed_messages(idx)
            .map(|m| {
                let role = match m.role {
                    ChatRole::User => "user",
                    ChatRole::Assistant => "assistant",
                    _ => "system",
                };
                (role, m.content.as_str())
            })
            .collect()
    }

    /// Where in [`Self::context_messages_at`] each prompt with a known turn
    /// is, and that turn's id.
    pub fn context_turn_ids_at(&self, idx: usize) -> Vec<(usize, String)> {
        self.replayed_messages(idx)
            .enumerate()
            .filter_map(|(i, m)| Some((i, m.turn_id.clone()?)))
            .collect()
    }

    /// What was said since the last reset.
    fn replayed_messages(&self, idx: usize) -> impl Iterator<Item = &ChatMessage> {
        let conv = &self.conversations[idx];
        conv.messages
            .iter()
            .filter(|m| m.seq >= conv.replay_from_seq)
            .filter(|m| m.role == ChatRole::User || m.role == ChatRole::Assistant)
    }

    // ── Input editing ──────────────────────────────────────────

    // ── Editing (delegates to TextInput + autocomplete) ────────

    pub fn insert_char(&mut self, ch: char) {
        self.text_input.insert_char(ch);
        self.update_autocomplete();
    }

    pub fn insert_str(&mut self, text: &str) {
        // Normalize line endings: \r in a ratatui buffer cell is sent as a
        // literal carriage-return to the terminal, which jumps the cursor to
        // column 0 and overwrites other TUI panels (Explorer, Editor).
        if text.contains('\r') {
            let normalized = crate::editor::normalize_paste_newlines(text);
            self.text_input.insert_str(&normalized);
        } else {
            self.text_input.insert_str(text);
        }
        self.update_autocomplete();
    }

    pub fn backspace(&mut self) {
        self.text_input.backspace();
        self.update_autocomplete();
    }

    pub fn delete_word_back(&mut self) {
        self.text_input.delete_word_back();
        self.update_autocomplete();
    }

    /// Forward-delete, undo and redo change the text under the popup too, so
    /// the `@`/`$` query it completes follows the new text instead of keeping
    /// the list computed for the old one.
    pub fn delete(&mut self) {
        self.text_input.delete();
        self.update_autocomplete();
    }

    pub fn undo(&mut self) {
        self.text_input.undo();
        self.update_autocomplete();
    }

    pub fn redo(&mut self) {
        self.text_input.redo();
        self.update_autocomplete();
    }

    // ── Input layout + vertical cursor movement ─────────────────

    /// Text to write into the session as the unsent prompt.
    ///
    /// Rename mode is holding a conversation title, so the last flushed draft
    /// is what should survive. History browse shows an already-sent message;
    /// the unsent prompt is the stash captured when browsing started.
    pub(crate) fn draft_to_persist(&self) -> &str {
        if self.renaming {
            self.composer_persisted.1.as_str()
        } else if self.history_index.is_some() {
            self.history_stash.as_str()
        } else {
            self.text_input.text.as_str()
        }
    }

    /// `Some((rows, draft))` when the composer should be written now.
    ///
    /// A height change, or the draft becoming empty (the prompt was sent or
    /// cleared), flushes immediately. Other edits wait until `wait` has
    /// elapsed since they first diverged from the last write, so typing does
    /// not rewrite `state.json` on every keystroke.
    pub(crate) fn take_composer_flush(
        &mut self,
        wait: std::time::Duration,
    ) -> Option<(u16, String)> {
        let rows = self.input_area_rows;
        // `draft_to_persist` borrows all of `self`. Copy the comparison out
        // before any write to `composer_dirty_since`, then copy the text
        // again only when a flush actually happens.
        let unchanged = {
            let draft = self.draft_to_persist();
            rows == self.composer_persisted.0 && draft == self.composer_persisted.1
        };
        if unchanged {
            self.composer_dirty_since = None;
            return None;
        }
        let immediate = rows != self.composer_persisted.0 || self.draft_to_persist().is_empty();
        if !immediate {
            let since = *self
                .composer_dirty_since
                .get_or_insert_with(std::time::Instant::now);
            if since.elapsed() < wait {
                return None;
            }
        }
        Some((rows, self.draft_to_persist().to_string()))
    }

    pub(crate) fn note_composer_persisted(&mut self, rows: u16, draft: String) {
        self.composer_persisted = (rows, draft);
        self.composer_dirty_since = None;
    }

    /// Put a persisted prompt-box height and unsent draft back into the input.
    pub(crate) fn restore_composer(&mut self, rows: u16, draft: &str) {
        self.input_area_rows = rows;
        if !draft.is_empty() {
            self.text_input.text = draft.to_string();
            self.text_input.cursor = self.text_input.char_count();
            self.history_index = None;
            self.history_stash.clear();
            self.renaming = false;
        }
        self.composer_persisted = (rows, draft.to_string());
        self.composer_dirty_since = None;
    }

    /// Prompt label shown to the left of the input text (must match `render_input`).
    pub fn input_prompt_label(&self) -> &'static str {
        if self.renaming {
            "Rename: "
        } else if self.active_conv_busy() {
            "Ctrl+C to cancel"
        } else if self.effective_auto_approve() {
            "[auto-approve] > "
        } else {
            "> "
        }
    }

    /// Side-panel content width → `(first_line_text_width, full_line_width)`.
    ///
    /// `panel_content_width` is the rect passed to `AgentChatState::render`
    /// (the side-panel content area). The chat block draws a left border, so
    /// the usable inner width is one column narrower.
    pub fn input_layout_widths(&self, panel_content_width: u16) -> (usize, usize) {
        self.input_layout_widths_for_inner(panel_content_width.saturating_sub(1))
    }

    fn input_layout_widths_for_inner(&self, inner_width: u16) -> (usize, usize) {
        let full_w = inner_width as usize;
        let prompt_len = self.input_prompt_label().chars().count();
        (full_w.saturating_sub(prompt_len), full_w)
    }

    /// Auto-grow the prompt box from wrapped visual lines, capped at `max_input`.
    ///
    /// Empty input stays at the 3-row minimum so the hint + cursor have room.
    pub(crate) fn auto_input_height(&self, inner_width: u16, max_input: u16) -> u16 {
        let (first_w, full_w) = self.input_layout_widths_for_inner(inner_width);
        let visual_lines = if self.text_input.text.is_empty() {
            1usize
        } else {
            self.build_visual_lines(first_w, full_w).len()
        };
        prompt_input::box_height(0, visual_lines, max_input)
    }

    /// Whether Up/Down should move within the input before history / chat scroll.
    pub fn input_has_multiple_visual_lines(&self, panel_content_width: u16) -> bool {
        if self.text_input.text.is_empty() {
            return false;
        }
        let (first_w, full_w) = self.input_layout_widths(panel_content_width);
        self.build_visual_lines(first_w, full_w).len() > 1
    }

    /// Visual line count of the current prompt at `panel_content_width`.
    pub fn input_visual_line_count(&self, panel_content_width: u16) -> usize {
        if self.text_input.text.is_empty() {
            return 1;
        }
        let (first_w, full_w) = self.input_layout_widths(panel_content_width);
        self.build_visual_lines(first_w, full_w).len()
    }

    /// True when the prompt has more visual lines than the cached input viewport.
    pub fn input_overflows_viewport(&self, panel_content_width: u16) -> bool {
        let Some(area) = self.input_area_cache else {
            return false;
        };
        if area.height == 0 || self.text_input.text.is_empty() {
            return false;
        }
        self.input_visual_line_count(panel_content_width) > area.height as usize
    }

    /// Move the input cursor by `delta` visual lines (negative = up).
    ///
    /// Used by mouse wheel / PageUp/PageDown when the prompt exceeds the input
    /// box; `render_input` keeps the cursor line visible via scroll-follow.
    /// Returns `true` when the cursor moved at least once.
    pub fn scroll_input_by_visual_lines(&mut self, delta: i32, panel_content_width: u16) -> bool {
        if delta == 0 || self.text_input.text.is_empty() {
            return false;
        }
        let before = self.text_input.cursor;
        if delta < 0 {
            for _ in 0..(-delta as usize) {
                if !self.cursor_up_in_input(panel_content_width) {
                    break;
                }
            }
        } else {
            for _ in 0..(delta as usize) {
                if !self.cursor_down_in_input(panel_content_width) {
                    break;
                }
            }
        }
        self.text_input.cursor != before
    }

    /// Move the cursor up within the input. Returns `true` when the cursor moved.
    pub fn cursor_up_in_input(&mut self, panel_content_width: u16) -> bool {
        if !self.input_has_multiple_visual_lines(panel_content_width) {
            return false;
        }
        let (first_w, full_w) = self.input_layout_widths(panel_content_width);
        self.text_input.sel_anchor = None;
        self.move_up_visual(first_w, full_w)
    }

    /// Move the cursor down within the input. Returns `true` when the cursor moved.
    pub fn cursor_down_in_input(&mut self, panel_content_width: u16) -> bool {
        if !self.input_has_multiple_visual_lines(panel_content_width) {
            return false;
        }
        let (first_w, full_w) = self.input_layout_widths(panel_content_width);
        self.text_input.sel_anchor = None;
        self.move_down_visual(first_w, full_w)
    }

    /// Extend the input selection upward by one visual line.
    pub fn select_up_in_input(&mut self, panel_content_width: u16) -> bool {
        if !self.input_has_multiple_visual_lines(panel_content_width) {
            return false;
        }
        let (first_w, full_w) = self.input_layout_widths(panel_content_width);
        self.text_input.ensure_anchor();
        self.move_up_visual(first_w, full_w)
    }

    /// Extend the input selection downward by one visual line.
    pub fn select_down_in_input(&mut self, panel_content_width: u16) -> bool {
        if !self.input_has_multiple_visual_lines(panel_content_width) {
            return false;
        }
        let (first_w, full_w) = self.input_layout_widths(panel_content_width);
        self.text_input.ensure_anchor();
        self.move_down_visual(first_w, full_w)
    }

    /// Scroll the conversation pane up by one rendered line.
    pub fn scroll_chat_up(&mut self) {
        self.scroll_offset = self.scroll_offset.saturating_sub(1);
    }

    /// Scroll the conversation pane down by one rendered line.
    pub fn scroll_chat_down(&mut self) {
        self.scroll_offset = self.scroll_offset.saturating_add(1);
    }

    /// Move cursor up one visual line given the rendering widths.
    fn move_up_visual(&mut self, first_line_width: usize, full_width: usize) -> bool {
        prompt_input::move_up_visual(
            &mut self.text_input,
            &mut self.input_goal_col,
            first_line_width,
            full_width,
        )
    }

    /// Move cursor down one visual line given the rendering widths.
    fn move_down_visual(&mut self, first_line_width: usize, full_width: usize) -> bool {
        prompt_input::move_down_visual(
            &mut self.text_input,
            &mut self.input_goal_col,
            first_line_width,
            full_width,
        )
    }

    /// Build visual lines as (start_char_idx, char_count) for the current input.
    pub(crate) fn build_visual_lines(
        &self,
        first_line_width: usize,
        full_width: usize,
    ) -> Vec<(usize, usize)> {
        prompt_input::build_visual_lines(&self.text_input.text, first_line_width, full_width)
    }

    /// Take the input text (for sending), clear the input field.
    pub fn take_input(&mut self) -> String {
        let text = self.text_input.text.clone();
        self.history_index = None;
        self.history_stash.clear();
        self.input_goal_col = None;
        self.text_input.clear();
        self.autocomplete.reset();
        text
    }

    /// Whether Up may browse sent messages instead of moving the caret.
    ///
    /// Only from an empty prompt, or while already browsing: otherwise the
    /// draft being edited would be silently replaced by an old message — e.g.
    /// Up on the first visual row of a wrapped prompt, where the caret has
    /// nowhere to go inside the input.
    pub fn can_browse_history(&self) -> bool {
        self.text_input.text.is_empty() || self.history_index.is_some()
    }

    /// Get user messages from the active conversation (chronological, owned).
    fn active_user_messages(&self) -> Vec<String> {
        self.active_conversation()
            .messages
            .iter()
            .filter(|m| m.role == ChatRole::User)
            .map(|m| m.content.clone())
            .collect()
    }

    /// Navigate history upward (older). Called when Up is pressed with empty input.
    pub fn history_up(&mut self) {
        let user_msgs = self.active_user_messages();
        if user_msgs.is_empty() {
            return;
        }
        match self.history_index {
            None => {
                self.history_stash = self.text_input.text.clone();
                let idx = user_msgs.len() - 1;
                self.history_index = Some(idx);
                self.text_input.text = user_msgs[idx].clone();
            }
            Some(idx) if idx > 0 => {
                let new_idx = idx - 1;
                self.history_index = Some(new_idx);
                self.text_input.text = user_msgs[new_idx].clone();
            }
            _ => {}
        }
        self.text_input.cursor = self.text_input.char_count();
    }

    /// Navigate history downward (newer). Called when Down is pressed while browsing history.
    pub fn history_down(&mut self) {
        let Some(idx) = self.history_index else {
            return;
        };
        let user_msgs = self.active_user_messages();
        if idx + 1 < user_msgs.len() {
            let new_idx = idx + 1;
            self.history_index = Some(new_idx);
            self.text_input.text = user_msgs[new_idx].clone();
        } else {
            self.history_index = None;
            self.text_input.text = std::mem::take(&mut self.history_stash);
        }
        self.text_input.cursor = self.text_input.char_count();
    }

    // ── Browse mode (copy from chat) ──────────────────────────

    /// Enter browse mode, selecting the last message.
    pub fn enter_browse_mode(&mut self) {
        let msg_count = self.active_conversation().messages.len();
        if msg_count == 0 {
            return;
        }
        self.browse_mode = true;
        self.browsed_msg = msg_count - 1;
    }

    /// Exit browse mode.
    pub fn exit_browse_mode(&mut self) {
        self.browse_mode = false;
    }

    // ── Mouse text selection ─────────────────────────────────────

    /// Map screen coordinates to a char index in the prompt input.
    ///
    /// Uses the same wrap + cursor-follow scroll as `render_input`, so hit
    /// testing matches what the user sees.
    pub fn screen_to_input_char(&self, col: u16, row: u16) -> Option<usize> {
        prompt_input::screen_to_char(
            self.input_area_cache?,
            &self.text_input,
            self.input_prompt_label().chars().count(),
            col,
            row,
        )
    }

    /// Begin a mouse selection in the prompt (click / drag start).
    pub fn start_input_mouse_selection(&mut self, char_idx: usize) {
        let ci = char_idx.min(self.text_input.char_count());
        self.text_input.sel_anchor = Some(ci);
        self.text_input.cursor = ci;
        self.input_dragging = true;
        self.clear_text_selection();
    }

    /// Extend the prompt mouse selection to `char_idx`.
    pub fn extend_input_mouse_selection(&mut self, char_idx: usize) {
        if !self.input_dragging {
            return;
        }
        if self.text_input.sel_anchor.is_none() {
            self.text_input.sel_anchor = Some(self.text_input.cursor);
        }
        self.text_input.cursor = char_idx.min(self.text_input.char_count());
    }

    /// End prompt mouse selection; collapse a zero-width (plain click) selection.
    pub fn end_input_mouse_selection(&mut self) {
        self.input_dragging = false;
        if self.text_input.sel_anchor == Some(self.text_input.cursor) {
            self.text_input.sel_anchor = None;
        }
    }

    /// What the code block `[copy]` button under `(col, row)` copies, if the
    /// pointer is on one.
    pub fn copy_button_at(&self, col: u16, row: u16) -> Option<&str> {
        let area = self.conv_area_cache?;
        if !area.contains((col, row).into()) {
            return None;
        }
        let (line_idx, char_idx) = self.screen_to_text_pos(col, row)?;
        let (_, _, copy) = self.line_cache.lines.get(line_idx)?;
        let button = copy.button.as_ref()?;
        (button.start..button.start + button.len)
            .contains(&char_idx)
            .then_some(button.text.as_str())
    }

    /// Destination of the transcript link under `(col, row)`: a markdown link
    /// or a file reference in an agent reply.
    pub fn link_at(&self, col: u16, row: u16) -> Option<&str> {
        let area = self.conv_area_cache?;
        if !area.contains((col, row).into()) {
            return None;
        }
        let (line_idx, char_idx) = self.screen_to_text_pos(col, row)?;
        self.link_at_text_pos(line_idx, char_idx)
    }

    /// Destination of the link covering char `char_idx` of rendered row
    /// `line_idx` (the positions [`Self::screen_to_text_pos`] returns).
    pub fn link_at_text_pos(&self, line_idx: usize, char_idx: usize) -> Option<&str> {
        let (segments, _, _) = self.line_cache.lines.get(line_idx)?;
        let mut start = 0;
        for seg in segments {
            let len = seg.text.chars().count();
            if char_idx < start + len {
                return seg.href.as_deref();
            }
            start += len;
        }
        None
    }

    /// The laid-out rows are the active conversation's.
    fn line_cache_is_current(&self) -> bool {
        self.conversations
            .get(self.active_conv)
            .is_some_and(|conv| conv.id == self.line_cache.conv_id)
    }

    /// Open or close the long tool-call marker that rendered row `line_idx`
    /// belongs to (a plain click on it). `false` when the row is not part of
    /// one.
    pub fn toggle_marker_at(&mut self, line_idx: usize) -> bool {
        if !self.line_cache_is_current() {
            return false;
        }
        let Some((_, Some(msg_idx), copy)) = self.line_cache.lines.get(line_idx) else {
            return false;
        };
        let (msg_idx, Some(fold)) = (*msg_idx, copy.fold) else {
            return false;
        };
        let Some(msg) = self.conversations[self.active_conv]
            .messages
            .get_mut(msg_idx)
        else {
            return false;
        };
        if fold.open {
            msg.open_markers.remove(&fold.ordinal);
        } else {
            msg.open_markers.insert(fold.ordinal);
        }
        true
    }

    /// Open (`open`) or close every long tool-call marker of message
    /// `msg_idx`, as laid out at the panel's current width (browse mode → / ←).
    /// How many changed.
    pub fn set_markers_open(&mut self, msg_idx: usize, open: bool) -> usize {
        if !self.line_cache_is_current() {
            return 0;
        }
        let changed: BTreeSet<usize> = self
            .line_cache
            .lines
            .iter()
            .filter(|(_, mi, _)| *mi == Some(msg_idx))
            .filter_map(|(_, _, copy)| copy.fold)
            .filter(|fold| fold.open != open)
            .map(|fold| fold.ordinal)
            .collect();
        let Some(msg) = self.conversations[self.active_conv]
            .messages
            .get_mut(msg_idx)
        else {
            return 0;
        };
        if open {
            msg.open_markers.extend(&changed);
        } else {
            msg.open_markers.clear();
        }
        changed.len()
    }

    /// Map screen coordinates to a position in the rendered lines cache.
    /// Returns (line_index, char_index) where char_index is the character offset.
    pub fn screen_to_text_pos(&self, col: u16, row: u16) -> Option<(usize, usize)> {
        let area = self.conv_area_cache?;
        if row < area.y || row >= area.y + area.height {
            return None;
        }
        let viewport_row = (row - area.y) as usize;
        let line_idx = self.scroll_offset + viewport_row;
        if line_idx >= self.rendered_lines_cache.len() {
            // Clamp to last line
            let last = self.rendered_lines_cache.len().saturating_sub(1);
            let char_count = self
                .rendered_lines_cache
                .get(last)
                .map(|(l, _)| l.chars().count())
                .unwrap_or(0);
            return Some((last, char_count));
        }
        let target_col = col.saturating_sub(area.x) as usize;
        let line = &self.rendered_lines_cache[line_idx].0;
        let mut current_col = 0usize;
        let mut char_idx = 0usize;
        for ch in line.chars() {
            let w = UnicodeWidthChar::width(ch).unwrap_or(1);
            if current_col + w > target_col {
                return Some((line_idx, char_idx));
            }
            current_col += w;
            char_idx += 1;
        }
        Some((line_idx, char_idx))
    }

    /// Start a text selection at the given position.
    pub fn start_text_selection(&mut self, line_idx: usize, char_idx: usize) {
        self.text_sel_anchor = Some((line_idx, char_idx));
        self.text_sel_end = Some((line_idx, char_idx));
        self.chat_dragging = true;
        self.chat_output_kb_cursor = None;
        // Exit browse mode if active
        self.browse_mode = false;
    }

    /// Extend the text selection to the given position.
    pub fn extend_text_selection(&mut self, line_idx: usize, char_idx: usize) {
        self.text_sel_end = Some((line_idx, char_idx));
    }

    /// Clear the text selection.
    pub fn clear_text_selection(&mut self) {
        self.text_sel_anchor = None;
        self.text_sel_end = None;
        self.chat_dragging = false;
        self.chat_output_kb_cursor = None;
    }

    /// Check if there is an active text selection in the chat output.
    pub fn has_text_selection(&self) -> bool {
        matches!((self.text_sel_anchor, self.text_sel_end), (Some(a), Some(e)) if a != e)
    }

    /// Get the ordered selection range: (start_line, start_char, end_line, end_char).
    fn text_selection_range(&self) -> Option<(usize, usize, usize, usize)> {
        let (al, ac) = self.text_sel_anchor?;
        let (el, ec) = self.text_sel_end?;
        if al < el || (al == el && ac <= ec) {
            Some((al, ac, el, ec))
        } else {
            Some((el, ec, al, ac))
        }
    }

    /// Check if a character at (line_idx, char_idx) is within the selection.
    fn is_char_selected(&self, line_idx: usize, char_idx: usize) -> bool {
        let Some((sl, sc, el, ec)) = self.text_selection_range() else {
            return false;
        };
        if sl == el && sc == ec {
            return false;
        }
        if line_idx < sl || line_idx > el {
            return false;
        }
        if line_idx == sl && line_idx == el {
            return char_idx >= sc && char_idx < ec;
        }
        if line_idx == sl {
            return char_idx >= sc;
        }
        if line_idx == el {
            return char_idx < ec;
        }
        true
    }

    /// Extract the selected text from the cached rendered lines.
    ///
    /// Gives back the source text, not the panel's layout: a soft-wrapped
    /// row is rejoined to the row above with the whitespace the wrap dropped,
    /// and screen-only indents (code block, hanging list indent) are left out.
    /// Only real line breaks become newlines, so a long shell command wrapped
    /// over several rows pastes as one line. Screen-only rows (a code block's
    /// `[copy]` header) are left out.
    pub fn selected_chat_text(&self) -> Option<String> {
        let (sl, sc, el, ec) = self.text_selection_range()?;
        crate::panels::chat_markdown::selection_copy_text(
            |i| {
                let (line, _msg_idx) = self.rendered_lines_cache.get(i)?;
                // `line_cache.lines` and `rendered_lines_cache` are laid out
                // together, row for row.
                let copy = self.line_cache.lines.get(i).map(|(_, _, copy)| copy);
                Some((line.clone(), copy))
            },
            (sl, sc),
            (el, ec),
        )
    }

    /// Move to the previous message in browse mode.
    pub fn browse_up(&mut self) {
        if self.browsed_msg > 0 {
            self.browsed_msg -= 1;
        }
    }

    /// Move to the next message in browse mode.
    pub fn browse_down(&mut self) {
        let msg_count = self.active_conversation().messages.len();
        if self.browsed_msg + 1 < msg_count {
            self.browsed_msg += 1;
        }
    }

    /// Get the content of the currently browsed message.
    pub fn browsed_message_content(&self) -> Option<String> {
        self.active_conversation()
            .messages
            .get(self.browsed_msg)
            .map(|m| m.content.clone())
    }

    // ── Keyboard selection in chat output ─────────────────────────

    /// Extend selection upward by one line in chat output.
    pub fn select_up_in_output(&mut self) {
        let total = self.rendered_lines_cache.len();
        if total == 0 {
            return;
        }
        let viewport = self
            .conv_area_cache
            .map(|a| a.height as usize)
            .unwrap_or(20);
        let cursor = self
            .chat_output_kb_cursor
            .get_or_insert_with(|| (self.scroll_offset + viewport).min(total).saturating_sub(1));
        if self.text_sel_anchor.is_none() {
            self.text_sel_anchor = Some((*cursor, 0));
        }
        if *cursor > 0 {
            *cursor -= 1;
        }
        let col = self
            .rendered_lines_cache
            .get(*cursor)
            .map(|(l, _)| l.chars().count())
            .unwrap_or(0);
        self.text_sel_end = Some((*cursor, col));
        if *cursor < self.scroll_offset {
            self.scroll_offset = *cursor;
        }
    }

    /// Extend selection downward by one line in chat output.
    pub fn select_down_in_output(&mut self) {
        let total = self.rendered_lines_cache.len();
        if total == 0 {
            return;
        }
        let viewport = self
            .conv_area_cache
            .map(|a| a.height as usize)
            .unwrap_or(20);
        let cursor = self
            .chat_output_kb_cursor
            .get_or_insert_with(|| (self.scroll_offset + viewport).min(total).saturating_sub(1));
        if self.text_sel_anchor.is_none() {
            self.text_sel_anchor = Some((*cursor, 0));
        }
        if *cursor + 1 < total {
            *cursor += 1;
        }
        let col = self
            .rendered_lines_cache
            .get(*cursor)
            .map(|(l, _)| l.chars().count())
            .unwrap_or(0);
        self.text_sel_end = Some((*cursor, col));
        if *cursor >= self.scroll_offset + viewport {
            self.scroll_offset = (*cursor + 1).saturating_sub(viewport);
        }
    }

    // ── @file autocomplete ─────────────────────────────────────

    /// Check if cursor is inside an @reference or a `/attach` argument and
    /// update autocomplete state accordingly. The actual match list is
    /// populated by the caller (which holds the workspace file list).
    fn update_autocomplete(&mut self) {
        let byte_pos = self.text_input.cursor_byte_offset();
        let text = &self.text_input.text;
        let before_cursor = &text[..byte_pos];

        // ── /model <provider:model> completion ───────────────────────────
        if let Some(rest) = before_cursor.strip_prefix("/model ")
            && !rest.contains('\n')
        {
            self.autocomplete
                .open(AutocompleteMode::ModelSpec, "/model ".len(), rest);
            return;
        }

        // ── /effort <level> completion ───────────────────────────────────
        for command in ["/effort ", "/thinking "] {
            if let Some(rest) = before_cursor.strip_prefix(command)
                && !rest.contains(char::is_whitespace)
            {
                self.autocomplete
                    .open(AutocompleteMode::Effort, command.len(), rest);
                return;
            }
        }

        // ── /attach <path> completion ────────────────────────────────────
        //
        // Only kicks in on a single-line input starting with `/attach `
        // and when the cursor is in the argument span (so `/attach foo`
        // with the cursor at the very end completes `foo`).
        if let Some(rest) = before_cursor.strip_prefix("/attach ") {
            // Bail if the argument spans a newline (e.g. user moved the
            // cursor into a multi-line prompt body).
            if !rest.contains('\n') {
                self.autocomplete
                    .open(AutocompleteMode::AttachPath, "/attach ".len(), rest);
                return;
            }
        }

        // ── /add-dir <folder> completion ─────────────────────────────────
        if let Some(rest) = before_cursor.strip_prefix("/add-dir ")
            && !rest.contains('\n')
        {
            self.autocomplete
                .open(AutocompleteMode::DirPath, "/add-dir ".len(), rest);
            return;
        }

        // ── /detach <name|all> completion ────────────────────────────────
        if let Some(rest) = before_cursor.strip_prefix("/detach ")
            && !rest.contains('\n')
        {
            self.autocomplete
                .open(AutocompleteMode::DetachName, "/detach ".len(), rest);
            return;
        }

        prompt_input::update_reference_autocomplete(&self.text_input, &mut self.autocomplete);
    }

    /// Update `$skill` autocomplete matches from the catalog.
    pub fn update_skill_autocomplete_matches(
        &mut self,
        catalog: &gaviero_core::skills::SkillCatalog,
        active_repo_id: Option<&str>,
    ) {
        prompt_input::set_skill_matches(&mut self.autocomplete, catalog, active_repo_id);
    }

    /// Update `/model` autocomplete matches from discovered provider specs.
    pub fn update_model_autocomplete_matches(&mut self, discovered: &[String]) {
        if !self.autocomplete.active || self.autocomplete.mode != AutocompleteMode::ModelSpec {
            return;
        }
        self.autocomplete.matches = gaviero_core::swarm::backend::shared::model_spec_completions(
            &self.autocomplete.query,
            discovered,
        );
        self.autocomplete.clamp_selection();
    }

    /// Update `/effort` autocomplete matches from the current model.
    pub fn update_effort_autocomplete_matches(&mut self) {
        if !self.autocomplete.active || self.autocomplete.mode != AutocompleteMode::Effort {
            return;
        }
        self.autocomplete.matches = gaviero_core::swarm::backend::effort::effort_completions(
            self.effective_model(),
            &self.autocomplete.query,
        );
        self.autocomplete.clamp_selection();
    }

    /// Update autocomplete matches from a list of workspace file paths.
    pub fn update_autocomplete_matches(&mut self, all_files: &[String]) {
        if !self.autocomplete.active
            || self.autocomplete.mode == AutocompleteMode::SkillRef
            || self.autocomplete.mode == AutocompleteMode::ModelSpec
            || self.autocomplete.mode == AutocompleteMode::Effort
            || self.autocomplete.mode == AutocompleteMode::DetachName
            || self.autocomplete.mode == AutocompleteMode::DirPath
        {
            return;
        }
        prompt_input::set_file_matches(&mut self.autocomplete, all_files);
    }

    /// Accept the currently selected autocomplete match.
    pub fn accept_autocomplete(&mut self) {
        prompt_input::accept_autocomplete(&mut self.text_input, &mut self.autocomplete);
    }

    /// Open the `/model` list again when the text so far names a provider and
    /// no model of it (`/model claude:`); the caller fills it.
    pub(crate) fn reopen_for_models(&mut self) {
        let text = &self.text_input.text;
        if text.starts_with("/model ") && text.ends_with(':') {
            self.update_autocomplete();
        }
    }

    /// Move autocomplete selection up.
    pub fn autocomplete_up(&mut self) {
        self.autocomplete.select_previous();
    }

    /// Move autocomplete selection down.
    pub fn autocomplete_down(&mut self) {
        self.autocomplete.select_next();
    }

    // ── Attachments ────────────────────────────────────────────

    /// Add a file attachment for the next message.
    pub fn add_attachment(&mut self, path: PathBuf, kind: AttachmentKind) {
        let display_name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| path.to_string_lossy().to_string());
        // Avoid duplicates by path
        if !self.attachments.iter().any(|a| a.path == path) {
            self.attachments.push(Attachment {
                path,
                display_name,
                kind,
            });
        }
    }

    /// Remove an attachment by display name. Returns true if found.
    pub fn remove_attachment(&mut self, name: &str) -> bool {
        let before = self.attachments.len();
        self.attachments.retain(|a| a.display_name != name);
        self.attachments.len() < before
    }

    /// Remove an attachment by index. Returns the display name if removed.
    pub fn remove_attachment_at(&mut self, index: usize) -> Option<String> {
        if index < self.attachments.len() {
            let removed = self.attachments.remove(index);
            Some(removed.display_name)
        } else {
            None
        }
    }

    /// Hit-test a screen coordinate against attachment-bar close (`x`) buttons.
    pub fn attachment_close_at(&self, col: u16, row: u16) -> Option<usize> {
        self.attachment_close_hits
            .iter()
            .find(|h| h.y == row && h.x == col)
            .map(|h| h.index)
    }

    /// Take attachments for sending (clears the list).
    pub fn take_attachments(&mut self) -> Vec<Attachment> {
        std::mem::take(&mut self.attachments)
    }

    /// Populate `/detach` autocomplete matches from current attachments.
    pub fn update_detach_autocomplete_matches(&mut self) {
        if !self.autocomplete.active || self.autocomplete.mode != AutocompleteMode::DetachName {
            return;
        }
        let q = self.autocomplete.query.to_lowercase();
        let mut matches: Vec<String> = Vec::new();
        // Always offer `all` first when it matches the partial (prefix or
        // substring), so `/detach a` still suggests clearing everything.
        if q.is_empty() || "all".contains(&q) {
            matches.push("all".to_string());
        }
        for a in &self.attachments {
            if (q.is_empty() || a.display_name.to_lowercase().contains(&q))
                && !matches.iter().any(|m| m == &a.display_name)
            {
                matches.push(a.display_name.clone());
            }
        }
        self.autocomplete.matches = matches;
        self.autocomplete.clamp_selection();
    }

    // ── Message management ─────────────────────────────────────

    pub fn add_user_message(&mut self, text: &str) {
        let idx = self.active_conv;
        self.add_user_message_at(idx, text);
    }

    /// User message on a specific conversation (shared by the desktop path
    /// and the remote prompt reducer).
    pub fn add_user_message_at(&mut self, idx: usize, text: &str) {
        let Some(conv) = self.conversations.get_mut(idx) else {
            return;
        };
        // Auto-title: set title from first user message (truncated)
        if conv.title == "New Chat" && conv.messages.is_empty() {
            let title: String = text.chars().take(30).collect();
            conv.title = if text.chars().count() > 30 {
                format!("{}...", title)
            } else {
                title
            };
            conv.bump_revision();
        }
        if !conv.is_streaming {
            conv.turn_seq = conv.next_message_seq;
        }
        conv.push_message(ChatRole::User, text.to_string(), Vec::new());
        if idx == self.active_conv {
            self.scroll_to_bottom();
        }
    }

    // NOTE: message finalization is `finalize_message_to(conv_id, …)`.
    // There is no active-conversation variant: a turn can finish for a
    // background conversation, and the remote mirror projects the
    // finalized message by id.

    fn scroll_to_bottom(&mut self) {
        // Will be recalculated during render
        self.scroll_pinned_to_bottom = true;
        // Exit browse mode so auto-scroll takes precedence during streaming
        self.browse_mode = false;
        // Re-enable auto-scroll during streaming
        self.user_scrolled_during_stream = false;
    }

    fn auto_scroll_during_stream(&mut self) {
        self.browse_mode = false;
        if !self.user_scrolled_during_stream {
            self.scroll_pinned_to_bottom = true;
        }
    }

    // ── Conversation-ID-targeted methods (for parallel streaming) ──

    pub fn find_conv_idx(&self, conv_id: &str) -> Option<usize> {
        self.conversations.iter().position(|c| c.id == conv_id)
    }

    pub fn append_stream_chunk_to(&mut self, conv_id: &str, text: &str) {
        let Some(idx) = self.find_conv_idx(conv_id) else {
            return;
        };
        self.conversations[idx].streaming_status = "Writing...".to_string();
        let clean = crate::widgets::render_utils::strip_ansi(text);
        let conv = &mut self.conversations[idx];
        if let Some(reply) = conv.open_reply() {
            // Text right after a tool call goes below its marker, not onto it.
            let after_marker = reply
                .tool_calls
                .last()
                .is_some_and(|name| reply.content.ends_with(&format!("\n[{name}]")));
            if after_marker && !clean.is_empty() && !clean.starts_with('\n') {
                reply.content.push_str("\n\n");
            }
            reply.content.push_str(&clean);
            if idx == self.active_conv {
                self.auto_scroll_during_stream();
            }
            return;
        }
        conv.push_message(ChatRole::Assistant, clean, Vec::new());
        if idx == self.active_conv {
            self.auto_scroll_during_stream();
        }
    }

    pub fn add_tool_call_to(&mut self, conv_id: &str, tool_name: &str) {
        let Some(idx) = self.find_conv_idx(conv_id) else {
            return;
        };
        let conv = &mut self.conversations[idx];

        // Inline tool call markers into the message content so they appear
        // in chronological order alongside text (not grouped at the end).
        let marker = format!("\n[{}]", tool_name);
        if let Some(reply) = conv.open_reply() {
            reply.content.push_str(&marker);
            reply.tool_calls.push(tool_name.to_string());
            return;
        }
        conv.push_message(ChatRole::Assistant, marker, vec![tool_name.to_string()]);
    }

    pub fn background_task_started_to(&mut self, conv_id: &str, task_id: &str, description: &str) {
        let Some(idx) = self.find_conv_idx(conv_id) else {
            return;
        };
        let conv = &mut self.conversations[idx];
        if let Some(existing) = conv.background_agents.iter_mut().find(|a| a.id == task_id) {
            existing.description = description.to_string();
            if existing.finished {
                // Woken again (e.g. its own background work): a new run.
                existing.started_at = std::time::Instant::now();
            }
            existing.finished = false;
            existing.status.clear();
            existing.summary.clear();
            existing.finished_at = None;
        } else {
            conv.background_agents.push(BackgroundAgent {
                id: task_id.to_string(),
                description: description.to_string(),
                finished: false,
                status: String::new(),
                summary: String::new(),
                started_at: std::time::Instant::now(),
                finished_at: None,
            });
        }
        conv.streaming_status = background_status_label(&conv.background_agents);
        conv.bump_revision();
        if idx == self.active_conv {
            self.auto_scroll_during_stream();
        }
    }

    pub fn background_task_finished_to(
        &mut self,
        conv_id: &str,
        task_id: &str,
        status: &str,
        summary: &str,
    ) {
        let Some(idx) = self.find_conv_idx(conv_id) else {
            return;
        };
        let conv = &mut self.conversations[idx];
        if let Some(agent) = conv
            .background_agents
            .iter_mut()
            .find(|a| a.id == task_id && !a.finished)
        {
            agent.finished = true;
            agent.status = status.to_string();
            agent.summary = summary.to_string();
            agent.finished_at = Some(std::time::Instant::now());
        }
        conv.streaming_status = background_status_label(&conv.background_agents);
        conv.bump_revision();
        if idx == self.active_conv {
            self.auto_scroll_during_stream();
        }
    }

    /// Append a compact file proposal summary to the assistant's current streaming message.
    /// Displayed as `[wrote path/to/file.rs +N -M]` inline in the chat output.
    pub fn append_deferred_summary(
        &mut self,
        conv_id: &str,
        path: &std::path::Path,
        additions: usize,
        deletions: usize,
    ) {
        let Some(idx) = self.find_conv_idx(conv_id) else {
            return;
        };
        let rel = path
            .file_name()
            .map(|f| f.to_string_lossy().to_string())
            .unwrap_or_else(|| path.to_string_lossy().to_string());
        let summary = format!("\n[wrote {} +{} -{}]", rel, additions, deletions);
        let conv = &mut self.conversations[idx];
        if let Some(reply) = conv.open_reply() {
            reply.content.push_str(&summary);
            if idx == self.active_conv {
                self.auto_scroll_during_stream();
            }
            return;
        }
        // No assistant message yet — create one with just the summary
        conv.push_message(ChatRole::Assistant, summary, Vec::new());
        if idx == self.active_conv {
            self.auto_scroll_during_stream();
        }
    }

    /// Returns the `seq` of the message that now holds `content`; `None` when
    /// there is nothing to say.
    pub fn finalize_message_to(&mut self, conv_id: &str, role: &str, content: &str) -> Option<u64> {
        let idx = self.find_conv_idx(conv_id)?;
        let chat_role = match role {
            "user" => ChatRole::User,
            "assistant" => ChatRole::Assistant,
            _ => ChatRole::System,
        };

        let clean = crate::widgets::render_utils::strip_ansi(content);
        let conv = &mut self.conversations[idx];
        let next_seq = conv.next_message_seq;
        let kept_seq = conv.kept_seq;
        // Assistant finalize must rewrite this turn's Assistant bubble even
        // when a System message was appended after streaming (disk-drift
        // warnings, etc.). Otherwise the streamed text — including a visible
        // `<turn_annotations>` sidecar — stays on screen above a new bubble.
        let open = match chat_role {
            ChatRole::Assistant => conv.open_reply(),
            _ => conv
                .messages
                .last_mut()
                .filter(|last| last.role == chat_role && Some(last.seq) != kept_seq)
                .filter(|_| !clean.is_empty()),
        };
        let done = match open {
            Some(msg) => {
                msg.content = match clean.is_empty() {
                    false => clean,
                    // Keep streamed tool markers / subagent text when the
                    // model produced no prose (background-Task-only turns).
                    // Still strip a trailing annotations sidecar so that
                    // case does not leave JSON on screen.
                    true => {
                        let stripped = gaviero_core::memory::parse_and_strip(&msg.content).stripped;
                        if stripped.trim().is_empty() { clean } else { stripped }
                    }
                };
                Some(msg.seq)
            }
            None if clean.is_empty() => None,
            None => {
                conv.push_message(chat_role, clean, Vec::new());
                Some(next_seq)
            }
        };

        conv.is_streaming = false;
        conv.streaming_status.clear();
        conv.streaming_started_at = None;
        conv.close_background_agents();
        if idx == self.active_conv {
            self.scroll_to_bottom();
        }
        done
    }

    /// Replace `<file>` blocks in the last assistant message with short summaries.
    pub fn collapse_file_blocks_in(&mut self, conv_id: &str) {
        let Some(idx) = self.find_conv_idx(conv_id) else {
            return;
        };
        if let Some(reply) = self.conversations[idx].open_reply()
            && reply.content.contains("<file path=\"")
        {
            reply.content = collapse_file_blocks(&reply.content);
        }
    }

    // ── Persistence ─────────────────────────────────────────────

    /// Load all conversations for a workspace from disk.
    pub fn load_conversations(&mut self, workspace_key: &std::path::Path) {
        use gaviero_core::session_state as ss;

        let index = ss::load_conversation_index(workspace_key);

        self.conversations.clear();
        self.active_conv = 0;
        for summary in &index.conversations {
            if let Some(stored) = ss::load_conversation(workspace_key, &summary.id) {
                let messages: Vec<ChatMessage> = stored
                    .messages
                    .into_iter()
                    .enumerate()
                    .map(|(i, m)| ChatMessage {
                        seq: i as u64 + 1,
                        role: match m.role.as_str() {
                            "user" => ChatRole::User,
                            "assistant" => ChatRole::Assistant,
                            _ => ChatRole::System,
                        },
                        content: m.content,
                        tool_calls: m.tool_calls,
                        // `0` for records written before timestamps were
                        // persisted; the renderer omits the stamp for those.
                        timestamp: m.timestamp,
                        kept: m.kept,
                        open_markers: BTreeSet::new(),
                        turn_id: m.turn_id,
                    })
                    .collect();
                // V9 §11 M4: restore the planner ledger and legacy
                // `claude_session_id` from disk so the first post-restart
                // turn can attempt resume. Fingerprint validation happens
                // lazily in `side_panel::send_chat_message` when the
                // current `ProviderProfile` is known — a model change
                // between sessions invalidates the handle there.
                //
                // Priority: prefer `session_ledger` (full state incl.
                // fingerprint + turn_count); fall back to bare
                // `continuity_handle` if an older reader/writer produced
                // only that. No handle at all → fresh bootstrap next turn.
                let claude_session_id = match (&stored.session_ledger, &stored.continuity_handle) {
                    (Some(l), _) => match &l.continuity_handle {
                        Some(gaviero_core::context_planner::ContinuityHandle::ClaudeSessionId(
                            id,
                        )) => Some(id.clone()),
                        _ => None,
                    },
                    (
                        None,
                        Some(gaviero_core::context_planner::ContinuityHandle::ClaudeSessionId(id)),
                    ) => Some(id.clone()),
                    _ => None,
                };
                // The full ledger is reconstructed on demand at send time
                // (needs the current ProviderProfile — unavailable here).
                // For now stash the persisted bytes back onto the conv so
                // the send path can call `SessionLedger::from_persisted`.
                let pending_ledger = stored.session_ledger;
                // T1: rehydrate last-known token usage so the context
                // indicator reflects the resumed session size immediately,
                // not zero-until-next-turn.
                let pending_usage = stored.last_token_usage.map(Into::into);

                // Restored messages are renumbered sequentially; the
                // counter continues past them. Remote clients resnapshot
                // on connect, so pre-restart cursors never survive anyway.
                let next_message_seq = messages
                    .last()
                    .map(|m: &ChatMessage| m.seq + 1)
                    .unwrap_or(1);
                self.conversations.push(Conversation {
                    id: stored.id,
                    conv_revision: 1,
                    next_message_seq,
                    kept_seq: None,
                    turn_seq: 0,
                    title: stored.title,
                    messages,
                    model_override: stored.model_override,
                    effort_override: stored.effort_override,
                    namespace_override: None,
                    is_streaming: false,
                    streaming_status: String::new(),
                    streaming_started_at: None,
                    background_agents: Vec::new(),
                    auto_approve: false,
                    pending_permission: None,
                    session_allowed_tools: Vec::new(),
                    turn_allowed_tools: Vec::new(),
                    turn_allow_all: false,
                    pending_turn_id: None,
                    pending_module_path: None,
                    pending_focused_folder: None,
                    workspace_wide_next: false,
                    lite_next: false,
                    no_inject_next: false,
                    inject_arms_next: gaviero_core::context_planner::BootstrapArms::none(),
                    context_mode_override: None,
                    claude_session_id,
                    // M4: in-memory ledger is rehydrated at send time from
                    // `pending_persisted_ledger` once the ProviderProfile
                    // is known. Initially None (lazy-init still triggers).
                    session_ledger: None,
                    pending_persisted_ledger: pending_ledger,
                    // Rehydrate-from-disk: this is exactly the case where
                    // re-inlining the transcript is load-bearing — Claude's
                    // server-side session may be gone, and `--resume` may
                    // refuse the stale id. Default `Auto` preserves that.
                    transcript_inline_mode: TranscriptInlineMode::Auto,
                    // Restored messages are numbered from 1, so index `i`
                    // is `seq` `i + 1`.
                    replay_from_seq: stored.replay_from_index.map_or(0, |i| i as u64 + 1),
                    last_token_usage: pending_usage,
                    last_turn_cost_usd: 0.0,
                    last_bootstrap_tokens: 0,
                    last_bootstrap_arms: gaviero_core::context_planner::BootstrapArms::none(),
                    last_memory_injection_tokens: 0,
                    carried_context: stored.carried_context,
                    session_read_folders: stored.session_read_folders,
                    reset_mark: false,
                });
            }
        }

        // Set active conversation
        if let Some(ref active_id) = index.active_id
            && let Some(idx) = self.conversations.iter().position(|c| c.id == *active_id)
        {
            self.active_conv = idx;
        }

        // Splice back anything the previous session failed to save. Runs
        // *after* `active_id` is applied so a recovered conversation wins:
        // the last journalled prompt is literally the last thing the user
        // did before the crash.
        let recovered = self.replay_prompt_journal(workspace_key);
        if recovered > 0 {
            tracing::warn!(
                "recovered {recovered} prompt(s) from the journal — the previous session did not exit cleanly"
            );
        }

        // Ensure at least one conversation exists
        if self.conversations.is_empty() {
            self.new_conversation();
        } else if self.active_conv >= self.conversations.len() {
            // Persisted `active_id` may be missing/stale; force a valid index.
            self.active_conv = 0;
        }

        self.scroll_pinned_to_bottom = true;
        self.history_index = None;
        self.history_stash.clear();
    }

    /// Splice prompts journalled since the last clean save back into the
    /// loaded conversations.
    ///
    /// [`gaviero_core::session_journal`] is checkpointed (truncated) whenever
    /// [`Self::save_conversations`] succeeds in full, so anything still in it
    /// is by construction *absent* from the saved JSON. That invariant is
    /// what lets replay skip de-duplication entirely — it can't lean on
    /// message `seq`, which is renumbered from 1 on every load, and
    /// `StoredMessage.timestamp` is only second-granular (and `0` on records
    /// written before timestamps were persisted), so it is not an identity
    /// key either. Recovered prompts are stamped with the journal entry's
    /// own `ts`, i.e. when they were dispatched, not when they were replayed.
    ///
    /// Only the user's prompts are recovered; the assistant's replies were
    /// never journalled, so each recovered run is prefixed with a system
    /// message saying so rather than silently looking like a chat where the
    /// agent ignored you.
    ///
    /// Returns the number of prompts spliced back in.
    pub fn replay_prompt_journal(&mut self, workspace_key: &std::path::Path) -> usize {
        let entries = gaviero_core::session_journal::load(workspace_key);
        if entries.is_empty() {
            return 0;
        }

        let mut recovered = 0usize;
        let mut marked: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut last_idx: Option<usize> = None;

        for entry in entries {
            // Only user prompts are written today; ignore anything else so a
            // journal from a future build can't inject unexpected roles.
            if entry.role != "user" {
                continue;
            }

            let idx = match self.find_conv_idx(&entry.conv_id) {
                Some(idx) => idx,
                None => {
                    // Conversation crashed before its first save. Rebuild it
                    // under the same id so the next save updates it rather
                    // than creating a duplicate.
                    let title = if entry.conv_title.is_empty() {
                        "Recovered Chat".to_string()
                    } else {
                        entry.conv_title.clone()
                    };
                    self.conversations
                        .push(Conversation::new(entry.conv_id.clone(), title));
                    self.conversations.len() - 1
                }
            };

            if marked.insert(entry.conv_id.clone()) {
                self.conversations[idx].push_message_at(
                    ChatRole::System,
                    "Recovered after an unclean shutdown. The prompt(s) below were saved \
                     at dispatch; the replies were not."
                        .to_string(),
                    Vec::new(),
                    entry.ts,
                );
            }

            self.conversations[idx].push_message_at(
                ChatRole::User,
                entry.text,
                Vec::new(),
                entry.ts,
            );
            self.conversations[idx].bump_revision();
            recovered += 1;
            last_idx = Some(idx);
        }

        if let Some(idx) = last_idx {
            self.active_conv = idx;
        }
        recovered
    }

    /// Save all conversations for a workspace to disk.
    pub fn save_conversations(&self, workspace_key: &std::path::Path) {
        use gaviero_core::session_state as ss;

        let mut all_saved = true;
        let mut summaries = Vec::new();
        for conv in &self.conversations {
            let stored = ss::StoredConversation {
                id: conv.id.clone(),
                title: conv.title.clone(),
                messages: conv
                    .messages
                    .iter()
                    .map(|m| ss::StoredMessage {
                        role: match m.role {
                            ChatRole::User => "user".to_string(),
                            ChatRole::Assistant => "assistant".to_string(),
                            ChatRole::System => "system".to_string(),
                        },
                        content: m.content.clone(),
                        tool_calls: m.tool_calls.clone(),
                        timestamp: m.timestamp,
                        kept: m.kept,
                        turn_id: m.turn_id.clone(),
                    })
                    .collect(),
                created: 0,
                updated: ss::now_unix(),
                model_override: conv.model_override.clone(),
                effort_override: conv.effort_override.clone(),
                // V9 §11 M4: persist planner ledger so first post-restart
                // turn can attempt resume and recover read-file cache +
                // thinking state. Fingerprint is part of the ledger and
                // invalidates the handle on model/toolset change.
                session_ledger: conv.session_ledger.as_ref().map(|l| l.to_persisted()),
                continuity_handle: conv
                    .session_ledger
                    .as_ref()
                    .and_then(|l| l.continuity_handle.clone()),
                last_token_usage: conv.last_token_usage.as_ref().map(Into::into),
                carried_context: conv.carried_context.clone(),
                session_read_folders: conv.session_read_folders.clone(),
                // Restore renumbers `seq` from 1, so the boundary travels as
                // an index; without it a restart re-inlines everything
                // `/reset` or `/handoff` dropped.
                replay_from_index: conv.replay_from_index(),
            };

            summaries.push(ss::ConversationSummary {
                id: conv.id.clone(),
                title: conv.title.clone(),
                updated: stored.updated,
                message_count: conv.messages.len(),
            });

            if let Err(e) = ss::save_conversation(workspace_key, &stored) {
                tracing::warn!("Failed to save conversation {}: {}", conv.id, e);
                all_saved = false;
            }
        }

        let active_id = self
            .conversations
            .get(self.active_conv)
            .map(|c| c.id.clone());
        let index = ss::ConversationIndex {
            conversations: summaries,
            active_id,
        };
        if let Err(e) = ss::save_conversation_index(workspace_key, &index) {
            tracing::warn!("Failed to save conversation index: {}", e);
            all_saved = false;
        }

        // Checkpoint only on a fully successful save. The journal's job is to
        // hold exactly what the JSON does not — truncating it after a partial
        // save would discard the very prompts that failed to persist.
        if all_saved {
            if let Err(e) = gaviero_core::session_journal::checkpoint(workspace_key) {
                tracing::warn!("Failed to checkpoint prompt journal: {e:#}");
            }
        } else {
            tracing::warn!(
                "conversation save was incomplete — keeping the prompt journal for recovery"
            );
        }
    }

    // ── Rendering ──────────────────────────────────────────────

    pub fn render(
        &mut self,
        area: Rect,
        buf: &mut RataBuf,
        focused: bool,
        theme: &Theme,
        pictures: &Pictures,
    ) {
        let border_style = if focused {
            Style::default().fg(theme::ACCENT)
        } else {
            Style::default().fg(theme::TEXT_DIM)
        };

        let block = Block::default()
            .borders(Borders::LEFT)
            .border_style(border_style);
        let inner = block.inner(area);
        block.render(area, buf);

        if inner.width < 4 || inner.height < 5 {
            return;
        }

        // Conversation tabs (1 line at the top)
        let tab_area = Rect {
            x: inner.x,
            y: inner.y,
            width: inner.width,
            height: 1,
        };
        self.render_conv_tabs(tab_area, buf);

        // Split remaining: conversation area + [attachments] + input area (bottom)
        let attach_height: u16 = if self.attachments.is_empty() { 0 } else { 1 };
        let remaining_y = inner.y + 1;
        let remaining_h = inner.height.saturating_sub(1);

        // Input height: a pending permission / question overlay claims what its
        // word-wrapped text needs, leaving the separator plus two conversation
        // rows visible. Otherwise user override, else auto-grow from *visual*
        // wrapped lines (not only explicit newlines — a long pasted paragraph
        // must enlarge the box the same way multi-line text does).
        let max_input = (inner.height / 2).max(3);
        let max_overlay = remaining_h.saturating_sub(attach_height + 3).max(3);
        let auto_height = self.auto_input_height(inner.width, max_input);
        let input_height: u16 = if let Some(rows) = self.pending_overlay_height(inner.width) {
            rows.clamp(3, max_overlay)
        } else if self.input_area_rows > 0 {
            self.input_area_rows.clamp(3, max_input)
        } else {
            auto_height
        };
        let conv_height = remaining_h.saturating_sub(input_height + 1 + attach_height); // +1 for separator
        let conv_area = Rect {
            x: inner.x,
            y: remaining_y,
            width: inner.width,
            height: conv_height,
        };
        let sep_y = remaining_y + conv_height;
        let attach_y = sep_y + 1;
        let input_area = Rect {
            x: inner.x,
            y: attach_y + attach_height,
            width: inner.width,
            height: input_height,
        };
        self.input_area_cache = Some(input_area);

        // Render conversation
        self.render_conversation(conv_area, buf, theme, pictures);

        // Render separator
        let sep_style = Style::default().fg(theme::BORDER_DIM);
        for x in 0..inner.width {
            let cx = inner.x + x;
            if cx < buf.area().right() && sep_y < buf.area().bottom() {
                buf[(cx, sep_y)].set_char('─').set_style(sep_style);
            }
        }

        // Render attachment bar (if any)
        if !self.attachments.is_empty() {
            self.render_attachments(
                Rect {
                    x: inner.x,
                    y: attach_y,
                    width: inner.width,
                    height: attach_height,
                },
                buf,
            );
        }

        // Render input area
        self.render_input(input_area, buf, focused, theme);

        // Render autocomplete popup above the input area
        if self.autocomplete.active && !self.autocomplete.matches.is_empty() {
            let popup_height =
                self.autocomplete.matches.len().min(prompt_input::POPUP_ROWS) as u16;
            let popup_y = sep_y.saturating_sub(popup_height);
            let popup_area = Rect {
                x: inner.x,
                y: popup_y,
                // Span the agent panel. A 50-column cap clipped long paths
                // before the filename; rows that still overflow keep the tail.
                width: inner.width,
                height: popup_height,
            };
            prompt_input::render_autocomplete(&self.autocomplete, popup_area, buf);
        }
    }

    fn render_conv_tabs(&self, area: Rect, buf: &mut RataBuf) {
        let bg = theme::TAB_BG;
        let fg_active = theme::TEXT_BRIGHT;
        let fg_inactive = theme::TEXT_DIM;

        // Clear tab bar
        for x in 0..area.width {
            let cx = area.x + x;
            if cx < buf.area().right() && area.y < buf.area().bottom() {
                buf[(cx, area.y)]
                    .set_char(' ')
                    .set_style(Style::default().bg(bg));
            }
        }

        let mut x = area.x;
        for (i, conv) in self.conversations.iter().enumerate() {
            let is_active = i == self.active_conv;
            let style = if is_active {
                Style::default()
                    .fg(fg_active)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(fg_inactive).bg(bg)
            };

            // Truncate title to fit
            let title: String = conv.title.chars().take(15).collect();
            let label = if is_active {
                format!(" [{}] ", title)
            } else {
                format!("  {}  ", title)
            };

            let bullet_style = Style::default().fg(theme::SUCCESS).bg(bg);
            for (idx, ch) in label.chars().enumerate() {
                let (out_ch, out_style) =
                    if idx == 0 && (conv.is_streaming || conv.has_running_background_agents()) {
                        ('●', bullet_style)
                    } else {
                        (ch, style)
                    };
                if x < area.x + area.width && x < buf.area().right() {
                    buf[(x, area.y)].set_char(out_ch).set_style(out_style);
                    x += 1;
                }
            }

            // Separator
            if x < area.x + area.width && x < buf.area().right() {
                buf[(x, area.y)]
                    .set_char('│')
                    .set_style(Style::default().fg(theme::BORDER_DIM).bg(bg));
                x += 1;
            }
        }

        // "+" button for new conversation
        if x + 3 < area.x + area.width {
            let plus_style = Style::default().fg(theme::ACCENT).bg(bg);
            buf[(x, area.y)].set_char(' ').set_style(plus_style);
            x += 1;
            buf[(x, area.y)].set_char('+').set_style(plus_style);
        }
    }

    /// Bring `line_cache.lines` and `rendered_lines_cache` up to date with the
    /// active conversation at `width`, re-laying out only from the first
    /// message that changed, or whose pictures arrived. Both end up holding
    /// message rows only.
    fn sync_chat_lines_with(&mut self, width: usize, pictures: Option<&Pictures>) {
        let conv = &self.conversations[self.active_conv];
        let cache = &mut self.line_cache;
        let (epoch, generation) = pictures.map_or((0, 0), |p| (p.epoch(), p.generation()));
        if cache.width != width || cache.conv_id != conv.id || cache.picture_epoch != epoch {
            cache.entries.clear();
            cache.message_lines = 0;
            cache.width = width;
            cache.conv_id.clone_from(&conv.id);
            cache.picture_epoch = epoch;
        }
        let arrived = cache.picture_generation != generation;
        cache.picture_generation = generation;
        let keep = cache
            .entries
            .iter()
            .zip(&conv.messages)
            .take_while(|(entry, msg)| entry.matches(msg) && !(arrived && entry.waiting))
            .count();
        let start = cache
            .entries
            .get(keep)
            .map_or(cache.message_lines, |entry| entry.start);
        cache.entries.truncate(keep);
        cache.lines.truncate(start);
        // Also drops the previous frame's busy indicator.
        self.rendered_lines_cache.truncate(start);
        for (msg_idx, msg) in conv.messages.iter().enumerate().skip(keep) {
            let first = cache.lines.len();
            let waiting = layout_message_with(msg_idx, msg, width, &mut cache.lines, pictures);
            self.rendered_lines_cache.extend(
                cache.lines[first..]
                    .iter()
                    .map(|(segments, mi, _)| (line_text(segments), *mi)),
            );
            cache.entries.push(CachedMessage {
                role: msg.role.clone(),
                kept: msg.kept,
                timestamp: msg.timestamp,
                content: msg.content.clone(),
                open_markers: msg.open_markers.clone(),
                start: first,
                waiting,
            });
        }
        cache.message_lines = cache.lines.len();
    }

    #[cfg(test)]
    fn sync_chat_lines(&mut self, width: usize) {
        self.sync_chat_lines_with(width, None);
    }

    fn render_conversation(
        &mut self,
        area: Rect,
        buf: &mut RataBuf,
        theme: &Theme,
        pictures: &Pictures,
    ) {
        // Cache the conversation area for mouse hit-testing
        self.conv_area_cache = Some(area);

        if area.height == 0 {
            return;
        }

        // Subtract 1 to leave room for the scrollbar column on the right edge.
        let width = area.width.saturating_sub(1) as usize;
        let browse_bg = theme::BROWSE_BG; // highlight bg for browsed message
        let trace_enabled = chat_render_trace_enabled();
        let trace_started_at = trace_enabled.then(Instant::now);
        let (trace_message_count, trace_content_bytes) = if trace_enabled {
            let messages = self.messages();
            (
                messages.len(),
                messages
                    .iter()
                    .map(|message| message.content.len())
                    .sum::<usize>(),
            )
        } else {
            (0, 0)
        };
        let trace_streaming_status = if trace_enabled && self.active_conv_streaming() {
            Some(
                self.conversations[self.active_conv]
                    .streaming_status
                    .clone(),
            )
        } else {
            None
        };

        // Lay out only the messages that changed since the last frame; the
        // busy indicator below is appended fresh every frame.
        let seen = (self.line_cache.picture_epoch, self.line_cache.picture_generation);
        let reading_the_end = self.line_cache.conv_id == self.conversations[self.active_conv].id
            && self.scroll_offset + area.height as usize >= self.line_cache.lines.len();
        self.sync_chat_lines_with(width, pictures.on().then_some(pictures));
        // A picture that arrives makes its message taller: whoever was reading
        // the end goes on reading the end.
        let now = (self.line_cache.picture_epoch, self.line_cache.picture_generation);
        let keep_the_end = reading_the_end && now != seen;
        let mut tail: Vec<TranscriptLine> = Vec::new();

        // Streaming / background-agent indicator with animated spinner
        if self.active_conv_busy() {
            let spinner_frames = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
            // Advance every ~6 ticks (~200ms at 33ms/tick)
            let frame = spinner_frames[(self.tick_count / 6) as usize % spinner_frames.len()];
            let conv = &self.conversations[self.active_conv];
            let status = &conv.streaming_status;
            let label = if status.is_empty() {
                "Thinking..."
            } else {
                status.as_str()
            };
            let elapsed_str = conv
                .streaming_started_at
                .map(|t| {
                    let secs = t.elapsed().as_secs();
                    if secs < 60 {
                        format!(" ({}s)", secs)
                    } else {
                        format!(" ({}m{}s)", secs / 60, secs % 60)
                    }
                })
                .unwrap_or_default();
            let stream_style = Style::default().fg(theme::ACCENT);
            tail.push((
                vec![crate::panels::chat_markdown::StyledSegment::new(
                    format!("{} {}{}", frame, label, elapsed_str),
                    stream_style,
                )],
                None,
                Default::default(),
            ));
            // Every background task of this turn: running ones with their
            // elapsed time, then the ones already done with how they ended.
            let agent_style = Style::default().fg(theme::TEXT_DIM);
            let mut agents: Vec<&BackgroundAgent> = conv.background_agents.iter().collect();
            agents.sort_by_key(|a| a.finished);
            for agent in agents {
                tail.push((
                    vec![crate::panels::chat_markdown::StyledSegment::new(
                        format!("  {}", agent.display_line()),
                        agent_style,
                    )],
                    None,
                    Default::default(),
                ));
            }
        }

        // `sync_chat_lines` left both vectors holding the message lines only.
        self.rendered_lines_cache
            .extend(tail.iter().map(|(segments, mi, _)| (line_text(segments), *mi)));
        self.line_cache.lines.extend(tail);
        let lines = &self.line_cache.lines;

        // In browse mode, scroll to keep the browsed message visible
        let total = lines.len();
        let viewport = area.height as usize;
        if self.browse_mode {
            // Find first and last line belonging to the browsed message
            let first_line = lines
                .iter()
                .position(|(_, mi, _)| *mi == Some(self.browsed_msg));
            let last_line = lines
                .iter()
                .rposition(|(_, mi, _)| *mi == Some(self.browsed_msg));
            if let (Some(first), Some(last)) = (first_line, last_line) {
                if first < self.scroll_offset {
                    self.scroll_offset = first;
                } else if last >= self.scroll_offset + viewport {
                    self.scroll_offset = last.saturating_sub(viewport - 1);
                }
            }
        } else if self.active_conv_busy() && !self.user_scrolled_during_stream {
            // During streaming, keep the bottom visible unless the user
            // manually scrolled away to read earlier output.
            self.scroll_offset = total.saturating_sub(viewport);
        } else if self.active_conv_busy() && self.user_scrolled_during_stream {
            // User scrolled away during streaming — if they've scrolled back
            // near the bottom, re-engage auto-scroll.
            if self.scroll_offset + viewport >= total {
                self.user_scrolled_during_stream = false;
                self.scroll_offset = total.saturating_sub(viewport);
            }
        } else if self.scroll_pinned_to_bottom
            || keep_the_end
            || self.scroll_offset + viewport >= total
        {
            // Auto-scroll to bottom when pinned or already near the end
            self.scroll_offset = total.saturating_sub(viewport);
            self.scroll_pinned_to_bottom = false;
        }

        // Render visible lines
        let default_style = theme.default_style();
        for row in 0..viewport {
            let line_idx = self.scroll_offset + row;
            let y = area.y + row as u16;

            let is_browsed = self.browse_mode
                && line_idx < lines.len()
                && lines[line_idx].1 == Some(self.browsed_msg);

            let row_bg = if is_browsed {
                browse_bg
            } else {
                default_style.bg.unwrap_or(Color::Reset)
            };

            // Clear row
            let clear_style = if is_browsed {
                Style::default().bg(browse_bg)
            } else {
                default_style
            };
            for col in 0..area.width {
                let cx = area.x + col;
                if cx < buf.area().right() && y < buf.area().bottom() {
                    buf[(cx, y)].set_char(' ').set_style(clear_style);
                }
            }

            if line_idx < lines.len() {
                let (ref segments, _, _) = lines[line_idx];
                let sel_style = Style::default().fg(theme::TAB_BG).bg(theme::ACCENT);
                let mut cx = area.x;
                let mut char_idx = 0usize;
                for seg in segments {
                    let hovered = seg.href.is_some() && seg.href == self.hovered_href;
                    let seg_style = if hovered {
                        crate::panels::chat_markdown::link_hover_style()
                    } else if is_browsed {
                        seg.style.bg(row_bg)
                    } else {
                        seg.style
                    };
                    for ch in seg.text.chars() {
                        if ch == '\r' {
                            char_idx += 1;
                            continue;
                        }
                        let display_ch = if ch == '\t' { ' ' } else { ch };
                        let ch_width = UnicodeWidthChar::width(display_ch).unwrap_or(1) as u16;
                        let final_style = if self.is_char_selected(line_idx, char_idx) {
                            sel_style
                        } else {
                            seg_style
                        };
                        if cx + ch_width <= area.x + area.width
                            && cx < buf.area().right()
                            && y < buf.area().bottom()
                        {
                            buf[(cx, y)].set_char(display_ch).set_style(final_style);
                        }
                        cx += ch_width;
                        char_idx += 1;
                    }
                }
            }
        }

        // Pictures, over every highlight: a picture cell's foreground says
        // which picture it shows.
        let picture_area = Rect { width: width as u16, ..area };
        let visible = lines.iter().skip(self.scroll_offset);
        for (y, (segments, _, _)) in (area.y..area.bottom()).zip(visible) {
            crate::panels::chat_markdown::paint_row_pictures(
                segments,
                area.x,
                y,
                picture_area,
                buf,
                pictures,
            );
        }

        // Browse mode hint
        if self.browse_mode {
            let hint = " [BROWSE] ↑↓ nav  →← open/close  Space keep  Ctrl+C copy  Esc exit ";
            let hint_style = Style::default().fg(theme::TAB_BG).bg(theme::ACCENT);
            let hint_y = area.y;
            let hint_display_w = UnicodeWidthStr::width(hint) as u16;
            let hint_x = area.x + area.width.saturating_sub(hint_display_w);
            let mut cx = hint_x;
            for ch in hint.chars() {
                let ch_w = UnicodeWidthChar::width(ch).unwrap_or(1) as u16;
                if cx + ch_w <= area.x + area.width
                    && cx < buf.area().right()
                    && hint_y < buf.area().bottom()
                {
                    buf[(cx, hint_y)].set_char(ch).set_style(hint_style);
                }
                cx += ch_w;
            }
        }

        // Scrollbar
        crate::widgets::scrollbar::render_scrollbar(area, buf, total, viewport, self.scroll_offset);

        if let Some(started_at) = trace_started_at {
            let elapsed_ms = started_at.elapsed().as_millis();
            if elapsed_ms >= chat_render_trace_threshold_ms() {
                tracing::warn!(
                    target: "agent_chat_render",
                    elapsed_ms,
                    message_count = trace_message_count,
                    content_bytes = trace_content_bytes,
                    rendered_line_count = total,
                    width,
                    height = viewport,
                    streaming = self.active_conv_streaming(),
                    streaming_status = %trace_streaming_status.as_deref().unwrap_or(""),
                    "slow agent chat render"
                );
            }
        }
    }

    /// Paint word-wrapped overlay rows between the header row and the hint row,
    /// starting at `scroll`. Returns how many rows stay hidden below.
    fn render_overlay_body(
        area: Rect,
        buf: &mut RataBuf,
        rows: &[(String, bool)],
        scroll: usize,
        text_style: Style,
        mark_style: Style,
    ) -> usize {
        let capacity = area.height.saturating_sub(2) as usize;
        if capacity == 0 {
            return rows.len();
        }
        let scroll = scroll.min(rows.len().saturating_sub(capacity));
        let x_max = area.x + area.width;
        for (i, (text, marked)) in rows.iter().skip(scroll).take(capacity).enumerate() {
            let style = if *marked { mark_style } else { text_style };
            let y = area.y + 1 + i as u16;
            // A typed answer's caret: a highlighted blank, like the prompt box's.
            match text.split_once(ASK_CARET) {
                Some((before, after)) => {
                    let cx = write_text(buf, area.x, y, x_max, before, style);
                    let caret = style.add_modifier(Modifier::REVERSED);
                    let next = write_text(buf, cx, y, x_max, " ", caret);
                    write_text(buf, next, y, x_max, after, style);
                }
                None => {
                    write_text(buf, area.x, y, x_max, text, style);
                }
            }
        }
        rows.len().saturating_sub(scroll + capacity)
    }

    fn render_input(&self, area: Rect, buf: &mut RataBuf, focused: bool, _theme: &Theme) {
        let bg = theme::INPUT_BG;
        let fg = theme::TEXT_BRIGHT;
        let style = Style::default().fg(fg).bg(bg);

        // Clear input area
        for row in 0..area.height {
            for col in 0..area.width {
                let cx = area.x + col;
                let cy = area.y + row;
                if cx < buf.area().right() && cy < buf.area().bottom() {
                    buf[(cx, cy)].set_char(' ').set_style(style);
                }
            }
        }

        // Permission / AskUserQuestion overlay: replaces normal input area
        if let Some(ref perm) = self.conversations[self.active_conv].pending_permission {
            let warn_style = Style::default()
                .fg(theme::WARNING)
                .bg(bg)
                .add_modifier(Modifier::BOLD);
            let text_style = Style::default().fg(theme::TEXT_BRIGHT).bg(bg);
            let key_style = Style::default()
                .fg(theme::ACCENT)
                .bg(bg)
                .add_modifier(Modifier::BOLD);
            let muted = Style::default().fg(theme::TEXT_DIM).bg(bg);

            let x_max = area.x + area.width;
            let hint_y = area.y + area.height.saturating_sub(1);

            // Body rows are word-wrapped to the overlay width, so a long
            // question or command stays readable instead of being cut off.
            let rows = perm.overlay_rows(area.width as usize);
            let hidden =
                Self::render_overlay_body(area, buf, &rows, perm.scroll, text_style, key_style);
            let scroll_hint = if hidden > 0 {
                format!(" PgDn ▾ +{hidden} ")
            } else if perm.scroll > 0 {
                " PgUp ▴ ".to_string()
            } else {
                String::new()
            };

            if let Some(ref ask) = perm.ask {
                write_text(
                    buf,
                    area.x,
                    area.y,
                    x_max,
                    " ❓ Agent question ",
                    warn_style,
                );
                let own = ask.custom_number();
                let position = if ask.questions.len() > 1 {
                    format!("  ↑↓ question ({}/{})", ask.focus_q + 1, ask.questions.len())
                } else {
                    String::new()
                };
                let hint = if ask.typing {
                    let others_answered = (0..ask.questions.len())
                        .filter(|&qi| qi != ask.focus_q)
                        .all(|qi| ask.is_answered(qi));
                    let enter = if others_answered { "submit" } else { "next question" };
                    format!(" Type your answer  Enter {enter}  Esc stop typing{position} ")
                } else {
                    format!(" [1-{own}] select  {own} type your own{position}  Enter submit  n deny ")
                };
                let hx = write_text(buf, area.x, hint_y, x_max, &hint, muted);
                write_text(buf, hx, hint_y, x_max, &scroll_hint, muted);
            } else {
                let header = format!(" ⚠ Permission: {} ", perm.tool_name);
                write_text(buf, area.x, area.y, x_max, &header, warn_style);

                // Last line: key hints, with y/n accented.
                let mut hx = write_text(buf, area.x, hint_y, x_max, " [", text_style);
                hx = write_text(buf, hx, hint_y, x_max, "y", key_style);
                hx = write_text(buf, hx, hint_y, x_max, "] Allow  [", text_style);
                hx = write_text(buf, hx, hint_y, x_max, "n", key_style);
                hx = write_text(buf, hx, hint_y, x_max, "] Deny ", text_style);
                if perm.session_rule(false).is_some() {
                    hx = write_text(buf, hx, hint_y, x_max, " [", text_style);
                    hx = write_text(buf, hx, hint_y, x_max, "a", key_style);
                    hx = write_text(buf, hx, hint_y, x_max, "] Allow for session ", text_style);
                }
                if perm.session_rule(true).is_some()
                    && let Some(server) = mcp_server_of(&perm.tool_name)
                {
                    hx = write_text(buf, hx, hint_y, x_max, " [", text_style);
                    hx = write_text(buf, hx, hint_y, x_max, "A", key_style);
                    let label = format!("] All {server} tools ");
                    hx = write_text(buf, hx, hint_y, x_max, &label, text_style);
                }
                if perm.turn_allow_all_offered() {
                    hx = write_text(buf, hx, hint_y, x_max, " [", text_style);
                    hx = write_text(buf, hx, hint_y, x_max, "p", key_style);
                    hx = write_text(buf, hx, hint_y, x_max, "] Allow all (this prompt) ", text_style);
                }
                write_text(buf, hx, hint_y, x_max, &scroll_hint, muted);
            }
            return;
        }

        let busy = self.active_conv_busy();
        prompt_input::render_input(
            area,
            buf,
            &prompt_input::InputView {
                input: &self.text_input,
                label: self.input_prompt_label(),
                hint: (!busy).then_some("Type a message, Enter to send"),
                show_caret: focused && !busy,
            },
        );
    }
    /// Render attachment badges in a single-line bar and record close-button
    /// hit regions. Each badge is ` name x ` — clicking the `x` removes it.
    fn render_attachments(&mut self, area: Rect, buf: &mut RataBuf) {
        self.attachment_close_hits.clear();

        let bg = theme::INPUT_BG;
        let badge_fg = theme::TEXT_BRIGHT;
        let badge_bg = theme::BADGE_BG;
        let img_badge_bg = theme::IMAGE_BADGE_BG;
        let close_style = Style::default().fg(theme::ERROR).bg(theme::BADGE_BG);
        let close_img_style = Style::default().fg(theme::ERROR).bg(theme::IMAGE_BADGE_BG);
        let label_style = Style::default().fg(theme::TEXT_DIM).bg(bg);

        let y = area.y;
        if y >= buf.area().bottom() {
            return;
        }

        for col in 0..area.width {
            let cx = area.x + col;
            if cx < buf.area().right() {
                buf[(cx, y)]
                    .set_char(' ')
                    .set_style(Style::default().bg(bg));
            }
        }

        let mut x = area.x;
        let label = " Attached: ";
        for ch in label.chars() {
            if x < area.x + area.width && x < buf.area().right() {
                buf[(x, y)].set_char(ch).set_style(label_style);
                x += 1;
            }
        }

        for index in 0..self.attachments.len() {
            let display_name = self.attachments[index].display_name.clone();
            let kind = self.attachments[index].kind.clone();
            let this_bg = if kind == AttachmentKind::Image {
                img_badge_bg
            } else {
                badge_bg
            };
            let style = Style::default().fg(badge_fg).bg(this_bg);
            let x_style = if kind == AttachmentKind::Image {
                close_img_style
            } else {
                close_style
            };

            let name_part = format!(" {} ", display_name);
            for ch in name_part.chars() {
                if x < area.x + area.width && x < buf.area().right() {
                    buf[(x, y)].set_char(ch).set_style(style);
                    x += 1;
                }
            }

            if x < area.x + area.width && x < buf.area().right() {
                self.attachment_close_hits
                    .push(AttachmentCloseHit { x, y, index });
                buf[(x, y)].set_char('x').set_style(x_style);
                x += 1;
            }

            if x < area.x + area.width && x < buf.area().right() {
                buf[(x, y)].set_char(' ').set_style(style);
                x += 1;
            }

            if x < area.x + area.width && x < buf.area().right() {
                buf[(x, y)].set_char(' ').set_style(Style::default().bg(bg));
                x += 1;
            }
        }
    }
}

/// Hidden provider context (built-in system prompt, tool schemas, auto-loaded
/// project docs) not visible in the chat panel. Used only in the composite
/// estimate when `prefix_tokens()` is unavailable.
fn hidden_provider_overhead_tokens(model: &str) -> usize {
    let provider = model.split_once(':').map(|(p, _)| p).unwrap_or("claude");
    match provider {
        "ollama" | "local" => 512,
        "codex" | "cursor" => 12_000,
        _ => 18_000,
    }
}

/// Count words by splitting on Unicode whitespace. Empty/whitespace-only
/// input yields 0.
fn count_words(s: &str) -> usize {
    // Delegates to the single estimator implementation in core
    // (`gaviero_core::history::tokens`) so the panel, the history log, and
    // the CLI cannot drift apart.
    gaviero_core::history::count_words(s)
}

/// Convert a word count to an approximate token count using the rule of
/// thumb that an LLM token is ~30% smaller than an English word:
/// `tokens ≈ words × 1.3`. Integer math: `(words × 13) / 10`.
fn words_to_tokens(words: usize) -> usize {
    gaviero_core::history::words_to_tokens(words)
}

/// Normalize a user-typed model spec to canonical `provider:model` form.
///
/// Specs that pass [`gaviero_core::swarm::backend::shared::validate_model_spec`]
/// are stored verbatim. Bare names are auto-prefixed with `claude:` so old
/// muscle memory (`/model opus`) keeps working, but the stored value is
/// always the canonical form.
fn normalize_model_spec(arg: &str) -> String {
    let trimmed = arg.trim();
    if trimmed.is_empty() {
        return trimmed.to_string();
    }
    if gaviero_core::swarm::backend::shared::validate_model_spec(trimmed).is_ok() {
        return trimmed.to_string();
    }
    // Already provider-prefixed but invalid (e.g. `deepseek:deepseek-v4`) —
    // return verbatim so validation surfaces the real error instead of
    // rewriting to `claude:deepseek:…`.
    if let Some((prefix, _)) = trimmed.split_once(':')
        && gaviero_core::swarm::backend::shared::SUPPORTED_PROVIDER_PREFIXES.contains(&prefix)
    {
        return trimmed.to_string();
    }
    // Back-compat aliases for the legacy bare/dashed shorthand.
    let canonical = match trimmed {
        "claude-sonnet" => "sonnet",
        "claude-opus" => "opus",
        "claude-haiku" => "haiku",
        "claude-fable" => "fable",
        other => other,
    };
    format!("claude:{}", canonical)
}

/// Parse `$skill` invocations from chat text.
///
/// Returns `(cleaned_text, resolved_skills, warnings)`. Unknown invocations
/// stay verbatim in the cleaned text with a non-fatal warning.
pub fn parse_skill_invocations(
    text: &str,
    catalog: &gaviero_core::skills::SkillCatalog,
    active_repo_id: Option<&str>,
) -> (
    String,
    Vec<gaviero_core::skills::ResolvedSkill>,
    Vec<gaviero_core::skills::SkillWarning>,
) {
    let mut out = String::new();
    let mut resolved = Vec::new();
    let mut warnings = Vec::new();
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        if bytes[i] != b'$' {
            out.push(text[i..].chars().next().unwrap());
            i += text[i..].chars().next().unwrap().len_utf8();
            continue;
        }

        let (bs_count, _) = count_backslashes(bytes, i);
        if bs_count % 2 == 1 {
            out.push('$');
            i += 1;
            continue;
        }
        for _ in 0..bs_count / 2 {
            out.push('\\');
        }

        let rest = &text[i + 1..];
        if rest.starts_with('{') || rest.starts_with('(') {
            out.push('$');
            i += 1;
            continue;
        }

        if let Some(parsed) = try_parse_invocation(text, i) {
            let ParsedInvocation {
                qualifier,
                name,
                args,
                raw_args,
                consumed,
            } = parsed;
            if let Some(skill) = catalog.resolve(qualifier.as_deref(), name, active_repo_id) {
                resolved.push(skill.for_turn(&args, &raw_args));
                i += consumed;
                continue;
            }
            // `$5`, `$100`: a dollar amount, not a mistyped skill.
            if name.starts_with(|c: char| c.is_ascii_digit()) && qualifier.is_none() {
                out.push('$');
                i += 1;
                continue;
            }
            warnings.push(gaviero_core::skills::SkillWarning {
                name: name.to_string(),
                message: "unknown skill".to_string(),
            });
            out.push_str(&text[i..i + consumed]);
            i += consumed;
            continue;
        }

        out.push('$');
        i += 1;
    }

    (out, resolved, warnings)
}

fn count_backslashes(bytes: &[u8], dollar_pos: usize) -> (usize, usize) {
    let mut count = 0usize;
    let mut pos = dollar_pos;
    while pos > 0 && bytes[pos - 1] == b'\\' {
        count += 1;
        pos -= 1;
    }
    (count, pos)
}

/// A skill name may start with a digit (`304-spring-security`), matching the
/// catalog's `valid_stem`. A digit-led `$…` that names no skill is left as
/// plain text without a warning, so `$5.00` and `$100` stay amounts.
fn is_name_char(c: char, first: bool) -> bool {
    if first {
        c.is_ascii_alphanumeric() || c == '_'
    } else {
        c.is_ascii_alphanumeric() || c == '_' || c == '-'
    }
}

fn parse_identifier(s: &str) -> Option<(&str, usize)> {
    let mut chars = s.char_indices();
    let (start, first) = chars.next()?;
    if !is_name_char(first, true) {
        return None;
    }
    let mut end = start + first.len_utf8();
    for (_, ch) in chars {
        if is_name_char(ch, false) {
            end += ch.len_utf8();
        } else {
            break;
        }
    }
    Some((&s[start..end], end))
}

fn parse_paren_args(s: &str) -> Option<(Vec<String>, String, usize)> {
    if !s.starts_with('(') {
        return None;
    }
    let close = s.find(')')?;
    let inner = s[1..close].trim();
    let args: Vec<String> = if inner.is_empty() {
        Vec::new()
    } else {
        inner
            .split(',')
            .map(|a| a.trim().to_string())
            .filter(|a| !a.is_empty())
            .collect()
    };
    let raw = inner.to_string();
    Some((args, raw, close + 1))
}

fn line_start_space_args(
    text: &str,
    dollar: usize,
    after_name_byte: usize,
) -> Option<(Vec<String>, String, usize)> {
    let line_start = text[..dollar].rfind('\n').map(|p| p + 1).unwrap_or(0);
    if !text[line_start..dollar].trim().is_empty() {
        return None;
    }
    let rest = &text[after_name_byte..];
    if rest.starts_with('(') {
        return None;
    }
    let line_end = rest.find('\n').unwrap_or(rest.len());
    let tail = rest[..line_end].trim();
    if tail.is_empty() {
        return Some((Vec::new(), String::new(), 0));
    }
    let args: Vec<String> = tail.split_whitespace().map(|s| s.to_string()).collect();
    let raw = tail.to_string();
    // Counted from the end of the name, so the spaces before the arguments
    // are already in it.
    Some((args, raw, line_end))
}

struct ParsedInvocation<'a> {
    qualifier: Option<String>,
    name: &'a str,
    args: Vec<String>,
    raw_args: String,
    consumed: usize,
}

fn try_parse_invocation(text: &str, dollar: usize) -> Option<ParsedInvocation<'_>> {
    let after = &text[dollar + 1..];
    let (first, first_len) = parse_identifier(after)?;

    let (qualifier, name, rest_offset) = if let Some(tail) = after.get(first_len..) {
        if let Some(stripped) = tail.strip_prefix('/') {
            let (skill_name, name_len) = parse_identifier(stripped)?;
            (
                Some(first.to_string()),
                skill_name,
                first_len + 1 + name_len,
            )
        } else {
            (None, first, first_len)
        }
    } else {
        (None, first, first_len)
    };

    let rest = &after[rest_offset..];
    let after_name_byte = dollar + 1 + rest_offset;
    let (args, raw_args, arg_len) = if let Some((a, r, l)) = parse_paren_args(rest) {
        (a, r, l)
    } else if rest.starts_with('(') {
        return None;
    } else if let Some((a, r, l)) = line_start_space_args(text, dollar, after_name_byte) {
        (a, r, l)
    } else {
        (Vec::new(), String::new(), 0)
    };

    let consumed = 1 + rest_offset + arg_len;
    Some(ParsedInvocation {
        qualifier,
        name,
        args,
        raw_args,
        consumed,
    })
}

/// Parse `@path/to/file` references from input text.
/// Returns a list of relative file paths referenced.
pub fn parse_file_references(text: &str) -> Vec<String> {
    let mut refs = Vec::new();
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        if bytes[i] == b'@' {
            // Check that @ is at start or preceded by whitespace
            if i > 0 && bytes[i - 1] != b' ' && bytes[i - 1] != b'\n' && bytes[i - 1] != b'\t' {
                i += 1;
                continue;
            }
            // Collect the reference (non-whitespace chars after @)
            let start = i + 1;
            let mut end = start;
            while end < len && bytes[end] != b' ' && bytes[end] != b'\n' && bytes[end] != b'\t' {
                end += 1;
            }
            if end > start {
                let path = &text[start..end];
                refs.push(path.to_string());
            }
            i = end;
        } else {
            i += 1;
        }
    }

    refs
}

/// Filter `<file>` blocks for display: collapse complete blocks and hide in-progress ones.
/// Append one message's transcript rows (header, body, blank separator) to
/// `out`. Reads only the fields [`CachedMessage`] keys on, plus `width`, and
/// `pictures` for a reply's images and equations: `true` when one of those is
/// still being made.
fn layout_message_with(
    msg_idx: usize,
    msg: &ChatMessage,
    width: usize,
    out: &mut Vec<TranscriptLine>,
    pictures: Option<&Pictures>,
) -> bool {
    let rich = pictures.map(|pictures| crate::panels::chat_markdown::Rich {
        pictures,
        base: None,
        latex: false,
        macros: "",
        graphics: &[],
        image_rows: REPLY_IMAGE_ROWS,
        waiting: std::cell::Cell::new(false),
    });
    let (role_label, base_style) = match msg.role {
        ChatRole::User => ("You", Style::default().fg(theme::ACCENT)),
        ChatRole::Assistant => ("Assistant", Style::default().fg(theme::TEXT_FG)),
        ChatRole::System => ("System", Style::default().fg(theme::WARNING)),
    };
    // Stamp goes in the header so the transcript reads in wall-clock
    // order after a restart, where `seq` alone only tells you the
    // order within one conversation. Omitted for timestamp `0`
    // (pre-timestamp records) rather than rendering the epoch.
    // `★` marks a message whose exchange `/handoff` will carry.
    let role_label = if msg.kept {
        format!("★ {role_label}")
    } else {
        role_label.to_string()
    };
    let prefix = match format_message_timestamp(msg.timestamp) {
        Some(stamp) => format!("{} [{}]: ", role_label, stamp),
        None => format!("{}: ", role_label),
    };

    // Filter <file> blocks and strip `<turn_annotations>` from display
    // (defense in depth — finalize also strips for storage/memory).
    let display_content = if msg.role == ChatRole::Assistant {
        filter_assistant_for_display(&msg.content)
    } else {
        filter_file_blocks_for_display(&msg.content)
    };

    if msg.role == ChatRole::Assistant && !display_content.is_empty() {
        // Render assistant messages with markdown formatting
        out.push((
            vec![crate::panels::chat_markdown::StyledSegment::new(
                prefix, base_style,
            )],
            Some(msg_idx),
            Default::default(),
        ));
        let md_lines = crate::panels::chat_markdown::format_chat_markdown_with_copy_buttons_with(
            &display_content,
            width,
            base_style,
            rich.as_ref(),
            &msg.open_markers,
        );
        for cl in md_lines {
            out.push((cl.segments, Some(msg_idx), cl.copy));
        }
    } else {
        // User/System: simple word-wrap (plain, no inline styling)
        let full_text = format!("{}{}", prefix, display_content);
        for row in crate::widgets::render_utils::wrap_rows(&full_text, width) {
            out.push((
                vec![crate::panels::chat_markdown::StyledSegment::new(
                    row.text, base_style,
                )],
                Some(msg_idx),
                crate::panels::chat_markdown::RowCopy {
                    join: row.join,
                    ..Default::default()
                },
            ));
        }
    }

    // Blank line between messages
    out.push((Vec::new(), None, Default::default()));
    rich.is_some_and(|rich| rich.waiting.get())
}

#[cfg(test)]
fn layout_message(msg_idx: usize, msg: &ChatMessage, width: usize, out: &mut Vec<TranscriptLine>) {
    layout_message_with(msg_idx, msg, width, out, None);
}

/// The most rows an image takes in a reply.
const REPLY_IMAGE_ROWS: u16 = 8;

fn filter_file_blocks_for_display(text: &str) -> String {
    use crate::app::collapse_file_blocks;

    // First collapse any complete <file ...>...</file> blocks
    let collapsed = collapse_file_blocks(text);

    // Then handle any in-progress (unclosed) <file block from streaming
    if let Some(tag_start) = collapsed.rfind("<file path=\"") {
        // Check if there's a closing </file> after this opening tag
        if collapsed[tag_start..].find("</file>").is_none() {
            // In-progress block — extract path if available and truncate
            let after_attr = tag_start + "<file path=\"".len();
            let label = if let Some(quote_end) = collapsed[after_attr..].find('"') {
                let path = &collapsed[after_attr..after_attr + quote_end];
                format!("[writing {}...]", path)
            } else {
                "[writing file...]".to_string()
            };
            let mut result = collapsed[..tag_start].to_string();
            result.push_str(&label);
            return result;
        }
    }

    collapsed
}

/// Assistant display filter: collapse `<file>` blocks and strip a trailing
/// `<turn_annotations>` sidecar so the memory JSON never reaches the user,
/// even if finalize missed the bubble (interleaved system messages).
/// The HISTORY panel's RESPONSE section shows a stored response through it
/// too, so it reads like the chat bubble it came from.
pub(crate) fn filter_assistant_for_display(text: &str) -> String {
    let collapsed = filter_file_blocks_for_display(text);
    gaviero_core::memory::parse_and_strip(&collapsed).stripped
}

/// Render a [`ChatMessage::timestamp`] for the transcript header, in the
/// machine's local timezone — the stamp is read against the user's own clock,
/// not UTC.
///
/// Returns `None` for `0` (unknown: conversations saved before timestamps were
/// persisted) so the caller can drop the stamp instead of printing the epoch.
fn format_message_timestamp(timestamp: u64) -> Option<String> {
    if timestamp == 0 {
        return None;
    }
    let utc = chrono::DateTime::from_timestamp(timestamp as i64, 0)?;
    let local: chrono::DateTime<chrono::Local> = utc.into();
    Some(local.format("%Y-%m-%d %H:%M:%S").to_string())
}

/// What `/compact` does for one conversation ([`AgentChatState::compact_action_at`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompactAction {
    /// Send this as the turn's prompt: the provider compacts its own session.
    Native(String),
    /// Trim the visible transcript gaviero replays to the provider.
    TrimReplay,
    /// Neither applies; the reason is shown to the user.
    Unsupported(&'static str),
}

/// Where `/handoff` sends the kept exchanges ([`AgentChatState::apply_slash_line`]).
///
/// `Tab` is an existing conversation; a self-reference folds back to the
/// in-place handoff in the command arm. `New` creates a tab, switches to
/// it (like Ctrl+T), then seeds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HandoffTarget {
    Tab(usize),
    New,
}

/// Shown when `/handoff`'s target cannot be resolved, and for a bare `to`.
const HANDOFF_USAGE: &str = "Usage: /handoff [to <tab|new>] — <tab> is the status bar's \
     position (`Chat n/N`) or a tab title (exact, else a unique substring). `new` creates \
     a tab. /keep lists what will be carried.";

/// Guidance sent with a native `/compact`. Summaries lose the artifact
/// trail first — paths and errors (Factory's compression evaluation, see
/// `research/cross-agent-session-compaction-2026-10-05.md`).
const COMPACT_INSTRUCTIONS: &str = "Keep verbatim: file paths, commands, error messages, \
     decisions and their reasons, the user's constraints, and open questions and next steps.";

/// Shown when a conversation holds `/add-dir` grants but its model's
/// provider cannot enforce them.
pub(crate) const ADD_DIR_UNSUPPORTED_NOTICE: &str = "/add-dir grants are not enforced for dsh:, \
     ollama: or local: models (dsh cannot take extra directories; ollama/local have no file \
     tools). Switch to claude:, codex:, cursor:, deepseek:, llamacpp: or agy: to use them.";

/// Notice for providers that cannot enforce `/add-dir` grants, by the model
/// spec's provider prefix; `None` when the provider honours them.
pub(crate) fn add_dir_unsupported_notice(model: &str) -> Option<&'static str> {
    let provider = model.split_once(':').map(|(p, _)| p).unwrap_or(model);
    matches!(provider, "dsh" | "ollama" | "local").then_some(ADD_DIR_UNSUPPORTED_NOTICE)
}

/// The task text a turn sends: the user's prompt, plus `/handoff`'s carried
/// exchanges when the planner would re-inline the transcript
/// (`is_first_turn`). The prompt stays first; a slash command is left alone
/// because Claude runs one only when it is the whole message.
pub(crate) fn with_carried_context(
    task_text: String,
    carried: Option<&str>,
    is_first_turn: bool,
) -> String {
    match carried {
        Some(carried) if is_first_turn && !task_text.trim_start().starts_with('/') => {
            format!("{task_text}\n\n{carried}")
        }
        _ => task_text,
    }
}

/// `Some(arg)` when `input` is a `/compact` command.
fn compact_command_arg(input: &str) -> Option<&str> {
    let rest = input.trim().strip_prefix("/compact")?;
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None; // e.g. `/compactfoo`
    }
    Some(rest.trim())
}

/// Mirrors core's `bg_status` wording; core follows every task event with
/// its own status, so this only bridges the gap between the two events.
/// Shell commands arrive as `$ <command>`.
fn background_status_label(agents: &[BackgroundAgent]) -> String {
    let running: Vec<&BackgroundAgent> = agents.iter().filter(|a| !a.finished).collect();
    let commands = running
        .iter()
        .filter(|a| a.description.starts_with("$ "))
        .count();
    match (running.len(), commands) {
        (0, _) => String::new(),
        (1, 1) => format!(
            "Waiting for background command: {}",
            &running[0].description[2..]
        ),
        (1, _) => format!("Background agent: {}", running[0].description),
        (n, c) if c == n => format!("Waiting for {n} background commands"),
        (n, 0) => format!("{n} background agents running"),
        (n, _) => format!("Waiting for {n} background tasks"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_skill_catalog(
        name: &str,
        body: &str,
        description: &str,
    ) -> (gaviero_core::skills::SkillCatalog, tempfile::TempDir) {
        test_skill_catalog_with_args(name, body, description, &[])
    }

    fn test_skill_catalog_with_args(
        name: &str,
        body: &str,
        description: &str,
        arguments: &[&str],
    ) -> (gaviero_core::skills::SkillCatalog, tempfile::TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        let skill_dir = tmp.path().join(".gaviero").join("skills").join(name);
        std::fs::create_dir_all(&skill_dir).unwrap();
        let args_line = if arguments.is_empty() {
            String::new()
        } else {
            format!(
                "arguments: [{}]\n",
                arguments
                    .iter()
                    .map(|a| a.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        std::fs::write(
            skill_dir.join("SKILL.md"),
            format!("---\ndescription: {description}\n{args_line}---\n{body}\n"),
        )
        .unwrap();
        let ws = gaviero_core::workspace::Workspace::single_folder(tmp.path().to_path_buf());
        let (catalog, _) =
            gaviero_core::skills::SkillCatalog::scan(&ws, std::path::Path::new("/nonexistent"));
        (catalog, tmp)
    }

    #[test]
    fn parse_skill_invocations_strips_known_skill() {
        let (catalog, _tmp) =
            test_skill_catalog("lint", "Lint the code.", "Run the linter on changed files");
        let (cleaned, resolved, warnings) = parse_skill_invocations("please $lint", &catalog, None);
        assert!(warnings.is_empty());
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].name, "lint");
        assert_eq!(cleaned, "please ");
    }

    #[test]
    fn parse_skill_invocations_parens_inline_mid_sentence() {
        let (catalog, _tmp) = test_skill_catalog(
            "migrate",
            "Migrate $0 from $1 to $2.",
            "Migrate a UI component between frameworks",
        );
        let (cleaned, resolved, _) = parse_skill_invocations(
            "fix it with $migrate(SearchBar, React, Vue) then ship",
            &catalog,
            None,
        );
        assert_eq!(cleaned, "fix it with  then ship");
        assert_eq!(resolved.len(), 1);
        assert!(resolved[0].rendered_body.contains("SearchBar"));
    }

    #[test]
    fn parse_skill_invocations_unknown_stays_verbatim_with_warning() {
        let (catalog, _tmp) =
            test_skill_catalog("known", "body", "known skill for verbatim unknown test");
        let (cleaned, resolved, warnings) =
            parse_skill_invocations("use $PATH here", &catalog, None);
        assert!(resolved.is_empty());
        assert_eq!(warnings.len(), 1);
        assert_eq!(cleaned, "use $PATH here");
    }

    #[test]
    fn parse_skill_invocations_dollar_amount_not_invocation() {
        let (catalog, _tmp) =
            test_skill_catalog("x", "body", "unused skill for dollar amount test");
        let (cleaned, resolved, warnings) =
            parse_skill_invocations("cost is $5.00 today", &catalog, None);
        assert!(resolved.is_empty());
        assert!(warnings.is_empty());
        assert_eq!(cleaned, "cost is $5.00 today");
    }

    #[test]
    fn parse_skill_invocations_name_may_start_with_a_digit() {
        let (catalog, _tmp) = test_skill_catalog(
            "304-frameworks-spring-boot-security",
            "Secure it.",
            "Spring Boot security guidelines",
        );
        let (cleaned, resolved, warnings) = parse_skill_invocations(
            "$304-frameworks-spring-boot-security review the login flow",
            &catalog,
            None,
        );
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].name, "304-frameworks-spring-boot-security");
        assert!(!cleaned.contains("$304"));

        // An unknown digit-led `$…` is plain text, not an unknown skill.
        let (cleaned, resolved, warnings) =
            parse_skill_invocations("budget $100 and $3-4 days", &catalog, None);
        assert!(resolved.is_empty());
        assert!(warnings.is_empty());
        assert_eq!(cleaned, "budget $100 and $3-4 days");
    }

    #[test]
    fn parse_skill_invocations_unknown_name_at_line_start_does_not_panic() {
        let (catalog, _tmp) = test_skill_catalog("plan", "Plan it.", "Write a plan");
        for text in ["$HOME is not set", "$HOME  é", "a\n$HOME   日本", "$HOME   "] {
            let (cleaned, resolved, warnings) = parse_skill_invocations(text, &catalog, None);
            assert_eq!(cleaned, text);
            assert!(resolved.is_empty());
            assert_eq!(warnings.len(), 1, "{text:?}");
        }
    }

    #[test]
    fn parse_skill_invocations_extra_spaces_before_args() {
        let (catalog, _tmp) = test_skill_catalog("plan", "Plan: $ARGUMENTS", "Write a plan");
        let (cleaned, resolved, warnings) =
            parse_skill_invocations("$plan   foo", &catalog, None);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(cleaned, "");
        assert_eq!(resolved.len(), 1);
        assert!(
            resolved[0].rendered_body.contains("Plan: foo"),
            "{}",
            resolved[0].rendered_body
        );

        let (cleaned, resolved, warnings) =
            parse_skill_invocations("$nope   foo", &catalog, None);
        assert_eq!(cleaned, "$nope   foo");
        assert!(resolved.is_empty());
        assert_eq!(warnings.len(), 1);
    }

    #[test]
    fn parse_skill_invocations_keeps_the_next_line() {
        let (catalog, _tmp) = test_skill_catalog("plan", "Plan: $ARGUMENTS", "Write a plan");
        for (text, expected) in [
            ("$plan  foo\nétc", "\nétc"),
            ("$plan   foo\nnext line", "\nnext line"),
            ("$nope  foo\nétc", "$nope  foo\nétc"),
        ] {
            let (cleaned, _, _) = parse_skill_invocations(text, &catalog, None);
            assert_eq!(cleaned, expected, "{text:?}");
        }
    }

    #[test]
    fn parse_skill_invocations_escape_is_literal() {
        let (catalog, _tmp) =
            test_skill_catalog("lint", "body", "lint skill for escape literal test");
        let (cleaned, resolved, warnings) =
            parse_skill_invocations(r"run \$lint(x)", &catalog, None);
        assert!(resolved.is_empty());
        assert!(warnings.is_empty());
        assert_eq!(cleaned, r"run \$lint(x)");
    }

    #[test]
    fn skill_autocomplete_insert_unique_with_args_adds_parens() {
        let (catalog, _tmp) = test_skill_catalog_with_args(
            "review",
            "Review $path",
            "review code at a path",
            &["path"],
        );
        let skill = catalog.resolve(None, "review", None).unwrap();
        let insert = prompt_input::skill_autocomplete_insert(&catalog, skill, &[skill]);
        assert_eq!(insert, "$review()");
    }

    #[test]
    fn parse_file_references_extracts_multiple_paths() {
        let refs = parse_file_references("check @src/main.rs and\n\t@docs/readme.md");
        assert_eq!(refs, vec!["src/main.rs", "docs/readme.md"]);
    }

    #[test]
    fn parse_file_references_ignores_embedded_at_symbols() {
        let refs =
            parse_file_references("mail me at user@example.com or foo@bar but inspect @src/lib.rs");
        assert_eq!(refs, vec!["src/lib.rs"]);
    }

    #[test]
    fn effective_model_prefers_conversation_override() {
        let mut state = AgentChatState::new();
        state.agent_settings.model = "claude:sonnet".to_string();
        state.conversations[state.active_conv].model_override =
            Some("ollama:qwen2.5-coder:7b".to_string());

        assert_eq!(state.effective_model(), "ollama:qwen2.5-coder:7b");
    }

    /// Scratch workspace key for the crash-recovery tests. `state_dir_for`
    /// hashes the path, so each tempdir gets its own slot under the real data
    /// directory; `Drop` removes it again.
    struct JournalScratch {
        _dir: tempfile::TempDir,
        key: std::path::PathBuf,
    }

    impl JournalScratch {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let key = dir.path().to_path_buf();
            Self { _dir: dir, key }
        }
    }

    impl Drop for JournalScratch {
        fn drop(&mut self) {
            if let Some(d) = gaviero_core::session_state::state_dir_for(&self.key) {
                let _ = std::fs::remove_dir_all(d);
            }
        }
    }

    #[test]
    fn replay_prompt_journal_splices_lost_prompts_into_an_existing_conversation() {
        let scratch = JournalScratch::new();
        let mut state = AgentChatState::new();
        let conv_id = state.conversations[0].id.clone();

        // Two prompts journalled at dispatch, then the process dies before
        // `save_session` ever runs.
        gaviero_core::session_journal::append_prompt(&scratch.key, &conv_id, "Chat", "first lost")
            .unwrap();
        gaviero_core::session_journal::append_prompt(&scratch.key, &conv_id, "Chat", "second lost")
            .unwrap();

        let recovered = state.replay_prompt_journal(&scratch.key);

        assert_eq!(recovered, 2);
        let msgs = &state.conversations[0].messages;
        assert_eq!(msgs.len(), 3, "one recovery marker plus two prompts");
        assert_eq!(msgs[0].role, ChatRole::System);
        assert!(msgs[0].content.contains("unclean shutdown"));
        assert_eq!(msgs[1].content, "first lost");
        assert_eq!(msgs[2].content, "second lost");
        assert_eq!(
            state.conversations[0].next_message_seq, 4,
            "recovered messages go through push_message and take real seqs"
        );
    }

    #[test]
    fn replay_prompt_journal_rebuilds_a_conversation_that_never_reached_disk() {
        // A conversation created and prompted in the same session that
        // crashed: nothing about it exists in index.json.
        let scratch = JournalScratch::new();
        let mut state = AgentChatState::new();

        gaviero_core::session_journal::append_prompt(
            &scratch.key,
            "ghost-conv",
            "Ghost Title",
            "prompt from a chat that never saved",
        )
        .unwrap();

        let recovered = state.replay_prompt_journal(&scratch.key);

        assert_eq!(recovered, 1);
        let idx = state
            .find_conv_idx("ghost-conv")
            .expect("missing conversation is rebuilt under its original id");
        assert_eq!(
            state.conversations[idx].title, "Ghost Title",
            "title the user actually saw is carried in the journal"
        );
        assert_eq!(
            state.active_conv, idx,
            "the last journalled prompt is where the user left off"
        );
    }

    #[test]
    fn replay_prompt_journal_on_a_clean_start_changes_nothing() {
        let scratch = JournalScratch::new();
        let mut state = AgentChatState::new();

        assert_eq!(state.replay_prompt_journal(&scratch.key), 0);
        assert!(
            state.conversations[0].messages.is_empty(),
            "no journal means no recovery marker"
        );
    }

    #[test]
    fn checkpoint_on_clean_save_stops_prompts_being_replayed_twice() {
        // The load-bearing invariant: because `save_conversations` truncates
        // the journal on success, a clean exit leaves nothing to replay — so
        // replay needs no de-duplication against the saved JSON.
        let scratch = JournalScratch::new();
        let mut state = AgentChatState::new();
        let conv_id = state.conversations[0].id.clone();

        gaviero_core::session_journal::append_prompt(&scratch.key, &conv_id, "Chat", "a prompt")
            .unwrap();
        state.add_user_message_at(0, "a prompt");

        state.save_conversations(&scratch.key);
        assert!(
            gaviero_core::session_journal::is_empty(&scratch.key),
            "a fully successful save checkpoints the journal"
        );

        let mut reloaded = AgentChatState::new();
        reloaded.load_conversations(&scratch.key);

        let idx = reloaded
            .find_conv_idx(&conv_id)
            .expect("conversation loads");
        assert_eq!(
            reloaded.conversations[idx].messages.len(),
            1,
            "the prompt is restored from JSON exactly once, not duplicated by replay"
        );
        assert!(
            !reloaded.conversations[idx]
                .messages
                .iter()
                .any(|m| m.role == ChatRole::System && m.content.contains("unclean shutdown")),
            "a clean exit must not be reported as a crash recovery"
        );
    }

    #[test]
    fn message_timestamps_survive_a_save_load_round_trip() {
        // The whole point of persisting the stamp: after a restart the
        // transcript must still say when each turn happened.
        let scratch = JournalScratch::new();
        let mut state = AgentChatState::new();
        let conv_id = state.conversations[0].id.clone();

        state.conversations[0].push_message_at(
            ChatRole::User,
            "when did I ask this?".to_string(),
            Vec::new(),
            1_757_000_000,
        );
        state.conversations[0].push_message_at(
            ChatRole::Assistant,
            "at the time shown".to_string(),
            Vec::new(),
            1_757_000_042,
        );

        state.save_conversations(&scratch.key);

        let mut reloaded = AgentChatState::new();
        reloaded.load_conversations(&scratch.key);
        let idx = reloaded
            .find_conv_idx(&conv_id)
            .expect("conversation loads");
        let msgs = &reloaded.conversations[idx].messages;

        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].timestamp, 1_757_000_000);
        assert_eq!(
            msgs[1].timestamp, 1_757_000_042,
            "each message keeps its own stamp, not the conversation's"
        );
    }

    #[test]
    fn the_turn_of_a_prompt_is_saved_and_old_files_load_without() {
        let scratch = JournalScratch::new();
        let mut state = AgentChatState::new();
        let conv_id = state.conversations[0].id.clone();
        state.add_user_message("read it");
        state.conversations[0].messages[0].turn_id = Some("turn-1".to_string());
        push_assistant(&mut state, "done", Vec::new());
        state.save_conversations(&scratch.key);

        let load = || {
            let mut reloaded = AgentChatState::new();
            reloaded.load_conversations(&scratch.key);
            let idx = reloaded.find_conv_idx(&conv_id).expect("conversation loads");
            assert_eq!(reloaded.conversations[idx].messages.len(), 2);
            reloaded.context_turn_ids_at(idx)
        };
        assert_eq!(load(), [(0, "turn-1".to_string())]);

        // As gaviero wrote it before turns were kept.
        let file = gaviero_core::session_state::state_dir_for(&scratch.key)
            .unwrap()
            .join(format!("conversations/{conv_id}.json"));
        let mut old: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        for message in old["messages"].as_array_mut().unwrap() {
            message.as_object_mut().unwrap().remove("turn_id");
        }
        std::fs::write(&file, old.to_string()).unwrap();
        assert!(load().is_empty());
    }

    #[test]
    fn turn_ids_point_at_the_replayed_prompts() {
        let mut state = AgentChatState::new();
        let ask = |state: &mut AgentChatState, text: &str, turn: Option<&str>| {
            state.add_user_message(text);
            state.conversations[0].messages.last_mut().unwrap().turn_id = turn.map(String::from);
            push_assistant(state, &format!("answer to {text}"), Vec::new());
        };
        ask(&mut state, "before the reset", Some("t0"));
        state.text_input.text = "/reset".to_string();
        assert!(state.process_slash_command());
        assert!(state.context_turn_ids_at(0).is_empty(), "a reset leaves no turn");

        ask(&mut state, "one", Some("t1"));
        state.add_system_message("a notice");
        ask(&mut state, "without a turn", None);
        ask(&mut state, "two", Some("t2"));

        let ids = state.context_turn_ids_at(0);
        assert_eq!(ids.len(), 2);
        let context = state.context_messages_at(0);
        for ((index, id), (turn, text)) in ids.iter().zip([("t1", "one"), ("t2", "two")]) {
            assert_eq!(id, turn);
            assert_eq!(context[*index], ("user", text));
        }
    }

    #[test]
    fn push_message_stamps_now_and_preserves_ordering() {
        let before = gaviero_core::session_state::now_unix();
        let mut conv = Conversation::new("c1".to_string(), "Chat".to_string());
        conv.push_message(ChatRole::User, "hi".to_string(), Vec::new());
        let after = gaviero_core::session_state::now_unix();

        let ts = conv.messages[0].timestamp;
        assert!(
            ts >= before && ts <= after,
            "live messages are stamped at push time ({ts} not in {before}..={after})"
        );
    }

    #[test]
    fn replay_prompt_journal_stamps_prompts_with_their_dispatch_time() {
        // A recovered prompt was typed before the crash. Stamping it "now"
        // would date the whole recovered run to the restart instead.
        let scratch = JournalScratch::new();
        let mut state = AgentChatState::new();
        let conv_id = state.conversations[0].id.clone();

        gaviero_core::session_journal::append_prompt(&scratch.key, &conv_id, "Chat", "lost prompt")
            .unwrap();
        let journalled_ts = gaviero_core::session_journal::load(&scratch.key)[0].ts;

        assert_eq!(state.replay_prompt_journal(&scratch.key), 1);

        let msgs = &state.conversations[0].messages;
        assert_eq!(
            msgs[1].timestamp, journalled_ts,
            "the prompt carries the journal's dispatch time"
        );
        assert_eq!(
            msgs[0].timestamp, journalled_ts,
            "the recovery marker is dated with the run it introduces"
        );
    }

    #[test]
    fn format_message_timestamp_omits_an_unknown_stamp() {
        assert_eq!(
            format_message_timestamp(0),
            None,
            "0 means 'not recorded' — rendering it would claim 1970"
        );
    }

    #[test]
    fn format_message_timestamp_renders_date_and_time() {
        let rendered = format_message_timestamp(1_757_000_000).expect("a real instant formats");

        // Local timezone, so assert the shape rather than a fixed instant.
        assert_eq!(rendered.len(), 19, "YYYY-MM-DD HH:MM:SS");
        let (date, time) = rendered
            .split_once(' ')
            .expect("date and time are both present");
        assert_eq!(date.matches('-').count(), 2);
        assert_eq!(time.matches(':').count(), 2);
        assert!(date.starts_with("2025") || date.starts_with("2026"));
    }

    #[test]
    fn normalize_model_spec_keeps_prefixed_specs_unchanged() {
        for spec in [
            "claude:opus",
            "claude:sonnet[1m]",
            "codex:gpt-5.5",
            "cursor:auto",
            "cursor:composer-2.5",
            "cursor:claude-4.6-opus-high-thinking",
            "ollama:qwen2.5-coder:7b",
            "local:qwen2.5-coder:14b",
            "deepseek:deepseek-flash",
            "deepseek:deepseek-v4-pro",
            "deepseek:deepseek-v4-flash",
            "dsh:deepseek-flash",
            "dsh:deepseek-v4-pro",
            "dsh:deepseek-v4-flash",
            "llamacpp:qwen3.8-27b",
            "llamacpp:default",
        ] {
            assert_eq!(normalize_model_spec(spec), spec);
        }
    }

    #[test]
    fn normalize_model_spec_auto_prefixes_bare_claude_aliases() {
        assert_eq!(normalize_model_spec("opus"), "claude:opus");
        assert_eq!(normalize_model_spec("sonnet"), "claude:sonnet");
        assert_eq!(normalize_model_spec("haiku"), "claude:haiku");
        assert_eq!(normalize_model_spec("opusplan"), "claude:opusplan");
        assert_eq!(normalize_model_spec("fable"), "claude:fable");
        // Dashed legacy aliases collapse to canonical Claude alias.
        assert_eq!(normalize_model_spec("claude-opus"), "claude:opus");
        assert_eq!(normalize_model_spec("claude-sonnet"), "claude:sonnet");
        assert_eq!(normalize_model_spec("claude-haiku"), "claude:haiku");
        assert_eq!(normalize_model_spec("claude-fable"), "claude:fable");
    }

    #[test]
    fn process_slash_command_model_sets_override_and_clears_input() {
        let mut state = AgentChatState::new();
        state.text_input.text = "/model ollama:qwen2.5-coder:7b".to_string();
        state.text_input.cursor = state.text_input.text.len();

        let handled = state.process_slash_command();

        assert!(handled);
        assert_eq!(
            state.conversations[state.active_conv]
                .model_override
                .as_deref(),
            Some("ollama:qwen2.5-coder:7b")
        );
        assert!(state.text_input.text.is_empty());
    }

    #[test]
    fn process_slash_command_model_rejects_unknown_deepseek_model() {
        let mut state = AgentChatState::new();
        state.text_input.text = "/model deepseek:deepseek-v4".to_string();
        state.text_input.cursor = state.text_input.text.len();

        let handled = state.process_slash_command();

        assert!(handled);
        assert!(
            state.conversations[state.active_conv]
                .model_override
                .is_none()
        );
        let last = state.conversations[state.active_conv]
            .messages
            .last()
            .expect("system error message");
        assert!(last.content.contains("Invalid model spec"));
    }

    #[test]
    fn process_slash_command_model_accepts_deepseek_flash() {
        let mut state = AgentChatState::new();
        state.text_input.text = "/model deepseek:deepseek-flash".to_string();
        state.text_input.cursor = state.text_input.text.len();

        let handled = state.process_slash_command();

        assert!(handled);
        assert_eq!(
            state.conversations[state.active_conv]
                .model_override
                .as_deref(),
            Some("deepseek:deepseek-flash")
        );
    }

    #[test]
    fn process_slash_command_model_accepts_deepseek_v4_pro() {
        let mut state = AgentChatState::new();
        state.text_input.text = "/model deepseek:deepseek-v4-pro".to_string();
        state.text_input.cursor = state.text_input.text.len();

        let handled = state.process_slash_command();

        assert!(handled);
        assert_eq!(
            state.conversations[state.active_conv]
                .model_override
                .as_deref(),
            Some("deepseek:deepseek-v4-pro")
        );
    }

    #[test]
    fn process_slash_command_model_preserves_cursor_prefix_verbatim() {
        // Regression: `/model cursor:composer-2.5` previously fell through
        // `normalize_model_spec`'s unknown-prefix branch and was stored
        // as `claude:cursor:composer-2.5`. Pass-through now delegates to
        // core's `validate_model_spec` so new providers need no TUI guard.
        let mut state = AgentChatState::new();
        state.text_input.text = "/model cursor:composer-2.5".to_string();
        state.text_input.cursor = state.text_input.text.len();

        let handled = state.process_slash_command();

        assert!(handled);
        assert_eq!(
            state.conversations[state.active_conv]
                .model_override
                .as_deref(),
            Some("cursor:composer-2.5")
        );
    }

    #[test]
    fn process_slash_command_model_accepts_dsh_prefix() {
        let mut state = AgentChatState::new();
        state.text_input.text = "/model dsh:deepseek-v4-pro".to_string();
        state.text_input.cursor = state.text_input.text.len();

        let handled = state.process_slash_command();

        assert!(handled);
        assert_eq!(
            state.conversations[state.active_conv]
                .model_override
                .as_deref(),
            Some("dsh:deepseek-v4-pro")
        );
    }

    #[test]
    fn process_slash_command_model_help_lists_dsh_prefix() {
        let mut state = AgentChatState::new();
        state.text_input.text = "/model".to_string();
        state.text_input.cursor = state.text_input.text.len();

        let handled = state.process_slash_command();
        assert!(handled);
        let last = state.conversations[state.active_conv]
            .messages
            .last()
            .expect("help message");
        assert!(last.content.contains("`dsh:`"), "{}", last.content);
    }

    #[test]
    fn process_slash_command_effort_help_lists_the_models_levels() {
        let mut state = AgentChatState::new();
        let active = state.active_conv;
        state.conversations[active].model_override = Some("dsh:deepseek-flash".to_string());
        state.text_input.text = "/effort".to_string();
        state.text_input.cursor = state.text_input.text.len();

        let handled = state.process_slash_command();
        assert!(handled);
        let last = state.conversations[state.active_conv]
            .messages
            .last()
            .expect("help message");
        assert!(last.content.contains("low, high, max"), "{}", last.content);
    }

    #[test]
    fn effort_argument_completes_the_current_models_levels() {
        let mut state = AgentChatState::new();
        let active = state.active_conv;
        state.conversations[active].model_override = Some("dsh:deepseek-flash".to_string());
        state.text_input.text = "/effort h".to_string();
        state.text_input.cursor = state.text_input.text.chars().count();
        state.update_autocomplete();
        state.update_effort_autocomplete_matches();

        assert!(state.autocomplete.active);
        assert_eq!(state.autocomplete.mode, AutocompleteMode::Effort);
        assert_eq!(state.autocomplete.matches, ["high"]);

        state.accept_autocomplete();
        assert_eq!(state.text_input.text, "/effort high");
    }

    #[test]
    fn effort_the_model_lacks_is_refused() {
        let mut state = AgentChatState::new();
        let active = state.active_conv;
        state.conversations[active].model_override = Some("dsh:deepseek-flash".to_string());
        state.conversations[active].effort_override = Some("high".to_string());
        state.text_input.text = "/effort medium".to_string();
        state.text_input.cursor = state.text_input.text.len();

        assert!(state.process_slash_command());
        assert_eq!(state.conversations[active].effort_override.as_deref(), Some("high"));
        let last = state.conversations[active].messages.last().unwrap();
        assert!(last.content.contains("no `medium` effort"), "{}", last.content);
    }

    #[test]
    fn switching_model_moves_an_effort_the_new_model_lacks() {
        let mut state = AgentChatState::new();
        let active = state.active_conv;
        state.conversations[active].effort_override = Some("medium".to_string());
        state.text_input.text = "/model dsh:deepseek-flash".to_string();
        state.text_input.cursor = state.text_input.text.len();

        assert!(state.process_slash_command());
        assert_eq!(state.conversations[active].effort_override.as_deref(), Some("high"));
        let last = state.conversations[active].messages.last().unwrap();
        assert!(last.content.contains("Effort changed to `high`"), "{}", last.content);
    }

    #[test]
    fn switching_to_cursor_clears_the_effort_level() {
        let mut state = AgentChatState::new();
        let active = state.active_conv;
        state.conversations[active].effort_override = Some("high".to_string());
        state.text_input.text = "/model cursor:composer-2.5".to_string();
        state.text_input.cursor = state.text_input.text.len();

        assert!(state.process_slash_command());
        assert_eq!(state.conversations[active].effort_override.as_deref(), Some("auto"));
    }

    #[test]
    fn switching_model_leaves_a_valid_effort_alone() {
        let mut state = AgentChatState::new();
        let active = state.active_conv;
        state.conversations[active].effort_override = Some("high".to_string());
        state.text_input.text = "/model dsh:deepseek-flash".to_string();
        state.text_input.cursor = state.text_input.text.len();

        assert!(state.process_slash_command());
        assert_eq!(state.conversations[active].effort_override.as_deref(), Some("high"));
        let last = state.conversations[active].messages.last().unwrap();
        assert!(!last.content.contains("Effort changed"), "{}", last.content);
    }

    #[test]
    fn process_slash_command_rename_with_arg_renames_active_tab() {
        let mut state = AgentChatState::new();
        let original = state.active_conversation().title.clone();
        state.text_input.text = "/rename my refactor branch".to_string();
        state.text_input.cursor = state.text_input.text.len();

        let handled = state.process_slash_command();

        assert!(handled);
        assert_eq!(state.active_conversation().title, "my refactor branch");
        assert_ne!(state.active_conversation().title, original);
        assert!(state.text_input.text.is_empty());
        assert!(!state.renaming);
    }

    #[test]
    fn process_slash_command_rename_bare_starts_interactive_rename() {
        let mut state = AgentChatState::new();
        let title = state.active_conversation().title.clone();
        state.text_input.text = "/rename".to_string();
        state.text_input.cursor = state.text_input.text.len();

        let handled = state.process_slash_command();

        assert!(handled);
        assert!(state.renaming);
        // Interactive rename pre-fills the input with the current title (same as F2).
        assert_eq!(state.text_input.text, title);
    }

    #[test]
    fn process_slash_command_double_slash_forwards_stripped_to_agent() {
        // `//foo bar` is the explicit "send raw to agent" marker.
        // process_slash_command must return false (so the caller falls
        // through to send_chat_message) AND rewrite the input buffer
        // to the canonical single-slash form. send_chat_message owns
        // add_user_message on the forwarded path, so nothing may be
        // appended to the conversation here.
        let mut state = AgentChatState::new();
        state.text_input.text = "//init please".to_string();
        state.text_input.cursor = state.text_input.text.len();

        let handled = state.process_slash_command();

        assert!(!handled);
        assert_eq!(state.text_input.text, "/init please");
        assert!(state.conversations[state.active_conv].messages.is_empty());
    }

    #[test]
    fn process_slash_command_unknown_single_slash_reports_error() {
        // Single-slash unknown commands must NOT silently leak to the
        // agent — typos like `/modle` should produce a local error.
        let mut state = AgentChatState::new();
        state.text_input.text = "/modle".to_string();
        state.text_input.cursor = state.text_input.text.len();

        let handled = state.process_slash_command();

        assert!(handled);
        assert!(state.text_input.text.is_empty());
        let messages = &state.conversations[state.active_conv].messages;
        assert!(
            messages
                .iter()
                .any(|m| m.role == ChatRole::System && m.content.contains("Unknown command")),
            "expected an Unknown-command system message, got {:?}",
            messages
        );
    }

    /// Scripts run only from the SWARM panel: chat has no command for them,
    /// and the text must not reach the agent as a request to run one.
    #[test]
    fn process_slash_command_does_not_run_scripts_from_chat() {
        let mut state = AgentChatState::new();
        state.text_input.text = "/run audit".to_string();
        state.text_input.cursor = state.text_input.text.len();

        assert!(state.process_slash_command());

        assert!(state.text_input.text.is_empty());
        let messages = &state.conversations[state.active_conv].messages;
        assert!(
            messages
                .iter()
                .any(|m| m.role == ChatRole::System && m.content.contains("Unknown command")),
            "expected an Unknown-command system message, got {:?}",
            messages
        );
    }

    #[test]
    fn process_slash_command_returns_false_for_plain_text() {
        let mut state = AgentChatState::new();
        state.text_input.text = "hello world".to_string();

        assert!(!state.process_slash_command());
        assert!(state.conversations[state.active_conv].messages.is_empty());
    }

    #[test]
    fn process_slash_command_workspace_arms_one_shot_flag() {
        let mut state = AgentChatState::new();
        // Default: not armed.
        assert!(!state.conversations[state.active_conv].workspace_wide_next);

        state.text_input.text = "/workspace".to_string();
        state.text_input.cursor = state.text_input.text.len();
        let handled = state.process_slash_command();

        assert!(handled);
        assert!(state.text_input.text.is_empty());
        assert!(state.conversations[state.active_conv].workspace_wide_next);
        // ARMED message landed in the transcript so the user sees the state.
        let messages = &state.conversations[state.active_conv].messages;
        assert!(
            messages
                .iter()
                .any(|m| m.role == ChatRole::System && m.content.contains("ARMED")),
            "expected ARMED system message, got {:?}",
            messages
        );
    }

    #[test]
    fn process_slash_command_workspace_toggles_off_on_second_invocation() {
        // Mirror of /autoapprove: a second invocation before dispatch flips
        // the flag back to off so the user can change their mind without a
        // separate command.
        let mut state = AgentChatState::new();
        state.text_input.text = "/workspace".to_string();
        state.text_input.cursor = state.text_input.text.len();
        state.process_slash_command();
        assert!(state.conversations[state.active_conv].workspace_wide_next);

        state.text_input.text = "/workspace".to_string();
        state.text_input.cursor = state.text_input.text.len();
        let handled = state.process_slash_command();

        assert!(handled);
        assert!(!state.conversations[state.active_conv].workspace_wide_next);
        let last = state.conversations[state.active_conv]
            .messages
            .last()
            .expect("at least one message after toggle-off");
        assert_eq!(last.role, ChatRole::System);
        assert!(
            last.content.contains("cleared"),
            "expected 'cleared' message on toggle-off, got {:?}",
            last.content
        );
    }

    #[test]
    fn process_slash_command_ws_alias_matches_workspace() {
        let mut state = AgentChatState::new();
        state.text_input.text = "/ws".to_string();
        state.text_input.cursor = state.text_input.text.len();
        let handled = state.process_slash_command();

        assert!(handled);
        assert!(state.conversations[state.active_conv].workspace_wide_next);
    }

    #[test]
    fn process_slash_command_lite_arms_one_shot_flag() {
        let mut state = AgentChatState::new();
        assert!(!state.conversations[state.active_conv].lite_next);

        state.text_input.text = "/lite".to_string();
        state.text_input.cursor = state.text_input.text.len();
        let handled = state.process_slash_command();

        assert!(handled);
        assert!(state.text_input.text.is_empty());
        assert!(state.conversations[state.active_conv].lite_next);
        let messages = &state.conversations[state.active_conv].messages;
        assert!(
            messages
                .iter()
                .any(|m| m.role == ChatRole::System && m.content.contains("ARMED")),
            "expected ARMED system message, got {:?}",
            messages
        );
    }

    #[test]
    fn process_slash_command_lite_toggles_off_on_second_invocation() {
        let mut state = AgentChatState::new();
        state.text_input.text = "/lite".to_string();
        state.text_input.cursor = state.text_input.text.len();
        state.process_slash_command();
        assert!(state.conversations[state.active_conv].lite_next);

        state.text_input.text = "/lite".to_string();
        state.text_input.cursor = state.text_input.text.len();
        let handled = state.process_slash_command();

        assert!(handled);
        assert!(!state.conversations[state.active_conv].lite_next);
        let last = state.conversations[state.active_conv]
            .messages
            .last()
            .expect("at least one message after toggle-off");
        assert_eq!(last.role, ChatRole::System);
        assert!(
            last.content.contains("cleared"),
            "expected 'cleared' message on toggle-off, got {:?}",
            last.content
        );
    }

    #[test]
    fn process_slash_command_minimal_alias_matches_lite() {
        let mut state = AgentChatState::new();
        state.text_input.text = "/minimal".to_string();
        state.text_input.cursor = state.text_input.text.len();
        let handled = state.process_slash_command();

        assert!(handled);
        assert!(state.conversations[state.active_conv].lite_next);
    }

    #[test]
    fn reset_marks_only_the_next_turn() {
        let mut state = AgentChatState::new();
        let idx = state.active_conv;
        assert!(!state.conversations[idx].take_reset_mark(), "a fresh conversation has no mark");
        for command in ["/reset", "/clear"] {
            state.text_input.text = command.to_string();
            assert!(state.process_slash_command());
            // The next turn start takes it; the one after does not.
            assert!(state.conversations[idx].take_reset_mark(), "{command}");
            assert!(!state.conversations[idx].take_reset_mark(), "{command}");
        }
    }

    #[test]
    fn reset_conversation_suppresses_transcript_inlining_until_next_session() {
        let mut state = AgentChatState::new();
        // Pre-condition: a fresh conversation defaults to Auto so the
        // very first dispatch (when there's no transcript anyway) and
        // any rehydrate-from-disk case retain the historical behaviour.
        assert_eq!(
            state.conversations[state.active_conv].transcript_inline_mode,
            TranscriptInlineMode::Auto
        );

        // Simulate a few prior turns so context_messages() has something
        // to inline.
        state.add_user_message("first user msg");
        let conv_id = state.active_conversation_id().to_string();
        state.finalize_message_to(&conv_id, "assistant", "first assistant reply");

        state.text_input.text = "/reset".to_string();
        assert!(state.process_slash_command());

        // Post-/reset: transcript inlining is suppressed even though
        // session_ledger was cleared (so is_first_turn would be true again).
        assert_eq!(
            state.conversations[state.active_conv].transcript_inline_mode,
            TranscriptInlineMode::Suppress
        );
        // Visible chat history is preserved in the panel.
        assert!(
            state.conversations[state.active_conv]
                .messages
                .iter()
                .any(|m| m.role == ChatRole::User && m.content == "first user msg"),
            "panel transcript must survive /reset"
        );
        // Session handle was dropped so bootstrap context will fire.
        assert!(
            state.conversations[state.active_conv]
                .claude_session_id
                .is_none()
        );
        assert!(
            state.conversations[state.active_conv]
                .session_ledger
                .is_none()
        );
        // apply_slash_line records `/reset` as a user message (seq 3) before
        // reset_conversation_at snapshots next_message_seq (4).
        assert_eq!(state.conversations[state.active_conv].replay_from_seq, 4);
    }

    #[test]
    fn reset_excludes_pre_reset_turns_from_replay_after_auto_restored() {
        let mut state = AgentChatState::new();
        state.add_user_message("old user");
        push_assistant(&mut state, "old assistant", Vec::new());

        state.text_input.text = "/reset".to_string();
        assert!(state.process_slash_command());
        assert!(
            state
                .context_messages_at(state.active_conv)
                .iter()
                .all(|(_, c)| !c.contains("old")),
            "pre-reset turns must not be replayed: {:?}",
            state.context_messages_at(state.active_conv)
        );

        // `deepseek:` / `dsh:` never emit SystemInit; MessageComplete restores Auto.
        state.restore_transcript_inline_at(state.active_conv);
        assert_eq!(
            state.conversations[state.active_conv].transcript_inline_mode,
            TranscriptInlineMode::Auto
        );

        state.add_user_message("new user");
        push_assistant(&mut state, "new assistant", Vec::new());
        let ctx = state.context_messages_at(state.active_conv);
        assert!(
            ctx.iter().any(|(_, c)| *c == "new user"),
            "post-reset turns must replay: {ctx:?}"
        );
        assert!(
            ctx.iter().any(|(_, c)| *c == "new assistant"),
            "post-reset turns must replay: {ctx:?}"
        );
        assert!(
            ctx.iter()
                .all(|(_, c)| *c != "old user" && *c != "old assistant"),
            "pre-reset turns must stay out of replay: {ctx:?}"
        );
    }

    #[test]
    fn reset_message_includes_bootstrap_projection() {
        let mut state = AgentChatState::new();
        state.agent_settings.graph_budget_tokens = 8_000;
        state.agent_settings.model = "cursor:composer".to_string();

        // PUSH→PULL Phase 1: the default first turn projects the thin anchor
        // (default 1200), not the full graph budget. cursor:composer is a
        // strong, tool-capable provider, so the auto first turn pulls bodies
        // on demand rather than pushing the full outline.
        assert_eq!(state.agent_settings.anchor_budget_tokens, 1_200);

        state.text_input.text = "/reset".to_string();
        assert!(state.process_slash_command());

        let last = state.conversations[state.active_conv]
            .messages
            .last()
            .expect("reset emits a system message");
        assert_eq!(last.role, ChatRole::System);
        assert!(
            last.content.contains("Projected bootstrap injection"),
            "reset should explain upcoming bootstrap: {:?}",
            last.content
        );
        assert!(
            last.content.contains("outline: ≈1200 tok"),
            "default first turn should project the thin anchor, not the full push: {:?}",
            last.content
        );
        assert!(
            last.content.contains("/lite"),
            "should mention /lite escape hatch: {:?}",
            last.content
        );
        assert!(
            last.content.contains("Cursor composite estimate"),
            "cursor model should show composite breakdown: {:?}",
            last.content
        );
    }

    #[test]
    fn reset_message_with_lite_shows_topology_only_projection() {
        let mut state = AgentChatState::new();
        state.text_input.text = "/lite".to_string();
        assert!(state.process_slash_command());

        state.text_input.text = "/reset".to_string();
        assert!(state.process_slash_command());

        let last = state.conversations[state.active_conv]
            .messages
            .last()
            .expect("reset emits a system message");
        assert!(
            last.content.contains("topology: ≈600 tok"),
            "armed /lite should project topology-only bootstrap: {:?}",
            last.content
        );
        assert!(
            !last.content.contains("outline:"),
            "armed /lite should not project outline layer: {:?}",
            last.content
        );
    }

    #[test]
    fn reset_preserves_armed_lite_one_shot() {
        // Regression: `/lite` is a one-shot bootstrap arm, orthogonal to
        // `/reset` session-state clearing. Arming `/lite` then `/reset`
        // must NOT disarm it — otherwise the post-reset first turn
        // silently re-injects the full bootstrap.
        let mut state = AgentChatState::new();

        state.text_input.text = "/lite".to_string();
        state.text_input.cursor = state.text_input.text.len();
        assert!(state.process_slash_command());
        assert!(state.conversations[state.active_conv].lite_next);

        state.text_input.text = "/reset".to_string();
        state.text_input.cursor = state.text_input.text.len();
        assert!(state.process_slash_command());

        assert!(
            state.conversations[state.active_conv].lite_next,
            "an armed /lite must survive /reset so the post-reset bootstrap stays minimal"
        );
        // /reset still drops session state regardless.
        assert!(
            state.conversations[state.active_conv]
                .session_ledger
                .is_none()
        );
    }

    #[test]
    fn reset_preserves_armed_no_inject_and_inject_arms() {
        // Same orthogonality contract as `/lite`: `/no-inject` and
        // `/inject <layer>` are forward-looking one-shot arms for the next
        // dispatch, not past session state, so `/reset` leaves them alone.
        let mut state = AgentChatState::new();

        state.text_input.text = "/no-inject".to_string();
        state.text_input.cursor = state.text_input.text.len();
        assert!(state.process_slash_command());
        assert!(state.conversations[state.active_conv].no_inject_next);

        state.text_input.text = "/reset".to_string();
        state.text_input.cursor = state.text_input.text.len();
        assert!(state.process_slash_command());
        assert!(
            state.conversations[state.active_conv].no_inject_next,
            "an armed /no-inject must survive /reset"
        );

        state.text_input.text = "/inject memory".to_string();
        state.text_input.cursor = state.text_input.text.len();
        assert!(state.process_slash_command());
        assert!(
            state.conversations[state.active_conv]
                .inject_arms_next
                .memory
        );

        state.text_input.text = "/reset".to_string();
        state.text_input.cursor = state.text_input.text.len();
        assert!(state.process_slash_command());
        assert!(
            state.conversations[state.active_conv]
                .inject_arms_next
                .memory,
            "an armed /inject layer must survive /reset"
        );
    }

    #[test]
    fn update_autocomplete_recognises_model_argument() {
        let mut state = AgentChatState::new();
        state.text_input.text = "/model deepseek:deep".to_string();
        state.text_input.cursor = state.text_input.text.chars().count();
        state.update_autocomplete();

        assert!(state.autocomplete.active);
        assert_eq!(state.autocomplete.mode, AutocompleteMode::ModelSpec);
        assert_eq!(state.autocomplete.query, "deepseek:deep");
        assert_eq!(state.autocomplete.at_pos, "/model ".len());
    }

    #[test]
    fn update_autocomplete_model_accept_replaces_argument_only() {
        let mut state = AgentChatState::new();
        state.text_input.text = "/model deepseek:deep".to_string();
        state.text_input.cursor = state.text_input.text.chars().count();
        state.update_autocomplete();
        state.autocomplete.matches = vec!["deepseek:deepseek-v4-pro".to_string()];
        state.autocomplete.selected = 0;
        state.accept_autocomplete();

        assert_eq!(state.text_input.text, "/model deepseek:deepseek-v4-pro");
        assert!(!state.autocomplete.active);
    }

    #[test]
    fn update_autocomplete_model_accept_midspec_replaces_whole_token() {
        // Regression: cursor sits right after `/model ` while an old spec
        // (`cursor:composer-2.5`) still trails to the right. Accepting a new
        // provider must replace the whole spec token, not concatenate after
        // it — the old behaviour produced `claude:cursor:composer-2.5`.
        let mut state = AgentChatState::new();
        state.text_input.text = "/model cursor:composer-2.5".to_string();
        // Place the cursor immediately after "/model " (char index 7).
        state.text_input.cursor = "/model ".chars().count();
        state.update_autocomplete();

        assert_eq!(state.autocomplete.mode, AutocompleteMode::ModelSpec);
        assert_eq!(state.autocomplete.query, "");
        state.autocomplete.matches = vec!["claude:".to_string()];
        state.autocomplete.selected = 0;
        state.accept_autocomplete();

        assert_eq!(state.text_input.text, "/model claude:");
        assert!(!state.autocomplete.active);
    }

    #[test]
    fn update_autocomplete_recognises_attach_argument() {
        let mut state = AgentChatState::new();
        state.text_input.text = "/attach pat".to_string();
        state.text_input.cursor = state.text_input.text.chars().count();
        state.update_autocomplete();

        assert!(state.autocomplete.active);
        assert_eq!(state.autocomplete.mode, AutocompleteMode::AttachPath);
        assert_eq!(state.autocomplete.query, "pat");
        assert_eq!(state.autocomplete.at_pos, "/attach ".len());
    }

    #[test]
    fn update_autocomplete_attach_accept_replaces_argument_only() {
        let mut state = AgentChatState::new();
        state.text_input.text = "/attach scre".to_string();
        state.text_input.cursor = state.text_input.text.chars().count();
        state.update_autocomplete();
        state.autocomplete.matches = vec!["/tmp/screenshot.png".to_string()];
        state.autocomplete.selected = 0;
        state.accept_autocomplete();

        assert_eq!(state.text_input.text, "/attach /tmp/screenshot.png");
        assert!(!state.autocomplete.active);
    }

    #[test]
    fn update_autocomplete_recognises_detach_argument() {
        let mut state = AgentChatState::new();
        state.add_attachment(PathBuf::from("/tmp/shot.png"), AttachmentKind::Image);
        state.text_input.text = "/detach sh".to_string();
        state.text_input.cursor = state.text_input.text.chars().count();
        state.update_autocomplete();
        state.update_detach_autocomplete_matches();

        assert!(state.autocomplete.active);
        assert_eq!(state.autocomplete.mode, AutocompleteMode::DetachName);
        assert_eq!(state.autocomplete.query, "sh");
        assert_eq!(state.autocomplete.matches, vec!["shot.png".to_string()]);

        state.autocomplete.query.clear();
        state.update_detach_autocomplete_matches();
        assert_eq!(
            state.autocomplete.matches,
            vec!["all".to_string(), "shot.png".to_string()]
        );
    }

    #[test]
    fn detach_autocomplete_accept_fills_name() {
        let mut state = AgentChatState::new();
        state.text_input.text = "/detach sh".to_string();
        state.text_input.cursor = state.text_input.text.chars().count();
        state.update_autocomplete();
        state.autocomplete.matches = vec!["shot.png".to_string()];
        state.autocomplete.selected = 0;
        state.accept_autocomplete();
        assert_eq!(state.text_input.text, "/detach shot.png");
    }

    #[test]
    fn remove_attachment_at_removes_by_index() {
        let mut state = AgentChatState::new();
        state.add_attachment(PathBuf::from("/a/one.txt"), AttachmentKind::Text);
        state.add_attachment(PathBuf::from("/a/two.txt"), AttachmentKind::Text);
        assert_eq!(state.remove_attachment_at(0).as_deref(), Some("one.txt"));
        assert_eq!(state.attachments.len(), 1);
        assert_eq!(state.attachments[0].display_name, "two.txt");
    }

    #[test]
    fn update_autocomplete_still_handles_at_references() {
        let mut state = AgentChatState::new();
        state.text_input.text = "check @src/lib".to_string();
        state.text_input.cursor = state.text_input.text.chars().count();
        state.update_autocomplete();

        assert!(state.autocomplete.active);
        assert_eq!(state.autocomplete.mode, AutocompleteMode::FileRef);
        assert_eq!(state.autocomplete.query, "src/lib");
        assert_eq!(state.autocomplete.at_pos, "check ".len());
    }

    #[test]
    fn fit_autocomplete_label_keeps_short_paths() {
        assert_eq!(prompt_input::fit_autocomplete_label(" @src/lib.rs", 40), " @src/lib.rs");
    }

    #[test]
    fn fit_autocomplete_label_keeps_filename_when_path_overflows() {
        let label = " @crates/gaviero-tui/src/panels/agent_chat.rs";
        let fitted = prompt_input::fit_autocomplete_label(label, 20);
        assert!(fitted.starts_with('…'));
        assert!(fitted.ends_with("agent_chat.rs"));
        assert!(fitted.contains('/'));
        assert!(fitted.chars().count() <= 20);
    }

    #[test]
    fn fit_autocomplete_label_truncates_a_filename_longer_than_the_popup() {
        let fitted = prompt_input::fit_autocomplete_label(" @supercalifragilisticexpialidocious.rs", 12);
        assert!(fitted.starts_with('…'));
        assert!(fitted.ends_with(".rs"));
        assert_eq!(fitted.chars().count(), 12);
    }

    #[test]
    fn update_autocomplete_at_accept_keeps_at_prefix_and_trailing_space() {
        let mut state = AgentChatState::new();
        state.text_input.text = "@src/li".to_string();
        state.text_input.cursor = state.text_input.text.chars().count();
        state.update_autocomplete();
        state.autocomplete.matches = vec!["src/lib.rs".to_string()];
        state.accept_autocomplete();

        assert_eq!(state.text_input.text, "@src/lib.rs ");
    }

    #[test]
    fn finalize_message_to_rewrites_assistant_even_with_trailing_system() {
        let mut state = AgentChatState::new();
        let conv_id = state.active_conversation_id().to_string();
        state.append_stream_chunk_to(
            &conv_id,
            "Visible reply.\n\n<turn_annotations>\n{\"v\":1,\"flags\":[]}\n</turn_annotations>",
        );
        state.add_system_message("⚠ Disk drifted on foo.rs — skipping revert.");

        let stripped = gaviero_core::memory::parse_and_strip(
            "Visible reply.\n\n<turn_annotations>\n{\"v\":1,\"flags\":[]}\n</turn_annotations>",
        )
        .stripped;
        state.finalize_message_to(&conv_id, "assistant", &stripped);

        let msgs = &state.conversations[state.active_conv].messages;
        let assistant = msgs
            .iter()
            .rev()
            .find(|m| m.role == ChatRole::Assistant)
            .expect("assistant message");
        assert_eq!(assistant.content.trim_end(), "Visible reply.");
        assert!(
            !assistant.content.contains("<turn_annotations>"),
            "sidecar must be stripped from stored assistant content"
        );
        assert!(
            msgs.iter().any(|m| m.role == ChatRole::System),
            "interleaved system message must remain"
        );
        // Must not push a second assistant bubble.
        assert_eq!(
            msgs.iter()
                .filter(|m| m.role == ChatRole::Assistant)
                .count(),
            1
        );
    }

    #[test]
    fn text_after_a_tool_call_starts_below_its_marker() {
        let mut state = AgentChatState::new();
        let conv_id = state.active_conversation_id().to_string();
        state.append_stream_chunk_to(&conv_id, "I look.");
        state.add_tool_call_to(&conv_id, "Read: a.rs");
        state.add_tool_call_to(&conv_id, "Read: b.rs");
        state.append_stream_chunk_to(&conv_id, "Both ");
        state.append_stream_chunk_to(&conv_id, "are fine.");
        state.add_tool_call_to(&conv_id, "Bash: ls");
        state.append_stream_chunk_to(&conv_id, "\nDone.");
        let reply = state.conversations[state.active_conv].messages.last().unwrap();
        assert_eq!(
            reply.content,
            "I look.\n[Read: a.rs]\n[Read: b.rs]\n\nBoth are fine.\n[Bash: ls]\nDone."
        );
    }

    #[test]
    fn finalize_empty_keeps_streamed_tool_markers() {
        let mut state = AgentChatState::new();
        let conv_id = state.active_conversation_id().to_string();
        state.add_tool_call_to(&conv_id, "Task (background): search papers");
        state.finalize_message_to(&conv_id, "assistant", "");
        let assistant = state.conversations[state.active_conv]
            .messages
            .iter()
            .rev()
            .find(|m| m.role == ChatRole::Assistant)
            .expect("assistant message");
        assert!(
            assistant
                .content
                .contains("Task (background): search papers"),
            "empty model result must not wipe streamed tool markers: {:?}",
            assistant.content
        );
    }

    #[test]
    fn background_agents_lock_the_prompt() {
        let mut state = AgentChatState::new();
        let conv_id = state.active_conversation_id().to_string();
        assert!(!state.active_conv_busy());
        assert_eq!(state.input_prompt_label(), "> ");

        state.background_task_started_to(&conv_id, "task_1", "search papers");
        state.background_task_started_to(&conv_id, "task_2", "scan patents");
        assert!(state.active_conv_busy());
        assert_eq!(state.input_prompt_label(), "Ctrl+C to cancel");
        assert_eq!(
            state.conversations[state.active_conv].streaming_status,
            "2 background agents running"
        );

        state.background_task_finished_to(&conv_id, "task_1", "completed", "");
        assert!(state.active_conv_busy());
        state.background_task_finished_to(&conv_id, "task_2", "completed", "");
        assert!(!state.active_conv_busy());
        assert!(
            state.conversations[state.active_conv]
                .streaming_status
                .is_empty()
        );
    }

    /// The live list goes away with the turn, so the turn's final message
    /// is followed by a System record of every background task and how it
    /// ended — including one the provider never reported finished.
    #[test]
    fn a_finished_turn_records_how_each_background_task_ended() {
        let mut state = AgentChatState::new();
        let conv_id = state.active_conversation_id().to_string();
        state.background_task_started_to(&conv_id, "t1", "search papers");
        state.background_task_started_to(&conv_id, "t2", "$ cargo test");
        state.background_task_started_to(&conv_id, "t3", "scan patents");
        state.background_task_finished_to(&conv_id, "t1", "completed", "found 4");
        state.background_task_finished_to(&conv_id, "t2", "killed", "parent process exited");
        // A late duplicate must not overwrite the first outcome.
        state.background_task_finished_to(&conv_id, "t1", "killed", "late");

        state.finalize_message_to(&conv_id, "assistant", "Done.");

        let conv = &state.conversations[state.active_conv];
        assert!(conv.background_agents.is_empty());
        let last = conv.messages.last().unwrap();
        assert_eq!(last.role, ChatRole::System);
        let lines: Vec<&str> = last.content.lines().collect();
        assert_eq!(lines[0], "Background tasks this turn (3):");
        assert!(
            lines[1].starts_with("✓ search papers — completed ("),
            "{lines:?}"
        );
        assert!(
            lines[2].starts_with("✗ $ cargo test — killed: parent process exited ("),
            "{lines:?}"
        );
        assert!(
            lines[3].starts_with("✗ scan patents — stopped: still running when the turn ended ("),
            "{lines:?}"
        );
        assert_eq!(
            conv.messages[conv.messages.len() - 2].content,
            "Done.",
            "the record follows the answer"
        );
    }

    #[test]
    fn a_turn_without_background_tasks_adds_no_record() {
        let mut state = AgentChatState::new();
        let conv_id = state.active_conversation_id().to_string();
        state.finalize_message_to(&conv_id, "assistant", "Done.");
        let conv = &state.conversations[state.active_conv];
        assert!(conv.messages.iter().all(|m| m.role != ChatRole::System));
    }

    #[test]
    fn cancelling_marks_running_background_tasks_cancelled() {
        let mut state = AgentChatState::new();
        let conv_id = state.active_conversation_id().to_string();
        state.background_task_started_to(&conv_id, "t1", "search papers");
        let idx = state.active_conv;
        state.conversations[idx].stop_background_agents("cancelled", "cancelled by user");
        assert!(!state.conversations[idx].has_running_background_agents());
        state.finalize_message_to(&conv_id, "system", "Cancelled by user.");
        let record = state.conversations[idx]
            .messages
            .iter()
            .find(|m| m.content.starts_with("Background task this turn:"))
            .expect("record");
        assert!(
            record
                .content
                .contains("✗ search papers — cancelled: cancelled by user"),
            "{}",
            record.content
        );
    }

    fn conv_on(state: &mut AgentChatState, model: &str) -> usize {
        let idx = state.active_conv;
        state.conversations[idx].model_override = Some(model.to_string());
        idx
    }

    #[test]
    fn compact_on_a_live_claude_session_is_sent_to_claude() {
        let mut state = AgentChatState::new();
        let idx = conv_on(&mut state, "claude:opus");
        state.conversations[idx].claude_session_id = Some("sess-1".into());

        let CompactAction::Native(prompt) = state.compact_action_at(idx, "") else {
            panic!("expected a native compaction");
        };
        assert!(
            prompt.starts_with("/compact Keep verbatim: file paths"),
            "{prompt}"
        );
        assert!(matches!(
            state.compact_action_at(idx, "focus on the parser"),
            CompactAction::Native(p) if p.ends_with(" focus on the parser")
        ));
        // A bare number is the transcript-trim count, not guidance.
        assert_eq!(
            state.compact_action_at(idx, "4"),
            CompactAction::Native(format!("/compact {COMPACT_INSTRUCTIONS}"))
        );

        // The desktop path turns the typed command into the turn's prompt.
        state.text_input.text = "/compact".into();
        assert!(!state.process_slash_command(), "not handled locally");
        assert_eq!(state.text_input.text, prompt);
    }

    #[test]
    fn compact_trims_the_replay_for_providers_gaviero_replays_to() {
        let mut state = AgentChatState::new();
        for model in [
            "codex:gpt-5.6-sol",
            "dsh:deepseek-v4-pro",
            "ollama:qwen2.5-coder:7b",
        ] {
            let idx = conv_on(&mut state, model);
            assert_eq!(
                state.compact_action_at(idx, ""),
                CompactAction::TrimReplay,
                "{model}"
            );
        }
        // Claude before its first turn has no session yet: its transcript is
        // still inlined by gaviero, so trimming it is what helps.
        let idx = conv_on(&mut state, "claude:opus");
        assert_eq!(state.compact_action_at(idx, ""), CompactAction::TrimReplay);
    }

    #[test]
    fn compact_on_a_live_cursor_session_explains_instead_of_trimming() {
        use gaviero_core::context_planner::{
            ModelSpec, PlannerFingerprint, RuntimeConfig, SessionLedger, build_provider_profile,
        };
        let mut state = AgentChatState::new();
        let idx = conv_on(&mut state, "cursor:composer-2.5");
        let profile = build_provider_profile(
            &ModelSpec::parse("cursor:composer-2.5"),
            &RuntimeConfig::default(),
        );
        let mut ledger = SessionLedger::new(&profile, PlannerFingerprint::from_profile(&profile));
        ledger.record_turn_dispatched();
        state.conversations[idx].session_ledger = Some(ledger);
        assert!(matches!(
            state.compact_action_at(idx, ""),
            CompactAction::Unsupported(why) if why.contains("Cursor")
        ));
    }

    #[test]
    fn compact_command_arg_only_matches_the_command() {
        assert_eq!(compact_command_arg("/compact"), Some(""));
        assert_eq!(
            compact_command_arg("  /compact  keep paths "),
            Some("keep paths")
        );
        assert_eq!(compact_command_arg("/compactor"), None);
        assert_eq!(compact_command_arg("/context"), None);
    }

    /// Claude Code reports each model's real window; Opus 5.5 is 1M, which
    /// the static table guessed as 200k (a chat at 360k read as "100%").
    #[test]
    fn a_reported_context_window_beats_the_static_table() {
        let mut state = AgentChatState::new();
        let idx = conv_on(&mut state, "claude:opus");
        assert_eq!(state.context_limit_tokens_for("claude:opus"), 200_000);
        let conv_id = state.conversations[idx].id.clone();
        state.record_context_window(&conv_id, 1_000_000);
        assert_eq!(state.context_limit_tokens_for("claude:opus"), 1_000_000);
        assert_eq!(state.context_limit_tokens(), 1_000_000);
        // Other models keep their own value.
        assert_eq!(state.context_limit_tokens_for("claude:haiku"), 200_000);
        // The static fallback is the planner's profile table (DeepSeek: 1M).
        assert_eq!(
            state.context_limit_tokens_for("dsh:deepseek-v4-pro"),
            1_048_576
        );
        assert_eq!(
            state.context_limit_tokens_for("deepseek:deepseek-v4-pro"),
            1_048_576
        );
        assert_eq!(
            state.context_limit_tokens_for("ollama:qwen2.5-coder:7b"),
            8_192
        );
        assert_eq!(state.context_limit_tokens_for("codex:gpt-5.6-sol"), 272_000);
        assert_eq!(state.context_limit_tokens_for("codex:gpt-6.1-sol"), 272_000);
        assert_eq!(state.context_limit_tokens_for("codex:gpt-6.1-terra"), 500_000);
        assert_eq!(state.context_limit_tokens_for("codex:gpt-5.5"), 272_000);
        assert_eq!(
            state.context_limit_tokens_for("claude:sonnet[1m]"),
            1_000_000
        );
    }

    #[test]
    fn a_compaction_is_announced_and_resets_the_context_bar() {
        let mut state = AgentChatState::new();
        let idx = conv_on(&mut state, "claude:opus");
        let conv_id = state.conversations[idx].id.clone();
        state.context_compacted_to(&conv_id, "auto", Some(812_400), Some(31_002));
        let conv = &state.conversations[idx];
        let last = conv.messages.last().unwrap();
        assert_eq!(last.role, ChatRole::System);
        assert_eq!(
            last.content,
            "The agent compacted this conversation automatically, near its context limit: \
             812,400 → 31,002 tokens."
        );
        assert_eq!(
            conv.last_token_usage.as_ref().map(|u| u.prefix_tokens()),
            Some(31_002)
        );
        state.context_compacted_to(&conv_id, "manual", None, None);
        assert_eq!(
            state.conversations[idx].messages.last().unwrap().content,
            "The agent compacted this conversation on request."
        );
    }

    /// A session with a research exchange, a detour, and a main-thread
    /// exchange whose answer came in two messages plus a system note.
    fn session_with_detour(state: &mut AgentChatState) -> usize {
        let idx = conv_on(state, "claude:opus");
        let conv = &mut state.conversations[idx];
        conv.push_message(ChatRole::User, "Research the lexer options".into(), vec![]);
        conv.push_message(
            ChatRole::Assistant,
            "RESEARCH: ".to_string() + &"x".repeat(5_000),
            vec![],
        );
        conv.push_message(
            ChatRole::User,
            "Why does cargo fail on Windows?".into(),
            vec![],
        );
        conv.push_message(ChatRole::Assistant, "Detour answer".into(), vec![]);
        conv.push_message(ChatRole::User, "Implement the chosen lexer".into(), vec![]);
        conv.push_message(ChatRole::Assistant, "Part one".into(), vec![]);
        conv.push_message(ChatRole::System, "a system note".into(), vec![]);
        conv.push_message(ChatRole::Assistant, "Part two".into(), vec![]);
        idx
    }

    #[test]
    fn keeping_marks_the_whole_exchange_and_toggles_back() {
        let mut state = AgentChatState::new();
        let idx = session_with_detour(&mut state);
        let conv = &mut state.conversations[idx];
        // Marking the second answer message keeps its prompt and both answers.
        assert_eq!(conv.toggle_keep_exchange(7), Some(true));
        let kept: Vec<bool> = conv.messages.iter().map(|m| m.kept).collect();
        assert_eq!(
            kept,
            vec![false, false, false, false, true, true, false, true],
            "system notes never carry"
        );
        assert_eq!(conv.toggle_keep_exchange(4), Some(false));
        assert!(conv.messages.iter().all(|m| !m.kept));
        assert_eq!(conv.toggle_keep_exchange(99), None);
    }

    #[test]
    fn the_carried_block_holds_only_kept_exchanges_verbatim() {
        let mut state = AgentChatState::new();
        let idx = session_with_detour(&mut state);
        let conv = &mut state.conversations[idx];
        conv.toggle_keep_exchange(1);
        conv.toggle_keep_exchange(5);
        let (block, n) = conv.render_kept_exchanges().expect("something kept");
        assert_eq!(n, 2);
        assert!(block.starts_with("<carried_context>"));
        assert!(block.ends_with("</carried_context>"));
        assert!(
            block.contains(&"x".repeat(5_000)),
            "never truncated (host replay cuts at 2,000 chars)"
        );
        assert!(!block.contains("Detour answer"));
        assert!(!block.contains("Why does cargo fail"));
        assert!(!block.contains("a system note"));
        let research = block.find("Research the lexer").unwrap();
        let implement = block.find("Implement the chosen lexer").unwrap();
        assert!(research < implement, "oldest first");
        assert!(
            block.contains(
                "<assistant>\nPart one\n</assistant>\n<assistant>\nPart two\n</assistant>"
            )
        );
    }

    #[test]
    fn reset_keeps_add_dir_grants() {
        let mut state = AgentChatState::new();
        let idx = state.active_conv;
        let grant = std::path::PathBuf::from("/srv/docs");
        state.conversations[idx].session_read_folders.push(grant.clone());
        state.reset_conversation_at(idx);
        assert_eq!(state.conversations[idx].session_read_folders, vec![grant.clone()]);
        assert!(state.apply_slash_line(idx, "/clear", SlashOrigin::Desktop));
        assert_eq!(state.conversations[idx].session_read_folders, vec![grant]);
    }

    #[test]
    fn handoff_in_place_keeps_add_dir_grants() {
        let mut state = AgentChatState::new();
        let idx = session_with_detour(&mut state);
        state.active_conv = idx;
        state.conversations[idx].toggle_keep_exchange(1);
        let grant = std::path::PathBuf::from("/srv/docs");
        state.conversations[idx].session_read_folders.push(grant.clone());
        assert!(state.apply_slash_line(idx, "/handoff", SlashOrigin::Desktop));
        assert!(state.conversations[idx].carried_context.is_some(), "handoff ran");
        assert_eq!(state.conversations[idx].session_read_folders, vec![grant]);
    }

    #[test]
    fn handoff_to_other_tab_keeps_add_dir_grants() {
        let mut state = AgentChatState::new();
        let source = session_with_detour(&mut state);
        state.active_conv = source;
        state.conversations[source].toggle_keep_exchange(1);
        let grant = std::path::PathBuf::from("/srv/docs");
        state.conversations[source].session_read_folders.push(grant.clone());
        assert!(state.apply_slash_line(source, "/handoff to new", SlashOrigin::Desktop));
        assert_eq!(state.conversations.len(), 2, "a new tab was opened");
        let target = (0..state.conversations.len()).find(|&i| i != source).unwrap();
        assert!(state.conversations[target].carried_context.is_some(), "handoff ran");
        assert_eq!(state.conversations[source].session_read_folders, vec![grant]);
        assert!(state.conversations[target].session_read_folders.is_empty());
    }

    #[test]
    fn add_dir_grants_survive_save_and_load() {
        let scratch = JournalScratch::new();
        let mut state = AgentChatState::new();
        let conv_id = state.conversations[0].id.clone();
        state.add_user_message_at(0, "a prompt");
        let grant = std::path::PathBuf::from("/srv/docs");
        state.conversations[0].session_read_folders.push(grant.clone());
        state.save_conversations(&scratch.key);

        let mut reloaded = AgentChatState::new();
        reloaded.load_conversations(&scratch.key);
        let idx = reloaded.find_conv_idx(&conv_id).expect("conversation loads");
        assert_eq!(reloaded.conversations[idx].session_read_folders, vec![grant]);
    }

    #[test]
    fn add_dir_unsupported_notice_by_provider() {
        for model in ["dsh:deepseek-flash", "ollama:llama3", "local:x"] {
            assert_eq!(
                add_dir_unsupported_notice(model),
                Some(ADD_DIR_UNSUPPORTED_NOTICE),
                "{model}"
            );
        }
        for model in [
            "claude:opus",
            "codex:gpt-5.6-sol",
            "cursor:auto",
            "deepseek:deepseek-flash",
            "llamacpp:qwen3.8-27b",
        ] {
            assert_eq!(add_dir_unsupported_notice(model), None, "{model}");
        }
    }

    #[test]
    fn handoff_resets_the_session_and_carries_the_kept_exchanges() {
        let mut state = AgentChatState::new();
        let idx = session_with_detour(&mut state);
        state.active_conv = idx;
        state.conversations[idx].claude_session_id = Some("old-session".into());

        // Nothing kept: nothing happens to the session.
        state.text_input.text = "/handoff".into();
        assert!(state.process_slash_command());
        assert_eq!(
            state.conversations[idx].claude_session_id.as_deref(),
            Some("old-session")
        );
        assert!(state.conversations[idx].carried_context.is_none());

        state.conversations[idx].toggle_keep_exchange(1);
        state.text_input.text = "/handoff".into();
        assert!(state.process_slash_command());
        let conv = &state.conversations[idx];
        assert!(conv.claude_session_id.is_none(), "fresh provider session");
        assert!(
            conv.carried_context
                .as_deref()
                .is_some_and(|c| c.contains("Research the lexer options"))
        );
        // Boundary right after the `/handoff` echo: only the reset note and
        // the handoff note (System, never replayed) follow it.
        assert_eq!(
            conv.replay_from_seq,
            conv.next_message_seq - 2,
            "the old transcript (detours included) is no longer replayed"
        );
        assert!(
            state
                .context_messages_at(idx)
                .iter()
                .all(|(_, text)| !text.contains("Detour answer")),
            "host replay no longer carries the detours"
        );
        assert!(
            conv.messages
                .iter()
                .any(|m| m.content.contains("── Handoff ──"))
        );
        assert!(
            conv.messages[1].kept,
            "kept marks stay so a later handoff carries them again"
        );

        // A plain /reset drops the carried block.
        state.text_input.text = "/reset".into();
        assert!(state.process_slash_command());
        assert!(state.conversations[idx].carried_context.is_none());
    }

    #[test]
    fn handoff_to_another_tab_seeds_it_and_leaves_the_source_alone() {
        let mut state = AgentChatState::new();
        let source = session_with_detour(&mut state);
        state.active_conv = source;
        state.conversations[source].claude_session_id = Some("source-session".into());
        state.conversations[source].toggle_keep_exchange(1);

        // A second tab with a session and a transcript of its own.
        state.new_conversation();
        let target = state.active_conv;
        assert_eq!(target, 1);
        state.conversations[target].claude_session_id = Some("target-session".into());
        state.conversations[target].push_message(
            ChatRole::User,
            "old target prompt".into(),
            Vec::new(),
        );

        state.active_conv = source;
        state.text_input.text = "/handoff to 2".into();
        assert!(state.process_slash_command());

        let t = &state.conversations[target];
        assert!(t.claude_session_id.is_none(), "fresh provider session in the target");
        assert!(
            t.carried_context
                .as_deref()
                .is_some_and(|c| c.contains("Research the lexer options")),
            "the kept block landed in the other tab"
        );
        assert!(
            t.messages
                .iter()
                .any(|m| m.content.contains("── Handoff ← from tab 1")),
            "the target is told where the block came from"
        );
        assert_eq!(t.transcript_inline_mode, TranscriptInlineMode::Suppress);
        assert!(
            state
                .context_messages_at(target)
                .iter()
                .all(|(_, text)| !text.contains("old target prompt")),
            "the target's old transcript is no longer replayed"
        );

        let s = &state.conversations[source];
        assert_eq!(
            s.claude_session_id.as_deref(),
            Some("source-session"),
            "the source session is untouched"
        );
        assert!(s.carried_context.is_none(), "the block did not stay in the source");
        assert!(
            s.messages
                .iter()
                .any(|m| m.content.contains("── Handoff → tab 2")),
            "the source notes where the block went"
        );
        assert!(s.messages[1].kept, "kept marks stay so the block can be sent again");

        // ...and by title, not just by position.
        state.conversations[target].title = "review branch".into();
        state.conversations[target].carried_context = None;
        state.text_input.text = "/handoff to review".into();
        assert!(state.process_slash_command());
        assert!(
            state.conversations[target]
                .carried_context
                .as_deref()
                .is_some_and(|c| c.contains("Research the lexer options")),
            "a unique title prefix resolves to the tab"
        );
    }

    #[test]
    fn handoff_to_new_creates_and_switches_to_a_fresh_tab() {
        let mut state = AgentChatState::new();
        let source = session_with_detour(&mut state);
        state.active_conv = source;
        state.conversations[source].claude_session_id = Some("source-session".into());
        state.conversations[source].toggle_keep_exchange(1);

        state.text_input.text = "/handoff to new".into();
        assert!(state.process_slash_command());

        assert_eq!(state.conversations.len(), 2, "one new tab");
        let target = state.active_conv;
        assert_eq!(target, 1, "Ctrl+T semantics: the new tab is the active one");
        let t = &state.conversations[target];
        assert!(t.claude_session_id.is_none());
        assert!(
            t.carried_context
                .as_deref()
                .is_some_and(|c| c.contains("Research the lexer options"))
        );
        assert!(
            t.messages
                .iter()
                .any(|m| m.content.contains("── Handoff ← from tab 1"))
        );
        assert!(
            !t.messages.iter().any(|m| m.content.contains("Context cleared")),
            "a brand-new tab has no stale session to reset"
        );

        let s = &state.conversations[source];
        assert_eq!(s.claude_session_id.as_deref(), Some("source-session"));
        assert!(s.carried_context.is_none());
        assert!(s.messages[1].kept);
    }

    #[test]
    fn handoff_reports_an_unresolvable_or_ambiguous_target() {
        let mut state = AgentChatState::new();
        let source = session_with_detour(&mut state);
        state.active_conv = source;
        state.conversations[source].claude_session_id = Some("source-session".into());
        state.conversations[source].toggle_keep_exchange(1);

        // Out of range: reported, nothing reset.
        state.text_input.text = "/handoff to 9".into();
        assert!(state.process_slash_command());
        assert_eq!(state.conversations.len(), 1, "no tab was created");
        assert!(state.conversations[source].claude_session_id.is_some());
        assert!(state.conversations[source].carried_context.is_none());
        assert!(
            state.conversations[source]
                .messages
                .last()
                .unwrap()
                .content
                .contains("No tab 9")
        );

        // A bare `to` is a usage error, not a silent self-handoff.
        state.text_input.text = "/handoff to".into();
        assert!(state.process_slash_command());
        assert!(state.conversations[source].claude_session_id.is_some());
        assert!(
            state.conversations[source]
                .messages
                .last()
                .unwrap()
                .content
                .starts_with("Usage: /handoff")
        );

        // Two tabs sharing a word: the substring form must not guess.
        state.new_conversation();
        let second = state.active_conv;
        state.conversations[source].title = "lexer research".into();
        state.conversations[second].title = "lexer work".into();
        state.active_conv = source;
        state.text_input.text = "/handoff to lexer".into();
        assert!(state.process_slash_command());
        let last = &state.conversations[source].messages.last().unwrap().content;
        assert!(
            last.contains("matches 2 tabs")
                && last.contains("lexer research")
                && last.contains("lexer work"),
            "{last}"
        );
        assert!(state.conversations[second].carried_context.is_none());
        assert!(state.conversations[source].claude_session_id.is_some());
    }

    #[test]
    fn handoff_refuses_a_target_tab_that_is_mid_turn() {
        let mut state = AgentChatState::new();
        let source = session_with_detour(&mut state);
        state.active_conv = source;
        state.conversations[source].claude_session_id = Some("source-session".into());
        state.conversations[source].toggle_keep_exchange(1);
        state.new_conversation();
        let target = state.active_conv;
        state.conversations[target].is_streaming = true;
        state.active_conv = source;

        state.text_input.text = "/handoff to 2".into();
        assert!(state.process_slash_command());
        assert!(state.conversations[target].is_streaming, "the target turn keeps running");
        assert!(state.conversations[target].carried_context.is_none());
        assert!(state.conversations[target].claude_session_id.is_none());
        assert_eq!(
            state.conversations[source].claude_session_id.as_deref(),
            Some("source-session"),
            "the source is untouched too"
        );
        assert!(
            state.conversations[source]
                .messages
                .last()
                .unwrap()
                .content
                .contains("Tab 2 is mid-turn")
        );
    }

    #[test]
    fn the_replay_boundary_survives_a_restart_as_an_index() {
        let mut state = AgentChatState::new();
        let idx = session_with_detour(&mut state);
        let conv = &mut state.conversations[idx];
        assert_eq!(conv.replay_from_index(), None, "replay from the start");
        conv.replay_from_seq = conv.messages[4].seq;
        assert_eq!(conv.replay_from_index(), Some(4));
        // Restore numbers messages from 1: index 4 → seq 5 → message 4 again.
        assert_eq!(4u64 + 1, conv.messages[4].seq);
        // A reset after the last message: every message is excluded.
        conv.replay_from_seq = conv.next_message_seq;
        assert_eq!(conv.replay_from_index(), Some(conv.messages.len()));
    }

    #[test]
    fn the_carry_rides_along_only_while_the_transcript_would_be_inlined() {
        let carried = Some("<carried_context>R</carried_context>");
        assert_eq!(
            with_carried_context("next step".into(), carried, true),
            "next step\n\n<carried_context>R</carried_context>"
        );
        // A resumed native session already holds it.
        assert_eq!(
            with_carried_context("next step".into(), carried, false),
            "next step"
        );
        // A slash command must reach Claude bare.
        assert_eq!(
            with_carried_context("/compact".into(), carried, true),
            "/compact"
        );
        assert_eq!(with_carried_context("next".into(), None, true), "next");
    }

    #[test]
    fn a_background_command_is_labelled_as_a_command() {
        let mut state = AgentChatState::new();
        let conv_id = state.active_conversation_id().to_string();
        state.background_task_started_to(&conv_id, "t1", "$ cargo build");
        assert_eq!(
            state.conversations[state.active_conv].streaming_status,
            "Waiting for background command: cargo build"
        );
    }

    #[test]
    fn filter_assistant_for_display_strips_turn_annotations() {
        let raw = "Answer text.\n\n<turn_annotations>\n{\"v\":1,\"flags\":[]}\n</turn_annotations>";
        let shown = filter_assistant_for_display(raw);
        assert_eq!(shown.trim_end(), "Answer text.");
        assert!(!shown.contains("<turn_annotations>"));
    }

    #[test]
    fn count_words_splits_on_whitespace() {
        assert_eq!(count_words(""), 0);
        assert_eq!(count_words("   "), 0);
        assert_eq!(count_words("hello"), 1);
        assert_eq!(count_words("hello world"), 2);
        assert_eq!(count_words("  hello   world  "), 2);
        assert_eq!(count_words("foo\tbar\nbaz"), 3);
    }

    #[test]
    fn words_to_tokens_applies_one_point_three_multiplier() {
        assert_eq!(words_to_tokens(0), 0);
        assert_eq!(words_to_tokens(10), 13);
        assert_eq!(words_to_tokens(100), 130);
        // 7 × 1.3 = 9.1 → integer floor 9
        assert_eq!(words_to_tokens(7), 9);
    }

    // ── Plan A A3 reducer-boundary tests ────────────────────────────

    fn ask_permission_with(
        respond: tokio::sync::oneshot::Sender<gaviero_core::observer::PermissionDecision>,
    ) -> PendingPermission {
        PendingPermission::new(
            "AskUserQuestion".to_string(),
            "The agent is asking".to_string(),
            serde_json::json!({
                "questions": [
                    {
                        "question": "Which serializer?",
                        "header": "Serializer",
                        "multiSelect": false,
                        "options": [
                            { "label": "serde_json", "description": "" },
                            { "label": "simd-json", "description": "" }
                        ]
                    },
                    {
                        "question": "Which suites?",
                        "header": "Tests",
                        "multiSelect": true,
                        "options": [
                            { "label": "unit", "description": "" },
                            { "label": "integration", "description": "" },
                            { "label": "fuzz", "description": "" }
                        ]
                    }
                ]
            }),
            respond,
        )
    }

    #[test]
    fn message_seq_is_monotonic_across_compact_and_reset() {
        let mut state = AgentChatState::new();
        for i in 0..8 {
            state.add_user_message(&format!("msg {i}"));
        }
        let before: Vec<u64> = state
            .active_conversation()
            .messages
            .iter()
            .map(|m| m.seq)
            .collect();
        assert_eq!(before, (1..=8).collect::<Vec<u64>>());

        // Compact keeps the last 3; kept messages retain their seq and the
        // summary takes a NEW seq (§2.6).
        state.text_input.text = "/compact 3".to_string();
        state.process_slash_command();
        let conv = state.active_conversation();
        let seqs: Vec<u64> = conv.messages.iter().map(|m| m.seq).collect();
        // Layout: [summary(10), kept 7, 8, /compact echo 9, confirmation 11]
        assert_eq!(seqs[0], 10, "summary is a new message with a new seq");
        assert_eq!(&seqs[1..4], &[7, 8, 9], "kept messages retain their seq");
        assert_eq!(seqs[4], 11, "the confirmation takes the next fresh seq");

        // Reset does not rewind the counter.
        let idx = state.active_conv;
        state.reset_conversation_at(idx);
        state.add_user_message("after reset");
        let last = state.active_conversation().messages.last().unwrap().seq;
        assert!(last > 10, "seq keeps growing after /reset, got {last}");
    }

    #[test]
    fn remote_answer_targets_non_active_conversation_by_request_id() {
        let mut state = AgentChatState::new();
        let background_id = state.active_conversation_id().to_string();
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        state.set_pending_permission(&background_id, ask_permission_with(tx));
        let request_id = state
            .active_conversation()
            .pending_permission
            .as_ref()
            .unwrap()
            .request_id
            .clone();

        // Desktop switches to a NEW tab; the request stays on the old one.
        state.new_conversation();
        assert_ne!(state.active_conversation_id(), background_id);

        let idx = state
            .find_permission_conv(&request_id)
            .expect("request findable by id");
        let info = state
            .respond_permission_at(
                idx,
                true,
                Some(RemoteAskAnswers::options(&[vec![1], vec![0, 2]])),
                None,
            )
            .expect("valid answers accepted");
        assert_eq!(
            info.conv_id, background_id,
            "answered the conversation OWNING the request, not the active tab"
        );
        assert!(info.allowed);

        // The rebuilt input went through the same answers_map path the
        // desktop uses: labels, not indices.
        let decision = rx.try_recv().expect("decision delivered");
        match decision {
            gaviero_core::observer::PermissionDecision::Allow {
                updated_input: Some(v),
            } => {
                let answers = v.get("answers").expect("answers inserted");
                assert_eq!(answers.get("Which serializer?").unwrap(), "simd-json");
                assert_eq!(answers.get("Which suites?").unwrap(), "unit, fuzz");
            }
            other => panic!("expected Allow with updated_input, got {other:?}"),
        }
    }

    #[test]
    fn permission_answer_validation_rejects_without_consuming() {
        let mut state = AgentChatState::new();
        let conv_id = state.active_conversation_id().to_string();
        let (tx, _rx) = tokio::sync::oneshot::channel();
        state.set_pending_permission(&conv_id, ask_permission_with(tx));
        let idx = state.active_conv;

        // answers on a wrong shape: count mismatch, out-of-range index,
        // multi-select violation — all rejected, request stays parked.
        for bad in [
            vec![vec![0u32]],
            vec![vec![9], vec![0]],
            vec![vec![0, 1], vec![0]],
        ] {
            let err =
                state.respond_permission_at(idx, true, Some(RemoteAskAnswers::options(&bad)), None);
            assert!(
                matches!(err, Err(PermissionAnswerError::Invalid(_))),
                "{bad:?}"
            );
            assert!(state.active_conversation().pending_permission.is_some());
        }

        // First valid answer wins; the second finds nothing (stale_request).
        state
            .respond_permission_at(
                idx,
                true,
                Some(RemoteAskAnswers::options(&[vec![0], vec![1]])),
                None,
            )
            .unwrap();
        let second = state.respond_permission_at(
            idx,
            true,
            Some(RemoteAskAnswers::options(&[vec![0], vec![1]])),
            None,
        );
        assert!(matches!(second, Err(PermissionAnswerError::NoPending)));
    }

    #[test]
    fn answers_on_plain_permission_are_rejected() {
        let mut state = AgentChatState::new();
        let conv_id = state.active_conversation_id().to_string();
        let (tx, _rx) = tokio::sync::oneshot::channel();
        state.set_pending_permission(
            &conv_id,
            PendingPermission::new(
                "Bash".to_string(),
                "Run: ls".to_string(),
                serde_json::json!({"command": "ls"}),
                tx,
            ),
        );
        let idx = state.active_conv;
        let err =
            state.respond_permission_at(idx, true, Some(RemoteAskAnswers::options(&[vec![0]])), None);
        assert!(
            matches!(err, Err(PermissionAnswerError::Invalid(_))),
            "a permission decision must not be able to smuggle answers into a non-ask tool"
        );
        assert!(state.active_conversation().pending_permission.is_some());
    }

    fn park_plain_permission(state: &mut AgentChatState, tool: &str) {
        let conv_id = state.active_conversation_id().to_string();
        let (tx, _rx) = tokio::sync::oneshot::channel();
        state.set_pending_permission(
            &conv_id,
            PendingPermission::new(tool.to_string(), String::new(), serde_json::json!({}), tx),
        );
    }

    #[test]
    fn session_grant_covers_exact_tool_only() {
        let mut state = AgentChatState::new();
        let idx = state.active_conv;
        let price = "mcp__claude_ai_YFinance__yfinance_get_price_history";
        park_plain_permission(&mut state, price);
        assert_eq!(
            state.grant_active_permission_for_session(false).as_deref(),
            Some(price)
        );
        let empty = serde_json::json!({});
        assert!(state.session_allows_at(idx, price, &empty));
        assert!(!state.session_allows_at(
            idx,
            "mcp__claude_ai_YFinance__yfinance_get_financials",
            &empty
        ));
        // A second grant of the same rule doesn't duplicate it.
        state.grant_active_permission_for_session(false);
        assert_eq!(state.active_conversation().session_allowed_tools.len(), 1);
    }

    #[test]
    fn session_grant_server_wide_covers_that_server_only() {
        let mut state = AgentChatState::new();
        let idx = state.active_conv;
        park_plain_permission(
            &mut state,
            "mcp__claude_ai_YFinance__yfinance_get_price_history",
        );
        assert_eq!(
            state.grant_active_permission_for_session(true).as_deref(),
            Some("mcp__claude_ai_YFinance__*")
        );
        let empty = serde_json::json!({});
        assert!(state.session_allows_at(idx, "mcp__claude_ai_YFinance__yfinance_search", &empty));
        assert!(!state.session_allows_at(idx, "mcp__context7__query-docs", &empty));
        // Grants are per conversation.
        state.new_conversation();
        assert!(!state.session_allows_at(
            state.active_conv,
            "mcp__claude_ai_YFinance__yfinance_search",
            &empty
        ));
    }

    #[test]
    fn session_grant_refuses_shell_questions_and_non_mcp_server_wide() {
        let mut state = AgentChatState::new();
        for tool in ["Bash", "acp", OUTSIDE_WRITE_TOOL_NAME] {
            park_plain_permission(&mut state, tool);
            assert_eq!(
                state.grant_active_permission_for_session(false),
                None,
                "{tool}"
            );
        }
        park_plain_permission(&mut state, "WebFetch");
        assert_eq!(state.grant_active_permission_for_session(true), None);

        let (tx, _rx) = tokio::sync::oneshot::channel();
        let conv_id = state.active_conversation_id().to_string();
        state.set_pending_permission(&conv_id, ask_permission_with(tx));
        assert_eq!(state.grant_active_permission_for_session(false), None);

        // Even a hand-made rule never answers a shell prompt or a question.
        let idx = state.active_conv;
        state.conversations[idx].session_allowed_tools = vec!["*".into()];
        assert!(!state.session_allows_at(idx, "Bash", &serde_json::json!({})));
        let question = serde_json::json!({
            "questions": [{"question": "Which?", "options": [{"label": "A"}]}]
        });
        assert!(!state.session_allows_at(idx, "AskUserQuestion", &question));
    }

    #[test]
    fn permissions_clear_revokes_session_grants() {
        let mut state = AgentChatState::new();
        park_plain_permission(&mut state, "WebFetch");
        state.grant_active_permission_for_session(false);
        park_plain_permission(&mut state, "Bash");
        assert!(state.grant_active_permission_for_turn_all());
        state.text_input.text = "/permissions clear".to_string();
        state.text_input.cursor = state.text_input.text.len();
        assert!(state.process_slash_command());
        assert!(state.active_conversation().session_allowed_tools.is_empty());
        assert!(!state.active_conversation().turn_allow_all);
    }

    #[test]
    fn turn_allow_all_covers_shell_but_not_questions_or_egress() {
        let mut state = AgentChatState::new();
        let idx = state.active_conv;
        let empty = serde_json::json!({});
        park_plain_permission(&mut state, "Bash");
        assert!(state.grant_active_permission_for_turn_all());
        for tool in ["Bash", "acp", "WebFetch", "mcp__context7__query-docs"] {
            assert!(state.session_allows_at(idx, tool, &empty), "{tool}");
        }
        assert!(!state.session_allows_at(idx, "Network", &empty));
        assert!(!state.session_allows_at(idx, OUTSIDE_WRITE_TOOL_NAME, &empty));
        let question = serde_json::json!({
            "questions": [{"question": "Which?", "options": [{"label": "A"}]}]
        });
        assert!(!state.session_allows_at(idx, "AskUserQuestion", &question));
        // Per conversation.
        state.new_conversation();
        assert!(!state.session_allows_at(state.active_conv, "Bash", &empty));
    }

    #[test]
    fn turn_allow_all_is_not_offered_on_questions_or_egress() {
        let mut state = AgentChatState::new();
        park_plain_permission(&mut state, "Network");
        assert!(!state.grant_active_permission_for_turn_all());
        let (tx, _rx) = tokio::sync::oneshot::channel();
        let conv_id = state.active_conversation_id().to_string();
        state.set_pending_permission(&conv_id, ask_permission_with(tx));
        assert!(!state.grant_active_permission_for_turn_all());
        assert!(!state.active_conversation().turn_allow_all);
    }

    #[test]
    fn slash_reducer_mutates_target_conversation_and_bumps_revision() {
        let mut state = AgentChatState::new();
        let target = 0;
        state.new_conversation(); // active becomes 1
        assert_eq!(state.active_conv, 1);

        let rev_before = state.conversations[target].conv_revision;
        assert!(state.apply_slash_line(target, "/model claude:opus", SlashOrigin::Remote));
        assert_eq!(
            state.conversations[target].model_override.as_deref(),
            Some("claude:opus"),
            "the TARGET conversation got the override"
        );
        assert!(
            state.conversations[1].model_override.is_none(),
            "the active tab is untouched"
        );
        assert!(
            state.conversations[target].conv_revision > rev_before,
            "summary change bumped conv_revision"
        );

        // Remote bare /rename must not start the desktop interactive
        // rename (focus affordance).
        assert!(state.apply_slash_line(target, "/rename", SlashOrigin::Remote));
        assert!(!state.renaming);
    }

    #[test]
    fn rename_and_reset_bump_the_entity_revision_exactly_once() {
        let mut state = AgentChatState::new();
        let idx = state.active_conv;
        let base = state.conversations[idx].conv_revision;
        state.apply_slash_line(idx, "/rename Parser work", SlashOrigin::Desktop);
        assert_eq!(state.conversations[idx].conv_revision, base + 1);
        state.reset_conversation_at(idx);
        assert_eq!(state.conversations[idx].conv_revision, base + 2);
    }

    /// Push a fully-formed assistant message. `finalize_message` only
    /// rewrites an existing trailing assistant message (set up by the
    /// streaming pipeline), so tests that need a synthetic transcript
    /// push directly.
    fn push_assistant(state: &mut AgentChatState, content: &str, tool_calls: Vec<String>) {
        state.conversations[state.active_conv].push_message(
            ChatRole::Assistant,
            content.to_string(),
            tool_calls,
        );
    }

    #[test]
    fn count_transcript_words_splits_input_and_output_by_role() {
        let mut state = AgentChatState::new();
        state.add_user_message("hello there friend");
        push_assistant(&mut state, "ok done", Vec::new());
        // System messages must not contribute (panel chatter, not re-sent).
        state.add_system_message("ignore me");

        let (input, output) = state.count_transcript_words();
        assert_eq!(input, 3);
        assert_eq!(output, 2);
    }

    #[test]
    fn count_transcript_words_ignores_orphan_tool_calls_vec() {
        let mut state = AgentChatState::new();
        state.add_user_message("edit the file");
        // Synthetic push without inline `[tool]` marker — only `content` counts.
        push_assistant(&mut state, "done it", vec!["Write src/main.rs".to_string()]);

        let (input, output) = state.count_transcript_words();
        assert_eq!(input, 3);
        assert_eq!(output, 2);
    }

    #[test]
    fn count_transcript_words_returns_zero_when_inline_suppressed() {
        let mut state = AgentChatState::new();
        state.add_user_message("first user msg");
        push_assistant(&mut state, "first assistant reply", Vec::new());
        state.reset_conversation_at(state.active_conv);

        // Visible transcript stays, but after /reset it isn't re-inlined.
        assert!(
            !state.conversations[state.active_conv].messages.is_empty(),
            "panel transcript should survive /reset"
        );
        let (input, output) = state.count_transcript_words();
        assert_eq!(input, 0);
        assert_eq!(output, 0);
    }

    #[test]
    fn context_pressure_composite_includes_transcript_bootstrap_and_hidden() {
        let mut state = AgentChatState::new();
        state.add_user_message("one two three");
        push_assistant(&mut state, "four five", Vec::new());
        state.conversations[state.active_conv].last_bootstrap_tokens = 12_000;
        state.conversations[state.active_conv].last_bootstrap_arms =
            gaviero_core::context_planner::BootstrapArms::all();

        let ctx = state.fallback_bootstrap_estimate_context();
        let p = state.context_pressure(&ctx);
        assert_eq!(p.source, ContextBarSource::CompositeEstimate);
        let expected = words_to_tokens(5)
            .saturating_add(12_000)
            .saturating_add(hidden_provider_overhead_tokens("claude:sonnet"));
        assert_eq!(p.tokens, expected);
    }

    #[test]
    fn context_pressure_uses_provider_prefix_when_reported() {
        let mut state = AgentChatState::new();
        state.add_user_message("a b c d e");
        state.conversations[state.active_conv].last_token_usage =
            Some(gaviero_core::acp::protocol::TokenUsage {
                input_tokens: 500,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 87_500,
                output_tokens: 42,
            });

        let ctx = state.fallback_bootstrap_estimate_context();
        let p = state.context_pressure(&ctx);
        assert_eq!(p.source, ContextBarSource::ProviderPrefix);
        assert_eq!(p.tokens, 88_000);
        assert!(!p.is_approximate());
    }

    #[test]
    fn context_pressure_drops_when_lite_armed() {
        let mut state = AgentChatState::new();
        let ctx = state.fallback_bootstrap_estimate_context();
        let full = state.context_pressure(&ctx).bootstrap_tokens;

        state.conversations[state.active_conv].lite_next = true;
        let lite = state.context_pressure(&ctx).bootstrap_tokens;

        assert!(full > lite);
        assert_eq!(lite, 600);
    }

    #[test]
    fn context_pressure_holds_measured_bootstrap_while_streaming() {
        let mut state = AgentChatState::new();
        let ctx = state.fallback_bootstrap_estimate_context();
        state.conversations[state.active_conv].last_bootstrap_tokens = 9_500;
        state.conversations[state.active_conv].last_bootstrap_arms =
            gaviero_core::context_planner::BootstrapArms::all();
        state.conversations[state.active_conv].is_streaming = true;

        assert_eq!(state.context_pressure(&ctx).bootstrap_tokens, 9_500);
    }

    #[test]
    fn transcript_estimate_includes_draft_input() {
        let mut state = AgentChatState::new();
        state.text_input.text = "hello draft message".to_string();
        let with_draft = state.transcript_token_estimate();
        state.text_input.text.clear();
        let without = state.transcript_token_estimate();
        assert!(with_draft > without);
    }

    #[test]
    fn context_pressure_rises_when_inject_memory_armed_on_follow_up() {
        use gaviero_core::context_planner::{
            ModelSpec, PlannerFingerprint, RuntimeConfig, SessionLedger, build_provider_profile,
        };

        let mut state = AgentChatState::new();
        let profile = build_provider_profile(
            &ModelSpec::parse("claude:sonnet"),
            &RuntimeConfig::default(),
        );
        let fp = PlannerFingerprint::from_profile(&profile);
        let mut ledger = SessionLedger::new(&profile, fp);
        ledger.record_turn_dispatched();
        state.conversations[state.active_conv].session_ledger = Some(ledger);

        let ctx = state.fallback_bootstrap_estimate_context();
        assert_eq!(state.context_pressure(&ctx).bootstrap_tokens, 0);

        state.conversations[state.active_conv].inject_arms_next =
            gaviero_core::context_planner::BootstrapArms {
                memory: true,
                explicit: true,
                ..gaviero_core::context_planner::BootstrapArms::none()
            };
        assert_eq!(state.context_pressure(&ctx).bootstrap_tokens, 1_000);
    }

    #[test]
    fn count_transcript_words_no_double_count_tool_calls_in_content() {
        let mut state = AgentChatState::new();
        state.add_user_message("edit the file");
        push_assistant(
            &mut state,
            "done it\n[Write src/main.rs]",
            vec!["Write src/main.rs".to_string()],
        );

        let (input, output) = state.count_transcript_words();
        assert_eq!(input, 3);
        // Content only: "done it" + "[Write src/main.rs]" → 4 words (not 6).
        assert_eq!(output, 4);
    }

    #[test]
    fn input_layout_widths_account_for_prompt_and_border() {
        let mut state = AgentChatState::new();
        // panel content 41 → inner 40 after left border; prompt "> " is 2 chars.
        let (first, full) = state.input_layout_widths(41);
        assert_eq!(full, 40);
        assert_eq!(first, 38);

        state.conversations[state.active_conv].auto_approve = true;
        let (first_auto, full_auto) = state.input_layout_widths(41);
        assert_eq!(full_auto, 40);
        assert_eq!(first_auto, 23); // "[auto-approve] > " is 17 chars
    }

    #[test]
    fn build_visual_lines_wraps_long_single_line() {
        let mut state = AgentChatState::new();
        state.text_input.text = "abcdefghijklmnopqrstuvwxyz".to_string();
        let lines = state.build_visual_lines(10, 20);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], (0, 10));
        assert_eq!(lines[1], (10, 16));
    }

    #[test]
    fn draft_to_persist_keeps_the_stash_while_browsing_history() {
        let mut state = AgentChatState::new();
        state.add_user_message("already sent");
        state.text_input.text = "still typing".to_string();
        state.history_up();
        assert_eq!(state.text_input.text, "already sent");
        assert_eq!(state.draft_to_persist(), "still typing");
    }

    #[test]
    fn draft_to_persist_ignores_a_title_being_renamed() {
        let mut state = AgentChatState::new();
        state.text_input.text = "real draft".to_string();
        state.note_composer_persisted(0, "real draft".to_string());
        state.start_rename();
        assert_eq!(state.draft_to_persist(), "real draft");
    }

    #[test]
    fn restore_composer_puts_the_draft_back_and_the_cursor_at_the_end() {
        let mut state = AgentChatState::new();
        state.text_input.text = "discarded".to_string();
        state.restore_composer(8, "picked up again");
        assert_eq!(state.input_area_rows, 8);
        assert_eq!(state.text_input.text, "picked up again");
        assert_eq!(state.text_input.cursor, "picked up again".chars().count());
    }

    #[test]
    fn auto_input_height_grows_for_wrapped_text_without_newlines() {
        let mut state = AgentChatState::new();
        // 80 chars, inner width 20 → first line 18 ("> " prompt), then full 20s.
        // 80 = 18 + 20 + 20 + 20 + 2 → 5 visual lines → height 5.
        state.text_input.text = "a".repeat(80);
        assert_eq!(state.auto_input_height(20, 10), 5);
        // Cap at max_input.
        assert_eq!(state.auto_input_height(20, 3), 3);
        // Newline-only growth previously: 0 newlines → height 3; wrapping must exceed that.
        assert!(state.auto_input_height(20, 10) > 3);
    }

    #[test]
    fn scroll_input_by_visual_lines_moves_cursor_through_overflow() {
        let mut state = AgentChatState::new();
        state.text_input.text = "abcdefghijklmnopqrstuvwxyz".to_string();
        state.text_input.cursor = state.text_input.char_count();
        // Viewport shorter than wrapped lines.
        state.input_area_cache = Some(Rect {
            x: 0,
            y: 0,
            width: 15,
            height: 1,
        });
        let panel_w = 15;
        assert!(state.input_overflows_viewport(panel_w));
        assert!(state.scroll_input_by_visual_lines(-1, panel_w));
        // Row 0 is a wrapped row, so its caret stops one column short of the
        // boundary that row 1 already draws.
        assert_eq!(state.text_input.cursor, 11);
        // At the top — further up does not move.
        state.text_input.cursor = 0;
        assert!(!state.scroll_input_by_visual_lines(-1, panel_w));
    }

    #[test]
    fn screen_to_input_char_maps_click_into_wrapped_prompt() {
        let mut state = AgentChatState::new();
        // "> " prompt (2) + inner width 20 → first line holds 18 chars.
        state.text_input.text = "abcdefghijklmnopqrstuvwxyz".to_string();
        state.text_input.cursor = 0;
        state.input_area_cache = Some(Rect {
            x: 10,
            y: 20,
            width: 20,
            height: 3,
        });

        // First visual line starts after the "> " prompt at x=12.
        assert_eq!(state.screen_to_input_char(12, 20), Some(0));
        assert_eq!(state.screen_to_input_char(14, 20), Some(2));
        // Second visual line starts at area.x (no prompt).
        assert_eq!(state.screen_to_input_char(10, 21), Some(18));
        assert_eq!(state.screen_to_input_char(12, 21), Some(20));
        // Outside the input area.
        assert_eq!(state.screen_to_input_char(10, 19), None);
    }

    #[test]
    fn input_mouse_selection_drag_selects_and_click_collapses() {
        let mut state = AgentChatState::new();
        state.text_input.text = "hello world".to_string();
        state.start_input_mouse_selection(0);
        assert!(state.input_dragging);
        state.extend_input_mouse_selection(5);
        assert_eq!(state.text_input.selection_range(), Some((0, 5)));
        assert_eq!(state.text_input.selected_text(), Some("hello"));
        state.end_input_mouse_selection();
        assert!(!state.input_dragging);
        assert!(state.text_input.has_selection());

        // Plain click (no drag) clears selection.
        state.start_input_mouse_selection(3);
        state.end_input_mouse_selection();
        assert!(!state.text_input.has_selection());
        assert_eq!(state.text_input.cursor, 3);
    }

    #[test]
    fn cursor_up_in_input_moves_within_wrapped_text_before_history() {
        let mut state = AgentChatState::new();
        state.text_input.text = "abcdefghijklmnopqrstuvwxyz".to_string();
        state.text_input.cursor = state.text_input.char_count();
        state.add_user_message("prior");
        let panel_w = 15; // inner 14, first line 12 → two visual lines (12 + 14)

        assert!(state.input_has_multiple_visual_lines(panel_w));
        assert!(state.cursor_up_in_input(panel_w));
        assert_eq!(state.text_input.cursor, 11);
        assert!(state.history_index.is_none());
    }

    #[test]
    fn cursor_up_at_first_visual_line_does_not_move() {
        let mut state = AgentChatState::new();
        state.text_input.text = "abcdefghijklmnopqrstuvwxyz".to_string();
        state.text_input.cursor = 5;

        assert!(!state.cursor_up_in_input(15));
    }

    #[test]
    fn cursor_down_in_input_moves_within_multiline_text() {
        let mut state = AgentChatState::new();
        state.text_input.text = "line one\nline two".to_string();
        state.text_input.cursor = 0;

        assert!(state.cursor_down_in_input(41));
        assert_eq!(state.text_input.cursor, 9);
    }

    #[test]
    fn select_up_in_input_extends_selection_across_visual_lines() {
        let mut state = AgentChatState::new();
        state.text_input.text = "abcdefghijklmnopqrstuvwxyz".to_string();
        state.text_input.cursor = 15;

        assert!(state.select_up_in_input(15));
        assert_eq!(state.text_input.cursor, 3);
        assert_eq!(state.text_input.sel_anchor, Some(15));
    }

    fn ask_permission() -> PendingPermission {
        let (tx, _rx) = tokio::sync::oneshot::channel();
        PendingPermission::new(
            "AskUserQuestion".to_string(),
            "ask".to_string(),
            serde_json::json!({
                "questions": [{
                    "question": "Which retry policy should the dispatcher use when the upstream service keeps answering 503 for several minutes?",
                    "header": "Retries",
                    "multiSelect": false,
                    "options": [
                        {
                            "label": "Exponential backoff",
                            "description": "Wait longer after every failure, capped at one minute per attempt."
                        },
                        { "label": "Fail fast", "description": "Surface the error immediately." }
                    ]
                }]
            }),
            tx,
        )
    }

    fn joined_rows(rows: &[(String, bool)]) -> String {
        rows.iter()
            .map(|(text, _)| text.trim())
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn ask_overlay_rows_wrap_question_and_options_to_width() {
        let perm = ask_permission();
        let width = 40;
        let rows = perm.overlay_rows(width);

        for (text, _) in &rows {
            assert!(
                UnicodeWidthStr::width(text.as_str()) <= width,
                "row wider than overlay: {text:?}"
            );
        }
        let joined = joined_rows(&rows);
        assert!(
            joined.contains("answering 503 for several minutes?"),
            "question truncated: {joined}"
        );
        assert!(
            joined.contains("capped at one minute per attempt."),
            "option description truncated: {joined}"
        );
    }

    #[test]
    fn ask_overlay_rows_flag_selected_option() {
        let mut perm = ask_permission();
        perm.ask.as_mut().unwrap().toggle_option(1);
        let rows = perm.overlay_rows(60);

        let selected: Vec<&str> = rows
            .iter()
            .filter(|(_, marked)| *marked)
            .map(|(text, _)| text.as_str())
            .collect();
        assert!(!selected.is_empty(), "no row flagged as selected");
        assert!(selected[0].contains("● 2. Fail fast"), "got {selected:?}");
    }

    #[test]
    fn ask_overlay_always_offers_a_typed_answer_after_the_options() {
        let mut perm = ask_permission();
        let joined = joined_rows(&perm.overlay_rows(60));
        assert!(joined.contains("○ 3. Type your own answer"), "{joined}");

        // While typing, the row shows the text with the caret where it is.
        let ask = perm.ask.as_mut().unwrap();
        ask.toggle_option(2);
        assert!(ask.typing);
        ask.typing_input().unwrap().insert_str("Retry twice");
        ask.typing_input().unwrap().move_left();
        let rows = perm.overlay_rows(60);
        let last = &rows.last().unwrap().0;
        assert_eq!(last, &format!("  ● 3. Retry twic{ASK_CARET}e"));
        assert!(rows.last().unwrap().1, "the typed answer is the selected row");

        // Done typing: the text stays, without the caret.
        perm.ask.as_mut().unwrap().stop_typing();
        let last = perm.overlay_rows(60).last().unwrap().0.clone();
        assert_eq!(last, "  ● 3. Retry twice");
    }

    #[test]
    fn render_overlay_body_paints_the_caret_as_a_highlighted_blank() {
        let area = Rect {
            x: 0,
            y: 0,
            width: 20,
            height: 3,
        };
        let mut buf = RataBuf::empty(area);
        let rows = vec![(format!("ab{ASK_CARET}cd"), false)];
        AgentChatState::render_overlay_body(
            area,
            &mut buf,
            &rows,
            0,
            Style::default(),
            Style::default(),
        );
        assert_eq!(row_text(&buf, 1, area.width).trim_end(), "ab cd");
        assert!(buf[(2, 1)].modifier.contains(Modifier::REVERSED));
        assert!(!buf[(1, 1)].modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn a_typed_answer_replaces_or_joins_the_picked_options() {
        let (tx, _rx) = tokio::sync::oneshot::channel();
        let mut perm = ask_permission_with(tx);
        let ask = perm.ask.as_mut().unwrap();

        // Single select: the typed answer and an option exclude each other.
        ask.toggle_option(2);
        ask.typing_input().unwrap().insert_str("  bincode  ");
        ask.stop_typing();
        assert!(ask.is_answered(0));
        assert_eq!(ask.answers_map()["Which serializer?"], "bincode");
        ask.toggle_option(0);
        assert_eq!(ask.answers_map()["Which serializer?"], "serde_json");
        // Choosing the typed row again brings the kept text back.
        ask.toggle_option(2);
        ask.stop_typing();
        assert_eq!(ask.answers_map()["Which serializer?"], "bincode");

        // Multi select: options first, then the typed answer.
        ask.focus_q = 1;
        ask.toggle_option(2);
        ask.toggle_option(3);
        ask.typing_input().unwrap().insert_str("miri");
        ask.stop_typing();
        assert_eq!(ask.answers_map()["Which suites?"], "fuzz, miri");

        // A blank typed answer answers nothing and leaves no selection.
        ask.toggle_option(2);
        ask.toggle_option(3);
        ask.typing_input().unwrap().clear();
        ask.stop_typing();
        assert!(!ask.is_answered(1));
        assert_eq!(ask.answers_map()["Which suites?"], "");
    }

    #[test]
    fn desktop_answer_carries_the_typed_text_and_remote_cannot_pick_it() {
        let mut state = AgentChatState::new();
        let conv_id = state.active_conversation_id().to_string();
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        state.set_pending_permission(&conv_id, ask_permission_with(tx));
        let idx = state.active_conv;

        // The phone sends option indices only: the typed row is out of range.
        let err = state
            .respond_permission_at(
                idx,
                true,
                Some(RemoteAskAnswers::options(&[vec![2], vec![0]])),
                None,
            )
            .unwrap_err();
        assert!(matches!(err, PermissionAnswerError::Invalid(_)), "{err:?}");

        assert!(state.ask_toggle_option(3));
        assert!(state.ask_is_typing());
        assert!(state.ask_typing_insert_str("rkyv"));
        state.ask_stop_typing();
        assert!(!state.active_ask_is_answered(), "second question still open");
        assert!(state.ask_focus_next_unanswered());
        state.ask_toggle_option(1);
        assert!(state.active_ask_is_answered());

        state.respond_permission_at(idx, true, None, None).unwrap();
        match rx.try_recv().unwrap() {
            gaviero_core::observer::PermissionDecision::Allow {
                updated_input: Some(v),
            } => {
                assert_eq!(v["answers"]["Which serializer?"], "rkyv");
                assert_eq!(v["answers"]["Which suites?"], "unit");
            }
            other => panic!("expected Allow with updated_input, got {other:?}"),
        }
    }

    #[test]
    fn remote_typed_answers_are_checked_then_answered_like_the_desktop() {
        let mut state = AgentChatState::new();
        let conv_id = state.active_conversation_id().to_string();
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        state.set_pending_permission(&conv_id, ask_permission_with(tx));
        let idx = state.active_conv;
        let typed = |a: &str, b: &str| vec![a.to_string(), b.to_string()];
        fn answer<'a>(selected: &'a [Vec<u32>], typed: &'a [String]) -> RemoteAskAnswers<'a> {
            RemoteAskAnswers {
                selected,
                typed: Some(typed),
            }
        }

        for (selected, typed, why) in [
            (vec![vec![], vec![0]], vec!["rkyv".to_string()], "one typed entry per question"),
            (vec![vec![0], vec![0]], typed("rkyv", ""), "single choice: option and typed"),
            (vec![vec![], vec![0]], typed("  ", ""), "a blank typed answer is no answer"),
            (vec![vec![], vec![]], typed("rkyv", ""), "multi choice needs one answer"),
        ] {
            let err = state.respond_permission_at(idx, true, Some(answer(&selected, &typed)), None);
            assert!(matches!(err, Err(PermissionAnswerError::Invalid(_))), "{why}");
        }
        assert!(
            state.active_conversation().pending_permission.is_some(),
            "refused answers leave the request parked"
        );

        let selected = vec![vec![], vec![2]];
        let typed = typed("  rkyv ", "miri");
        state
            .respond_permission_at(idx, true, Some(answer(&selected, &typed)), None)
            .unwrap();
        match rx.try_recv().unwrap() {
            gaviero_core::observer::PermissionDecision::Allow {
                updated_input: Some(v),
            } => {
                assert_eq!(v["answers"]["Which serializer?"], "rkyv");
                assert_eq!(v["answers"]["Which suites?"], "fuzz, miri");
            }
            other => panic!("expected Allow with updated_input, got {other:?}"),
        }
    }

    #[test]
    fn plain_permission_description_wraps_instead_of_truncating() {
        let (tx, _rx) = tokio::sync::oneshot::channel();
        let cmd = "cargo test -p gaviero-tui --all-features -- --nocapture overlay_rows_wrap";
        let perm = PendingPermission::new(
            "Bash".to_string(),
            cmd.to_string(),
            serde_json::json!({ "command": cmd }),
            tx,
        );

        let rows = perm.overlay_rows(30);
        assert!(rows.len() > 1, "description was not wrapped: {rows:?}");
        for (text, _) in &rows {
            assert!(
                UnicodeWidthStr::width(text.as_str()) <= 30,
                "row wider than overlay: {text:?}"
            );
        }
        assert!(joined_rows(&rows).contains("--nocapture"));
    }

    #[test]
    fn pending_overlay_height_covers_wrapped_rows() {
        let mut state = AgentChatState::new();
        assert!(state.pending_overlay_height(40).is_none());

        let conv_id = state.active_conversation_id().to_string();
        state.set_pending_permission(&conv_id, ask_permission());

        let narrow = state.pending_overlay_height(40).unwrap();
        let wide = state.pending_overlay_height(100).unwrap();
        let rows = state.conversations[state.active_conv]
            .pending_permission
            .as_ref()
            .unwrap()
            .overlay_rows(40)
            .len() as u16;

        // header + body + hint row
        assert_eq!(narrow, rows + 2);
        assert!(narrow > wide, "narrow={narrow} wide={wide}");
    }

    fn row_text(buf: &RataBuf, y: u16, width: u16) -> String {
        (0..width).map(|x| buf[(x, y)].symbol()).collect()
    }

    #[test]
    fn render_overlay_body_paints_wrapped_rows_and_reports_hidden() {
        let perm = ask_permission();
        // header + 4 body rows + hint
        let area = Rect {
            x: 0,
            y: 0,
            width: 40,
            height: 6,
        };
        let mut buf = RataBuf::empty(area);
        let rows = perm.overlay_rows(area.width as usize);

        let hidden = AgentChatState::render_overlay_body(
            area,
            &mut buf,
            &rows,
            0,
            Style::default(),
            Style::default(),
        );
        assert_eq!(hidden, rows.len() - 4);

        for (i, expected) in rows.iter().take(4).enumerate() {
            let painted = row_text(&buf, 1 + i as u16, area.width);
            assert_eq!(painted.trim_end(), expected.0.trim_end());
        }

        // Scrolling past the end clamps to the last window, so the tail of the
        // question is reachable instead of lost.
        let hidden = AgentChatState::render_overlay_body(
            area,
            &mut buf,
            &rows,
            rows.len(),
            Style::default(),
            Style::default(),
        );
        assert_eq!(hidden, 0);
        assert_eq!(
            row_text(&buf, 4, area.width).trim_end(),
            rows.last().unwrap().0.trim_end()
        );
    }

    #[test]
    fn scroll_pending_permission_clamps_to_row_count() {
        let mut state = AgentChatState::new();
        let conv_id = state.active_conversation_id().to_string();
        state.set_pending_permission(&conv_id, ask_permission());
        let rows = state.conversations[state.active_conv]
            .pending_permission
            .as_ref()
            .unwrap()
            .overlay_rows(40)
            .len();

        let scroll_of = |state: &AgentChatState| {
            state
                .active_conversation()
                .pending_permission
                .as_ref()
                .unwrap()
                .scroll
        };

        state.scroll_pending_permission(1_000, 40);
        assert_eq!(scroll_of(&state), rows - 1);

        state.scroll_pending_permission(-1_000, 40);
        assert_eq!(scroll_of(&state), 0);
    }

    /// Cell the reversed block caret is painted on in `render_input`, if any.
    ///
    /// `Cell::style()` reports a colour for every field, so the caret is found
    /// by its own fg/bg inversion rather than by comparing styles.
    fn caret_cell(state: &AgentChatState, width: u16, height: u16) -> Option<(u16, u16)> {
        let area = Rect {
            x: 0,
            y: 0,
            width,
            height,
        };
        let mut buf = RataBuf::empty(area);
        let theme = Theme::builtin_default();
        state.render_input(area, &mut buf, true, &theme);
        (0..height).find_map(|y| {
            (0..width)
                .find(|&x| {
                    let cell = &buf[(x, y)];
                    cell.fg == theme::INPUT_BG && cell.bg == theme::TEXT_FG
                })
                .map(|x| (x, y))
        })
    }

    #[test]
    fn caret_is_drawn_at_every_cursor_position_of_a_wrapped_prompt() {
        let mut state = AgentChatState::new();
        state.text_input.text = "abcdefghijklmnopqrstuvwxyz".to_string();
        // Inner width 14 → first row 12 chars, later rows 14.
        let mut seen = Vec::new();
        for cursor in 0..=26 {
            state.text_input.cursor = cursor;
            let cell = caret_cell(&state, 14, 4);
            assert!(cell.is_some(), "no caret drawn at cursor {cursor}");
            seen.push(cell.unwrap());
        }
        assert_eq!(seen[0], (2, 0));
        assert_eq!(seen[11], (13, 0)); // last character of row 0
        assert_eq!(seen[12], (0, 1)); // wrap boundary → first cell of row 1
        assert_eq!(seen[25], (13, 1)); // last character of the prompt
        // End of a row that exactly fills the line: clamped onto the row's last
        // cell instead of being dropped (it used to draw nothing at all).
        assert_eq!(seen[26], (13, 1));
    }

    #[test]
    fn caret_is_drawn_at_the_end_of_a_prompt_that_fills_its_row() {
        let mut state = AgentChatState::new();
        // 12 chars = the first row's whole capacity at inner width 14.
        state.text_input.text = "abcdefghijkl".to_string();
        state.text_input.cursor = 12;
        assert_eq!(state.build_visual_lines(12, 14), vec![(0, 12)]);
        assert_eq!(caret_cell(&state, 14, 4), Some((13, 0)));
    }

    #[test]
    fn caret_marks_a_newline_position_on_the_row_that_owns_it() {
        let mut state = AgentChatState::new();
        state.text_input.text = "line one\nline two".to_string();
        // 8 = just before the '\n', i.e. the end of "line one" (row 0, x = 2 + 8).
        state.text_input.cursor = 8;
        let at_newline = caret_cell(&state, 41, 4);
        // 9 = the first character of "line two", drawn on row 1.
        state.text_input.cursor = 9;
        let after_newline = caret_cell(&state, 41, 4);
        assert_eq!(at_newline, Some((10, 0)));
        assert_eq!(after_newline, Some((0, 1)));
    }

    #[test]
    fn up_moves_a_row_up_instead_of_stalling_on_the_wrap_boundary() {
        let mut state = AgentChatState::new();
        state.text_input.text = "abcdefghijklmnopqrstuvwxyz".to_string();
        state.text_input.cursor = 26;
        let panel_w = 15; // inner 14, first row 12 → rows [(0, 12), (12, 14)]
        let lines = state.build_visual_lines(12, 14);
        assert_eq!(lines, vec![(0, 12), (12, 14)]);

        assert!(state.cursor_up_in_input(panel_w));
        assert_eq!(state.text_input.cursor, 11);
        assert_eq!(
            prompt_input::find_cursor_in_visual_lines(&lines, state.text_input.cursor),
            (0, 11)
        );

        // Coming back down restores the column the short row above could not hold.
        assert!(state.cursor_down_in_input(panel_w));
        assert_eq!(state.text_input.cursor, 26);

        // The first row has nothing above it.
        assert!(state.cursor_up_in_input(panel_w));
        assert_eq!(state.text_input.cursor, 11);
        assert!(!state.cursor_up_in_input(panel_w));
    }

    #[test]
    fn a_non_empty_draft_cannot_be_replaced_by_history() {
        let mut state = AgentChatState::new();
        state.add_user_message("previous prompt");
        state.text_input.text = "draft".to_string();
        assert!(!state.can_browse_history());

        // Empty prompt (or an ongoing browse) may start walking history.
        state.text_input.clear();
        assert!(state.can_browse_history());
        state.history_up();
        assert_eq!(state.text_input.text, "previous prompt");
        assert!(state.can_browse_history());
    }

    // ── Incremental transcript layout ────────────────────────────

    /// The transcript laid out from scratch, as every frame used to.
    fn fresh_transcript(state: &AgentChatState, width: usize) -> Vec<(String, Option<usize>)> {
        let mut lines = Vec::new();
        for (idx, msg) in state.messages().iter().enumerate() {
            layout_message(idx, msg, width, &mut lines);
        }
        lines.iter().map(|(s, mi, _)| (line_text(s), *mi)).collect()
    }

    fn planted() -> Vec<crate::panels::chat_markdown::StyledSegment> {
        vec![crate::panels::chat_markdown::StyledSegment::new(
            "PLANTED",
            Style::default(),
        )]
    }

    #[test]
    fn transcript_layout_reuses_unchanged_messages_and_follows_every_change() {
        let mut state = AgentChatState::new();
        let conv_id = state.active_conversation_id().to_string();
        state.add_user_message("first question");
        state.append_stream_chunk_to(
            &conv_id,
            "An **answer** long enough to wrap across several rows of a narrow panel.",
        );
        state.add_user_message("second question");
        state.sync_chat_lines(30);
        assert_eq!(state.rendered_lines_cache, fresh_transcript(&state, 30));

        // A message that did not change keeps its rows: a planted row survives
        // a new message arriving and the last one streaming.
        state.line_cache.lines[0].0 = planted();
        state.append_stream_chunk_to(&conv_id, "a new reply");
        state.sync_chat_lines(30);
        state.append_stream_chunk_to(&conv_id, " that keeps streaming in");
        state.sync_chat_lines(30);
        assert_eq!(line_text(&state.line_cache.lines[0].0), "PLANTED");
        assert_eq!(state.rendered_lines_cache, fresh_transcript(&state, 30));
        let styled: Vec<String> = state.line_cache.lines[1..].iter().map(|(s, _, _)| line_text(s)).collect();
        let fresh: Vec<String> = fresh_transcript(&state, 30)[1..].iter().map(|(t, _)| t.clone()).collect();
        assert_eq!(styled, fresh, "styled rows must match a fresh layout");

        // An edit to an earlier message re-lays it out, and everything after it.
        state.conversations[state.active_conv].messages[0].content = "edited question".into();
        state.sync_chat_lines(30);
        assert_ne!(line_text(&state.line_cache.lines[0].0), "PLANTED");
        assert_eq!(state.rendered_lines_cache, fresh_transcript(&state, 30));

        // `kept`, a dropped message, and a width change are all layout inputs.
        state.conversations[state.active_conv].messages[2].kept = true;
        state.sync_chat_lines(30);
        assert!(state.rendered_lines_cache.iter().any(|(t, _)| t.contains('★')));
        assert_eq!(state.rendered_lines_cache, fresh_transcript(&state, 30));
        state.conversations[state.active_conv].messages.pop();
        state.sync_chat_lines(30);
        assert_eq!(state.rendered_lines_cache, fresh_transcript(&state, 30));
        state.sync_chat_lines(12);
        assert_eq!(state.rendered_lines_cache, fresh_transcript(&state, 12));
        assert_eq!(state.line_cache.lines.len(), state.rendered_lines_cache.len());
    }

    #[test]
    fn only_the_waiting_message_is_laid_out_again() {
        let pictures = Pictures::for_test(1, (10, 20));
        let mut state = AgentChatState::new();
        let conv_id = state.active_conversation_id().to_string();
        for (question, reply) in [
            ("in words?", "Energy is mass."),
            ("in symbols?", "![a plot](missing.png)\n\n$$E = mc^2$$"),
        ] {
            state.add_user_message(question);
            state.append_stream_chunk_to(&conv_id, reply);
        }
        let waiting = |state: &AgentChatState| -> Vec<bool> {
            state.line_cache.entries.iter().map(|entry| entry.waiting).collect()
        };
        state.sync_chat_lines_with(40, Some(&pictures));
        assert_eq!(waiting(&state), [false, false, false, true]);
        let last = state.line_cache.entries[3].start;
        assert_eq!(state.rendered_lines_cache, fresh_transcript(&state, 40));

        // Nothing arrived: nothing is laid out again.
        for row in [0, last] {
            state.line_cache.lines[row].0 = planted();
        }
        let is_planted = |state: &AgentChatState, row: usize| {
            line_text(&state.line_cache.lines[row].0) == "PLANTED"
        };
        state.sync_chat_lines_with(40, Some(&pictures));
        assert!(is_planted(&state, 0) && is_planted(&state, last));

        // The pictures arrived.
        assert_eq!(pictures.run_jobs(), 2);
        state.sync_chat_lines_with(40, Some(&pictures));
        assert!(is_planted(&state, 0) && !is_planted(&state, last));
        assert_eq!(waiting(&state), [false; 4]);
        let has_picture = |(segments, _, _): &TranscriptLine| {
            segments.iter().any(|segment| segment.picture.is_some())
        };
        assert!(state.line_cache.lines[last..].iter().any(has_picture));
        assert!(!state.line_cache.lines[..last].iter().any(has_picture));

        // The ids given out so far are no longer good.
        pictures.forget_failed();
        state.sync_chat_lines_with(40, Some(&pictures));
        assert!(!is_planted(&state, 0));
    }

    #[test]
    fn transcript_layout_follows_the_active_tab() {
        let mut state = AgentChatState::new();
        state.add_user_message("in the first tab");
        state.sync_chat_lines(40);
        state.new_conversation();
        state.add_user_message("in the second tab, which says something else");
        state.sync_chat_lines(40);
        assert_eq!(state.rendered_lines_cache, fresh_transcript(&state, 40));
        state.switch_conversation(0);
        state.sync_chat_lines(40);
        assert_eq!(state.rendered_lines_cache, fresh_transcript(&state, 40));
    }

    /// The busy indicator is appended every frame; it must replace the
    /// previous frame's, not pile up behind the cached message rows.
    #[test]
    fn busy_indicator_rows_do_not_accumulate_across_frames() {
        let mut state = AgentChatState::new();
        let conv_id = state.active_conversation_id().to_string();
        state.add_user_message("question");
        state.append_stream_chunk_to(&conv_id, "partial answer");
        state.conversations[state.active_conv].is_streaming = true;
        let area = Rect::new(0, 0, 40, 30);
        let theme = Theme::builtin_default();
        let mut rows = Vec::new();
        for _ in 0..3 {
            let mut buf = RataBuf::empty(area);
            state.render_conversation(area, &mut buf, &theme, &Pictures::off());
            rows.push(state.rendered_lines_cache.len());
        }
        let messages = fresh_transcript(&state, 39).len();
        assert_eq!(rows, vec![messages + 1; 3], "one spinner row per frame");
        assert!(state.rendered_lines_cache.last().unwrap().0.contains("Writing..."));
        assert_eq!(state.line_cache.lines.len(), state.rendered_lines_cache.len());

        state.conversations[state.active_conv].is_streaming = false;
        let mut buf = RataBuf::empty(area);
        state.render_conversation(area, &mut buf, &theme, &Pictures::off());
        assert_eq!(state.rendered_lines_cache, fresh_transcript(&state, 39));
    }

    /// Select every row of the active transcript and copy it.
    fn copy_whole_transcript(state: &mut AgentChatState, width: usize) -> String {
        state.sync_chat_lines(width);
        let last = state.rendered_lines_cache.len() - 1;
        let end = state.rendered_lines_cache[last].0.chars().count();
        state.text_sel_anchor = Some((0, 0));
        state.text_sel_end = Some((last, end));
        state.selected_chat_text().unwrap()
    }

    /// A shell command the panel wraps over several rows copies as the one
    /// line the agent wrote, without the code block's screen indent; real
    /// line breaks between commands stay.
    #[test]
    fn copying_a_wrapped_command_gives_back_one_line() {
        let mut state = AgentChatState::new();
        let conv_id = state.active_conversation_id().to_string();
        let command = "cargo test -p gaviero-core --features api-embedders -- --nocapture C:\\Users\\someone\\work\\repo";
        state.append_stream_chunk_to(
            &conv_id,
            &format!("Run:\n\n```powershell\n{command}\ncargo build\n```\n"),
        );
        let copied = copy_whole_transcript(&mut state, 24);
        assert!(
            state.rendered_lines_cache.len() > 6,
            "the command must wrap at this width: {:?}",
            state.rendered_lines_cache
        );
        assert!(
            copied.lines().any(|l| l == command),
            "copied text lost the command as one line:\n{copied}"
        );
        assert!(copied.lines().any(|l| l == "cargo build"), "{copied}");
    }

    /// A click on any column of a code block's `[copy]` label yields the
    /// block's source; a selection copy leaves the header row out.
    #[test]
    fn the_copy_button_copies_the_block_and_selection_copy_skips_it() {
        let mut state = AgentChatState::new();
        let conv_id = state.active_conversation_id().to_string();
        let command = "cargo test -p gaviero-core --features api-embedders -- --nocapture";
        state.append_stream_chunk_to(&conv_id, &format!("Run:\n\n```powershell\n{command}\n```\n"));
        state.conv_area_cache = Some(Rect::new(0, 0, 25, 40));
        state.scroll_offset = 0;
        state.sync_chat_lines(24);
        let (row, button) = state
            .line_cache
            .lines
            .iter()
            .enumerate()
            .find_map(|(i, (_, _, copy))| copy.button.clone().map(|b| (i, b)))
            .expect("the code block has a copy button");
        assert_eq!(button.text, command);
        for col in button.start..button.start + button.len {
            assert_eq!(state.copy_button_at(col as u16, row as u16), Some(command));
        }
        assert_eq!(state.copy_button_at(button.start as u16 - 1, row as u16), None);
        assert_eq!(state.copy_button_at(button.start as u16, row as u16 + 1), None);

        let copied = copy_whole_transcript(&mut state, 24);
        assert!(
            !copied.contains(crate::panels::chat_markdown::COPY_BUTTON_LABEL),
            "{copied}"
        );
        assert!(copied.contains(&format!("Run:\n\n{command}")), "{copied}");
    }

    #[test]
    fn a_click_opens_and_closes_a_long_tool_call() {
        let mut state = AgentChatState::new();
        let conv_id = state.active_conversation_id().to_string();
        let command = format!("cargo test -p gaviero-tui -- {}", "word ".repeat(30).trim_end());
        state.append_stream_chunk_to(&conv_id, "Running the tests.");
        state.add_tool_call_to(&conv_id, &format!("Bash: {command}"));
        state.sync_chat_lines(40);
        let marker_row = |state: &AgentChatState| {
            state
                .rendered_lines_cache
                .iter()
                .position(|(text, _)| text.contains("[Bash: "))
                .expect("the marker is in the transcript")
        };
        let closed_rows = state.rendered_lines_cache.len();
        let row = marker_row(&state);
        assert!(state.rendered_lines_cache[row].0.starts_with("▸ "));
        assert!(!state.toggle_marker_at(row - 1), "a prose row is no marker");

        assert!(state.toggle_marker_at(row));
        state.sync_chat_lines(40);
        let row = marker_row(&state);
        assert!(state.rendered_lines_cache[row].0.starts_with("▾ "));
        assert!(state.rendered_lines_cache.len() > closed_rows + 1);
        let shown: String = state.rendered_lines_cache[row..]
            .iter()
            .map(|(text, _)| text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(shown.contains("word word]"), "the whole command is shown: {shown}");

        // A click on any row of the open marker closes it again.
        assert!(state.toggle_marker_at(row + 2));
        state.sync_chat_lines(40);
        assert_eq!(state.rendered_lines_cache.len(), closed_rows);

        // Browse mode's → / ← open and close every long marker of a message.
        let msg = state.rendered_lines_cache[marker_row(&state)].1.unwrap();
        assert_eq!(state.set_markers_open(msg, true), 1);
        state.sync_chat_lines(40);
        assert!(state.rendered_lines_cache.len() > closed_rows + 1);
        assert_eq!(state.set_markers_open(msg, true), 0, "already open");
        assert_eq!(state.set_markers_open(msg, false), 1);
        state.sync_chat_lines(40);
        assert_eq!(state.rendered_lines_cache.len(), closed_rows);
    }

    #[test]
    fn chat_link_at_finds_file_refs_in_replies_only() {
        let mut state = AgentChatState::new();
        let conv_id = state.active_conversation_id().to_string();
        state.add_user_message("look at src/main.rs:3");
        state.append_stream_chunk_to(&conv_id, "See `src/lib.rs:12` now.");
        state.conv_area_cache = Some(Rect::new(0, 0, 40, 20));
        state.scroll_offset = 0;
        state.sync_chat_lines(39);
        let row_of = |needle: &str| {
            state
                .rendered_lines_cache
                .iter()
                .position(|(text, _)| text.contains(needle))
                .unwrap_or_else(|| panic!("{needle:?} not in the transcript"))
        };
        let reply = row_of("See ");
        // "See " is 4 columns.
        assert_eq!(state.link_at(4, reply as u16), Some("src/lib.rs#L12"));
        assert_eq!(state.link_at(16, reply as u16), Some("src/lib.rs#L12"));
        assert_eq!(state.link_at(3, reply as u16), None);
        assert_eq!(state.link_at(20, reply as u16), None);
        assert_eq!(state.link_at_text_pos(reply, 4), Some("src/lib.rs#L12"));
        let prompt = row_of("look at");
        assert_eq!(
            (0..40).find_map(|col| state.link_at(col, prompt as u16)),
            None,
            "the user's own prompt is not linked"
        );
        assert_eq!(state.link_at(4, 30), None, "outside the conversation area");
    }

    /// Wrapped prose and wrapped user prompts rejoin too.
    #[test]
    fn copying_wrapped_prose_rejoins_the_rows() {
        let mut state = AgentChatState::new();
        let conv_id = state.active_conversation_id().to_string();
        let prompt = "please run the whole test suite and report what fails";
        state.add_user_message(prompt);
        state.append_stream_chunk_to(
            &conv_id,
            "- a list item long enough to wrap onto a hanging indent row",
        );
        let copied = copy_whole_transcript(&mut state, 20);
        assert!(copied.contains(prompt), "{copied}");
        assert!(
            copied.contains("• a list item long enough to wrap onto a hanging indent row"),
            "{copied}"
        );
    }
}
