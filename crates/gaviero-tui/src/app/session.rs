use super::*;

/// Consume a keystroke while the Codex trust modal is open. Persists
/// the answer to `.gaviero/settings.json` and replays the pending
/// action regardless of grant/deny — denial just means Gaviero will
/// skip Codex config synthesis at that point.
pub(super) fn handle_codex_trust_key(app: &mut App, key: &crossterm::event::KeyEvent) {
    use gaviero_core::workspace::settings as S;

    let dialog = match app.codex_trust_dialog.take() {
        Some(d) => d,
        None => return,
    };

    let decision = match key.code {
        crossterm::event::KeyCode::Char('y') | crossterm::event::KeyCode::Char('Y') => {
            Some("granted")
        }
        crossterm::event::KeyCode::Char('n')
        | crossterm::event::KeyCode::Char('N')
        | crossterm::event::KeyCode::Esc => Some("denied"),
        _ => None,
    };

    let Some(decision) = decision else {
        // Unrecognized key — keep the dialog open.
        app.codex_trust_dialog = Some(dialog);
        return;
    };

    if let Some(root) = app.workspace.roots().first().map(|p| p.to_path_buf()) {
        // The agent of another conversation can be at work.
        let saved = app.turn_capture.host_change(|about_to_change| {
            about_to_change(&app.workspace.folder_setting_path(&root));
            app.workspace.save_folder_setting(
                &root,
                S::MCP_GAVIERO_CODEX_TRUST,
                serde_json::json!(decision),
            )
        });
        if let Err(e) = saved {
            tracing::warn!("persisting codexTrust failed: {e}");
        }
    }

    match dialog.pending {
        super::state::PendingAfterTrust::ChatSend => {
            // On grant, re-synthesize so the next codex-exec turn picks up the
            // trust-gated servers (fresh subprocess reads .codex/config.toml at
            // spawn — no restart needed). On deny, codex runs with gaviero's
            // own server only. The
            // typed prompt is still in the chat input buffer, so replaying
            // `send_chat_message` dispatches it; trust is now persisted, so the
            // codex gate no longer fires (no dialog loop).
            if decision == "granted" {
                super::commands::resynthesize_mcp_configs(app);
            }
            app.chat_state
                .add_system_message(&format!("Codex MCP trust: {decision}. Sending…"));
            super::side_panel::send_chat_message(app);
        }
    }
}

/// Consume a keystroke while the settings-error modal is open. `q` quits;
/// Enter / `c` closes the modal and opens each broken file with the cursor
/// at the parser's error position. Every other key is swallowed.
pub(super) fn handle_settings_error_key(app: &mut App, key: &crossterm::event::KeyEvent) {
    use crossterm::event::{KeyCode, KeyModifiers};

    // Ctrl+C / Alt chords must not read as `c` (continue) or `q` (quit).
    if key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        return;
    }
    match key.code {
        KeyCode::Char('q') | KeyCode::Char('Q') => {
            app.settings_error_dialog = None;
            app.should_quit = true;
        }
        KeyCode::Enter | KeyCode::Char('c') | KeyCode::Char('C') => {
            if let Some(dialog) = app.settings_error_dialog.take() {
                open_settings_error_locations(app, &dialog.errors);
            }
        }
        _ => {}
    }
}

/// Dismiss the save-time syntax warning. The save has already happened — the
/// popup is informational — so any key (including Esc and Enter) closes it.
pub(super) fn handle_syntax_error_key(app: &mut App, _key: &crossterm::event::KeyEvent) {
    app.syntax_error_dialog = None;
}

/// Open each broken settings file at its error position. Iterates in
/// reverse so the first (authoritative) file ends up as the active buffer.
fn open_settings_error_locations(
    app: &mut App,
    errors: &[gaviero_core::workspace::SettingsParseError],
) {
    for err in errors.iter().rev() {
        app.open_file(&err.path);
        let Some(buf) = app.buffers.get_mut(app.active_buffer) else {
            continue;
        };
        // `open_file` leaves the previous buffer active when the open fails.
        if !buf
            .path
            .as_deref()
            .is_some_and(|p| Buffer::paths_refer_to_same_file(p, &err.path))
        {
            continue;
        }
        let line = err
            .line
            .saturating_sub(1)
            .min(buf.line_count().saturating_sub(1));
        // The parser counts 1-based bytes (0 = line start); the cursor
        // counts chars.
        let rope_line = buf.text.line(line);
        let byte = err.column.saturating_sub(1).min(rope_line.len_bytes());
        buf.cursor.line = line;
        buf.cursor.col = rope_line.byte_to_char(byte).min(buf.line_len(line));
        buf.cursor.anchor = None;
        buf.scroll.top_line = line.saturating_sub(10);
    }
    app.focus = Focus::Editor;
    if app.fullscreen_panel.is_some() {
        app.fullscreen_panel = Some(Focus::Editor);
    }
}

