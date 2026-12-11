//! Graph-backed go-to-definition for the editor.
//!
//! A definition query runs on a query-only connection to the folder's code
//! graph (`GraphService::with_query_reader`), never through `flush()`: the
//! graph is whatever the writer last committed, and a modified buffer says so
//! instead of guessing. The click path (`open_file_at`) is shared with the
//! Phase 2 graph panel's links.

use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use gaviero_core::repo_map::store::DefinitionHit;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};

use super::*;

/// The modal list of the places an ambiguous symbol or an ambiguous file link
/// in the agent chat can mean.
pub struct LocationPicker {
    pub title: String,
    pub items: Vec<Location>,
    pub selected: usize,
}

/// One row of a [`LocationPicker`].
pub struct Location {
    /// The row's text.
    pub label: String,
    pub path: PathBuf,
    pub target: LocationTarget,
}

/// Where in its file a [`Location`] leads.
pub enum LocationTarget {
    /// A symbol: its 0-based line and its name.
    Definition { line: usize, name: String },
    /// A file link: the fragment written after the path.
    FileLink { fragment: Option<String> },
}

impl LocationPicker {
    fn step(&mut self, delta: isize) {
        self.selected = self
            .selected
            .saturating_add_signed(delta)
            .min(self.items.len().saturating_sub(1));
    }
}

/// Workspace-relative `/`-separated key for `abs`, plus the owning folder
/// index. Shared with the graph panel, which keys its witness cache on it.
pub(super) fn rel_for(app: &App, abs: &std::path::Path) -> Option<(usize, String)> {
    let (idx, service) = app.graph_services.containing(abs)?;
    let rel = abs.strip_prefix(service.root()).ok()?;
    let mut parts: Vec<&str> = Vec::new();
    for component in rel.components() {
        let std::path::Component::Normal(name) = component else {
            return None;
        };
        parts.push(name.to_str()?);
    }
    if parts.is_empty() {
        return None;
    }
    Some((idx, parts.join("/")))
}

/// Resolve the definition candidates for `line` (0-based) and `ident`.
fn resolve_targets(
    app: &App,
    abs: &std::path::Path,
    line: usize,
    ident: &str,
) -> anyhow::Result<Vec<DefinitionHit>> {
    let (_, service) = app
        .graph_services
        .containing(abs)
        .ok_or_else(|| anyhow::anyhow!("file is outside the workspace folders"))?;
    let (_, rel) = rel_for(app, abs)
        .ok_or_else(|| anyhow::anyhow!("file is outside its workspace folder"))?;

    // Only a hit named `ident` answers the click. An edge on the line that
    // targets another name is evidence for a different identifier
    // (`self.count = compute();` clicked on `count`), so it is never a
    // fallback: a miss is reported, never guessed.
    let mut hits = service.with_query_reader(|store| {
        let hits: Vec<DefinitionHit> = store
            .definitions_at_line(&rel, line as i64)?
            .into_iter()
            .filter(|h| h.name == ident)
            .collect();
        if hits.is_empty() {
            return store.definitions_by_name(ident, &rel);
        }
        Ok(hits)
    })?;

    let mut seen = std::collections::HashSet::new();
    hits.retain(|h| seen.insert(h.qualified_name.clone()));
    hits.sort_by(|a, b| {
        (a.file_path != rel)
            .cmp(&(b.file_path != rel))
            .then_with(|| {
                (dir_of(&a.file_path) != dir_of(&rel))
                    .cmp(&(dir_of(&b.file_path) != dir_of(&rel)))
            })
            .then_with(|| {
                a.line_start
                    .unwrap_or(i64::MAX)
                    .cmp(&b.line_start.unwrap_or(i64::MAX))
            })
            .then_with(|| a.qualified_name.cmp(&b.qualified_name))
    });
    Ok(hits)
}

/// The directory part of a `/`-separated relative path.
fn dir_of(path: &str) -> &str {
    path.rfind('/').map(|i| &path[..i]).unwrap_or("")
}

/// Where `ident` starts on `line`, matching whole words only.
fn word_start_in_line(line: &str, ident: &str) -> Option<usize> {
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    while i <= chars.len() {
        match gaviero_core::repo_map::word_span_at(line, i) {
            Some((start, end)) => {
                let word: String = chars[start..end].iter().collect();
                if word == ident {
                    return Some(start);
                }
                i = end.max(i + 1);
            }
            None => i += 1,
        }
    }
    None
}

fn status(app: &mut App, text: impl Into<String>) {
    app.status_message = Some((text.into(), std::time::Instant::now()));
}

