use super::*;

pub(super) fn render(app: &mut App, frame: &mut Frame) {
    let size = frame.area();

    let main_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(1),
        ])
        .split(size);

    let tab_area = main_layout[0];
    let main_area = main_layout[1];
    let status_area = main_layout[2];

    app.layout.tab_area = tab_area;
    app.layout.status_area = status_area;

    app.render_tab_bar(frame, tab_area);

    if let Some(fs_panel) = app.fullscreen_panel {
        // Exactly one panel is on screen: drop every panel rect from the
        // previous layout pass so stale rects can't route mouse events to
        // panels that are no longer visible. `render_fullscreen` re-sets
        // the rect of the panel it draws.
        app.layout.file_tree_area = None;
        app.layout.left_header_area = None;
        app.layout.editor_area = Rect::default();
        app.layout.preview_area = None;
        app.preview_lines.clear();
        app.preview_hover_href = None;
        app.layout.side_panel_area = None;
        app.layout.side_header_area = None;
        app.layout.terminal_area = None;
        app.render_fullscreen(frame, main_area, fs_panel);
        app.render_status_bar(frame, status_area);
        render_agent_finish_toast(app, frame, main_area);
        if fs_panel == Focus::Editor
            && app.settings_error_dialog.is_none()
            && app.syntax_error_dialog.is_none()
            && app.disk_conflict.is_none()
        {
            app.update_cursor_position(frame, app.layout.editor_area);
        }
        if app.quit_confirm {
            app.render_quit_confirm(frame, size);
        }
        render_close_chat_dialog(app, frame, size);
        if app.codex_trust_dialog.is_some() {
            app.render_codex_trust_dialog(frame, size);
        }
        if matches!(
            app.bulk_op_state,
            Some(
                BulkOpState::ConfirmDelete { .. }
                    | BulkOpState::ConfirmMove { .. }
                    | BulkOpState::ConfirmCopy { .. }
            )
        ) {
            app.render_bulk_op_dialog(frame, size);
        }
        if app.settings_error_dialog.is_some() {
            app.render_settings_error_dialog(frame, size);
        }
        if app.syntax_error_dialog.is_some() {
            app.render_syntax_error_dialog(frame, size);
        }
        if app.location_picker.is_some() {
            super::nav::render_picker(app, frame, size);
        }
        render_new_build_popup(app, frame, size);
        render_disk_conflict_dialog(app, frame, size);
        return;
    }

    app.layout.terminal_area = None;
    let (panels_area, terminal_area) = if app.panel_visible.terminal {
        let term_pct = app.terminal_split_percent;
        let v_split = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Percentage(100 - term_pct),
                Constraint::Percentage(term_pct),
            ])
            .split(main_area);
        app.layout.terminal_area = Some(v_split[1]);
        (v_split[0], Some(v_split[1]))
    } else {
        (main_area, None)
    };

    let (eff_ft_w, eff_sp_w) = app.effective_panel_constraints(panels_area.width);

    let mut constraints = Vec::new();
    if app.panel_visible.file_tree {
        constraints.push(Constraint::Length(eff_ft_w));
    }
    if app.panel_visible.editor {
        constraints.push(Constraint::Min(20));
    }
    if app.panel_visible.side_panel {
        constraints.push(Constraint::Length(eff_sp_w));
    }

    let h_layout = Layout::default()
        .direction(Direction::Horizontal)
        .constraints(constraints)
        .split(panels_area);

    let mut panel_idx = 0;

    app.layout.file_tree_area = None;
    app.layout.left_header_area = None;
    if app.panel_visible.file_tree {
        let full_area = h_layout[panel_idx];
        let left_focused = app.focus == Focus::FileTree;
        let title = app.left_panel_title(false);
        let (header_area, content_area) =
            App::render_panel_header(frame, full_area, title, left_focused, true);
        app.layout.left_header_area = Some(header_area);
        app.layout.file_tree_area = Some(content_area);
        app.render_left_panel_content(frame, content_area, left_focused);

        panel_idx += 1;
    }

    if app.panel_visible.editor {
        let editor_full_area = h_layout[panel_idx];
        let editor_focused = app.focus == Focus::Editor;
        // The header draws one leading space before the title.
        let editor_title_room = (editor_full_area.width as usize).saturating_sub(1);
        let editor_title = active_buffer_header_title(app, editor_title_room)
            .unwrap_or_else(|| "EDITOR".to_string());
        let editor_header_override = app
            .buffers
            .get(app.active_buffer)
            .filter(|b| b.diff_view.is_some())
            .map(|_| (theme::DIFF_VIEW_HEADER_BG, theme::DIFF_VIEW_HEADER_FG));
        let (_editor_header, editor_content) = render_panel_header_styled(
            frame,
            editor_full_area,
            &editor_title,
            editor_focused,
            false,
            editor_header_override,
        );

        app.layout.preview_area = None;

        let preview_mode = app.preview_mode();
        let md_active = app.current_buffer_has_preview() && preview_mode.is_active();

        let (actual_editor_area, preview_area) = match preview_mode {
            _ if review_covers_document(app) => (editor_content, None),
            MarkdownPreviewMode::Off => (editor_content, None),
            MarkdownPreviewMode::Split if md_active => {
                // Keep at least a few columns for the source pane (gutter + scrollbar).
                let split = Layout::default()
                    .direction(Direction::Horizontal)
                    .constraints([Constraint::Ratio(1, 2), Constraint::Ratio(1, 2)])
                    .split(editor_content);
                (split[0], Some(split[1]))
            }
            MarkdownPreviewMode::PreviewOnly if md_active => {
                (Rect::default(), Some(editor_content))
            }
            _ => (editor_content, None),
        };

        if actual_editor_area.width > 0 && actual_editor_area.height > 0 {
            app.layout.editor_area = actual_editor_area;
            app.render_editor(frame, actual_editor_area);
        } else {
            app.layout.editor_area = Rect::default();
        }

        if let Some(preview_area) = preview_area {
            app.layout.preview_area = Some(preview_area);
            app.render_markdown_preview(frame, preview_area);
        } else {
            app.preview_lines.clear();
            app.preview_hover_href = None;
            app.preview_selection = None;
        }
        panel_idx += 1;
    } else {
        app.layout.editor_area = Rect::default();
        app.layout.preview_area = None;
        app.preview_lines.clear();
        app.preview_hover_href = None;
        app.preview_selection = None;
    }

    app.layout.side_panel_area = None;
    app.layout.side_header_area = None;
    if app.panel_visible.side_panel && panel_idx < h_layout.len() {
        let full_area = h_layout[panel_idx];
        let side_focused = app.focus == Focus::SidePanel;
        let side_title = app.side_panel_title(false);
        let (side_header, content_area) =
            App::render_panel_header(frame, full_area, side_title, side_focused, true);
        app.layout.side_header_area = Some(side_header);
        app.layout.side_panel_area = Some(content_area);
        app.render_side_panel(frame, content_area);
    }

    if let Some(term_area) = terminal_area {
        app.render_terminal(frame, term_area);
    }

    app.render_status_bar(frame, status_area);
    if app.settings_error_dialog.is_none()
        && app.syntax_error_dialog.is_none()
        && app.disk_conflict.is_none()
    {
        app.update_cursor_position(frame, app.layout.editor_area);
    }

    if app.quit_confirm {
        app.render_quit_confirm(frame, size);
    }
    render_close_chat_dialog(app, frame, size);
    if matches!(
        app.bulk_op_state,
        Some(
            BulkOpState::ConfirmDelete { .. }
                | BulkOpState::ConfirmMove { .. }
                | BulkOpState::ConfirmCopy { .. }
        )
    ) {
        app.render_bulk_op_dialog(frame, size);
    }
    if app.settings_error_dialog.is_some() {
        app.render_settings_error_dialog(frame, size);
    }
    if app.syntax_error_dialog.is_some() {
        app.render_syntax_error_dialog(frame, size);
    }
    if app.location_picker.is_some() {
        super::nav::render_picker(app, frame, size);
    }
    render_new_build_popup(app, frame, size);
    render_disk_conflict_dialog(app, frame, size);
}

/// Whether the active tab is a document that has to make room for a review,
/// which [`render_editor`] draws over whatever tab is open.
fn review_covers_document(app: &App) -> bool {
    super::editing::active_document(app).is_some()
        && (app.has_active_review()
            || (app.left_panel == LeftPanelMode::Changes && app.changes_state.is_some()))
}

pub(super) fn render_fullscreen(app: &mut App, frame: &mut Frame, area: Rect, panel: Focus) {
    let title = match panel {
        Focus::FileTree => app.left_panel_title(true).to_string(),
        Focus::Editor => {
            const SUFFIX: &str = " (fullscreen)";
            let room = (area.width as usize).saturating_sub(1 + SUFFIX.len());
            active_buffer_header_title(app, room)
                .map(|label| format!("{label}{SUFFIX}"))
                .unwrap_or_else(|| format!("EDITOR{SUFFIX}"))
        }
        Focus::SidePanel => app.side_panel_title(true).to_string(),
        Focus::Terminal => "TERMINAL (fullscreen)".to_string(),
    };

    let (_header, content) = App::render_panel_header(frame, area, &title, true, false);

    match panel {
        Focus::FileTree => {
            app.layout.file_tree_area = Some(content);
            app.render_left_panel_content(frame, content, true);
        }
        Focus::Editor
            if super::editing::active_document(app).is_some() && !review_covers_document(app) =>
        {
            app.layout.editor_area = Rect::default();
            app.layout.preview_area = Some(content);
            app.render_markdown_preview(frame, content);
        }
        Focus::Editor => {
            app.layout.editor_area = content;
            app.render_editor(frame, content);
        }
        Focus::SidePanel => {
            app.layout.side_panel_area = Some(content);
            app.render_side_panel(frame, content);
        }
        Focus::Terminal => {
            app.render_terminal(frame, content);
        }
    }
}

pub(super) fn left_panel_title(app: &App, fullscreen: bool) -> &'static str {
    match (app.left_panel, fullscreen) {
        (LeftPanelMode::FileTree, false) => "EXPLORER",
        (LeftPanelMode::FileTree, true) => "EXPLORER (fullscreen)",
        (LeftPanelMode::Search, false) => "SEARCH",
        (LeftPanelMode::Search, true) => "SEARCH (fullscreen)",
        (LeftPanelMode::Review, false) => "REVIEW",
        (LeftPanelMode::Review, true) => "REVIEW (fullscreen)",
        (LeftPanelMode::Changes, false) => "CHANGES",
        (LeftPanelMode::Changes, true) => "CHANGES (fullscreen)",
        (LeftPanelMode::TurnReview, false) => "TURN REVIEW",
        (LeftPanelMode::TurnReview, true) => "TURN REVIEW (fullscreen)",
    }
}

pub(super) fn side_panel_title(app: &App, fullscreen: bool) -> &'static str {
    match (app.side_panel, fullscreen) {
        (SidePanelMode::AgentChat, false) => "AGENT CHAT [Alt+a]",
        (SidePanelMode::AgentChat, true) => "AGENT CHAT [Alt+a] (fullscreen)",
        (SidePanelMode::HistoryPanel, false) => "HISTORY [Alt+h]",
        (SidePanelMode::HistoryPanel, true) => "HISTORY [Alt+h] (fullscreen)",
        (SidePanelMode::GitPanel, false) => "GIT [Alt+g]",
        (SidePanelMode::GitPanel, true) => "GIT [Alt+g] (fullscreen)",
        (SidePanelMode::MemoryPanel, false) => "MEMORY [Alt+m]",
        (SidePanelMode::MemoryPanel, true) => "MEMORY [Alt+m] (fullscreen)",
        (SidePanelMode::CodeGraph, false) => "CODE GRAPH [Alt+r]",
        (SidePanelMode::CodeGraph, true) => "CODE GRAPH [Alt+r] (fullscreen)",
        (SidePanelMode::SwarmDashboard, false) => "SWARM [Alt+w]",
        (SidePanelMode::SwarmDashboard, true) => "SWARM [Alt+w] (fullscreen)",
        (SidePanelMode::Queue, false) => "QUEUE [Alt+u]",
        (SidePanelMode::Queue, true) => "QUEUE [Alt+u] (fullscreen)",
    }
}

pub(super) fn render_left_panel_content(
    app: &mut App,
    frame: &mut Frame,
    area: Rect,
    focused: bool,
) {
    match app.left_panel {
        LeftPanelMode::FileTree => {
            let move_src = app.current_move_source();
            app.file_tree
                .render(area, frame.buffer_mut(), focused, move_src.as_deref());
            if let Some(ref dialog) = app.tree_dialog {
                app.render_tree_dialog(frame, area, dialog);
            }
            if app.move_state.is_some() {
                app.render_move_panel_info(frame, area);
            }
            if matches!(app.bulk_op_state, Some(BulkOpState::SelectingDest { .. })) {
                app.render_bulk_dest_hint(frame, area);
            }
        }
        LeftPanelMode::Search => {
            app.search_panel.render(area, frame.buffer_mut(), focused);
        }
        LeftPanelMode::Review => {
            app.render_review_file_list(frame, area, focused);
        }
        LeftPanelMode::Changes => {
            app.render_changes_file_list(frame, area, focused);
        }
        LeftPanelMode::TurnReview => {
            super::turn_review::render_turn_review_list(app, frame, area, focused);
        }
    }
}

pub(super) fn current_move_source(app: &App) -> Option<std::path::PathBuf> {
    match &app.move_state {
        Some(MoveState::SelectingDest(path)) | Some(MoveState::Confirming(path, _)) => {
            Some(path.clone())
        }
        _ => None,
    }
}

