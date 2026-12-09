use super::*;

const MCP_PROBE_NOTE: &str = "\
MCP reach probe runs from the CLI (vendor CLIs are not spawned from the TUI).\n\
  gaviero-cli --mcp-reach-probe [--reach-providers claude,codex] [--reach-transport stdio|http|both]\n\
Then type /mcp again to see the recorded table.";

/// `/mcp` status and `/mcp probe` pointer. Shared by desktop and remote.
pub(crate) fn mcp_command_reply(app: &App, line: &str) -> String {
    let rest = line.trim().strip_prefix("/mcp").unwrap_or("").trim();
    if rest == "probe" {
        return MCP_PROBE_NOTE.to_string();
    }
    if !rest.is_empty() {
        return "Usage: /mcp\n       /mcp probe".to_string();
    }
    let Some(root) = app
        .graph_workspace_root
        .clone()
        .or_else(|| app.workspace.roots().first().map(|p| p.to_path_buf()))
    else {
        return "No workspace root — cannot read MCP status.".to_string();
    };
    let endpoint = gaviero_core::mcp::McpEndpoint::for_workspace(&root);
    gaviero_core::mcp::format_mcp_status(&root, &endpoint.to_string())
}

pub(super) fn handle_mcp_command(app: &mut App, line: &str) {
    app.chat_state.add_user_message(line);
    app.chat_state.text_input.text.clear();
    app.chat_state.text_input.cursor = 0;
    let reply = mcp_command_reply(app, line);
    app.chat_state.add_system_message(&reply);
}

/// Returns `true` when the Codex trust consent has not yet been given
/// or denied for this workspace — i.e. the value resolves to
/// `"unknown"` (the hardcoded default) — and there is something it would
/// unlock. Gaviero's own server reaches Codex without it, so only context7
/// or `mcp.extraServers` make the question worth asking. Gates the codex
/// chat dispatch.
pub(super) fn should_prompt_codex_trust(app: &App) -> bool {
    use gaviero_core::workspace::settings as S;
    let root = app.workspace.roots().first().map(|p| p.to_path_buf());
    let value = app
        .workspace
        .resolve_setting(S::MCP_GAVIERO_CODEX_TRUST, root.as_deref());
    if !matches!(value.as_str(), Some("unknown")) {
        return false;
    }
    gaviero_core::mcp::resolve_context7_config(&app.workspace, root.as_deref()).enabled
        || !gaviero_core::mcp::extra_servers_from_workspace(&app.workspace, root.as_deref())
            .is_empty()
}

/// Re-synthesize the per-workspace MCP config files (`.mcp.json`,
/// `.cursor/*`, `.codex/config.toml`) from current settings, including
/// the freshly-resolved codex trust. Called after the user grants codex
/// trust from the chat path so the next codex-exec turn (a fresh
/// subprocess that reads `.codex/config.toml` at spawn) picks up
/// `[mcp_servers.gaviero]` without a gaviero restart. Mirrors the startup
/// synth in `controller::handle_event`.
pub(super) fn resynthesize_mcp_configs(app: &App) {
    let Some(root) = app.workspace.roots().first().map(|p| p.to_path_buf()) else {
        return;
    };
    let endpoint = gaviero_core::mcp::McpEndpoint::for_workspace(&root);
    let codex_trust = match app
        .workspace
        .resolve_setting(
            gaviero_core::workspace::settings::MCP_GAVIERO_CODEX_TRUST,
            Some(&root),
        )
        .as_str()
        .unwrap_or("unknown")
    {
        "granted" | "trusted" => gaviero_core::mcp::TrustConsent::Granted,
        "denied" | "untrusted" => gaviero_core::mcp::TrustConsent::Denied,
        _ => gaviero_core::mcp::TrustConsent::Unknown,
    };
    let overrides = gaviero_core::mcp::McpConfigOverrides {
        codex_trust: Some(codex_trust),
        ..Default::default()
    };
    let synth =
        gaviero_core::mcp::resolve_mcp_config_synth(&app.workspace, &root, endpoint, &overrides);
    match gaviero_core::mcp::synthesize_for_worktree(&synth) {
        Ok(written) => {
            for path in &written {
                super::turn_review::note_host_write(app, path);
            }
        }
        Err(e) => {
            tracing::warn!(target: "mcp_server", error = %e, "codex-trust resynthesis failed")
        }
    }
    // Cursor's bypass is the managed `.cursorignore` block, not a flag.
    let roots: Vec<std::path::PathBuf> = app
        .workspace
        .roots()
        .iter()
        .map(|r| r.to_path_buf())
        .collect();
    for path in gaviero_core::instructions::sync_cursorignore_roots(&roots) {
        super::turn_review::note_host_write(app, &path);
    }
}

/// A2: resolve the scope a `/remember` invocation targets.
///
/// * `/remember` → user's configured default (`memory.remember.defaultScope`)
/// * `/remember-here` → Run (session-local)
/// * `/remember-module` → Module (requires active file; else Repo with a note)
/// * `/remember-workspace` → Workspace
/// * `/remember-global` → Global
///
/// Returns `Ok((scope, variant_label, module_fallback_note))`. The
/// caller emits `note` if non-empty to teach the user about the
/// fallback.
fn resolve_remember_scope(
    app: &App,
    variant: &str,
) -> Result<
    (
        gaviero_core::memory::WriteScope,
        &'static str,
        Option<String>,
    ),
    String,
> {
    use gaviero_core::memory::{WriteScope, repo_id_for_folder};
    use gaviero_core::workspace::settings as S;

    let workspace_root = app
        .workspace
        .roots()
        .first()
        .cloned()
        .ok_or_else(|| "no workspace root".to_string())?;
    let active_path = app
        .buffers
        .get(app.active_buffer)
        .and_then(|b| b.path.as_deref());
    let focused_folder = active_path.and_then(|path| app.workspace.folder_for_path(path));
    let repo_id = repo_id_for_folder(focused_folder.unwrap_or(workspace_root));

    match variant {
        "here" => {
            let run_id = app.chat_state.active_conversation_id().to_string();
            Ok((WriteScope::Run { repo_id, run_id }, "Run", None))
        }
        "module" => {
            let module_path = active_path.and_then(|path| {
                focused_folder
                    .and_then(|folder| gaviero_core::memory::module_path_for_file(folder, path))
            });
            match module_path {
                Some(m) => Ok((
                    WriteScope::Module {
                        repo_id,
                        module_path: m,
                    },
                    "Module",
                    None,
                )),
                None => Ok((
                    WriteScope::Repo { repo_id },
                    "Repo",
                    Some(
                        "ℹ Module scope requires a focused file; stored at [Repo] instead."
                            .to_string(),
                    ),
                )),
            }
        }
        "workspace" => Ok((WriteScope::Workspace, "Workspace", None)),
        "global" => Ok((WriteScope::Global, "Global", None)),
        "" => {
            // Default variant — read from settings.
            let default = app
                .workspace
                .resolve_setting(S::MEMORY_REMEMBER_DEFAULT_SCOPE, Some(workspace_root))
                .as_str()
                .map(|s| s.to_string())
                .unwrap_or_else(|| "repo".to_string());
            match default.to_ascii_lowercase().as_str() {
                "run" => {
                    let run_id = app.chat_state.active_conversation_id().to_string();
                    Ok((WriteScope::Run { repo_id, run_id }, "Run", None))
                }
                "module" => resolve_remember_scope(app, "module"),
                "workspace" => Ok((WriteScope::Workspace, "Workspace", None)),
                "global" => Ok((WriteScope::Global, "Global", None)),
                _ => Ok((WriteScope::Repo { repo_id }, "Repo", None)),
            }
        }
        other => Err(format!("unknown /remember variant: {other}")),
    }
}

