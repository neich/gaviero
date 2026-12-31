use super::*;

/// Phone notifications go through gaviero-relay and do not honour terminal
/// focus — the phone is the point. Still requires
/// `notifications.agentFinished.enabled` / `agentWaiting.enabled`
/// (`desktop_event_enabled`). The relay gets only
/// `{machine, workspace, conv, kind}`, never the body.
fn notify_phone(
    app: &App,
    event: crate::notify::NotifyEvent,
    desktop_event_enabled: bool,
    conv_id: &str,
) {
    if !desktop_event_enabled {
        return;
    }
    if let crate::app::remote::RemoteStatus::Running(started) = &app.remote.status
        && let Some(relay) = &started.relay
    {
        use gaviero_remote::relay_client::RelayNotifyKind;
        relay.notify(
            match event {
                crate::notify::NotifyEvent::AgentFinished => RelayNotifyKind::AgentFinished,
                crate::notify::NotifyEvent::AgentWaiting => RelayNotifyKind::AgentWaiting,
            },
            conv_id,
        );
    }
}

/// System chat notice for a reranker that fell back to composite-only
/// ranking. `None` when the user configured no reranker (`""` / `"none"`)
/// and nothing failed; otherwise the reason, so the fallback is not
/// visible only in `gaviero.log`.
fn reranker_fallback_notice(model: &str, error: Option<&str>) -> Option<String> {
    if let Some(e) = error {
        return Some(format!(
            "Memory reranker `{model}` failed to load ({e}); retrieval is using composite \
             ranking only. Details in gaviero.log."
        ));
    }
    match model.trim().to_ascii_lowercase().as_str() {
        "" | "none" => None,
        _ => Some(format!(
            "Memory reranker `{model}` is not a known model; retrieval is using composite \
             ranking only. Set `memory.reranker.model` to `minilm`, `gte-reranker-modernbert`, \
             `gte-reranker-modernbert-int8`, or `none`."
        )),
    }
}

/// Send the messages of a conversation whose `seq` is `wanted` to the phone.
fn mirror_messages(app: &mut App, conv_idx: usize, wanted: impl Fn(u64) -> bool) {
    use gaviero_remote::envelope::{MessageComplete, ServerFrame};
    let conv = &app.chat_state.conversations[conv_idx];
    for message in conv.messages.iter().filter(|m| wanted(m.seq)) {
        app.remote.push_frame(ServerFrame::MessageComplete(MessageComplete {
            conv_id: conv.id.clone(),
            message: crate::app::projection::message_dto(message),
        }));
    }
    app.remote.bump_global();
}