/// Label of every open buffer, in buffer order: its display name, prefixed
/// `<folder>:` (or `workspace:` for a file under the workspace directory but
/// outside every folder) when another open buffer has the same relative path
/// under a different root — `gaviero:settings.json` beside
/// `gaviero-flutter:settings.json`. Same-name files at different relative
/// paths, or in the same folder, keep the bare name.
pub(super) fn buffer_labels(app: &App) -> Vec<String> {
    let roots = label_roots(app);
    let entries: Vec<(String, Option<(String, std::path::PathBuf)>)> = app
        .buffers
        .iter()
        .map(|b| {
            // An explicit tab label (`global:settings.json`) already says
            // where the file is.
            let rooted = match (&b.tab_label, &b.path) {
                (None, Some(path)) => relative_to_root(&roots, path),
                _ => None,
            };
            (b.display_name().to_string(), rooted)
        })
        .collect();
    prefix_shared_relative_paths(&entries)
}

/// `(label, directory)` of every root a buffer's path is shown relative to.
fn label_roots(app: &App) -> Vec<(String, std::path::PathBuf)> {
    let folders: Vec<(String, std::path::PathBuf)> = app
        .workspace
        .folders()
        .iter()
        .map(|f| (f.display_name().to_string(), f.path.clone()))
        .collect();
    let mut roots: Vec<(String, std::path::PathBuf)> = super::side_panel::unique_root_labels(&folders)
        .into_iter()
        .zip(folders.into_iter().map(|(_, path)| path))
        .collect();
    // `<workspace dir>/.gaviero/settings.json`. Listed after the folders so a
    // folder that is the workspace directory (single-folder mode) wins.
    let layer = app.workspace.workspace_layer_path();
    if let Some(dir) = layer.parent().and_then(std::path::Path::parent) {
        roots.push(("workspace".to_string(), dir.to_path_buf()));
    }
    roots
}

/// `(root label, path relative to it)` for the deepest root holding `path`;
/// the first listed wins a tie. Lexical: buffer paths and folder roots are
/// both canonical already, and render must not touch the filesystem.
fn relative_to_root(
    roots: &[(String, std::path::PathBuf)],
    path: &std::path::Path,
) -> Option<(String, std::path::PathBuf)> {
    let mut best: Option<(&str, &std::path::Path, usize)> = None;
    for (label, root) in roots {
        if label.is_empty() {
            continue;
        }
        let Ok(rel) = path.strip_prefix(root) else {
            continue;
        };
        let depth = root.components().count();
        if best.is_none_or(|(_, _, d)| depth > d) {
            best = Some((label, rel, depth));
        }
    }
    best.map(|(label, rel, _)| (label.to_string(), rel.to_path_buf()))
}

/// `entries` are `(name, (root, relative path))`. A name gets its `root:`
/// prefix only when another entry has the same relative path under a
/// different root.
fn prefix_shared_relative_paths(
    entries: &[(String, Option<(String, std::path::PathBuf)>)],
) -> Vec<String> {
    entries
        .iter()
        .enumerate()
        .map(|(i, (name, rooted))| {
            let Some((root, rel)) = rooted else {
                return name.clone();
            };
            let shared = entries.iter().enumerate().any(|(j, (_, other))| {
                j != i && other.as_ref().is_some_and(|(r, p)| p == rel && r != root)
            });
            if shared {
                format!("{root}:{name}")
            } else {
                name.clone()
            }
        })
        .collect()
}

/// Label of the active buffer — see [`buffer_labels`].
pub(super) fn active_buffer_label(app: &App) -> Option<String> {
    buffer_labels(app).into_iter().nth(app.active_buffer)
}

/// Title of the header above the editor: the active buffer's label with its
/// file name widened to the path inside the workspace, in at most `max_chars`.
/// A multi-folder workspace always names the folder (`repo:src/main.rs`); a
/// single folder keeps only the prefix its label already has. Files outside
/// every root and explicitly labelled tabs keep their label.
pub(super) fn active_buffer_header_title(app: &App, max_chars: usize) -> Option<String> {
    let label = active_buffer_label(app)?;
    let buffer = app.buffers.get(app.active_buffer)?;
    let rooted = match (&buffer.tab_label, &buffer.path) {
        (None, Some(path)) => relative_to_root(&label_roots(app), path),
        _ => None,
    };
    let title = match rooted {
        Some((root, rel)) => {
            let rel = rel.to_string_lossy().replace('\\', "/");
            if app.workspace.folders().len() > 1 {
                format!("{root}:{rel}")
            } else {
                let prefix = label.strip_suffix(buffer.display_name()).unwrap_or_default();
                format!("{prefix}{rel}")
            }
        }
        None => label,
    };
    Some(keep_path_tail(&title, max_chars))
}

/// Clip `title` from the left: the file name is the end of the path, and the
/// header would otherwise cut it off first.
fn keep_path_tail(title: &str, max_chars: usize) -> String {
    let len = title.chars().count();
    if len <= max_chars {
        return title.to_string();
    }
    if max_chars == 0 {
        return String::new();
    }
    let tail: String = title.chars().skip(len + 1 - max_chars).collect();
    format!("…{tail}")
}

/// Tab bar entries for every buffer: diff views orange, the global
/// settings file violet. Rendering and mouse hit-testing share this so a
/// relabelled tab is clicked where it is drawn.
pub(super) fn tab_titles(app: &App) -> Vec<(String, bool, crate::widgets::tabs::TabKind)> {
    use crate::widgets::tabs::TabKind;
    app.buffers
        .iter()
        .zip(buffer_labels(app))
        .map(|(b, label)| {
            let kind = if b.diff_view.is_some() {
                TabKind::DiffView
            } else if b.settings.as_ref().is_some_and(|s| s.global) {
                TabKind::Global
            } else {
                TabKind::Normal
            };
            (label, b.modified, kind)
        })
        .collect()
}

pub(super) fn render_tab_bar(app: &App, frame: &mut Frame, area: Rect) {
    let titles = tab_titles(app);
    let tab_bar = TabBar {
        titles: &titles,
        active: app.active_buffer,
        closable: false,
        badges: None,
        palette: crate::widgets::tabs::EDITOR_PALETTE,
    };
    tab_bar.render(area, frame.buffer_mut());
}

pub(super) fn render_editor(app: &mut App, frame: &mut Frame, area: Rect) {
    if app.batch_review.is_some() {
        app.render_batch_review_diff(frame, area);
        return;
    }

    if app.left_panel == LeftPanelMode::Changes && app.changes_state.is_some() {
        app.render_changes_diff(frame, area);
        return;
    }

    // The turn review is a *list* panel: it never paints the editor area. The
    // selected file is read by opening the shared read-only diff tab (`Enter`),
    // exactly as the git and HISTORY panels do, so the editor pane keeps
    // showing the active buffer.
    if let Some(ref mut review) = app.diff_review {
        diff_overlay::render_diff_overlay(area, frame.buffer_mut(), review, &app.theme);
        return;
    }

    if app.buffers.is_empty() {
        let msg = " Press Ctrl+\\ to focus file tree, then Enter to open a file";
        let style = app.theme.default_style();
        let y = area.y + area.height / 2;
        if y < area.bottom() {
            for (i, ch) in msg.chars().enumerate() {
                let x = area.x + i as u16;
                if x < area.right() {
                    frame.buffer_mut()[(x, y)].set_char(ch).set_style(style);
                }
            }
        }
        return;
    }

    let editor_area = if app.find_bar_active {
        app.render_find_bar(frame, area);
        Rect {
            x: area.x,
            y: area.y + 1,
            width: area.width,
            height: area.height.saturating_sub(1),
        }
    } else {
        area
    };

    // A restored wrapped tab's scroll offset counts visual rows; now that the
    // content width is known, bound it once against the real wrap layout.
    let active = app.active_buffer;
    if app.buffers[active].take_scroll_clamp_request() {
        let (vp_h, content_w) =
            super::editing::editor_viewport(app.buffers[active].line_count(), editor_area);
        app.buffers[active].clamp_scroll_top(vp_h, content_w);
    }
    // Alt+P changed this pane's width: put the line the user was reading back
    // at the top, now that its wrapped row can be computed.
    if let Some(request) = app.buffers[active].take_top_line_request() {
        let buf = &mut app.buffers[active];
        let (vp_h, content_w) = super::editing::editor_viewport(buf.line_count(), editor_area);
        buf.scroll_line_to_top(request.line, vp_h, content_w);
        if request.bring_cursor {
            buf.bring_cursor_into_view(vp_h, content_w);
        }
    }

    let buf = &app.buffers[app.active_buffer];
    let highlight_config = buf
        .lang_name
        .as_ref()
        .and_then(|name| app.highlight_configs.get(name));

    let view = EditorView::new(
        buf,
        &app.theme,
        highlight_config,
        app.focus == Focus::Editor,
    );
    view.render(editor_area, frame.buffer_mut());
}

pub(super) fn render_find_bar(app: &App, frame: &mut Frame, area: Rect) {
    let bar_y = area.y;
    let buf = frame.buffer_mut();
    let bg = theme::INPUT_BG;
    let fg = theme::TEXT_FG;
    let label_fg = theme::FOCUS_BORDER;

    for x in area.x..area.right() {
        if bar_y < buf.area().bottom() {
            buf[(x, bar_y)]
                .set_char(' ')
                .set_style(Style::default().bg(bg));
        }
    }

    let label = " Find: ";
    let label_style = Style::default()
        .fg(label_fg)
        .bg(bg)
        .add_modifier(Modifier::BOLD);
    let mut x = area.x;
    for ch in label.chars() {
        if x < area.right() && bar_y < buf.area().bottom() {
            buf[(x, bar_y)].set_char(ch).set_style(label_style);
        }
        x += 1;
    }
    let text_start = x;

    let input_style = Style::default().fg(fg).bg(bg);
    for ch in app.find_input.text.chars() {
        if x >= area.right() {
            break;
        }
        if bar_y < buf.area().bottom() {
            buf[(x, bar_y)].set_char(ch).set_style(input_style);
        }
        x += 1;
    }

    if app.find_bar_active {
        let cursor_x = text_start + app.find_input.cursor as u16;
        if cursor_x < area.right() && bar_y < buf.area().bottom() {
            let cursor_style = Style::default().fg(bg).bg(fg);
            buf[(cursor_x, bar_y)].set_style(cursor_style);
        }
    }

    let counts = if super::editing::preview_owns_find(app) {
        let matches =
            crate::panels::chat_markdown::preview_find_matches(&app.preview_lines, &app.find_input.text);
        let current = app
            .preview_find_current
            .and_then(|cur| matches.iter().position(|m| (m.line, m.start) == cur))
            .map_or(0, |i| i + 1);
        Some((matches.len(), current))
    } else {
        app.buffers
            .get(app.active_buffer)
            .map(|b| (b.search_match_count(), b.current_match_index()))
    };
    if let Some((total, current)) = counts {
        if total > 0 {
            let indicator = format!(" {}/{} ", current, total);
            let ind_style = Style::default().fg(theme::TEXT_DIM).bg(bg);
            let ind_start = area.right().saturating_sub(indicator.len() as u16);
            for (i, ch) in indicator.chars().enumerate() {
                let ix = ind_start + i as u16;
                if ix < area.right() && bar_y < buf.area().bottom() {
                    buf[(ix, bar_y)].set_char(ch).set_style(ind_style);
                }
            }
        } else if !app.find_input.is_empty() {
            let indicator = " No matches ";
            let ind_style = Style::default().fg(theme::ERROR).bg(bg);
            let ind_start = area.right().saturating_sub(indicator.len() as u16);
            for (i, ch) in indicator.chars().enumerate() {
                let ix = ind_start + i as u16;
                if ix < area.right() && bar_y < buf.area().bottom() {
                    buf[(ix, bar_y)].set_char(ch).set_style(ind_style);
                }
            }
        }
    }
}

pub(super) fn render_tree_dialog(
    _app: &App,
    frame: &mut Frame,
    tree_area: Rect,
    dialog: &TreeDialog,
) {
    let dialog_height: u16 = 2;
    if tree_area.height < dialog_height + 2 {
        return;
    }

    let y = tree_area.bottom() - dialog_height;
    let dialog_area = Rect {
        x: tree_area.x,
        y,
        width: tree_area.width.saturating_sub(1),
        height: dialog_height,
    };

    let bg_style = Style::default().fg(theme::TEXT_BRIGHT).bg(theme::INPUT_BG);

    for row in 0..dialog_area.height {
        for col in 0..dialog_area.width {
            let cx = dialog_area.x + col;
            let cy = dialog_area.y + row;
            if cx < frame.area().right() && cy < frame.area().bottom() {
                frame.buffer_mut()[(cx, cy)]
                    .set_char(' ')
                    .set_style(bg_style);
            }
        }
    }

    let sep_style = Style::default().fg(theme::FOCUS_BORDER).bg(theme::INPUT_BG);
    for col in 0..dialog_area.width {
        let cx = dialog_area.x + col;
        if cx < frame.area().right() {
            frame.buffer_mut()[(cx, y)]
                .set_char('─')
                .set_style(sep_style);
        }
    }

    let input_y = y + 1;
    let prompt = dialog.prompt();
    let prompt_style = Style::default().fg(theme::FOCUS_BORDER).bg(theme::INPUT_BG);

    let mut x = dialog_area.x;
    for ch in prompt.chars() {
        if x < dialog_area.x + dialog_area.width {
            frame.buffer_mut()[(x, input_y)]
                .set_char(ch)
                .set_style(prompt_style);
            x += 1;
        }
    }

    let input_start_x = x;
    let is_delete = matches!(dialog.kind, TreeDialogKind::Delete);
    let display_text = if is_delete {
        dialog
            .original_path
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or(&dialog.input)
    } else {
        &dialog.input
    };
    for ch in display_text.chars() {
        if x < dialog_area.x + dialog_area.width {
            frame.buffer_mut()[(x, input_y)]
                .set_char(ch)
                .set_style(bg_style);
            x += 1;
        }
    }

    if !is_delete {
        let cursor_x = input_start_x + dialog.input[..dialog.cursor].chars().count() as u16;
        if cursor_x < dialog_area.x + dialog_area.width && input_y < frame.area().bottom() {
            frame.set_cursor_position((cursor_x, input_y));
        }
    }
}