/// Get the cached `RepoMap` or build it on demand.
///
/// M2 extracts this from the M1 `build_graph_context` so the chat path can
/// hand the planner a `&RepoMap` reference and let the planner own
/// rank_for_agent itself (V9 §11 M2: "Chat consumes PlannerSelections;
/// TUI no longer owns bootstrap policy").
/// Cached shallow directory topology for `<repo_topology>`.
pub(crate) async fn get_or_build_topology_cached(
    topology_cache: std::sync::Arc<
        tokio::sync::RwLock<std::collections::HashMap<std::path::PathBuf, String>>,
    >,
    workspace_root: std::path::PathBuf,
    excludes: Vec<String>,
    cfg: gaviero_core::repo_map::TopologyConfig,
) -> Option<String> {
    if !cfg.enabled {
        return None;
    }
    {
        let guard = topology_cache.read().await;
        if let Some(body) = guard.get(&workspace_root) {
            return Some(body.clone());
        }
    }
    let root = workspace_root.clone();
    match tokio::task::spawn_blocking(move || {
        gaviero_core::repo_map::build_folder_topology(&root, &excludes, &cfg)
    })
    .await
    {
        Ok(Ok(body)) if !body.is_empty() => {
            let mut guard = topology_cache.write().await;
            guard.insert(workspace_root, body.clone());
            Some(body)
        }
        _ => None,
    }
}

/// The live `RepoMap` of the workspace folder at `root`: waits for the
/// folder's pending graph updates (and, on first use, its startup scan),
/// then returns the shared snapshot. `None` for a root that is not a
/// workspace folder or whose graph failed to build.
pub(crate) async fn repo_map_for(
    services: &gaviero_core::repo_map::GraphServices,
    root: &std::path::Path,
) -> Option<std::sync::Arc<gaviero_core::repo_map::RepoMap>> {
    services.for_root(root)?.snapshot().await
}

/// Compute the prompt-formatted impact-radius text for the given seeds.
///
/// Reads the folder's live graph (after its pending updates) on a fresh
/// connection. Returns `None` when seeds are empty, the graph can't be
/// read, or no affected files were found. M2 carries this through the
/// planner via `PlannerInput::pre_fetched_impact_text` because `GraphStore`
/// is `!Send` and lives in `spawn_blocking`; M3 will wire `graph_store` into
/// the planner directly per V9 §4 and remove this carrier.
pub(crate) async fn compute_impact_text(
    service: gaviero_core::repo_map::GraphService,
    seeds: Vec<String>,
) -> Option<String> {
    if seeds.is_empty() {
        return None;
    }
    service.flush().await;
    tokio::task::spawn_blocking(move || {
        service
            .with_reader(|store| {
                let seed_refs: Vec<&str> = seeds.iter().map(|s| s.as_str()).collect();
                let impact = store.impact_radius(&seed_refs, 2)?;
                if impact.affected_files.is_empty() {
                    return Ok(None);
                }
                // C3: rank the affected set with HippoRAG specificity and the
                // default `mode=All` weights, then render with `[sp 0.92]`
                // badges so the chat injection visibly carries the score.
                let mut to_rank: Vec<String> = impact.changed_files.clone();
                for f in &impact.affected_files {
                    if !to_rank.contains(f) {
                        to_rank.push(f.clone());
                    }
                }
                let ranks = gaviero_core::repo_map::rank_files_with_mode(
                    store,
                    &seed_refs,
                    &to_rank,
                    gaviero_core::repo_map::store::BlastRadiusMode::All,
                    gaviero_core::repo_map::store::WalkDirection::Dependents,
                    gaviero_core::repo_map::SpecificityConfig::default(),
                )
                .unwrap_or_default();
                Ok(Some(
                    gaviero_core::repo_map::store::GraphStore::format_impact_for_prompt_ranked(
                        &impact, &ranks,
                    ),
                ))
            })
            .ok()
            .flatten()
    })
    .await
    .ok()
    .flatten()
}

/// PUSH→PULL Phase 2: compute the thin impact *summary* for the strong-tier
/// chat first turn. Mirrors [`compute_impact_text`] but returns the ~150-token
/// count summary (naming `blast_radius(path)`) instead of the full ranked
/// render, so the model pulls the detail on demand. Returns `None` when seeds
/// are empty (empty buffer → inject nothing), the graph can't be read, or
/// there is nothing to report.
pub(crate) async fn compute_impact_summary(
    service: gaviero_core::repo_map::GraphService,
    seeds: Vec<String>,
) -> Option<String> {
    if seeds.is_empty() {
        return None;
    }
    service.flush().await;
    tokio::task::spawn_blocking(move || {
        service
            .with_reader(|store| {
                let seed_refs: Vec<&str> = seeds.iter().map(|s| s.as_str()).collect();
                let impact = store.impact_radius(&seed_refs, 2)?;
                let summary =
                    gaviero_core::repo_map::store::GraphStore::format_impact_summary(&impact);
                Ok((!summary.is_empty()).then_some(summary))
            })
            .ok()
            .flatten()
    })
    .await
    .ok()
    .flatten()
}

