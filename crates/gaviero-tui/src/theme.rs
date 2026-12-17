use anyhow::{Context, Result};
use ratatui::style::{Color, Modifier, Style};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::Path;

// ── UI Color & Number Constants ──────────────────────────────────
// Centralized values used across all panels. Change here to retheme.
// Not all are referenced yet — panels are being migrated incrementally.

/// Dark panel background.
pub const PANEL_BG: Color = Color::Rgb(30, 33, 40);
/// Editor current line highlight.
pub const CURRENT_LINE_BG: Color = Color::Rgb(55, 60, 70);
/// Text selection background.
pub const SELECTION_BG: Color = Color::Rgb(77, 120, 204);
/// Search match highlight.
pub const SEARCH_HIGHLIGHT_BG: Color = Color::Rgb(120, 90, 30);
/// Focused panel border / accent.
pub const FOCUS_BORDER: Color = Color::Rgb(97, 175, 239);
/// Unfocused panel border (same value as TEXT_DIM; reserved for semantic use).
#[allow(unused)]
pub const UNFOCUS_BORDER: Color = Color::Rgb(99, 109, 131);
/// Default foreground text.
pub const TEXT_FG: Color = Color::Rgb(171, 178, 191);
/// Dimmed / secondary text.
pub const TEXT_DIM: Color = Color::Rgb(99, 109, 131);
/// Bright foreground text (headings, titles).
pub const TEXT_BRIGHT: Color = Color::Rgb(215, 218, 224);
/// Accent color (links, keywords in UI).
pub const ACCENT: Color = Color::Rgb(97, 175, 239);
/// Warning / info color (yellow).
pub const WARNING: Color = Color::Rgb(229, 192, 123);
/// Success color (green).
pub const SUCCESS: Color = Color::Rgb(80, 200, 80);
/// Error color (red).
pub const ERROR: Color = Color::Rgb(220, 80, 80);
/// Diff added line background (used by diff_overlay).
#[allow(unused)]
pub const DIFF_ADDED_BG: Color = Color::Rgb(40, 65, 42);
/// Diff added line (accepted) background.
#[allow(unused)]
pub const DIFF_ADDED_ACCEPTED_BG: Color = Color::Rgb(45, 74, 48);
/// Diff removed line background (used by diff_overlay).
#[allow(unused)]
pub const DIFF_REMOVED_BG: Color = Color::Rgb(65, 40, 40);
/// Diff removed line (rejected/crossed) background.
#[allow(unused)]
pub const DIFF_REMOVED_REJECTED_BG: Color = Color::Rgb(55, 45, 45);
/// Tab bar background.
pub const TAB_BG: Color = Color::Rgb(36, 40, 47);
/// Input field background.
pub const INPUT_BG: Color = Color::Rgb(44, 49, 58);
/// Browse mode / highlighted message background.
pub const BROWSE_BG: Color = Color::Rgb(55, 62, 75);
/// Tool call / muted label text.
pub const TOOL_DIM: Color = Color::Rgb(127, 132, 142);
/// Reasoning / thinking text (lighter to emphasize chain-of-thought).
pub const REASONING_FG: Color = Color::Rgb(190, 185, 210);
/// Code / string literal green.
pub const CODE_GREEN: Color = Color::Rgb(152, 195, 121);
/// Subtle border / rule color.
pub const BORDER_DIM: Color = Color::Rgb(75, 82, 99);
/// Dark subtle background for panels.
pub const DARK_BG: Color = Color::Rgb(60, 65, 75);
/// Cyan for special markers (file proposals, info).
pub const INFO_CYAN: Color = Color::Rgb(86, 182, 194);
/// Property / struct field red.
pub const PROPERTY_RED: Color = Color::Rgb(224, 108, 117);
/// Image attachment badge background.
pub const IMAGE_BADGE_BG: Color = Color::Rgb(80, 60, 100);
/// Badge / tag background.
pub const BADGE_BG: Color = Color::Rgb(60, 68, 80);
/// Code block dark background.
pub const CODE_BLOCK_BG: Color = Color::Rgb(40, 44, 52);
/// Diff added line foreground background (subtle green).
pub const DIFF_ADD_LINE_BG: Color = Color::Rgb(30, 50, 30);
/// Diff removed line foreground background (subtle red).
pub const DIFF_REM_LINE_BG: Color = Color::Rgb(50, 30, 30);
/// Merge conflict: ours (current branch) section background.
pub const CONFLICT_OURS_BG: Color = Color::Rgb(45, 55, 75);
/// Merge conflict: theirs (incoming) section background.
pub const CONFLICT_THEIRS_BG: Color = Color::Rgb(55, 45, 65);
/// Merge conflict: marker line background.
pub const CONFLICT_MARKER_BG: Color = Color::Rgb(70, 55, 35);
/// Numeric / constant orange.
pub const NUMERIC_ORANGE: Color = Color::Rgb(209, 154, 102);
/// Focused list-item selection background.
pub const FOCUSED_SELECTION_BG: Color = Color::Rgb(55, 100, 180);
/// Terminal cursor foreground (inverted).
pub const CURSOR_INVERT_FG: Color = Color::Black;
/// Selected item bright text.
pub const SELECTED_BRIGHT: Color = Color::White;
/// Focused panel header bright foreground.
pub const PANEL_HEADER_FOCUSED_FG: Color = Color::Rgb(230, 235, 245);
/// Unfocused panel header dimmed foreground.
pub const PANEL_HEADER_UNFOCUSED_FG: Color = Color::Rgb(120, 128, 145);
/// Editor header background when the active buffer is a read-only diff view.
pub const DIFF_VIEW_HEADER_BG: Color = Color::Rgb(214, 134, 50);
/// Editor header foreground for diff-view headers (paired with the orange bg).
pub const DIFF_VIEW_HEADER_FG: Color = Color::Black;