/// Default status-bar hints when the editor is focused and idle.
fn editor_status_key_hints(app: &App, buf: &crate::editor::buffer::Buffer) -> String {
    if buf.document.is_some() {
        return String::new();
    }
    let mut parts: Vec<&str> = Vec::new();
    if app.current_buffer_has_preview() {
        parts.push("Alt+P: preview");
    }
    parts.push("Alt+Z: wrap");
    if !buf.read_only {
        parts.push("F5: reformat");
        parts.push("F6: format level");
    }
    parts.join("  ")
}

fn preview_hover_status(href: &str) -> String {
    use crate::editor::markdown::{MarkdownLinkTarget, classify_markdown_link, line_fragment};
    match classify_markdown_link(href) {
        Some(MarkdownLinkTarget::External(url)) => format!("Click to open in browser  {url}"),
        Some(MarkdownLinkTarget::Local { path, fragment }) => match fragment {
            Some(frag) => match line_fragment(&frag) {
                Some(line) => format!("Click to open in editor  {}:{}", path.display(), line + 1),
                None => format!("Click to open  {}  #{frag}", path.display()),
            },
            None => format!("Click to open in editor  {}", path.display()),
        },
        Some(MarkdownLinkTarget::Fragment(frag)) => format!("Click to jump to  #{frag}"),
        None => format!("Cannot follow  {href}"),
    }
}

/// How long the agent notice banner stays visible (status bar + fullscreen toast).
const AGENT_FINISH_BANNER_SECS: u64 = 8;

fn active_agent_notice(app: &App) -> Option<(&str, crate::notify::NotifyEvent)> {
    let (msg, when, event) = app.agent_notice_banner.as_ref()?;
    if when.elapsed().as_secs() >= AGENT_FINISH_BANNER_SECS {
        return None;
    }
    Some((msg.as_str(), *event))
}

/// Glyph + accent colour for a banner: a finished turn reads as success, a
/// blocked turn as "your move".
fn notice_decoration(event: crate::notify::NotifyEvent) -> (char, Color) {
    match event {
        crate::notify::NotifyEvent::AgentFinished => ('✓', theme::SUCCESS),
        crate::notify::NotifyEvent::AgentWaiting => ('?', theme::WARNING),
    }
}

/// Floating toast over the main panel when an agent milestone lands during
/// fullscreen (e.g. mpv in the terminal) — the status bar alone is easy to miss.
pub(super) fn render_agent_finish_toast(app: &App, frame: &mut Frame, area: Rect) {
    if app.fullscreen_panel.is_none() || !app.terminal_has_focus {
        return;
    }
    let Some((msg, event)) = active_agent_notice(app) else {
        return;
    };
    if area.width < 12 || area.height < 3 {
        return;
    }

    let (glyph, accent) = notice_decoration(event);
    let label = format!(" {glyph} {msg}");
    let max_w = area.width.saturating_sub(4) as usize;
    let display: String = label.chars().take(max_w).collect();
    let text_w = display.chars().count() as u16;
    let box_w = text_w.saturating_add(4).min(area.width);
    let box_h: u16 = 3;
    let x = area.x + (area.width.saturating_sub(box_w)) / 2;
    let y = area.y + area.height.saturating_sub(box_h + 1);

    let border_style = Style::default().fg(accent);
    let fill_style = Style::default().fg(Color::Black).bg(accent);
    let buf = frame.buffer_mut();

    for row in 0..box_h {
        for col in 0..box_w {
            let cx = x + col;
            let cy = y + row;
            if cx >= buf.area().right() || cy >= buf.area().bottom() {
                continue;
            }
            let (ch, style) = if row == 0 {
                let ch = if col == 0 {
                    '┌'
                } else if col == box_w - 1 {
                    '┐'
                } else {
                    '─'
                };
                (ch, border_style)
            } else if row == box_h - 1 {
                let ch = if col == 0 {
                    '└'
                } else if col == box_w - 1 {
                    '┘'
                } else {
                    '─'
                };
                (ch, border_style)
            } else if col == 0 || col == box_w - 1 {
                ('│', border_style)
            } else {
                let text_col = col.saturating_sub(1) as usize;
                let ch = display.chars().nth(text_col).unwrap_or(' ');
                (ch, fill_style)
            };
            buf[(cx, cy)].set_char(ch).set_style(style);
        }
    }
}

pub(super) fn render_status_bar(app: &App, frame: &mut Frame, area: Rect) {
    if let Some(ref review) = app.diff_review {
        let proposal = &review.proposal;
        let total = proposal.structural_hunks.len();
        let filename = proposal
            .file_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("?");

        let accepted = proposal
            .structural_hunks
            .iter()
            .filter(|h| h.status == gaviero_core::types::HunkStatus::Accepted)
            .count();
        let (status_text, style) = (
            format!(
                " REVIEW  {} [{}/{} accepted] from {}  |  a/r: hunk  A/R: all  ]h/[h: nav  f: finalize  q: dismiss",
                filename, accepted, total, proposal.source
            ),
            Style::default().fg(Color::Black).bg(theme::WARNING),
        );

        for (i, ch) in status_text.chars().enumerate() {
            let x = area.x + i as u16;
            if x < area.right() {
                frame.buffer_mut()[(x, area.y)]
                    .set_char(ch)
                    .set_style(style);
            }
        }
        for x in (area.x + status_text.len() as u16)..area.right() {
            frame.buffer_mut()[(x, area.y)].set_style(style);
        }
        return;
    }

    if let Some(ref br) = app.batch_review {
        let n = br.proposals.len();
        let current = br.selected_index + 1;
        let status_text = if br.confirm_discard {
            format!(" Discard the whole review ({n} files, nothing written)?  y: discard  any other key: keep reviewing")
        } else {
            format!(
                " REVIEW ({} files)  [{}/{}]  |  a: accept  r: reject  f: apply all  Esc: discard  Ctrl+←→: panel",
                n, current, n,
            )
        };
        let style = Style::default().fg(Color::Black).bg(theme::WARNING);
        for (i, ch) in status_text.chars().enumerate() {
            let x = area.x + i as u16;
            if x < area.right() {
                frame.buffer_mut()[(x, area.y)]
                    .set_char(ch)
                    .set_style(style);
            }
        }
        for x in (area.x + status_text.len() as u16)..area.right() {
            frame.buffer_mut()[(x, area.y)].set_style(style);
        }
        return;
    }

    if let Some((msg, event)) = active_agent_notice(app) {
        let (glyph, accent) = notice_decoration(event);
        let status_text = format!(" {glyph} {msg}");
        let style = Style::default().fg(Color::Black).bg(accent);
        let mut painted = 0u16;
        for (i, ch) in status_text.chars().enumerate() {
            let x = area.x + i as u16;
            if x < area.right() {
                frame.buffer_mut()[(x, area.y)]
                    .set_char(ch)
                    .set_style(style);
                painted = i as u16 + 1;
            }
        }
        // Column count, not byte length: the glyph is multi-byte, and `len()`
        // here would skip past cells and leave them unstyled.
        for x in (area.x + painted)..area.right() {
            frame.buffer_mut()[(x, area.y)].set_style(style);
        }
        return;
    }

    let focus_label = match app.focus {
        Focus::Editor => "EDIT",
        Focus::FileTree => match app.left_panel {
            LeftPanelMode::FileTree => "TREE",
            LeftPanelMode::Search => "FIND",
            LeftPanelMode::Review => "REVIEW",
            LeftPanelMode::Changes => "CHANGES",
            LeftPanelMode::TurnReview => "TURN REVIEW",
        },
        Focus::SidePanel => "CHAT",
        Focus::Terminal => "TERM",
    };

    let model = app.chat_state.effective_model().to_string();
    let effort = app.chat_state.effective_effort();
    let estimate_ctx = app.bootstrap_estimate_context();
    let pressure = app.chat_state.context_pressure(&estimate_ctx);
    let approx = if pressure.is_approximate() { "~" } else { "" };
    let ctx_size = if pressure.tokens >= 1000 {
        format!("{}{}K", approx, pressure.tokens / 1000)
    } else {
        format!("{}{}", approx, pressure.tokens)
    };
    let turn_cost = app.chat_state.active_conversation().last_turn_cost_usd;
    let cost_suffix = if turn_cost > 0.0 {
        format!(" ${turn_cost:.4}")
    } else {
        String::new()
    };
    let model_info = format!(
        "{}|{} ctx:{}{}{}",
        model,
        effort,
        ctx_size,
        cost_suffix,
        if app.remote.client_connected {
            " │ remote"
        } else {
            ""
        }
    );

    let current_buffer = if app.focus == Focus::Editor {
        app.buffers.get(app.active_buffer)
    } else {
        None
    };

    let transient_msg = app.status_message.as_ref().and_then(|(msg, when)| {
        if when.elapsed().as_secs() < theme::STATUS_MESSAGE_DURATION_SECS {
            Some(msg.as_str())
        } else {
            None
        }
    });

    let context_info = if let Some(msg) = transient_msg {
        msg.to_string()
    } else if let Some(href) = app.preview_hover_href.as_deref() {
        preview_hover_status(href)
    } else {
        match app.focus {
            Focus::FileTree => match app.left_panel {
                LeftPanelMode::FileTree => match &app.move_state {
                    Some(MoveState::SelectingSource) => {
                        "MOVE  Navigate and Enter to select source file  Esc: cancel".to_string()
                    }
                    Some(MoveState::SelectingDest(src)) => {
                        let name = src.file_name().and_then(|n| n.to_str()).unwrap_or("?");
                        format!(
                            "MOVE {}  Navigate and Enter to select destination folder  Esc: cancel",
                            name
                        )
                    }
                    Some(MoveState::Confirming(src, dest)) => {
                        let s = src.file_name().and_then(|n| n.to_str()).unwrap_or("?");
                        let d = dest.file_name().and_then(|n| n.to_str()).unwrap_or("?");
                        format!("Move {} → {}? (y/N)  any other key: cancel", s, d)
                    }
                    None => {
                        "n: new file  N: new folder  r: rename  d: delete  m: move  Enter: open  F7: search"
                            .to_string()
                    }
                },
                LeftPanelMode::Review => {
                    let (n, filter, confirming) = app
                        .batch_review
                        .as_ref()
                        .map(|br| (br.proposals.len(), br.filter_source.clone(), br.confirm_discard))
                        .unwrap_or((0, None, false));
                    let filter_hint = match filter {
                        Some(s) => format!("  filter: {}", s),
                        None => String::new(),
                    };
                    if confirming {
                        format!("Discard all {n} files? (y/N)  any other key: keep reviewing")
                    } else {
                        format!(
                            "REVIEW ({} files){}  f: apply all  Esc: discard  ↑↓: navigate  Alt+o/i: filter",
                            n, filter_hint
                        )
                    }
                }
                LeftPanelMode::Search => {
                    let tab_hint = match app.search_panel.mode {
                        crate::panels::search::SearchMode::Content => "Tab: file names",
                        crate::panels::search::SearchMode::FileName => "Tab: contents",
                    };
                    if app.search_panel.editing {
                        format!("Type to search  ↓/Enter: results  {}  Esc: clear/back", tab_hint)
                    } else {
                        let count = app.search_panel.results.len();
                        format!(
                            "{} results  Enter: open  ↑: input  Esc: input  {}",
                            count, tab_hint
                        )
                    }
                }
                LeftPanelMode::Changes => {
                    let n = app
                        .changes_state
                        .as_ref()
                        .map(|cs| cs.entries.len())
                        .unwrap_or(0);
                    format!(
                        "{} changed (U=unmerged)  ↑↓ navigate  Enter edit  F8/F9 conflict  R refresh  Esc back",
                        n
                    )
                }
                LeftPanelMode::TurnReview => super::turn_review::status_hint(app),
            },
            Focus::SidePanel => {
                let conv_count = app.chat_state.conversations.len();
                let conv_idx = app.chat_state.active_conv + 1;
                format!(
                    "Chat {}/{}  F2: rename  Ctrl+T: new  /help: commands",
                    conv_idx, conv_count
                )
            }
            Focus::Terminal => "Terminal (M4)".to_string(),
            Focus::Editor => {
                if let Some(buf) = current_buffer {
                    if !buf.conflict_regions.is_empty() {
                        format!(
                            "CONFLICT {}/{}  F8/F9 jump  save when clean to stage",
                            buf.conflict_index + 1,
                            buf.conflict_regions.len()
                        )
                    } else if buf.git_unmerged {
                        "Unmerged file — resolve markers and save to stage".to_string()
                    } else {
                        editor_status_key_hints(app, buf)
                    }
                } else {
                    "Alt+Z: wrap  F5: reformat  F6: format level".to_string()
                }
            }
        }
    };

    let buffer_label = current_buffer
        .and_then(|_| active_buffer_label(app))
        .unwrap_or_default();
    let status = StatusBar {
        buffer: current_buffer,
        buffer_label: &buffer_label,
        theme: &app.theme,
        focus_label,
        model_info: &model_info,
        context_info: &context_info,
    };
    status.render(area, frame.buffer_mut());
}

pub(super) fn render_panel_header(
    frame: &mut Frame,
    area: Rect,
    title: &str,
    focused: bool,
    show_cycle_arrow: bool,
) -> (Rect, Rect) {
    render_panel_header_styled(frame, area, title, focused, show_cycle_arrow, None)
}

