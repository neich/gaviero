use std::collections::{HashSet, VecDeque};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::app::Excludes;
use crate::theme;
use crate::widgets::scroll_state::ScrollState;
use crate::widgets::text_input::TextInput;
use ratatui::{buffer::Buffer, layout::Rect, style::Style};

/// A single search result: file path + line number + matching line text.
/// File-name matches carry `line_number == 0` and an empty `line_text`.
#[derive(Debug, Clone)]
pub struct SearchResult {
    /// Path relative to the workspace root it was found under, prefixed with
    /// that root's folder name in multi-folder workspaces (display only).
    pub path: PathBuf,
    /// Absolute path to open — `path` alone can't say which root it came
    /// from in a multi-folder workspace.
    pub abs_path: PathBuf,
    pub line_number: usize,
    pub line_text: String,
}

/// What the search panel matches the query against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SearchMode {
    /// Occurrences of the query inside file contents.
    #[default]
    Content,
    /// File names (or relative paths, when the query contains `/`).
    FileName,
}

/// A folder the search is narrowed to — the explorer selection at the time
/// the panel was opened with `Ctrl+F`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchScope {
    /// Absolute folder; only files under it are searched.
    pub dir: PathBuf,
    /// Root folder name + root-relative path, shown in the scope row.
    pub label: String,
}

/// State for the workspace search panel.
pub struct SearchPanelState {
    /// The interactive input field at the top of the panel.
    pub input: TextInput,
    pub mode: SearchMode,
    /// `None` searches the whole workspace.
    pub scope: Option<SearchScope>,
    /// The query that produced the current result set (may lag behind `input`
    /// while a debounce timer is pending).
    pub query: String,
    pub results: Vec<SearchResult>,
    pub scroll: ScrollState,
    pub searching: bool,
    /// When true the text input has keyboard focus; when false the results
    /// list does (arrow keys navigate results).
    pub editing: bool,
    /// Searchable files, walked once and reused by every keystroke until
    /// `invalidate_file_index` (file tree / `.gitignore` change) or the
    /// roots / excludes it was built from change.
    file_index: Option<FileIndex>,
}

/// One searchable file.
#[derive(Debug, Clone)]
struct IndexedFile {
    /// Root-relative path, folder-prefixed in multi-folder workspaces.
    display: PathBuf,
    /// `display` '/'-joined and lowercased, for file-name matching.
    display_lower: String,
    abs: PathBuf,
}

struct FileIndex {
    roots: Vec<PathBuf>,
    excludes: Vec<String>,
    files: Vec<IndexedFile>,
}

impl FileIndex {
    fn build(roots: &[&Path], excludes: &[String]) -> Self {
        let mut files = Vec::new();
        let parsed = Excludes::new(excludes);
        for &root in roots {
            // Same label the file tree shows for each root; omitted when
            // there is only one root, where it would be noise.
            let label = (roots.len() > 1).then(|| root.file_name().map(Path::new).unwrap_or(root));
            let git = RootGit::open(root);
            collect_files(root, root, label, &parsed, git.as_ref(), &mut files);
        }
        Self {
            roots: roots.iter().map(|r| r.to_path_buf()).collect(),
            excludes: excludes.to_vec(),
            files,
        }
    }

    fn matches(&self, roots: &[&Path], excludes: &[String]) -> bool {
        self.excludes == excludes
            && self
                .roots
                .iter()
                .map(PathBuf::as_path)
                .eq(roots.iter().copied())
    }
}

/// The git repo enclosing a workspace root, for pruning ignored folders.
struct RootGit {
    repo: gaviero_core::git::GitRepo,
    /// The root's '/'-joined path inside the repo workdir ("" at the top).
    prefix: String,
}

impl RootGit {
    fn open(root: &Path) -> Option<Self> {
        let repo = gaviero_core::git::GitRepo::open(root).ok()?;
        // Canonicalize both sides: the workspace root and libgit2's workdir
        // can differ in separators, casing, or `\\?\` prefixes on Windows.
        let workdir = std::fs::canonicalize(repo.workdir()?).ok()?;
        let root = std::fs::canonicalize(root).ok()?;
        let prefix = rel_path_string(root.strip_prefix(&workdir).ok()?);
        Some(Self { repo, prefix })
    }

    fn is_ignored(&self, rel_str: &str) -> bool {
        if self.prefix.is_empty() {
            self.repo.is_path_ignored(rel_str)
        } else {
            self.repo
                .is_path_ignored(&format!("{}/{}", self.prefix, rel_str))
        }
    }
}