pub(super) fn handle_event(app: &mut App, event: Event) {
    match event {
        // The one key decision is `key_route::route_key`; this only carries
        // out the route it picks.
        Event::Key(key) => {
            use super::key_route::{KeyContext, KeyRoute, Modal, PanelEscape, route_key};
            match route_key(&KeyContext::of(app), &key) {
                KeyRoute::Modal(Modal::DiskConflict) => {
                    super::agent_writes::handle_disk_conflict_key(app, &key);
                }
                KeyRoute::Modal(Modal::SettingsError) => super::session::handle_settings_error_key(app, &key),
                // The save already wrote the file; this modal only reports
                // what the grammar rejected, so any key dismisses it.
                KeyRoute::Modal(Modal::SyntaxError) => super::session::handle_syntax_error_key(app, &key),
                // "New version installed, restart manually" — informational.
                KeyRoute::Modal(Modal::RestartPopup) => super::restart::handle_popup_key(app),
                KeyRoute::Modal(Modal::CodexTrust) => super::session::handle_codex_trust_key(app, &key),
                KeyRoute::Modal(Modal::QuitConfirm) => handle_quit_confirm_key(app, &key),
                KeyRoute::Modal(Modal::CloseChat) => super::close_chat::handle_key(app, &key),
                KeyRoute::Modal(Modal::BulkConfirm) => handle_bulk_confirm_key(app, &key),
                KeyRoute::Modal(Modal::TreeDialog) => app.handle_dialog_key(&key),
                KeyRoute::Modal(Modal::LocationPicker) => {
                    super::nav::handle_picker_key(app, &key);
                }
                KeyRoute::TerminalCopy => {
                    let text = app
                        .terminal_manager
                        .active_instance_mut()
                        .and_then(|inst| app.terminal_selection.extract_text(inst.screen_mut()));
                    if let Some(text) = text {
                        app.set_clipboard(&text);
                    }
                    app.terminal_selection.clear();
                }
                KeyRoute::TerminalBytes => {
                    if let Some(inst) = app.terminal_manager.active_instance_mut() {
                        let bytes = crate::panels::terminal::key_event_to_bytes(
                            &key,
                            inst.screen().application_cursor(),
                        );
                        if !bytes.is_empty() {
                            inst.screen_mut().set_scrollback(0);
                            inst.write_input(&bytes);
                            app.terminal_selection.clear();
                        }
                    }
                }
                KeyRoute::MoveMode => app.handle_move_key(&key),
                KeyRoute::BulkMoveDest => app.handle_bulk_move_key(&key),
                KeyRoute::CloseFindBar => super::editing::close_find_bar(app),
                // Each steps back one level, or does nothing at the top.
                KeyRoute::PanelEscape(PanelEscape::History) => {
                    super::side_panel::handle_history_panel_escape(app);
                }
                KeyRoute::PanelEscape(PanelEscape::Swarm) => {
                    super::swarm_run::handle_escape(app);
                }
                KeyRoute::PanelEscape(PanelEscape::Queue) => {
                    super::queue_run::handle_escape(app);
                }
                // Windows: after a clipboard-backed paste, ConPTY may still
                // inject leftover key events from the same gesture (often a
                // lone `\` that never reaches the Paste coalescer's length bar).
                KeyRoute::DropPasteStraggler => {}
                KeyRoute::Action(action) => app.handle_action(action),
            }
        }
        Event::Paste(text) => {
            // The same dialog gate as keys; a pending review locks pastes too.
            let ctx = super::key_route::KeyContext::of(app);
            if ctx.review || ctx.modal().is_some() {
                return;
            }
            // Terminal delivered a paste — cancel the Windows Ctrl+V image fallback.
            app.clear_windows_ctrl_v_pending();
            if app.focus == Focus::Terminal
                && let Some(inst) = app.terminal_manager.active_instance_mut()
                && inst.spawned
            {
                let bytes =
                    crate::panels::terminal::paste_bytes(inst.screen().bracketed_paste(), &text);
                inst.write_input(&bytes);
                return;
            }
            app.handle_paste(&text);
        }
        Event::Mouse(mouse) => {
            // Ctrl+wheel belongs to the host terminal (font zoom), whatever
            // is open in gaviero.
            if crate::platform::is_terminal_zoom_gesture(&mouse) {
                app.begin_zoom_passthrough();
                return;
            }
            // The same dialog gate as keys: no click lands behind a dialog.
            // (A pending review is handled inside, per region.)
            use super::key_route::{KeyContext, Modal};
            match KeyContext::of(app).modal() {
                None => app.handle_mouse(mouse),
                Some(Modal::LocationPicker) => super::nav::handle_picker_mouse(app, &mouse),
                Some(_) => {}
            }
        }
        Event::Resize(_w, _h) => {
            app.needs_full_redraw = true;
            app.extend_zoom_passthrough();
            // A font zoom changes the size of a cell, and with it every picture.
            if app.pictures.on() {
                app.pictures.refresh_cell_px();
            }
            // Mux / WT resize is a known trigger for dropping pane mouse
            // modes (and, one layer up, the psmux client's registration).
            // Re-assert immediately so drag selection recovers with the
            // resize rather than waiting for the throttled tick keep-alive.
            app.maybe_reassert_vt_mouse(true);
        }
        Event::TerminalFocus(focused) => {
            app.terminal_has_focus = focused;
            // A focus-gain often follows a mux window switch or reattach —
            // the moment an outer multiplexer is most likely to have lost
            // this pane's mouse-mode registration. Re-assert immediately.
            if focused {
                app.maybe_reassert_vt_mouse(true);
            }
        }
        // The terminal is gone (SSH tab closed, connection lost): leave
        // through the normal exit path now, without asking — the same as
        // the session host's `exit` control.
        Event::HangUp => app.should_quit = true,
        Event::FileChanged(path) => {
            // Queue the path for the folder's graph writer (never blocks).
            app.graph_services.notify_changed(std::slice::from_ref(&path));
            if app.skill_catalog.needs_rebuild_for(&path) {
                app.rebuild_skill_catalog();
            }
            if gaviero_core::scripts::ScriptCatalog::needs_rebuild(&path)
                && app.swarm_dashboard.view
                    == crate::panels::swarm_dashboard::SwarmView::Picker
            {
                super::swarm_run::refresh_picker(app);
            }
            if path.file_name().is_some_and(|n| n == ".gitignore") {
                app.search_panel.invalidate_file_index();
            }
            app.handle_file_changed(&path);
        }
        Event::FileTreeChanged(paths) => {
            app.graph_services.notify_changed(&paths);
            // A file replaced instead of written in place — an atomic save's
            // rename, a delete + create (git) — is reported only here. Open
            // buffers follow it under the same rule as `FileChanged`.
            for path in &paths {
                app.handle_file_changed(path);
            }
            // A picture that was missing may be there now.
            app.pictures.forget_failed();
            app.refresh_file_tree();
            app.refresh_git_panel();
        }
        Event::ProposalCreated(proposal) => {
            // Remote projection (A4/A5): full-hunk lifecycle frame before
            // the overlay takes ownership of the proposal.
            let revision = app.remote.proposal_revision(proposal.id);
            let dto = crate::app::projection::proposal_dto(app, &proposal, revision);
            app.remote
                .push_frame(gaviero_remote::envelope::ServerFrame::ProposalCreated(
                    gaviero_remote::envelope::ProposalEvent { proposal: dto },
                ));
            app.remote.bump_global();
            app.enter_review_mode(*proposal);
        }
        Event::ProposalUpdated(id) => {
            review::sync_batch_proposal_from_gate(app, id);
            // Gate-side state moved (conflicts/supersede): bump the token
            // and mirror the refreshed proposal.
            let revision = app.remote.bump_proposal_revision(id);
            let wg = app.write_gate.clone();
            let dto = match wg.try_lock() {
                Ok(gate) => gate
                    .get_proposal(id)
                    .map(|p| crate::app::projection::proposal_dto(app, p, revision)),
                Err(_) => {
                    app.remote.snapshot_dirty = true;
                    None
                }
            };
            if let Some(dto) = dto {
                app.remote
                    .push_frame(gaviero_remote::envelope::ServerFrame::ProposalUpdated(
                        gaviero_remote::envelope::ProposalEvent { proposal: dto },
                    ));
            }
            app.remote.bump_global();
        }
        Event::BatchProposalSynced {
            id,
            conflicts_with,
            superseded,
        } => {
            review::apply_batch_proposal_sync(app, id, conflicts_with, superseded);
        }
        Event::ProposalFinalized(path_str) => {
            let path = std::path::PathBuf::from(&path_str);
            if path.exists() {
                app.open_file(&path);
            }
            app.refresh_file_tree();
        }
        Event::StreamChunk { conv_id, text } => {
            app.chat_state.append_stream_chunk_to(&conv_id, &text);
        }
        Event::ToolCallStarted { conv_id, tool_name } => {
            app.chat_state.add_tool_call_to(&conv_id, &tool_name);
        }
        Event::StreamingStatus { conv_id, status } => {
            if let Some(idx) = app.chat_state.find_conv_idx(&conv_id) {
                app.chat_state.conversations[idx].streaming_status = status;
            }
        }
        Event::BackgroundTaskStarted {
            conv_id,
            task_id,
            description,
        } => {
            app.chat_state
                .background_task_started_to(&conv_id, &task_id, &description);
        }
        Event::BackgroundTaskFinished {
            conv_id,
            task_id,
            status,
            summary,
        } => {
            app.chat_state
                .background_task_finished_to(&conv_id, &task_id, &status, &summary);
        }
        Event::MessageComplete {
            conv_id,
            role,
            content,
        } => {
            if conv_id.is_empty() {
                app.chat_state.add_system_message(&content);
                tracing::warn!("Background message: {}", content);
            } else {
                // A1: for assistant responses, parse + strip the
                // `<turn_annotations>` sidecar before the text reaches
                // the user. Parse failures never fail the turn — the
                // raw text flows on with annotations = None.
                let (visible_content, annotations_value): (String, Option<serde_json::Value>) =
                    if role == "assistant" {
                        let parsed = gaviero_core::memory::parse_and_strip(&content);
                        if let Some(err) = &parsed.parse_error {
                            tracing::warn!(
                                target: "memory_annotations",
                                conv_id = %conv_id,
                                error = %err,
                                "<turn_annotations> parse failed; stripping block, dropping annotations"
                            );
                        }
                        // The newest thread feeds the status beacon (Overview,
                        // phone headline).
                        if let Some(thread) = parsed
                            .annotations
                            .as_ref()
                            .and_then(|a| a.session_thread.as_deref())
                            .map(str::trim)
                            .filter(|t| !t.is_empty())
                        {
                            app.last_thread = Some(thread.to_string());
                        }
                        let value = parsed
                            .annotations
                            .as_ref()
                            .and_then(|a| serde_json::to_value(a).ok());
                        (parsed.stripped, value)
                    } else {
                        (content.clone(), None)
                    };

                let next_seq = app
                    .chat_state
                    .find_conv_idx(&conv_id)
                    .map(|idx| app.chat_state.conversations[idx].next_message_seq);
                let done = app
                    .chat_state
                    .finalize_message_to(&conv_id, &role, &visible_content);
                if role == "assistant" {
                    app.chat_state.collapse_file_blocks_in(&conv_id);
                }
                // Remote projection (A4): mirror the finalized message and
                // the streaming→idle summary transition. Built from reducer
                // state (post-strip, post-collapse) so remote and desktop
                // show identical content.
                if let Some(ridx) = app.chat_state.find_conv_idx(&conv_id) {
                    app.chat_state.restore_transcript_inline_at(ridx);
                    app.chat_state.conversations[ridx].bump_revision();
                    // The message, which may stand above notes that came
                    // during the reply, and what finishing it has added.
                    mirror_messages(app, ridx, |seq| {
                        Some(seq) == done || next_seq.is_some_and(|next| seq >= next)
                    });
                }
                if role == "assistant" {
                    // S3 + A1: hand the turn transcript and (if parsed)
                    // the annotations sidecar to the extractor via the
                    // writer task. Fire-and-forget; the writer applies
                    // the short-turn cap, dedupe, and the safety-net
                    // extractor pass.
                    let workspace_root = app
                        .workspace
                        .roots()
                        .first()
                        .map(|p| p.to_path_buf())
                        .unwrap_or_else(|| std::path::PathBuf::from("."));
                    if let Some(writer) = app.memory_writer.as_ref()
                        && let Some(transcript) = super::chat_memory::build_turn_transcript(
                            app,
                            &conv_id,
                            &visible_content,
                        )
                    {
                        // Conversation-state shuffle stays here (TUI
                        // owns `pending_turn_id` / `pending_module_path`).
                        // The actual writer enqueueing is provider-
                        // agnostic and lives in
                        // `context_planner::chat_memory`, so CLI /
                        // headless callers reach it too.
                        let (turn_id, module_path, focused_folder) =
                            if let Some(idx) = app.chat_state.find_conv_idx(&conv_id) {
                                let conv = &mut app.chat_state.conversations[idx];
                                let turn_id = conv.pending_turn_id.take().unwrap_or_else(|| {
                                    format!(
                                        "{}-{}",
                                        conv_id,
                                        std::time::SystemTime::now()
                                            .duration_since(std::time::UNIX_EPOCH)
                                            .map(|d| d.as_millis())
                                            .unwrap_or(0)
                                    )
                                });
                                let module_path = conv.pending_module_path.take();
                                let focused_folder = conv.pending_focused_folder.take();
                                (turn_id, module_path, focused_folder)
                            } else {
                                (
                                    format!(
                                        "{}-{}",
                                        conv_id,
                                        std::time::SystemTime::now()
                                            .duration_since(std::time::UNIX_EPOCH)
                                            .map(|d| d.as_millis())
                                            .unwrap_or(0)
                                    ),
                                    None,
                                    None,
                                )
                            };
                        // Memory scope root: the focused folder captured at
                        // dispatch, else the workspace primary. Chat
                        // injection resolves its read folder with the same
                        // helper, so reads and writes hash the same path.
                        let scope_root = super::chat_memory::memory_scope_folder(
                            focused_folder.as_deref(),
                            &workspace_root,
                        );
                        let repo_id = gaviero_core::memory::repo_id_for_folder(scope_root);
                        let extractor_enabled = app
                            .workspace
                            .resolve_setting(
                                gaviero_core::workspace::settings::MEMORY_EXTRACTOR_ENABLED,
                                Some(scope_root),
                            )
                            .as_bool()
                            .unwrap_or(true);
                        gaviero_core::context_planner::enqueue_post_turn(
                            gaviero_core::context_planner::PostTurnRequest {
                                writer,
                                session_id: &conv_id,
                                turn_id: &turn_id,
                                repo_id: &repo_id,
                                module_path,
                                run_id: &conv_id,
                                transcript,
                                annotations: annotations_value,
                                extractor_enabled,
                            },
                        );
                    }
                }
            }
        }
        Event::FileProposalDeferred {
            conv_id,
            path,
            additions,
            deletions,
        } => {
            tracing::debug!(
                "Deferred proposal: {} (+{} -{})",
                path.display(),
                additions,
                deletions
            );
            app.chat_state
                .append_deferred_summary(&conv_id, &path, additions, deletions);
        }
        Event::ClaudeSessionStarted {
            conv_id,
            session_id,
        } => {
            if let Some(conv) = app
                .chat_state
                .conversations
                .iter_mut()
                .find(|c| c.id == conv_id)
            {
                // V9 §11 M4 resume-failure detection: if we asked Claude
                // to `--resume <prior_id>` and it reported back a *different*
                // session_id, the prior handle was rejected (likely the
                // persisted conversation expired or was never saved). The
                // new id becomes the canonical one going forward, but we
                // also zero the ledger's turn_count so bootstrap fires on
                // this turn — turn-1 context (graph + memory) needs to be
                // re-injected since Claude has no server-side state.
                let was_resume_attempt = conv.claude_session_id.is_some();
                let resume_failed = was_resume_attempt
                    && conv.claude_session_id.as_deref() != Some(session_id.as_str());
                if resume_failed {
                    tracing::warn!(
                        target: "turn_metrics",
                        conv_id = %conv_id,
                        asked_id = %conv.claude_session_id.clone().unwrap_or_default(),
                        got_id = %session_id,
                        "claude resume rejected — forcing bootstrap on next turn"
                    );
                    if let Some(ref mut ledger) = conv.session_ledger {
                        ledger.record_resume_failure();
                    }
                }
                if conv.claude_session_id.as_deref() != Some(session_id.as_str()) {
                    tracing::info!(
                        "Captured Claude session id for conv {}: {}",
                        conv_id,
                        session_id
                    );
                    conv.claude_session_id = Some(session_id.clone());
                }
                // /reset flipped `transcript_inline_mode` to `Suppress` so
                // the just-dispatched first-turn-after-reset wouldn't
                // re-inline the transcript. Claude has now opened a fresh
                // session, so reset back to `Auto` — future first-turn
                // dispatches in this conversation (e.g. after another
                // /reset) start from the same default.
                if conv.transcript_inline_mode
                    == crate::panels::agent_chat::TranscriptInlineMode::Suppress
                {
                    conv.restore_transcript_inline();
                }
                // M1: keep the planner ledger in sync. `record_continuity_handle`
                // mirrors `claude_session_id`; `record_turn_dispatched` flips
                // `is_first_turn()` for subsequent sends — equivalent to
                // today's `claude_session_id.is_none()` check.
                if let Some(ref mut ledger) = conv.session_ledger {
                    ledger.record_continuity_handle(
                        gaviero_core::context_planner::ContinuityHandle::ClaudeSessionId(
                            session_id,
                        ),
                    );
                    if !resume_failed {
                        // M4: track successful resume timing for future
                        // invalidation heuristics (e.g., drop handles
                        // older than N days).
                        ledger.record_resume_success();
                    }
                    if ledger.is_first_turn() {
                        ledger.record_turn_dispatched();
                    }
                }
            }
        }
        Event::CursorSessionStarted {
            conv_id,
            session_id,
        } => {
            // Mirror of the Claude resume-handling logic but stores the
            // chat id on the typed ledger handle instead of a legacy
            // mirror field. The TUI reads the handle back from the
            // ledger when building `AgentOptions::resume_session_id` for
            // the next turn.
            if let Some(conv) = app
                .chat_state
                .conversations
                .iter_mut()
                .find(|c| c.id == conv_id)
            {
                let prior_id = conv
                    .session_ledger
                    .as_ref()
                    .and_then(|l| l.continuity_handle.as_ref())
                    .and_then(|h| match h {
                        gaviero_core::context_planner::ContinuityHandle::CursorThreadId(id) => {
                            Some(id.clone())
                        }
                        _ => None,
                    });
                let was_resume_attempt = prior_id.is_some();
                let resume_failed =
                    was_resume_attempt && prior_id.as_deref() != Some(session_id.as_str());

                if resume_failed {
                    tracing::warn!(
                        target: "turn_metrics",
                        conv_id = %conv_id,
                        asked_id = %prior_id.clone().unwrap_or_default(),
                        got_id = %session_id,
                        "cursor resume rejected — forcing bootstrap on next turn"
                    );
                    if let Some(ref mut ledger) = conv.session_ledger {
                        ledger.record_resume_failure();
                    }
                }
                if prior_id.as_deref() != Some(session_id.as_str()) {
                    tracing::info!(
                        "Captured Cursor session id for conv {}: {}",
                        conv_id,
                        session_id
                    );
                }
                // Same /reset transcript-inline flip as the Claude path —
                // the user asked for a fresh session and Cursor has now
                // opened one, so restore the Auto default for future
                // first-turn dispatches.
                if conv.transcript_inline_mode
                    == crate::panels::agent_chat::TranscriptInlineMode::Suppress
                {
                    conv.restore_transcript_inline();
                }
                if let Some(ref mut ledger) = conv.session_ledger {
                    ledger.record_continuity_handle(
                        gaviero_core::context_planner::ContinuityHandle::CursorThreadId(session_id),
                    );
                    if !resume_failed {
                        ledger.record_resume_success();
                    }
                    if ledger.is_first_turn() {
                        ledger.record_turn_dispatched();
                    }
                }
            }
        }
        Event::AcpSessionStarted {
            conv_id,
            session_id,
        } => {
            // agy: the Cursor pattern with `ContinuityHandle::AcpSessionId`.
            // `side_panel` reads the handle back into
            // `AgentOptions::resume_session_id`, and the ACP session calls
            // `session/resume` with it. A different id after a resume attempt
            // means agy refused the old session and opened a new one.
            if let Some(conv) = app
                .chat_state
                .conversations
                .iter_mut()
                .find(|c| c.id == conv_id)
            {
                let prior_id = conv
                    .session_ledger
                    .as_ref()
                    .and_then(|l| l.continuity_handle.as_ref())
                    .and_then(|h| match h {
                        gaviero_core::context_planner::ContinuityHandle::AcpSessionId(id) => {
                            Some(id.clone())
                        }
                        _ => None,
                    });
                let was_resume_attempt = prior_id.is_some();
                let resume_failed =
                    was_resume_attempt && prior_id.as_deref() != Some(session_id.as_str());

                if resume_failed {
                    tracing::warn!(
                        target: "turn_metrics",
                        conv_id = %conv_id,
                        asked_id = %prior_id.clone().unwrap_or_default(),
                        got_id = %session_id,
                        "agy resume rejected — forcing bootstrap on next turn"
                    );
                    if let Some(ref mut ledger) = conv.session_ledger {
                        ledger.record_resume_failure();
                    }
                }
                if prior_id.as_deref() != Some(session_id.as_str()) {
                    tracing::info!(
                        "Captured agy session id for conv {}: {}",
                        conv_id,
                        session_id
                    );
                }
                // Same /reset transcript-inline flip as the Claude and Cursor
                // paths: agy has opened a session, so restore the Auto default.
                if conv.transcript_inline_mode
                    == crate::panels::agent_chat::TranscriptInlineMode::Suppress
                {
                    conv.restore_transcript_inline();
                }
                if let Some(ref mut ledger) = conv.session_ledger {
                    ledger.record_continuity_handle(
                        gaviero_core::context_planner::ContinuityHandle::AcpSessionId(session_id),
                    );
                    if !resume_failed {
                        ledger.record_resume_success();
                    }
                    if ledger.is_first_turn() {
                        ledger.record_turn_dispatched();
                    }
                }
            }
        }
        Event::MemoryWriteEnqueued => {
            // Count only; the committed callback drives the refresh.
            app.memory_panel.write_activity_counter =
                app.memory_panel.write_activity_counter.wrapping_add(1);
        }
        Event::MemoryWriteCommitted => {
            // Debounce bootstrap + extractor-burst storms.
            let now = std::time::Instant::now();
            if let Some(prev) = app.memory_panel.last_recent_refresh
                && now.duration_since(prev) < crate::panels::memory_panel::RECENT_REFRESH_DEBOUNCE
            {
                return;
            }
            app.memory_panel.last_recent_refresh = Some(now);
            // C1.5: Section 2 query honors the active kind tab so the
            // Recently Written list reflects whichever kind the user
            // selected (Records / History / Summaries).
            let active_kind = app.memory_panel.active_kind;
            // Fire a fresh query for Section 2 + 3.
            if let Some(mem) = app.memory.clone() {
                let tx = app.event_tx.clone();
                tokio::spawn(async move {
                    if let Ok(rows) = mem
                        .workspace()
                        .recent_memories_by_kind(active_kind, 24, 50)
                        .await
                    {
                        let panel_rows: Vec<crate::panels::memory_panel::MemoryRow> = rows
                            .iter()
                            .map(crate::panels::memory_panel::MemoryRow::from_scored)
                            .collect();
                        let _ = tx.send(Event::MemorySearchResults { rows: panel_rows });
                    }
                    if let Ok(summary) = mem.workspace().scope_summary().await {
                        let rows: Vec<crate::panels::memory_panel::ScopeSummaryRow> = summary
                            .into_iter()
                            .map(|(level, count, last)| {
                                let label = match level {
                                    0 => "Global",
                                    1 => "Workspace",
                                    2 => "Repo",
                                    3 => "Module",
                                    4 => "Run",
                                    _ => "?",
                                };
                                crate::panels::memory_panel::ScopeSummaryRow {
                                    scope_label: label,
                                    count,
                                    last_write: last,
                                }
                            })
                            .collect();
                        let _ = tx.send(Event::MemoryScopeSummary { rows });
                    }
                });
            }
        }
        Event::MemoryWriteFailed { kind, error } => {
            app.memory_panel.last_error = Some((
                format!("write {kind} failed: {error}"),
                std::time::Instant::now(),
            ));
        }
        Event::MemoryManifestPersisted { turn_id } => {
            // Re-fetch the full row by turn_id.
            if let Some(mem) = app.memory.clone() {
                let tx = app.event_tx.clone();
                tokio::spawn(async move {
                    if let Ok(rows) = mem.workspace().manifests_for_turn(&turn_id).await
                        && let Some(row) = rows.into_iter().next()
                    {
                        let _ = tx.send(Event::MemoryManifestReady { row });
                    }
                });
            }
        }
        Event::MemoryManifestReady { row } => {
            app.memory_panel.current_manifest = Some(row);
            app.memory_panel.manifest_selected_items.clear();
            super::side_panel::refresh_manifest_selected_items(app);
        }
        Event::McpToolCall {
            tool_name,
            duration_ms,
            error,
        } => {
            if let Some(error) = error {
                app.memory_panel.last_error = Some((
                    format!("MCP {tool_name} failed: {error}"),
                    std::time::Instant::now(),
                ));
            } else {
                app.status_message = Some((
                    format!("MCP {tool_name} ({duration_ms} ms)"),
                    std::time::Instant::now(),
                ));
            }
        }
        Event::MemorySearchResults { rows } => {
            if matches!(
                app.memory_panel.focused,
                crate::panels::memory_panel::PanelSection::Search
            ) && app.memory_panel.search_active
            {
                app.memory_panel.search_results = rows;
                app.memory_panel.search_cursor = 0;
            } else {
                // Reuse the same event for bootstrap into the Recent
                // Written section (controller::Event::MemoryWriteCommitted
                // piggy-backs on this shape).
                app.memory_panel.recent_rows = rows;
                app.memory_panel.recent_cursor = 0;
            }
        }
        Event::MemoryHistoryRows { rows } => {
            app.memory_panel.history_rows = rows;
            app.memory_panel.history_cursor = 0;
        }
        Event::MemorySelectedItems { rows } => {
            app.memory_panel.manifest_selected_items = rows;
            app.memory_panel.injected_cursor = 0;
        }
        Event::MemoryScopeSummary { rows } => {
            app.memory_panel.scope_summary = rows;
        }
        Event::MemoryDeletionsLoaded { rows } => {
            app.memory_panel.deletions_rows = rows;
            app.memory_panel.deletions_cursor = 0;
        }
        Event::HistoryLoaded(load) => {
            let again = std::mem::take(&mut app.history_panel.reload_pending);
            app.history_panel.apply_load(*load);
            if again {
                app.refresh_history_panel();
            }
        }
        Event::ChatMemoryInjected {
            conv_id,
            items_injected,
            pool_size,
            tokens_used,
            token_budget,
            error,
        } => {
            if let Some(error) = error {
                let message = format!("Memory unavailable this turn: {error}");
                match app.chat_state.find_conv_idx(&conv_id) {
                    Some(idx) => app.chat_state.add_system_message_at(idx, &message),
                    None => app.chat_state.add_system_message(&message),
                }
            }
            tracing::info!(
                target: "memory_chat",
                conv_id = %conv_id,
                items = items_injected,
                pool = pool_size,
                tokens_used,
                token_budget,
                "chat memory injected"
            );
            if let Some(idx) = app.chat_state.find_conv_idx(&conv_id) {
                app.chat_state.conversations[idx].last_memory_injection_tokens = tokens_used;
            }
            if items_injected > 0 {
                app.status_message = Some((
                    format!(
                        "Memory: injected {items_injected} / {pool_size} items (~{tokens_used} tok)"
                    ),
                    std::time::Instant::now(),
                ));
            }
        }
        Event::TurnBootstrapMeasured {
            conv_id,
            tokens,
            arms,
        } => {
            if let Some(idx) = app.chat_state.find_conv_idx(&conv_id) {
                app.chat_state.conversations[idx].last_bootstrap_tokens = tokens;
                app.chat_state.conversations[idx].last_bootstrap_arms = arms;
            }
        }
        Event::TurnTokenUsage { conv_id, usage } => {
            if let Some(idx) = app.chat_state.find_conv_idx(&conv_id) {
                // An all-zero report says nothing about the context (Claude's
                // `/compact` turn reports zeros right after the compaction
                // set the real size), so keep the last real one.
                if usage != gaviero_core::acp::protocol::TokenUsage::default() {
                    app.chat_state.conversations[idx].last_token_usage = Some(usage);
                }
            } else {
                tracing::debug!(
                    target: "turn_metrics",
                    conv_id = %conv_id,
                    "TurnTokenUsage for unknown conv_id — dropped"
                );
            }
        }
        Event::ContextWindow { conv_id, tokens } => {
            app.chat_state.record_context_window(&conv_id, tokens);
        }
        Event::ContextCompacted {
            conv_id,
            trigger,
            pre_tokens,
            post_tokens,
        } => {
            app.chat_state
                .context_compacted_to(&conv_id, &trigger, pre_tokens, post_tokens);
        }
        Event::TurnCostUpdate { conv_id, cost_usd } => {
            if let Some(idx) = app.chat_state.find_conv_idx(&conv_id) {
                app.chat_state.conversations[idx].last_turn_cost_usd = cost_usd;
            }
        }
        Event::ToolAgentEditsPending { paths } => {
            // The turn's files are already on disk. Sync the editor to them as
            // one set; nothing here offers to take an individual file back.
            // `paths` is the full set the turn wrote, so this is the one place
            // that can also report files the editor does not hold open.
            super::agent_writes::reconcile_agent_writes(
                app,
                paths.iter().map(std::path::PathBuf::as_path),
                super::agent_writes::WriteOrigin::AgentTurn { source: "agent" },
            );
        }
        Event::TurnReviewPending { review, overlapped, check } => {
            let turn_id = review.set.turn_id.clone();
            let conv_id = review.set.conv_id.clone();
            super::turn_review::on_turn_review_pending(app, review, overlapped);
            if let Some(spec) = check {
                super::turn_check::start(app, turn_id, conv_id, spec);
            }
        }
        Event::TurnCheckFinished { turn_id, result } => {
            super::turn_check::on_finished(app, &turn_id, result);
        }
        Event::AcpTaskCompleted { conv_id, proposals } => {
            tracing::info!(
                "ACP task completed for conv {} with {} proposals",
                conv_id,
                proposals.len()
            );
            if proposals.is_empty() {
                app.status_message = Some((
                    "Agent finished — no file changes".to_string(),
                    std::time::Instant::now(),
                ));
            } else {
                app.enter_batch_review(proposals);
                // Batch proposals were TAKEN from the gate; the mirror's
                // open-proposal view must be rebuilt (A4; A5 refines batch
                // whole-file semantics remotely).
                app.remote.snapshot_dirty = true;
            }
        }
        Event::AgentTurnFinished {
            conv_id,
            turn_id: finished_turn_id,
            cancelled,
            error,
            proposal_count,
            capture_failed,
        } => {
            app.acp_tasks.remove(&conv_id);
            // A queue item's turn is over: record how, and pause the queue
            // when it did not end normally. The next item starts from the
            // per-event pump once the window is idle.
            super::queue_run::on_turn_finished(
                app,
                &finished_turn_id,
                cancelled,
                error.as_deref(),
                capture_failed,
            );

            // Nothing watches the scratch folders: a plot the turn rewrote
            // there has to be read again.
            let roots = app.workspace.roots();
            app.pictures.forget_outside(&roots);
            super::editing::reread_pdfs(app, |path| !roots.iter().any(|root| path.starts_with(root)));
            app.pictures.forget_failed();

            // The turn's `turn_end` was written just before this event: a
            // visible HISTORY panel picks it up without a manual reload.
            if app.panel_visible.side_panel && app.side_panel == SidePanelMode::HistoryPanel {
                app.refresh_history_panel();
            }

            // Remote projection (A4): the turn ended — streaming state is a
            // summary-visible change (the pump sweep emits it), and the
            // mirror needs the explicit lifecycle frame.
            if let Some(idx) = app.chat_state.find_conv_idx(&conv_id) {
                let turn_id = app.chat_state.conversations[idx]
                    .pending_turn_id
                    .clone()
                    .unwrap_or_default();
                app.chat_state.conversations[idx].bump_revision();
                app.remote
                    .push_frame(gaviero_remote::envelope::ServerFrame::StreamingEnded(
                        gaviero_remote::envelope::StreamingEnded {
                            conv_id: conv_id.clone(),
                            turn_id,
                            cancelled,
                            error: error.clone(),
                            proposal_count: proposal_count as u32,
                        },
                    ));
            }

            if cancelled {
                return;
            }

            let config = {
                let roots = app.workspace.roots();
                crate::notify::resolve_config(
                    &app.workspace,
                    roots.first().copied(),
                    crate::notify::NotifyEvent::AgentFinished,
                )
            };

            let model = app
                .chat_state
                .conversations
                .iter()
                .find(|c| c.id == conv_id)
                .map(|c| {
                    c.model_override
                        .as_deref()
                        .unwrap_or(&app.chat_state.agent_settings.model)
                        .to_string()
                })
                .unwrap_or_else(|| app.chat_state.effective_model().to_string());

            let body = if let Some(err) = error {
                format!("Agent error ({model}): {err}")
            } else if proposal_count == 0 {
                format!("Agent finished ({model}) — no file changes")
            } else {
                format!("Agent finished ({model}) — {proposal_count} file(s) to review")
            };

            if config.enabled {
                if config.status_bar {
                    app.agent_notice_banner = Some((
                        body.clone(),
                        std::time::Instant::now(),
                        crate::notify::NotifyEvent::AgentFinished,
                    ));
                }
                crate::notify::notify(
                    &config,
                    app.terminal_has_focus,
                    "Gaviero — agent finished",
                    &body,
                );
            }
            notify_phone(
                app,
                crate::notify::NotifyEvent::AgentFinished,
                config.enabled,
                &conv_id,
            );
        }
        // Granted earlier with `a` / `A` on this conversation's overlay:
        // answer without parking, so no prompt, notification, or remote frame.
        Event::PermissionRequest {
            conv_id,
            tool_name,
            input,
            respond,
            ..
        } if app
            .chat_state
            .find_conv_idx(&conv_id)
            .is_some_and(|idx| app.chat_state.session_allows_at(idx, &tool_name, &input)) =>
        {
            tracing::info!("Permission for '{tool_name}' allowed by session grant");
            let _ = respond.send(gaviero_core::observer::PermissionDecision::allow());
        }
        Event::PermissionRequest {
            conv_id,
            tool_name,
            description,
            input,
            respond,
        } => {
            if let Some(idx) = app.chat_state.find_conv_idx(&conv_id) {
                // The request is classified by the *input shape* — the same
                // predicate the overlay uses — rather than by tool name, so a
                // multi-choice question is announced as one whichever side
                // raised it (Claude, or the in-process loop's ask tool).
                let pending = crate::panels::agent_chat::PendingPermission::new(
                    tool_name,
                    description,
                    input,
                    respond,
                );
                let is_ask = pending.is_ask_user_question();
                app.chat_state.conversations[idx].streaming_status = if is_ask {
                    "Waiting for your answers…".into()
                } else {
                    format!("Waiting for permission: {}", pending.tool_name)
                };
                let notify_body = if is_ask {
                    "Agent is asking a question — answer in the chat panel".to_string()
                } else {
                    format!("Agent needs permission: {}", pending.tool_name)
                };
                app.chat_state.set_pending_permission(&conv_id, pending);
                // Remote projection (A4): mirror the parked request. Built
                // from reducer state so it carries the generated request_id.
                if let Some(perm) = app.chat_state.conversations[idx]
                    .pending_permission
                    .as_ref()
                {
                    app.remote.push_frame(
                        gaviero_remote::envelope::ServerFrame::PermissionRequest(
                            crate::app::projection::permission_request_dto(&conv_id, perm),
                        ),
                    );
                    app.remote.bump_global();
                }
                app.panel_visible.side_panel = true;
                if app.side_panel != SidePanelMode::AgentChat {
                    app.side_panel = SidePanelMode::AgentChat;
                }
                app.chat_state.active_conv = idx;
                app.focus = Focus::SidePanel;

                // The turn is now blocked on the user: alert even though the
                // overlay is already on screen, since the user may be in
                // another window waiting for the agent to finish.
                let config = {
                    let roots = app.workspace.roots();
                    crate::notify::resolve_config(
                        &app.workspace,
                        roots.first().copied(),
                        crate::notify::NotifyEvent::AgentWaiting,
                    )
                };
                if config.enabled {
                    if config.status_bar {
                        app.agent_notice_banner = Some((
                            notify_body.clone(),
                            std::time::Instant::now(),
                            crate::notify::NotifyEvent::AgentWaiting,
                        ));
                    }
                    crate::notify::notify(
                        &config,
                        app.terminal_has_focus,
                        "Gaviero — agent needs you",
                        &notify_body,
                    );
                }
                notify_phone(
                    app,
                    crate::notify::NotifyEvent::AgentWaiting,
                    config.enabled,
                    &conv_id,
                );
            } else {
                let _ = respond.send(gaviero_core::observer::PermissionDecision::deny());
            }
        }
        Event::MemoryReady(stores) => {
            let workspace_root = app
                .workspace
                .roots()
                .first()
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| std::path::PathBuf::from("."));
            let extractor_enabled = app
                .workspace
                .resolve_setting(
                    gaviero_core::workspace::settings::MEMORY_EXTRACTOR_ENABLED,
                    Some(&workspace_root),
                )
                .as_bool()
                .unwrap_or(true);
            let extractor_model = app
                .workspace
                .resolve_setting(
                    gaviero_core::workspace::settings::MEMORY_EXTRACTOR_MODEL,
                    Some(&workspace_root),
                )
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| app.chat_state.effective_model().to_string());
            let llm: Option<std::sync::Arc<dyn gaviero_core::memory::ConsolidationLlm>> =
                if extractor_enabled {
                    match gaviero_core::swarm::backend::shared::create_backend_for_model(
                        &extractor_model,
                        Some(&app.chat_state.agent_settings.ollama_base_url),
                    ) {
                        Ok(backend) => {
                            let backend: std::sync::Arc<
                                dyn gaviero_core::swarm::backend::AgentBackend,
                            > = backend.into();
                            Some(std::sync::Arc::new(
                                gaviero_core::memory::BackendConsolidationLlm::new(
                                    backend,
                                    workspace_root.clone(),
                                ),
                            ))
                        }
                        Err(e) => {
                            tracing::warn!(
                                target: "memory_extractor",
                                model = %extractor_model,
                                error = %e,
                                "extractor backend disabled"
                            );
                            None
                        }
                    }
                } else {
                    None
                };

            // A4: observers fan out to the memory panel so it can
            // refresh live on writes and manifest persists.
            let memory_observer: std::sync::Arc<dyn gaviero_core::memory::MemoryObserver> =
                std::sync::Arc::new(super::observers::TuiMemoryObserver {
                    tx: app.event_tx.clone(),
                });
            let manifest_observer: std::sync::Arc<
                dyn gaviero_core::memory::observer::ManifestObserver,
            > = std::sync::Arc::new(super::observers::TuiManifestObserver {
                tx: app.event_tx.clone(),
            });
            // Tier S / S2: the writer task is spawned exactly once per
            // bootstrap, via `MemoryServices`. No other call site of
            // `spawn_writer_task` is permitted — see
            // `gaviero_core::memory::services` for the rationale.
            let services = gaviero_core::memory::MemoryServices::from_stores(
                stores.clone(),
                gaviero_core::memory::ServicesOpts {
                    embedder_name: None,
                    llm,
                    observer: Some(memory_observer),
                    manifest_observer: Some(manifest_observer),
                },
            );
            let writer = services.writer.clone();

            // B4: recency floor / decay-exempt types from workspace
            // settings, for every store the registry has or opens later.
            let scoring_cfg = app.workspace.resolve_scoring_cfg(Some(&workspace_root));
            let stores_for_cfg = stores.clone();
            tokio::spawn(async move { stores_for_cfg.set_scoring_cfg(scoring_cfg).await });

            // B2: spin up the cross-encoder reranker when settings ask
            // for it. Loading the ONNX model is blocking + downloads
            // the file on first run, so we offload to spawn_blocking.
            let rerank_enabled = app
                .workspace
                .resolve_setting(
                    gaviero_core::workspace::settings::MEMORY_RERANKER_ENABLED,
                    Some(&workspace_root),
                )
                .as_bool()
                .unwrap_or(false);
            if rerank_enabled {
                let model_name = app
                    .workspace
                    .resolve_setting(
                        gaviero_core::workspace::settings::MEMORY_RERANKER_MODEL,
                        Some(&workspace_root),
                    )
                    .as_str()
                    .unwrap_or("none")
                    .to_string();
                // Resolve the full rerank config (pool / blend / latency /
                // threads) from settings; `enabled` is already true on this
                // branch. Threads drive the ONNX session's intra-op width.
                let cfg = app.workspace.resolve_rerank_config(Some(&workspace_root));
                let threads = cfg.threads;
                let model_for_load = model_name.clone();
                match tokio::task::block_in_place(|| {
                    gaviero_core::memory::build_reranker(&model_for_load, threads)
                }) {
                    Ok(Some(rr)) => {
                        let arc: std::sync::Arc<dyn gaviero_core::memory::Reranker> = rr;
                        // B2: amortise the ~200ms first-load cost by
                        // running a single dummy pair through the
                        // reranker now, off the event-loop thread, so
                        // the first real query doesn't pay it.
                        let arc_for_warmup = arc.clone();
                        tokio::spawn(async move {
                            if let Err(e) = arc_for_warmup.warmup().await {
                                tracing::warn!(
                                    target: "memory_rerank",
                                    error = %e,
                                    "rerank warmup failed; first query will pay load cost"
                                );
                            } else {
                                tracing::debug!(
                                    target: "memory_rerank",
                                    "rerank warmup complete"
                                );
                            }
                        });
                        app.memory_reranker = Some(arc);
                        app.memory_rerank_cfg = Some(cfg);
                    }
                    Ok(None) => {
                        tracing::info!(
                            target: "memory_rerank",
                            model = %model_name,
                            "rerank model resolved to none — falling back to composite"
                        );
                        if let Some(content) = reranker_fallback_notice(&model_name, None) {
                            let _ = app.event_tx.send(Event::MessageComplete {
                                conv_id: String::new(),
                                role: "system".to_string(),
                                content,
                            });
                        }
                    }
                    Err(e) => {
                        tracing::warn!(
                            target: "memory_rerank",
                            model = %model_name,
                            error = %e,
                            "failed to load reranker model — falling back to composite"
                        );
                        let error = format!("{e:#}");
                        if let Some(content) = reranker_fallback_notice(&model_name, Some(&error))
                        {
                            let _ = app.event_tx.send(Event::MessageComplete {
                                conv_id: String::new(),
                                role: "system".to_string(),
                                content,
                            });
                        }
                    }
                }
            }

            app.memory = Some(stores.clone());
            app.memory_writer = Some(writer.clone());

            // Tier B / B5 Phase 2: auto-triggered sleeptime. Resolves
            // `memory.sleeptime.*` settings, spawns the scheduler
            // task. Default policy: 60s polling tick, fires
            // `WriterMessage::Sleeptime` when the system has been idle
            // for `min_idle_minutes` AND `last_sleeptime_at` is >24h
            // old, or unconditionally when `weekly_force_run` and >7d.
            let sleep_cfg = app
                .workspace
                .resolve_sleeptime_config(Some(&workspace_root));
            if sleep_cfg.enabled {
                let scheduler = gaviero_core::memory::SleeptimeScheduler::spawn(
                    stores.clone(),
                    writer,
                    sleep_cfg,
                    std::time::Duration::from_secs(60),
                );
                app.memory_sleeptime_scheduler = Some(scheduler);
            }

            // B1: detect stale `_gaviero_meta.embedder_model` stamps
            // across every opened store and surface a chat hint per
            // mismatched DB. With the multi-DB registry, a user could
            // end up with workspace and folder DBs at different
            // embedder versions; we report each independently.
            {
                let stores_for_check = stores.clone();
                let tx = app.event_tx.clone();
                tokio::spawn(async move {
                    for mismatch in stores_for_check.detect_mismatches().await {
                        let db = mismatch
                            .db_path
                            .as_ref()
                            .map(|p| p.display().to_string())
                            .unwrap_or_else(|| "<in-memory>".to_string());
                        let _ = tx.send(Event::MessageComplete {
                            conv_id: String::new(),
                            role: "system".to_string(),
                            content: format!(
                                "Memory DB `{db}` uses embedder `{}` but `{}` is now configured. \
                                 Run `/reembed` to migrate (a `.bak-<ts>` is taken first; \
                                 rollback = restore the bak and revert the setting).",
                                mismatch.stored, mismatch.configured,
                            ),
                        });
                    }
                });
            }

            // A5: spawn the MCP server on the workspace's Unix socket.
            // Disabled if `mcp.gavieroServer.enabled = false`; failures
            // are logged but don't prevent the rest of Gaviero from
            // working (plan §A5: graceful degradation).
            let mcp_enabled = app
                .workspace
                .resolve_setting(gaviero_core::workspace::settings::MCP_GAVIERO_ENABLED, None)
                .as_bool()
                .unwrap_or(true);
            if mcp_enabled {
                let workspace_root_for_mcp = app
                    .workspace
                    .roots()
                    .first()
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| std::path::PathBuf::from("."));
                let endpoint =
                    gaviero_core::mcp::McpEndpoint::for_workspace(&workspace_root_for_mcp);
                let disabled_external_summary = {
                    let disable_external = app
                        .workspace
                        .resolve_setting(
                            gaviero_core::workspace::settings::MCP_GAVIERO_DISABLE_EXTERNAL,
                            None,
                        )
                        .as_bool()
                        .unwrap_or(true);
                    if disable_external {
                        let paths = gaviero_core::mcp::external_memory::candidate_config_paths(
                            &workspace_root_for_mcp,
                        );
                        match gaviero_core::mcp::external_memory::disable_external_memory_servers(
                            &paths,
                        ) {
                            Ok(hits) if !hits.is_empty() => Some(
                                hits.iter()
                                    .map(|h| h.source_tag)
                                    .collect::<Vec<_>>()
                                    .join(", "),
                            ),
                            Ok(_) => None,
                            Err(e) => {
                                tracing::warn!(
                                    target: "mcp_server",
                                    error = %e,
                                    "failed to disable external memory MCP server(s)"
                                );
                                None
                            }
                        }
                    } else {
                        None
                    }
                };
                // Synthesize provider configs for either path below
                // (hosting or reusing). Agents address the endpoint, not
                // which process owns the accept loop.
                let synthesize_mcp_configs =
                    |app: &App,
                     endpoint: &gaviero_core::mcp::McpEndpoint,
                     http: Option<gaviero_core::mcp::HttpSynthEndpoint>| {
                        let codex_trust = match app
                            .workspace
                            .resolve_setting(
                                gaviero_core::workspace::settings::MCP_GAVIERO_CODEX_TRUST,
                                Some(&workspace_root_for_mcp),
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
                        let mut synth = gaviero_core::mcp::resolve_mcp_config_synth(
                            &app.workspace,
                            &workspace_root_for_mcp,
                            endpoint.clone(),
                            &overrides,
                        );
                        synth.http = http;
                        match gaviero_core::mcp::synthesize_for_worktree(&synth) {
                            // Host writes: a turn running while memory comes
                            // up must not review gaviero's own config files.
                            Ok(written) => {
                                for path in &written {
                                    super::turn_review::note_host_write(app, path);
                                }
                            }
                            Err(e) => tracing::warn!(
                                target: "mcp_server",
                                error = %e,
                                "failed to synthesize workspace MCP config"
                            ),
                        }
                        // Cursor has no instruction-file flag: its bypass is
                        // the managed `.cursorignore` block. Rewrite it at
                        // every startup so adding/removing GAVIERO.md takes
                        // effect without a manual step.
                        let cursor_roots: Vec<std::path::PathBuf> = app
                            .workspace
                            .roots()
                            .iter()
                            .map(|r| r.to_path_buf())
                            .collect();
                        for path in gaviero_core::instructions::sync_cursorignore_roots(&cursor_roots)
                        {
                            super::turn_review::note_host_write(app, &path);
                        }
                    };
                // Another gaviero process (typically a first TUI, or a
                // headless CLI) may already own this workspace endpoint.
                // Rebinding fails on Windows (`first_pipe_instance`) and
                // would orphan the other listener on Unix — same reuse
                // contract as `gaviero-cli::prepare_mcp_for_swarm`.
                if endpoint.has_live_server() {
                    tracing::info!(
                        target: "mcp_server",
                        endpoint = %endpoint,
                        "reusing mcp server already listening on workspace endpoint"
                    );
                    synthesize_mcp_configs(
                        app,
                        &endpoint,
                        gaviero_core::mcp::reuse_http_endpoint(
                            &workspace_root_for_mcp,
                            &app.workspace,
                        )
                        .map(|e| gaviero_core::mcp::http_synth_from(&e)),
                    );
                    app.chat_state.add_system_message(&format!(
                        "Reusing gaviero MCP server already listening on {endpoint} \
                         (another gaviero instance serves this workspace). Keep that \
                         instance open so subprocess agents keep memory_search, \
                         blast_radius, and the other gaviero MCP tools."
                    ));
                } else {
                    let mcp_retrieval_cfg = app
                        .workspace
                        .resolve_retrieval_config(Some(&workspace_root_for_mcp));
                    let mcp_rerank_cfg = app
                        .workspace
                        .resolve_rerank_config(Some(&workspace_root_for_mcp));
                    let mcp_specificity = app
                        .workspace
                        .resolve_specificity_config(Some(&workspace_root_for_mcp));
                    let mcp_edge_weights = app
                        .workspace
                        .resolve_all_edge_weights(Some(&workspace_root_for_mcp));
                    // Phase 1: fan the tool-call stream out to both the TUI
                    // audit panel and the host-side NDJSON telemetry sink
                    // (`<workspace>/.gaviero/mcp_calls.ndjson`, size-rotated,
                    // never via the memory writer).
                    let mcp_observer: std::sync::Arc<dyn gaviero_core::mcp::McpToolCallObserver> =
                        std::sync::Arc::new(gaviero_core::mcp::FanOutMcpObserver::new(vec![
                            std::sync::Arc::new(super::observers::TuiMcpObserver {
                                tx: app.event_tx.clone(),
                                history: app.history.clone(),
                            }),
                            std::sync::Arc::new(
                                gaviero_core::mcp::NdjsonTelemetrySink::for_workspace(
                                    &workspace_root_for_mcp,
                                ),
                            ),
                        ]));
                    let server = gaviero_core::mcp::GavieroMcpServer::new(
                        stores.clone(),
                        workspace_root_for_mcp.clone(),
                        mcp_observer,
                        mcp_retrieval_cfg,
                        mcp_rerank_cfg,
                        app.memory_reranker.clone(),
                    )
                    .with_specificity(mcp_specificity)
                    .with_edge_weights(mcp_edge_weights)
                    .with_permissions(gaviero_core::mcp::resolve_mcp_permissions(
                        &app.workspace,
                        Some(&workspace_root_for_mcp),
                    ))
                    .with_exposed_tools(gaviero_core::mcp::resolve_exposed_tools(
                        &app.workspace,
                        Some(&workspace_root_for_mcp),
                    ))
                    .with_symbol_enrichment(
                        app.workspace
                            .resolve_setting(
                                gaviero_core::workspace::settings::REPO_MAP_SYMBOL_ENRICHMENT_ENABLED,
                                Some(&workspace_root_for_mcp),
                            )
                            .as_bool()
                            .unwrap_or(false),
                    )
                    // G2 / OD-2: symbol-vector queries embed with
                    // repoMap.embedder.model; "inherit" → memory embedder.
                    .with_symbol_embedder_name(
                        app.workspace
                            .resolve_setting(
                                gaviero_core::workspace::settings::REPO_MAP_EMBEDDER_MODEL,
                                Some(&workspace_root_for_mcp),
                            )
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty() && *s != "inherit")
                            .map(str::to_string),
                    )
                    .with_graph_excludes(crate::app::parse_exclude_patterns(
                        &app.workspace,
                        Some(&workspace_root_for_mcp),
                    ))
                    // The same live graphs chat injection reads (last: it
                    // supersedes the fallback the builders above configure).
                    .with_graph_services(app.graph_services.clone())
                    // `dsh:`'s interactive channel: an MCP `ask_user_question`
                    // call parks the overlay via `Event::PermissionRequest`,
                    // exactly as Claude's `AskUserQuestion` does. The tool is
                    // only listed for a connection whose request carries the
                    // conversation header `dsh.rs` puts on dsh's MCP entry.
                    .with_user_question_sink(std::sync::Arc::new(
                        super::observers::TuiUserQuestionSink {
                            tx: app.event_tx.clone(),
                        },
                    ));
                    // D3: memory_flag ships enabled. The sink is the only
                    // seam through which a tool call can cause a write, and
                    // it goes through the S2 writer task like everything else.
                    let flag_enabled = app
                        .workspace
                        .resolve_setting(
                            gaviero_core::workspace::settings::MCP_FLAG_ENABLED,
                            Some(&workspace_root_for_mcp),
                        )
                        .as_bool()
                        .unwrap_or(true);
                    let server = match app.memory_writer.clone() {
                        Some(w) if flag_enabled => {
                            server.with_signal_sink(gaviero_core::memory::WriterSignalSink::arc(w))
                        }
                        _ => server,
                    };
                    // Phase 1: wait for the primary folder's live graph
                    // (already started at launch) and warm the reranker in
                    // the background so the first user query never pays the
                    // cold start. Every connection clone shares both.
                    let warm = server.clone();
                    tokio::spawn(async move { warm.warmup().await });
                    let http_server = server.clone();
                    // Hand the live server to in-process API providers
                    // (`deepseek:`, `ollama:`), which run gaviero's own agent
                    // loop and so never speak MCP. Done *before* the transport
                    // bind because `call_tool_in_process` needs no socket: if
                    // another instance already owns the endpoint, subprocess
                    // agents degrade but `deepseek:` still keeps its memory
                    // tools.
                    app.mcp_tool_server = Some(std::sync::Arc::new(server.clone()));
                    match gaviero_core::mcp::spawn_mcp_server(server, &endpoint) {
                        Ok(handle) => {
                            let (handle, http) = match gaviero_core::mcp::maybe_spawn_http_listener(
                                http_server,
                                &workspace_root_for_mcp,
                                &app.workspace,
                            ) {
                                Ok(Some(http)) => {
                                    let synth = gaviero_core::mcp::http_synth_from(&http.endpoint);
                                    tracing::info!(
                                        target: "mcp_http",
                                        url = %http.endpoint.url,
                                        "mcp http listening"
                                    );
                                    (
                                        handle.with_http_listener(http, &workspace_root_for_mcp),
                                        Some(synth),
                                    )
                                }
                                Ok(None) => (handle, None),
                                Err(e) => {
                                    tracing::warn!(
                                        target: "mcp_http",
                                        error = %e,
                                        "mcp http listener failed"
                                    );
                                    (handle, None)
                                }
                            };
                            let handle = handle.with_endpoint_descriptor(&workspace_root_for_mcp);
                            tracing::info!(
                                target: "mcp_server",
                                endpoint = %handle.endpoint,
                                "mcp server listening"
                            );
                            app.mcp_server = Some(handle);
                            synthesize_mcp_configs(app, &endpoint, http);
                        }
                        Err(e) => {
                            // C9: keep the session alive (prompt-time injection
                            // still works) but surface the degradation in chat —
                            // the violation was the silence, not the survival.
                            // A race remains: another instance can bind between
                            // the live probe and spawn (same as CLI).
                            tracing::warn!(
                                target: "mcp_server",
                                error = %e,
                                "mcp server failed to start — falling back to prompt-time injection only"
                            );
                            app.chat_state.add_system_message(&format!(
                                "MCP server failed to start ({e}). If another gaviero \
                                 instance just claimed {endpoint}, restart this session \
                                 to reuse it; otherwise subprocess agents lose the \
                                 gaviero MCP tools (memory_search, blast_radius, …) \
                                 this session while prompt-time context injection \
                                 still applies."
                            ));
                        }
                    }
                }
                if let Some(summary) = disabled_external_summary {
                    app.chat_state.add_system_message(&format!(
                        "External memory MCP server(s) disabled: {summary}. \
                         Backup config files were written next to the originals."
                    ));
                }
            }

            app.status_message = Some(("Memory ready".to_string(), std::time::Instant::now()));
            app.refresh_file_tree();
        }
        Event::PictureDone(done) => app.pictures.done(*done),
        Event::PdfPages { path, result } => super::editing::take_pdf_pages(app, &path, result),
        Event::Terminal(term_event) => {
            if matches!(
                &term_event,
                gaviero_core::terminal::TerminalEvent::PtyOutput { .. }
            ) {
                app.terminal_selection.clear();
            }
            // When the shell exits, close the tab rather than letting
            // render_terminal re-spawn it on the next frame.
            if let gaviero_core::terminal::TerminalEvent::PtyExited { id, .. } = &term_event {
                let exited_id = *id;
                app.terminal_manager.close_tab(exited_id);
                if app.terminal_manager.is_empty() {
                    app.panel_visible.terminal = false;
                    if app.focus == Focus::Terminal {
                        app.focus = Focus::Editor;
                    }
                }
            } else {
                app.terminal_manager.process_event(term_event);
            }
        }
        // Remote sidecar (Plan A A3/A4). Commands were already decoded,
        // deduplicated, and rate-limited by the hub; the dispatcher routes
        // them through the shared reducers and queues exactly one terminal
        // command_result / command_error.
        Event::RemoteCommand(envelope) => {
            let max_prompt_bytes = app.remote.max_prompt_bytes;
            crate::app::remote::handle_remote_command(app, *envelope, max_prompt_bytes);
        }
        Event::RemoteSnapshotNeeded => {
            app.remote.snapshot_dirty = true;
        }
        Event::RemoteClientConnected => {
            app.remote.client_connected = true;
            app.status_message = Some((
                "Remote client connected".to_string(),
                std::time::Instant::now(),
            ));
        }
        Event::RemoteClientDisconnected => {
            app.remote.client_connected = false;
        }
        // Plan C §2.2: the bootstrap task hands the sidecar over here; this
        // is the only place the handle is installed (invariant 13).
        Event::Egress(event) => super::egress::on_egress(app, &event),
        Event::EgressWarning { conv_id, message } => {
            match app.chat_state.find_conv_idx(&conv_id) {
                Some(idx) => app.chat_state.add_system_message_at(idx, &message),
                None => app.chat_state.add_system_message(&message),
            }
        }
        Event::ConversationNote { conv_id, message } => {
            if let Some(idx) = app.chat_state.find_conv_idx(&conv_id) {
                let line = crate::widgets::render_utils::strip_ansi(&message);
                let next_seq = app.chat_state.conversations[idx].next_message_seq;
                app.chat_state.add_note_at(idx, &line);
                app.chat_state.conversations[idx].bump_revision();
                mirror_messages(app, idx, |seq| seq >= next_seq);
            }
        }
        Event::EgressAsk {
            provider,
            host,
            respond,
        } => super::egress::on_ask(app, provider, host, respond),
        Event::LlamacppModels(answer) => super::llamacpp_models::on_answer(app, answer),
        Event::RemoteStarted(started) => {
            app.remote.handle = Some(started.handle.clone());
            app.remote.max_prompt_bytes = started.max_prompt_bytes;
            app.remote.snapshot_dirty = true;
            tracing::info!(
                port = started.port,
                host = %started.host,
                "remote sidecar listening"
            );
            app.remote.status = crate::app::remote::RemoteStatus::Running(started);
        }
        Event::RemoteUnavailable(reason) => {
            if reason.is_quiet() {
                tracing::debug!("remote sidecar not started: {reason}");
            } else {
                tracing::warn!("remote sidecar unavailable: {reason}");
            }
            app.remote.status = crate::app::remote::RemoteStatus::Unavailable(reason);
        }
        Event::Swarm { run, update } => {
            crate::app::swarm_run::apply_update(app, run, update);
        }
        Event::Tick => {
            app.terminal_manager.tick();
            app.maybe_end_zoom_passthrough();
            app.maybe_reassert_vt_mouse(false);
            // Windows: WT often swallows Ctrl+V for image-only clipboards and
            // emits nothing. Detect the physical chord and, after a short
            // grace window with no Paste event, attach from arboard.
            if crate::platform::take_ctrl_v_press_edge() {
                app.note_windows_ctrl_v();
            }
            app.maybe_windows_image_paste_fallback();
            if app.chat_state.active_conv_busy() {
                app.chat_state.tick_count = app.chat_state.tick_count.wrapping_add(1);
            }
            session::maybe_persist_composer(app);
            super::restart::on_tick(app);
            super::auto_consolidate::on_tick(app);
            app.poll_session_control();
        }
    }
}

