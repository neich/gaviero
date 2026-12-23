//! Pictures on the whole screen: an [`App`] drawn into a terminal whose bytes
//! are read back the way kitty would show them.
//!
//! A child module of [`crate::app`] (it presses keys and looks at areas), kept
//! here with the rest of the picture code.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent};
use ratatui::backend::CrosstermBackend;
use ratatui::{Terminal, TerminalOptions, Viewport};

use super::*;
use crate::pictures::Pictures;
use crate::pictures::kitty::{DIACRITICS, PLACEHOLDER};
use crate::pictures::pdf::has_poppler;
use crate::pictures::testkit::{Shown, read_screen};
use crate::pictures::tests::pdf;

const COLS: u16 = 120;
const ROWS: u16 = 40;
const CELL_PX: (u16, u16) = (10, 20);
const SLOT: u8 = 2;

/// What the terminal was sent since the test began.
#[derive(Clone, Default)]
struct Tap(Rc<RefCell<Vec<u8>>>);

impl std::io::Write for Tap {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// An app in a folder of its own, and the kitty terminal it is drawn in.
struct Screen {
    app: App,
    dir: tempfile::TempDir,
    tap: Tap,
    terminal: Terminal<CrosstermBackend<Tap>>,
}

impl Drop for Screen {
    fn drop(&mut self) {
        if let Some(state_dir) = session_state::state_dir_for(self.dir.path()) {
            let _ = std::fs::remove_dir_all(state_dir);
        }
    }
}

impl Screen {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".gaviero")).unwrap();
        std::fs::write(dir.path().join(".gaviero/settings.json"), "{}").unwrap();
        let tap = Tap::default();
        let terminal = Self::terminal(&tap);
        let app = Self::start(dir.path(), Pictures::for_test(SLOT, CELL_PX));
        Self { app, dir, tap, terminal }
    }

    fn without_pictures() -> Self {
        let mut screen = Self::new();
        screen.app.pictures = Pictures::off();
        screen
    }

    fn start(dir: &Path, pictures: Pictures) -> App {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut app = App::new(Workspace::single_folder(dir.to_path_buf()), tx);
        app.clipboard = None;
        app.pictures = pictures;
        app.pictures.set_allowed(vec![dir.to_path_buf()]);
        app
    }

    fn terminal(tap: &Tap) -> Terminal<CrosstermBackend<Tap>> {
        let viewport = Viewport::Fixed(Rect::new(0, 0, COLS, ROWS));
        Terminal::with_options(CrosstermBackend::new(tap.clone()), TerminalOptions { viewport })
            .unwrap()
    }

    /// Quit and start again on the same folder, as after a restart.
    fn restart(&mut self) {
        self.app.save_session();
        self.app = Self::start(self.dir.path(), Pictures::for_test(SLOT, CELL_PX));
        self.tap = Tap::default();
        self.terminal = Self::terminal(&self.tap);
        self.app.restore_session();
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn write(&self, name: &str, text: &str) -> PathBuf {
        let path = self.path(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }

    /// Write a picture of `cols` × `rows` cells.
    fn write_image(&self, name: &str, cols: u16, rows: u16) -> PathBuf {
        let path = self.path(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let (w, h) = (u32::from(cols * CELL_PX.0), u32::from(rows * CELL_PX.1));
        image::RgbImage::from_pixel(w, h, image::Rgb([200, 30, 30])).save(&path).unwrap();
        path
    }

    fn open(&mut self, path: &Path) {
        self.app.open_file(path);
        self.app.focus = Focus::Editor;
    }

    /// Open `name`, holding `text`, showing its preview only.
    fn preview(&mut self, name: &str, text: &str) {
        self.app.buffers.clear();
        let path = self.write(name, text);
        self.open(&path);
        self.app.set_preview_mode(MarkdownPreviewMode::PreviewOnly);
        self.settle();
    }

    /// The active buffer's preview, as laid out with and without pictures.
    fn layouts(&self) -> [render::PreviewLayout; 2] {
        let buf = &self.app.buffers[self.app.active_buffer];
        let layout = |pictures: &Pictures| {
            let folds = Default::default();
            render::buffer_preview(buf, &folds, 80, self.app.theme.default_style(), pictures)
        };
        layout(&self.app.pictures);
        while self.app.pictures.run_jobs() > 0 {
            layout(&self.app.pictures);
        }
        [layout(&self.app.pictures), layout(&Pictures::off())]
    }

    /// The screen row holding `text`.
    fn row_of(&self, text: &str) -> u16 {
        let shown = self.text();
        let row = shown.lines().position(|line| line.contains(text));
        row.unwrap_or_else(|| panic!("no {text:?} in\n{shown}")) as u16
    }

    /// Draw one frame.
    fn draw(&mut self) {
        crate::draw_frame(&mut self.terminal, &mut self.app).unwrap();
    }

    /// Draw until every picture on the screen is there.
    fn settle(&mut self) {
        self.draw();
        loop {
            let events = self.app.pictures.run_due();
            if events.is_empty() {
                return;
            }
            for event in events {
                self.app.handle_event(event);
            }
            self.draw();
        }
    }

    /// The pictures on the screen, top to bottom.
    fn pictures(&self) -> Vec<Shown> {
        read_screen(&self.tap.0.borrow(), ROWS, COLS).unwrap()
    }

    /// The one picture on the screen.
    fn picture(&self) -> Shown {
        match &self.pictures()[..] {
            [shown] => shown.clone(),
            other => panic!("not one picture: {other:?}\n{}", self.text()),
        }
    }

    fn vt100(&self) -> vt100::Parser {
        let mut parser = vt100::Parser::new(ROWS, COLS, 0);
        parser.process(&self.tap.0.borrow());
        parser
    }

    /// The text on the screen.
    fn text(&self) -> String {
        self.vt100().screen().contents()
    }

    /// Which row and column of its picture the cell at `(row, col)` shows.
    fn part_at(&self, (row, col): (u16, u16)) -> (usize, usize) {
        let parser = self.vt100();
        let cell = parser.screen().cell(row, col).unwrap();
        let marks = cell.contents().strip_prefix(PLACEHOLDER).expect("a picture cell");
        let parts: Vec<usize> = marks
            .chars()
            .map(|mark| DIACRITICS.iter().position(|&d| d == mark).unwrap())
            .collect();
        (parts[0], parts[1])
    }

    fn background_at(&self, (row, col): (u16, u16)) -> vt100::Color {
        self.vt100().screen().cell(row, col).unwrap().bgcolor()
    }

    fn key(&mut self, code: KeyCode, modifiers: KeyModifiers) {
        self.app.handle_event(Event::Key(KeyEvent::new(code, modifiers)));
    }

    fn press(&mut self, code: KeyCode) {
        self.key(code, KeyModifiers::NONE);
    }

    /// A mouse event over the cell at `(row, col)`.
    fn mouse(&mut self, kind: MouseEventKind, (row, column): (u16, u16)) {
        self.app.handle_event(Event::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }));
    }

    fn drag(&mut self, from: (u16, u16), to: (u16, u16)) {
        self.mouse(MouseEventKind::Down(MouseButton::Left), from);
        self.mouse(MouseEventKind::Drag(MouseButton::Left), to);
        self.mouse(MouseEventKind::Up(MouseButton::Left), to);
    }

    fn status(&self) -> &str {
        self.app.status_message.as_ref().map_or("", |(text, _)| text.as_str())
    }
}

/// The theme colour as vt100 reports it.
fn vt100_color(color: Color) -> vt100::Color {
    match color {
        Color::Rgb(r, g, b) => vt100::Color::Rgb(r, g, b),
        other => panic!("{other:?}"),
    }
}