/// Render chat prompt text from planner selections using the chat ordering:
/// user message first, then graph, then memory.
#[allow(dead_code)] // test-covered; chat-ordering renderer not yet wired into live dispatch
pub(crate) fn render_chat_selections(
    selections: &gaviero_core::context_planner::PlannerSelections,
    user_message: &str,
) -> String {
    let mut parts: Vec<String> = vec![user_message.to_string()];

    if let Some(graph) =
        gaviero_core::swarm::backend::shared::render_graph_block(&selections.graph_selections)
    {
        parts.push(graph);
    }
    if let Some(memory) =
        gaviero_core::swarm::backend::shared::render_memory_block(&selections.memory_selections)
    {
        parts.push(memory);
    }
    if let Some(skills) =
        gaviero_core::swarm::backend::shared::render_skill_block(&selections.skill_selections)
    {
        parts.push(skills);
    }

    parts.join("\n\n")
}

pub(super) fn try_quit(app: &mut App) {
    let unsaved: Vec<String> = app
        .buffers
        .iter()
        .zip(super::render::buffer_labels(app))
        .filter(|(b, _)| b.modified)
        .map(|(_, label)| label)
        .collect();

    let streaming_agents = app
        .chat_state
        .conversations
        .iter()
        .filter(|c| c.is_streaming || c.has_running_background_agents())
        .count();

    let has_pending_review = app.has_active_review();

    if unsaved.is_empty()
        && streaming_agents == 0
        && !app.swarm_dashboard.running
        && !has_pending_review
    {
        app.should_quit = true;
    } else {
        app.quit_confirm = true;
    }
}

pub(super) fn workspace_key(app: &App) -> std::path::PathBuf {
    app.workspace
        .roots()
        .first()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::path::PathBuf::from("."))
}

pub(super) fn restore_session(app: &mut App) {
    let key = app.workspace_key();
    let state = session_state::load_session(&key);

    app.panel_visible.file_tree = state.panels.file_tree;
    app.panel_visible.side_panel = state.panels.side_panel;
    app.panel_visible.terminal = state.panels.terminal;

    app.file_tree.restore_expanded(&state.tree_expanded);
    if state.tree_selected < app.file_tree.entries.len() {
        let count = app.file_tree.entries.len();
        app.file_tree
            .scroll
            .set_selected(state.tree_selected, count);
    }

    for tab in &state.tabs {
        let path =
            crate::editor::buffer::Buffer::resolve_editor_path(std::path::Path::new(&tab.path));
        if path.exists() {
            app.open_file(&path);
            // `open_file` leaves the requested tab active on success, but
            // leaves the previous buffer active when the open fails — guard
            // on the path so a failed restore can't overwrite that buffer.
            let Some(buf) = app.buffers.get_mut(app.active_buffer) else {
                continue;
            };
            if !buf
                .path
                .as_deref()
                .is_some_and(|p| Buffer::paths_refer_to_same_file(p, &path))
            {
                continue;
            }
            // Wrap first: `scroll_top` counts visual rows when it is on, and
            // the bounds differ from the logical-line clamp below.
            if let Some(word_wrap) = tab.word_wrap {
                buf.word_wrap = word_wrap;
            }
            let max_line = buf.text.len_lines().saturating_sub(1);
            buf.cursor.line = tab.cursor_line.min(max_line);
            buf.cursor.col = tab.cursor_col.min(buf.line_len(buf.cursor.line));
            if buf.word_wrap {
                // A wrapped offset may legitimately exceed the logical line
                // count; it is clamped against the real wrap layout on the
                // first render, when the content width is known.
                buf.scroll.top_line = tab.scroll_top;
                buf.request_scroll_clamp();
            } else {
                buf.scroll.top_line = tab.scroll_top.min(max_line);
            }
            if buf.preview_format().is_some() {
                buf.preview_mode =
                    MarkdownPreviewMode::from_session_key(tab.preview_mode.as_deref());
                buf.preview_scroll = tab.preview_scroll;
            }
        }
    }

    if state.active_tab < app.buffers.len() {
        app.active_buffer = state.active_tab;
    }

    // Live geometry is remembered per-session in `state.json` — the same file
    // that carries panel visibility — so a deleted session resets widths and
    // visibility together rather than leaving one of them behind. Both apply
    // before `switch_layout` below, which stays authoritative when a preset
    // was active at exit: it re-derives the horizontal split from percentages.
    //
    // Sanitised through the same helpers that clean the `panels.*` seed, so a
    // session written on a wider terminal (or hand-edited) lands in range
    // whether it arrives via `state.json` or via configuration.
    if let Some(width) = state.file_tree_width {
        app.file_tree_width = layout::clamp_file_tree_width(width);
    }
    if let Some(width) = state.side_panel_width {
        app.side_panel_width = layout::clamp_side_panel_width(width);
    }
    if let Some(pct) = state.terminal_split_percent {
        app.terminal_split_percent = layout::clamp_terminal_split_percent(pct);
    }

    if let Some(term_state) = &state.terminal_session {
        app.terminal_manager.restore_state(term_state);
    }

    if let Some(preset_idx) = state.active_preset {
        app.switch_layout(preset_idx as u8);
    }

    app.chat_state.load_conversations(&key);
    // After conversations load: an empty index creates a fresh chat and
    // clears the input, so the draft has to be applied second.
    app.chat_state
        .restore_composer(state.chat_input_rows, &state.chat_draft);

    if !app.buffers.is_empty() {
        app.focus = Focus::Editor;
    } else if app.panel_visible.file_tree {
        app.focus = Focus::FileTree;
    }
}