// ── Magic Number Constants ──────────────────────────────────────

/// Crossterm event poll timeout in milliseconds.
pub const CROSSTERM_POLL_MS: u64 = 50;
/// UI tick interval in milliseconds (~30fps).
pub const TICK_INTERVAL_MS: u64 = 33;
/// Max gap between key events still treated as one pasted burst on Windows.
/// Console paste injects events back-to-back (sub-millisecond), but so does
/// the console input buffer when it hands over keys typed while the UI thread
/// was busy — the gap alone never proves a paste, which is why the raw path
/// also requires `RAW_PASTE_MIN_CHARS`.
pub const PASTE_BURST_MS: u64 = 5;
/// Gap the Windows reader waits out when a burst stops mid mouse report
/// (`[<35;106`). Ending the burst at `PASTE_BURST_MS` there loses the event —
/// a dropped press/release leaves clicks and drags half-done.
pub const MOUSE_REPORT_SPLIT_MS: u64 = 50;
/// Minimum characters in a raw (non-bracketed) Windows key burst before it is
/// rewritten as a single `Event::Paste`. Typing rolls and key auto-repeat
/// deliver several characters in one batch; shorter bursts are replayed as
/// individual keys, which types the same text without arming the paste
/// debounce and settle windows.
pub const RAW_PASTE_MIN_CHARS: usize = 16;
/// Interval for re-asserting VT mouse passthrough to the host terminal.
/// A multiplexer between gaviero and the terminal keeps its own per-pane
/// record of the requested mouse modes and can lose it without gaviero
/// noticing (pane respawn / vt100 reset; psmux gates click forwarding on
/// it). Re-writing the enable sequences is idempotent, so a short interval
/// is safe; 24 bytes every 2 s is negligible next to frame output.
#[cfg(windows)]
pub const VT_MOUSE_REASSERT_MS: u64 = 2000;
/// Off Windows only the bracketed-paste request is written again, and an idle
/// gaviero writes nothing else. Over SSH that decides when the remote `sshd`
/// notices that the client vanished without a goodbye, and with that how long
/// gaviero stays behind there:
/// - it must write now and then: without `ClientAliveInterval`, `sshd` finds
///   out only when TCP gives up on something it sent;
/// - it must stay quiet in between: `sshd` checks on the client only after
///   `ClientAliveInterval` seconds (15 to 60, usually) without any output, so
///   a write every 2 s switched that check off.
#[cfg(not(windows))]
pub const VT_MOUSE_REASSERT_MS: u64 = 60_000;