/// One session-consolidator invocation, gathered on the event loop and
/// run off it. Shared by `/consolidate-session` and the automatic
/// triggers (`app/auto_consolidate.rs`, tab close). `run` resolves when
/// the writer has read the run rows and started the model call
/// (`WriteResult::Queued`); the operations land later.
pub(crate) struct SessionConsolidation {
    writer: gaviero_core::memory::WriterHandle,
    conv_id: String,
    repo_id: String,
    module_path: Option<String>,
    transcript: String,
}

impl SessionConsolidation {
    pub(crate) async fn run(self) -> anyhow::Result<gaviero_core::memory::WriteResult> {
        self.writer
            .session_consolidate(
                self.conv_id.clone(),
                self.repo_id,
                self.module_path,
                self.conv_id,
                self.transcript,
            )
            .await
    }
}

/// Build the request for `conv_id`: its whole visible transcript, landing
/// at `repo_id` / `module_path`. `None` without a memory writer or when the
/// conversation no longer exists.
pub(crate) fn session_consolidation_for(
    app: &App,
    conv_id: &str,
    repo_id: String,
    module_path: Option<String>,
) -> Option<SessionConsolidation> {
    let writer = app.memory_writer.clone()?;
    let idx = app.chat_state.find_conv_idx(conv_id)?;
    // Concat the conversation's visible turn texts as a coarse transcript.
    let transcript: String = app.chat_state.conversations[idx]
        .messages
        .iter()
        .map(|m| format!("{:?}: {}", m.role, m.content))
        .collect::<Vec<_>>()
        .join("\n");
    Some(SessionConsolidation {
        writer,
        conv_id: conv_id.to_string(),
        repo_id,
        module_path,
        transcript,
    })
}

/// The automatic triggers' request: Repo scope of the primary root (the
/// same rule as `chat_memory::consolidate_conversation`'s run triage).
pub(crate) fn auto_session_consolidation(
    app: &App,
    conv_id: &str,
) -> Option<SessionConsolidation> {
    let root = app
        .graph_workspace_root
        .clone()
        .or_else(|| app.workspace.roots().first().map(|p| p.to_path_buf()))?;
    let repo_id = gaviero_core::memory::repo_id_for_folder(&root);
    session_consolidation_for(app, conv_id, repo_id, None)
}

/// Tier B / B5: `/consolidate-session` — manual end-of-session
/// consolidator trigger. Pulls the last N turns of transcript out of
/// the active conversation, stamps the session's repo + run ids, and
/// hands the lot to the writer task. Result lands as a system message.
pub(super) fn handle_consolidate_session_command(app: &mut App) {
    let _ = app.chat_state.take_input();
    app.chat_state.add_user_message("/consolidate-session");

    let Some(writer) = app.memory_writer.clone() else {
        app.chat_state
            .add_system_message("Memory writer not initialised; cannot consolidate.");
        return;
    };

    let conv_id = app.chat_state.active_conversation_id().to_string();

    // Same landing-scope rule as `/remember-module`: focused file →
    // Module via `module_path_for_file`; no file → Repo plus the notice.
    // Do not reuse `pending_module_path` — that is `take()`n at turn-complete.
    let (repo_id, module_path) = match resolve_remember_scope(app, "module") {
        Ok((
            gaviero_core::memory::WriteScope::Module {
                repo_id,
                module_path,
            },
            _,
            _,
        )) => (repo_id, Some(module_path)),
        Ok((scope, _, note)) => {
            if let Some(note) = note {
                app.chat_state.add_system_message(&note);
            }
            let repo_id = match scope {
                gaviero_core::memory::WriteScope::Repo { repo_id } => repo_id,
                _ => {
                    let workspace_root = app
                        .workspace
                        .roots()
                        .first()
                        .map(|p| p.to_path_buf())
                        .unwrap_or_else(|| std::path::PathBuf::from("."));
                    gaviero_core::memory::repo_id_for_folder(&workspace_root)
                }
            };
            (repo_id, None)
        }
        Err(e) => {
            app.chat_state.add_system_message(&e);
            return;
        }
    };

    // The conversation's visible turn texts are a coarse transcript. Good
    // enough for an explicit /consolidate-session trigger; the automatic
    // triggers (`app/auto_consolidate.rs`, tab close) use
    // `session_consolidation_for` too.
    drop(writer);
    let Some(req) = session_consolidation_for(app, &conv_id, repo_id, module_path) else {
        app.chat_state
            .add_system_message("Active conversation not found; cannot consolidate.");
        return;
    };
    // Tell the automatic triggers these replies are covered.
    if let Some(seq) = app
        .chat_state
        .conversations
        .iter()
        .find(|c| c.id == conv_id)
        .map(super::auto_consolidate::last_assistant_seq)
    {
        super::auto_consolidate::mark_consolidated(
            &mut app.auto_consolidate,
            &conv_id,
            seq,
            std::time::Instant::now(),
        );
    }

    let tx = app.event_tx.clone();
    tokio::spawn(async move {
        let res = req.run().await;
        // The model call runs off the writer task, so `Queued` is the
        // honest synchronous answer — the operations land minutes later.
        // `Skipped` used to render as "queued" too, which is how a run
        // that never started looked identical to one that did.
        use gaviero_core::memory::WriteResult;
        let msg = match res {
            Ok(WriteResult::Queued) => "Session consolidator: running in the background. \
                 `/consolidate history` will list it once the operations land."
                .to_string(),
            Ok(WriteResult::Skipped) => {
                "Session consolidator: nothing to do — this session has no \
                 memories to consolidate, or a run is already in flight."
                    .to_string()
            }
            Ok(_) => "Session consolidator: done.".to_string(),
            Err(e) => format!("Session consolidator failed: {e}"),
        };
        let _ = tx.send(Event::MessageComplete {
            conv_id: String::new(),
            role: "system".to_string(),
            content: msg,
        });
    });
}