/// The explorer width to remember across runs, or `None` while a layout preset
/// is active.
///
/// A preset decides the horizontal split as a percentage of the terminal, so
/// `app.file_tree_width` is *not* what is on screen while one is selected — it
/// still holds the pre-preset value. Persisting that would record a width that
/// disagrees with the layout the user actually quit on, reconciled on the next
/// run only by the preset re-applying over it. Storing `None` instead keeps a
/// value the preset owns out of the session entirely.
///
/// Leaving a preset is what makes widths authoritative again: every manual
/// resize runs `layout::materialize_preset_widths`, which copies the preset's
/// on-screen sizes into the absolute widths and clears `active_preset`. So the
/// moment widths start being stored is the moment they start being right.
fn stored_file_tree_width(app: &App) -> Option<u16> {
    app.active_preset.is_none().then_some(app.file_tree_width)
}

/// Side-panel sibling of [`stored_file_tree_width`], under the same rule.
fn stored_side_panel_width(app: &App) -> Option<u16> {
    app.active_preset.is_none().then_some(app.side_panel_width)
}

fn session_state_from_app(app: &App) -> SessionState {
    let tabs: Vec<TabState> = app
        .buffers
        .iter()
        .filter_map(|buf| {
            buf.path.as_ref().map(|p| TabState {
                path: crate::editor::buffer::Buffer::resolve_editor_path(p)
                    .to_string_lossy()
                    .to_string(),
                cursor_line: buf.cursor.line,
                cursor_col: buf.cursor.col,
                scroll_top: buf.scroll.top_line,
                word_wrap: Some(buf.word_wrap),
                preview_mode: buf.preview_mode.session_key().map(str::to_owned),
                preview_scroll: buf.preview_scroll,
            })
        })
        .collect();

    SessionState {
        tabs,
        active_tab: app.active_buffer,
        panels: session_state::PanelState {
            file_tree: app.panel_visible.file_tree,
            side_panel: app.panel_visible.side_panel,
            terminal: app.panel_visible.terminal,
        },
        tree_expanded: app.file_tree.expanded_paths(),
        tree_selected: app.file_tree.scroll.selected,
        active_preset: app.active_preset,
        file_tree_width: stored_file_tree_width(app),
        side_panel_width: stored_side_panel_width(app),
        terminal_split_percent: Some(app.terminal_split_percent),
        terminal_session: Some(app.terminal_manager.save_state()),
        chat_input_rows: app.chat_state.input_area_rows,
        chat_draft: app.chat_state.draft_to_persist().to_string(),
    }
}

pub(super) fn save_session(app: &App) {
    let key = app.workspace_key();
    if let Err(e) = session_state::save_session(&key, &session_state_from_app(app)) {
        tracing::warn!("Failed to save session state: {}", e);
    }

    app.chat_state.save_conversations(&key);
}

/// How long a draft edit may stay dirty before it is written. The clock
/// starts at the first change and is not reset by later keystrokes, so a
/// long prompt is flushed about once a second while it is being typed.
/// Height changes and a cleared draft do not wait.
const COMPOSER_FLUSH_AFTER: std::time::Duration = std::time::Duration::from_secs(1);

/// Write `state.json` when the prompt box height or the unsent draft has
/// changed. Conversations stay on the exit path — this must not checkpoint
/// the prompt journal mid-turn.
pub(super) fn maybe_persist_composer(app: &mut App) {
    flush_composer_if_due(app, COMPOSER_FLUSH_AFTER);
}