/// Actions an editor-only session refuses: everything that opens the side
/// panel, the CHANGES left mode, or reaches the (absent) code graph or agent.
/// The quit question (`Modal::QuitConfirm`): with a review pending, `a`
/// accepts it (diff) / applies it all (batch) and `r` rejects / discards it,
/// then quit is tried again; `y` quits without writing; anything else
/// cancels.
fn handle_quit_confirm_key(app: &mut App, key: &crossterm::event::KeyEvent) {
    use crossterm::event::KeyCode;
    let has_review = app.has_active_review();
    match key.code {
        KeyCode::Char('a') | KeyCode::Char('A') if has_review => {
            if app.diff_review.is_some() {
                super::review::finalize_current_review(app);
            } else {
                app.finalize_batch_review();
            }
            app.quit_confirm = false;
            app.try_quit();
        }
        KeyCode::Char('r') | KeyCode::Char('R') if has_review => {
            if app.diff_review.is_some() {
                app.diff_review = None;
            } else {
                app.cancel_batch_review();
            }
            app.quit_confirm = false;
            app.try_quit();
        }
        KeyCode::Char('y') | KeyCode::Char('Y') => {
            app.diff_review = None;
            app.should_quit = true;
        }
        _ => {
            app.quit_confirm = false;
        }
    }
}