// ── Image tabs ───────────────────────────────────────────────────

#[test]
fn an_image_opens_in_its_own_tab() {
    let mut s = Screen::new();
    let path = s.write_image("plot.png", 20, 10);
    s.open(&path);
    s.draw();
    assert!(s.pictures().is_empty());
    assert!(s.text().contains("Loading…"), "{}", s.text());

    s.settle();
    let shown = s.picture();
    assert_eq!((shown.cols, shown.rows, shown.cells), (20, 10, 200));
    assert_eq!(shown.id >> 16, u32::from(SLOT));
    assert_eq!(s.part_at(shown.top_left), (0, 0));
    assert!(!s.text().contains("Loading…"));
    assert!(s.text().contains("plot.png"), "{}", s.text());
    let buf = &s.app.buffers[s.app.active_buffer];
    assert!(buf.read_only && !buf.modified);
    assert_eq!(buf.preview_format().map(|f| f.name()), Some("Image"));

    // Opening it again goes back to its tab.
    let notes = s.write("notes.md", "# Notes\n");
    s.open(&notes);
    s.settle();
    assert!(s.pictures().is_empty());
    s.open(&path);
    s.settle();
    assert_eq!(s.picture(), shown);
    assert_eq!(s.app.buffers.len(), 2);

    // It has no source to show.
    s.key(KeyCode::Char('p'), KeyModifiers::ALT);
    assert_eq!(s.status(), "This tab has no source to show");
    s.settle();
    assert_eq!(s.picture(), shown);

    // Typing changes nothing.
    s.press(KeyCode::Char('x'));
    s.press(KeyCode::Enter);
    s.settle();
    assert!(!s.app.buffers[s.app.active_buffer].modified);
    assert_eq!(s.picture(), shown);

    // A file that is no image says so.
    let broken = s.write("broken.png", "not a picture");
    s.open(&broken);
    s.settle();
    assert!(s.pictures().is_empty());
    assert!(s.text().contains("Cannot show this image"), "{}", s.text());
}

#[test]
fn an_image_is_refused_while_pictures_are_off() {
    let mut s = Screen::without_pictures();
    let path = s.write_image("plot.png", 20, 10);
    s.open(&path);
    s.settle();
    assert!(s.app.buffers.is_empty());
    assert!(s.status().contains("plot.png"), "{}", s.status());
    let bytes = s.tap.0.borrow();
    assert!(!bytes.windows(3).any(|w| w == b"\x1b_G"), "nothing for kitty");
}

#[test]
fn an_image_tab_scrolls_by_rows() {
    let mut s = Screen::new();
    let path = s.write_image("tall.png", 20, 100);
    s.open(&path);
    s.settle();
    let top = s.picture().top_left;
    let view = s.picture().cells / 20;
    assert!((10..40).contains(&view), "{view} rows on screen");
    let first_row = |s: &Screen| {
        assert_eq!(s.picture().cells, 20 * view, "the view is full");
        assert_eq!(s.picture().top_left, top);
        s.part_at(top).0
    };
    assert_eq!(first_row(&s), 0);

    for (code, want) in [
        (KeyCode::Down, 1),
        (KeyCode::Down, 2),
        (KeyCode::Up, 1),
        (KeyCode::PageDown, 1 + view),
        (KeyCode::PageUp, 1),
        (KeyCode::End, 100 - view),
        (KeyCode::Down, 100 - view),
        (KeyCode::Home, 0),
        (KeyCode::Up, 0),
    ] {
        s.press(code);
        s.settle();
        assert_eq!(first_row(&s), want, "{code:?}");
    }
    s.mouse(MouseEventKind::ScrollDown, (top.0 + 2, top.1 + 2));
    s.settle();
    assert!(first_row(&s) > 0, "the wheel scrolls too");
}

#[test]
fn an_image_tab_comes_back_with_the_session() {
    let mut s = Screen::new();
    let path = s.write_image("tall.png", 20, 100);
    s.open(&path);
    s.settle();
    for _ in 0..7 {
        s.press(KeyCode::Down);
    }
    s.settle();
    let before = s.picture();

    s.restart();
    s.draw();
    assert!(s.text().contains("Loading…"), "{}", s.text());
    s.settle();
    assert_eq!(s.picture(), before);
    assert_eq!(s.part_at(before.top_left).0, 7, "scrolled as it was left");

    // A session saved while the file opened as text does not bring an empty
    // source pane back.
    s.app.set_preview_mode(MarkdownPreviewMode::Off);
    s.restart();
    s.settle();
    assert_eq!(s.picture().id, before.id);
}

#[test]
fn a_changed_image_is_shown_again() {
    let mut s = Screen::new();
    let path = s.write_image("plot.png", 20, 10);
    s.open(&path);
    s.settle();
    let old = s.picture();

    s.write_image("plot.png", 30, 5);
    s.app.handle_event(Event::FileChanged(path.clone()));
    s.settle();
    let new = s.picture();
    assert_eq!((new.cols, new.rows, new.cells), (30, 5, 150));
    assert_ne!(new.id, old.id);
    assert_eq!(new.top_left, old.top_left);

    // Deleted and written again.
    std::fs::remove_file(&path).unwrap();
    s.app.handle_event(Event::FileTreeChanged(vec![path.clone()]));
    s.settle();
    assert!(s.text().contains("Cannot show this image: not found"), "{}", s.text());
    s.write_image("plot.png", 4, 4);
    s.app.handle_event(Event::FileTreeChanged(vec![path]));
    s.settle();
    assert_eq!(s.picture().cells, 16);
}

#[test]
fn a_review_covers_an_image_tab() {
    let mut s = Screen::new();
    let path = s.write_image("plot.png", 20, 10);
    s.open(&path);
    s.settle();
    let shown = s.picture();

    let proposal = WriteGatePipeline::build_proposal(
        1,
        "claude",
        None,
        &path.with_extension("rs"),
        "old line\n",
        "new line\n",
    );
    s.app.diff_review = Some(DiffReviewState::new(proposal));
    s.settle();
    assert!(s.pictures().is_empty());
    assert!(s.text().contains("new line"), "{}", s.text());
    s.app.diff_review = None;
    s.settle();
    assert_eq!(s.picture(), shown);

    s.app.batch_review = Some(BatchReviewState {
        proposals: Vec::new(),
        selected_index: 0,
        scroll_offset: 0,
        diff_scroll: 0,
        cached_diff: Vec::new(),
        cached_diff_index: usize::MAX,
        cached_highlights: None,
        filter_source: None,
        confirm_discard: false,
    });
    s.settle();
    assert!(s.pictures().is_empty());
    s.app.batch_review = None;

    let files = s.app.left_panel;
    s.app.left_panel = LeftPanelMode::Changes;
    s.app.changes_state = Some(ChangesState {
        entries: Vec::new(),
        selected_index: 0,
        scroll_offset: 0,
        diff_scroll: 0,
        cached_diff: Vec::new(),
        cached_diff_index: usize::MAX,
        cached_highlights: None,
    });
    s.settle();
    assert!(s.pictures().is_empty());
    s.app.left_panel = files;
    s.settle();
    assert_eq!(s.picture(), shown);
}