fn flush_composer_if_due(app: &mut App, wait: std::time::Duration) {
    let Some((rows, draft)) = app.chat_state.take_composer_flush(wait) else {
        return;
    };
    let key = app.workspace_key();
    match session_state::save_session(&key, &session_state_from_app(app)) {
        Ok(()) => app.chat_state.note_composer_persisted(rows, draft),
        Err(e) => tracing::warn!("Failed to persist chat composer: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gaviero_core::context_planner::{
        ContextPlanner, ModelSpec, PlannerFingerprint, PlannerInput, PlannerSelections,
        RuntimeConfig, SessionLedger, build_provider_profile,
    };

    #[tokio::test]
    async fn m2_follow_up_turn_renders_only_user_message() {
        // V9 §11 M2 acceptance: "turn 2+ transmits only new user message;
        // turn-1 detail still in model context".
        //
        // Verify that after the ledger records turn 1 dispatched, the
        // planner emits empty memory + graph selections, and the
        // renderer therefore produces just the user prompt string.
        let profile = build_provider_profile(
            &ModelSpec::parse("claude:sonnet"),
            &RuntimeConfig::default(),
        );
        let fp = PlannerFingerprint::from_profile(&profile);
        let mut ledger = SessionLedger::new(&profile, fp);
        ledger.record_turn_dispatched(); // turn 1 acknowledged → follow-up regime
        let workspace = std::path::PathBuf::from(".");

        // Provide memory + repo_map as None to keep the test hermetic.
        // The planner's follow-up branch must not query them anyway.
        let mut planner = ContextPlanner {
            memory: None,
            repo_map: None,
            ledger: &mut ledger,
            workspace_root: &workspace,
        };

        let user_message = "follow up question";
        let seeds = vec![std::path::PathBuf::from("src/lib.rs")];
        let read_ns = vec!["workspace".to_string()];
        let input = PlannerInput {
            user_message,
            explicit_refs: &[],
            seed_paths: &seeds,
            provider_profile: &profile,
            read_namespaces: &read_ns,
            graph_budget_tokens: 8000,
            memory_query_override: None,
            memory_limit: 5,
            file_ref_blobs: &[],
            // Even with carriers populated, the planner must skip
            // bootstrap on follow-up turns.
            pre_fetched_impact_text: Some("[Impact] should be ignored"),
            pre_fetched_graph_context: Some("[Graph] should be ignored"),
            pre_fetched_memory_context: Some("[Memory] should be ignored"),
            extra_folder_paths: &[],
            extra_repo_maps: &[],
            topology_config: gaviero_core::repo_map::TopologyConfig::default(),
            pre_fetched_topology: None,
            extra_topology_blocks: &[],
            resolved_skills: &[],
            bootstrap_arms: gaviero_core::context_planner::BootstrapArms::none(),
        };
        let selections = planner.plan(&input).await.unwrap();
        assert!(
            selections.memory_selections.is_empty(),
            "follow-up turn must emit no memory selections"
        );
        assert!(
            selections.graph_selections.is_empty(),
            "follow-up turn must emit no graph selections"
        );

        let rendered = render_chat_selections(&selections, user_message);
        assert_eq!(
            rendered, user_message,
            "follow-up turn enriched prompt must equal the user message verbatim"
        );
    }

    #[test]
    fn render_chat_selections_first_turn_puts_prompt_before_graph_then_memory() {
        // Pins the post-fix chat-adapter ordering: user prompt FIRST, then
        // graph block, then memory block — joined by "\n\n". Putting the
        // prompt at the top keeps it inside Claude's default 2000-line Read
        // window when this blob is later spilled to a tempfile on
        // bootstrap-heavy first turns.
        let mut sel = PlannerSelections::default();
        sel.graph_selections
            .push(gaviero_core::context_planner::GraphSelection {
                path: None,
                kind: gaviero_core::context_planner::GraphSelectionKind::OutlineOnly,
                token_estimate: 0,
                content: "[Graph] outline".to_string(),
                rank_score: None,
                confidence: None,
                symbols: Vec::new(),
                content_digest: None,
            });
        sel.memory_selections
            .push(gaviero_core::context_planner::MemorySelection {
                id: None,
                namespace: None,
                scope_label: None,
                score: None,
                trust: None,
                content: "[Memory] context".to_string(),
                source_hash: None,
                updated_at: None,
            });
        let out = render_chat_selections(&sel, "do the thing");
        assert_eq!(out, "do the thing\n\n[Graph] outline\n\n[Memory] context");
    }

    /// An `App` over a throwaway workspace, with no session on disk yet.
    ///
    /// `App::new` seeds the widths from `.gaviero/settings.json`, so the empty
    /// object here means the built-in defaults (30 / 40 / 30) are in play and
    /// any other value in an assertion came from the session.
    fn session_app(dir: &std::path::Path) -> App {
        std::fs::create_dir_all(dir.join(".gaviero")).unwrap();
        std::fs::write(dir.join(".gaviero/settings.json"), "{}").unwrap();
        let workspace = Workspace::single_folder(dir.to_path_buf());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        App::new(workspace, tx)
    }

    /// Session state lands in the OS data dir, keyed by a hash of the workspace
    /// path, so a `tempfile` key cannot collide with a real workspace — but the
    /// directory still has to be removed or the test run litters the user's
    /// data dir. Mirrors the cleanup in `gaviero_core::session_state`'s tests.
    fn cleanup_session(dir: &std::path::Path) {
        if let Some(state_dir) = session_state::state_dir_for(dir) {
            let _ = std::fs::remove_dir_all(state_dir);
        }
    }

    #[test]
    fn panel_geometry_survives_a_restart() {
        // The point of the feature: widths and heights the user left behind
        // come back on the next run, rather than the settings defaults.
        let dir = tempfile::tempdir().unwrap();
        let mut app = session_app(dir.path());
        app.file_tree_width = 42;
        app.side_panel_width = 51;
        app.terminal_split_percent = 65;
        save_session(&app);

        let mut restarted = session_app(dir.path());
        assert_eq!(
            restarted.file_tree_width,
            theme::FILE_TREE_DEFAULT_WIDTH,
            "App::new uses the defaults"
        );

        restore_session(&mut restarted);
        assert_eq!(restarted.file_tree_width, 42);
        assert_eq!(restarted.side_panel_width, 51);
        assert_eq!(restarted.terminal_split_percent, 65);

        cleanup_session(dir.path());
    }

    #[test]
    fn restored_widths_are_floored_but_not_capped() {
        // A `state.json` written on a 4K monitor or hand-edited keeps its wide
        // panel — there is no fixed maximum; the render path fits it to the
        // terminal — but a width below a panel's minimum is raised to it.
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path();
        session_state::save_session(
            key,
            &SessionState {
                file_tree_width: Some(9_000),
                side_panel_width: Some(0),
                ..SessionState::default()
            },
        )
        .unwrap();

        let mut app = session_app(key);
        restore_session(&mut app);
        assert_eq!(app.file_tree_width, 9_000);
        assert_eq!(app.side_panel_width, theme::SIDE_PANEL_MIN_WIDTH);

        cleanup_session(key);
    }

    #[test]
    fn a_preset_governed_layout_persists_no_absolute_width() {
        // While a preset is active the widths on screen are percentages, and
        // `app.file_tree_width` still holds the pre-preset columns. Storing
        // those would record a width that disagrees with what the user quit on.
        let dir = tempfile::tempdir().unwrap();
        let mut app = session_app(dir.path());
        app.switch_layout(1);
        app.file_tree_width = 42;
        app.side_panel_width = 51;
        save_session(&app);

        let state = session_state::load_session(&app.workspace_key());
        assert_eq!(state.active_preset, Some(1));
        assert_eq!(state.file_tree_width, None);
        assert_eq!(state.side_panel_width, None);
        // The terminal split is orthogonal to a preset, so it still persists.
        assert_eq!(state.terminal_split_percent, Some(30));

        cleanup_session(dir.path());
    }

    #[test]
    fn leaving_a_preset_makes_widths_authoritative_and_persisted_again() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = session_app(dir.path());
        app.switch_layout(1);
        assert!(app.active_preset.is_some());

        // Any manual resize materializes the preset's on-screen sizes into the
        // absolute widths and drops the preset.
        super::layout::resize_horizontal(&mut app, 5);
        assert!(app.active_preset.is_none());

        save_session(&app);
        let state = session_state::load_session(&app.workspace_key());
        assert_eq!(state.file_tree_width, Some(app.file_tree_width));
        assert_eq!(state.side_panel_width, Some(app.side_panel_width));

        cleanup_session(dir.path());
    }

    #[test]
    fn a_preset_restored_over_stored_widths_still_wins() {
        // Belt and braces for the pair above: presets decide the split after
        // restore, so a stale width in the session cannot survive one.
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path();
        session_state::save_session(
            key,
            &SessionState {
                active_preset: Some(2),
                file_tree_width: Some(42),
                side_panel_width: Some(51),
                ..SessionState::default()
            },
        )
        .unwrap();

        let mut app = session_app(key);
        restore_session(&mut app);
        assert_eq!(app.active_preset, Some(2));
        // Preset 3 is the explorer-less (0, 100, 0) default, and `switch_layout`
        // owns visibility, so the stored widths are not what is rendered.
        assert!(!app.panel_visible.file_tree);
        assert!(!app.panel_visible.side_panel);

        cleanup_session(key);
    }

    #[test]
    fn editor_tab_state_survives_a_restart() {
        // The point of the feature: a tab comes back exactly as it was left —
        // caret, scroll, word wrap, and the markdown preview's mode/scroll.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("notes.md");
        std::fs::write(
            &file,
            "# Title\n\nalpha\nbravo\ncharlie\ndelta\n\n# Two\ntail\n",
        )
        .unwrap();

        let mut app = session_app(dir.path());
        app.open_file(&file);
        {
            let buf = &mut app.buffers[app.active_buffer];
            buf.cursor.line = 4;
            buf.cursor.col = 3;
            buf.scroll.top_line = 2;
            buf.word_wrap = true;
            buf.preview_mode = MarkdownPreviewMode::Split;
            buf.preview_scroll = 6;
        }
        save_session(&app);

        let mut restarted = session_app(dir.path());
        restore_session(&mut restarted);

        let buf = &restarted.buffers[restarted.active_buffer];
        assert_eq!(buf.cursor.line, 4);
        assert_eq!(buf.cursor.col, 3);
        assert_eq!(buf.scroll.top_line, 2);
        assert!(buf.word_wrap, "word wrap must survive a restart");
        assert_eq!(buf.preview_mode, MarkdownPreviewMode::Split);
        assert_eq!(buf.preview_scroll, 6);

        cleanup_session(dir.path());
    }

    #[test]
    fn a_restored_cursor_is_clamped_to_the_shorter_file() {
        // A file edited outside the editor may be shorter than when the
        // session was saved; a stale caret/pane must land inside it.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("short.rs");
        // No trailing newline: a single logical line, so the stale caret both
        // exceeds the line count and the line length.
        std::fs::write(&file, "fn main() {}").unwrap();

        let mut app = session_app(dir.path());
        app.open_file(&file);
        {
            let buf = &mut app.buffers[app.active_buffer];
            buf.cursor.line = 2;
            buf.cursor.col = 99;
            buf.scroll.top_line = 2;
        }
        save_session(&app);

        let mut restarted = session_app(dir.path());
        restore_session(&mut restarted);

        let buf = &restarted.buffers[restarted.active_buffer];
        assert_eq!(buf.cursor.line, 0);
        assert_eq!(buf.cursor.col, "fn main() {}".chars().count());
        assert_eq!(buf.scroll.top_line, 0);

        cleanup_session(dir.path());
    }

    #[test]
    fn a_wrapped_scroll_offset_is_not_clamped_to_the_logical_line_count() {
        // With wrap on, `scroll_top` counts visual rows and can exceed the
        // logical line count. Restoring must keep it and defer the bound to
        // the first render, which knows the wrap width.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("long.txt");
        std::fs::write(&file, "word ".repeat(400)).unwrap();

        let mut app = session_app(dir.path());
        app.open_file(&file);
        {
            let buf = &mut app.buffers[app.active_buffer];
            buf.word_wrap = true;
            buf.scroll.top_line = 12;
        }
        save_session(&app);

        let mut restarted = session_app(dir.path());
        restore_session(&mut restarted);

        let buf = &mut restarted.buffers[restarted.active_buffer];
        assert!(buf.word_wrap);
        assert_eq!(
            buf.scroll.top_line, 12,
            "a visual row offset must not be clamped to the single logical line"
        );
        assert!(
            buf.take_scroll_clamp_request(),
            "the first render must still bound the offset"
        );

        cleanup_session(dir.path());
    }

    #[test]
    fn chat_input_height_and_unsent_draft_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = session_app(dir.path());
        app.chat_state.input_area_rows = 12;
        app.chat_state.text_input.text = "remember\nthis".to_string();
        app.chat_state.text_input.cursor = app.chat_state.text_input.char_count();
        // Height changes flush immediately; the draft rides along.
        super::flush_composer_if_due(&mut app, std::time::Duration::from_secs(60));

        let mut restarted = session_app(dir.path());
        assert_eq!(restarted.chat_state.input_area_rows, 0);
        assert!(restarted.chat_state.text_input.text.is_empty());

        restore_session(&mut restarted);
        assert_eq!(restarted.chat_state.input_area_rows, 12);
        assert_eq!(restarted.chat_state.text_input.text, "remember\nthis");
        assert_eq!(
            restarted.chat_state.text_input.cursor,
            "remember\nthis".chars().count()
        );

        cleanup_session(dir.path());
    }

    #[test]
    fn unsent_draft_waits_out_the_debounce_then_clears_immediately() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = session_app(dir.path());
        app.chat_state.text_input.text = "still typing".to_string();
        super::flush_composer_if_due(&mut app, std::time::Duration::from_secs(60));
        let held = session_state::load_session(&app.workspace_key());
        assert!(
            held.chat_draft.is_empty(),
            "a keystroke must not rewrite state.json before the debounce"
        );

        super::flush_composer_if_due(&mut app, std::time::Duration::ZERO);
        let flushed = session_state::load_session(&app.workspace_key());
        assert_eq!(flushed.chat_draft, "still typing");

        app.chat_state.text_input.clear();
        super::flush_composer_if_due(&mut app, std::time::Duration::from_secs(60));
        let cleared = session_state::load_session(&app.workspace_key());
        assert!(
            cleared.chat_draft.is_empty(),
            "sending or clearing the prompt drops the stored draft without waiting"
        );

        cleanup_session(dir.path());
    }

    #[test]
    fn renaming_does_not_store_the_title_as_the_draft() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = session_app(dir.path());
        app.chat_state.text_input.text = "real draft".to_string();
        super::flush_composer_if_due(&mut app, std::time::Duration::ZERO);

        app.chat_state.start_rename();
        assert_ne!(app.chat_state.text_input.text, "real draft");
        super::save_session(&app);
        let stored = session_state::load_session(&app.workspace_key());
        assert_eq!(stored.chat_draft, "real draft");

        cleanup_session(dir.path());
    }

    /// An `App` whose `.gaviero/settings.json` holds `settings`, with the
    /// settings-error modal raised the way `main` raises it.
    fn broken_settings_app(dir: &std::path::Path, settings: &str) -> App {
        std::fs::create_dir_all(dir.join(".gaviero")).unwrap();
        std::fs::write(dir.join(".gaviero/settings.json"), settings).unwrap();
        let workspace = Workspace::single_folder(dir.to_path_buf());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(workspace, tx);
        app.show_settings_errors();
        app
    }

    fn key(code: crossterm::event::KeyCode) -> crossterm::event::KeyEvent {
        crossterm::event::KeyEvent::new(code, crossterm::event::KeyModifiers::NONE)
    }

    #[test]
    fn valid_settings_raise_no_modal() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = session_app(dir.path());
        app.show_settings_errors();
        assert!(
            app.settings_error_dialog
                .as_ref()
                .is_none_or(|d| d.errors.iter().all(|e| !e.path.starts_with(dir.path())))
        );
    }

    #[test]
    fn continue_opens_settings_file_at_the_error() {
        let dir = tempfile::tempdir().unwrap();
        // Multi-byte char before the error: the parser's byte column must
        // land on the right char.
        let mut app = broken_settings_app(dir.path(), "{\n  \"ñ\": 1 \"b\": 2\n}\n");
        assert!(app.settings_error_dialog.is_some());

        handle_settings_error_key(&mut app, &key(crossterm::event::KeyCode::Enter));

        assert!(app.settings_error_dialog.is_none());
        assert!(!app.should_quit);
        assert!(app.focus == Focus::Editor);
        let buf = &app.buffers[app.active_buffer];
        assert!(
            buf.path
                .as_deref()
                .is_some_and(|p| p.ends_with(".gaviero/settings.json"))
        );
        assert_eq!(buf.cursor.line, 1);
        let line: String = buf.text.line(1).chars().skip(buf.cursor.col).collect();
        assert!(line.starts_with("\"b\""), "cursor at {line:?}");
    }

    #[test]
    fn q_quits_and_ctrl_c_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = broken_settings_app(dir.path(), "{");
        let buffers_before = app.buffers.len();

        let ctrl_c = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('c'),
            crossterm::event::KeyModifiers::CONTROL,
        );
        handle_settings_error_key(&mut app, &ctrl_c);
        handle_settings_error_key(&mut app, &key(crossterm::event::KeyCode::Char('x')));
        assert!(
            app.settings_error_dialog.is_some(),
            "only q / Enter / c answer"
        );
        assert_eq!(app.buffers.len(), buffers_before);

        handle_settings_error_key(&mut app, &key(crossterm::event::KeyCode::Char('q')));
        assert!(app.should_quit);
        assert_eq!(app.buffers.len(), buffers_before, "quitting opens nothing");
    }

    /// A folder whose `src/seed.rs` calls `src/zz_target.rs` (a resolvable
    /// bare call), served by a one-folder registry.
    fn linked_services(dir: &std::path::Path) -> gaviero_core::repo_map::GraphServices {
        let src = dir.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("seed.rs"), "pub fn gv_seed_fn() { gv_target_fn(); }\n").unwrap();
        std::fs::write(src.join("zz_target.rs"), "pub fn gv_target_fn() {}\n").unwrap();
        gaviero_core::repo_map::GraphServices::new(vec![gaviero_core::repo_map::GraphFolder {
            root: dir.to_path_buf(),
            db_path: dir.join(".gaviero").join("code_graph.db"),
            excludes: Vec::new(),
            specificity: gaviero_core::repo_map::SpecificityConfig::default(),
        }])
    }

    #[tokio::test]
    async fn repo_map_for_returns_the_live_graph() {
        let dir = tempfile::tempdir().unwrap();
        let services = linked_services(dir.path());
        let map = repo_map_for(&services, dir.path()).await.expect("live map");
        assert!(map.edge_count() >= 2, "edges: {}", map.edge_count());
        assert!(dir.path().join(".gaviero").join("code_graph.db").exists());
    }

    #[tokio::test]
    async fn compute_impact_summary_uses_the_service() {
        let dir = tempfile::tempdir().unwrap();
        let services = linked_services(dir.path());
        let service = services.primary().cloned().unwrap();
        let text = compute_impact_summary(service, vec!["src/zz_target.rs".to_string()])
            .await
            .expect("an impact summary");
        assert!(text.contains("blast_radius"), "{text}");
    }
}