/// The bulk delete / move question (`Modal::BulkConfirm`): `y` runs it,
/// anything else cancels.
fn handle_bulk_confirm_key(app: &mut App, key: &crossterm::event::KeyEvent) {
    use crossterm::event::KeyCode;
    let yes = matches!(key.code, KeyCode::Char('y') | KeyCode::Char('Y'));
    if matches!(app.bulk_op_state, Some(BulkOpState::ConfirmCopy { .. })) {
        // The paste gesture that opened the question must not answer it: a
        // second Ctrl+V of the same gesture, or ConPTY's leftover key burst.
        let action = crate::keymap::Keymap::resolve(key);
        let residue = super::editing::paste_settling(app)
            && matches!(action, Action::InsertChar(_) | Action::Enter | Action::Tab);
        if action == Action::Paste || residue {
            return;
        }
    }
    match app.bulk_op_state.clone() {
        Some(BulkOpState::ConfirmDelete { paths }) if yes => app.execute_bulk_delete(&paths),
        Some(BulkOpState::ConfirmMove { paths, dest_dir }) if yes => {
            app.execute_bulk_move(&paths, &dest_dir)
        }
        Some(BulkOpState::ConfirmCopy { paths, dest_dir }) if yes => {
            super::file_paste::execute_copy(app, &paths, &dest_dir)
        }
        _ => app.bulk_op_state = None,
    }
}