/// Tier H / H1: `/consolidate history [n]` and
/// `/consolidate rollback <batch_id>`.
///
/// `history` is a read, so it goes straight to the store. `rollback`
/// mutates memory and therefore goes through the writer task like every
/// other mutation.
pub(super) fn handle_consolidate_command(app: &mut App) {
    let input = app.chat_state.take_input();
    let trimmed = input.trim().to_string();
    app.chat_state.add_user_message(&trimmed);

    let mut args = trimmed.split_whitespace().skip(1);
    match args.next() {
        Some("history") => {
            let limit = args
                .next()
                .and_then(|n| n.parse::<usize>().ok())
                .unwrap_or(10);
            let Some(stores) = app.memory.clone() else {
                app.chat_state
                    .add_system_message("Memory not initialised; no consolidation history.");
                return;
            };
            let tx = app.event_tx.clone();
            tokio::spawn(async move {
                let msg = match stores.recent_consolidation_runs(limit).await {
                    Ok(runs) if runs.is_empty() => {
                        "No consolidation runs recorded yet.".to_string()
                    }
                    Ok(runs) => {
                        let mut out = String::from("Consolidation history (newest first):\n");
                        for r in runs {
                            // One line per invocation. Before schema v16
                            // these were grouped by conversation, so
                            // repeated consolidations of one chat showed
                            // as a single summed row that could not be
                            // undone individually.
                            out.push_str(&format!(
                                "  {}  {}/{} applied{}{}  {}  (session {})\n",
                                r.batch_id,
                                r.applied,
                                r.ops,
                                r.scope
                                    .as_deref()
                                    .map(|s| format!("  [{s}]"))
                                    .unwrap_or_default(),
                                if r.rolled_back { "  (rolled back)" } else { "" },
                                r.started_at,
                                r.run_id,
                            ));
                        }
                        out.push_str("\nUndo one with: /consolidate rollback <id>");
                        out
                    }
                    Err(e) => format!("Could not read consolidation history: {e}"),
                };
                let _ = tx.send(Event::MessageComplete {
                    conv_id: String::new(),
                    role: "system".to_string(),
                    content: msg,
                });
            });
        }

        Some("rollback") => {
            let Some(run_id) = args.next().map(str::to_string) else {
                app.chat_state.add_system_message(
                    "Usage: /consolidate rollback <id>  (the first column of /consolidate history)",
                );
                return;
            };
            let Some(writer) = app.memory_writer.clone() else {
                app.chat_state
                    .add_system_message("Memory writer not initialised; cannot roll back.");
                return;
            };
            let tx = app.event_tx.clone();
            tokio::spawn(async move {
                let msg = match writer.consolidation_rollback(run_id.clone()).await {
                    Ok(outcome) => {
                        let mut out = format!(
                            "Rolled back consolidation run {}: {} operation(s) reversed",
                            outcome.batch_id, outcome.reversed
                        );
                        if outcome.skipped > 0 {
                            out.push_str(&format!(", {} skipped (never applied)", outcome.skipped));
                        }
                        if !outcome.failed.is_empty() {
                            out.push_str(&format!(
                                ".\n{} inverse operation(s) failed:\n  {}",
                                outcome.failed.len(),
                                outcome.failed.join("\n  ")
                            ));
                        } else {
                            out.push('.');
                        }
                        out
                    }
                    Err(e) => format!("Rollback of {run_id} failed: {e}"),
                };
                let _ = tx.send(Event::MessageComplete {
                    conv_id: String::new(),
                    role: "system".to_string(),
                    content: msg,
                });
            });
        }

        other => {
            let what = other.unwrap_or("(nothing)");
            app.chat_state.add_system_message(&format!(
                "Unknown /consolidate subcommand `{what}`. \
                 Try `/consolidate history [n]` or `/consolidate rollback <batch_id>`."
            ));
        }
    }
}

/// Tier B / B5: `/sleep [--dry-run]` — kick off the sleeptime pass.
/// Fire-and-forget; the writer task handles audit + observer events.
pub(super) fn handle_sleep_command(app: &mut App) {
    let input = app.chat_state.take_input();
    let trimmed = input.trim();
    let dry_run = trimmed.contains("--dry-run");
    app.chat_state.add_user_message(trimmed);

    let Some(writer) = app.memory_writer.clone() else {
        app.chat_state
            .add_system_message("Memory writer not initialised; cannot run sleeptime.");
        return;
    };
    let mut cfg = app
        .workspace
        .resolve_sleeptime_config(app.workspace.roots().first().copied());
    cfg.dry_run = dry_run;
    if let Err(e) = writer.sleeptime(cfg.to_payload()) {
        app.chat_state
            .add_system_message(&format!("Sleeptime enqueue failed: {e}"));
    } else {
        app.chat_state.add_system_message(if dry_run {
            "Sleeptime queued (dry-run; no writes will land)."
        } else {
            "Sleeptime queued."
        });
    }
}

/// Tier C / C2.3: `/forget`, `/forget-scope`, `/forget-type`,
/// `/forget-source` — bulk soft-delete with mandatory two-shot
/// confirmation (`--yes` flag) and `--dry-run` preview. Always tagged
/// `DeletedBy::UserCommand`; the audit row carries the optional
/// `--reason` text. Never matches history rows.
pub(super) fn handle_forget_command(app: &mut App) {
    use gaviero_core::memory::ForgetFilter;
    use gaviero_core::memory::scope::MemoryType;
    use gaviero_core::memory::trust_defaults::MemorySource;

    let input = app.chat_state.take_input();
    let trimmed = input.trim();
    app.chat_state.add_user_message(trimmed);

    let (variant, rest) = if let Some(r) = trimmed.strip_prefix("/forget-scope") {
        ("scope", r)
    } else if let Some(r) = trimmed.strip_prefix("/forget-type") {
        ("type", r)
    } else if let Some(r) = trimmed.strip_prefix("/forget-source") {
        ("source", r)
    } else if let Some(r) = trimmed.strip_prefix("/forget") {
        ("query", r)
    } else {
        return;
    };

    let (flags, args) = parse_forget_flags(rest);
    let confirmed = flags.contains("--yes");
    let dry_run = flags.contains("--dry-run") || !confirmed;

    if args.trim().is_empty() {
        app.chat_state.add_system_message(
            "Usage:\n\
             /forget <query>            — fuzzy match (records and summaries; never history)\n\
             /forget-scope <scope_path> — every row at that scope (e.g. workspace, repo:<id>)\n\
             /forget-type <type>        — factual|procedural|decision|pattern|gotcha|...\n\
             /forget-source <source>    — user_remember|llm_extracted|llm_consolidated|...\n\
             Append --dry-run to preview, --yes to confirm. \
             Optional --reason \"<text>\" attaches to the audit rows.",
        );
        return;
    }

    let (reason, body) = extract_reason_flag(&args);
    let body = body.trim().to_string();

    let filter = match variant {
        "query" => ForgetFilter::ByQuery(body.clone()),
        "scope" => ForgetFilter::ByScope {
            scope_level: scope_level_for_path(&body),
            scope_path: body.clone(),
        },
        "type" => ForgetFilter::ByType(MemoryType::parse_str(body.trim().to_lowercase().as_str())),
        "source" => {
            ForgetFilter::BySource(MemorySource::parse_str(body.trim().to_lowercase().as_str()))
        }
        _ => unreachable!(),
    };

    let Some(writer) = app.memory_writer.clone() else {
        app.chat_state
            .add_system_message("Memory writer not initialised; cannot run /forget.");
        return;
    };

    let tx = app.event_tx.clone();
    let header = if dry_run {
        format!("/forget {variant} (dry-run): \"{body}\"")
    } else {
        format!("/forget {variant} (live): \"{body}\"")
    };
    tokio::spawn(async move {
        let body_msg = match writer.bulk_forget(filter, dry_run, reason).await {
            Ok(report) => format_forget_report(&header, &report, dry_run),
            Err(e) => format!("/forget failed: {e}"),
        };
        let _ = tx.send(Event::MessageComplete {
            conv_id: String::new(),
            role: "system".to_string(),
            content: body_msg,
        });
    });
}