#[test]
fn selection_over_a_picture_keeps_its_id() {
    let mut s = Screen::new();
    let path = s.write_image("plot.png", 20, 10);
    s.open(&path);
    s.settle();
    let shown = s.picture();
    let (row, col) = shown.top_left;

    s.drag((row, col + 3), (row + 4, col + 8));
    s.settle();
    assert_eq!(s.background_at((row + 2, col + 5)), vt100_color(theme::SELECTION_BG));
    assert_eq!(s.picture(), shown);

    // The match find stands on changes the text colour too, and a picture's
    // place in the text is spaces.
    s.key(KeyCode::Char('f'), KeyModifiers::CONTROL);
    s.press(KeyCode::Char(' '));
    s.press(KeyCode::Enter);
    s.settle();
    assert!(s.app.preview_find_current.is_some());
    assert_eq!(s.background_at((row, col + 9)), vt100_color(theme::SEARCH_HIGHLIGHT_BG));
    assert_eq!(s.picture(), shown);
}

#[test]
fn copying_a_picture_gives_its_source_once() {
    let mut s = Screen::new();
    let path = s.write_image("plot.png", 20, 10);
    s.open(&path);
    s.settle();
    let (row, col) = s.picture().top_left;

    s.drag((row, col), (row + 6, col + 10));
    assert_eq!(s.app.internal_clipboard, path.display().to_string());

    // Part of its first row is enough; nothing of it copies nothing.
    s.app.internal_clipboard.clear();
    s.drag((row, col + 4), (row, col + 9));
    assert_eq!(s.app.internal_clipboard, path.display().to_string());
    s.app.internal_clipboard.clear();
    s.drag((row + 3, col + 4), (row + 5, col + 9));
    assert_eq!(s.app.internal_clipboard, "");
}

// ── Images in previews ───────────────────────────────────────────

/// What a layout shows: every row's runs, styles and destinations.
fn dump(layout: &render::PreviewLayout) -> Vec<String> {
    let run = |s: &crate::panels::chat_markdown::StyledSegment| {
        format!("{:?} {:?} {:?} {:?}", s.text, s.style, s.href, s.picture)
    };
    let row = |l: &crate::panels::chat_markdown::ChatLine| l.segments.iter().map(run).collect();
    layout.lines.iter().map(row).collect()
}

/// The pictures of a layout: the row each starts at, and its size.
fn pictures_in(layout: &render::PreviewLayout) -> Vec<(usize, u16, usize)> {
    let mut found: Vec<(u32, usize, u16, usize)> = Vec::new();
    for (row, line) in layout.lines.iter().enumerate() {
        for picture in line.segments.iter().filter_map(|s| s.picture) {
            match found.iter_mut().find(|f| f.0 == picture.id) {
                Some(f) => f.3 += 1,
                None => found.push((picture.id, row, picture.cols, 1)),
            }
        }
    }
    found.into_iter().map(|(_, row, cols, rows)| (row, cols, rows)).collect()
}

#[test]
fn image_lines_become_picture_rows() {
    let mut s = Screen::new();
    s.write_image("img/plot.png", 20, 10);
    s.write_image("img/huge.png", 200, 60);
    s.write_image("img/tall.png", 10, 60);
    s.preview("notes.md", "# Title\n\n![a plot](img/plot.png)\n\nAfter.\n");
    let shown = s.picture();
    assert_eq!((shown.cols, shown.rows, shown.cells), (20, 10, 200));
    assert_eq!(shown.top_left.0, s.row_of("Title") + 2);
    assert_eq!(s.row_of("After."), shown.top_left.0 + 11);
    assert!(!s.text().contains("a plot"), "{}", s.text());
    let [layout, _] = s.layouts();
    assert_eq!(layout.source_map, [0, 1, 2, 12, 13], "each line knows its row");

    // The same image again, one shrunk to the width and one to 24 rows.
    s.preview(
        "more.md",
        "![a](img/plot.png)\n![b](<img/plot.png>)\n  ![c](img/tall.png \"A title\")\n![d](img/huge.png)\n",
    );
    let [layout, _] = s.layouts();
    let found = pictures_in(&layout);
    // a and b are one picture, shown twice.
    assert_eq!(found[0], (0, 20, 20));
    assert_eq!(found[1], (20, 4, 24));
    assert_eq!(found[2], (44, 80, 24));

    // Not in a code block.
    s.preview("code.md", "```\n![a](img/plot.png)\n```\n");
    assert!(s.pictures().is_empty());
    assert!(s.text().contains("![a](img/plot.png)"), "{}", s.text());
}

#[test]
fn a_missing_image_looks_as_before() {
    let outside = tempfile::tempdir().unwrap();
    let mut s = Screen::new();
    let secret = outside.path().join("secret.png");
    image::RgbImage::new(30, 30).save(&secret).unwrap();
    s.write("text.png", "no picture");
    s.preview(
        "notes.md",
        &format!(
            "One\n\n![gone](img/gone.png)\n![web](https://example.org/a.png)\n![out]({})\n![bad](text.png)\n![x](a.png#part)\n![y](data:image/png;base64,AAAA)\n\nTwo\n",
            secret.display()
        ),
    );
    assert!(s.pictures().is_empty());
    let [with, without] = s.layouts();
    assert_eq!(dump(&with), dump(&without));
    assert_eq!(with.source_map, without.source_map);

    s.preview(
        "paper.tex",
        "\\documentclass{article}\n\\begin{document}\nText.\n\\begin{figure}\n\\centering\n\\includegraphics[width=3cm]{gone}\n\\caption{Lost}\n\\end{figure}\nEnd.\n\\end{document}\n",
    );
    assert!(s.pictures().is_empty());
    let [with, without] = s.layouts();
    assert_eq!(dump(&with), dump(&without));
    assert_eq!(with.source_map, without.source_map);
    assert!(s.text().contains("[image: gone]"), "{}", s.text());
}

#[test]
fn an_image_inside_a_sentence_stays_a_link() {
    let mut s = Screen::new();
    s.write_image("plot.png", 20, 10);
    s.preview(
        "notes.md",
        "See ![a plot](plot.png) here.\n\n![a](plot.png) ![b](plot.png)\n\n- ![in a list](plot.png)\n\n[![a badge](plot.png)](plot.png)\n",
    );
    assert!(s.pictures().is_empty());
    let [with, without] = s.layouts();
    assert_eq!(dump(&with), dump(&without));
    assert!(s.text().contains("See !a plot here."), "{}", s.text());
}

#[test]
fn latex_figures_are_found_without_extension_and_in_graphicspath() {
    let mut s = Screen::new();
    s.write_image("figs/plot.png", 20, 8);
    s.write_image("more/photo.jpg", 10, 5);
    s.write_image("logo.png", 6, 3);
    let preamble = "\\documentclass{article}\n% \\graphicspath{{nowhere/}}\n\\graphicspath{ {figs/} {more/} }\n";
    s.preview(
        "paper.tex",
        &format!("{preamble}\\begin{{document}}\nBefore.\n\\begin{{figure}}\n\\includegraphics[width=0.5\\textwidth]{{plot}}\n\\caption{{A plot}}\n\\end{{figure}}\n\\includegraphics{{photo}}\n\\includegraphics{{logo.png}}\nAfter.\n\\end{{document}}\n"),
    );
    let sizes: Vec<(u16, u16)> = s.pictures().iter().map(|p| (p.cols, p.rows)).collect();
    assert_eq!(sizes, [(20, 8), (10, 5), (6, 3)]);
    assert!(!s.text().contains("[image"), "{}", s.text());
    assert_eq!(s.row_of("Figure 1: A plot"), s.pictures()[0].top_left.0 + 8);

    // A chapter in a folder of its own.
    s.preview("chapters/one.tex", "\\section{One}\n\\includegraphics{figs/plot}\n");
    assert_eq!(s.picture().cells, 160);

    // Where a picture has no room it stays a name.
    s.preview(
        "list.tex",
        "\\begin{itemize}\n\\item \\includegraphics{logo}\n\\end{itemize}\n\\begin{tabular}{ll}\n\\includegraphics{logo} & x\n\\end{tabular}\n",
    );
    assert!(s.pictures().is_empty());
    let [with, without] = s.layouts();
    assert_eq!(dump(&with), dump(&without));
}