/// Like `render_panel_header` but allows callers to override the header
/// `(bg, fg)`. Used by the editor when showing a read-only diff-view buffer
/// — the orange header signals that the tab is non-editable.
pub(super) fn render_panel_header_styled(
    frame: &mut Frame,
    area: Rect,
    title: &str,
    focused: bool,
    show_cycle_arrow: bool,
    color_override: Option<(Color, Color)>,
) -> (Rect, Rect) {
    if area.height < 2 {
        return (Rect::default(), area);
    }

    let header_area = Rect {
        x: area.x,
        y: area.y,
        width: area.width,
        height: 1,
    };
    let content_area = Rect {
        x: area.x,
        y: area.y + 1,
        width: area.width,
        height: area.height - 1,
    };

    let (bg, fg) = color_override.unwrap_or({
        if focused {
            (theme::FOCUSED_SELECTION_BG, theme::PANEL_HEADER_FOCUSED_FG)
        } else {
            (theme::CODE_BLOCK_BG, theme::PANEL_HEADER_UNFOCUSED_FG)
        }
    });
    let style = Style::default().fg(fg).bg(bg);

    let buf = frame.buffer_mut();
    for col in 0..header_area.width {
        let cx = header_area.x + col;
        if cx < buf.area().right() && header_area.y < buf.area().bottom() {
            buf[(cx, header_area.y)].set_char(' ').set_style(style);
        }
    }

    let padded = format!(" {}", title);
    for (i, ch) in padded.chars().enumerate() {
        let cx = header_area.x + i as u16;
        if cx < header_area.x + header_area.width && cx < buf.area().right() {
            buf[(cx, header_area.y)].set_char(ch).set_style(style);
        }
    }

    if show_cycle_arrow && header_area.width >= 4 {
        let arrow_x = header_area.x + header_area.width - 2;
        if arrow_x < buf.area().right() && header_area.y < buf.area().bottom() {
            let arrow_style = Style::default()
                .fg(if focused {
                    theme::PANEL_HEADER_FOCUSED_FG
                } else {
                    theme::PANEL_HEADER_UNFOCUSED_FG
                })
                .bg(bg);
            buf[(arrow_x, header_area.y)]
                .set_char('▸')
                .set_style(arrow_style);
        }
    }

    (header_area, content_area)
}

fn terminal_tab_label(i: usize) -> String {
    format!(" Term {} ", i + 1)
}

/// Columns of each terminal tab label in the strip drawn on `area`'s top row
/// when more than one tab exists: `(index, start, end)`, `end` exclusive and
/// holding the `│` separator. Labels past the right edge are clipped, not
/// dropped, so the last span may extend beyond `area`.
fn terminal_tab_spans(area: Rect, tab_count: usize) -> Vec<(usize, u16, u16)> {
    let mut x = area.x + 1;
    (0..tab_count)
        .map(|i| {
            let start = x;
            let end = start.saturating_add(terminal_tab_label(i).chars().count() as u16);
            x = end.saturating_add(1);
            (i, start, end)
        })
        .collect()
}

/// The terminal tab whose label sits under `(col, row)`, if the tab strip is
/// shown (more than one tab) and the point is on a label.
pub(super) fn terminal_tab_at(area: Rect, tab_count: usize, col: u16, row: u16) -> Option<usize> {
    if tab_count < 2 || row != area.y || col >= area.x + area.width {
        return None;
    }
    terminal_tab_spans(area, tab_count)
        .into_iter()
        .find(|&(_, start, end)| col >= start && col < end)
        .map(|(i, _, _)| i)
}

pub(super) fn render_terminal(app: &mut App, frame: &mut Frame, area: Rect) {
    if area.height < 2 {
        return;
    }

    let needs_spawn = app
        .terminal_manager
        .active_instance()
        .is_none_or(|i| !i.spawned);
    if needs_spawn {
        app.spawn_active_terminal();
    }

    let focused = app.focus == Focus::Terminal;
    let tab_count = app.terminal_manager.tab_count();
    let active_idx = app.terminal_manager.active_tab_index();

    if tab_count > 1 {
        let buf = frame.buffer_mut();
        let border_fg = if focused {
            theme::FOCUS_BORDER
        } else {
            theme::BORDER_DIM
        };
        let border_style = Style::default().fg(border_fg);
        let active_style = Style::default()
            .fg(theme::NUMERIC_ORANGE)
            .add_modifier(ratatui::style::Modifier::BOLD);

        for col in 0..area.width {
            let cx = area.x + col;
            if cx < buf.area().right() && area.y < buf.area().bottom() {
                buf[(cx, area.y)].set_char('─').set_style(border_style);
            }
        }

        for (i, start, end) in terminal_tab_spans(area, tab_count) {
            let style = if i == active_idx {
                active_style
            } else {
                border_style
            };
            let mut x = start;
            for ch in terminal_tab_label(i).chars() {
                if x < area.x + area.width && x < buf.area().right() && area.y < buf.area().bottom()
                {
                    buf[(x, area.y)].set_char(ch).set_style(style);
                }
                x += 1;
            }
            if end < area.x + area.width && end < buf.area().right() {
                buf[(end, area.y)].set_char('│').set_style(border_style);
            }
        }
    }

    let content_rows = area.height.saturating_sub(1);
    let selection = app.terminal_selection.clone();
    if let Some(inst) = app.terminal_manager.active_instance_mut() {
        // The last column is the history scrollbar's, not the shell's.
        let screen_cols = area.width.saturating_sub(crate::panels::terminal::SCROLLBAR_COLS);
        inst.resize(content_rows, screen_cols);
        let history = crate::panels::terminal::history_rows(inst.screen_mut());
        let screen = inst.screen();
        let content_area = Rect {
            x: area.x,
            y: area.y + 1,
            width: screen_cols,
            height: content_rows,
        };
        if tab_count > 1 {
            crate::panels::terminal::render_terminal_screen(
                screen,
                content_area,
                frame.buffer_mut(),
                focused,
                &selection,
            );
        } else {
            // The title line spans the whole width; the bar overwrites the
            // blank column the narrower screen leaves below it.
            crate::panels::terminal::render_terminal_with_border(
                screen,
                area,
                frame.buffer_mut(),
                focused,
                &selection,
            );
        }
        let bar = Rect { width: area.width, ..content_area };
        crate::panels::terminal::render_history_scrollbar(
            bar,
            frame.buffer_mut(),
            history,
            screen.scrollback(),
        );
    }
}

pub(super) fn markdown_preview_inner(area: Rect, mode: MarkdownPreviewMode) -> Rect {
    use ratatui::widgets::{Block, Borders};
    let borders = if mode == MarkdownPreviewMode::PreviewOnly {
        Borders::TOP
    } else {
        Borders::LEFT
    };
    Block::default().borders(borders).inner(area)
}

pub(super) fn render_markdown_preview(app: &mut App, frame: &mut Frame, area: Rect) {
    use crate::panels::chat_markdown;
    use ratatui::widgets::{Block, Borders};

    let mode = app.preview_mode();
    let borders = if mode == MarkdownPreviewMode::PreviewOnly {
        Borders::TOP
    } else {
        Borders::LEFT
    };

    let block = Block::default()
        .borders(borders)
        .border_style(Style::default().fg(theme::BORDER_DIM));
    let inner = markdown_preview_inner(area, mode);

    let (layout, editor_top) = match app.buffers.get(app.active_buffer) {
        Some(buf) => (
            buffer_preview(
                buf,
                &buf.preview_folds,
                preview_content_width(inner),
                app.theme.default_style(),
                &app.pictures,
            ),
            editor_top_source_line(buf, app.layout.editor_area),
        ),
        None => {
            frame.render_widget(block, area);
            app.preview_lines.clear();
            app.preview_headings.clear();
            return;
        }
    };
    let PreviewLayout {
        mut lines,
        source_map,
        headings,
        pages,
        waiting,
    } = layout;
    let marker_style = Style::default().fg(theme::TOOL_DIM);
    for h in headings.iter().filter(|h| h.collapsed) {
        if let Some(line) = lines.get_mut(h.end - 1) {
            line.segments.push(chat_markdown::StyledSegment::new(
                format!("  ▸ {} lines", h.body_lines),
                marker_style,
            ));
        }
    }
    // A diff tab's preview renders the spliced old + new text: tint and mark
    // the rows its changed lines became, as the source pane does.
    let row_kinds = app
        .buffers
        .get(app.active_buffer)
        .and_then(|buf| buf.diff_view.as_ref())
        .map(|dv| preview_diff_kinds(&dv.kinds, &source_map, lines.len()))
        .unwrap_or_default();
    let diff_rows: Vec<usize> = row_kinds
        .iter()
        .enumerate()
        .filter(|(_, k)| k.is_some())
        .map(|(row, _)| row)
        .collect();
    app.preview_lines = lines;
    app.preview_headings = headings;
    app.preview_viewport_lines = inner.height.max(1) as usize;
    app.preview_line_count = app.preview_lines.len();
    // Selection positions index this layout only: another buffer, width or
    // fold state would point them at different text.
    let layout_key = (app.active_buffer, preview_content_width(inner), app.preview_lines.len());
    if app.preview_selection.as_ref().is_some_and(|s| s.layout != layout_key) {
        app.preview_selection = None;
    }
    if let Some(line) = app
        .buffers
        .get_mut(app.active_buffer)
        .and_then(|buf| buf.preview_top_request.take())
    {
        app.set_preview_scroll(preview_row_of_source_line(&source_map, line));
    }
    sync_preview_to_editor(app, editor_top, &source_map);
    keep_page_in_view(app, &pages);
    if !waiting {
        clamp_preview_scroll(app, app.preview_lines.len());
    }

    let scrollbar_col = inner.width.saturating_sub(1);
    let text_area = Rect {
        width: scrollbar_col.saturating_sub(1),
        ..inner
    };
    let hover = app.preview_hover_href.clone();
    // A document still being read has nothing to scroll yet: it keeps the
    // place it was left at.
    let scroll = if waiting { 0 } else { app.preview_scroll() };
    let title = preview_title(app, scroll, &pages);
    frame.render_widget(block.title(format!(" {title} ")), area);
    chat_markdown::render_lines_to_buffer(
        &app.preview_lines,
        text_area,
        frame.buffer_mut(),
        scroll,
        app.theme.default_style(),
        hover.as_deref(),
    );
    paint_preview_diff(
        &row_kinds,
        text_area,
        frame.buffer_mut(),
        scroll,
        app.theme.default_style().bg.unwrap_or(Color::Reset),
    );
    if let Some(selection) = &app.preview_selection {
        chat_markdown::paint_preview_selection(
            &app.preview_lines,
            selection,
            text_area,
            frame.buffer_mut(),
            scroll,
        );
    }
    crate::widgets::scrollbar::render_scrollbar_with_diff_markers(
        inner,
        frame.buffer_mut(),
        app.preview_line_count,
        app.preview_viewport_lines,
        scroll,
        &diff_rows,
    );

    if app.find_bar_active && super::editing::preview_owns_find(app) {
        let matches = chat_markdown::preview_find_matches(&app.preview_lines, &app.find_input.text);
        chat_markdown::paint_preview_matches(
            &app.preview_lines,
            &matches,
            app.preview_find_current,
            text_area,
            frame.buffer_mut(),
            scroll,
        );
        // Preview-only has no source pane to host the bar: it takes the
        // top border row, so the preview's geometry (and hit-testing) stays put.
        app.render_find_bar(frame, Rect { height: 1, ..area });
    }

    // Last: every highlight above recolours cells, and a picture cell's
    // foreground says which picture it shows. One column wider than the text,
    // whose last column is never drawn.
    let picture_area = Rect {
        width: scrollbar_col,
        ..inner
    };
    chat_markdown::paint_pictures(
        &app.preview_lines,
        picture_area,
        frame.buffer_mut(),
        scroll,
        &app.pictures,
    );
}

/// The rows of a PDF's pages follow the width of the tab: when that changes,
/// stay at the part of the page that was at the top of the view. `pages` are
/// the rows the pages start at now.
fn keep_page_in_view(app: &mut App, pages: &[usize]) {
    let path = app.buffers.get(app.active_buffer).and_then(|buf| buf.path.clone());
    let Some(path) = path.filter(|_| !pages.is_empty()) else {
        return;
    };
    let rows: Vec<usize> = pages.iter().copied().chain([app.preview_line_count]).collect();
    let before = app.preview_pages.replace((path.clone(), rows.clone()));
    let Some((_, old)) = before.filter(|(old_path, old)| {
        *old_path == path && old.len() == rows.len() && *old != rows
    }) else {
        return;
    };
    let top = app.preview_scroll();
    let page = old.partition_point(|&start| start <= top).clamp(1, pages.len()) - 1;
    let height = |rows: &[usize]| (rows[page + 1] - rows[page]).max(1) as f64;
    let into = (top - old[page]) as f64 / height(&old);
    app.set_preview_scroll(rows[page] + (into * height(&rows)).round() as usize);
}

/// The preview's title. `pages` are the rows a PDF's pages start at.
fn preview_title(app: &App, scroll: usize, pages: &[usize]) -> String {
    use crate::editor::markdown::PreviewFormat;

    let format = super::editing::current_preview_format(app).unwrap_or(PreviewFormat::Markdown);
    match format {
        PreviewFormat::Markdown | PreviewFormat::Latex => app.preview_mode().title_label(format),
        PreviewFormat::Image => "Image · o: open in your image app".to_string(),
        PreviewFormat::Pdf => {
            // The page at the middle of the view.
            let shown = (app.preview_line_count - scroll.min(app.preview_line_count))
                .min(app.preview_viewport_lines);
            let middle = scroll + shown / 2;
            let page = pages.partition_point(|&start| start <= middle);
            let place = match pages.len() {
                0 => String::new(),
                all => format!(" · page {}/{all}", page.max(1)),
            };
            format!("PDF{place} · o: open in your PDF app")
        }
    }
}

/// Text width of the preview for an inner rect (one column of padding on each
/// side, the right one shared with the scrollbar).
pub(super) fn preview_content_width(inner: Rect) -> usize {
    inner.width.saturating_sub(2).max(1) as usize
}

/// Rendered preview with the buffer's collapsed sections removed.
pub(crate) struct PreviewLayout {
    pub lines: Vec<crate::panels::chat_markdown::ChatLine>,
    /// Original source line → first rendered line; a line inside a collapsed
    /// section maps to its heading.
    pub source_map: Vec<usize>,
    /// Foldable headings on screen, top to bottom.
    pub headings: Vec<RenderedHeading>,
    /// The row each page of a PDF starts at.
    pub pages: Vec<usize>,
    /// A document whose file is still being read: `lines` say so, and nothing
    /// else yet.
    pub waiting: bool,
}

impl PreviewLayout {
    /// A document's rows: it has no source lines and no headings.
    fn document(lines: Vec<crate::panels::chat_markdown::ChatLine>) -> Self {
        Self {
            lines,
            source_map: Vec::new(),
            headings: Vec::new(),
            pages: Vec::new(),
            waiting: false,
        }
    }
}