/// Pull recognized flag tokens (`--dry-run`, `--yes`) off the front of
/// `rest`, returning the residual argument text. Multiple flags allowed
/// in any order; unknown `--*` tokens are kept in the body so the
/// caller can complain if they want.
fn parse_forget_flags(rest: &str) -> (std::collections::HashSet<&'static str>, String) {
    let mut flags = std::collections::HashSet::new();
    let mut residual: Vec<&str> = Vec::new();
    for tok in rest.split_whitespace() {
        match tok {
            "--dry-run" => {
                flags.insert("--dry-run");
            }
            "--yes" => {
                flags.insert("--yes");
            }
            other => residual.push(other),
        }
    }
    (flags, residual.join(" "))
}

/// Pull a `--reason "<text>"` argument off `args`. Reason quoting is
/// shell-style: `--reason X` for one-word reasons, `--reason "X Y Z"`
/// for multi-word ones. Returns `(reason, body_without_reason)`.
fn extract_reason_flag(args: &str) -> (Option<String>, String) {
    let s = args.trim();
    let Some(idx) = s.find("--reason") else {
        return (None, s.to_string());
    };
    let before = s[..idx].trim();
    let after = s[idx + "--reason".len()..].trim_start();
    if let Some(rest_q) = after.strip_prefix('"')
        && let Some(end) = rest_q.find('"')
    {
        let reason = &rest_q[..end];
        let tail = rest_q[end + 1..].trim();
        let body = if tail.is_empty() {
            before.to_string()
        } else {
            format!("{before} {tail}")
        };
        return (Some(reason.to_string()), body);
    }
    let mut iter = after.split_whitespace();
    let first = iter.next().unwrap_or("").to_string();
    let tail: Vec<&str> = iter.collect();
    let body = if tail.is_empty() {
        before.to_string()
    } else {
        format!("{before} {}", tail.join(" "))
    };
    (Some(first), body)
}

fn scope_level_for_path(path: &str) -> i32 {
    if path == "global" {
        gaviero_core::memory::scope::SCOPE_GLOBAL
    } else if path == "workspace" {
        gaviero_core::memory::scope::SCOPE_WORKSPACE
    } else if path.contains("/run:") {
        gaviero_core::memory::scope::SCOPE_RUN
    } else if path.contains("/module:") {
        gaviero_core::memory::scope::SCOPE_MODULE
    } else {
        gaviero_core::memory::scope::SCOPE_REPO
    }
}

fn format_forget_report(
    header: &str,
    report: &gaviero_core::memory::BulkForgetReport,
    dry_run: bool,
) -> String {
    if report.candidates.is_empty() {
        return format!(
            "{header}\nNothing matched. (Records and summaries only — history is excluded by design.)"
        );
    }
    let kinds: Vec<String> = report
        .kind_breakdown
        .iter()
        .map(|(k, n)| format!("{k}={n}"))
        .collect();
    let scopes: Vec<String> = report
        .scope_breakdown
        .iter()
        .map(|(s, n)| format!("{s}={n}"))
        .collect();
    if dry_run {
        format!(
            "{header}\n  matches: {}\n  kinds:   {}\n  scopes:  {}\n  Re-run with --yes to confirm. \
             /restore <store>/<audit-id> (ids in the Deletions tab) can undo each row within the retention window.",
            report.candidates.len(),
            kinds.join(", "),
            scopes.join(", "),
        )
    } else {
        format!(
            "{header}\n  deleted: {} (audit rows written; undo with /restore <store>/<id> or /restore --since)\n  kinds:   {}\n  scopes:  {}",
            report.deleted,
            kinds.join(", "),
            scopes.join(", "),
        )
    }
}

/// Tier C / C2.4: `/forget-history` — two-step-confirmed redaction
/// of a single history row. Three chances to back out:
///   1. `/forget-history <memory_id>` (or `--turn <turn_id>`) — prints
///      the row, asks for the id again with `--confirm <id>`.
///   2. `/forget-history --confirm <id>` — asks for the literal word
///      `REDACT` plus a reason, via `--confirm <id> REDACT <reason>`.
///   3. Sends the [`WriterMessage::RedactHistory`] message and
///      reports the audit id.
///
/// Settings gate: `memory.forget.allowHistoryRedaction` (default
/// `true`) — workspaces under strict audit can disable the path
/// entirely.
pub(super) fn handle_forget_history_command(app: &mut App) {
    use gaviero_core::workspace::settings as S;

    let input = app.chat_state.take_input();
    let trimmed = input.trim();
    app.chat_state.add_user_message(trimmed);

    let workspace_root = app
        .workspace
        .roots()
        .first()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let allow = app
        .workspace
        .resolve_setting(
            S::MEMORY_FORGET_ALLOW_HISTORY_REDACTION,
            Some(&workspace_root),
        )
        .as_bool()
        .unwrap_or(true);
    if !allow {
        app.chat_state.add_system_message(
            "/forget-history is disabled in this workspace \
             (memory.forget.allowHistoryRedaction = false). \
             History rows are immutable.",
        );
        return;
    }

    let rest = trimmed
        .strip_prefix("/forget-history")
        .unwrap_or("")
        .trim()
        .to_string();

    if rest.is_empty() {
        app.chat_state.add_system_message(
            "Usage:\n\
             /forget-history <memory_id>                 — preview the row\n\
             /forget-history --confirm <memory_id>       — second-step prompt\n\
             /forget-history --confirm <memory_id> REDACT <reason>\n\
                                                          — execute the redaction\n\
             Redaction is one-way: the transcript is replaced with a tombstone \
             (sha + timestamp + reason). The row continues to exist; only its \
             content is wiped. Use /forget on derived records if you want \
             reversible deletion instead.",
        );
        return;
    }

    let Some(writer) = app.memory_writer.clone() else {
        app.chat_state
            .add_system_message("Memory writer not initialised; cannot run /forget-history.");
        return;
    };
    let Some(memory) = app.memory.clone() else {
        app.chat_state
            .add_system_message("Memory store not initialised; cannot run /forget-history.");
        return;
    };

    let tx = app.event_tx.clone();
    let words: Vec<&str> = rest.split_whitespace().collect();
    let confirm_idx = words.iter().position(|w| *w == "--confirm");

    // Step 1: preview-only.
    if confirm_idx.is_none() {
        let id_str = words.first().copied().unwrap_or("");
        let Ok(id) = id_str.parse::<i64>() else {
            app.chat_state.add_system_message(
                "/forget-history: expected a numeric memory id (`/forget-history <id>`).",
            );
            return;
        };
        tokio::spawn(async move {
            let body = match memory.workspace().read_history_content(id).await {
                Ok(Some(content)) => format!(
                    "/forget-history (preview) row {id}:\n  {}\n\
                     Type `/forget-history --confirm {id}` to proceed to the second-step prompt. \
                     This redaction CANNOT be undone.",
                    content.lines().take(5).collect::<Vec<_>>().join("\n  ")
                ),
                Ok(None) => format!(
                    "/forget-history: no history row at id {id} (already redacted? wrong id?)"
                ),
                Err(e) => format!("/forget-history preview failed: {e}"),
            };
            let _ = tx.send(Event::MessageComplete {
                conv_id: String::new(),
                role: "system".to_string(),
                content: body,
            });
        });
        return;
    }

    // Step 2/3: confirm form: `--confirm <id> [REDACT <reason...>]`.
    let confirm_idx = confirm_idx.unwrap();
    let id_word = words.get(confirm_idx + 1).copied().unwrap_or("");
    let Ok(id) = id_word.parse::<i64>() else {
        app.chat_state
            .add_system_message("/forget-history --confirm: missing or non-numeric memory id.");
        return;
    };
    let redact_idx = words.iter().position(|w| *w == "REDACT");
    let Some(redact_idx) = redact_idx else {
        // Step 2: print the literal-REDACT prompt and wait for the user.
        app.chat_state.add_system_message(&format!(
            "/forget-history (step 2): about to redact memory id {id}. \
             Type `/forget-history --confirm {id} REDACT <reason>` to proceed. \
             This redaction CANNOT be undone."
        ));
        return;
    };
    let reason = words[redact_idx + 1..].join(" ").trim().to_string();
    if reason.is_empty() {
        app.chat_state.add_system_message(
            "/forget-history --confirm: a non-empty reason is required after REDACT.",
        );
        return;
    }

    tokio::spawn(async move {
        let body = match writer.redact_history(id, reason).await {
            Ok(audit_id) => format!(
                "✓ /forget-history: row {id} redacted; audit {audit_id} written. \
                 The transcript has been permanently replaced with a tombstone."
            ),
            Err(e) => format!("/forget-history failed: {e}"),
        };
        let _ = tx.send(Event::MessageComplete {
            conv_id: String::new(),
            role: "system".to_string(),
            content: body,
        });
    });
}