#[test]
fn clicking_a_picture_opens_its_tab() {
    let mut s = Screen::new();
    let path = s.write_image("a b#1 50%.png", 20, 10);
    s.preview("notes.md", "Look:\n\n![odd](<a b%231 50%25.png>)\n");
    let (row, col) = s.picture().top_left;
    let at = (row + 3, col + 5);
    s.mouse(MouseEventKind::Moved, at);
    s.settle();
    assert_eq!(s.picture().cells, 200, "still whole under the pointer");
    assert!(s.text().contains("Click to open in editor"), "{}", s.text());

    s.mouse(MouseEventKind::Down(MouseButton::Left), at);
    s.mouse(MouseEventKind::Up(MouseButton::Left), at);
    s.settle();
    let buf = &s.app.buffers[s.app.active_buffer];
    assert_eq!(buf.preview_format().map(|f| f.name()), Some("Image"), "{}", s.status());
    let opened = buf.path.as_deref().unwrap();
    assert!(Buffer::paths_refer_to_same_file(opened, &path), "{opened:?}");
    assert_eq!(s.picture().cells, 200);
}

#[test]
fn find_and_diff_tint_over_a_picture_keep_its_id() {
    let mut s = Screen::new();
    s.write_image("plot.png", 20, 10);
    let original = "# Notes\n\nOld line.\n";
    let current = "# Notes\n\nOld line.\n\n![a](plot.png)\n";
    let path = s.write("notes.md", current);
    editing::open_diff_view(&mut s.app, &path, original.to_string(), current.to_string());
    s.app.focus = Focus::Editor;
    s.app.set_preview_mode(MarkdownPreviewMode::PreviewOnly);
    s.settle();
    let shown = s.picture();
    let (row, col) = shown.top_left;
    assert_eq!(shown.cells, 200);
    let tint = vt100_color(crate::editor::view::DIFF_ADD_BG);
    assert_eq!(s.background_at((row + 1, col + 3)), tint);

    s.key(KeyCode::Char('f'), KeyModifiers::CONTROL);
    s.press(KeyCode::Char(' '));
    for _ in 0..4 {
        s.press(KeyCode::Enter);
        s.settle();
        assert_eq!(s.picture(), shown);
    }
    assert_ne!(s.background_at((row + 1, col + 3)), tint, "find paints over it");
}

// ── Equations in previews ────────────────────────────────────────

#[test]
fn a_tex_preview_shows_equations_and_figures() {
    let mut s = Screen::new();
    s.write_image("figs/plot.png", 20, 5);
    let path = s.write(
        "paper.tex",
        "\\documentclass{article}\n\\graphicspath{{figs/}}\n\\newcommand{\\R}{\\mathbb{R}}\n\\DeclareMathOperator{\\tr}{tr}\n\\begin{document}\n\\section{Energy}\n\\begin{equation}\\label{eq:e}\n  E = mc^2\n\\end{equation}\nMiddle $x_i$ of \\eqref{eq:e}.\n\\begin{align*}\n  a &= \\tr b \\\\\n  c &= d \\in \\R\n\\end{align*}\n\\begin{figure}\n\\includegraphics{plot}\n\\caption{A plot}\n\\end{figure}\n\\[ \\int_0^1 f \\]\nEnd.\n\\end{document}\n",
    );
    s.open(&path);
    s.app.set_preview_mode(MarkdownPreviewMode::PreviewOnly);

    // Until the pictures are made, what a terminal without them shows.
    s.draw();
    assert!(s.pictures().is_empty());
    assert!(s.text().contains("E = mc²   (1)"), "{}", s.text());
    assert!(s.text().contains("[image: plot]"), "{}", s.text());

    s.settle();
    let shown = s.pictures();
    assert_eq!(shown.len(), 4, "{shown:?}\n{}", s.text());
    for picture in &shown {
        let cells = usize::from(picture.cols) * usize::from(picture.rows);
        assert_eq!(picture.cells, cells, "{picture:?} is whole");
    }
    assert!(shown[1].rows >= 2, "two lines of align: {shown:?}");
    assert_eq!((shown[2].cols, shown[2].rows), (20, 5), "the plot");
    let top = |i: usize| shown[i].top_left.0;
    let order = [
        s.row_of("1 Energy"),
        top(0),
        s.row_of("Middle xᵢ of (1)."),
        top(1),
        top(2),
        s.row_of("Figure 1: A plot"),
        top(3),
        s.row_of("End."),
    ];
    assert!(order.is_sorted(), "{order:?}\n{}", s.text());
    assert!(!s.text().contains("mc²"), "{}", s.text());
    let figure = shown[2].top_left.1;
    assert!([0, 1, 3].iter().all(|&i: &usize| shown[i].top_left.1 == figure + 2), "indented");

    // Split, next to its source, they show too.
    s.app.set_preview_mode(MarkdownPreviewMode::Split);
    s.settle();
    assert_eq!(s.pictures().len(), 4, "{}", s.text());
}

#[test]
fn an_equation_that_cannot_be_drawn_looks_as_before() {
    let mut s = Screen::new();
    let wide = ["alpha+beta"; 40].join("+");
    s.preview(
        "paper.tex",
        &format!("Text.\n\\begin{{equation}}\n  \\nosuchcommand{{x}} = a_1 \\label{{eq}} % why\n\\end{{equation}}\nMore.\n\\begin{{align}}\n  \\nosuchcommand a &= b \\\\\n\n  c &= d \\\\[2pt]\n\\end{{align}}\n$$\\nosuchcommand$$\n\\[\n  {wide}\n\\]\n\\begin{{itemize}}\n\\item Item \\[ \\nosuchcommand_2 \\] more\n\\end{{itemize}}\n\\begin{{quote}}\n\\[ x^2 \\]\n\\end{{quote}}\nEnd.\n"),
    );
    assert!(s.pictures().is_empty(), "{:?}", s.pictures());
    let [with, without] = s.layouts();
    assert_eq!(dump(&with), dump(&without));
    assert!(s.text().contains("\\nosuchcommandx = a₁"), "{}", s.text());

    // Nor does one that is still being made.
    s.preview("more.tex", "Text.\n\\begin{equation}\n  x^2\n\\end{equation}\nMore.\n");
    let buf = &s.app.buffers[s.app.active_buffer];
    let [waiting, off] = [&s.app.pictures, &Pictures::off()].map(|pictures| {
        let style = s.app.theme.default_style();
        render::buffer_preview(buf, &Default::default(), 61, style, pictures)
    });
    assert_eq!(dump(&waiting), dump(&off));
    assert_eq!(s.app.pictures.run_jobs(), 1);
}