/// What the preview pane shows for `buf`, at most `width` columns wide: a
/// document tab's file, or the buffer's text laid out.
pub(super) fn buffer_preview(
    buf: &crate::editor::buffer::Buffer,
    folds: &std::collections::HashSet<HeadingKey>,
    width: usize,
    style: Style,
    pictures: &crate::pictures::Pictures,
) -> PreviewLayout {
    use crate::editor::buffer::Document;
    match (&buf.document, &buf.path) {
        (Some(Document::Image), Some(path)) => {
            return layout_image(path, width, style, pictures);
        }
        (Some(Document::Pdf { pages }), Some(path)) => {
            return layout_pdf(path, pages.as_ref(), width, style, pictures);
        }
        _ => {}
    }
    let source = buf.preview_source(pictures.on());
    if !pictures.on() {
        return layout_preview(&source, folds, width, style);
    }
    let rich = crate::panels::chat_markdown::Rich {
        pictures,
        base: buf.path.as_deref().and_then(std::path::Path::parent),
        latex: buf.preview_format() == Some(crate::editor::markdown::PreviewFormat::Latex),
        macros: &source.macros,
        graphics: &source.graphics,
        image_rows: PREVIEW_IMAGE_ROWS,
        waiting: std::cell::Cell::new(false),
    };
    layout_preview_with(&source, folds, width, style, Some(&rich))
}

/// The most rows an image takes in a document's preview.
const PREVIEW_IMAGE_ROWS: u16 = 24;

/// An image file, as large as it is or as `width` allows.
fn layout_image(
    path: &std::path::Path,
    width: usize,
    style: Style,
    pictures: &crate::pictures::Pictures,
) -> PreviewLayout {
    use crate::panels::chat_markdown::{ChatLine, picture_lines};
    use crate::pictures::{Key, Lookup, kitty};

    let shown = path.to_string_lossy().into_owned();
    let key = Key::File {
        target: shown.clone(),
        base: path.parent().map(std::path::Path::to_path_buf),
        latex: false,
        max: (width.min(usize::from(kitty::MAX_CELLS)) as u16, kitty::MAX_CELLS),
    };
    let dim = style.fg(theme::TEXT_DIM);
    match pictures.get(&key) {
        Lookup::Ready(placed) => PreviewLayout::document(picture_lines(placed, 0, shown, None)),
        Lookup::Waiting => PreviewLayout {
            waiting: true,
            ..PreviewLayout::document(vec![ChatLine::single("Loading…", dim)])
        },
        Lookup::Failed(why) => PreviewLayout::document(vec![ChatLine::single(
            format!("Cannot show this image: {why}"),
            dim,
        )]),
    }
}

/// A PDF file: its pages below one another, `width` columns wide.
fn layout_pdf(
    path: &std::path::Path,
    pages: Option<&Result<Vec<(f32, f32)>, String>>,
    width: usize,
    style: Style,
    pictures: &crate::pictures::Pictures,
) -> PreviewLayout {
    use crate::panels::chat_markdown::ChatLine;
    use crate::pictures::Key;

    let dim = style.fg(theme::TEXT_DIM);
    let pages = match pages {
        Some(Ok(pages)) => pages,
        Some(Err(why)) => {
            let why = format!("Cannot show this PDF: {why}");
            return PreviewLayout::document(vec![ChatLine::single(why, dim)]);
        }
        None => {
            return PreviewLayout {
                waiting: true,
                ..PreviewLayout::document(vec![ChatLine::single("Reading…", dim)])
            };
        }
    };
    let mut lines: Vec<ChatLine> = Vec::new();
    let mut starts = Vec::with_capacity(pages.len());
    for (page, &size) in (1u32..).zip(pages) {
        starts.push(lines.len());
        lines.push(ChatLine::single(format!("── {page} / {} ──", pages.len()), dim));
        let (cols, rows) = page_cells(size, width, pictures.cell_px());
        let key = Key::Page {
            path: path.to_path_buf(),
            page,
            cols,
        };
        let failure = pictures.failure(&key);
        if let Some(why) = &failure {
            let why = format!("Cannot show this page: {why}");
            lines.push(ChatLine::single(why, dim));
        }
        // A page that failed keeps its room: what is below stays in place.
        let placed = failure.is_none().then(|| pictures.reserve(key, cols, rows));
        let taken = usize::from(failure.is_some());
        lines.extend((0..rows).skip(taken).map(|row| ChatLine::page_row(placed, row)));
        lines.push(ChatLine::single(String::new(), style));
    }
    PreviewLayout {
        pages: starts,
        ..PreviewLayout::document(lines)
    }
}

/// The columns and rows of a PDF page of `size` points shown `width` columns
/// wide, or narrower where it would be too tall for one picture.
fn page_cells(size: (f32, f32), width: usize, cell_px: (u16, u16)) -> (u16, u16) {
    use crate::pictures::kitty::MAX_CELLS;

    let shape = f64::from(size.1) / f64::from(size.0);
    let cell_shape = f64::from(cell_px.0) / f64::from(cell_px.1);
    let rows = |cols: u16| (f64::from(cols) * cell_shape * shape).round().max(1.0);
    let most = f64::from(MAX_CELLS);
    let mut cols = width.clamp(1, usize::from(MAX_CELLS)) as u16;
    if rows(cols) > most {
        cols = (most / (cell_shape * shape)).floor().max(1.0) as u16;
    }
    (cols, rows(cols).min(most) as u16)
}

pub(crate) fn layout_preview(
    source:&crate::editor::markdown::PreviewSource,
    folds: &std::collections::HashSet<HeadingKey>,
    width: usize,
    base_style: Style,
) -> PreviewLayout {
    layout_preview_with(source, folds, width, base_style, None)
}

/// [`layout_preview`], with pictures where `rich` has them.
fn layout_preview_with(
    source: &crate::editor::markdown::PreviewSource,
    folds: &std::collections::HashSet<HeadingKey>,
    width: usize,
    base_style: Style,
    rich: Option<&crate::panels::chat_markdown::Rich>,
) -> PreviewLayout {
    let folded = crate::editor::preview_fold::fold_source(&source.text, folds);
    let (lines, map) = crate::panels::chat_markdown::format_chat_markdown_mapped_with(
        &folded.text,
        width,
        base_style,
        rich,
    );
    let at = |k: usize| map.get(k).copied().unwrap_or(lines.len());
    // Markdown line → rendered row; a converted source (LaTeX) goes through
    // its own buffer line → markdown line map first, so `source_map` is
    // always indexed by buffer line.
    let md_row = |m: usize| folded.line_map.get(m).map_or(lines.len(), |&k| at(k));
    let source_map = match &source.line_map {
        None => (0..folded.line_map.len()).map(md_row).collect(),
        Some(buffer_to_md) => buffer_to_md.iter().map(|&m| md_row(m)).collect(),
    };
    let headings = folded
        .headings
        .iter()
        .filter(|h| folded.is_visible(h))
        .map(|h| {
            let k = folded.line_map[h.line];
            let start = at(k);
            let collapsed = folds.contains(&h.key) && h.body_lines() > 0;
            RenderedHeading {
                key: h.key.clone(),
                start,
                end: at(k + 1).max(start + 1),
                collapsed,
                body_lines: h.body_lines(),
            }
        })
        .collect();
    PreviewLayout {
        lines,
        source_map,
        headings,
        pages: Vec::new(),
        waiting: false,
    }
}

/// Logical source line at the top of the editor viewport.
///
/// `scroll.top_line` is a *visual* row index while word wrap is on, so it has
/// to go through the wrap layout before it can index the preview's
/// source-line map.
pub(super) fn editor_top_source_line(
    buf: &crate::editor::buffer::Buffer,
    editor_area: Rect,
) -> Option<usize> {
    if editor_area.is_empty() {
        // Preview-only: no source pane on screen to follow.
        return None;
    }
    let top = buf.scroll.top_line;
    if !buf.word_wrap {
        // Collapsed folds shorten the row space the same way wrapping lengthens
        // it, so the row still has to be resolved back to a file line.
        return Some(buf.hidden_lines().line_at_row(top));
    }
    let (_, content_width) = super::editing::editor_viewport(buf.line_count(), editor_area);
    if content_width == 0 {
        return Some(top);
    }
    Some(
        buf.wrap_layout(content_width)
            .segment_at(top)
            .map(|seg| seg.logical_line)
            .unwrap_or(top),
    )
}

/// Scroll the preview to wherever the editor's top visible line is rendered.
///
/// Split view only (`editor_top` is `None` in preview-only mode). The sync
/// fires when the editor's top line *changes*, so an explicit preview scroll —
/// the scrollbar — still sticks until the source moves again. This is also why
/// the wheel no longer sub-routes to the preview by pointer position: the
/// pointer is routinely stale under psmux, which made the wheel stick to
/// whichever half it happened to rest over.
fn sync_preview_to_editor(app: &mut App, editor_top: Option<usize>, source_map: &[usize]) {
    let Some(top) = editor_top else {
        app.preview_synced_top = None;
        return;
    };
    let anchor = (app.active_buffer, top);
    if app.preview_synced_top == Some(anchor) {
        return;
    }
    app.preview_synced_top = Some(anchor);
    app.set_preview_scroll(preview_row_of_source_line(source_map, top));
}

/// Diff kind of every preview row of a diff tab (`None` = unchanged), one
/// entry per row of `total_rows`.
///
/// A changed line owns the rows from its own map entry up to the next distinct
/// one, so a wrapped line covers every row it takes. Rows several source lines
/// share — a dropped fence and the line after it, a collapsed section's
/// heading and the lines hidden under it — take the last changed line's kind.
pub(super) fn preview_diff_kinds(
    kinds: &[crate::editor::diff::DiffKind],
    source_map: &[usize],
    total_rows: usize,
) -> Vec<Option<crate::editor::diff::DiffKind>> {
    use crate::editor::diff::DiffKind;
    let mut rows = vec![None; total_rows];
    for (line, &kind) in kinds.iter().enumerate() {
        if kind == DiffKind::Context {
            continue;
        }
        let Some(&start) = source_map.get(line) else {
            continue;
        };
        // The map never decreases, so the next block starts at the first
        // entry past `start`.
        let next = source_map.partition_point(|&r| r <= start);
        let end = source_map
            .get(next)
            .copied()
            .unwrap_or(total_rows)
            .max(start + 1)
            .min(total_rows);
        for row in rows.iter_mut().take(end).skip(start) {
            *row = Some(kind);
        }
    }
    rows
}

/// Tint the added / removed rows of a diff tab's preview with the source
/// pane's colours and put `+` / `-` in the padding column
/// [`chat_markdown::render_lines_to_buffer`] leaves at `area.x`.
///
/// Only cells still on the cleared background (`clear_bg`) are tinted, so a
/// hovered link or an inline code span keeps its own. Runs before the
/// selection and find highlights, which paint over it.
///
/// [`chat_markdown::render_lines_to_buffer`]: crate::panels::chat_markdown::render_lines_to_buffer
fn paint_preview_diff(
    row_kinds: &[Option<crate::editor::diff::DiffKind>],
    area: Rect,
    buf: &mut ratatui::buffer::Buffer,
    scroll: usize,
    clear_bg: Color,
) {
    use crate::editor::diff::DiffKind;
    use crate::editor::view::{DIFF_ADD_BG, DIFF_ADD_GUTTER_FG, DIFF_REM_BG, DIFF_REM_GUTTER_FG};
    let area = area.intersection(buf.area);
    for y in area.y..area.bottom() {
        let row = scroll + (y - area.y) as usize;
        let (bg, sign, sign_fg) = match row_kinds.get(row).copied().flatten() {
            Some(DiffKind::Added) => (DIFF_ADD_BG, '+', DIFF_ADD_GUTTER_FG),
            Some(DiffKind::Removed) => (DIFF_REM_BG, '-', DIFF_REM_GUTTER_FG),
            _ => continue,
        };
        for x in area.x..area.right() {
            let cell = &mut buf[(x, y)];
            if cell.bg == clear_bg {
                cell.set_bg(bg);
            }
        }
        if !area.is_empty() {
            buf[(area.x, y)].set_char(sign).set_fg(sign_fg);
        }
    }
}

/// Rendered preview line where source line `line` starts. A line past the end
/// of the map (the rope's empty last line) maps like the map's last line.
pub(super) fn preview_row_of_source_line(source_map: &[usize], line: usize) -> usize {
    match source_map.len().checked_sub(1) {
        Some(last) => source_map[line.min(last)],
        None => 0,
    }
}

/// Source line whose rendering is on preview line `row`: the first line of
/// the block drawn there.
///
/// Several source lines share one map entry when some of them draw nothing of
/// their own (a table separator, the body of a collapsed section, a dropped
/// fence before its code), so the *first* of them is the one the reader is
/// looking at — for a collapsed section that is its heading, not a line hidden
/// under it.
pub(super) fn source_line_at_preview_row(source_map: &[usize], row: usize) -> usize {
    let drawn_at_or_above = source_map.partition_point(|&r| r <= row);
    let Some(last) = drawn_at_or_above.checked_sub(1) else {
        return 0;
    };
    let start = source_map[last];
    source_map.partition_point(|&r| r < start)
}

pub(super) fn clamp_preview_scroll(app: &mut App, line_count: usize) {
    let max = line_count.saturating_sub(app.preview_viewport_lines);
    if app.preview_scroll() > max {
        app.set_preview_scroll(max);
    }
}