fn collect_files(
    root: &Path,
    dir: &Path,
    label: Option<&Path>,
    excludes: &Excludes,
    git: Option<&RootGit>,
    out: &mut Vec<IndexedFile>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let rel = path.strip_prefix(root).unwrap_or(&path);
        // '/'-joined for the exclude matcher: native separators (Windows
        // `\`) never match the '/'-literal pattern grammar. Uses the same
        // gitignore-style matcher as the file watcher and file list —
        // search previously had its own weaker equality/prefix variant.
        let rel_str = rel_path_string(rel);
        if excludes.matches(&rel_str) {
            continue;
        }

        // Skip the components the file watcher always drops, plus every
        // dotfile — search policy is to never descend hidden dirs (the
        // watcher, by contrast, still reports non-`.git` dot-dirs).
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.')
            || crate::event::ALWAYS_SKIP_COMPONENTS.contains(&name_str.as_ref())
        {
            continue;
        }

        // `DirEntry::file_type` is free on most platforms; only symlinks
        // need the extra stat to learn what they point at.
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let (is_dir, is_file) = if file_type.is_symlink() {
            (path.is_dir(), path.is_file())
        } else {
            (file_type.is_dir(), file_type.is_file())
        };

        if is_dir {
            // Never descend gitignored folders (`tmp/`, `/target/`, …):
            // walking them is what made search block the TUI.
            if git.is_some_and(|g| g.is_ignored(&rel_str)) {
                continue;
            }
            collect_files(root, &path, label, excludes, git, out);
        } else if is_file {
            let display = match label {
                Some(label) => label.join(rel),
                None => rel.to_path_buf(),
            };
            let display_lower = rel_path_string(&display).to_lowercase();
            out.push(IndexedFile {
                display,
                display_lower,
                abs: path,
            });
        }
    }
}

impl SearchPanelState {
    /// Rows above the results list: input, mode legend, scope, summary.
    pub const HEADER_ROWS: usize = 4;

    /// Row (relative to the panel) of the mode legend.
    pub const MODE_ROW: usize = 1;

    /// The mode legend: each mode's label, drawn left to right from column 0,
    /// followed by [`Self::MODE_HINT`]. The prompt glyph at the start of each
    /// label is the one the input row shows in that mode.
    const MODE_LABELS: [(SearchMode, &'static str); 2] = [
        (SearchMode::Content, " > contents "),
        (SearchMode::FileName, " @ file names "),
    ];
    const MODE_HINT: &'static str = "  Tab: switch";

    /// The mode whose legend label covers `col` (relative to the panel), if any.
    pub fn mode_at_column(col: usize) -> Option<SearchMode> {
        let mut start = 0;
        for (mode, label) in Self::MODE_LABELS {
            let end = start + label.chars().count();
            if (start..end).contains(&col) {
                return Some(mode);
            }
            start = end;
        }
        None
    }

    pub fn new() -> Self {
        Self {
            input: TextInput::new(),
            mode: SearchMode::default(),
            scope: None,
            query: String::new(),
            results: Vec::new(),
            scroll: ScrollState::new(),
            searching: false,
            editing: true,
            file_index: None,
        }
    }

    /// Drop the cached file list so the next search re-walks the workspace.
    pub fn invalidate_file_index(&mut self) {
        self.file_index = None;
    }

    /// Focus the input field (called when switching to the search panel).
    pub fn focus_input(&mut self) {
        self.editing = true;
    }

    /// Switch between content and file-name search.
    pub fn toggle_mode(&mut self) {
        self.mode = match self.mode {
            SearchMode::Content => SearchMode::FileName,
            SearchMode::FileName => SearchMode::Content,
        };
    }

    /// Narrow the search to `dir` (`None`: whole workspace). A folder outside
    /// every root, or the only root of a single-folder workspace, means the
    /// whole workspace. Returns whether the scope changed, so the caller
    /// knows to re-run the search.
    pub fn set_scope(&mut self, dir: Option<&Path>, roots: &[&Path]) -> bool {
        let scope = dir.and_then(|dir| {
            // Longest match: workspace folders may be nested.
            let root = roots
                .iter()
                .copied()
                .filter(|root| dir.starts_with(root))
                .max_by_key(|root| root.components().count())?;
            if roots.len() == 1 && dir == root {
                return None;
            }
            let name = root
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| root.display().to_string());
            let rel = rel_path_string(dir.strip_prefix(root).unwrap_or(Path::new("")));
            let label = if rel.is_empty() {
                format!("{name}/")
            } else {
                format!("{name}/{rel}/")
            };
            Some(SearchScope {
                dir: dir.to_path_buf(),
                label,
            })
        });
        let changed = scope != self.scope;
        self.scope = scope;
        changed
    }