#[test]
fn equation_numbers_reach_the_picture() {
    let mut s = Screen::new();
    s.preview(
        "paper.tex",
        "\\begin{equation}\nx\n\\end{equation}\n\n\\begin{equation}\nx\n\\end{equation}\n\n\\begin{equation*}\nx\n\\end{equation*}\n\n\\begin{equation}\nx \\notag\n\\end{equation}\n",
    );
    let [layout, _] = s.layouts();
    let shown = pictures_in(&layout);
    let cols: Vec<u16> = shown.iter().map(|&(_, cols, _)| cols).collect();
    let [first, second, starred, notag] = cols[..] else {
        panic!("{shown:?}");
    };
    assert!(first > starred && second > starred && starred == notag, "{shown:?}");
    let text = s.app.buffers[s.app.active_buffer].preview_source(true).text;
    let fences: Vec<&str> = text.lines().filter(|l| l.starts_with("```g")).collect();
    assert_eq!(
        fences,
        ["```gaviero-math 1", "```gaviero-math 2", "```gaviero-math", "```gaviero-math 3"]
    );
}

#[test]
fn copying_an_equation_gives_its_latex() {
    let mut s = Screen::new();
    let equation = "\\begin{equation}\n  E = mc^2\n\\end{equation}";
    s.preview("paper.tex", &format!("Before.\n{equation}\nAfter.\n"));
    let (row, col) = s.picture().top_left;
    s.drag((s.row_of("Before."), col - 2), (s.row_of("After."), col + 4));
    assert_eq!(s.app.internal_clipboard, format!("Before.\n{equation}\nAfter."));
    s.drag((row, col), (row, col + 2));
    assert_eq!(s.app.internal_clipboard, equation);
}

#[test]
#[ignore = "measures time"]
fn a_hundred_cached_equations_lay_out_fast() {
    let mut s = Screen::new();
    let macros: String = (0..40)
        .map(|n| format!("\\newcommand{{\\m{}}}[1]{{\\mathbf{{#1}}_{{{n}}}}}\n", "abcdefgh".repeat(n % 4 + 1)))
        .collect();
    let equations: String = (0..100)
        .map(|n| {
            format!("Text {n}.\n\\begin{{align}}\n  x_{{{n}}} &= \\frac{{a}}{{b}} \\\\\n  y &= \\int_0^1 z\\,dz\n\\end{{align}}\n")
        })
        .collect();
    let document = format!("\\documentclass{{article}}\n{macros}\\begin{{document}}\n{equations}\\end{{document}}\n");
    s.preview("paper.tex", &document);
    let [layout, _] = s.layouts();
    assert_eq!(pictures_in(&layout).len(), 100);

    let buf = &s.app.buffers[s.app.active_buffer];
    let style = s.app.theme.default_style();
    let runs = 10;
    let start = std::time::Instant::now();
    for _ in 0..runs {
        render::buffer_preview(buf, &Default::default(), 80, style, &s.app.pictures);
    }
    let each = start.elapsed() / runs;
    println!("{each:?} per layout");
    assert!(each < std::time::Duration::from_millis(30), "{each:?}");
}

#[test]
fn display_math_in_markdown() {
    let mut s = Screen::new();
    s.preview(
        "notes.md",
        "One:\n\n$$x^2$$\n\nTwo:\n$$\n\\begin{align}\na &= b \\\\\nc &= d\n\\end{align}\n$$\nThree:\n\\[ \\frac{a}{b} \\].\n\n```math\n\\sqrt{2}\n```\nEnd.\n",
    );
    let [layout, without] = s.layouts();
    let shown = pictures_in(&layout);
    assert_eq!(shown.len(), 4, "{shown:?}\n{}", s.text());
    let row = |line: usize| layout.source_map[line];
    let starts: Vec<usize> = shown.iter().map(|&(start, ..)| start).collect();
    assert_eq!(starts, [row(2), row(5), row(12), row(14)]);
    // The lines of a formula stand at its first row.
    for line in 5..=10 {
        assert_eq!(row(line), starts[1], "line {line}");
    }
    let text = |row: usize| layout.lines[row].text();
    assert_eq!(text(row(4)), "Two:");
    assert_eq!(text(row(11)), "Three:");
    assert_eq!(text(row(17)), "End.");
    assert_eq!(row(17), starts[3] + shown[3].2, "right below");
    assert!(without.lines.iter().any(|l| l.text().contains("$$x^2$$")));

    let copied = layout.lines[starts[1]].copy.source.as_deref();
    assert_eq!(copied, Some("$$\n\\begin{align}\na &= b \\\\\nc &= d\n\\end{align}\n$$"));

    // One that cannot be drawn is text, as before.
    s.preview("bad.md", "$$\n\\nosuchcommand{x}\n$$\n\n$$\\nosuchcommand$$\n\n```math\n\\nosuchcommand\n```\n");
    let [with, without] = s.layouts();
    assert_eq!(dump(&with), dump(&without));
    assert_eq!(with.source_map, without.source_map);
}

#[test]
fn inline_math_becomes_unicode() {
    let mut s = Screen::new();
    for (text, want) in [
        ("Let $x_i$ be **big**.", "Let xᵢ be big."),
        ("With \\(\\alpha + 1\\) and $\\beta^2$!", "With α + 1 and β²!"),
        ("- an item: $x^2$", "• an item: x²"),
        ("> quoted \\(x\\)", "│ quoted x"),
        // It must not start emphasis or code.
        ("$a_1 * b$ and $c_1 * d$", "a₁ ∗ b and c₁ ∗ d"),
        ("for $5 you get $x_i$ back", "for $5 you get xᵢ back"),
    ] {
        s.preview("notes.md", &format!("{text}\n"));
        let [layout, _] = s.layouts();
        assert_eq!(layout.lines[0].text(), want, "{text:?}");
    }
    s.preview("notes.md", "| a | b |\n|---|---|\n| $x_i$ | 2 |\n");
    assert!(s.text().contains("xᵢ"), "{}", s.text());
}

#[test]
fn prices_and_shell_variables_stay_text() {
    let mut s = Screen::new();
    s.preview(
        "notes.md",
        "it costs $5 and $10\n$HOME and $PATH\nset `$x_i$` and ``$y_i$ ` $z_i$``\n$MY_VAR and $OTHER_VAR\n\\$x_i\\$ is escaped, $$x_i$$ is not inline\n$ x_i $ and $x_i $ and $x$\n$x_i$5\n```sh\necho $x_i$ \\(a\\)\n```\n$a `b_c$`\n",
    );
    let [with, without] = s.layouts();
    assert_eq!(dump(&with), dump(&without));
    assert!(s.pictures().is_empty());
}

#[test]
fn an_unclosed_formula_stays_text() {
    let mut s = Screen::new();
    for text in [
        "Text\n$$\nx^2\n",
        "\\[ x^2\n\nMore.\n",
        "```math\nx^2\n",
        "Text $x_i and\nmore$\n",
        "Text \\(x_i\n",
        // A code block ends the search.
        "$$\nx^2\n```\n$$\n```\n",
        // Something follows it.
        "$$x^2$$ is a square\n",
        "$$$$\n",
    ] {
        s.preview("notes.md", text);
        let [with, without] = s.layouts();
        assert_eq!(dump(&with), dump(&without), "{text:?}");
        assert!(s.pictures().is_empty(), "{text:?}");
    }
}

// ── PDF files ────────────────────────────────────────────────────

impl Screen {
    /// Write a PDF file with pages of these sizes, in points.
    fn write_pdf(&self, name: &str, pages: &[(u16, u16)]) -> PathBuf {
        let boxes: Vec<String> =
            pages.iter().map(|(w, h)| format!("/MediaBox[0 0 {w} {h}]")).collect();
        let boxes: Vec<&str> = boxes.iter().map(String::as_str).collect();
        let path = self.path(name);
        std::fs::write(&path, pdf(&boxes)).unwrap();
        path
    }