pub(super) fn render_side_panel(app: &mut App, frame: &mut Frame, area: Rect) {
    match app.side_panel {
        SidePanelMode::AgentChat => {
            app.chat_state.render(
                area,
                frame.buffer_mut(),
                app.focus == Focus::SidePanel,
                &app.theme,
                &app.pictures,
            );
        }
        SidePanelMode::GitPanel => {
            app.git_panel.render(
                area,
                frame.buffer_mut(),
                app.focus == Focus::SidePanel,
                &app.theme,
            );
        }
        SidePanelMode::MemoryPanel => {
            app.memory_panel
                .render(area, frame.buffer_mut(), app.focus == Focus::SidePanel);
        }
        SidePanelMode::HistoryPanel => {
            app.history_panel
                .render(area, frame.buffer_mut(), app.focus == Focus::SidePanel);
        }
        SidePanelMode::CodeGraph => {
            let base = app.theme.default_style();
            app.code_graph_panel.render(area, frame.buffer_mut(), base);
        }
        SidePanelMode::SwarmDashboard => {
            app.swarm_dashboard
                .render(area, frame.buffer_mut(), app.focus == Focus::SidePanel);
        }
        SidePanelMode::Queue => {
            let view = super::queue_run::view(app);
            let focused = app.focus == Focus::SidePanel;
            app.queue_panel
                .render(area, frame.buffer_mut(), focused, &view);
        }
    }
}

pub(super) fn update_cursor_position(_app: &App, _frame: &mut Frame, _editor_area: Rect) {
    // Editor caret is drawn in-buffer by `EditorView::render_cursor` (styled cell).
    // Do not call `frame.set_cursor_position` here — it duplicates the caret and uses
    // logical line/col, which is wrong when word wrap maps to visual rows.
}

pub(super) fn render_quit_confirm(app: &App, frame: &mut Frame, area: Rect) {
    let unsaved: Vec<String> = app
        .buffers
        .iter()
        .zip(buffer_labels(app))
        .filter(|(b, _)| b.modified)
        .map(|(_, label)| label)
        .collect();

    let streaming: Vec<String> = app
        .chat_state
        .conversations
        .iter()
        .filter(|c| c.is_streaming || c.has_running_background_agents())
        .map(|c| c.title.clone())
        .collect();

    let pending_review = app
        .diff_review
        .as_ref()
        .map(|r| r.proposal.file_path.display().to_string());

    let mut lines: Vec<String> = Vec::new();
    lines.push(String::new());
    lines.push("  Quit gaviero?".to_string());
    lines.push(String::new());
    if let Some(ref path) = pending_review {
        lines.push("  Pending diff review:".to_string());
        lines.push(format!("    • {}", path));
        lines.push(String::new());
    }
    let pending_batch = app.batch_review.as_ref().map(|br| br.proposals.len());
    if let Some(n) = pending_batch {
        lines.push(format!("  Pending review: {n} file(s) not written yet"));
        lines.push(String::new());
    }
    if !unsaved.is_empty() {
        lines.push("  Unsaved files:".to_string());
        for name in &unsaved {
            lines.push(format!("    • {} [+]", name));
        }
        lines.push(String::new());
    }
    if !streaming.is_empty() {
        lines.push("  Active agents (streaming):".to_string());
        for name in &streaming {
            lines.push(format!("    • {}", name));
        }
        lines.push(String::new());
    }
    if app.swarm_dashboard.running {
        lines.push("  A swarm script is running. Quitting stops it:".to_string());
        for id in super::swarm_run::running_agent_ids(app) {
            lines.push(format!("    • {}", id));
        }
        lines.push(String::new());
    }
    if pending_review.is_some() {
        lines.push(
            "  [a] Accept & quit   [r] Reject & quit   [y] Quit anyway   [n / Esc] Cancel"
                .to_string(),
        );
    } else if pending_batch.is_some() {
        lines.push(
            "  [a] Apply all & quit   [r] Discard & quit   [y] Quit anyway   [n / Esc] Cancel"
                .to_string(),
        );
    } else {
        lines.push("  [y] Quit anyway   [n / Esc] Cancel".to_string());
    }
    lines.push(String::new());

    let dialog_w: u16 = lines
        .iter()
        .map(|l| l.chars().count() as u16)
        .max()
        .unwrap_or(40)
        .max(40)
        + 2;
    let dialog_h = lines.len() as u16;

    if area.width < dialog_w + 4 || area.height < dialog_h + 2 {
        return;
    }

    let x = area.x + (area.width.saturating_sub(dialog_w)) / 2;
    let y = area.y + (area.height.saturating_sub(dialog_h)) / 2;

    let bg_style = Style::default().fg(theme::TEXT_BRIGHT).bg(theme::INPUT_BG);
    let title_style = Style::default()
        .fg(theme::FOCUS_BORDER)
        .bg(theme::INPUT_BG)
        .add_modifier(Modifier::BOLD);
    let hint_style = Style::default().fg(theme::TEXT_DIM).bg(theme::INPUT_BG);

    for row in 0..dialog_h {
        for col in 0..dialog_w {
            let cx = x + col;
            let cy = y + row;
            if cx < frame.area().right() && cy < frame.area().bottom() {
                frame.buffer_mut()[(cx, cy)]
                    .set_char(' ')
                    .set_style(bg_style);
            }
        }
    }

    for col in 0..dialog_w {
        let cx = x + col;
        if cx < frame.area().right() {
            let ch = if col == 0 {
                '┌'
            } else if col == dialog_w - 1 {
                '┐'
            } else {
                '─'
            };
            if y < frame.area().bottom() {
                frame.buffer_mut()[(cx, y)]
                    .set_char(ch)
                    .set_style(title_style);
            }
            let bottom_y = y + dialog_h - 1;
            let ch = if col == 0 {
                '└'
            } else if col == dialog_w - 1 {
                '┘'
            } else {
                '─'
            };
            if bottom_y < frame.area().bottom() {
                frame.buffer_mut()[(cx, bottom_y)]
                    .set_char(ch)
                    .set_style(title_style);
            }
        }
    }
    for row in 1..dialog_h.saturating_sub(1) {
        let cy = y + row;
        if cy < frame.area().bottom() {
            if x < frame.area().right() {
                frame.buffer_mut()[(x, cy)]
                    .set_char('│')
                    .set_style(title_style);
            }
            let right_x = x + dialog_w - 1;
            if right_x < frame.area().right() {
                frame.buffer_mut()[(right_x, cy)]
                    .set_char('│')
                    .set_style(title_style);
            }
        }
    }

    for (i, line) in lines.iter().enumerate() {
        let cy = y + i as u16;
        if cy >= frame.area().bottom() {
            break;
        }
        let is_title = line.trim_start().starts_with("Quit");
        let is_hint = line.contains('[');
        let style = if is_title {
            title_style
        } else if is_hint {
            hint_style
        } else {
            bg_style
        };
        for (cx, ch) in (x + 1..).zip(line.chars()) {
            if cx >= x + dialog_w - 1 {
                break;
            }
            if cx < frame.area().right() {
                frame.buffer_mut()[(cx, cy)].set_char(ch).set_style(style);
            }
        }
    }
}

/// Render the Codex MCP trust consent modal (Tier A / A5). Fires on
/// the first Codex chat turn; answering persists to
/// `mcp.gavieroServer.codexTrust`.
pub(super) fn render_codex_trust_dialog(app: &App, frame: &mut Frame, area: Rect) {
    if app.codex_trust_dialog.is_none() {
        return;
    }

    let lines: Vec<String> = vec![
        String::new(),
        "  Enable Codex's extra MCP servers?".to_string(),
        String::new(),
        "  Gaviero's own tools already reach Codex. Trusting Codex".to_string(),
        "  here also adds context7 / mcp.extraServers to".to_string(),
        "  `.codex/config.toml` and marks the folder trusted.".to_string(),
        String::new(),
        "  [y] Yes, trust Codex here   [n / Esc] No, skip".to_string(),
        String::new(),
    ];

    let dialog_w: u16 = lines
        .iter()
        .map(|l| l.chars().count() as u16)
        .max()
        .unwrap_or(58)
        .max(58)
        + 2;
    let dialog_h = lines.len() as u16;

    if area.width < dialog_w + 4 || area.height < dialog_h + 2 {
        return;
    }

    let x = area.x + (area.width.saturating_sub(dialog_w)) / 2;
    let y = area.y + (area.height.saturating_sub(dialog_h)) / 2;

    let bg_style = Style::default().fg(theme::TEXT_BRIGHT).bg(theme::INPUT_BG);
    let title_style = Style::default()
        .fg(theme::FOCUS_BORDER)
        .bg(theme::INPUT_BG)
        .add_modifier(Modifier::BOLD);
    let hint_style = Style::default().fg(theme::TEXT_DIM).bg(theme::INPUT_BG);

    for row in 0..dialog_h {
        for col in 0..dialog_w {
            let cx = x + col;
            let cy = y + row;
            if cx < frame.area().right() && cy < frame.area().bottom() {
                frame.buffer_mut()[(cx, cy)]
                    .set_char(' ')
                    .set_style(bg_style);
            }
        }
    }

    for col in 0..dialog_w {
        let cx = x + col;
        if cx < frame.area().right() {
            let ch = if col == 0 {
                '┌'
            } else if col == dialog_w - 1 {
                '┐'
            } else {
                '─'
            };
            if y < frame.area().bottom() {
                frame.buffer_mut()[(cx, y)]
                    .set_char(ch)
                    .set_style(title_style);
            }
            let bottom_y = y + dialog_h - 1;
            let ch = if col == 0 {
                '└'
            } else if col == dialog_w - 1 {
                '┘'
            } else {
                '─'
            };
            if bottom_y < frame.area().bottom() {
                frame.buffer_mut()[(cx, bottom_y)]
                    .set_char(ch)
                    .set_style(title_style);
            }
        }
    }
    for row in 1..dialog_h.saturating_sub(1) {
        let cy = y + row;
        if cy < frame.area().bottom() {
            if x < frame.area().right() {
                frame.buffer_mut()[(x, cy)]
                    .set_char('│')
                    .set_style(title_style);
            }
            let right_x = x + dialog_w - 1;
            if right_x < frame.area().right() {
                frame.buffer_mut()[(right_x, cy)]
                    .set_char('│')
                    .set_style(title_style);
            }
        }
    }

    for (i, line) in lines.iter().enumerate() {
        let cy = y + i as u16;
        if cy >= frame.area().bottom() {
            break;
        }
        let is_title = line.trim_start().starts_with("Enable Codex");
        let is_hint = line.contains('[');
        let style = if is_title {
            title_style
        } else if is_hint {
            hint_style
        } else {
            bg_style
        };
        for (cx, ch) in (x + 1..).zip(line.chars()) {
            if cx >= x + dialog_w - 1 {
                break;
            }
            if cx < frame.area().right() {
                frame.buffer_mut()[(cx, cy)].set_char(ch).set_style(style);
            }
        }
    }
}

/// Render the startup modal for settings files that failed to parse:
/// file, position, and parser message for each, then quit / continue.
pub(super) fn render_settings_error_dialog(app: &App, frame: &mut Frame, area: Rect) {
    let Some(dialog) = &app.settings_error_dialog else {
        return;
    };
    let lines = settings_error_dialog_lines(&dialog.errors, area.width);

    let bg_style = Style::default().fg(theme::TEXT_BRIGHT).bg(theme::INPUT_BG);
    let title_style = Style::default()
        .fg(theme::FOCUS_BORDER)
        .bg(theme::INPUT_BG)
        .add_modifier(Modifier::BOLD);
    let hint_style = Style::default().fg(theme::TEXT_DIM).bg(theme::INPUT_BG);
    draw_modal_box(
        frame,
        area,
        &lines,
        "Settings file",
        bg_style,
        title_style,
        hint_style,
    );
}

/// Text of the settings-error modal, wrapped to fit `area_width`.
fn settings_error_dialog_lines(
    errors: &[gaviero_core::workspace::SettingsParseError],
    area_width: u16,
) -> Vec<String> {
    // `draw_modal_box` needs two border columns plus four columns of margin.
    let width = (area_width as usize).saturating_sub(8).min(96);
    let mut lines = vec![String::new()];
    lines.extend(wrap_modal_text(
        if errors.len() == 1 {
            "Settings file is not valid JSON"
        } else {
            "Settings files are not valid JSON"
        },
        width,
    ));
    for err in errors {
        lines.push(String::new());
        lines.extend(wrap_modal_text(&err.path.display().to_string(), width));
        lines.extend(wrap_modal_text(
            &format!(
                "Line {}, column {}: {}",
                err.line,
                err.column.max(1),
                err.message
            ),
            width,
        ));
        if err.unexpected_eof {
            lines.extend(wrap_modal_text(
                "The file ends while an object or array is still open, so a closing } \
                 or ] is probably missing earlier in the file.",
                width,
            ));
        }
    }
    lines.push(String::new());
    lines.extend(wrap_modal_text(
        "Gaviero ignores a settings file it cannot parse: none of its settings \
         apply until it is fixed.",
        width,
    ));
    lines.push(String::new());
    lines.extend(wrap_modal_text(
        if errors.len() == 1 {
            "[Enter] Continue and open the file at the error   [q] Quit gaviero"
        } else {
            "[Enter] Continue and open the files at the errors   [q] Quit gaviero"
        },
        width,
    ));
    lines.push(String::new());
    lines
}

/// Render the save-time syntax warning. The file has already been written;
/// this reports what the grammar rejected so the problem is impossible to
/// miss. Any key dismisses it.
pub(super) fn render_syntax_error_dialog(app: &App, frame: &mut Frame, area: Rect) {
    let Some(dialog) = &app.syntax_error_dialog else {
        return;
    };
    let lines = syntax_error_dialog_lines(dialog, area);

    let bg_style = Style::default().fg(theme::TEXT_BRIGHT).bg(theme::INPUT_BG);
    let title_style = Style::default()
        .fg(theme::FOCUS_BORDER)
        .bg(theme::INPUT_BG)
        .add_modifier(Modifier::BOLD);
    let hint_style = Style::default().fg(theme::TEXT_DIM).bg(theme::INPUT_BG);
    draw_modal_box(
        frame,
        area,
        &lines,
        "Saved",
        bg_style,
        title_style,
        hint_style,
    );
}