pub(super) fn goto_definition(app: &mut App) {
    if app.focus != Focus::Editor || app.diff_review.is_some() {
        return;
    }
    let Some(path) = app.buffers.get(app.active_buffer).and_then(|b| b.path.clone()) else {
        status(app, "This buffer has no file path");
        return;
    };
    let Some(ident) = app
        .buffers
        .get(app.active_buffer)
        .and_then(|b| b.identifier_at_cursor())
    else {
        status(app, "No identifier under the cursor");
        return;
    };
    let Some(buf) = app.buffers.get(app.active_buffer) else {
        return;
    };
    let line = buf.cursor.line;
    let modified = buf.modified;

    let hits = match resolve_targets(app, &path, line, &ident) {
        Ok(hits) => hits,
        Err(e) => {
            status(app, format!("Graph lookup failed: {e}"));
            return;
        }
    };
    if hits.is_empty() {
        let mut message = format!("No graph definition for '{ident}'");
        if modified {
            message.push_str(" (save the file to update the graph)");
        }
        status(app, message);
        return;
    }
    let Some((_, service)) = app.graph_services.containing(&path) else {
        status(app, "Graph lookup failed: file is outside the workspace folders");
        return;
    };
    let root = service.root().to_path_buf();
    if hits.len() == 1 {
        let hit = &hits[0];
        let target = root.join(&hit.file_path);
        let (line, name) = (hit.line_start.unwrap_or(0).max(0) as usize, hit.name.clone());
        jump_to(app, &target, line, &name);
        return;
    }
    let items = hits
        .into_iter()
        .map(|hit| {
            let line = hit.line_start.unwrap_or(0).max(0) as usize;
            Location {
                label: format!("{}:{}  {}  {}", hit.file_path, line + 1, hit.kind, hit.name),
                path: root.join(&hit.file_path),
                target: LocationTarget::Definition { line, name: hit.name },
            }
        })
        .collect();
    app.location_picker = Some(LocationPicker {
        title: format!("DEFINITIONS — {ident}"),
        items,
        selected: 0,
    });
}

/// Go-to-definition's jump: open the definition, then let a visible CODE
/// GRAPH panel follow it, so the panel shows the symbol just reached (its
/// callers and callees). A hidden panel stays hidden.
fn jump_to(app: &mut App, target: &std::path::Path, line: usize, name: &str) {
    if open_file_at(app, target, line, 0, Some(name)) {
        super::side_panel::show_symbol_graph(app, false);
    }
}

/// Open `path` and place the cursor. Returns false (with a status) when the
/// file could not be opened; the current buffer is then left untouched.
pub(super) fn open_file_at(
    app: &mut App,
    path: &std::path::Path,
    line: usize,
    col: usize,
    ident: Option<&str>,
) -> bool {
    super::editing::open_file(app, path);
    // `open_file` only logs a failure and keeps the old buffer active; moving
    // the cursor then would jump the wrong file (a stale graph row pointing
    // at a deleted or renamed file).
    let target = crate::editor::buffer::Buffer::resolve_editor_path(path);
    let opened = app
        .buffers
        .get(app.active_buffer)
        .and_then(|b| b.path.as_deref())
        .is_some_and(|p| crate::editor::buffer::Buffer::paths_refer_to_same_file(p, &target));
    if !opened {
        status(app, format!("Cannot open {}", path.display()));
        return false;
    }
    let Some(buf) = app.buffers.get_mut(app.active_buffer) else {
        return false;
    };
    let line = line.min(buf.line_count().saturating_sub(1));
    buf.cursor.line = line;
    buf.cursor.anchor = None;
    let text = buf.line_text(line);
    let col = match ident {
        Some(ident) => {
            word_start_in_line(&text, ident).unwrap_or_else(|| col.min(buf.line_len(line)))
        }
        None => col.min(buf.line_len(line)),
    };
    buf.cursor.col = col;
    buf.scroll.top_line = line.saturating_sub(10);
    app.ensure_editor_cursor_visible();
    app.focus = Focus::Editor;
    true
}

/// Consume every key while the picker is open. Returns false when it is closed.
pub(super) fn handle_picker_key(app: &mut App, key: &KeyEvent) -> bool {
    let Some(picker) = app.location_picker.as_mut() else {
        return false;
    };
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => picker.step(-1),
        KeyCode::Down | KeyCode::Char('j') => picker.step(1),
        KeyCode::Enter => open_picked(app),
        KeyCode::Esc | KeyCode::Char('q') => app.location_picker = None,
        _ => {}
    }
    true
}