    /// Open a PDF file with pages of these sizes.
    fn open_pdf(&mut self, name: &str, pages: &[(u16, u16)]) -> PathBuf {
        let path = self.write_pdf(name, pages);
        self.open(&path);
        self.settle();
        path
    }

    /// How many pictures the terminal was sent since the test began.
    fn sent(&self) -> usize {
        let bytes = self.tap.0.borrow();
        bytes.windows(8).filter(|w| w == b"\x1b_Ga=T,U").count()
    }
}

#[test]
fn pages_stack_at_the_tab_width() {
    if !has_poppler() {
        return;
    }
    let mut s = Screen::new();
    let path = s.write_pdf("paper.pdf", &[(400, 200), (200, 400), (10, 2000), (2000, 10)]);
    s.open(&path);
    s.draw();
    assert!(s.text().contains("Reading…"), "{}", s.text());
    assert!(s.pictures().is_empty());
    s.settle();

    // As wide as the tab.
    let width = s.app.layout.preview_area.unwrap().width - 2;
    let first = s.pictures()[0].clone();
    assert_eq!((first.cols, first.rows), (width, (width + 2) / 4), "{}", s.text());
    assert_eq!(first.cells, usize::from(first.cols) * usize::from(first.rows));
    assert_eq!(s.row_of("── 1 / 4 ──"), first.top_left.0 - 1);

    // At 80 columns, 800 pixels wide.
    let [layout, _] = s.layouts();
    let shown = pictures_in(&layout);
    let label = |page: usize| layout.lines[layout.pages[page - 1]].text();
    assert_eq!(shown[0], (1, 80, 20));
    assert_eq!(label(1), "── 1 / 4 ──");
    assert_eq!(layout.pages[1], 1 + 20 + 1);
    assert_eq!(shown[1], (layout.pages[1] + 1, 80, 80));
    // Too tall for one picture at that width.
    let (start, cols, rows) = shown[2];
    assert_eq!((start, cols, rows), (layout.pages[2] + 1, 2, 200));
    // And one hardly there.
    assert_eq!(shown[3], (layout.pages[3] + 1, 80, 1));
    assert_eq!(label(4), "── 4 / 4 ──");
    assert_eq!(layout.lines.len(), layout.pages[3] + 3);

    // A file that is no PDF says so.
    let broken = s.write("broken.pdf", "nothing of the kind");
    s.open(&broken);
    s.settle();
    assert!(s.text().contains("Cannot show this PDF: "), "{}", s.text());
    assert!(s.pictures().is_empty());
}

#[test]
fn only_pages_on_screen_are_drawn() {
    if !has_poppler() {
        return;
    }
    let mut s = Screen::new();
    s.open_pdf("paper.pdf", &[(600, 300); 30]);
    let first = s.pictures();
    assert!((1..=3).contains(&first.len()), "{first:?}");
    assert_eq!(s.sent(), first.len());

    // Those scrolled past are not made.
    for _ in 0..4 {
        s.press(KeyCode::PageDown);
        s.draw();
    }
    s.press(KeyCode::End);
    s.settle();
    let last = s.pictures();
    assert!((1..=3).contains(&last.len()), "{last:?}");
    assert_eq!(s.sent(), first.len() + last.len());
    assert!(s.text().contains("── 30 / 30 ──"), "{}", s.text());
    assert_eq!(last.last().unwrap().cells, first[0].cells, "the last one is whole");

    // Back at the top they are still there.
    s.press(KeyCode::Home);
    s.settle();
    assert_eq!(s.pictures(), first);
    assert_eq!(s.sent(), first.len() + last.len());
}

#[test]
fn a_pdf_tab_shows_its_page_number() {
    if !has_poppler() {
        return;
    }
    let mut s = Screen::new();
    let path = s.write_pdf("paper.pdf", &[(600, 400); 3]);
    s.open(&path);
    s.draw();
    assert!(s.text().contains(" PDF · o: open in your PDF app "), "{}", s.text());
    s.settle();
    let page = |s: &Screen| {
        let text = s.text();
        let (_, place) = text.split_once(" PDF · page ").unwrap_or_else(|| panic!("{text}"));
        let (place, _) = place.split_once(" · o: open in your PDF app ").unwrap();
        place.to_string()
    };
    assert_eq!(page(&s), "1/3");
    // The page at the middle of the view.
    let mut seen = vec![page(&s)];
    for _ in 0..20 {
        for _ in 0..3 {
            s.press(KeyCode::Down);
        }
        s.settle();
        let now = page(&s);
        if seen.last() != Some(&now) {
            let next = s.row_of(&format!("── {} ──", now.replace('/', " / ")));
            let area = s.app.layout.preview_area.unwrap();
            assert!(next.abs_diff(area.y + area.height / 2) <= 3, "row {next} of {area:?}");
            seen.push(now);
        }
    }
    assert_eq!(seen, ["1/3", "2/3", "3/3"]);

    let image = s.write_image("plot.png", 10, 5);
    s.open(&image);
    s.settle();
    assert!(s.text().contains(" Image · o: open in your image app "), "{}", s.text());
}

#[test]
fn a_rewritten_pdf_keeps_its_place() {
    if !has_poppler() {
        return;
    }
    let mut s = Screen::new();
    let path = s.open_pdf("paper.pdf", &[(600, 800); 3]);
    for _ in 0..2 {
        s.press(KeyCode::PageDown);
    }
    s.settle();
    let (scroll, old) = (s.app.preview_scroll(), s.picture());
    assert!(scroll > 0 && s.text().contains("page 2/3"), "{}", s.text());

    // LaTeX is half-way through writing it.
    std::fs::write(&path, b"%PDF-1.4\n").unwrap();
    s.app.handle_event(Event::FileChanged(path.clone()));
    s.settle();
    assert_eq!(s.app.preview_scroll(), scroll);
    assert!(s.text().contains("page 2/3"), "{}", s.text());
    assert!(s.pictures().is_empty());

    s.write_pdf("paper.pdf", &[(600, 800); 4]);
    s.app.handle_event(Event::FileTreeChanged(vec![path.clone()]));
    s.settle();
    assert_eq!(s.app.preview_scroll(), scroll);
    assert!(s.text().contains("page 2/4"), "{}", s.text());
    let new = s.picture();
    assert_eq!((new.top_left, new.cells), (old.top_left, old.cells));
    assert_ne!(new.id, old.id);

    // Shorter than the place it was left at.
    s.write_pdf("paper.pdf", &[(600, 300)]);
    s.app.handle_event(Event::FileChanged(path));
    s.settle();
    assert!(s.text().contains("page 1/1"), "{}", s.text());
    assert_eq!(s.app.preview_scroll(), 0);
    assert_eq!(s.pictures().len(), 1);
}

#[test]
fn a_pdf_outside_the_workspace_is_read_again_after_a_turn() {
    if !has_poppler() {
        return;
    }
    let mut s = Screen::new();
    let scratch = tempfile::tempdir().unwrap();
    let path = scratch.path().join("made.pdf");
    let write = |pages: &[&str]| std::fs::write(&path, pdf(pages)).unwrap();
    write(&["/MediaBox[0 0 600 200]"]);
    s.open(&path);
    s.settle();
    assert!(s.text().contains("── 1 / 1 ──"), "{}", s.text());
    write(&["/MediaBox[0 0 600 200]", "/MediaBox[0 0 600 200]"]);
    s.turn_ends();
    s.settle();
    assert!(s.text().contains("── 2 / 2 ──"), "{}", s.text());
}