/// How long mouse reporting stays off after a Ctrl+wheel reaches gaviero,
/// so the host terminal can zoom its font (`App::begin_zoom_passthrough`).
/// Each resize inside the window — a zoom step changes the cell grid —
/// pushes the end out by the same amount, so continuous zooming is not cut.
pub const ZOOM_PASSTHROUGH_MS: u64 = 1500;
/// Default number of messages to keep on /compact.
pub const DEFAULT_COMPACT_KEEP: usize = 6;
/// Terminal resize step (percentage per key press).
pub const TERMINAL_RESIZE_STEP: u16 = 5;
/// Terminal maximum split percentage.
pub const TERMINAL_MAX_PERCENT: u16 = 80;
/// Terminal minimum split percentage.
pub const TERMINAL_MIN_PERCENT: u16 = 10;
/// Terminal split percentage used when neither session state nor settings set
/// one. Mirrors the `panels.terminal.splitPercent` built-in default.
pub const TERMINAL_DEFAULT_PERCENT: u16 = 30;
/// Horizontal panel resize step (columns per Ctrl+Alt+Left/Right).
pub const PANEL_WIDTH_RESIZE_STEP: u16 = 5;
/// Explorer (file tree) minimum width in columns.
pub const FILE_TREE_MIN_WIDTH: u16 = 12;
/// Explorer width used when neither session state nor settings set one.
/// Mirrors the `panels.fileTree.width` built-in default.
pub const FILE_TREE_DEFAULT_WIDTH: u16 = 30;
/// Side panel (agent chat / swarm / git / memory) minimum width.
pub const SIDE_PANEL_MIN_WIDTH: u16 = 20;
/// Side-panel width used when neither session state nor settings set one.
/// Mirrors the `panels.sidePanel.width` built-in default.
pub const SIDE_PANEL_DEFAULT_WIDTH: u16 = 40;
/// Editor pane must keep at least this many columns after a horizontal resize.
/// Explorer and side panel have no maximum: they grow until the editor and the
/// opposite panel are both at their minimums.
pub const EDITOR_MIN_WIDTH: u16 = 20;
/// Diff viewer page-scroll lines.
pub const DIFF_PAGE_SCROLL: usize = 10;
/// Mouse scroll delta (lines per wheel event).
pub const MOUSE_SCROLL_DELTA: usize = 3;
/// Diff gutter width (columns).
pub const DIFF_GUTTER_WIDTH: u16 = 5;
/// Status message display duration (seconds).
pub const STATUS_MESSAGE_DURATION_SECS: u64 = 3;

#[derive(Debug, Deserialize)]
struct ThemeFile {
    #[serde(default)]
    highlights: HashMap<String, StyleDef>,
    #[serde(default)]
    ui: HashMap<String, StyleDef>,
}

#[derive(Debug, Deserialize)]
struct StyleDef {
    fg: Option<String>,
    bg: Option<String>,
    #[serde(default)]
    bold: bool,
    #[serde(default)]
    italic: bool,
    #[serde(default)]
    underline: bool,
}

#[derive(Debug)]
pub struct Theme {
    highlights: HashMap<String, Style>,
    ui: HashMap<String, Style>,
}