/// The mouse while the picker is open: a click on a row opens it and the
/// wheel moves the selection. A click anywhere else does nothing, so the
/// second half of a double-click on a link never closes the list.
pub(super) fn handle_picker_mouse(app: &mut App, mouse: &MouseEvent) {
    let rows = app.layout.picker_rows;
    let Some(picker) = app.location_picker.as_mut() else {
        return;
    };
    match mouse.kind {
        MouseEventKind::ScrollUp => picker.step(-1),
        MouseEventKind::ScrollDown => picker.step(1),
        MouseEventKind::Down(MouseButton::Left)
            if rows.contains((mouse.column, mouse.row).into()) =>
        {
            let first = first_visible(picker.selected, rows.height as usize);
            let row = first + (mouse.row - rows.y) as usize;
            if row < picker.items.len() {
                picker.selected = row;
                open_picked(app);
            }
        }
        _ => {}
    }
}

/// Close the picker and go where its selected row leads.
fn open_picked(app: &mut App) {
    let Some(picker) = app.location_picker.take() else {
        return;
    };
    let Some(picked) = picker.items.into_iter().nth(picker.selected) else {
        return;
    };
    match picked.target {
        LocationTarget::Definition { line, name } => jump_to(app, &picked.path, line, &name),
        LocationTarget::FileLink { fragment } => {
            super::editing::open_chat_file(app, &picked.path, fragment.as_deref());
        }
    }
}

/// The first row drawn, keeping the selected one on screen.
fn first_visible(selected: usize, rows: usize) -> usize {
    selected.saturating_sub(rows.saturating_sub(1))
}