#[test]
fn a_pdf_keeps_its_page_when_the_window_changes() {
    if !has_poppler() {
        return;
    }
    let mut s = Screen::new();
    s.open_pdf("paper.pdf", &[(600, 800); 9]);
    while !s.text().contains("page 5/9") {
        s.press(KeyCode::PageDown);
        s.settle();
    }
    let wide = s.picture();
    s.app.panel_visible.side_panel = true;
    s.settle();
    assert!(s.pictures().iter().all(|p| p.cols < wide.cols));
    assert!(s.text().contains("page 5/9"), "{}", s.text());
    s.app.panel_visible.side_panel = false;
    s.settle();
    assert!(s.text().contains("page 5/9"), "{}", s.text());
}

#[test]
fn a_pdf_is_refused_while_pictures_are_off() {
    let mut s = Screen::without_pictures();
    let path = s.write_pdf("paper.pdf", &[(600, 800)]);
    s.open(&path);
    s.settle();
    assert!(s.app.buffers.is_empty());
    assert_eq!(s.status(), "Cannot open paper.pdf as text");
}

#[test]
fn o_opens_the_app_only_in_a_document_tab() {
    use crate::platform::handed_to_desktop;
    let mut s = Screen::new();
    let paper = s.write_pdf("paper.pdf", &[(600, 800)]);
    let plot = s.write_image("plot.png", 10, 5);
    for path in [&paper, &plot] {
        s.open(path);
        s.draw();
        s.press(KeyCode::Char('o'));
    }
    let names = || -> Vec<String> {
        let handed = handed_to_desktop();
        assert!(handed.iter().all(|path| path.is_absolute()));
        handed.iter().map(|path| path.file_name().unwrap().display().to_string()).collect()
    };
    assert_eq!(names(), ["paper.pdf", "plot.png"]);
    assert_eq!(s.status(), "Opened plot.png");

    // While something is being looked for it is a letter like any other.
    s.key(KeyCode::Char('f'), KeyModifiers::CONTROL);
    s.press(KeyCode::Char('o'));
    assert_eq!(s.app.find_input.text, "o");
    s.press(KeyCode::Esc);

    let notes = s.write("notes.md", "text\n");
    s.open(&notes);
    for mode in [MarkdownPreviewMode::Off, MarkdownPreviewMode::PreviewOnly] {
        s.app.set_preview_mode(mode);
        s.draw();
        s.press(KeyCode::Char('o'));
    }
    assert!(s.app.buffers[s.app.active_buffer].text.to_string().starts_with('o'));
    assert_eq!(names().len(), 2);
}

#[test]
fn find_jumps_to_a_page_number() {
    if !has_poppler() {
        return;
    }
    let mut s = Screen::new();
    s.open_pdf("paper.pdf", &[(600, 400); 12]);
    s.key(KeyCode::Char('f'), KeyModifiers::CONTROL);
    for c in "7 / 12".chars() {
        s.press(KeyCode::Char(c));
    }
    s.settle();
    assert!(s.text().contains("── 7 / 12 ──"), "{}", s.text());
    let shown = s.pictures();
    assert!(!shown.is_empty());
    s.press(KeyCode::Esc);
    s.settle();
    assert_eq!(s.pictures(), shown);
    assert!(s.text().contains("page 7/12"), "{}", s.text());
}

#[test]
fn a_pdf_tab_comes_back_with_the_session() {
    if !has_poppler() {
        return;
    }
    let mut s = Screen::new();
    s.open_pdf("paper.pdf", &[(600, 800); 5]);
    for _ in 0..2 {
        s.press(KeyCode::PageDown);
    }
    s.settle();
    let before = s.pictures();
    assert!(s.text().contains("page 2/5"), "{}", s.text());

    s.restart();
    s.draw();
    assert!(s.text().contains("Reading…"), "{}", s.text());
    s.settle();
    assert!(s.text().contains("page 2/5"), "{}", s.text());
    let after = s.pictures();
    let place = |p: &Shown| (p.top_left, p.cols, p.rows, p.cells);
    assert_eq!(after.iter().map(place).collect::<Vec<_>>(), before.iter().map(place).collect::<Vec<_>>());
}

// ── Agent replies ────────────────────────────────────────────────

impl Screen {
    /// Show the chat, with `reply` as the agent's answer.
    fn reply(&mut self, reply: &str) {
        self.app.panel_visible.side_panel = true;
        self.app.side_panel = SidePanelMode::AgentChat;
        self.app.focus = Focus::SidePanel;
        self.app.chat_state.add_user_message("Well?");
        self.stream(reply);
    }

    /// More of the answer arrives.
    fn stream(&mut self, chunk: &str) {
        let conv_id = self.app.chat_state.active_conversation_id().to_string();
        self.app.chat_state.append_stream_chunk_to(&conv_id, chunk);
    }

    fn turn_ends(&mut self) {
        let conv_id = self.app.chat_state.active_conversation_id().to_string();
        self.app.handle_event(Event::AgentTurnFinished {
            conv_id,
            turn_id: String::new(),
            cancelled: true,
            error: None,
            proposal_count: 0,
            capture_failed: false,
        });
    }

    /// Turn the wheel over the chat.
    fn scroll_chat(&mut self, kind: MouseEventKind) {
        let area = self.app.chat_state.conv_area_cache.unwrap();
        for _ in 0..50 {
            self.mouse(kind, (area.y + 1, area.x + 1));
        }
    }
}

#[test]
fn a_reply_shows_its_equation_and_plot() {
    let mut s = Screen::new();
    let path = s.write_image("plot.png", 20, 10);
    s.reply("The energy:\n\n$$E = mc^2$$\n\nand the plot:\n\n![a plot](plot.png)\n\nThe end, $x_i$.");
    s.draw();
    assert!(s.pictures().is_empty());
    for text in ["$$E = mc^2$$", "!a plot", "The end, xᵢ."] {
        assert!(s.text().contains(text), "{}", s.text());
    }

    s.settle();
    let shown = s.pictures();
    let [equation, plot] = &shown[..] else {
        panic!("{shown:?}\n{}", s.text());
    };
    assert_eq!(equation.cells, usize::from(equation.cols * equation.rows));
    // As tall as it may be in a reply.
    assert_eq!((plot.cols, plot.rows, plot.cells), (16, 8, 128));
    let order = [
        s.row_of("The energy:"),
        equation.top_left.0,
        s.row_of("and the plot:"),
        plot.top_left.0,
        s.row_of("The end, xᵢ."),
    ];
    assert!(order.is_sorted(), "{order:?}\n{}", s.text());
    for text in ["E = mc", "!a plot"] {
        assert!(!s.text().contains(text), "{}", s.text());
    }

    let at = (plot.top_left.0 + 3, plot.top_left.1 + 5);
    s.mouse(MouseEventKind::Moved, at);
    s.draw();
    assert_eq!(s.pictures(), shown, "still whole under the pointer");
    s.mouse(MouseEventKind::Down(MouseButton::Left), at);
    s.mouse(MouseEventKind::Up(MouseButton::Left), at);
    let buf = &s.app.buffers[s.app.active_buffer];
    assert!(Buffer::paths_refer_to_same_file(buf.path.as_deref().unwrap(), &path));
    assert_eq!(buf.preview_format().map(|f| f.name()), Some("Image"), "{}", s.status());
}