    /// Start a new search. Clears previous results.
    pub fn search(&mut self, query: &str, roots: &[&Path], excludes: &[String]) {
        self.query = query.to_string();
        self.results.clear();
        self.scroll.reset();
        self.searching = true;

        if !query.trim().is_empty() {
            self.ensure_file_index(roots, excludes);
            match self.mode {
                SearchMode::Content => self.search_contents(),
                SearchMode::FileName => self.search_file_names(),
            }
        }
        self.searching = false;
    }

    /// Walk the workspace unless the cached file list is still good.
    fn ensure_file_index(&mut self, roots: &[&Path], excludes: &[String]) {
        if !self
            .file_index
            .as_ref()
            .is_some_and(|index| index.matches(roots, excludes))
        {
            self.file_index = Some(FileIndex::build(roots, excludes));
        }
    }

    /// The workspace files called `name`, sorted by path. Leaves the panel's
    /// own query and results alone.
    pub fn files_named(
        &mut self,
        name: &OsStr,
        roots: &[&Path],
        excludes: &[String],
    ) -> Vec<SearchResult> {
        self.ensure_file_index(roots, excludes);
        let Some(index) = &self.file_index else {
            return Vec::new();
        };
        // Workspace folders may be nested, which lists a file twice.
        let mut seen = HashSet::new();
        let mut hits: Vec<SearchResult> = index
            .files
            .iter()
            .filter(|f| f.abs.file_name() == Some(name) && seen.insert(f.abs.as_path()))
            .map(file_name_hit)
            .collect();
        hits.sort_by(|a, b| a.path.cmp(&b.path));
        hits
    }

    /// Run a search using the current input text. Called on every keystroke.
    pub fn search_from_input(&mut self, roots: &[&Path], excludes: &[String]) {
        let query = self.input.text.clone();
        self.search(&query, roots, excludes);
    }

    fn search_contents(&mut self) {
        let Some(index) = &self.file_index else {
            return;
        };
        let query_lower = self.query.to_lowercase();
        let scope = self.scope.as_ref().map(|s| s.dir.as_path());
        for file in index.files.iter().filter(|f| in_scope(f, scope)) {
            // Non-UTF-8 (binary) files fail to read and are skipped.
            let Ok(content) = std::fs::read_to_string(&file.abs) else {
                continue;
            };
            for (i, line) in content.lines().enumerate() {
                if line.to_lowercase().contains(&query_lower) {
                    self.results.push(SearchResult {
                        path: file.display.clone(),
                        abs_path: file.abs.clone(),
                        line_number: i + 1,
                        line_text: line.trim().to_string(),
                    });
                }
            }
        }
    }

    fn search_file_names(&mut self) {
        let Some(index) = &self.file_index else {
            return;
        };
        let query_lower = self.query.trim().to_lowercase();
        let scope = self.scope.as_ref().map(|s| s.dir.as_path());
        let mut hits: Vec<(u8, &IndexedFile)> = index
            .files
            .iter()
            .filter(|f| in_scope(f, scope))
            .filter_map(|f| file_name_rank(&f.display_lower, &query_lower).map(|rank| (rank, f)))
            .collect();
        // Best matches first: exact name, name prefix, name substring, then
        // path-only hits; shorter paths win ties.
        hits.sort_by(|(rank_a, a), (rank_b, b)| {
            rank_a
                .cmp(rank_b)
                .then(a.display_lower.len().cmp(&b.display_lower.len()))
                .then_with(|| a.display_lower.cmp(&b.display_lower))
        });
        self.results = hits.into_iter().map(|(_, f)| file_name_hit(f)).collect();
    }

    /// Get the selected result.
    pub fn selected_result(&self) -> Option<&SearchResult> {
        self.results.get(self.scroll.selected)
    }