/// Render the DISK CONFLICT question (`app/agent_writes.rs`): the file on
/// screen changed on disk while its buffer holds unsaved edits. On top of
/// every other dialog, since it owns the keyboard first.
pub(super) fn render_disk_conflict_dialog(app: &App, frame: &mut Frame, area: Rect) {
    let Some(dialog) = &app.disk_conflict else {
        return;
    };
    let Some(path) = dialog.paths.first() else {
        return;
    };
    let lines = disk_conflict_dialog_lines(
        &super::agent_writes::conflict_display_path(app, path),
        dialog.paths.len(),
        area,
    );
    let bg_style = Style::default().fg(theme::TEXT_BRIGHT).bg(theme::INPUT_BG);
    let title_style = Style::default()
        .fg(theme::FOCUS_BORDER)
        .bg(theme::INPUT_BG)
        .add_modifier(Modifier::BOLD);
    let hint_style = Style::default().fg(theme::TEXT_DIM).bg(theme::INPUT_BG);
    draw_modal_box(
        frame,
        area,
        &lines,
        DISK_CONFLICT_TITLE,
        bg_style,
        title_style,
        hint_style,
    );
}

const DISK_CONFLICT_TITLE: &str = "Changed on disk";

/// The DISK CONFLICT dialog's text for `shown` (one of `waiting` files),
/// fitted to `area` the way the syntax modal is.
fn disk_conflict_dialog_lines(shown: &str, waiting: usize, area: Rect) -> Vec<String> {
    // `draw_modal_box` needs two border columns plus four columns of margin.
    let width = (area.width as usize).saturating_sub(8).min(80);
    let max_lines = (area.height as usize).saturating_sub(2).max(1);
    let title = if waiting > 1 {
        format!("{DISK_CONFLICT_TITLE} (1 of {waiting}): {shown}")
    } else {
        format!("{DISK_CONFLICT_TITLE}: {shown}")
    };
    let mut keys = vec![
        "[d] Load the disk version — discards your unsaved edits".to_string(),
        "[k / Esc] Keep your edits — saving overwrites the disk version".to_string(),
    ];
    if waiting > 1 {
        keys.push(format!("[D / K] The same for all {waiting} files"));
    }

    let mut lines = vec![String::new()];
    lines.extend(wrap_modal_text(&title, width));
    lines.push(String::new());
    lines.extend(wrap_modal_text(
        "This file changed on disk while the editor holds unsaved edits to it. \
         Which version should the buffer keep?",
        width,
    ));
    lines.push(String::new());
    for key in &keys {
        lines.extend(wrap_modal_text(key, width));
    }
    lines.push(String::new());
    if lines.len() > max_lines {
        // Too short for the explanation: the title and the keys still fit.
        let mut compact = vec![String::new()];
        compact.extend(wrap_modal_text(&title, width));
        compact.extend(wrap_modal_text("[d] Disk version   [k / Esc] Keep edits", width));
        compact.truncate(max_lines);
        return compact;
    }
    lines
}

/// Render the "new version installed, restart manually" popup
/// (`app/restart.rs`). Any key dismisses it.
pub(super) fn render_new_build_popup(app: &App, frame: &mut Frame, area: Rect) {
    let Some(why) = app.restart.popup() else {
        return;
    };
    // Same fitting as the syntax modal: border + margin columns.
    let width = (area.width as usize).saturating_sub(8).min(96);
    let mut lines = Vec::new();
    for line in super::restart::popup_lines(why) {
        if line.is_empty() {
            lines.push(line);
        } else {
            lines.extend(wrap_modal_text(&line, width));
        }
    }

    let bg_style = Style::default().fg(theme::TEXT_BRIGHT).bg(theme::INPUT_BG);
    let title_style = Style::default()
        .fg(theme::FOCUS_BORDER)
        .bg(theme::INPUT_BG)
        .add_modifier(Modifier::BOLD);
    let hint_style = Style::default().fg(theme::TEXT_DIM).bg(theme::INPUT_BG);
    draw_modal_box(
        frame,
        area,
        &lines,
        // Styles the headline line (`draw_modal_box` matches by prefix).
        "A new version of gaviero",
        bg_style,
        title_style,
        hint_style,
    );
}

/// Text of the save-time syntax modal, fitted to `area`. `draw_modal_box`
/// silently draws nothing when the box is taller than the terminal, so the
/// error list is trimmed to leave room for the title and the dismiss hint.
fn syntax_error_dialog_lines(dialog: &SyntaxErrorDialog, area: Rect) -> Vec<String> {
    // Keep a badly broken file from producing a wall of text; the rest is
    // summarised.
    const MAX_ERRORS: usize = 20;

    // `draw_modal_box` needs two border columns plus four columns of margin.
    let width = (area.width as usize).saturating_sub(8).min(96);
    let max_lines = (area.height as usize).saturating_sub(2).max(1);
    let count = dialog.errors.len();

    let mut header = vec![String::new()];
    header.extend(wrap_modal_text(
        &format!(
            "Saved {} with {} syntax error{}",
            dialog.path.display(),
            count,
            if count == 1 { "" } else { "s" }
        ),
        width,
    ));
    header.push(String::new());

    let mut footer = vec![String::new()];
    footer.extend(wrap_modal_text(
        "The file was saved. Fix the syntax errors above, then save again.",
        width,
    ));
    footer.push(String::new());
    footer.extend(wrap_modal_text("[Enter / Esc] Dismiss", width));
    footer.push(String::new());

    let mut lines = header;
    // Reserve the footer plus a blank line before the "and N more" summary.
    let mut budget = max_lines.saturating_sub(lines.len() + footer.len() + 2);
    let mut shown = 0usize;
    for err in dialog.errors.iter().take(MAX_ERRORS) {
        let detail = match err.kind {
            gaviero_core::tree_sitter::SyntaxErrorKind::Missing => {
                format!("missing {}", err.node_kind)
            }
            gaviero_core::tree_sitter::SyntaxErrorKind::Unexpected => err.kind.label().to_string(),
        };
        let mut entry = wrap_modal_text(
            &format!(
                "Line {}, column {}: {}",
                err.line + 1,
                err.column + 1,
                detail
            ),
            width,
        );
        if !err.line_text.is_empty() {
            entry.extend(wrap_modal_text(&format!("    {}", err.line_text), width));
        }
        if entry.len() > budget {
            break;
        }
        budget -= entry.len();
        lines.extend(entry);
        shown += 1;
    }
    if shown < count {
        lines.push(String::new());
        lines.extend(wrap_modal_text(
            &format!("… and {} more", count - shown),
            width,
        ));
    }
    lines.extend(footer);

    // A terminal too short for even the header + footer would make
    // `draw_modal_box` bail and show nothing at all. Keep the title and the
    // dismiss hint, dropping the body.
    if lines.len() > max_lines {
        let mut compact = vec![String::new()];
        compact.extend(wrap_modal_text(
            &format!(
                "Saved {} with {} syntax error{}",
                dialog.path.display(),
                count,
                if count == 1 { "" } else { "s" }
            ),
            width,
        ));
        compact.push(String::new());
        compact.extend(wrap_modal_text("[Enter / Esc] Dismiss", width));
        compact.truncate(max_lines);
        return compact;
    }
    lines
}