/// Tier C / C2.2: `/restore <id>` (`<store>/<id>`, or a bare id that
/// names a deletion in one store) and `/restore --since <duration>`
/// (every store). Replays soft-deleted rows through the dedup pipeline. Refused for
/// `user_redaction` audit rows (see C2.4). `--since` accepts SQLite
/// relative-datetime fragments (`2 hours`, `7 days`, `30 minutes`).
pub(super) fn handle_restore_command(app: &mut App) {
    let input = app.chat_state.take_input();
    let trimmed = input.trim();
    app.chat_state.add_user_message(trimmed);

    let rest = trimmed
        .strip_prefix("/restore")
        .unwrap_or("")
        .trim()
        .to_string();

    if rest.is_empty() {
        app.chat_state.add_system_message(
            "Usage: /restore <store>/<deletion-id>  (or a bare id)\n       /restore --since <N hours|N days|N minutes>",
        );
        return;
    }

    let Some(writer) = app.memory_writer.clone() else {
        app.chat_state
            .add_system_message("Memory writer not initialised; cannot restore.");
        return;
    };

    let tx = app.event_tx.clone();

    if let Some(window) = rest.strip_prefix("--since") {
        let since_offset = match parse_restore_since_window(window.trim()) {
            Ok(s) => s,
            Err(e) => {
                app.chat_state
                    .add_system_message(&format!("/restore --since: {e}"));
                return;
            }
        };
        tokio::spawn(async move {
            let body = match writer.restore_deletions_since(&since_offset).await {
                Ok(outcomes) if outcomes.is_empty() => {
                    "/restore: no soft-deleted rows in that window.".to_string()
                }
                Ok(outcomes) => format_restore_summary(&outcomes),
                Err(e) => format!("/restore --since failed: {e}"),
            };
            let _ = tx.send(Event::MessageComplete {
                conv_id: String::new(),
                role: "system".to_string(),
                content: body,
            });
        });
        return;
    }

    let Some(stores) = app.memory.clone() else {
        app.chat_state
            .add_system_message("Memory not initialised; cannot restore.");
        return;
    };

    tokio::spawn(async move {
        let body = match stores.resolve_deletion_ref(&rest).await {
            Err(e) => format!("/restore: {e}"),
            Ok((store, id)) => {
                let aid = format!("{}/{id}", store.label());
                match writer.restore_deletion(store, id).await {
                    Ok(outcome) => format_restore_outcome(&aid, &outcome),
                    Err(e) => format!("/restore {aid} failed: {e}"),
                }
            }
        };
        let _ = tx.send(Event::MessageComplete {
            conv_id: String::new(),
            role: "system".to_string(),
            content: body,
        });
    });
}

/// Parse `/restore --since <N> <unit>` into the SQLite relative-
/// datetime fragment that the store API expects (e.g. `"-2 hours"`).
/// Accepts singular and plural unit names, leading minus is added by
/// us so the user spec stays positive.
fn parse_restore_since_window(spec: &str) -> Result<String, String> {
    let s = spec.trim();
    if s.is_empty() {
        return Err("missing duration (e.g. `2 hours`, `7 days`)".into());
    }
    let mut it = s.split_whitespace();
    let n: u32 = it
        .next()
        .ok_or_else(|| "missing count".to_string())?
        .parse()
        .map_err(|_| "count must be a positive integer".to_string())?;
    let unit_raw = it.next().ok_or_else(|| "missing unit".to_string())?;
    let unit = match unit_raw.trim_end_matches('s') {
        "minute" | "min" => "minutes",
        "hour" | "hr" => "hours",
        "day" => "days",
        other => {
            return Err(format!(
                "unsupported unit `{other}` (use minutes / hours / days)"
            ));
        }
    };
    Ok(format!("-{n} {unit}"))
}

/// `aid` is the qualified audit id (`<store>/<id>`).
fn format_restore_outcome(aid: &str, o: &gaviero_core::memory::RestoreOutcome) -> String {
    use gaviero_core::memory::RestoreOutcome::*;
    match o {
        Inserted { new_memory_id, .. } => {
            format!("✓ /restore: audit {aid} reinstated as new memory id {new_memory_id}.")
        }
        Deduplicated {
            surviving_memory_id,
            ..
        } => format!(
            "✓ /restore: audit {aid} merged into existing memory {surviving_memory_id} (dedup hit)."
        ),
        AlreadyCovered { .. } => format!(
            "✓ /restore: audit {aid} already covered at a broader scope; nothing new written."
        ),
        Refused { reason, .. } => format!("✗ /restore refused for audit {aid}: {reason}"),
    }
}

fn format_restore_summary(outcomes: &[gaviero_core::memory::RestoreOutcome]) -> String {
    use gaviero_core::memory::RestoreOutcome::*;
    let mut inserted = 0u32;
    let mut deduped = 0u32;
    let mut covered = 0u32;
    let mut refused = 0u32;
    for o in outcomes {
        match o {
            Inserted { .. } => inserted += 1,
            Deduplicated { .. } => deduped += 1,
            AlreadyCovered { .. } => covered += 1,
            Refused { .. } => refused += 1,
        }
    }
    format!(
        "/restore --since: {} processed (inserted {inserted}, deduped {deduped}, covered {covered}, refused {refused}).",
        outcomes.len()
    )
}