#[test]
fn the_end_of_a_reply_stays_in_view_when_its_pictures_arrive() {
    let mut s = Screen::new();
    s.write_image("plot.png", 20, 10);
    let lines = "A line.\n\n".repeat(30);
    s.reply(&format!("{lines}![a](plot.png)\n\nThe end."));
    s.draw();
    assert!(s.text().contains("The end."), "{}", s.text());
    s.settle();
    assert_eq!(s.picture().cells, 128);
    assert!(s.text().contains("The end."), "{}", s.text());

    // Who reads the beginning goes on reading that.
    s.scroll_chat(MouseEventKind::ScrollUp);
    s.draw();
    let shown = s.text();
    assert!(!shown.contains("The end."), "{shown}");
    s.write_image("plot.png", 20, 4);
    s.app.handle_event(Event::FileChanged(s.path("plot.png")));
    s.settle();
    assert_eq!(s.row_of("Well?"), shown.lines().position(|l| l.contains("Well?")).unwrap() as u16);
    assert!(!s.text().contains("The end."), "{}", s.text());
}

#[test]
fn a_picture_outside_the_allowed_folders_stays_a_link() {
    let mut s = Screen::new();
    let outside = tempfile::tempdir().unwrap();
    let secret = outside.path().join("secret.png");
    image::RgbImage::new(100, 100).save(&secret).unwrap();
    std::fs::create_dir_all(s.path("docs")).unwrap();
    let up = format!("../{}/secret.png", outside.path().file_name().unwrap().display());
    for target in [secret.to_str().unwrap(), &up, "missing.png", "https://example.com/a.png"] {
        s.reply(&format!("![a secret]({target})"));
        s.settle();
        assert!(s.pictures().is_empty(), "{target}");
        let (row, text) = (s.row_of("!a secret"), s.text());
        let line = text.lines().nth(usize::from(row)).unwrap();
        let col = line.chars().position(|c| c == '!').unwrap() as u16;
        assert_eq!(s.app.chat_state.link_at(col + 3, row), Some(target), "{text}");
        s.app.chat_state.new_conversation();
    }
}

#[test]
fn a_scratch_picture_shows_and_is_read_again_after_a_turn() {
    let mut s = Screen::new();
    let scratch = tempfile::tempdir().unwrap();
    let allowed = vec![s.dir.path().to_path_buf(), scratch.path().to_path_buf()];
    s.app.pictures.set_allowed(allowed);
    let made = |w, h| image::RgbImage::new(w, h).save(scratch.path().join("made.png")).unwrap();
    made(200, 100);
    s.reply(&format!("![one](made.png)\n\n![two]({}/made.png)", scratch.path().display()));
    s.settle();
    let sizes = |s: &Screen| -> Vec<(u16, u16)> {
        s.pictures().iter().map(|p| (p.cols, p.rows)).collect()
    };
    assert_eq!(sizes(&s), [(20, 5), (20, 5)], "{}", s.text());

    // Nothing watches that folder: the end of the next turn is when to look.
    made(100, 40);
    s.settle();
    assert_eq!(sizes(&s), [(20, 5), (20, 5)]);
    s.turn_ends();
    s.settle();
    assert_eq!(sizes(&s), [(10, 2), (10, 2)]);

    // One that was not there yet, too.
    s.reply("![three](later.png)");
    s.settle();
    assert!(s.text().contains("!three"), "{}", s.text());
    image::RgbImage::new(50, 20).save(scratch.path().join("later.png")).unwrap();
    s.turn_ends();
    s.settle();
    assert_eq!(sizes(&s), [(10, 2), (10, 2), (5, 1)], "{}", s.text());
}

#[test]
fn a_reply_still_streaming_shows_an_unclosed_formula_as_text() {
    let mut s = Screen::new();
    s.reply("The energy:");
    let conv = s.app.chat_state.active_conv;
    s.app.chat_state.conversations[conv].is_streaming = true;
    s.stream("\n\n$$\nE = mc");
    s.settle();
    assert!(s.pictures().is_empty());
    for text in ["$$", "E = mc"] {
        assert!(s.text().contains(text), "{}", s.text());
    }

    s.stream("^2\n$$\n\n```math\nx");
    s.settle();
    let energy = s.picture();
    assert!(!s.text().contains("E = mc"), "{}", s.text());
    assert!(s.text().contains("x\n") || s.text().contains("x "), "{}", s.text());

    // What is already there is not made again for every piece that arrives.
    s.stream("^2\n```\n\nSo $x_");
    s.draw();
    assert_eq!(s.picture(), energy);
    assert_eq!(s.app.pictures.run_jobs(), 1);
    s.settle();
    assert_eq!(s.pictures().len(), 2);
    assert!(s.text().contains("So $x_"), "{}", s.text());
    s.stream("i$.");
    s.settle();
    assert!(s.text().contains("So xᵢ."), "{}", s.text());
}

#[test]
fn selecting_across_a_reply_picture_copies_its_source() {
    let mut s = Screen::new();
    s.write_image("plot.png", 20, 10);
    let reply = "The energy:\n\n$$E = mc^2$$\n\n![a plot](plot.png)\n\nThe end.";
    s.reply(reply);
    s.settle();
    let shown = s.pictures();
    assert_eq!(shown.len(), 2, "{}", s.text());
    let col = s.app.chat_state.conv_area_cache.unwrap().x;
    s.drag((s.row_of("The energy:"), col), (s.row_of("The end."), col + 30));
    let copied: Vec<&str> = s.app.internal_clipboard.lines().map(str::trim).collect();
    assert_eq!(copied, reply.lines().collect::<Vec<_>>());
    s.draw();
    assert_eq!(s.pictures(), shown, "whole while selected");

    let (row, col) = shown[1].top_left;
    s.drag((row, col), (row + 4, col + 3));
    assert_eq!(s.app.internal_clipboard, "![a plot](plot.png)");
}

#[test]
fn a_reply_picture_scrolled_away_and_back_is_shown_again() {
    let mut s = Screen::new();
    s.write_image("first.png", 20, 5);
    s.write_image("last.png", 20, 5);
    let lines = "A line.\n\n".repeat(60);
    s.reply(&format!("![a](first.png)\n\n{lines}![b](last.png)"));
    s.settle();
    assert_eq!(s.picture().cells, 100, "the last one");
    s.scroll_chat(MouseEventKind::ScrollUp);
    s.settle();
    let first = s.picture();
    assert_eq!(first.cells, 100);

    // Back at the end, the terminal has no room for both.
    s.app.pictures.set_budget(1);
    s.scroll_chat(MouseEventKind::ScrollDown);
    for _ in 0..3 {
        s.settle();
    }
    assert_ne!(s.picture().id, first.id);
    s.scroll_chat(MouseEventKind::ScrollUp);
    s.draw();
    assert_eq!(s.app.pictures.run_jobs(), 1, "it is sent again");
    s.settle();
    assert_eq!(s.picture(), first);
}

#[test]
fn a_changed_plot_is_shown_again_in_the_reply() {
    let mut s = Screen::new();
    let path = s.write_image("plot.png", 20, 5);
    s.reply("![a](plot.png)");
    s.settle();
    let old = s.picture();
    s.write_image("plot.png", 30, 3);
    s.app.handle_event(Event::FileChanged(path.clone()));
    s.settle();
    let new = s.picture();
    assert_eq!((new.cols, new.rows, new.cells), (30, 3, 90));
    assert_ne!(new.id, old.id);

    // Deleted, and written by the next turn.
    std::fs::remove_file(&path).unwrap();
    s.app.handle_event(Event::FileTreeChanged(vec![path.clone()]));
    s.settle();
    assert!(s.pictures().is_empty());
    assert!(s.text().contains("!a"), "{}", s.text());
    s.write_image("plot.png", 4, 4);
    s.app.handle_event(Event::FileTreeChanged(vec![path]));
    s.settle();
    assert_eq!(s.picture().cells, 16);
}