    pub fn render(&mut self, area: Rect, buf: &mut Buffer, focused: bool) {
        let bg = theme::PANEL_BG;
        let fg = theme::TEXT_FG;
        let sel_bg = if focused && !self.editing {
            theme::FOCUSED_SELECTION_BG
        } else {
            theme::DARK_BG
        };

        // Clear area
        for y in area.y..area.bottom() {
            for x in area.x..area.right() {
                buf[(x, y)].set_char(' ').set_style(Style::default().bg(bg));
            }
        }

        // ── Input field (row 0) ─────────────────────────────────
        let input_y = area.y;
        let input_bg = if focused && self.editing {
            theme::INPUT_BG
        } else {
            bg
        };
        let prompt = " \u{1F50D} "; // 🔍 magnifying glass + space
        let prompt_style = Style::default().fg(theme::TEXT_DIM).bg(input_bg);

        // Clear input row
        for x in area.x..area.right() {
            if input_y < buf.area().bottom() {
                buf[(x, input_y)]
                    .set_char(' ')
                    .set_style(Style::default().bg(input_bg));
            }
        }

        // Draw prompt
        let mut x = area.x;
        for ch in prompt.chars() {
            if x < area.right() && input_y < buf.area().bottom() {
                buf[(x, input_y)].set_char(ch).set_style(prompt_style);
                x += ch.len_utf8() as u16; // emoji takes 1 cell in our buffer but let's advance properly
            }
        }
        // The emoji is wide; use a simpler prompt for reliable column math
        let prompt_cols: u16 = 3; // " > " / " @ "
        x = area.x;
        // Re-render with a simple text prompt for reliable positioning
        let prompt = match self.mode {
            SearchMode::Content => " > ",
            SearchMode::FileName => " @ ",
        };
        for ch in prompt.chars() {
            if x < area.right() && input_y < buf.area().bottom() {
                buf[(x, input_y)].set_char(ch).set_style(prompt_style);
            }
            x += 1;
        }
        let text_x = area.x + prompt_cols;

        // Draw input text or placeholder
        if self.input.is_empty() && !(focused && self.editing) {
            let hint = match self.mode {
                SearchMode::Content => "type to search in files...  (Tab: file names)",
                SearchMode::FileName => "type a file name...  (Tab: contents)",
            };
            let hint_style = Style::default().fg(theme::TEXT_DIM).bg(input_bg);
            for (hx, ch) in (text_x..).zip(hint.chars()) {
                if hx >= area.right() {
                    break;
                }
                if input_y < buf.area().bottom() {
                    buf[(hx, input_y)].set_char(ch).set_style(hint_style);
                }
            }
        } else {
            let input_style = Style::default().fg(fg).bg(input_bg);
            for (ix, ch) in (text_x..).zip(self.input.text.chars()) {
                if ix >= area.right() {
                    break;
                }
                if input_y < buf.area().bottom() {
                    buf[(ix, input_y)].set_char(ch).set_style(input_style);
                }
            }
        }

        // Cursor
        if focused && self.editing {
            let cursor_x = text_x + self.input.cursor as u16;
            if cursor_x < area.right() && input_y < buf.area().bottom() {
                let cursor_style = Style::default().fg(input_bg).bg(theme::TEXT_FG);
                buf[(cursor_x, input_y)].set_style(cursor_style);
            }
        }

        // ── Mode legend (row 1) ─────────────────────────────────
        // Says what the prompt glyph means and that Tab switches; the
        // active mode is highlighted.
        let mode_y = area.y + Self::MODE_ROW as u16;
        if mode_y < area.bottom() {
            let dim = Style::default().fg(theme::TEXT_DIM).bg(bg);
            let active = Style::default()
                .fg(theme::ACCENT)
                .bg(bg)
                .add_modifier(ratatui::style::Modifier::BOLD | ratatui::style::Modifier::REVERSED);
            let mut sx = area.x;
            let segments = Self::MODE_LABELS
                .iter()
                .map(|(mode, label)| (*label, if *mode == self.mode { active } else { dim }))
                .chain(std::iter::once((Self::MODE_HINT, dim)));
            'mode: for (text, style) in segments {
                for ch in text.chars() {
                    if sx >= area.right() {
                        break 'mode;
                    }
                    buf[(sx, mode_y)].set_char(ch).set_style(style);
                    sx += 1;
                }
            }
        }