/// Tier B / B1: `/reembed` — re-embed every memory under the currently
/// configured embedder. Runs on a tokio task so the TUI stays
/// responsive; takes a `.bak-<ts>` of `memory.db` before mutating
/// (mandatory rollback path), then streams progress as system messages.
///
/// The configured embedder comes from `memory.embedder.model`; if it
/// matches what's already stamped in `_gaviero_meta.embedder_model`,
/// the run still goes through but every row hits the
/// `current_model == new_model_id` skip path inside `reembed_all`.
pub(super) fn handle_reembed_command(app: &mut App) {
    use gaviero_core::workspace::settings as S;
    let _ = app.chat_state.take_input();
    app.chat_state.add_user_message("/reembed");

    let Some(store) = app.memory.clone() else {
        app.chat_state
            .add_system_message("Memory not initialized; cannot run /reembed.");
        return;
    };

    let root = app
        .workspace
        .roots()
        .first()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let new_model = app
        .workspace
        .resolve_setting(S::MEMORY_EMBEDDER_MODEL, Some(&root))
        .as_str()
        .unwrap_or("nomic")
        .to_string();
    let batch_size = app
        .workspace
        .resolve_setting(S::MEMORY_EMBEDDER_REEMBED_BATCH_SIZE, Some(&root))
        .as_u64()
        .unwrap_or(32) as usize;

    let tx = app.event_tx.clone();
    tokio::spawn(async move {
        let _ = tx.send(Event::MessageComplete {
            conv_id: String::new(),
            role: "system".to_string(),
            content: format!(
                "Re-embedding memories with `{new_model}` (batch {batch_size}). \
                 A `.bak-<ts>` of memory.db is taken first."
            ),
        });

        // Load the new embedder OUTSIDE the spawn-blocking — ONNX init
        // is CPU-heavy, so push it off the runtime.
        let new_model_for_load = new_model.clone();
        let new_embedder = match tokio::task::spawn_blocking(move || {
            gaviero_core::memory::build_embedder_by_name(&new_model_for_load)
        })
        .await
        {
            Ok(Ok(e)) => e,
            Ok(Err(e)) => {
                let _ = tx.send(Event::MessageComplete {
                    conv_id: String::new(),
                    role: "system".to_string(),
                    content: format!("/reembed: failed to load `{new_model}`: {e}"),
                });
                return;
            }
            Err(e) => {
                let _ = tx.send(Event::MessageComplete {
                    conv_id: String::new(),
                    role: "system".to_string(),
                    content: format!("/reembed: embedder load panicked: {e}"),
                });
                return;
            }
        };

        // Reembed currently runs against the workspace store only.
        // Per-folder reembed is a follow-up: extend reembed_all to
        // accept &MemoryStores and iterate opened_stores().
        let workspace_store = store.workspace().clone();
        match gaviero_core::memory::reembed_migration::reembed_all(
            &workspace_store,
            new_embedder,
            batch_size,
            None,
        )
        .await
        {
            Ok(report) => {
                let _ = tx.send(Event::MessageComplete {
                    conv_id: String::new(),
                    role: "system".to_string(),
                    content: format!(
                        "/reembed done: {} re-embedded, {} skipped, {} failed (total {}). Backup: {}",
                        report.re_embedded,
                        report.skipped,
                        report.failed,
                        report.total,
                        report
                            .backup_path
                            .map(|p| p.display().to_string())
                            .unwrap_or_else(|| "(in-memory store; no backup)".into()),
                    ),
                });
            }
            Err(e) => {
                let _ = tx.send(Event::MessageComplete {
                    conv_id: String::new(),
                    role: "system".to_string(),
                    content: format!("/reembed failed: {e}"),
                });
            }
        }
    });
}

pub(super) fn handle_remember_command(app: &mut App) {
    let input = app.chat_state.take_input();
    let trimmed = input.trim();

    // Parse variant from the head word.
    let (variant, rest) = if let Some(r) = trimmed.strip_prefix("/remember-here") {
        ("here", r)
    } else if let Some(r) = trimmed.strip_prefix("/remember-module") {
        ("module", r)
    } else if let Some(r) = trimmed.strip_prefix("/remember-workspace") {
        ("workspace", r)
    } else if let Some(r) = trimmed.strip_prefix("/remember-global") {
        ("global", r)
    } else if let Some(r) = trimmed.strip_prefix("/remember") {
        ("", r)
    } else {
        return;
    };
    let text = rest.trim();

    if text.is_empty() {
        app.chat_state.add_system_message(
            "Usage: /remember <text> (default scope)\n\
             /remember-here <text>       — Run (dies with session)\n\
             /remember-module <text>     — Module (current file's dir)\n\
             /remember-workspace <text>  — Workspace\n\
             /remember-global <text>     — Global\n\
             Default scope is configurable via memory.remember.defaultScope.",
        );
        return;
    }

    app.chat_state.add_user_message(&input);

    let Some(ref writer) = app.memory_writer else {
        app.chat_state.add_system_message(
            "Memory is not available (initialization may still be in progress).",
        );
        return;
    };

    let (scope, scope_label, fallback_note) = match resolve_remember_scope(app, variant) {
        Ok(v) => v,
        Err(e) => {
            app.chat_state
                .add_system_message(&format!("/remember: {e}"));
            return;
        }
    };
    if let Some(note) = &fallback_note {
        app.chat_state.add_system_message(note);
    }

    // A2: before writing, check for a near-duplicate at a broader scope
    // so we can print the "reinforced" confirmation instead of a plain
    // insertion badge. The check uses `search_scoped` with the target
    // scope's MemoryScope chain.
    let writer = writer.clone();
    let content = text.to_string();
    let tx = app.event_tx.clone();
    let conv_id = app.chat_state.active_conversation_id().to_string();
    let memory = app.memory.clone();
    let show_badge = app
        .workspace
        .resolve_setting(
            gaviero_core::workspace::settings::MEMORY_REMEMBER_SHOW_SCOPE_BADGE,
            None,
        )
        .as_bool()
        .unwrap_or(true);
    let show_reinforce = app
        .workspace
        .resolve_setting(
            gaviero_core::workspace::settings::MEMORY_REMEMBER_SHOW_SIMILARITY_ON_REINFORCE,
            None,
        )
        .as_bool()
        .unwrap_or(true);
    let workspace_root = app
        .workspace
        .roots()
        .first()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::path::PathBuf::from("."));

    tokio::spawn(async move {
        // Pre-check: do we have a very similar memory at a broader scope?
        // Prefix the scope chain from the configured workspace down to
        // Module so cascading search covers everything wider than Run.
        let reinforce_hit: Option<(String, f32)> = match &memory {
            Some(mem) => {
                let mscope = gaviero_core::memory::MemoryScope::from_context(
                    &workspace_root,
                    Some(&workspace_root),
                    None,
                    None,
                );
                let cfg =
                    gaviero_core::memory::SearchConfig::new(&content, mscope).with_max_results(1);
                match mem.workspace().search_scoped(&cfg).await {
                    Ok(ref results) if !results.is_empty() && results[0].raw_similarity >= 0.90 => {
                        let m = &results[0];
                        let label = match m.scope_level {
                            0 => "Global",
                            1 => "Workspace",
                            2 => "Repo",
                            3 => "Module",
                            _ => "Run",
                        };
                        Some((label.to_string(), m.raw_similarity))
                    }
                    _ => None,
                }
            }
            None => None,
        };

        match writer.user_remember_scoped(scope, content.clone()).await {
            Ok(result) => {
                let badge = if show_badge {
                    format!("[{scope_label}] ")
                } else {
                    String::new()
                };
                let body = match (&result, &reinforce_hit) {
                    (_, Some((other_label, sim))) if show_reinforce => format!(
                        "✓ Reinforced existing [{other_label}] memory (similarity {sim:.2}): \
                         \"{content}\""
                    ),
                    (gaviero_core::memory::WriteResult::Deduplicated(_), _) => {
                        format!("✓ {badge}Already known: \"{content}\"")
                    }
                    (gaviero_core::memory::WriteResult::AlreadyCovered, _) => {
                        format!("✓ {badge}Covered by a broader scope; no new row: \"{content}\"")
                    }
                    _ => format!("✓ {badge}Remembered: \"{content}\""),
                };
                let _ = tx.send(Event::MessageComplete {
                    conv_id,
                    role: "system".to_string(),
                    content: body,
                });
            }
            Err(e) => {
                let msg = if e.to_string().contains("timeout") {
                    format!("⧖ Queued [{scope_label}] \"{content}\" (writer busy)")
                } else {
                    format!("Failed to store memory: {e}")
                };
                let _ = tx.send(Event::MessageComplete {
                    conv_id,
                    role: "system".to_string(),
                    content: msg,
                });
            }
        }
    });
}