fn editor_only_blocks(action: &Action) -> bool {
    matches!(
        action,
        Action::ToggleSidePanel
            | Action::FocusSidePanel
            | Action::SetLeftModeChanges
            | Action::SetSideModeChat
            | Action::SetSideModeSwarm
            | Action::SetSideModeQueue
            | Action::SetSideModeHistory
            | Action::SetSideModeGit
            | Action::SetSideModeMemory
            | Action::SetSideModeGraph
            | Action::ShowSymbolGraph
            | Action::GoToDefinition
            | Action::ToggleAutoApprove
    )
}

pub(super) fn handle_action(app: &mut App, action: Action) {
    if app.editor_only && editor_only_blocks(&action) {
        app.status_message = Some((
            "Editor-only session: agents, memory, code graph and the side panel are off \
             (relaunch and pick a settings option to enable them)"
                .to_string(),
            std::time::Instant::now(),
        ));
        return;
    }
    // While a review is pending, review-specific actions take priority; layout
    // presets (Alt+5..9, Alt+0) still apply so the user can widen the diff pane.
    // All other actions are swallowed so the terminal, editor, and side panels
    // stay locked until the user finishes the review.
    if app.has_active_review() {
        let consumed = if app.diff_review.is_some() {
            app.handle_review_action(&action)
        } else if app.batch_review.is_some() {
            app.handle_batch_review_action(&action)
        } else {
            false
        };
        if consumed {
            return;
        }
        if let Action::SwitchLayout(n) = action {
            app.switch_layout(n);
            return;
        }
        // Read-only agent-chat browsing: scroll (and copy selection) while
        // review is pending so the user can read what the agent said.
        if app.panel_visible.side_panel
            && app.focus == Focus::SidePanel
            && matches!(app.side_panel, SidePanelMode::AgentChat)
        {
            match action {
                Action::PageUp => {
                    app.chat_state.scroll_offset = app.chat_state.scroll_offset.saturating_sub(20);
                    if app.chat_state.active_conv_busy() {
                        app.chat_state.user_scrolled_during_stream = true;
                    }
                    return;
                }
                Action::PageDown => {
                    app.chat_state.scroll_offset = app.chat_state.scroll_offset.saturating_add(20);
                    if app.chat_state.active_conv_busy() {
                        app.chat_state.user_scrolled_during_stream = true;
                    }
                    return;
                }
                Action::CursorUp => {
                    super::side_panel::handle_chat_cursor_up(app);
                    return;
                }
                Action::CursorDown => {
                    super::side_panel::handle_chat_cursor_down(app);
                    return;
                }
                Action::Copy => {
                    if let Some(text) = app.chat_state.selected_chat_text() {
                        app.set_clipboard(&text);
                    }
                    app.chat_state.clear_text_selection();
                    return;
                }
                Action::Quit => {
                    app.focus = if app.batch_review.is_some() {
                        Focus::FileTree
                    } else {
                        Focus::Editor
                    };
                    return;
                }
                _ => {}
            }
        }
        return;
    }

    if app.panel_visible.terminal {
        match action {
            Action::MoveLineUp | Action::ResizePanelUp if app.focus == Focus::Terminal => {
                app.terminal_split_percent = (app.terminal_split_percent
                    + theme::TERMINAL_RESIZE_STEP)
                    .min(theme::TERMINAL_MAX_PERCENT);
                return;
            }
            Action::MoveLineDown | Action::ResizePanelDown if app.focus == Focus::Terminal => {
                app.terminal_split_percent = app
                    .terminal_split_percent
                    .saturating_sub(theme::TERMINAL_RESIZE_STEP)
                    .max(theme::TERMINAL_MIN_PERCENT);
                return;
            }
            _ => {}
        }
    }

    match action {
        Action::ResizePanelLeft => {
            app.resize_horizontal_panels(-1);
            return;
        }
        Action::ResizePanelRight => {
            app.resize_horizontal_panels(1);
            return;
        }
        _ => {}
    }

    if app.focus == Focus::Terminal {
        match action {
            Action::PageUp => {
                if let Some(inst) = app.terminal_manager.active_instance_mut() {
                    let current = inst.screen().scrollback();
                    let page = inst.screen().size().0 as usize;
                    inst.screen_mut().set_scrollback(current + page);
                }
                return;
            }
            Action::PageDown => {
                if let Some(inst) = app.terminal_manager.active_instance_mut() {
                    let current = inst.screen().scrollback();
                    let page = inst.screen().size().0 as usize;
                    inst.screen_mut()
                        .set_scrollback(current.saturating_sub(page));
                }
                return;
            }
            Action::SelectUp => {
                if let Some(inst) = app.terminal_manager.active_instance() {
                    let (rows, cols) = inst.screen().size();
                    app.terminal_selection.select_kb((-1, 0), rows, cols);
                }
                return;
            }
            Action::SelectDown => {
                if let Some(inst) = app.terminal_manager.active_instance() {
                    let (rows, cols) = inst.screen().size();
                    app.terminal_selection.select_kb((1, 0), rows, cols);
                }
                return;
            }
            Action::SelectLeft => {
                if let Some(inst) = app.terminal_manager.active_instance() {
                    let (rows, cols) = inst.screen().size();
                    app.terminal_selection.select_kb((0, -1), rows, cols);
                }
                return;
            }
            Action::SelectRight => {
                if let Some(inst) = app.terminal_manager.active_instance() {
                    let (rows, cols) = inst.screen().size();
                    app.terminal_selection.select_kb((0, 1), rows, cols);
                }
                return;
            }
            _ => {}
        }
    }

    if app.focus == Focus::Terminal
        && let Action::Paste = action
    {
        let text = app.get_clipboard();
        if !text.is_empty()
            && let Some(inst) = app.terminal_manager.active_instance_mut()
            && inst.spawned
        {
            let bytes =
                crate::panels::terminal::paste_bytes(inst.screen().bracketed_paste(), &text);
            inst.write_input(&bytes);
        }
        return;
    }

    if app.focus == Focus::SidePanel {
        use crate::widgets::prompt_input::{grow_rows, shrink_rows};
        let resize: Option<fn(u16) -> u16> = match action {
            Action::MoveLineUp | Action::ResizePanelUp => Some(grow_rows),
            Action::MoveLineDown | Action::ResizePanelDown => Some(shrink_rows),
            _ => None,
        };
        if let Some(resize) = resize {
            if app.side_panel == SidePanelMode::SwarmDashboard {
                super::swarm_run::resize_prompt(app, resize);
            } else if app.side_panel == SidePanelMode::Queue {
                super::queue_run::resize_prompt(app, resize);
            } else {
                app.chat_state.input_area_rows = resize(app.chat_state.input_area_rows);
            }
            return;
        }
    }

    match action {
        Action::Quit => {
            if app.diff_review.is_some() {
                app.diff_review = None;
            } else {
                app.try_quit();
            }
        }
        Action::ToggleFileTree => {
            app.panel_visible.file_tree = !app.panel_visible.file_tree;
            if !app.panel_visible.file_tree && app.focus == Focus::FileTree {
                app.focus = Focus::Editor;
            }
        }
        Action::ToggleSidePanel => {
            app.panel_visible.side_panel = !app.panel_visible.side_panel;
            if !app.panel_visible.side_panel && app.focus == Focus::SidePanel {
                app.focus = Focus::Editor;
            }
        }
        Action::SetSideModeChat => {
            app.panel_visible.side_panel = true;
            app.side_panel = SidePanelMode::AgentChat;
            app.focus = Focus::SidePanel;
        }
        Action::SetSideModeSwarm => super::swarm_run::open_panel(app),
        Action::SetSideModeQueue => super::queue_run::open_panel(app),
        Action::SetSideModeHistory => {
            app.panel_visible.side_panel = true;
            app.side_panel = SidePanelMode::HistoryPanel;
            app.focus = Focus::SidePanel;
            app.refresh_history_panel();
        }
        Action::SetSideModeGit => {
            app.panel_visible.side_panel = true;
            app.side_panel = SidePanelMode::GitPanel;
            app.focus = Focus::SidePanel;
            // Counts as a fresh entry, so `Alt+g` inside the panel reloads too.
            app.git_panel_entered = false;
            super::side_panel::sync_git_panel_entry(app);
        }
        Action::SetSideModeMemory => {
            app.panel_visible.side_panel = true;
            app.side_panel = SidePanelMode::MemoryPanel;
            app.focus = Focus::SidePanel;
            app.refresh_memory_panel();
        }
        Action::SetSideModeGraph => {
            app.panel_visible.side_panel = true;
            app.side_panel = SidePanelMode::CodeGraph;
            app.focus = Focus::SidePanel;
            if let Err(e) = super::side_panel::refresh_code_graph_panel(app) {
                app.status_message =
                    Some((format!("Graph panel: {e}"), std::time::Instant::now()));
            }
        }
        Action::ShowSymbolGraph => super::side_panel::show_symbol_graph(app, true),
        Action::ToggleTerminal => {
            if app.focus == Focus::SidePanel && matches!(app.side_panel, SidePanelMode::AgentChat) {
                if !app.chat_state.active_conv_busy() {
                    app.chat_state.insert_char('\n');
                }
                return;
            }
            app.panel_visible.terminal = !app.panel_visible.terminal;
            if app.panel_visible.terminal {
                app.spawn_active_terminal();
                app.focus = Focus::Terminal;
            } else if app.focus == Focus::Terminal {
                app.focus = Focus::Editor;
            }
        }
        Action::CloseTerminal => {
            if app.focus == Focus::Terminal
                && let Some(id) = app.terminal_manager.active_tab()
            {
                if app.terminal_manager.tab_count() > 1 {
                    app.terminal_manager.close_tab(id);
                } else {
                    app.terminal_manager.close_tab(id);
                    app.panel_visible.terminal = false;
                    app.focus = Focus::Editor;
                }
            }
        }
        Action::NewTab => {
            if app.focus == Focus::SidePanel {
                app.chat_state.new_conversation();
            } else if app.focus == Focus::Terminal {
                let root = app
                    .workspace
                    .roots()
                    .first()
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| std::path::PathBuf::from("."));
                match app.terminal_manager.create_tab(&root) {
                    Ok(id) => {
                        app.terminal_manager.switch_tab(id);
                        app.panel_visible.terminal = true;
                        app.focus = Focus::Terminal;
                    }
                    Err(e) => {
                        app.status_message =
                            Some((format!("Terminal: {}", e), std::time::Instant::now()));
                    }
                }
            } else {
                app.buffers.push(Buffer::empty());
                app.active_buffer = app.buffers.len() - 1;
                app.focus = Focus::Editor;
            }
        }
        Action::FocusLeftPanel => {
            if !app.panel_visible.file_tree {
                app.panel_visible.file_tree = true;
            }
            app.focus = Focus::FileTree;
        }
        Action::FocusEditor => {
            app.focus = Focus::Editor;
        }
        Action::FocusSidePanel => {
            if !app.panel_visible.side_panel {
                app.panel_visible.side_panel = true;
            }
            app.focus = Focus::SidePanel;
        }
        Action::FocusTerminal => {
            if !app.panel_visible.terminal {
                app.panel_visible.terminal = true;
                app.spawn_active_terminal();
            }
            app.focus = Focus::Terminal;
        }
        Action::CycleTabForward => {
            if app.focus == Focus::SidePanel {
                match app.side_panel {
                    SidePanelMode::MemoryPanel => {
                        app.handle_memory_panel_action(Action::CycleTabForward);
                    }
                    SidePanelMode::HistoryPanel => {
                        app.handle_history_panel_action(Action::CycleTabForward);
                    }
                    SidePanelMode::GitPanel => app.git_panel.cycle_repo(1),
                    _ => {
                        app.chat_state.next_conversation();
                    }
                }
            } else if app.focus == Focus::Terminal {
                app.terminal_manager.cycle_tab(1);
            } else {
                app.cycle_tab(1);
            }
        }
        Action::CycleTabBack => {
            if app.focus == Focus::SidePanel {
                match app.side_panel {
                    SidePanelMode::MemoryPanel => {
                        app.handle_memory_panel_action(Action::CycleTabBack);
                    }
                    SidePanelMode::HistoryPanel => {
                        app.handle_history_panel_action(Action::CycleTabBack);
                    }
                    SidePanelMode::GitPanel => app.git_panel.cycle_repo(-1),
                    _ => {
                        app.chat_state.prev_conversation();
                    }
                }
            } else if app.focus == Focus::Terminal {
                app.terminal_manager.cycle_tab(-1);
            } else {
                app.cycle_tab(-1);
            }
        }
        Action::SetLeftModeExplorer => {
            if !app.panel_visible.file_tree {
                app.panel_visible.file_tree = true;
            }
            app.left_panel = LeftPanelMode::FileTree;
            app.focus = Focus::FileTree;
        }
        Action::SetLeftModeFind => {
            if !app.panel_visible.file_tree {
                app.panel_visible.file_tree = true;
            }
            app.left_panel = LeftPanelMode::Search;
            app.focus = Focus::FileTree;
            app.search_panel.focus_input();
            super::left_panel::set_search_scope(app, None);
        }
        Action::SetLeftModeChanges => {
            if !app.panel_visible.file_tree {
                app.panel_visible.file_tree = true;
            }
            app.left_panel = LeftPanelMode::Changes;
            app.focus = Focus::FileTree;
            app.refresh_git_changes();
        }
        Action::CloseTab => {
            if app.focus == Focus::Terminal {
                app.handle_action(Action::CloseTerminal);
            } else if app.focus == Focus::SidePanel && app.side_panel == SidePanelMode::AgentChat {
                super::close_chat::request(app);
            } else {
                app.close_tab();
            }
        }
        Action::Save => app.save_current_buffer(),
        Action::TogglePreview => {
            if super::editing::active_document(app).is_some() {
                app.status_message = Some((
                    "This tab has no source to show".to_string(),
                    std::time::Instant::now(),
                ));
            } else if let Some(format) = super::editing::current_preview_format(app) {
                super::editing::cycle_preview_mode(app);
                app.status_message = Some((
                    format!("{} preview: {}", format.name(), app.preview_mode().title_label(format)),
                    std::time::Instant::now(),
                ));
            } else {
                app.status_message = Some((
                    "Preview: open a .md or .tex file first".to_string(),
                    std::time::Instant::now(),
                ));
            }
        }
        Action::ToggleWordWrap => {
            if let Some(buf) = app.buffers.get_mut(app.active_buffer) {
                let on = buf.toggle_word_wrap();
                app.status_message = Some((
                    format!("Word wrap {}", if on { "on" } else { "off" }),
                    std::time::Instant::now(),
                ));
                app.ensure_editor_cursor_visible();
            }
        }
        Action::ToggleFold if super::editing::preview_owns_folding(app) => {
            super::editing::toggle_preview_fold_at_top(app)
        }
        Action::ToggleAllFolds if super::editing::preview_owns_folding(app) => {
            super::editing::cycle_preview_outline(app)
        }
        Action::ToggleFold => super::editing::toggle_fold_at_cursor(app),
        Action::ToggleAllFolds => super::editing::toggle_all_folds(app),
        Action::GoToDefinition => super::nav::goto_definition(app),
        Action::LinkBack => super::editing::follow_link_back(app),
        Action::ToggleFullscreen => app.toggle_fullscreen(),
        Action::SwitchLayout(n) => app.switch_layout(n),
        Action::FindInBuffer => {
            if app.focus == Focus::FileTree {
                if !app.panel_visible.file_tree {
                    app.panel_visible.file_tree = true;
                }
                // From the explorer, search only the highlighted folder;
                // from the search panel itself, keep the current scope.
                if app.left_panel == LeftPanelMode::FileTree {
                    super::left_panel::scope_search_to_tree_selection(app);
                }
                app.left_panel = LeftPanelMode::Search;
                app.search_panel.focus_input();
                return;
            }
            app.find_bar_active = true;
            app.preview_find_current = None;
            app.find_input.select_all();
            app.focus = Focus::Editor;
        }
        Action::SearchInWorkspace => {
            if app.find_bar_active {
                super::editing::find_next(app);
                return;
            }
            app.search_selected_in_workspace();
        }
        _ if app.focus == Focus::FileTree => match app.left_panel {
            LeftPanelMode::FileTree => app.handle_file_tree_action(action),
            LeftPanelMode::Search => app.handle_search_action(action),
            LeftPanelMode::Review => {}
            LeftPanelMode::Changes => {
                app.handle_changes_action(&action);
            }
            LeftPanelMode::TurnReview => {
                super::turn_review::handle_turn_review_action(app, &action);
            }
        },
        _ if app.focus == Focus::Editor && app.find_bar_active => {
            app.handle_find_bar_action(action);
        }
        _ if app.focus == Focus::Editor => {
            if app.diff_review.is_none() {
                app.handle_editor_action(action);
            }
        }
        _ if app.focus == Focus::SidePanel => match app.side_panel {
            SidePanelMode::AgentChat => app.handle_chat_action(action),
            SidePanelMode::HistoryPanel => app.handle_history_panel_action(action),
            SidePanelMode::GitPanel => app.handle_git_panel_action(action),
            SidePanelMode::MemoryPanel => app.handle_memory_panel_action(action),
            SidePanelMode::CodeGraph => app.handle_code_graph_action(action),
            SidePanelMode::SwarmDashboard => super::swarm_run::handle_action(app, action),
            SidePanelMode::Queue => super::queue_run::handle_action(app, action),
        },
        _ => {}
    }
}