        // ── Scope line (row 2) ──────────────────────────────────
        let scope_y = area.y + 2;
        if scope_y < area.bottom() {
            let dim = Style::default().fg(theme::TEXT_DIM).bg(bg);
            let prefix = " in ";
            let (folder, folder_style, hint) = match &self.scope {
                Some(scope) => (
                    scope.label.as_str(),
                    Style::default()
                        .fg(theme::ACCENT)
                        .bg(bg)
                        .add_modifier(ratatui::style::Modifier::BOLD),
                    "  (Alt+F: whole workspace)",
                ),
                None => ("whole workspace", Style::default().fg(fg).bg(bg), ""),
            };
            // A deep folder keeps its tail — the part that tells it apart.
            let room = (area.width as usize).saturating_sub(prefix.chars().count());
            let folder_len = folder.chars().count();
            let folder: String = if folder_len > room && room > 0 {
                std::iter::once('…')
                    .chain(folder.chars().skip(folder_len - room + 1))
                    .collect()
            } else {
                folder.to_string()
            };
            let spans = [(prefix, dim), (folder.as_str(), folder_style), (hint, dim)];
            let mut sx = area.x;
            'scope: for (text, style) in spans {
                for ch in text.chars() {
                    if sx >= area.right() {
                        break 'scope;
                    }
                    buf[(sx, scope_y)].set_char(ch).set_style(style);
                    sx += 1;
                }
            }
        }

        // ── Summary line (row 3) ────────────────────────────────
        let summary_y = area.y + 3;
        if summary_y < area.bottom() {
            let summary = match (self.mode, self.query.is_empty(), self.results.len()) {
                (SearchMode::Content, true, _) => " Searching file contents".to_string(),
                (SearchMode::FileName, true, _) => " Searching file names".to_string(),
                (SearchMode::Content, false, 0) => format!(" No results for '{}'", self.query),
                (SearchMode::FileName, false, 0) => format!(" No files matching '{}'", self.query),
                (SearchMode::Content, false, n) => format!(" {} results", n),
                (SearchMode::FileName, false, n) => format!(" {} files", n),
            };
            let summary_style = Style::default()
                .fg(if self.results.is_empty() {
                    theme::TEXT_DIM
                } else {
                    theme::WARNING
                })
                .bg(bg);
            for (i, ch) in summary.chars().enumerate() {
                let sx = area.x + i as u16;
                if sx < area.right() && summary_y < buf.area().bottom() {
                    buf[(sx, summary_y)].set_char(ch).set_style(summary_style);
                }
            }
        }

        // ── Results list (row 4+) ───────────────────────────────
        let results_start = area.y + Self::HEADER_ROWS as u16;
        let viewport = (area.height as usize).saturating_sub(Self::HEADER_ROWS);
        self.scroll.set_viewport(viewport);
        self.scroll.ensure_visible_on_render();

        for idx in self.scroll.visible_range(self.results.len(), viewport) {
            let row = idx - self.scroll.offset;
            let y = results_start + row as u16;
            if y >= area.bottom() {
                break;
            }

            let result = &self.results[idx];
            let is_selected = idx == self.scroll.selected;

            let line_bg = if is_selected { sel_bg } else { bg };

            // File path (+ line number for content matches)
            let path_str = if result.line_number == 0 {
                format!(" {}", result.path.display())
            } else {
                format!(" {}:{}", result.path.display(), result.line_number)
            };
            let path_style = Style::default().fg(theme::FOCUS_BORDER).bg(line_bg);
            let text_style = Style::default().fg(fg).bg(line_bg);

            // Clear row
            for rx in area.x..area.right() {
                buf[(rx, y)]
                    .set_char(' ')
                    .set_style(Style::default().bg(line_bg));
            }

            // Render path
            let mut rx = area.x;
            for ch in path_str.chars() {
                if rx < area.right() {
                    buf[(rx, y)].set_char(ch).set_style(path_style);
                    rx += 1;
                }
            }

            // Separator
            if rx + 2 < area.right() {
                buf[(rx, y)].set_char(' ').set_style(text_style);
                rx += 1;
            }

            // Render line text (truncated)
            for ch in result.line_text.chars() {
                if rx >= area.right() {
                    break;
                }
                buf[(rx, y)].set_char(ch).set_style(text_style);
                rx += 1;
            }
        }

        // Scrollbar
        if viewport > 0 {
            let scrollbar_area = Rect {
                x: area.x,
                y: results_start,
                width: area.width,
                height: viewport as u16,
            };
            crate::widgets::scrollbar::render_scrollbar(
                scrollbar_area,
                buf,
                self.results.len(),
                viewport,
                self.scroll.offset,
            );
        }
    }
}

/// Every file called `name` under `folders`, those in the hidden and gitignored
/// folders the panel's file list leaves out included; the files nearest to
/// `folders` come first. Symlinked folders are not followed, so none is walked
/// in a circle. The second value is false when `deadline` cut the walk short.
pub fn find_files_named(
    name: &OsStr,
    folders: Vec<PathBuf>,
    roots: &[&Path],
    deadline: Instant,
) -> (Vec<SearchResult>, bool) {
    let mut hits = Vec::new();
    let mut seen = HashSet::new();
    let mut queue = VecDeque::from(folders);
    while let Some(dir) = queue.pop_front() {
        // The folders may hold each other.
        if !seen.insert(dir.clone()) {
            continue;
        }
        if Instant::now() >= deadline {
            return (hits, false);
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let found = entry.file_name();
            if file_type.is_dir() {
                let skip = found
                    .to_str()
                    .is_some_and(|found| crate::event::ALWAYS_SKIP_COMPONENTS.contains(&found));
                if !skip {
                    queue.push_back(entry.path());
                }
            } else if found == name && entry.path().is_file() {
                let abs_path = entry.path();
                hits.push(SearchResult {
                    path: display_path(&abs_path, roots),
                    abs_path,
                    line_number: 0,
                    line_text: String::new(),
                });
            }
        }
    }
    (hits, true)
}