impl Theme {
    pub fn load(path: &Path) -> Result<Self> {
        let content = std::fs::read_to_string(path).context("reading theme file")?;
        let file: ThemeFile = toml::from_str(&content).context("parsing theme file")?;

        let highlights = file
            .highlights
            .into_iter()
            .map(|(k, v)| (k, style_from_def(&v)))
            .collect();

        let ui = file
            .ui
            .into_iter()
            .map(|(k, v)| (k, style_from_def(&v)))
            .collect();

        Ok(Self { highlights, ui })
    }

    /// Get the style for a highlight group, with dot-notation fallback.
    /// E.g., `keyword.function` falls back to `keyword` if no exact match.
    pub fn highlight_style(&self, group: &str) -> Option<Style> {
        if let Some(style) = self.highlights.get(group) {
            return Some(*style);
        }
        // Fallback: strip last segment
        if let Some(dot_pos) = group.rfind('.') {
            return self.highlight_style(&group[..dot_pos]);
        }
        None
    }

    /// Get a UI style by name.
    pub fn ui_style(&self, name: &str) -> Style {
        self.ui.get(name).copied().unwrap_or_default()
    }

    /// Default text style.
    pub fn default_style(&self) -> Style {
        Style::default().fg(Color::Rgb(171, 178, 191)) // #abb2bf
    }

    /// Create a built-in default theme (used when no theme file is found).
    pub fn builtin_default() -> Self {
        // Colors chosen to work on dark gray terminal backgrounds (~40-65 range).
        // Foreground colors are bright enough for contrast; background colors
        // are either omitted (inherit terminal bg) or high enough to stand out.
        let mut highlights = HashMap::new();
        highlights.insert(
            "comment".into(),
            Style::default().fg(Color::Rgb(127, 132, 142)),
        );
        highlights.insert(
            "string".into(),
            Style::default().fg(Color::Rgb(152, 195, 121)),
        );
        highlights.insert(
            "string.special.key".into(),
            Style::default().fg(Color::Rgb(224, 108, 117)),
        );
        highlights.insert(
            "constant.numeric".into(),
            Style::default().fg(Color::Rgb(209, 154, 102)),
        );
        highlights.insert(
            "constant.builtin".into(),
            Style::default()
                .fg(Color::Rgb(209, 154, 102))
                .add_modifier(Modifier::BOLD),
        );
        highlights.insert(
            "keyword".into(),
            Style::default().fg(Color::Rgb(198, 120, 221)),
        );
        highlights.insert(
            "keyword.function".into(),
            Style::default().fg(Color::Rgb(198, 120, 221)),
        );
        highlights.insert(
            "function".into(),
            Style::default().fg(Color::Rgb(97, 175, 239)),
        );
        highlights.insert(
            "function.call".into(),
            Style::default().fg(Color::Rgb(97, 175, 239)),
        );
        highlights.insert(
            "type".into(),
            Style::default().fg(Color::Rgb(229, 192, 123)),
        );
        highlights.insert(
            "variable".into(),
            Style::default().fg(Color::Rgb(171, 178, 191)),
        );
        highlights.insert(
            "number".into(),
            Style::default().fg(Color::Rgb(209, 154, 102)),
        );
        highlights.insert(
            "property".into(),
            Style::default().fg(Color::Rgb(224, 108, 117)),
        );
        highlights.insert(
            "operator".into(),
            Style::default().fg(Color::Rgb(200, 204, 212)),
        );
        highlights.insert(
            "punctuation".into(),
            Style::default().fg(Color::Rgb(157, 165, 180)),
        );
        // Markdown
        highlights.insert(
            "markup.heading".into(),
            Style::default()
                .fg(Color::Rgb(97, 175, 239))
                .add_modifier(Modifier::BOLD),
        );
        highlights.insert(
            "markup.bold".into(),
            Style::default()
                .fg(Color::Rgb(229, 192, 123))
                .add_modifier(Modifier::BOLD),
        );
        highlights.insert(
            "markup.italic".into(),
            Style::default().fg(Color::Rgb(198, 120, 221)),
        );
        highlights.insert(
            "markup.link".into(),
            Style::default().fg(Color::Rgb(97, 175, 239)),
        );
        highlights.insert(
            "markup.link.url".into(),
            Style::default().fg(Color::Rgb(152, 195, 121)),
        );
        highlights.insert(
            "markup.code".into(),
            Style::default().fg(Color::Rgb(152, 195, 121)),
        );
        highlights.insert(
            "markup.code.block".into(),
            Style::default().fg(Color::Rgb(127, 132, 142)),
        );
        highlights.insert(
            "markup.list".into(),
            Style::default().fg(Color::Rgb(209, 154, 102)),
        );
        highlights.insert(
            "markup.quote".into(),
            Style::default().fg(Color::Rgb(127, 132, 142)),
        );

        let mut ui = HashMap::new();
        ui.insert(
            "line_number".into(),
            Style::default().fg(Color::Rgb(99, 109, 131)),
        );
        ui.insert(
            "line_number.active".into(),
            Style::default().fg(Color::Rgb(171, 178, 191)),
        );
        ui.insert(
            "cursor".into(),
            Style::default().bg(Color::Rgb(82, 139, 255)),
        );
        ui.insert(
            "selection".into(),
            Style::default().bg(Color::Rgb(77, 120, 204)),
        );
        ui.insert(
            "diff.added".into(),
            Style::default().bg(Color::Rgb(45, 74, 48)),
        );
        ui.insert(
            "diff.removed".into(),
            Style::default().bg(Color::Rgb(74, 45, 45)),
        );
        ui.insert(
            "status_bar".into(),
            Style::default()
                .fg(Color::Rgb(215, 218, 224))
                .bg(Color::Rgb(44, 49, 58)),
        );

        Self { highlights, ui }
    }
}