/// Greedy word wrap with a two-space indent. Words longer than the line
/// (long paths) are split across lines.
fn wrap_modal_text(text: &str, width: usize) -> Vec<String> {
    const INDENT: &str = "  ";
    let avail = width.saturating_sub(INDENT.len()).max(10);
    let mut out = Vec::new();
    let mut line = String::new();
    for word in text.split(' ') {
        let mut word: Vec<char> = word.chars().collect();
        while word.len() > avail {
            if !line.is_empty() {
                out.push(format!("{INDENT}{line}"));
                line.clear();
            }
            let rest = word.split_off(avail);
            out.push(format!("{INDENT}{}", word.iter().collect::<String>()));
            word = rest;
        }
        let word: String = word.into_iter().collect();
        let line_len = line.chars().count();
        if line_len > 0 && line_len + 1 + word.chars().count() > avail {
            out.push(format!("{INDENT}{line}"));
            line.clear();
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(&word);
    }
    if !line.is_empty() || out.is_empty() {
        out.push(format!("{INDENT}{line}"));
    }
    out
}

// ── Shared helper ────────────────────────────────────────────────────────────

/// Draw a centred modal box with lines of text over the given `area`.
/// Lines whose trimmed text starts with `title_tag` get `title_style`;
/// lines that contain `[` get `hint_style`; others get `bg_style`.
fn draw_modal_box(
    frame: &mut Frame,
    area: Rect,
    lines: &[String],
    title_tag: &str,
    bg_style: Style,
    title_style: Style,
    hint_style: Style,
) {
    let dialog_w: u16 = lines
        .iter()
        .map(|l| l.chars().count() as u16)
        .max()
        .unwrap_or(40)
        .max(40)
        + 2;
    let dialog_h = lines.len() as u16;

    if area.width < dialog_w + 4 || area.height < dialog_h + 2 {
        return;
    }

    let x = area.x + (area.width.saturating_sub(dialog_w)) / 2;
    let y = area.y + (area.height.saturating_sub(dialog_h)) / 2;

    for row in 0..dialog_h {
        for col in 0..dialog_w {
            let (cx, cy) = (x + col, y + row);
            if cx < frame.area().right() && cy < frame.area().bottom() {
                frame.buffer_mut()[(cx, cy)]
                    .set_char(' ')
                    .set_style(bg_style);
            }
        }
    }

    for col in 0..dialog_w {
        let cx = x + col;
        let (top_ch, bot_ch) = if col == 0 {
            ('┌', '└')
        } else if col == dialog_w - 1 {
            ('┐', '┘')
        } else {
            ('─', '─')
        };
        if cx < frame.area().right() {
            if y < frame.area().bottom() {
                frame.buffer_mut()[(cx, y)]
                    .set_char(top_ch)
                    .set_style(title_style);
            }
            let by = y + dialog_h - 1;
            if by < frame.area().bottom() {
                frame.buffer_mut()[(cx, by)]
                    .set_char(bot_ch)
                    .set_style(title_style);
            }
        }
    }

    for row in 1..dialog_h.saturating_sub(1) {
        let cy = y + row;
        if cy < frame.area().bottom() {
            if x < frame.area().right() {
                frame.buffer_mut()[(x, cy)]
                    .set_char('│')
                    .set_style(title_style);
            }
            let rx = x + dialog_w - 1;
            if rx < frame.area().right() {
                frame.buffer_mut()[(rx, cy)]
                    .set_char('│')
                    .set_style(title_style);
            }
        }
    }

    for (i, line) in lines.iter().enumerate() {
        let cy = y + i as u16;
        if cy >= frame.area().bottom() {
            break;
        }
        let is_title = line.trim_start().starts_with(title_tag);
        let is_hint = line.contains('[');
        let style = if is_title {
            title_style
        } else if is_hint {
            hint_style
        } else {
            bg_style
        };
        for (cx, ch) in (x + 1..).zip(line.chars()) {
            if cx >= x + dialog_w - 1 {
                break;
            }
            if cx < frame.area().right() {
                frame.buffer_mut()[(cx, cy)].set_char(ch).set_style(style);
            }
        }
    }
}

/// The "Close chat?" question (`close_chat`), when it is open.
fn render_close_chat_dialog(app: &App, frame: &mut Frame, area: Rect) {
    let Some(lines) = super::close_chat::dialog_lines(app) else {
        return;
    };
    let bg_style = Style::default().fg(theme::TEXT_BRIGHT).bg(theme::INPUT_BG);
    let title_style = Style::default()
        .fg(theme::FOCUS_BORDER)
        .bg(theme::INPUT_BG)
        .add_modifier(Modifier::BOLD);
    let hint_style = Style::default().fg(theme::TEXT_DIM).bg(theme::INPUT_BG);
    draw_modal_box(frame, area, &lines, "Close", bg_style, title_style, hint_style);
}

// ── Bulk operation dialogs ────────────────────────────────────────────────────

/// Modal confirm dialog for bulk delete / move operations.
pub(super) fn render_bulk_op_dialog(app: &App, frame: &mut Frame, area: Rect) {
    let Some(state) = &app.bulk_op_state else {
        return;
    };

    let bg_style = Style::default().fg(theme::TEXT_BRIGHT).bg(theme::INPUT_BG);
    let title_style = Style::default()
        .fg(theme::FOCUS_BORDER)
        .bg(theme::INPUT_BG)
        .add_modifier(Modifier::BOLD);
    let hint_style = Style::default().fg(theme::TEXT_DIM).bg(theme::INPUT_BG);

    let mut lines: Vec<String> = vec![String::new()];

    match state {
        BulkOpState::ConfirmDelete { paths } => {
            lines.push(format!("  Delete {} item(s)?", paths.len()));
            lines.push(String::new());
            for path in paths.iter().take(10) {
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("?");
                lines.push(format!("    • {}", name));
            }
            if paths.len() > 10 {
                lines.push(format!("    … and {} more", paths.len() - 10));
            }
            lines.push(String::new());
            lines.push("  [y] Delete   [n / Esc] Cancel".to_string());
        }
        BulkOpState::ConfirmMove { paths, dest_dir } => {
            let dest = dest_dir.file_name().and_then(|n| n.to_str()).unwrap_or("?");
            lines.push(format!("  Move {} item(s) → '{}'?", paths.len(), dest));
            lines.push(String::new());
            for path in paths.iter().take(10) {
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("?");
                lines.push(format!("    • {}", name));
            }
            if paths.len() > 10 {
                lines.push(format!("    … and {} more", paths.len() - 10));
            }
            lines.push(String::new());
            lines.push("  [y] Move   [n / Esc] Cancel".to_string());
        }
        BulkOpState::ConfirmCopy { paths, dest_dir } => {
            let dest = dest_dir.file_name().and_then(|n| n.to_str()).unwrap_or("?");
            lines.push(format!("  Copy {} item(s) → '{}'?", paths.len(), dest));
            lines.push(String::new());
            for path in paths.iter().take(10) {
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("?");
                lines.push(format!("    • {}", name));
            }
            if paths.len() > 10 {
                lines.push(format!("    … and {} more", paths.len() - 10));
            }
            lines.push(String::new());
            lines.push("  [y] Copy   [n / Esc] Cancel".to_string());
        }
        BulkOpState::SelectingDest { .. } => return,
    }

    lines.push(String::new());

    // Title tag matches the first word of the title line so both "Delete" and "Move" get styled.
    let title_tag = match state {
        BulkOpState::ConfirmDelete { .. } => "Delete",
        BulkOpState::ConfirmMove { .. } => "Move",
        BulkOpState::ConfirmCopy { .. } => "Copy",
        _ => "",
    };

    draw_modal_box(
        frame,
        area,
        &lines,
        title_tag,
        bg_style,
        title_style,
        hint_style,
    );
}

/// Info hint bar shown at the bottom of the file-tree panel while the user
/// picks a destination for a bulk move.
pub(super) fn render_bulk_dest_hint(app: &App, frame: &mut Frame, tree_area: Rect) {
    let Some(BulkOpState::SelectingDest { paths }) = &app.bulk_op_state else {
        return;
    };

    let hint_height: u16 = 2;
    if tree_area.height < hint_height + 2 {
        return;
    }

    let y = tree_area.bottom() - hint_height;
    let width = tree_area.width.saturating_sub(1);

    let bg_style = Style::default().fg(theme::TEXT_BRIGHT).bg(theme::INPUT_BG);
    let sep_style = Style::default()
        .fg(theme::NUMERIC_ORANGE)
        .bg(theme::INPUT_BG);
    let label_style = Style::default()
        .fg(theme::NUMERIC_ORANGE)
        .bg(theme::INPUT_BG)
        .add_modifier(Modifier::BOLD);
    let dim_style = Style::default().fg(theme::TEXT_DIM).bg(theme::INPUT_BG);

    for row in 0..hint_height {
        for col in 0..width {
            let (cx, cy) = (tree_area.x + col, y + row);
            if cx < frame.area().right() && cy < frame.area().bottom() {
                frame.buffer_mut()[(cx, cy)]
                    .set_char(' ')
                    .set_style(bg_style);
            }
        }
    }

    for col in 0..width {
        let cx = tree_area.x + col;
        if cx < frame.area().right() && y < frame.area().bottom() {
            frame.buffer_mut()[(cx, y)]
                .set_char('─')
                .set_style(sep_style);
        }
    }

    let input_y = y + 1;
    if input_y >= frame.area().bottom() {
        return;
    }

    let mut cx = tree_area.x;
    let mut write = |text: &str, style: Style| {
        for ch in text.chars() {
            if cx < tree_area.x + width && cx < frame.area().right() {
                frame.buffer_mut()[(cx, input_y)]
                    .set_char(ch)
                    .set_style(style);
                cx += 1;
            }
        }
    };

    write(&format!("MOVE {}  ", paths.len()), label_style);
    write("Navigate, Enter: select folder  Esc: cancel", dim_style);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keep_path_tail_clips_from_the_left_only_when_needed() {
        assert_eq!(keep_path_tail("src/app/render.rs", 17), "src/app/render.rs");
        assert_eq!(keep_path_tail("src/app/render.rs", 8), "…nder.rs");
        assert_eq!(keep_path_tail("src/app/render.rs", 1), "…");
        assert_eq!(keep_path_tail("src/app/render.rs", 0), "");
    }

    #[test]
    fn terminal_tab_at_maps_label_columns_to_tabs() {
        let area = Rect::new(10, 20, 60, 8);
        // " Term 1 " spans 11..19, separator at 19; " Term 2 " spans 20..28.
        assert_eq!(terminal_tab_at(area, 2, 11, 20), Some(0));
        assert_eq!(terminal_tab_at(area, 2, 18, 20), Some(0));
        assert_eq!(terminal_tab_at(area, 2, 19, 20), None);
        assert_eq!(terminal_tab_at(area, 2, 20, 20), Some(1));
        assert_eq!(terminal_tab_at(area, 2, 27, 20), Some(1));
        assert_eq!(terminal_tab_at(area, 2, 28, 20), None);
        assert_eq!(terminal_tab_at(area, 2, 10, 20), None);
        // Content rows and the single-tab border are not a tab strip.
        assert_eq!(terminal_tab_at(area, 2, 12, 21), None);
        assert_eq!(terminal_tab_at(area, 1, 12, 20), None);
    }

    #[test]
    fn terminal_tab_at_ignores_labels_clipped_past_the_area() {
        let area = Rect::new(0, 0, 12, 4);
        assert_eq!(terminal_tab_at(area, 3, 5, 0), Some(0));
        assert_eq!(terminal_tab_at(area, 3, 10, 0), Some(1));
        assert_eq!(terminal_tab_at(area, 3, 12, 0), None);
    }

    #[test]
    fn preview_layout_maps_folded_lines_to_their_heading() {
        let source = &crate::editor::markdown::PreviewSource::markdown(
            "# Top\nintro\n## Sub\nline one\nline two\n\n## Next\nend\n".into(),
        );
        let open = layout_preview(source, &Default::default(), 40, Style::default());
        let sub = open.headings.iter().find(|h| h.key.title == "Sub").unwrap();
        assert!(!sub.collapsed);
        assert_eq!(sub.body_lines, 2);

        let folds = std::collections::HashSet::from([sub.key.clone()]);
        let closed = layout_preview(source, &folds, 40, Style::default());
        let sub = closed.headings.iter().find(|h| h.key.title == "Sub").unwrap();
        assert!(sub.collapsed);
        assert_eq!(closed.lines.len(), open.lines.len() - 2);
        // Editor lines inside the fold sync the preview to the heading.
        assert_eq!(closed.source_map[3], sub.start);
        assert_eq!(closed.source_map[4], sub.start);
        let next = closed.headings.iter().find(|h| h.key.title == "Next").unwrap();
        assert_eq!(closed.source_map[6], next.start);
        assert_eq!(closed.lines[next.start].text().trim_start_matches(['▌', ' ']), "Next");

        // Back from the preview: the collapsed heading's row reads as the
        // heading, never as a line hidden under it.
        assert_eq!(source_line_at_preview_row(&closed.source_map, sub.start), 2);
        assert_eq!(source_line_at_preview_row(&closed.source_map, next.start), 6);
    }

    #[test]
    fn preview_rows_and_source_lines_map_both_ways() {
        // Lines 0–1 share row 0 (a dropped fence before its code), line 2
        // wraps over rows 1–2, lines 3–5 share one block on rows 3–6 (a
        // collapsed section).
        let map = [0, 0, 1, 3, 3, 3, 7];
        assert_eq!(source_line_at_preview_row(&map, 0), 0);
        assert_eq!(source_line_at_preview_row(&map, 1), 2);
        assert_eq!(source_line_at_preview_row(&map, 2), 2, "inside a wrapped line");
        assert_eq!(source_line_at_preview_row(&map, 5), 3, "inside the block");
        assert_eq!(source_line_at_preview_row(&map, 7), 6);
        assert_eq!(source_line_at_preview_row(&map, 100), 6);
        assert_eq!(source_line_at_preview_row(&[], 4), 0);

        assert_eq!(preview_row_of_source_line(&map, 2), 1);
        assert_eq!(preview_row_of_source_line(&map, 4), 3);
        assert_eq!(preview_row_of_source_line(&map, 7), 7, "the rope's empty last line");
        assert_eq!(preview_row_of_source_line(&[], 3), 0);
    }

    #[test]
    fn preview_diff_kinds_follow_the_rendered_layout() {
        use crate::editor::diff::DiffKind::{self, Added, Context, Removed};
        // Same shape as above: lines 0–1 share row 0, line 2 wraps over rows
        // 1–2, lines 3–5 share one block on rows 3–6, line 6 is row 7.
        let map = [0, 0, 1, 3, 3, 3, 7];
        let changed = |line: usize, kind| {
            let mut kinds = vec![Context; 7];
            kinds[line] = kind;
            kinds
        };
        let rows = |kinds: &[DiffKind], total| -> Vec<(usize, DiffKind)> {
            preview_diff_kinds(kinds, &map, total)
                .into_iter()
                .enumerate()
                .filter_map(|(row, k)| k.map(|k| (row, k)))
                .collect()
        };
        assert_eq!(rows(&changed(2, Added), 8), [(1, Added), (2, Added)], "every wrapped row");
        assert_eq!(
            rows(&changed(4, Removed), 8),
            [(3, Removed), (4, Removed), (5, Removed), (6, Removed)],
            "the shared block"
        );
        assert_eq!(rows(&changed(0, Added), 8), [(0, Added)]);
        assert_eq!(rows(&changed(6, Removed), 8), [(7, Removed)], "the last block");
        assert_eq!(rows(&changed(4, Added), 5), [(3, Added), (4, Added)], "clipped");
        assert!(rows(&[Context; 7], 8).is_empty());
        assert_eq!(preview_diff_kinds(&[Context; 7], &map, 8).len(), 8, "one entry per row");
        // A kind past the map (the rope's empty last line) marks nothing.
        let mut kinds = vec![Context; 9];
        kinds[8] = Added;
        assert!(rows(&kinds, 8).is_empty());
        // A shared row takes the last changed line's kind.
        let mut kinds = vec![Context; 7];
        kinds[0] = Removed;
        kinds[1] = Added;
        assert_eq!(rows(&kinds, 8), [(0, Added)]);
    }

    #[test]
    fn preview_diff_tints_free_cells_and_signs_the_padding_column() {
        use crate::editor::diff::DiffKind::{Added, Removed};
        use crate::editor::view::{DIFF_ADD_BG, DIFF_REM_BG};
        let area = Rect::new(0, 0, 6, 3);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        buf[(2, 0)].set_bg(Color::Blue); // e.g. a hovered link
        // Scrolled by one: screen rows show preview rows 1..4.
        paint_preview_diff(&[None, Some(Removed), None, Some(Added)], area, &mut buf, 1, Color::Reset);
        assert_eq!(buf[(0, 0)].symbol(), "-");
        assert_eq!(buf[(1, 0)].bg, DIFF_REM_BG);
        assert_eq!(buf[(2, 0)].bg, Color::Blue, "a cell with its own background keeps it");
        assert_eq!(buf[(0, 1)].symbol(), " ", "unchanged row");
        assert_eq!(buf[(3, 1)].bg, Color::Reset);
        assert_eq!(buf[(0, 2)].symbol(), "+");
        assert_eq!(buf[(5, 2)].bg, DIFF_ADD_BG);
    }

    fn syntax_dialog(error_count: usize) -> SyntaxErrorDialog {
        SyntaxErrorDialog {
            path: std::path::PathBuf::from("src/broken.rs"),
            errors: (0..error_count)
                .map(|i| gaviero_core::tree_sitter::SyntaxError {
                    line: i,
                    column: 0,
                    kind: gaviero_core::tree_sitter::SyntaxErrorKind::Unexpected,
                    node_kind: "ERROR".into(),
                    line_text: "let x = ;".into(),
                })
                .collect(),
        }
    }

    #[test]
    fn syntax_dialog_keeps_title_and_hint_on_a_short_terminal() {
        // 30 errors would be taller than 80x24; `draw_modal_box` silently
        // draws nothing in that case, so the line builder must trim instead.
        let lines = syntax_error_dialog_lines(&syntax_dialog(30), Rect::new(0, 0, 80, 24));
        assert!(
            lines.len() <= 22,
            "box must fit a 24-row terminal: {} lines",
            lines.len()
        );
        assert!(
            lines.iter().any(|l| l.contains("with 30 syntax errors")),
            "the count must survive trimming"
        );
        assert!(
            lines.iter().any(|l| l.contains("Dismiss")),
            "the dismiss hint must survive trimming"
        );
        assert!(
            lines.iter().any(|l| l.contains("more")),
            "trimmed errors must be summarised"
        );
    }

    #[test]
    fn syntax_dialog_lists_every_error_when_it_fits() {
        let lines = syntax_error_dialog_lines(&syntax_dialog(2), Rect::new(0, 0, 80, 40));
        let details = lines.iter().filter(|l| l.contains("Line ")).count();
        assert_eq!(details, 2, "both errors should be shown: {lines:#?}");
        assert!(
            !lines.iter().any(|l| l.contains("more")),
            "nothing is truncated when the dialog fits: {lines:#?}"
        );
    }

    // ── Status bar outline estimate ──────────────────────────────

    fn outline_map(dir: &std::path::Path) -> std::sync::Arc<gaviero_core::repo_map::RepoMap> {
        std::sync::Arc::new(gaviero_core::repo_map::RepoMap::build(dir, &[]).unwrap())
    }

    /// The status bar asks for the outline estimate on every frame; ranking
    /// the graph each time made every keystroke wait on a PageRank. One
    /// snapshot must be ranked once, and a new snapshot or budget re-ranked.
    #[test]
    fn outline_estimate_is_ranked_once_per_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".gaviero")).unwrap();
        std::fs::write(dir.path().join(".gaviero/settings.json"), "{}").unwrap();
        std::fs::write(dir.path().join("a.rs"), "pub fn a() { b(); }\n").unwrap();
        std::fs::write(dir.path().join("b.rs"), "pub fn b() {}\n").unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let app = App::new(
            gaviero_core::workspace::Workspace::single_folder(dir.path().to_path_buf()),
            tx,
        );
        let root = dir.path();
        let first = outline_map(root);
        let fresh = first.rank_for_agent(&[], 4000).token_estimate;
        assert!(fresh > 0, "the fixture must produce an outline");
        assert_eq!(app.outline_token_estimate(root, &first, 4000), fresh);

        // A cache hit must not rank again: a planted value comes back as is.
        app.outline_estimate.borrow_mut().as_mut().unwrap().tokens = 999_999;
        assert_eq!(app.outline_token_estimate(root, &first, 4000), 999_999);

        // A different budget re-ranks.
        assert_eq!(
            app.outline_token_estimate(root, &first, 10),
            first.rank_for_agent(&[], 10).token_estimate
        );

        // A newly published snapshot re-ranks, even with identical content.
        app.outline_estimate.borrow_mut().as_mut().unwrap().tokens = 999_999;
        let second = outline_map(root);
        assert_eq!(
            app.outline_token_estimate(root, &second, 10),
            second.rank_for_agent(&[], 10).token_estimate
        );
        if let Some(state_dir) = gaviero_core::session_state::state_dir_for(root) {
            let _ = std::fs::remove_dir_all(state_dir);
        }
    }
}