/// The working directory of the git repository `root` is a folder of, when it
/// is not the whole of it.
pub fn enclosing_repo(root: &Path) -> Option<PathBuf> {
    let git = RootGit::open(root)?;
    (!git.prefix.is_empty()).then(|| git.repo.workdir().map(Path::to_path_buf))?
}

/// `abs` as the panel shows a file: relative to the workspace folder holding
/// it, after that folder's name when there are several. A file in none of them
/// keeps its whole path.
fn display_path(abs: &Path, roots: &[&Path]) -> PathBuf {
    for root in roots {
        if let Ok(rel) = abs.strip_prefix(root) {
            return match root.file_name() {
                Some(label) if roots.len() > 1 => Path::new(label).join(rel),
                _ => rel.to_path_buf(),
            };
        }
    }
    abs.to_path_buf()
}

fn file_name_hit(file: &IndexedFile) -> SearchResult {
    SearchResult {
        path: file.display.clone(),
        abs_path: file.abs.clone(),
        line_number: 0,
        line_text: String::new(),
    }
}

/// The index covers every root; a scope only filters it, so moving the scope
/// never re-walks the workspace and paths stay workspace-relative.
fn in_scope(file: &IndexedFile, scope: Option<&Path>) -> bool {
    scope.is_none_or(|dir| file.abs.starts_with(dir))
}

