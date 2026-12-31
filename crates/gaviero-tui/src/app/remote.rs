//! Remote-control reducers and per-entity freshness state (Plan A units
//! A3/A4). Desktop input handlers and `Event::RemoteCommand` both resolve
//! to the same reducers — one implementation of each mutation's semantics
//! (invariant 3). Reducers validate freshness tokens (§4.8), perform
//! exactly one state transition, bump the affected entity's revision, and
//! push semantic outbound frames into [`RemoteState`] for the projection
//! layer to drain. They never perform network I/O.

use std::collections::HashMap;

use gaviero_remote::dto::{
    AnsweredBy, CommandStatus, ErrorCode, PermissionGrant, PermissionOutcome, ReviewActionKind,
};
use gaviero_remote::envelope::{
    ClientEnvelope, ClientFrame, CommandError, CommandResult, PermissionClosed, ServerFrame,
};

use crate::app::App;
use crate::app::completion::{self, CompletionSource};
use crate::panels::agent_chat::{PermissionAnswerError, RemoteAskAnswers, SlashOrigin};

/// Remote slash-command policy (Plan §5.1). The server owns this
/// allow-list; `hello.allowed_slash_commands` / `hello.confirm_required`
/// are derived from these constants. Unknown or denied commands return
/// `slash_not_allowed` and are never forwarded to the agent.
pub const REMOTE_ALLOWED_SLASH: &[&str] = &[
    "/model",
    "/thinking",
    "/effort",
    "/compact",
    "/context",
    "/inject",
    "/no-inject",
    "/reset",
    "/clear",
    "/keep",
    "/handoff",
    "/rename",
    "/namespace",
    "/ns",
    "/autoapprove",
    "/yolo",
    "/workspace",
    "/ws",
    "/lite",
    "/minimal",
    "/help",
    "/skills",
    "/mcp",
];

/// Destructive or approval-bypassing commands require `confirmed: true`.
pub const REMOTE_CONFIRM_REQUIRED: &[&str] =
    &["/autoapprove", "/yolo", "/reset", "/clear", "/handoff"];

/// First whitespace-delimited token of a slash line. Preserves the desktop
/// parser's token boundary — `/modelx` does not match `/model`.
pub fn slash_command_token(line: &str) -> &str {
    line.split_whitespace().next().unwrap_or("")
}

/// A rejected command: maps directly onto `command_error`.
#[derive(Debug, Clone)]
pub struct CommandFailure {
    pub code: ErrorCode,
    pub message: String,
}

impl CommandFailure {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// What the background bootstrap (Plan C §2.2) reported, for `/remote`.
#[derive(Debug, Default)]
pub enum RemoteStatus {
    /// Bootstrap still running (or never spawned in tests).
    #[default]
    Pending,
    Running(Box<crate::app::remote_setup::RemoteStarted>),
    Unavailable(crate::app::remote_setup::RemoteUnavailable),
}

/// Controller-side remote state: the global snapshot generation, per-
/// proposal freshness tokens, and the outbound frame buffer the projection
/// layer drains after each `handle_event` pass (A4).
pub struct RemoteState {
    /// Sidecar hub handle once the server is running (the bootstrap task
    /// delivers it via `Event::RemoteStarted`). `try_send` only from the
    /// event loop (invariant 11).
    pub handle: Option<gaviero_remote::server::RemoteHandle>,
    /// Last bootstrap outcome, rendered by `/remote`.
    pub status: RemoteStatus,
    /// `remote.maxPromptBytes` (§5.2); set from settings when the sidecar
    /// is configured (A6). Default mirrors the wire default.
    pub max_prompt_bytes: usize,
    /// Global snapshot generation (§4.1). Ordering/staleness display only —
    /// never a command precondition.
    pub revision: u64,
    /// Set when outbound delivery must fall back to a fresh snapshot
    /// (hub channel full, or state changed without a per-event frame).
    pub snapshot_dirty: bool,
    /// Per-proposal freshness tokens (§4.8). A proposal not present has
    /// revision 1 (creation).
    proposal_revisions: HashMap<u64, u64>,
    /// Semantic outbound frames produced by reducers this event-loop pass.
    /// Drained (stamped with `revision`, forwarded to the hub) by the A4
    /// projection layer.
    pub pending_frames: Vec<ServerFrame>,
    /// `conv_revision` values as last projected — the pump's change sweep.
    pub projected_conv_revisions: HashMap<String, u64>,
    /// Active conversation id as last projected.
    pub projected_active_id: Option<String>,
    /// Whether a remote client is currently connected (status display).
    pub client_connected: bool,
}

impl Default for RemoteState {
    fn default() -> Self {
        Self {
            handle: None,
            status: RemoteStatus::Pending,
            max_prompt_bytes: 128 * 1024,
            revision: 0,
            snapshot_dirty: false,
            proposal_revisions: HashMap::new(),
            pending_frames: Vec::new(),
            projected_conv_revisions: HashMap::new(),
            projected_active_id: None,
            client_connected: false,
        }
    }
}

/// On-demand screen projection. Mobile selection never changes desktop focus.
/// With `history` (1.7 `shell_history`), also the selected tab's recent
/// shell-history commands, oldest first — the phone edits and recalls in its
/// own input box, so it needs the list ↑ would walk at the desktop prompt.
/// The tab a `request_terminals` shows: the requested one while it exists,
/// else the first.
fn selected_terminal(
    manager: &gaviero_core::terminal::TerminalManager,
    requested: Option<u64>,
) -> Option<gaviero_core::terminal::TerminalId> {
    requested
        .map(gaviero_core::terminal::TerminalId::from_raw)
        .filter(|id| manager.instance(*id).is_some())
        .or_else(|| manager.tab_order().first().copied())
}

/// Restored tabs are lazy: their shell starts when the desktop first focuses
/// them. A phone viewing one starts it here (without moving desktop focus),
/// so the client mirrors a live prompt instead of a dead blank screen, and
/// its first input reaches a shell that is already up rather than racing the
/// shell's startup handshake.
fn start_selected_terminal(app: &mut App, requested: Option<u64>) -> Result<(), CommandFailure> {
    let Some(id) = selected_terminal(&app.terminal_manager, requested) else {
        return Ok(());
    };
    app.terminal_manager.ensure_spawned(id).map_err(|e| {
        CommandFailure::new(ErrorCode::InternalError, format!("unable to start the shell: {e:#}"))
    })
}

fn terminal_snapshot(app: &App, requested: Option<u64>, history: Option<u32>) -> serde_json::Value {
    let manager = &app.terminal_manager;
    let selected = selected_terminal(manager, requested);
    let tabs: Vec<_> = manager
        .tab_order()
        .iter()
        .filter_map(|id| {
            manager.instance(*id).map(|inst| {
                serde_json::json!({
                    "id": id.raw(),
                    "title": if inst.title.is_empty() {
                        inst.shell_config.shell_path.to_string_lossy().into_owned()
                    } else { inst.title.clone() },
                    "cwd": inst.cwd.to_string_lossy(),
                    "spawned": inst.spawned,
                })
            })
        })
        .collect();
    let screen = selected.and_then(|id| manager.instance(id)).map(|inst| {
        let mut screen = inst.screen().clone();
        screen.set_scrollback(0);
        let contents: String = screen.contents().chars().take(16384).collect();
        serde_json::json!({ "text": contents, "rows": inst.rows, "cols": inst.cols })
    });
    // Workspace roots with the explorer's labels, so a client can show cwds
    // and prompt paths relative to them. Display-only; never used to resolve.
    let roots: Vec<_> = crate::app::remote_files::labelled_roots(app)
        .into_iter()
        .map(|(label, path)| {
            serde_json::json!({ "label": label, "path": path.to_string_lossy() })
        })
        .collect();
    let mut result = serde_json::json!({
        "terminals": tabs,
        "selected_id": selected.map(|id| id.raw()),
        "screen": screen,
        "roots": roots,
    });
    if let Some(limit) = history {
        let commands = selected
            .and_then(|id| manager.instance(id))
            .map(|inst| inst.recent_commands(limit.clamp(1, 500) as usize))
            .unwrap_or_default();
        result["history"] = serde_json::json!(commands);
    }
    result
}

/// Most output bytes one `request_swarm` reply carries: the newest ones.
const SWARM_OUTPUT_BYTES: usize = 64 * 1024;

/// The SWARM panel's run as the phone shows it (1.10 `swarm_activity`): the
/// header and agent table the desktop draws, plus one agent's output. The
/// phone picks its agent with `agent_id`; the desktop selection never moves.
/// `output_token` names output the phone already has, so a poll of an idle
/// agent sends no lines.
fn swarm_snapshot(
    app: &App,
    agent_id: Option<&str>,
    output_token: Option<&str>,
) -> serde_json::Value {
    use gaviero_core::swarm::models::AgentStatus;
    use gaviero_core::types::ModelTier;

    let dash = &app.swarm_dashboard;
    if !dash.has_run() {
        return serde_json::json!({ "run": null, "selected_id": null, "output": null });
    }
    let agents: Vec<_> = dash
        .agents
        .iter()
        .map(|agent| {
            let (status, error) = match &agent.status {
                AgentStatus::Pending => ("queued", None),
                AgentStatus::Running => ("running", None),
                AgentStatus::Completed => ("completed", None),
                AgentStatus::Failed(e) => ("failed", Some(e.clone())),
            };
            serde_json::json!({
                "id": agent.id,
                "status": status,
                "error": error,
                "detail": agent.detail.replace(['\n', '\r'], " "),
                "tier": agent.model_tier.map(|t| match t {
                    ModelTier::Cheap => "cheap",
                    ModelTier::Expensive => "expensive",
                }),
                "backend": agent.backend,
                "elapsed_ms": agent.elapsed().map(|d| d.as_millis() as u64),
                "branch": agent.branch,
                "modified_files": agent.modified_files,
            })
        })
        .collect();
    let counts = dash.counts();
    let run = serde_json::json!({
        "run_id": dash.run_id,
        "script": dash.script_label,
        "phase": dash.phase,
        "running": dash.running,
        "tier_current": dash.tier_current,
        "tier_total": dash.tier_total,
        "cost_usd": dash.estimated_cost_usd,
        "message": dash.status_message,
        "counts": {
            "running": counts.running,
            "queued": counts.queued,
            "done": counts.done,
            "failed": counts.failed,
        },
        "agents": agents,
    });

    let selected = agent_id
        .and_then(|id| dash.agents.iter().find(|a| a.id == id))
        .or_else(|| dash.agents.get(dash.scroll.selected))
        .or_else(|| dash.agents.first());
    let output = selected.map(|agent| {
        let token = format!("{}:{}", dash.run_id, agent.revision());
        if output_token == Some(token.as_str()) {
            return serde_json::json!({
                "agent_id": agent.id,
                "token": token,
                "unchanged": true,
            });
        }
        let (lines, truncated) = output_tail(&agent.activity, SWARM_OUTPUT_BYTES);
        serde_json::json!({
            "agent_id": agent.id,
            "token": token,
            "unchanged": false,
            "lines": lines,
            "truncated": truncated,
        })
    });
    serde_json::json!({
        "run": run,
        "selected_id": selected.map(|a| a.id.clone()),
        "output": output,
    })
}

/// The newest activity lines that fit in `budget` bytes, oldest first. The
/// oldest kept line loses its head when it does not fit whole.
fn output_tail(
    activity: &[crate::panels::swarm_dashboard::ActivityLine],
    budget: usize,
) -> (Vec<serde_json::Value>, bool) {
    use crate::panels::swarm_dashboard::ActivityKind;
    let mut lines = Vec::new();
    let mut left = budget;
    let mut truncated = false;
    for line in activity.iter().rev() {
        if left == 0 {
            truncated = true;
            break;
        }
        let text = if line.text.len() <= left {
            line.text.as_str()
        } else {
            truncated = true;
            let mut cut = line.text.len() - left;
            while !line.text.is_char_boundary(cut) {
                cut += 1;
            }
            &line.text[cut..]
        };
        left -= text.len();
        let kind = match line.kind {
            ActivityKind::Text => "text",
            ActivityKind::ToolCall => "tool_call",
            ActivityKind::Status => "status",
            ActivityKind::FileChange => "file_change",
        };
        lines.push(serde_json::json!({ "kind": kind, "text": text }));
    }
    lines.reverse();
    (lines, truncated)
}

/// `@` completion for the phone composer: the same file list and matcher
/// as the desktop popup, so an accepted path resolves in `send_prompt`.
fn file_completions(
    app: &mut App,
    query: &str,
    limit: Option<u32>,
) -> Result<serde_json::Value, CommandFailure> {
    if query.len() > 1024 {
        return Err(CommandFailure::new(
            ErrorCode::InvalidPayload,
            "completion query exceeds 1024 bytes",
        ));
    }
    let limit = limit.unwrap_or(10).clamp(1, 50) as usize;
    completion::ensure_list(app, CompletionSource::WORKSPACE_FILES, query);
    let files = app.completion_list.paths();
    let matches = crate::panels::agent_chat::match_file_paths(files, query, limit);
    Ok(serde_json::json!({ "query": query, "files": matches }))
}

/// `$` completion for the phone composer (1.8): the same catalog, matcher and
/// insertion text as the desktop popup, so an accepted skill resolves in
/// `send_prompt`. Names and descriptions only — never skill bodies.
fn skill_completions(
    app: &App,
    query: &str,
    limit: Option<u32>,
) -> Result<serde_json::Value, CommandFailure> {
    if query.len() > 1024 {
        return Err(CommandFailure::new(
            ErrorCode::InvalidPayload,
            "completion query exceeds 1024 bytes",
        ));
    }
    let limit = limit.unwrap_or(10).clamp(1, 50) as usize;
    let repo_id = crate::app::side_panel::skill_completion_repo_id(app);
    let skills: Vec<_> = crate::panels::agent_chat::match_skills(
        &app.skill_catalog,
        query,
        repo_id.as_deref(),
        limit,
    )
    .into_iter()
    .map(|(insert, skill)| {
        let mut entry = serde_json::json!({
            "insert": insert,
            "name": skill.name,
            "description": skill.description,
        });
        if let Some(hint) = &skill.argument_hint {
            entry["argument_hint"] = serde_json::json!(hint);
        }
        entry
    })
    .collect();
    Ok(serde_json::json!({ "query": query, "skills": skills }))
}

impl RemoteState {
    /// Current freshness token for a proposal.
    pub fn proposal_revision(&self, proposal_id: u64) -> u64 {
        self.proposal_revisions
            .get(&proposal_id)
            .copied()
            .unwrap_or(1)
    }