pub(super) fn handle_attach_command(app: &mut App) {
    use crate::panels::agent_chat::AttachmentKind;

    let input = app.chat_state.take_input();
    let arg = input
        .trim()
        .strip_prefix("/attach")
        .unwrap_or("")
        .trim()
        .to_string();

    app.chat_state.add_user_message(&input);

    if arg.is_empty() {
        if app.chat_state.attachments.is_empty() {
            app.chat_state.add_system_message(
                "No attachments.\n\
                 Usage: /attach <path>  — attach a file\n\
                 Ctrl+V pastes clipboard images.\n\
                 /detach <name>         — remove an attachment\n\
                 /detach all            — remove all attachments",
            );
        } else {
            let list: Vec<String> = app
                .chat_state
                .attachments
                .iter()
                .map(|a| {
                    let kind = if a.kind == AttachmentKind::Image {
                        "image"
                    } else {
                        "text"
                    };
                    format!("  {} ({})", a.display_name, kind)
                })
                .collect();
            app.chat_state.add_system_message(&format!(
                "Attachments:\n{}\n\nUse /detach <name> or /detach all to remove.",
                list.join("\n")
            ));
        }
        return;
    }

    let root = app
        .workspace
        .roots()
        .first()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::path::PathBuf::from("."));

    let path = if std::path::Path::new(&arg).is_absolute() {
        std::path::PathBuf::from(&arg)
    } else {
        root.join(&arg)
    };

    if !path.exists() {
        app.chat_state
            .add_system_message(&format!("File not found: {}", path.display()));
        return;
    }

    if !path.is_file() {
        app.chat_state
            .add_system_message(&format!("Not a file: {}", path.display()));
        return;
    }

    let kind = match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase())
        .as_deref()
    {
        Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg") => AttachmentKind::Image,
        _ => AttachmentKind::Text,
    };

    let display_name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| arg.clone());

    app.chat_state.add_attachment(path, kind);
    app.chat_state
        .add_system_message(&format!("Attached: {}", display_name));
}

pub(super) fn handle_detach_command(app: &mut App) {
    let input = app.chat_state.take_input();
    let arg = input
        .trim()
        .strip_prefix("/detach")
        .unwrap_or("")
        .trim()
        .to_string();

    app.chat_state.add_user_message(&input);

    if arg.is_empty() {
        if app.chat_state.attachments.is_empty() {
            app.chat_state.add_system_message(
                "No attachments.\n\
                 Usage: /detach <name>  — remove one (Tab completes names)\n\
                 /detach all            — remove all",
            );
        } else {
            let list: Vec<String> = app
                .chat_state
                .attachments
                .iter()
                .map(|a| format!("  {}", a.display_name))
                .collect();
            app.chat_state.add_system_message(&format!(
                "Attachments:\n{}\n\n\
                 /detach <name>  — remove one (Tab completes)\n\
                 /detach all     — remove all",
                list.join("\n")
            ));
        }
        return;
    }

    if arg == "all" {
        let count = app.chat_state.attachments.len();
        app.chat_state.attachments.clear();
        app.chat_state
            .add_system_message(&format!("Removed {} attachment(s).", count));
    } else if app.chat_state.remove_attachment(&arg) {
        app.chat_state
            .add_system_message(&format!("Removed: {}", arg));
    } else {
        app.chat_state
            .add_system_message(&format!("No attachment named: {}", arg));
    }
}

/// The active conversation's `/add-dir` grants, numbered from 1 — the
/// numbers `/remove-dir <N>` takes.
fn add_dir_listing(grants: &[std::path::PathBuf]) -> String {
    if grants.is_empty() {
        return "No folders granted to this conversation.\n\
                Usage: /add-dir <path>  — let the agent read a folder outside the workspace \
                (read-only); /remove-dir [N] removes grants."
            .to_string();
    }
    let list: Vec<String> = grants
        .iter()
        .enumerate()
        .map(|(i, p)| format!("  {}. {}", i + 1, p.display()))
        .collect();
    format!(
        "Folders this conversation's agent may read (read-only):\n{}\n\
         /remove-dir <N> removes one, /remove-dir removes all.",
        list.join("\n")
    )
}

/// `/add-dir [path]`: grant the active conversation's agent read-only access
/// to a folder outside the workspace (`Conversation::session_read_folders`).
/// Grants survive `/reset`, `/clear` and `/handoff`; only `/remove-dir`
/// drops them. The bare form lists the grants, numbered from 1.
/// Desktop only: `/add-dir` is not in the remote allow-list.
pub(super) fn handle_add_dir_command(app: &mut App) {
    use gaviero_core::agent_guard::{SessionReadFolderCheck, check_session_read_folder};

    let input = app.chat_state.take_input();
    let arg = input
        .trim()
        .strip_prefix("/add-dir")
        .unwrap_or("")
        .trim()
        .to_string();
    app.chat_state.add_user_message(&input);
    let idx = app.chat_state.active_conv;

    if arg.is_empty() {
        let msg = add_dir_listing(&app.chat_state.conversations[idx].session_read_folders);
        app.chat_state.add_system_message_at(idx, &msg);
        return;
    }

    let root = app
        .workspace
        .roots()
        .first()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let additional_roots: Vec<std::path::PathBuf> = app
        .workspace
        .folders()
        .iter()
        .map(|f| f.path.clone())
        .filter(|p| p != &root)
        .collect();

    let checked = check_session_read_folder(
        &arg,
        &root,
        &additional_roots,
        &app.chat_state.conversations[idx].session_read_folders,
    );
    match checked {
        Err(reason) => {
            app.chat_state
                .add_system_message_at(idx, &format!("Cannot grant access: {reason}"));
        }
        Ok(SessionReadFolderCheck::AlreadyReadable(path, why)) => {
            app.chat_state.add_system_message_at(
                idx,
                &format!("{} is already readable: {why}.", path.display()),
            );
        }
        Ok(SessionReadFolderCheck::Grant(path)) => {
            let msg = format!(
                "Read access granted for this conversation: {}\n\
                 The agent can read and search it from the next prompt but cannot write \
                 there. /add-dir lists the granted folders; /remove-dir removes them.",
                path.display()
            );
            let conv = &mut app.chat_state.conversations[idx];
            conv.session_read_folders.push(path);
            conv.bump_revision();
            app.chat_state.add_system_message_at(idx, &msg);
            let model = app.chat_state.effective_model_at(idx).to_string();
            if let Some(notice) = crate::panels::agent_chat::add_dir_unsupported_notice(&model) {
                app.chat_state.add_system_message_at(idx, notice);
            }
        }
    }
}