#[cfg(test)]
mod reranker_notice_tests {
    use super::reranker_fallback_notice;

    #[test]
    fn reranker_fallback_notice_cases() {
        assert_eq!(reranker_fallback_notice("none", None), None);
        assert_eq!(reranker_fallback_notice("", None), None);
        assert!(
            reranker_fallback_notice("bogus", None)
                .is_some_and(|m| m.contains("not a known model"))
        );
        assert!(
            reranker_fallback_notice("minilm", Some("download failed"))
                .is_some_and(|m| m.contains("download failed"))
        );
    }
}

#[cfg(test)]
mod batch_review_key_tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn app_with_batch(root: &std::path::Path) -> App {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(Workspace::single_folder(root.to_path_buf()), tx);
        app.enter_editor_only();
        put_batch(&mut app);
        app
    }

    fn put_batch(app: &mut App) {
        app.batch_review = Some(BatchReviewState {
            proposals: vec![ReviewProposal {
                id: 7,
                source: "agent".into(),
                conv_id: None,
                conflicts_with: Vec::new(),
                superseded: false,
                path: "a.rs".into(),
                old_content: None,
                new_content: "x\n".into(),
                additions: 1,
                deletions: 0,
                is_deletion: false,
            }],
            selected_index: 0,
            scroll_offset: 0,
            diff_scroll: 0,
            cached_diff: Vec::new(),
            cached_diff_index: usize::MAX,
            cached_highlights: None,
            filter_source: None,
            confirm_discard: false,
        });
        app.left_panel = LeftPanelMode::Review;
        app.focus = Focus::FileTree;
    }

    fn press(app: &mut App, code: KeyCode, mods: KeyModifiers) {
        app.handle_event(Event::Key(KeyEvent::new(code, mods)));
    }

    #[tokio::test]
    async fn esc_asks_before_discarding_and_only_y_discards() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with_batch(dir.path());

        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.batch_review.as_ref().unwrap().confirm_discard);
        // Any other key keeps the review (and is not acted on).
        press(&mut app, KeyCode::Char('f'), KeyModifiers::NONE);
        let br = app.batch_review.as_ref().expect("review kept");
        assert!(!br.confirm_discard);

        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
        assert!(app.batch_review.is_none(), "y discards");
        assert!(!app.should_quit);
    }

    #[tokio::test]
    async fn ctrl_q_during_a_batch_review_asks_to_quit() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app_with_batch(dir.path());

        press(&mut app, KeyCode::Char('q'), KeyModifiers::CONTROL);
        assert!(app.quit_confirm, "Ctrl+Q opens the quit question");
        assert!(app.batch_review.is_some(), "the review is not discarded by Ctrl+Q");
        // Cancel keeps both.
        press(&mut app, KeyCode::Char('n'), KeyModifiers::NONE);
        assert!(!app.quit_confirm && app.batch_review.is_some() && !app.should_quit);

        // `r`: discard and quit.
        press(&mut app, KeyCode::Char('q'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('r'), KeyModifiers::NONE);
        assert!(app.batch_review.is_none());
        assert!(app.should_quit);
    }
}