fn style_from_def(def: &StyleDef) -> Style {
    let mut style = Style::default();
    if let Some(fg) = &def.fg
        && let Some(color) = parse_hex_color(fg)
    {
        style = style.fg(color);
    }
    if let Some(bg) = &def.bg
        && let Some(color) = parse_hex_color(bg)
    {
        style = style.bg(color);
    }
    if def.bold {
        style = style.add_modifier(Modifier::BOLD);
    }
    if def.italic {
        style = style.add_modifier(Modifier::ITALIC);
    }
    if def.underline {
        style = style.add_modifier(Modifier::UNDERLINED);
    }
    style
}

fn parse_hex_color(hex: &str) -> Option<Color> {
    let hex = hex.strip_prefix('#')?;
    if hex.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some(Color::Rgb(r, g, b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_builtin_default() {
        let theme = Theme::builtin_default();
        assert!(theme.highlight_style("comment").is_some());
        assert!(theme.highlight_style("keyword").is_some());
        assert!(theme.highlight_style("keyword.function").is_some());
    }

    #[test]
    fn test_highlight_fallback() {
        let theme = Theme::builtin_default();
        // "keyword.control" should fall back to "keyword"
        let kw_style = theme.highlight_style("keyword").unwrap();
        let ctrl_style = theme.highlight_style("keyword.control").unwrap();
        assert_eq!(kw_style, ctrl_style);
    }

    #[test]
    fn test_parse_hex_color() {
        assert_eq!(parse_hex_color("#ff0000"), Some(Color::Rgb(255, 0, 0)));
        assert_eq!(parse_hex_color("#00ff00"), Some(Color::Rgb(0, 255, 0)));
        assert_eq!(parse_hex_color("invalid"), None);
    }

    #[test]
    fn test_load_theme_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.toml");
        std::fs::write(
            &path,
            r##"
[highlights]
"comment" = { fg = "#6a737d", italic = true }
"keyword" = { fg = "#c678dd" }

[ui]
"status_bar" = { fg = "#abb2bf", bg = "#21252b" }
"##,
        )
        .unwrap();

        let theme = Theme::load(&path).unwrap();
        assert!(theme.highlight_style("comment").is_some());
        assert!(theme.highlight_style("keyword").is_some());
    }
}