pub(super) fn render_picker(app: &mut App, frame: &mut Frame, area: Rect) {
    let Some(picker) = app.location_picker.as_ref() else {
        return;
    };
    let longest = picker.items.iter().map(|item| item.label.chars().count()).max().unwrap_or(0);
    let width = (area.width * 6 / 10)
        .max(30)
        .max(u16::try_from(longest + 2).unwrap_or(u16::MAX))
        .min(area.width);
    let height = (area.height / 2).max(8).min(area.height);
    let popup = Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    };
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme::BORDER_DIM))
        .title(format!(" {} ", picker.title));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    // The last row is the key footer.
    let rows_area = Rect { height: inner.height.saturating_sub(1), ..inner };
    app.layout.picker_rows = rows_area;
    let rows = rows_area.height as usize;
    let offset = first_visible(picker.selected, rows);
    let mut lines: Vec<Line> = Vec::new();
    for (i, item) in picker.items.iter().enumerate().skip(offset).take(rows) {
        let style = if i == picker.selected {
            Style::default()
                .fg(theme::PANEL_BG)
                .bg(theme::ACCENT)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        lines.push(Line::from(Span::styled(item.label.as_str(), style)));
    }
    frame.render_widget(Paragraph::new(lines), rows_area);
    if inner.height >= 2 {
        let footer_y = inner.y + inner.height - 1;
        crate::widgets::render_utils::write_text(
            frame.buffer_mut(),
            inner.x,
            footer_y,
            inner.right(),
            "Enter / click open  Esc cancel",
            Style::default().fg(theme::TOOL_DIM),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEvent, KeyModifiers};
    use gaviero_core::workspace::Workspace;

    fn graph_app(dir: &std::path::Path) -> App {
        std::fs::create_dir_all(dir.join(".gaviero")).unwrap();
        std::fs::write(dir.join(".gaviero/settings.json"), "{}").unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        App::new(Workspace::single_folder(dir.to_path_buf()), tx)
    }

    fn cleanup_session(dir: &std::path::Path) {
        if let Some(state_dir) = gaviero_core::session_state::state_dir_for(dir) {
            let _ = std::fs::remove_dir_all(state_dir);
        }
    }

    fn write(dir: &std::path::Path, rel: &str, body: &str) {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    fn active_rel(app: &App) -> String {
        app.buffers[app.active_buffer]
            .path
            .as_ref()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default()
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn nav_goto_definition_opens_target() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "src/lib.rs",
            "pub fn helper() {}\npub fn caller() { helper(); }\n",
        );
        gaviero_core::repo_map::graph_builder::build_graph(dir.path(), &[]).unwrap();
        let mut app = graph_app(dir.path());
        super::super::editing::open_file(&mut app, &dir.path().join("src/lib.rs"));
        app.focus = Focus::Editor;
        app.buffers[app.active_buffer].cursor.line = 1;
        app.buffers[app.active_buffer].cursor.col = 22;

        goto_definition(&mut app);

        assert!(app.location_picker.is_none());
        assert_eq!(app.buffers[app.active_buffer].cursor.line, 0);
        assert_eq!(app.buffers[app.active_buffer].cursor.col, 7);
        cleanup_session(dir.path());
    }

    #[test]
    fn nav_goto_definition_cross_file() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "src/a.rs", "pub fn caller() { helper(); }\n");
        write(dir.path(), "src/b.rs", "pub fn helper() {}\n");
        gaviero_core::repo_map::graph_builder::build_graph(dir.path(), &[]).unwrap();
        let mut app = graph_app(dir.path());
        super::super::editing::open_file(&mut app, &dir.path().join("src/a.rs"));
        app.focus = Focus::Editor;
        app.buffers[app.active_buffer].cursor.line = 0;
        app.buffers[app.active_buffer].cursor.col = 18;

        goto_definition(&mut app);

        assert!(active_rel(&app).ends_with("/src/b.rs"), "{}", active_rel(&app));
        assert_eq!(app.buffers[app.active_buffer].cursor.line, 0);
        cleanup_session(dir.path());
    }

    fn picker_fixture(dir: &std::path::Path) -> App {
        write(
            dir,
            "src/a.rs",
            "// helper\npub fn unrelated() {}\n",
        );
        write(dir, "src/b.rs", "pub fn helper() {}\n");
        write(dir, "src/c.rs", "pub fn helper() {}\n");
        gaviero_core::repo_map::graph_builder::build_graph(dir, &[]).unwrap();
        let mut app = graph_app(dir);
        super::super::editing::open_file(&mut app, &dir.join("src/a.rs"));
        app.focus = Focus::Editor;
        app.buffers[app.active_buffer].cursor.line = 0;
        app.buffers[app.active_buffer].cursor.col = 4;
        goto_definition(&mut app);
        app
    }

    #[test]
    fn nav_goto_definition_opens_picker_for_two_files() {
        let dir = tempfile::tempdir().unwrap();
        let app = picker_fixture(dir.path());
        let picker = app.location_picker.as_ref().expect("picker");
        assert_eq!(picker.items.len(), 2);
        assert!(picker.items[0].path.ends_with("src/b.rs"));
        assert!(picker.items[0].label.starts_with("src/b.rs:1 "), "{}", picker.items[0].label);
        assert!(picker.items[1].path.ends_with("src/c.rs"));
        cleanup_session(dir.path());
    }

    #[test]
    fn nav_picker_enter_opens_selected() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = picker_fixture(dir.path());
        assert!(handle_picker_key(&mut app, &key(KeyCode::Down)));
        assert_eq!(app.location_picker.as_ref().unwrap().selected, 1);
        assert!(handle_picker_key(&mut app, &key(KeyCode::Enter)));
        assert!(app.location_picker.is_none());
        assert!(active_rel(&app).ends_with("/src/c.rs"), "{}", active_rel(&app));
        cleanup_session(dir.path());
    }

    #[test]
    fn nav_goto_definition_reports_a_miss() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "src/a.rs", "// zzz_missing\n");
        gaviero_core::repo_map::graph_builder::build_graph(dir.path(), &[]).unwrap();
        let mut app = graph_app(dir.path());
        super::super::editing::open_file(&mut app, &dir.path().join("src/a.rs"));
        app.focus = Focus::Editor;
        app.buffers[app.active_buffer].cursor.col = 4;

        goto_definition(&mut app);

        assert!(app.location_picker.is_none());
        let message = app
            .status_message
            .as_ref()
            .map(|(m, _)| m.clone())
            .unwrap_or_default();
        assert!(message.contains("No graph definition"), "{message}");
        cleanup_session(dir.path());
    }

    /// The only edge on the line targets `helper`; a click on the local
    /// `count` must report a miss, not jump to `helper`.
    #[test]
    fn nav_goto_definition_does_not_guess_another_symbol_on_the_line() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "src/lib.rs",
            "pub fn helper() -> i32 { 1 }\npub fn caller() { let count = helper(); }\n",
        );
        gaviero_core::repo_map::graph_builder::build_graph(dir.path(), &[]).unwrap();
        let mut app = graph_app(dir.path());
        super::super::editing::open_file(&mut app, &dir.path().join("src/lib.rs"));
        app.focus = Focus::Editor;
        app.buffers[app.active_buffer].cursor.line = 1;
        app.buffers[app.active_buffer].cursor.col = 24; // inside `count`

        goto_definition(&mut app);

        assert!(app.location_picker.is_none());
        assert_eq!(app.buffers[app.active_buffer].cursor.line, 1, "the cursor must not move");
        let message = app
            .status_message
            .as_ref()
            .map(|(m, _)| m.clone())
            .unwrap_or_default();
        assert!(message.contains("No graph definition for 'count'"), "{message}");
        cleanup_session(dir.path());
    }

    /// A name on a line whose edge targets another symbol still resolves by
    /// name: `Widget` goes to the struct, not to the `make` call.
    #[test]
    fn nav_goto_definition_falls_back_to_the_name_when_the_edge_is_another_symbol() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "src/lib.rs",
            "pub struct Widget;\npub fn make() -> Widget { Widget }\npub fn caller() { let _w: Widget = make(); }\n",
        );
        gaviero_core::repo_map::graph_builder::build_graph(dir.path(), &[]).unwrap();
        let mut app = graph_app(dir.path());
        super::super::editing::open_file(&mut app, &dir.path().join("src/lib.rs"));
        app.focus = Focus::Editor;
        app.buffers[app.active_buffer].cursor.line = 2;
        app.buffers[app.active_buffer].cursor.col = 28; // inside `Widget`

        goto_definition(&mut app);

        assert!(app.location_picker.is_none());
        assert_eq!(app.buffers[app.active_buffer].cursor.line, 0);
        cleanup_session(dir.path());
    }

    #[test]
    fn nav_open_file_at_a_missing_file_leaves_the_buffer_alone() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "src/a.rs", "one\ntwo\nthree\n");
        let mut app = graph_app(dir.path());
        super::super::editing::open_file(&mut app, &dir.path().join("src/a.rs"));
        let before = (app.active_buffer, app.buffers.len());

        let opened = open_file_at(&mut app, &dir.path().join("src/gone.rs"), 2, 0, None);

        assert!(!opened);
        assert_eq!((app.active_buffer, app.buffers.len()), before);
        assert!(active_rel(&app).ends_with("/src/a.rs"), "{}", active_rel(&app));
        assert_eq!(app.buffers[app.active_buffer].cursor.line, 0, "the cursor must not move");
        let message = app
            .status_message
            .as_ref()
            .map(|(m, _)| m.clone())
            .unwrap_or_default();
        assert!(message.contains("Cannot open"), "{message}");
        cleanup_session(dir.path());
    }

    #[test]
    fn nav_goto_definition_needs_editor_focus() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "src/a.rs", "pub fn helper() {}\n");
        gaviero_core::repo_map::graph_builder::build_graph(dir.path(), &[]).unwrap();
        let mut app = graph_app(dir.path());
        super::super::editing::open_file(&mut app, &dir.path().join("src/a.rs"));
        app.focus = Focus::SidePanel;
        app.status_message = None;

        goto_definition(&mut app);

        assert!(app.status_message.is_none());
        cleanup_session(dir.path());
    }

    #[test]
    fn nav_picker_renders_a_titled_box() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let dir = tempfile::tempdir().unwrap();
        let mut app = picker_fixture(dir.path());
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal
            .draw(|frame| render_picker(&mut app, frame, frame.area()))
            .unwrap();
        let rendered: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(rendered.contains("DEFINITIONS"), "buffer: {rendered}");
        assert!(rendered.contains("Esc cancel"), "buffer: {rendered}");
        cleanup_session(dir.path());
    }

    /// The whole route: the dialog gate lets the mouse through to the picker,
    /// a click beside the list keeps it open and a click on a row opens that
    /// row's file.
    #[test]
    fn nav_picker_click_opens_the_row_under_the_pointer() {
        use crate::event::Event;
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let dir = tempfile::tempdir().unwrap();
        let mut app = picker_fixture(dir.path());
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        let rows = app.layout.picker_rows;
        let screen = terminal.backend().buffer().clone();
        let second: String = (rows.x..rows.right())
            .map(|x| screen[(x, rows.y + 1)].symbol())
            .collect();
        assert!(second.starts_with("src/c.rs:1 "), "{second}");
        let click = |column, row| {
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };

        app.handle_event(click(rows.x, rows.y - 5));
        app.handle_event(click(rows.x, rows.y + 4));
        assert!(app.location_picker.is_some(), "no row there");

        app.handle_event(click(rows.x + 2, rows.y + 1));
        assert!(app.location_picker.is_none());
        assert!(active_rel(&app).ends_with("/src/c.rs"), "{}", active_rel(&app));
        cleanup_session(dir.path());
    }

    #[test]
    fn nav_rel_for_is_slash_separated() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "src/lib.rs", "pub fn helper() {}\n");
        let app = graph_app(dir.path());
        let abs = dir.path().join("src").join("lib.rs");
        assert_eq!(rel_for(&app, &abs).map(|(_, r)| r).as_deref(), Some("src/lib.rs"));
        assert!(rel_for(&app, &dir.path().join("..").join("outside.rs")).is_none());
        cleanup_session(dir.path());
    }
}