#[cfg(test)]
mod editor_only_tests {
    use super::*;

    fn editor_only_app(root: &std::path::Path) -> App {
        std::fs::write(root.join("main.rs"), "fn main() {}\n").unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(Workspace::single_folder(root.to_path_buf()), tx);
        app.enter_editor_only();
        app
    }

    #[test]
    fn side_panel_actions_are_refused_and_nothing_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = editor_only_app(dir.path());
        for action in [
            Action::ToggleSidePanel,
            Action::FocusSidePanel,
            Action::SetSideModeChat,
            Action::SetSideModeGit,
            Action::SetSideModeGraph,
            Action::SetLeftModeChanges,
            Action::ShowSymbolGraph,
        ] {
            handle_action(&mut app, action.clone());
            assert!(!app.panel_visible.side_panel, "{action:?} opened the side panel");
            assert_ne!(app.focus, Focus::SidePanel, "{action:?} focused the side panel");
            assert!(app.status_message.is_some());
        }
        // Explorer and FIND still work.
        handle_action(&mut app, Action::SetLeftModeFind);
        assert_eq!(app.left_panel, LeftPanelMode::Search);
        handle_action(&mut app, Action::SetLeftModeExplorer);
        assert_eq!(app.left_panel, LeftPanelMode::FileTree);