/// '/'-joined relative path. Native separators (Windows `\`) never match the
/// '/'-literal exclude grammar or a '/'-containing file-name query.
fn rel_path_string(rel: &Path) -> String {
    rel.components()
        .filter_map(|c| match c {
            std::path::Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Rank a lowercase '/'-joined path against a lowercase file-name query;
/// `None` means no match. A query containing `/` matches against the whole
/// path, otherwise only the file name is considered. Lower rank sorts first.
fn file_name_rank(rel_lower: &str, query_lower: &str) -> Option<u8> {
    if query_lower.is_empty() {
        return None;
    }
    if query_lower.contains('/') {
        return rel_lower.contains(query_lower).then_some(3);
    }
    let name = rel_lower.rsplit('/').next().unwrap_or(rel_lower);
    if name == query_lower {
        Some(0)
    } else if name.starts_with(query_lower) {
        Some(1)
    } else if name.contains(query_lower) {
        Some(2)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_name_rank_orders_exact_prefix_substring() {
        assert_eq!(file_name_rank("src/main.rs", "main.rs"), Some(0));
        assert_eq!(file_name_rank("src/main.rs", "mai"), Some(1));
        assert_eq!(file_name_rank("src/main.rs", "ain"), Some(2));
        assert_eq!(file_name_rank("src/main.rs", "src"), None);
        assert_eq!(file_name_rank("src/main.rs", "src/ma"), Some(3));
    }

    fn row_text(buf: &Buffer, y: u16) -> String {
        (0..buf.area().width)
            .map(|x| buf[(x, y)].symbol().to_string())
            .collect()
    }

    #[test]
    fn mode_legend_explains_prompt_glyphs_and_tab() {
        let mut panel = SearchPanelState::new();
        let area = Rect::new(0, 0, 50, 8);
        let mut buf = Buffer::empty(area);
        panel.render(area, &mut buf, true);

        let legend = row_text(&buf, SearchPanelState::MODE_ROW as u16);
        assert!(legend.contains("> contents"), "legend: {legend:?}");
        assert!(legend.contains("@ file names"), "legend: {legend:?}");
        assert!(legend.contains("Tab: switch"), "legend: {legend:?}");
        assert!(row_text(&buf, 0).starts_with(" > "));

        // The active mode's label is the highlighted one.
        let reversed = |x: u16| {
            buf[(x, SearchPanelState::MODE_ROW as u16)]
                .modifier
                .contains(ratatui::style::Modifier::REVERSED)
        };
        assert!(reversed(1));
        assert!(!reversed(13));

        panel.toggle_mode();
        let mut buf = Buffer::empty(area);
        panel.render(area, &mut buf, true);
        assert!(row_text(&buf, 0).starts_with(" @ "));
        let reversed = |x: u16| {
            buf[(x, SearchPanelState::MODE_ROW as u16)]
                .modifier
                .contains(ratatui::style::Modifier::REVERSED)
        };
        assert!(!reversed(1));
        assert!(reversed(13));
    }

    #[test]
    fn mode_at_column_follows_the_legend() {
        assert_eq!(SearchPanelState::mode_at_column(0), Some(SearchMode::Content));
        assert_eq!(SearchPanelState::mode_at_column(11), Some(SearchMode::Content));
        assert_eq!(SearchPanelState::mode_at_column(12), Some(SearchMode::FileName));
        assert_eq!(SearchPanelState::mode_at_column(25), Some(SearchMode::FileName));
        assert_eq!(SearchPanelState::mode_at_column(26), None);
    }

    #[test]
    fn file_name_search_matches_names_not_contents() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src/panels")).unwrap();
        std::fs::write(root.join("src/panels/search.rs"), "fn search() {}").unwrap();
        std::fs::write(root.join("src/research_notes.md"), "").unwrap();
        std::fs::write(root.join("src/other.rs"), "search").unwrap();

        let mut panel = SearchPanelState::new();
        panel.mode = SearchMode::FileName;
        panel.search("Search", &[root], &[]);

        let paths: Vec<String> = panel
            .results
            .iter()
            .map(|r| rel_path_string(&r.path))
            .collect();
        assert_eq!(paths, vec!["src/panels/search.rs", "src/research_notes.md"]);
        assert!(panel.results.iter().all(|r| r.line_number == 0));

        panel.toggle_mode();
        panel.search("search", &[root], &[]);
        assert_eq!(
            panel.results.len(),
            2,
            "content mode hits search.rs and other.rs"
        );
    }

    #[test]
    fn results_carry_the_root_they_were_found_under() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        std::fs::write(a.path().join("alpha.rs"), "needle").unwrap();
        std::fs::write(b.path().join("beta.rs"), "needle").unwrap();

        let mut panel = SearchPanelState::new();
        panel.search("needle", &[a.path(), b.path()], &[]);
        let b_label = Path::new(b.path().file_name().unwrap());
        let beta = panel
            .results
            .iter()
            .find(|r| r.abs_path == b.path().join("beta.rs"))
            .expect("second-root match");
        assert_eq!(
            beta.path,
            b_label.join("beta.rs"),
            "prefixed with root folder name"
        );

        panel.mode = SearchMode::FileName;
        panel.search("beta", &[a.path(), b.path()], &[]);
        assert_eq!(panel.results[0].abs_path, b.path().join("beta.rs"));

        // A '/' query can name the root folder.
        let query = format!("{}/beta", b_label.to_str().unwrap());
        panel.search(&query, &[a.path(), b.path()], &[]);
        assert_eq!(panel.results.len(), 1);
    }

    #[test]
    fn single_root_results_have_no_folder_prefix() {
        let a = tempfile::tempdir().unwrap();
        std::fs::write(a.path().join("alpha.rs"), "needle").unwrap();

        let mut panel = SearchPanelState::new();
        panel.search("needle", &[a.path()], &[]);
        assert_eq!(panel.results[0].path, Path::new("alpha.rs"));
    }

    #[test]
    fn gitignored_folders_are_not_searched() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git2::Repository::init(root).unwrap();
        std::fs::write(root.join(".gitignore"), "tmp/\n").unwrap();
        std::fs::create_dir_all(root.join("tmp/deep")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("tmp/deep/needle.rs"), "needle").unwrap();
        std::fs::write(root.join("src/needle.rs"), "needle").unwrap();

        let mut panel = SearchPanelState::new();
        panel.mode = SearchMode::FileName;
        panel.search("needle", &[root], &[]);
        let paths: Vec<String> = panel
            .results
            .iter()
            .map(|r| rel_path_string(&r.path))
            .collect();
        assert_eq!(paths, vec!["src/needle.rs"]);

        panel.toggle_mode();
        panel.search("needle", &[root], &[]);
        assert_eq!(panel.results.len(), 1, "content search skips tmp/ too");
    }

    #[test]
    fn scope_limits_both_modes_to_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src/panels")).unwrap();
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::write(root.join("src/panels/needle.rs"), "needle").unwrap();
        std::fs::write(root.join("src/needle.rs"), "needle").unwrap();
        std::fs::write(root.join("docs/needle.md"), "needle").unwrap();

        let mut panel = SearchPanelState::new();
        assert!(panel.set_scope(Some(&root.join("src")), &[root]));
        let name = root.file_name().unwrap().to_str().unwrap();
        assert_eq!(panel.scope.as_ref().unwrap().label, format!("{name}/src/"));

        panel.search("needle", &[root], &[]);
        let mut paths: Vec<String> = panel
            .results
            .iter()
            .map(|r| rel_path_string(&r.path))
            .collect();
        paths.sort();
        assert_eq!(
            paths,
            vec!["src/needle.rs", "src/panels/needle.rs"],
            "workspace-relative paths, docs/ excluded"
        );

        panel.mode = SearchMode::FileName;
        panel.search("needle", &[root], &[]);
        assert_eq!(panel.results.len(), 2);

        assert!(panel.set_scope(None, &[root]));
        panel.search("needle", &[root], &[]);
        assert_eq!(panel.results.len(), 3, "same cached index, widened");
    }

    #[test]
    fn scope_on_the_only_root_is_the_whole_workspace() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let mut panel = SearchPanelState::new();
        assert!(!panel.set_scope(Some(a.path()), &[a.path()]));
        assert!(panel.scope.is_none());

        // In a multi-folder workspace a root is a real narrowing.
        assert!(panel.set_scope(Some(b.path()), &[a.path(), b.path()]));
        let name = b.path().file_name().unwrap().to_str().unwrap();
        assert_eq!(panel.scope.as_ref().unwrap().label, format!("{name}/"));
        assert!(!panel.set_scope(Some(b.path()), &[a.path(), b.path()]));

        // Outside every root: fall back to the whole workspace.
        let elsewhere = tempfile::tempdir().unwrap();
        assert!(panel.set_scope(Some(elsewhere.path()), &[a.path(), b.path()]));
        assert!(panel.scope.is_none());
    }

    fn file_tree(root: &Path, files: &[&str]) {
        for rel in files {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        }
    }

    #[test]
    fn files_named_matches_the_whole_name_and_leaves_the_search_alone() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        file_tree(root, &["b/mod.rs", "a/mod.rs", "a/x_mod.rs", "mod.rs"]);
        let mut panel = SearchPanelState::new();
        panel.mode = SearchMode::FileName;
        panel.search("x_mod", &[root], &[]);

        let mut found = |name: &str| -> Vec<PathBuf> {
            // The second root is inside the first: no file is listed twice.
            panel
                .files_named(OsStr::new(name), &[root, &root.join("a")], &[])
                .into_iter()
                .map(|hit| hit.abs_path)
                .collect()
        };
        let mut all = found("mod.rs");
        all.sort();
        assert_eq!(all, [root.join("a/mod.rs"), root.join("b/mod.rs"), root.join("mod.rs")]);
        assert!(found("od.rs").is_empty());

        assert_eq!(panel.query, "x_mod");
        assert_eq!(panel.results.len(), 1);
    }

    #[test]
    fn find_files_named_looks_everywhere_but_in_build_folders() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        file_tree(root, &["a/b/x.md", ".hidden/x.md", "target/x.md", ".git/x.md", "a/y.md"]);
        let far = std::time::Duration::from_secs(60);
        let folders = || vec![root.join("a"), root.to_path_buf()];
        let name = OsStr::new("x.md");

        let (hits, all) =
            find_files_named(name, folders(), &[&root.join("a")], Instant::now() + far);
        assert!(all);
        let mut shown: Vec<_> = hits.into_iter().map(|hit| hit.path).collect();
        shown.sort();
        // Under the workspace folder a path is relative to it.
        let mut want = vec![PathBuf::from("b/x.md"), root.join(".hidden/x.md")];
        want.sort();
        assert_eq!(shown, want);

        let (hits, all) = find_files_named(name, folders(), &[root], Instant::now());
        assert!(hits.is_empty());
        assert!(!all, "out of time");
    }

    #[test]
    fn display_path_names_the_folder_only_when_there_are_several() {
        let (a, b) = (Path::new("/w/a"), Path::new("/w/b"));
        let file = Path::new("/w/b/src/x.rs");
        assert_eq!(display_path(file, &[b]), Path::new("src/x.rs"));
        assert_eq!(display_path(file, &[a, b]), Path::new("b/src/x.rs"));
        assert_eq!(display_path(file, &[a]), file);
    }

    #[test]
    fn file_index_is_reused_until_invalidated() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("first.rs"), "").unwrap();

        let mut panel = SearchPanelState::new();
        panel.mode = SearchMode::FileName;
        panel.search(".rs", &[root], &[]);
        assert_eq!(panel.results.len(), 1);

        std::fs::write(root.join("second.rs"), "").unwrap();
        panel.search(".rs", &[root], &[]);
        assert_eq!(
            panel.results.len(),
            1,
            "cached index; no re-walk per keystroke"
        );

        panel.invalidate_file_index();
        panel.search(".rs", &[root], &[]);
        assert_eq!(panel.results.len(), 2);
    }
}