    /// Bump a proposal's token in the same transition that mutated it.
    pub fn bump_proposal_revision(&mut self, proposal_id: u64) -> u64 {
        let entry = self.proposal_revisions.entry(proposal_id).or_insert(1);
        *entry += 1;
        *entry
    }

    /// A proposal left the open set (finalized): its token is retired.
    pub fn retire_proposal(&mut self, proposal_id: u64) {
        self.proposal_revisions.remove(&proposal_id);
    }

    /// Any externally-visible mutation bumps the global generation.
    pub fn bump_global(&mut self) -> u64 {
        self.revision += 1;
        self.revision
    }

    pub fn push_frame(&mut self, frame: ServerFrame) {
        self.pending_frames.push(frame);
    }
}

// ── Command dispatch (§4.4) ─────────────────────────────────────────

/// Route one decoded, deduplicated, rate-limited client command through
/// the shared reducers. Emits exactly one terminal `command_result` or
/// `command_error` into the pending buffer, plus any post-mutation frames.
pub fn handle_remote_command(app: &mut App, envelope: ClientEnvelope, max_prompt_bytes: usize) {
    let command_id = envelope.command_id;
    let outcome: Result<(CommandStatus, Option<serde_json::Value>), CommandFailure> =
        match envelope.frame {
            // The hub already rejects repeated client_hello; defensive.
            ClientFrame::ClientHello(_) => Err(CommandFailure::new(
                ErrorCode::InvalidPayload,
                "unexpected client_hello",
            )),
            ClientFrame::SendPrompt(p) => {
                apply_remote_prompt(app, &p.conv_id, &p.text, max_prompt_bytes).map(|turn_id| {
                    (
                        CommandStatus::Accepted,
                        Some(serde_json::json!({ "turn_id": turn_id })),
                    )
                })
            }
            ClientFrame::Slash(s) => apply_remote_slash(app, &s.conv_id, &s.line, s.confirmed)
                .map(|()| (CommandStatus::Completed, None)),
            ClientFrame::PermissionDecision(d) => {
                match (d.answers.as_deref(), d.typed_answers.as_deref()) {
                    // 1.13: typed answers ride with the option indices, one
                    // group per question, never alone.
                    (None, Some(_)) => Err(CommandFailure::new(
                        ErrorCode::InvalidPayload,
                        "typed_answers requires answers",
                    )),
                    (answers, typed) => apply_permission_decision(
                        app,
                        &d.request_id,
                        d.allow,
                        answers.map(|selected| RemoteAskAnswers { selected, typed }),
                        d.message.as_deref(),
                        d.grant,
                        AnsweredBy::Remote,
                    ),
                }
                .map(|_| (CommandStatus::Completed, None))
            }
            ClientFrame::ReviewAction(r) => apply_review_action(
                app,
                r.proposal_id,
                r.proposal_revision,
                r.action,
                r.hunk_index,
            )
            .map(|()| (CommandStatus::Completed, None)),
            ClientFrame::NewConversation {} => apply_new_conversation(app).map(|conv_id| {
                (
                    CommandStatus::Completed,
                    Some(serde_json::json!({ "conv_id": conv_id })),
                )
            }),
            ClientFrame::SwitchConversation(c) => apply_switch_conversation(app, &c.conv_id)
                .map(|()| (CommandStatus::Completed, None)),
            ClientFrame::RenameConversation(r) => {
                apply_rename_conversation(app, &r.conv_id, r.conv_revision, &r.title)
                    .map(|()| (CommandStatus::Completed, None))
            }
            ClientFrame::ResetConversation(r) => {
                apply_reset_conversation(app, &r.conv_id, r.conv_revision)
                    .map(|()| (CommandStatus::Completed, None))
            }
            ClientFrame::Interrupt(i) => apply_interrupt(app, &i.conv_id, i.turn_id.as_deref())
                .map(|()| (CommandStatus::Completed, None)),
            ClientFrame::RequestSnapshot {} => {
                app.remote.snapshot_dirty = true;
                Ok((CommandStatus::Completed, None))
            }
            ClientFrame::RequestTerminals(r) => start_selected_terminal(app, r.terminal_id).map(|()| {
                (
                    CommandStatus::Completed,
                    Some(terminal_snapshot(app, r.terminal_id, r.history)),
                )
            }),
            ClientFrame::TerminalInput(input) => {
                if input.text.is_empty() || input.text.len() > 4096 {
                    Err(CommandFailure::new(
                        ErrorCode::InvalidPayload,
                        "shell input must contain 1-4096 UTF-8 bytes",
                    ))
                } else {
                    app.terminal_manager
                        .write_input_to(
                            gaviero_core::terminal::TerminalId::from_raw(input.terminal_id),
                            input.text.as_bytes(),
                        )
                        .map(|()| (CommandStatus::Completed, None))
                        .map_err(|e| CommandFailure::new(ErrorCode::InvalidPayload, e.to_string()))
                }
            }
            ClientFrame::RequestFileCompletions(r) => file_completions(app, &r.query, r.limit)
                .map(|result| (CommandStatus::Completed, Some(result))),
            ClientFrame::RequestSkillCompletions(r) => skill_completions(app, &r.query, r.limit)
                .map(|result| (CommandStatus::Completed, Some(result))),
            // 1.10 (`swarm_activity`): read-only view of the SWARM panel.
            ClientFrame::RequestSwarm(r) => Ok((
                CommandStatus::Completed,
                Some(swarm_snapshot(
                    app,
                    r.agent_id.as_deref(),
                    r.output_token.as_deref(),
                )),
            )),
            // 1.3 (`file_browser`): read-only workspace browsing.
            ClientFrame::ListDirectory(r) => {
                crate::app::remote_files::list_directory(app, r.path.as_deref())
                    .map(|result| (CommandStatus::Completed, Some(result)))
            }
            ClientFrame::ReadFile(r) => crate::app::remote_files::read_file(app, &r.path)
                .map(|result| (CommandStatus::Completed, Some(result))),
            ClientFrame::TurnReviewAction(a) => {
                apply_turn_review_action(app, &a).map(|()| (CommandStatus::Completed, None))
            }
            ClientFrame::RequestMessages(r) => {
                // 1.1 `latest_page`: an absent cursor means the newest page.
                crate::app::projection::build_message_page(app, &r.conv_id, r.before_seq, r.limit)
                    .map(|page| {
                        app.remote.push_frame(ServerFrame::MessagePage(page));
                        (CommandStatus::Completed, None)
                    })
            }
            ClientFrame::RequestProposal(r) => {
                crate::app::projection::build_proposal_detail(app, r.proposal_id).map(|event| {
                    app.remote.push_frame(ServerFrame::ProposalDetail(event));
                    (CommandStatus::Completed, None)
                })
            }
        };
    match outcome {
        Ok((status, result)) => {
            app.remote
                .push_frame(ServerFrame::CommandResult(CommandResult {
                    command_id,
                    status,
                    result,
                }));
        }
        Err(failure) => {
            app.remote
                .push_frame(ServerFrame::CommandError(CommandError {
                    command_id,
                    code: failure.code,
                    message: failure.message,
                }));
        }
    }
}

// ── Permission decisions (§2.2 / §5.3) ──────────────────────────────

/// What a validated `grant` records once the request is answered.
enum StandingGrant {
    /// A `session_allowed_tools` rule (`a` / `A`).
    Session(String),
    /// A `turn_allowed_tools` rule (`mcp_server_turn`).
    Turn(String),
    /// `turn_allow_all` (`p`).
    TurnAll,
}

/// Shared permission reducer. Both the desktop y/n keys and remote
/// `permission_decision` land here; first valid writer wins, the loser
/// finds no parked request (`stale_request`), and every close emits one
/// `permission_closed` with `answered_by`.
///
/// `grant` (1.4, widened in 1.6) also records a standing allow — this tool
/// or its MCP server for the session, the MCP server or everything until the
/// conversation's next prompt; it is checked before the request is consumed,
/// so an invalid grant leaves the request parked.
pub fn apply_permission_decision(
    app: &mut App,
    request_id: &str,
    allow: bool,
    answers: Option<RemoteAskAnswers<'_>>,
    message: Option<&str>,
    grant: Option<PermissionGrant>,
    answered_by: AnsweredBy,
) -> Result<PermissionClosed, CommandFailure> {
    // Deny note hygiene (§5.3): size-limited, control-character filtered,
    // never reaches tool input.
    let message = message.map(|m| {
        m.chars()
            .filter(|c| !c.is_control() || *c == '\n')
            .take(2_000)
            .collect::<String>()
    });
    // Typed answers (1.13) get the same hygiene, on one line: each becomes
    // only its question's answer text, like the desktop's typed row.
    let typed: Option<Vec<String>> = answers.and_then(|a| a.typed).map(|typed| {
        typed
            .iter()
            .map(|text| {
                text.chars()
                    .filter_map(|c| match c {
                        '\n' | '\r' | '\t' => Some(' '),
                        c if c.is_control() => None,
                        c => Some(c),
                    })
                    .take(2_000)
                    .collect()
            })
            .collect()
    });
    let answers = answers.map(|a| RemoteAskAnswers {
        selected: a.selected,
        typed: typed.as_deref(),
    });

    let Some(idx) = app.chat_state.find_permission_conv(request_id) else {
        return Err(CommandFailure::new(
            ErrorCode::StaleRequest,
            "no pending permission with that id — the other side answered first",
        ));
    };
    // Resolved before the request is consumed so a refused grant leaves it
    // parked. Each check is the predicate the desktop overlay offers the key
    // by (`projection::permission_grants_offered` lists the same ones).
    let standing = match grant {
        None => None,
        Some(_) if !allow => {
            return Err(CommandFailure::new(
                ErrorCode::InvalidPayload,
                "grant is only valid with allow",
            ));
        }
        Some(grant) => {
            let pending = app.chat_state.conversations[idx]
                .pending_permission
                .as_ref();
            let standing = match grant {
                PermissionGrant::ToolSession => pending
                    .and_then(|p| p.session_rule(false))
                    .map(StandingGrant::Session),
                PermissionGrant::McpServerSession => pending
                    .and_then(|p| p.session_rule(true))
                    .map(StandingGrant::Session),
                PermissionGrant::McpServerTurn => {
                    app.chat_state.turn_grant_rule_at(idx).map(StandingGrant::Turn)
                }
                PermissionGrant::TurnAll => pending
                    .is_some_and(|p| p.turn_allow_all_offered())
                    .then_some(StandingGrant::TurnAll),
            };
            let Some(standing) = standing else {
                return Err(CommandFailure::new(
                    ErrorCode::InvalidPayload,
                    "this request does not offer that grant",
                ));
            };
            Some(standing)
        }
    };
    match app
        .chat_state
        .respond_permission_at(idx, allow, answers, message.as_deref())
    {
        Ok(info) => {
            match standing {
                None => {}
                Some(StandingGrant::Session(rule)) => {
                    tracing::info!("Permission rule '{rule}' granted for the session");
                    app.chat_state.grant_for_session_at(idx, rule);
                }
                Some(StandingGrant::Turn(rule)) => {
                    tracing::info!("Permission rule '{rule}' granted for the rest of the prompt");
                    app.chat_state.grant_for_turn_at(idx, rule);
                }
                Some(StandingGrant::TurnAll) => {
                    tracing::info!("Every permission granted for the rest of the prompt");
                    app.chat_state.grant_turn_all_at(idx);
                }
            }
            let closed = PermissionClosed {
                conv_id: info.conv_id,
                request_id: info.request_id,
                outcome: if info.allowed {
                    PermissionOutcome::Allowed
                } else {
                    PermissionOutcome::Denied
                },
                answered_by,
            };
            app.remote
                .push_frame(ServerFrame::PermissionClosed(closed.clone()));
            app.remote.bump_global();
            Ok(closed)
        }
        Err(PermissionAnswerError::NoPending) => Err(CommandFailure::new(
            ErrorCode::StaleRequest,
            "no pending permission with that id — the other side answered first",
        )),
        Err(PermissionAnswerError::Invalid(reason)) => {
            Err(CommandFailure::new(ErrorCode::InvalidPayload, reason))
        }
    }
}

/// Desktop wrapper: answer the ACTIVE conversation's pending permission
/// through the shared reducer so the close is projected with
/// `answered_by: desktop`.
pub fn desktop_answer_active_permission(app: &mut App, allow: bool) {
    let Some(request_id) = app
        .chat_state
        .active_conversation()
        .pending_permission
        .as_ref()
        .map(|p| p.request_id.clone())
    else {
        return;
    };
    let _ = apply_permission_decision(
        app,
        &request_id,
        allow,
        None,
        None,
        None,
        AnsweredBy::Desktop,
    );
}

// ── Conversation commands (§4.4 / §4.8) ─────────────────────────────

pub fn apply_switch_conversation(app: &mut App, conv_id: &str) -> Result<(), CommandFailure> {
    let Some(idx) = app.chat_state.find_conv_idx(conv_id) else {
        return Err(CommandFailure::new(
            ErrorCode::UnknownConversation,
            "unknown conversation",
        ));
    };
    app.chat_state.switch_conversation(idx);
    app.remote.bump_global();
    app.remote.snapshot_dirty = true;
    Ok(())
}

pub fn apply_new_conversation(app: &mut App) -> Result<String, CommandFailure> {
    app.chat_state.new_conversation();
    app.remote.bump_global();
    app.remote.snapshot_dirty = true;
    Ok(app.chat_state.active_conversation_id().to_string())
}

pub fn apply_rename_conversation(
    app: &mut App,
    conv_id: &str,
    conv_revision: u64,
    title: &str,
) -> Result<(), CommandFailure> {
    let Some(idx) = app.chat_state.find_conv_idx(conv_id) else {
        return Err(CommandFailure::new(
            ErrorCode::UnknownConversation,
            "unknown conversation",
        ));
    };
    let current = app.chat_state.conversations[idx].conv_revision;
    if conv_revision != current {
        return Err(CommandFailure::new(
            ErrorCode::StaleConversation,
            format!("conversation is at revision {current}"),
        ));
    }
    // Title hygiene (§5.2): no control characters, bounded length.
    let title: String = title
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect();
    if title.trim().is_empty() {
        return Err(CommandFailure::new(
            ErrorCode::InvalidPayload,
            "title must not be empty",
        ));
    }
    app.chat_state.conversations[idx].title = title;
    app.chat_state.conversations[idx].bump_revision();
    app.remote.bump_global();
    app.remote.snapshot_dirty = true;
    Ok(())
}

pub fn apply_reset_conversation(
    app: &mut App,
    conv_id: &str,
    conv_revision: u64,
) -> Result<(), CommandFailure> {
    let Some(idx) = app.chat_state.find_conv_idx(conv_id) else {
        return Err(CommandFailure::new(
            ErrorCode::UnknownConversation,
            "unknown conversation",
        ));
    };
    let current = app.chat_state.conversations[idx].conv_revision;
    if conv_revision != current {
        return Err(CommandFailure::new(
            ErrorCode::StaleConversation,
            format!("conversation is at revision {current}"),
        ));
    }
    app.chat_state.reset_conversation_at(idx);
    app.remote.bump_global();
    app.remote.snapshot_dirty = true;
    Ok(())
}

pub fn apply_interrupt(
    app: &mut App,
    conv_id: &str,
    _turn_id: Option<&str>,
) -> Result<(), CommandFailure> {
    if app.chat_state.find_conv_idx(conv_id).is_none() {
        return Err(CommandFailure::new(
            ErrorCode::UnknownConversation,
            "unknown conversation",
        ));
    }
    // Targets the NAMED conversation, not the active one — the §2.2
    // parameterization this command exists for.
    crate::app::side_panel::cancel_agent_conv(app, conv_id);
    app.remote.bump_global();
    Ok(())
}

// ── Prompt dispatch (§2.4) ──────────────────────────────────────────

pub fn apply_remote_prompt(
    app: &mut App,
    conv_id: &str,
    text: &str,
    max_prompt_bytes: usize,
) -> Result<String, CommandFailure> {
    if text.len() > max_prompt_bytes {
        return Err(CommandFailure::new(
            ErrorCode::TooLarge,
            format!("prompt exceeds {max_prompt_bytes} bytes"),
        ));
    }
    if text.trim().is_empty() {
        return Err(CommandFailure::new(
            ErrorCode::InvalidPayload,
            "prompt must not be empty",
        ));
    }
    let Some(idx) = app.chat_state.find_conv_idx(conv_id) else {
        return Err(CommandFailure::new(
            ErrorCode::UnknownConversation,
            "unknown conversation",
        ));
    };
    if app.chat_state.conversations[idx].is_streaming
        || app.chat_state.conversations[idx].has_running_background_agents()
    {
        return Err(CommandFailure::new(
            ErrorCode::ConversationStreaming,
            "conversation is already streaming",
        ));
    }
    if crate::app::turn_review::conv_has_pending_review(app, conv_id) {
        return Err(CommandFailure::new(
            ErrorCode::TurnReviewPending,
            "the previous turn's file changes await review — keep or revert them first",
        ));
    }
    // No desktop draft, no attachments, no one-shot auto-approve (§2.4);
    // the shared core still consumes lite/workspace/no-inject one-shots.
    let turn_id = crate::app::side_panel::dispatch_prompt_core(
        app,
        conv_id,
        text.to_string(),
        Vec::new(),
        false,
    )
    .map_err(|reason| CommandFailure::new(ErrorCode::InternalError, reason))?;
    app.remote.bump_global();
    Ok(turn_id)
}

// ── Turn review (1.2) ───────────────────────────────────────────────

/// Phone decision on a pending turn review. Whole-file and turn-level only.
/// A revert that would overwrite changes made after the turn is refused (the
/// confirmation for that is desktop-only).
pub fn apply_turn_review_action(
    app: &mut App,
    action: &gaviero_remote::envelope::TurnReviewAction,
) -> Result<(), CommandFailure> {
    use gaviero_remote::dto::TurnReviewActionKind as K;
    if !app
        .pending_turn_reviews
        .iter()
        .any(|r| r.set.turn_id == action.turn_id)
    {
        return Err(CommandFailure::new(
            ErrorCode::UnknownTurnReview,
            "no pending review for that turn — it was finalized already",
        ));
    }
    let kind = match action.action {
        K::KeepFile => "keep_file",
        K::RevertFile => "revert_file",
        K::KeepAll => "keep_all",
        K::RevertAll => "revert_all",
        K::Finalize => "finalize",
    };
    crate::app::turn_review::apply_remote_action(
        app,
        &action.turn_id,
        kind,
        action.path.as_deref(),
        action.folder.as_deref(),
    )
    .map_err(|reason| CommandFailure::new(ErrorCode::InvalidPayload, reason))
}

// ── Slash commands (§5.1) ───────────────────────────────────────────

pub fn apply_remote_slash(
    app: &mut App,
    conv_id: &str,
    line: &str,
    confirmed: bool,
) -> Result<(), CommandFailure> {
    let command = slash_command_token(line);
    if !REMOTE_ALLOWED_SLASH.contains(&command) {
        // Denied or unknown — never forwarded to the agent.
        return Err(CommandFailure::new(
            ErrorCode::SlashNotAllowed,
            format!("{command} is not available remotely"),
        ));
    }
    if REMOTE_CONFIRM_REQUIRED.contains(&command) && !confirmed {
        // Redacted audit trail: the command name is policy metadata, the
        // argument tail may hold user content.
        tracing::warn!(
            command,
            "remote confirm-required command without confirmation"
        );
        return Err(CommandFailure::new(
            ErrorCode::ConfirmRequired,
            format!("{command} requires confirmed: true"),
        ));
    }
    let Some(idx) = app.chat_state.find_conv_idx(conv_id) else {
        return Err(CommandFailure::new(
            ErrorCode::UnknownConversation,
            "unknown conversation",
        ));
    };
    if command == "/skills" {
        // Same catalog listing the desktop's bare `/skills` produces
        // (`side_panel::handle_skills_command`); semantic search stays
        // desktop-only for now (it spawns an embedder query).
        let listing = app.skill_catalog.report();
        app.chat_state.add_user_message_at(idx, line);
        app.chat_state.add_system_message_at(idx, &listing);
    } else if command == "/mcp" {
        app.chat_state.add_user_message_at(idx, line);
        let listing = super::commands::mcp_command_reply(app, line);
        app.chat_state.add_system_message_at(idx, &listing);
    } else if command == "/compact"
        && let crate::panels::agent_chat::CompactAction::Native(prompt) = app
            .chat_state
            .compact_action_at(idx, line.trim()["/compact".len()..].trim())
    {
        // Same as the desktop: the provider compacts its own session, sent
        // as a prompt with the prompt path's checks (busy, pending review).
        apply_remote_prompt(app, conv_id, &prompt, usize::MAX)?;
        return Ok(());
    } else {
        app.chat_state
            .apply_slash_line(idx, line, SlashOrigin::Remote);
    }
    app.remote.bump_global();
    app.remote.snapshot_dirty = true;
    Ok(())
}

// ── Review actions (§2.5 / §4.8) — ownership rule ───────────────────

/// Applies a hunk-level review action, resolving `proposal_id` to exactly
/// one owner: the open `DiffReviewState` if it holds that id, else the
/// gate copy. A remote action on a proposal that is not open on the
/// desktop never opens, closes, or refocuses any overlay.
pub fn apply_review_action(
    app: &mut App,
    proposal_id: u64,
    proposal_revision: u64,
    action: ReviewActionKind,
    hunk_index: Option<u32>,
) -> Result<(), CommandFailure> {
    let current = app.remote.proposal_revision(proposal_id);
    if proposal_revision != current {
        return Err(CommandFailure::new(
            ErrorCode::StaleProposal,
            format!("proposal {proposal_id} is at revision {current}"),
        ));
    }
    if matches!(
        action,
        ReviewActionKind::AcceptHunk | ReviewActionKind::RejectHunk
    ) && hunk_index.is_none()
    {
        return Err(CommandFailure::new(
            ErrorCode::InvalidPayload,
            "hunk_index is required for per-hunk actions",
        ));
    }

    // Owner 1: the open desktop overlay holds a local copy — mutate that
    // copy only (it is written back to the gate on finalize, preserving
    // the existing desktop contract).
    let overlay_owns = app
        .diff_review
        .as_ref()
        .is_some_and(|r| r.proposal.id == proposal_id);
    if overlay_owns {
        let review = app.diff_review.as_mut().expect("checked above");
        let hunk_count = review.proposal.structural_hunks.len();
        match action {
            ReviewActionKind::AcceptHunk | ReviewActionKind::RejectHunk => {
                let idx = hunk_index.expect("validated above") as usize;
                if idx >= hunk_count {
                    return Err(CommandFailure::new(
                        ErrorCode::InvalidHunk,
                        format!("hunk index {idx} out of range ({hunk_count} hunks)"),
                    ));
                }
                if action == ReviewActionKind::AcceptHunk {
                    review.accept_hunk(idx);
                } else {
                    review.reject_hunk(idx);
                }
            }
            ReviewActionKind::AcceptAll => review.accept_all(),
            ReviewActionKind::RejectAll => review.reject_all(),
            ReviewActionKind::Finalize => {
                // Same outcome as the desktop `f` key — this is the one
                // case where the overlay closes, because the proposal is
                // done (identical to a desktop finalize).
                crate::app::review::finalize_current_review(app);
                app.remote.retire_proposal(proposal_id);
                app.remote.bump_global();
                app.remote.snapshot_dirty = true;
                return Ok(());
            }
        }
        app.remote.bump_proposal_revision(proposal_id);
        app.remote.bump_global();
        app.remote.snapshot_dirty = true;
        return Ok(());
    }

    // Owner 2: the gate copy. Never touch desktop focus or overlays.
    let Ok(mut gate) = app.write_gate.try_lock() else {
        // The gate lock is held only for short synchronous sections; a
        // busy gate here is transient. Fail without mutation — the client
        // may retry with the same (still-valid) revision.
        return Err(CommandFailure::new(
            ErrorCode::InternalError,
            "write gate busy — retry",
        ));
    };
    let Some(proposal) = gate.get_proposal(proposal_id) else {
        return Err(CommandFailure::new(
            ErrorCode::UnknownProposal,
            "unknown proposal",
        ));
    };
    let hunk_count = proposal.structural_hunks.len();
    if proposal.status == gaviero_core::types::ProposalStatus::Superseded {
        return Err(CommandFailure::new(
            ErrorCode::StaleProposal,
            "proposal was superseded by a conflicting peer",
        ));
    }
    match action {
        ReviewActionKind::AcceptHunk | ReviewActionKind::RejectHunk => {
            let idx = hunk_index.expect("validated above") as usize;
            if idx >= hunk_count {
                return Err(CommandFailure::new(
                    ErrorCode::InvalidHunk,
                    format!("hunk index {idx} out of range ({hunk_count} hunks)"),
                ));
            }
            if action == ReviewActionKind::AcceptHunk {
                gate.accept_hunk(proposal_id, idx);
            } else {
                gate.reject_hunk(proposal_id, idx);
            }
            drop(gate);
        }
        ReviewActionKind::AcceptAll => {
            gate.accept_all(proposal_id);
            drop(gate);
        }
        ReviewActionKind::RejectAll => {
            gate.reject_all(proposal_id);
            drop(gate);
        }
        ReviewActionKind::Finalize => {
            // Assemble and apply from the gate's own copy — stale-disk,
            // deletion, and conflict/supersede semantics identical to the
            // desktop finalize path.
            let proposal = proposal.clone();
            drop(gate);
            crate::app::review::finalize_gate_proposal(app, proposal);
            app.remote.retire_proposal(proposal_id);
            app.remote.bump_global();
            app.remote.snapshot_dirty = true;
            return Ok(());
        }
    }
    app.remote.bump_proposal_revision(proposal_id);
    app.remote.bump_global();
    app.remote.snapshot_dirty = true;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gaviero_core::workspace::Workspace;
    use gaviero_remote::envelope::ServerFrame;

    use crate::app::App;
    use crate::event::Event;

    fn two_tab_app() -> (tempfile::TempDir, App) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".gaviero")).unwrap();
        std::fs::write(dir.path().join(".gaviero/settings.json"), "{}").unwrap();
        let ws = Workspace::single_folder(dir.path().to_path_buf());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(ws, tx);
        app.chat_state.new_conversation();
        assert_eq!(app.chat_state.active_conv, 1);
        (dir, app)
    }

    fn background_id(app: &App) -> String {
        app.chat_state.conversations[0].id.clone()
    }

    #[test]
    fn terminal_snapshot_selects_background_shell_without_changing_focus() {
        use gaviero_core::terminal::TerminalEvent;
        let (dir, mut app) = two_tab_app();
        let first = app.terminal_manager.create_tab_lazy(dir.path());
        let second = app.terminal_manager.create_tab_lazy(dir.path());
        app.terminal_manager
            .process_event(TerminalEvent::PtyOutput {
                id: second,
                data: "hello café".as_bytes().to_vec(),
            });
        let snapshot = terminal_snapshot(&app, Some(second.raw()), None);
        assert_eq!(snapshot["selected_id"], second.raw());
        assert_eq!(snapshot["terminals"].as_array().unwrap().len(), 2);
        assert_eq!(snapshot["screen"]["text"], "hello café");
        let roots = snapshot["roots"].as_array().unwrap();
        assert_eq!(roots.len(), 1);
        assert!(!roots[0]["label"].as_str().unwrap().is_empty());
        assert_eq!(roots[0]["path"], dir.path().to_string_lossy().as_ref());
        assert_eq!(app.terminal_manager.active_tab(), Some(first));
        app.terminal_manager.close_tab(second);
        assert_eq!(
            terminal_snapshot(&app, Some(second.raw()), None)["selected_id"],
            first.raw()
        );
        app.terminal_manager.close_tab(first);
        assert!(terminal_snapshot(&app, None, None)["selected_id"].is_null());
        // History only when asked; no tab means an empty list, not an error.
        assert!(snapshot.get("history").is_none());
        assert_eq!(terminal_snapshot(&app, None, Some(50))["history"], serde_json::json!([]));
    }

    #[test]
    fn swarm_request_mirrors_the_run_without_moving_the_desktop_selection() {
        use crate::panels::swarm_dashboard::{PlannedAgent, SwarmUpdate};
        use gaviero_core::swarm::models::AgentStatus;
        use gaviero_core::types::ModelTier;
        use gaviero_remote::envelope::RequestSwarm;

        let (dir, mut app) = two_tab_app();
        let mut request = |app: &mut App, agent_id: Option<&str>, token: Option<&str>| {
            handle_remote_command(
                app,
                ClientEnvelope {
                    version: gaviero_remote::version::PROTOCOL_VERSION,
                    instance_id: Some("test".into()),
                    command_id: format!("swarm-{agent_id:?}-{token:?}"),
                    frame: ClientFrame::RequestSwarm(RequestSwarm {
                        agent_id: agent_id.map(str::to_string),
                        output_token: token.map(str::to_string),
                    }),
                },
                131072,
            );
            match app.remote.pending_frames.pop() {
                Some(ServerFrame::CommandResult(done)) => done.result.unwrap(),
                other => panic!("expected command_result, got {other:?}"),
            }
        };

        // Nothing has run yet.
        let idle = request(&mut app, None, None);
        assert!(idle["run"].is_null());
        assert!(idle["output"].is_null());

        let run = app.swarm_dashboard.begin_run(
            "deep_explore".into(),
            dir.path().to_path_buf(),
            vec![
                PlannedAgent { id: "scout".into(), tier: ModelTier::Cheap, model: Some("claude:haiku".into()) },
                PlannedAgent { id: "writer".into(), tier: ModelTier::Expensive, model: None },
            ],
            vec!["prepared".into()],
        );
        app.swarm_dashboard.apply(run, SwarmUpdate::Agent {
            id: "scout".into(),
            status: AgentStatus::Running,
            detail: "reading".into(),
        });
        app.swarm_dashboard.apply(run, SwarmUpdate::Text { id: "scout".into(), text: "hello\x1b[1m world".into() });
        app.swarm_dashboard.apply(run, SwarmUpdate::Tool { id: "scout".into(), summary: "Read src/main.rs".into() });

        let first = request(&mut app, None, None);
        let header = &first["run"];
        assert_eq!(header["script"], "deep_explore");
        assert_eq!(header["running"], true);
        assert_eq!(header["message"], "prepared");
        assert_eq!(header["counts"]["running"], 1);
        assert_eq!(header["counts"]["queued"], 1);
        let agents = header["agents"].as_array().unwrap();
        assert_eq!(agents.len(), 2);
        assert_eq!(agents[0]["status"], "running");
        assert_eq!(agents[0]["tier"], "cheap");
        assert_eq!(agents[0]["backend"], "claude:haiku");
        assert_eq!(agents[0]["detail"], "[Read src/main.rs]");
        assert_eq!(agents[1]["status"], "queued");
        assert_eq!(agents[1]["tier"], "expensive");
        // No agent asked for: the desktop's selection (it follows the
        // running agent).
        assert_eq!(first["selected_id"], "scout");
        let output = &first["output"];
        assert_eq!(output["unchanged"], false);
        let kinds: Vec<_> = output["lines"].as_array().unwrap().iter().map(|l| l["kind"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["status", "text", "tool_call"]);
        assert_eq!(output["lines"][1]["text"], "hello world");
        let token = output["token"].as_str().unwrap().to_string();

        // Same output again: no lines.
        let same = request(&mut app, Some("scout"), Some(&token));
        assert_eq!(same["output"]["unchanged"], true);
        assert!(same["output"].get("lines").is_none());

        // The phone looks at another agent; the desktop keeps its own.
        let desktop_selected = app.swarm_dashboard.scroll.selected;
        let writer = request(&mut app, Some("writer"), Some(&token));
        assert_eq!(writer["selected_id"], "writer");
        assert_eq!(writer["output"]["unchanged"], false);
        assert_eq!(writer["output"]["lines"], serde_json::json!([]));
        assert_eq!(app.swarm_dashboard.scroll.selected, desktop_selected);

        // An agent that is gone falls back to the desktop's selection.
        assert_eq!(request(&mut app, Some("gone"), None)["selected_id"], "scout");

        // A failed run reports each unfinished agent's reason.
        app.swarm_dashboard.apply(run, SwarmUpdate::Failed("boom".into()));
        let failed = request(&mut app, None, None);
        assert_eq!(failed["run"]["phase"], "failed");
        assert_eq!(failed["run"]["running"], false);
        assert_eq!(failed["run"]["message"], "boom");
        assert_eq!(failed["run"]["agents"][1]["status"], "failed");
        assert_eq!(failed["run"]["agents"][1]["error"], "failed");
    }

    #[test]
    fn swarm_output_tail_keeps_the_newest_bytes() {
        use crate::panels::swarm_dashboard::{ActivityKind, ActivityLine};
        let activity = vec![
            ActivityLine { kind: ActivityKind::Status, text: "Running: x".into() },
            ActivityLine { kind: ActivityKind::Text, text: "ééé".into() },
            ActivityLine { kind: ActivityKind::ToolCall, text: "[Read]".into() },
        ];
        let (all, truncated) = output_tail(&activity, 1024);
        assert!(!truncated);
        assert_eq!(all.len(), 3);
        // 6 bytes for the tool line, 2 left: the head of "ééé" (6 bytes) is
        // cut on a char boundary, and the oldest line is dropped.
        let (tail, truncated) = output_tail(&activity, 8);
        assert!(truncated);
        assert_eq!(tail.len(), 2);
        assert_eq!(tail[0]["text"], "é");
        assert_eq!(tail[1]["text"], "[Read]");
        let (none, truncated) = output_tail(&activity, 6);
        assert!(truncated);
        assert_eq!(none.len(), 1);
    }

    #[test]
    fn remote_file_completions_match_workspace_paths_and_clamp() {
        use gaviero_remote::envelope::RequestFileCompletions;
        let (dir, mut app) = two_tab_app();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        for file in ["src/main.rs", "src/lib.rs", "README.md"] {
            std::fs::write(dir.path().join(file), "").unwrap();
        }
        let mut request = |query: &str, limit: Option<u32>| {
            handle_remote_command(
                &mut app,
                ClientEnvelope {
                    version: gaviero_remote::version::PROTOCOL_VERSION,
                    instance_id: Some("test".into()),
                    command_id: format!("complete-{query}"),
                    frame: ClientFrame::RequestFileCompletions(RequestFileCompletions {
                        query: query.to_string(),
                        limit,
                    }),
                },
                131072,
            );
            app.remote.pending_frames.pop()
        };

        let Some(ServerFrame::CommandResult(done)) = request("SRC/", None) else {
            panic!("expected command_result");
        };
        let result = done.result.unwrap();
        assert_eq!(result["query"], "SRC/");
        let mut files: Vec<&str> = result["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap())
            .collect();
        files.sort();
        assert_eq!(files, ["src/lib.rs", "src/main.rs"]);

        let Some(ServerFrame::CommandResult(one)) = request("", Some(0)) else {
            panic!("expected command_result");
        };
        assert_eq!(one.result.unwrap()["files"].as_array().unwrap().len(), 1);

        assert!(matches!(
            request(&"a".repeat(1025), None),
            Some(ServerFrame::CommandError(_))
        ));
    }

    #[test]
    fn remote_skill_completions_use_the_desktop_matcher_and_clamp() {
        use gaviero_remote::envelope::RequestSkillCompletions;
        let (dir, mut app) = two_tab_app();
        for (name, front) in [
            ("review", "description: Review the diff\narguments: [target]\nargument-hint: <path>\n"),
            ("release", "description: Cut a release\n"),
            ("lint", "description: Run the linter\n"),
        ] {
            let skill_dir = dir.path().join(".gaviero/skills").join(name);
            std::fs::create_dir_all(&skill_dir).unwrap();
            std::fs::write(skill_dir.join("SKILL.md"), format!("---\n{front}---\nbody\n")).unwrap();
        }
        let (catalog, _) =
            gaviero_core::skills::SkillCatalog::scan(&app.workspace, std::path::Path::new("/nonexistent"));
        app.skill_catalog = std::sync::Arc::new(catalog);
        let mut request = |query: &str, limit: Option<u32>| {
            handle_remote_command(
                &mut app,
                ClientEnvelope {
                    version: gaviero_remote::version::PROTOCOL_VERSION,
                    instance_id: Some("test".into()),
                    command_id: format!("skills-{query}-{limit:?}"),
                    frame: ClientFrame::RequestSkillCompletions(RequestSkillCompletions {
                        query: query.to_string(),
                        limit,
                    }),
                },
                131072,
            );
            app.remote.pending_frames.pop()
        };

        let Some(ServerFrame::CommandResult(done)) = request("re", None) else {
            panic!("expected command_result");
        };
        let result = done.result.unwrap();
        assert_eq!(result["query"], "re");
        let mut skills = result["skills"].as_array().unwrap().clone();
        skills.sort_by_key(|s| s["name"].as_str().unwrap().to_string());
        assert_eq!(skills.len(), 2);
        assert_eq!(skills[0]["insert"], "$release");
        assert_eq!(skills[0]["description"], "Cut a release");
        assert!(skills[0].get("argument_hint").is_none());
        // Argument-taking skills insert `()`, exactly like the desktop popup.
        assert_eq!(skills[1]["insert"], "$review()");
        assert_eq!(skills[1]["argument_hint"], "<path>");
        assert!(skills[1].get("body").is_none(), "bodies never leave the desktop");

        let Some(ServerFrame::CommandResult(one)) = request("", Some(0)) else {
            panic!("expected command_result");
        };
        assert_eq!(one.result.unwrap()["skills"].as_array().unwrap().len(), 1);

        assert!(matches!(
            request(&"a".repeat(1025), None),
            Some(ServerFrame::CommandError(_))
        ));
    }

    #[test]
    fn remote_terminal_input_rejects_unknown_tabs_and_oversized_input() {
        use gaviero_remote::envelope::TerminalInput;
        let (_dir, mut app) = two_tab_app();
        for text in ["echo hi\r".to_string(), "é".repeat(2049), String::new()] {
            handle_remote_command(
                &mut app,
                ClientEnvelope {
                    version: gaviero_remote::version::PROTOCOL_VERSION,
                    instance_id: Some("test".into()),
                    command_id: "input".into(),
                    frame: ClientFrame::TerminalInput(TerminalInput {
                        terminal_id: 999,
                        text,
                    }),
                },
                131072,
            );
            assert!(matches!(
                app.remote.pending_frames.pop(),
                Some(ServerFrame::CommandError(_))
            ));
            assert!(app.terminal_manager.is_empty());
        }
    }

    #[test]
    fn slash_interrupt_and_page_leave_active_conv_untouched() {
        let (_dir, mut app) = two_tab_app();
        let bg = background_id(&app);
        app.chat_state.add_user_message_at(0, "hello");
        app.chat_state.add_user_message_at(0, "there");
        let active_before = app.chat_state.active_conv;

        apply_remote_slash(&mut app, &bg, "/lite", false).unwrap();
        assert_eq!(app.chat_state.active_conv, active_before);
        assert!(
            app.chat_state.conversations[0].lite_next,
            "slash must land on the named conversation"
        );

        apply_interrupt(&mut app, &bg, None).unwrap();
        assert_eq!(app.chat_state.active_conv, active_before);

        let page = crate::app::projection::build_message_page(&app, &bg, None, 50).unwrap();
        assert_eq!(page.conv_id, bg);
        assert_eq!(app.chat_state.active_conv, active_before);
        assert!(page.messages.len() >= 2);

        let oldest = page.messages[0].seq;
        let page2 =
            crate::app::projection::build_message_page(&app, &bg, Some(oldest), 50).unwrap();
        assert!(page2.messages.iter().all(|m| m.seq < oldest));
        assert_eq!(app.chat_state.active_conv, active_before);
    }

    #[test]
    fn message_complete_on_non_active_conversation_is_projected() {
        let (_dir, mut app) = two_tab_app();
        let bg = background_id(&app);
        app.chat_state.add_user_message_at(0, "prompt");
        let active_before = app.chat_state.active_conv;

        crate::app::controller::handle_event(
            &mut app,
            Event::MessageComplete {
                conv_id: bg.clone(),
                role: "assistant".into(),
                content: "done".into(),
            },
        );
        assert_eq!(app.chat_state.active_conv, active_before);
        assert!(
            app.remote.pending_frames.iter().any(|f| matches!(
                f,
                ServerFrame::MessageComplete(m) if m.conv_id == bg
            )),
            "pending={:?}",
            app.remote.pending_frames
        );
    }

    #[tokio::test]
    async fn remote_prompt_targets_named_conversation_not_active_tab() {
        let (_dir, mut app) = two_tab_app();
        let bg = background_id(&app);
        let active_before = app.chat_state.active_conv;
        let _ = apply_remote_prompt(&mut app, &bg, "hello from phone", 131_072);
        assert_eq!(app.chat_state.active_conv, active_before);
        assert_eq!(app.chat_state.conversations[0].id, bg);
        let _ = apply_interrupt(&mut app, &bg, None);
    }

    /// A prompt typed on the desktop must reach the mirror as its own
    /// `message_complete`: the observer path only projects the assistant
    /// reply, so without this the phone shows the answer with no prompt.
    #[tokio::test]
    async fn desktop_prompt_projects_the_user_message_to_the_mirror() {
        let (_dir, mut app) = two_tab_app();
        let bg = background_id(&app);
        let turn_id = crate::app::side_panel::dispatch_prompt_core(
            &mut app,
            &bg,
            "typed on the desktop".into(),
            Vec::new(),
            false,
        )
        .expect("prompt must dispatch");
        assert!(!turn_id.is_empty());

        let projected = app
            .remote
            .pending_frames
            .iter()
            .find_map(|frame| match frame {
                ServerFrame::MessageComplete(m) if m.conv_id == bg => Some(m),
                _ => None,
            })
            .expect("the prompt itself must be projected as message_complete");
        assert_eq!(projected.message.role, gaviero_remote::dto::Role::User);
        assert_eq!(projected.message.content, "typed on the desktop");
        assert!(!projected.message.truncated);

        let _ = apply_interrupt(&mut app, &bg, None);
    }

    fn park_permission(
        app: &mut App,
        conv_id: &str,
        tool_name: &str,
    ) -> tokio::sync::oneshot::Receiver<gaviero_core::observer::PermissionDecision> {
        let (respond, rx) = tokio::sync::oneshot::channel();
        crate::app::controller::handle_event(
            app,
            Event::PermissionRequest {
                conv_id: conv_id.to_string(),
                tool_name: tool_name.to_string(),
                description: "d".into(),
                input: serde_json::json!({}),
                respond,
            },
        );
        rx
    }

    fn parked_request_id(app: &App, conv_id: &str) -> Option<String> {
        let idx = app.chat_state.find_conv_idx(conv_id)?;
        app.chat_state.conversations[idx]
            .pending_permission
            .as_ref()
            .map(|p| p.request_id.clone())
    }

    /// 1.13 `typed_answers` over the wire: refused alone, cleaned to one line,
    /// and answered through the same `answers_map` path as the desktop's
    /// "type your own answer" row.
    #[tokio::test]
    async fn remote_typed_answers_reach_the_agent_as_written() {
        let (_dir, mut app) = two_tab_app();
        let bg = background_id(&app);
        let (respond, mut rx) = tokio::sync::oneshot::channel();
        crate::app::controller::handle_event(
            &mut app,
            Event::PermissionRequest {
                conv_id: bg.clone(),
                tool_name: "AskUserQuestion".into(),
                description: "d".into(),
                input: serde_json::json!({
                    "questions": [
                        {
                            "question": "Which cache?",
                            "header": "Cache",
                            "multiSelect": false,
                            "options": [
                                { "label": "Redis", "description": "" },
                                { "label": "None", "description": "" }
                            ]
                        },
                        {
                            "question": "Which suites?",
                            "header": "Tests",
                            "multiSelect": true,
                            "options": [
                                { "label": "unit", "description": "" },
                                { "label": "fuzz", "description": "" }
                            ]
                        }
                    ]
                }),
                respond,
            },
        );
        let id = parked_request_id(&app, &bg).expect("parked");
        let send = |app: &mut App, answers: Option<Vec<Vec<u32>>>, typed: Vec<&str>| {
            handle_remote_command(
                app,
                ClientEnvelope {
                    version: gaviero_remote::version::PROTOCOL_VERSION,
                    instance_id: Some("test".into()),
                    command_id: "typed".into(),
                    frame: ClientFrame::PermissionDecision(
                        gaviero_remote::envelope::PermissionDecision {
                            request_id: id.clone(),
                            allow: true,
                            answers,
                            typed_answers: Some(typed.into_iter().map(String::from).collect()),
                            message: None,
                            grant: None,
                        },
                    ),
                },
                131072,
            );
            app.remote.pending_frames.pop()
        };

        // Typed answers never travel without the option groups.
        let refused = send(&mut app, None, vec!["Memcached", ""]);
        assert!(matches!(refused, Some(ServerFrame::CommandError(_))), "{refused:?}");
        // A single-choice question takes an option or a typed answer, not both.
        let refused = send(&mut app, Some(vec![vec![0], vec![0]]), vec!["Memcached", ""]);
        assert!(matches!(refused, Some(ServerFrame::CommandError(_))), "{refused:?}");
        // A blank typed answer is no answer.
        let refused = send(&mut app, Some(vec![vec![], vec![0]]), vec!["   ", ""]);
        assert!(matches!(refused, Some(ServerFrame::CommandError(_))), "{refused:?}");
        assert_eq!(parked_request_id(&app, &bg), Some(id.clone()), "still parked");

        let done = send(
            &mut app,
            Some(vec![vec![], vec![0]]),
            vec!["Memcached,\nnot Redis\u{7}", " property tests "],
        );
        assert!(matches!(done, Some(ServerFrame::CommandResult(_))), "{done:?}");
        match rx.try_recv().expect("the agent got an answer") {
            gaviero_core::observer::PermissionDecision::Allow {
                updated_input: Some(input),
            } => {
                assert_eq!(input["answers"]["Which cache?"], "Memcached, not Redis");
                assert_eq!(input["answers"]["Which suites?"], "unit, property tests");
            }
            other => panic!("expected an allow with answers, got {other:?}"),
        }
    }

    /// The remote "allow this MCP server for the rest of the prompt" answer:
    /// the request carries `mcp_server`, the grant answers the next call to
    /// that server without parking, other servers still ask, and the next
    /// dispatched prompt ends it.
    #[tokio::test]
    async fn remote_turn_grant_allows_the_server_until_the_next_prompt() {
        let (_dir, mut app) = two_tab_app();
        let bg = background_id(&app);
        let mut first = park_permission(&mut app, &bg, "mcp__flutter__hot_reload");

        let projected = app
            .remote
            .pending_frames
            .iter()
            .find_map(|frame| match frame {
                ServerFrame::PermissionRequest(r) if r.conv_id == bg => Some(r.clone()),
                _ => None,
            })
            .expect("the parked request is projected");
        assert_eq!(projected.mcp_server.as_deref(), Some("flutter"));

        let closed = apply_permission_decision(
            &mut app,
            &projected.request_id,
            true,
            None,
            None,
            Some(PermissionGrant::McpServerTurn),
            AnsweredBy::Remote,
        )
        .expect("grant accepted");
        assert_eq!(closed.outcome, PermissionOutcome::Allowed);
        assert!(matches!(
            first.try_recv(),
            Ok(gaviero_core::observer::PermissionDecision::Allow { .. })
        ));

        // Same server, other tool: answered without parking.
        let mut second = park_permission(&mut app, &bg, "mcp__flutter__screenshot");
        assert!(parked_request_id(&app, &bg).is_none());
        assert!(matches!(
            second.try_recv(),
            Ok(gaviero_core::observer::PermissionDecision::Allow { .. })
        ));

        // Another server still asks.
        let _other = park_permission(&mut app, &bg, "mcp__context7__query-docs");
        let other_id = parked_request_id(&app, &bg).expect("other server parks");
        desktop_answer_active_permission_for(&mut app, &other_id);

        // The next prompt ends the grant.
        crate::app::side_panel::dispatch_prompt_core(
            &mut app,
            &bg,
            "next prompt".into(),
            Vec::new(),
            false,
        )
        .expect("prompt must dispatch");
        let _third = park_permission(&mut app, &bg, "mcp__flutter__hot_reload");
        assert!(parked_request_id(&app, &bg).is_some(), "asks again");
        let _ = apply_interrupt(&mut app, &bg, None);
    }

    #[tokio::test]
    async fn allow_all_answers_every_request_until_the_next_prompt() {
        let (_dir, mut app) = two_tab_app();
        let bg = background_id(&app);
        let idx = app.chat_state.find_conv_idx(&bg).unwrap();
        let _first = park_permission(&mut app, &bg, "Bash");
        app.chat_state.active_conv = idx;
        assert!(app.chat_state.grant_active_permission_for_turn_all());
        let id = parked_request_id(&app, &bg).unwrap();
        apply_permission_decision(&mut app, &id, true, None, None, None, AnsweredBy::Desktop)
            .expect("allow");

        // Any later shell or tool request: answered without parking.
        for tool in ["Bash", "acp", "WebFetch"] {
            let mut rx = park_permission(&mut app, &bg, tool);
            assert!(parked_request_id(&app, &bg).is_none(), "{tool}");
            assert!(matches!(
                rx.try_recv(),
                Ok(gaviero_core::observer::PermissionDecision::Allow { .. })
            ));
        }

        // The next prompt ends the grant.
        crate::app::side_panel::dispatch_prompt_core(
            &mut app,
            &bg,
            "next prompt".into(),
            Vec::new(),
            false,
        )
        .expect("prompt must dispatch");
        let _again = park_permission(&mut app, &bg, "Bash");
        assert!(parked_request_id(&app, &bg).is_some(), "asks again");
        let _ = apply_interrupt(&mut app, &bg, None);
    }

    fn projected_request(app: &App, conv_id: &str) -> gaviero_remote::dto::PermissionRequest {
        app.remote
            .pending_frames
            .iter()
            .rev()
            .find_map(|frame| match frame {
                ServerFrame::PermissionRequest(r) if r.conv_id == conv_id => Some(r.clone()),
                _ => None,
            })
            .expect("the parked request is projected")
    }

    /// 1.6: each request lists exactly the desktop keys its overlay shows.
    #[tokio::test]
    async fn projected_grants_mirror_the_desktop_overlay() {
        let (_dir, mut app) = two_tab_app();
        let bg = background_id(&app);
        let cases: [(&str, &[PermissionGrant]); 4] = [
            (
                "mcp__flutter__hot_reload",
                &[
                    PermissionGrant::ToolSession,
                    PermissionGrant::McpServerSession,
                    PermissionGrant::McpServerTurn,
                    PermissionGrant::TurnAll,
                ],
            ),
            ("WebFetch", &[PermissionGrant::ToolSession, PermissionGrant::TurnAll]),
            ("Bash", &[PermissionGrant::TurnAll]),
            // Egress asks: `a` as on the desktop, never `p`.
            ("Network", &[PermissionGrant::ToolSession]),
        ];
        for (tool, expected) in cases {
            let _rx = park_permission(&mut app, &bg, tool);
            let projected = projected_request(&app, &bg);
            assert_eq!(projected.tool_name, tool);
            assert_eq!(projected.grants, expected, "{tool}");
            desktop_answer_active_permission_for(&mut app, &projected.request_id);
        }
        let _ = apply_interrupt(&mut app, &bg, None);
    }

    /// Remote `p`: shell and tool requests are answered without parking
    /// until the next prompt, exactly as the desktop key.
    #[tokio::test]
    async fn remote_turn_all_allows_everything_until_the_next_prompt() {
        let (_dir, mut app) = two_tab_app();
        let bg = background_id(&app);
        let _first = park_permission(&mut app, &bg, "Bash");
        let id = parked_request_id(&app, &bg).unwrap();
        let closed = apply_permission_decision(
            &mut app,
            &id,
            true,
            None,
            None,
            Some(PermissionGrant::TurnAll),
            AnsweredBy::Remote,
        )
        .expect("turn_all accepted");
        assert_eq!(closed.outcome, PermissionOutcome::Allowed);
        for tool in ["Bash", "acp", "mcp__flutter__hot_reload"] {
            let mut rx = park_permission(&mut app, &bg, tool);
            assert!(parked_request_id(&app, &bg).is_none(), "{tool}");
            assert!(matches!(
                rx.try_recv(),
                Ok(gaviero_core::observer::PermissionDecision::Allow { .. })
            ));
        }
        // Egress asks stay with settings-owned network policy.
        let _net = park_permission(&mut app, &bg, "Network");
        let net_id = parked_request_id(&app, &bg).expect("Network still asks");
        let err = apply_permission_decision(
            &mut app,
            &net_id,
            true,
            None,
            None,
            Some(PermissionGrant::TurnAll),
            AnsweredBy::Remote,
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidPayload);
        desktop_answer_active_permission_for(&mut app, &net_id);

        crate::app::side_panel::dispatch_prompt_core(
            &mut app,
            &bg,
            "next prompt".into(),
            Vec::new(),
            false,
        )
        .expect("prompt must dispatch");
        let _again = park_permission(&mut app, &bg, "Bash");
        assert!(parked_request_id(&app, &bg).is_some(), "asks again");
        let _ = apply_interrupt(&mut app, &bg, None);
    }

    /// Remote `a` / `A`: session rules that outlive the next prompt; `Bash`
    /// is never session-grantable.
    #[tokio::test]
    async fn remote_session_grants_outlive_the_prompt() {
        let (_dir, mut app) = two_tab_app();
        let bg = background_id(&app);
        let idx = app.chat_state.find_conv_idx(&bg).unwrap();

        let _rx = park_permission(&mut app, &bg, "Bash");
        let id = parked_request_id(&app, &bg).unwrap();
        let err = apply_permission_decision(
            &mut app,
            &id,
            true,
            None,
            None,
            Some(PermissionGrant::ToolSession),
            AnsweredBy::Remote,
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidPayload);
        assert_eq!(parked_request_id(&app, &bg), Some(id.clone()), "still parked");
        desktop_answer_active_permission_for(&mut app, &id);

        let _rx = park_permission(&mut app, &bg, "WebFetch");
        let id = parked_request_id(&app, &bg).unwrap();
        apply_permission_decision(
            &mut app,
            &id,
            true,
            None,
            None,
            Some(PermissionGrant::ToolSession),
            AnsweredBy::Remote,
        )
        .expect("tool_session accepted");
        let _rx = park_permission(&mut app, &bg, "mcp__flutter__hot_reload");
        let id = parked_request_id(&app, &bg).unwrap();
        apply_permission_decision(
            &mut app,
            &id,
            true,
            None,
            None,
            Some(PermissionGrant::McpServerSession),
            AnsweredBy::Remote,
        )
        .expect("mcp_server_session accepted");
        assert_eq!(
            app.chat_state.conversations[idx].session_allowed_tools,
            vec!["WebFetch".to_string(), "mcp__flutter__*".to_string()]
        );

        crate::app::side_panel::dispatch_prompt_core(
            &mut app,
            &bg,
            "next prompt".into(),
            Vec::new(),
            false,
        )
        .expect("prompt must dispatch");
        for tool in ["WebFetch", "mcp__flutter__screenshot"] {
            let mut rx = park_permission(&mut app, &bg, tool);
            assert!(parked_request_id(&app, &bg).is_none(), "{tool}");
            assert!(matches!(
                rx.try_recv(),
                Ok(gaviero_core::observer::PermissionDecision::Allow { .. })
            ));
        }
        let _ = apply_interrupt(&mut app, &bg, None);
    }

    fn desktop_answer_active_permission_for(app: &mut App, request_id: &str) {
        apply_permission_decision(app, request_id, false, None, None, None, AnsweredBy::Desktop)
            .expect("deny");
    }

    #[tokio::test]
    async fn remote_turn_grant_is_refused_off_mcp_and_keeps_the_request() {
        let (_dir, mut app) = two_tab_app();
        let bg = background_id(&app);
        let _rx = park_permission(&mut app, &bg, "Bash");
        let id = parked_request_id(&app, &bg).expect("parked");
        let err = apply_permission_decision(
            &mut app,
            &id,
            true,
            None,
            None,
            Some(PermissionGrant::McpServerTurn),
            AnsweredBy::Remote,
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidPayload);
        assert_eq!(parked_request_id(&app, &bg), Some(id.clone()), "still parked");

        // A deny cannot carry a grant either.
        let _rx2 = park_permission(&mut app, &bg, "mcp__flutter__hot_reload");
        let id2 = parked_request_id(&app, &bg).unwrap();
        let err = apply_permission_decision(
            &mut app,
            &id2,
            false,
            None,
            None,
            Some(PermissionGrant::McpServerTurn),
            AnsweredBy::Remote,
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidPayload);
        assert!(app.chat_state.conversations[0].turn_allowed_tools.is_empty());
    }

    #[test]
    fn remote_list_directory_and_read_file_dispatch() {
        use gaviero_remote::envelope::{ListDirectory, ReadFile};
        let (dir, mut app) = two_tab_app();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();

        let mut send = |frame: ClientFrame| {
            handle_remote_command(
                &mut app,
                ClientEnvelope {
                    version: gaviero_remote::version::PROTOCOL_VERSION,
                    instance_id: Some("test".into()),
                    command_id: "file-browser".into(),
                    frame,
                },
                131072,
            );
            app.remote.pending_frames.pop()
        };

        let Some(ServerFrame::CommandResult(listing)) =
            send(ClientFrame::ListDirectory(ListDirectory { path: None }))
        else {
            panic!("expected command_result for list_directory");
        };
        let listing = listing.result.unwrap();
        let roots = listing["roots"].as_array().unwrap();
        assert!(!roots.is_empty(), "workspace roots must be listed");
        let label = roots[0]["path"].as_str().unwrap().to_string();

        let Some(ServerFrame::CommandResult(read)) = send(ClientFrame::ReadFile(ReadFile {
            path: format!("{label}/src/main.rs"),
        })) else {
            panic!("expected command_result for read_file");
        };
        let read = read.result.unwrap();
        assert_eq!(read["viewable"], true);
        assert_eq!(read["language"], "rust");
    }
}