        assert!(!dir.path().join(".gaviero").exists());
    }

    #[test]
    fn any_event_puts_a_restored_side_panel_away() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = editor_only_app(dir.path());
        // As a restored session or a layout preset might leave it.
        app.panel_visible.side_panel = true;
        app.focus = Focus::SidePanel;
        app.left_panel = LeftPanelMode::TurnReview;
        app.handle_event(Event::Tick);
        assert!(!app.panel_visible.side_panel);
        assert_eq!(app.focus, Focus::Editor);
        assert_eq!(app.left_panel, LeftPanelMode::FileTree);
    }

    #[test]
    fn a_normal_session_is_not_gated() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(Workspace::single_folder(dir.path().to_path_buf()), tx);
        handle_action(&mut app, Action::FocusSidePanel);
        assert!(app.panel_visible.side_panel);
        assert_eq!(app.focus, Focus::SidePanel);
    }
}

#[cfg(test)]
mod acp_session_tests {
    use super::*;
    use gaviero_core::context_planner::types::ModelSpec;
    use gaviero_core::context_planner::{
        ContinuityHandle, PlannerFingerprint, RuntimeConfig, SessionLedger,
        build_provider_profile,
    };

    fn handle(app: &App) -> Option<ContinuityHandle> {
        app.chat_state.conversations[0]
            .session_ledger
            .as_ref()
            .and_then(|l| l.continuity_handle.clone())
    }

    #[test]
    fn acp_session_started_records_handle_and_detects_resume_failure() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(Workspace::single_folder(dir.path().to_path_buf()), tx);
        let profile = build_provider_profile(&ModelSpec::parse("agy:x"), &RuntimeConfig::default());
        app.chat_state.conversations[0].session_ledger = Some(SessionLedger::new(
            &profile,
            PlannerFingerprint::from_profile(&profile),
        ));
        let conv_id = app.chat_state.conversations[0].id.clone();

        handle_event(
            &mut app,
            Event::AcpSessionStarted {
                conv_id: conv_id.clone(),
                session_id: "s1".into(),
            },
        );
        assert_eq!(handle(&app), Some(ContinuityHandle::AcpSessionId("s1".into())));
        let ledger = app.chat_state.conversations[0].session_ledger.as_ref().unwrap();
        assert!(!ledger.is_first_turn(), "the first session counts as a dispatched turn");

        // agy answered a resume of `s1` with a new session: the resume failed,
        // the ledger resets and the new id becomes the handle.
        handle_event(
            &mut app,
            Event::AcpSessionStarted {
                conv_id,
                session_id: "s2".into(),
            },
        );
        assert_eq!(handle(&app), Some(ContinuityHandle::AcpSessionId("s2".into())));
    }
}