/// `/remove-dir [N]`: the counterpart of `/add-dir`. Bare, it drops every
/// grant of the active conversation; with `N` it drops the Nth grant in the
/// order `/add-dir` lists them (1-based). Desktop only, like `/add-dir`.
pub(super) fn handle_remove_dir_command(app: &mut App) {
    let input = app.chat_state.take_input();
    let arg = input
        .trim()
        .strip_prefix("/remove-dir")
        .unwrap_or("")
        .trim()
        .to_string();
    app.chat_state.add_user_message(&input);
    let idx = app.chat_state.active_conv;
    let count = app.chat_state.conversations[idx].session_read_folders.len();

    if arg.is_empty() {
        let msg = if count == 0 {
            "No folders granted to this conversation.".to_string()
        } else {
            let conv = &mut app.chat_state.conversations[idx];
            conv.session_read_folders.clear();
            conv.bump_revision();
            format!(
                "Removed {count} granted folder(s). The agent loses read access from the next \
                 prompt."
            )
        };
        app.chat_state.add_system_message_at(idx, &msg);
        return;
    }

    let msg = match arg.parse::<usize>() {
        Ok(n) if n >= 1 && n <= count => {
            let conv = &mut app.chat_state.conversations[idx];
            let removed = conv.session_read_folders.remove(n - 1);
            conv.bump_revision();
            format!(
                "Removed read access for this conversation: {}\n\
                 The agent loses it from the next prompt.",
                removed.display()
            )
        }
        _ if count == 0 => format!(
            "No folder number {arg}: no folders are granted to this conversation."
        ),
        _ => format!(
            "No folder number {arg}. Usage: /remove-dir <N> with N from 1 to {count}, \
             or /remove-dir to remove all.\n{}",
            add_dir_listing(&app.chat_state.conversations[idx].session_read_folders)
        ),
    };
    app.chat_state.add_system_message_at(idx, &msg);
}

#[cfg(test)]
mod add_dir_tests {
    use super::*;

    fn test_app() -> (tempfile::TempDir, App) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".gaviero")).unwrap();
        std::fs::write(dir.path().join(".gaviero/settings.json"), "{}").unwrap();
        let ws = gaviero_core::workspace::Workspace::single_folder(dir.path().to_path_buf());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(ws, tx);
        app.chat_state.new_conversation();
        (dir, app)
    }

    fn run(app: &mut App, line: &str) {
        app.chat_state.text_input.text = line.to_string();
        handle_add_dir_command(app);
    }

    fn last_system(app: &App) -> String {
        let idx = app.chat_state.active_conv;
        app.chat_state.conversations[idx]
            .messages
            .iter()
            .rev()
            .find(|m| m.role == crate::panels::agent_chat::ChatRole::System)
            .map(|m| m.content.clone())
            .unwrap_or_default()
    }

    fn grants(app: &App) -> Vec<std::path::PathBuf> {
        let idx = app.chat_state.active_conv;
        app.chat_state.conversations[idx].session_read_folders.clone()
    }

    #[test]
    fn add_dir_grants_an_outside_folder() {
        let (_ws, mut app) = test_app();
        let outside = tempfile::tempdir().unwrap();
        run(&mut app, &format!("/add-dir {}", outside.path().display()));
        assert_eq!(grants(&app), vec![outside.path().to_path_buf()]);
        let idx = app.chat_state.active_conv;
        assert!(
            app.chat_state.conversations[idx]
                .messages
                .iter()
                .any(|m| m.content.starts_with("Read access granted")),
            "{}",
            last_system(&app)
        );
    }

    #[test]
    fn add_dir_refuses_a_missing_folder() {
        let (_ws, mut app) = test_app();
        let outside = tempfile::tempdir().unwrap();
        run(
            &mut app,
            &format!("/add-dir {}", outside.path().join("nope").display()),
        );
        assert!(grants(&app).is_empty());
        assert!(last_system(&app).starts_with("Cannot grant access"), "{}", last_system(&app));
    }

    #[test]
    fn add_dir_inside_workspace_is_already_readable() {
        let (ws, mut app) = test_app();
        std::fs::create_dir(ws.path().join("src")).unwrap();
        run(&mut app, "/add-dir src");
        assert!(grants(&app).is_empty());
        assert!(last_system(&app).contains("already readable"), "{}", last_system(&app));
    }

    #[test]
    fn bare_add_dir_lists_grants() {
        let (_ws, mut app) = test_app();
        run(&mut app, "/add-dir");
        assert!(last_system(&app).starts_with("No folders granted"));
        let outside = tempfile::tempdir().unwrap();
        run(&mut app, &format!("/add-dir {}", outside.path().display()));
        run(&mut app, "/add-dir");
        assert!(
            last_system(&app).contains(&outside.path().display().to_string()),
            "{}",
            last_system(&app)
        );
    }

    #[test]
    fn bare_add_dir_numbers_grants_from_one() {
        let (_ws, mut app) = test_app();
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        run(&mut app, &format!("/add-dir {}", a.path().display()));
        run(&mut app, &format!("/add-dir {}", b.path().display()));
        run(&mut app, "/add-dir");
        let listing = last_system(&app);
        assert!(
            listing.contains(&format!("  1. {}", a.path().display())),
            "{listing}"
        );
        assert!(
            listing.contains(&format!("  2. {}", b.path().display())),
            "{listing}"
        );
    }

    fn remove(app: &mut App, line: &str) {
        app.chat_state.text_input.text = line.to_string();
        handle_remove_dir_command(app);
    }

    fn three_grants(app: &mut App) -> Vec<tempfile::TempDir> {
        let dirs: Vec<tempfile::TempDir> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
        for d in &dirs {
            run(app, &format!("/add-dir {}", d.path().display()));
        }
        assert_eq!(grants(app).len(), 3);
        dirs
    }

    #[test]
    fn remove_dir_n_removes_the_nth_grant() {
        let (_ws, mut app) = test_app();
        let dirs = three_grants(&mut app);
        remove(&mut app, "/remove-dir 2");
        assert_eq!(
            grants(&app),
            vec![dirs[0].path().to_path_buf(), dirs[2].path().to_path_buf()]
        );
        assert!(last_system(&app).starts_with("Removed read access"), "{}", last_system(&app));
    }

    #[test]
    fn bare_remove_dir_removes_every_grant() {
        let (_ws, mut app) = test_app();
        three_grants(&mut app);
        remove(&mut app, "/remove-dir");
        assert!(grants(&app).is_empty());
        assert!(last_system(&app).starts_with("Removed 3"), "{}", last_system(&app));
        remove(&mut app, "/remove-dir");
        assert!(last_system(&app).starts_with("No folders granted"), "{}", last_system(&app));
    }

    #[test]
    fn remove_dir_rejects_out_of_range_or_non_numeric() {
        let (_ws, mut app) = test_app();
        three_grants(&mut app);
        for bad in ["/remove-dir 0", "/remove-dir 4", "/remove-dir two"] {
            remove(&mut app, bad);
            assert_eq!(grants(&app).len(), 3, "{bad}");
            assert!(last_system(&app).starts_with("No folder number"), "{}", last_system(&app));
        }
    }

    #[test]
    fn add_dir_is_not_allowed_remotely() {
        assert!(!crate::app::remote::REMOTE_ALLOWED_SLASH.contains(&"/add-dir"));
        assert!(!crate::app::remote::REMOTE_ALLOWED_SLASH.contains(&"/remove-dir"));
    }
}
