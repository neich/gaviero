use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Quit,
    /// Esc: cancel / close / step back in the focused panel. Ctrl+Q stays
    /// the global quit; a panel never has to treat it as "back".
    Escape,
    ToggleFileTree,
    ToggleSidePanel,
    ToggleTerminal,
    NewTab,
    CycleTabForward,
    CycleTabBack,
    CloseTab,

    // Panel focus (Alt+1/2/3/4)
    FocusLeftPanel,
    FocusEditor,
    FocusSidePanel,
    FocusTerminal,

    // Left panel modes (Alt+E/F/C)
    SetLeftModeExplorer,
    SetLeftModeFind,
    SetLeftModeChanges,

    // Side panel modes (Alt+A/H/G/M/R/W/U)
    SetSideModeChat,
    /// Run a DSL script and follow its agents.
    SetSideModeSwarm,
    /// The project's prompt queue.
    SetSideModeQueue,
    /// Per-turn history panel.
    SetSideModeHistory,
    SetSideModeGit,
    /// Tier A / A4: memory inspection panel.
    SetSideModeMemory,
    /// Code graph document for the active file.
    SetSideModeGraph,
    /// Show the CODE GRAPH panel for the symbol under the editor cursor,
    /// keeping focus where it is.
    ShowSymbolGraph,

    // Editor actions
    InsertChar(char),
    Backspace,
    Delete,
    Enter,
    Tab,
    CursorUp,
    CursorDown,
    CursorLeft,
    CursorRight,
    WordLeft,
    WordRight,
    SelectLeft,
    SelectRight,
    SelectUp,
    SelectDown,
    SelectWordLeft,
    SelectWordRight,
    PageUp,
    PageDown,
    Home,
    End,
    Undo,
    Redo,
    Save,
    TogglePreview,
    DeleteLine,
    DuplicateLine,
    MoveLineUp,
    MoveLineDown,
    GoToLineEnd,
    DeleteToLineEnd,
    DeleteWordBack,
    FormatBuffer,
    CycleFormatLevel,
    ToggleWordWrap,
    /// Collapse/expand the innermost foldable block around the cursor.
    ToggleFold,
    /// Jump to the graph definition of the identifier under the cursor.
    GoToDefinition,
    /// Go back to where the last link in a markdown preview was followed from.
    LinkBack,
    /// Collapse every block, or expand all of them when any is collapsed.
    ToggleAllFolds,
    FindInBuffer,
    SearchInWorkspace,
    /// Next git merge-conflict region (editor) or file (Changes panel).
    NextConflict,
    /// Previous git merge-conflict region (editor) or file (Changes panel).
    PrevConflict,

    // Chat
    AltEnter,
    /// Toggle "auto-approve all permissions" for the next prompt only.
    ToggleAutoApprove,

    // Layout
    ToggleFullscreen,
    SwitchLayout(u8), // 0-5 via Alt+5..9 and Alt+0
    Rename,
    /// Grow the focused resizable panel (terminal split / chat input).
    /// Ctrl+Up — fallback for Alt+Up, which Windows Terminal consumes for
    /// pane navigation whenever the window has more than one pane.
    ResizePanelUp,
    /// Shrink the focused resizable panel. Ctrl+Down — see `ResizePanelUp`.
    ResizePanelDown,
    /// Horizontal resize step toward the left.
    /// Explorer: shrink. Side panel (agent chat): expand into the editor.
    /// Editor/Terminal: shrink explorer (grow editor from the left).
    /// Ctrl+Alt+Left — Alt+Left/Right are reserved for tmux/psmux windows.
    ResizePanelLeft,
    /// Horizontal resize step toward the right.
    /// Explorer: grow. Side panel (agent chat): shrink.
    /// Editor/Terminal: shrink side panel (grow editor from the right).
    /// Ctrl+Alt+Right — see `ResizePanelLeft`.
    ResizePanelRight,

    // Clipboard
    Copy,
    Cut,
    Paste,
    SelectAll,

    // Terminal tabs
    CloseTerminal,

    // No mapped action
    None,
}

pub struct Keymap;

impl Keymap {
    /// Resolve a key event to an action based on the current focus.
    ///
    /// The `--sessions` host takes these first (`session_host::keys::chord`),
    /// so under it they never reach gaviero: Alt+Left/Right,
    /// Alt+Shift+Left/Right, Alt+J/K, Alt+N, Alt+T, Ctrl+Alt+R, Alt+Q and
    /// Ctrl+Q. Keep new bindings off them (Ctrl+Q quits either way).
    pub fn resolve(key: &KeyEvent) -> Action {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);

        match key.code {
            // ── Global: Ctrl+letter ──────────────────────────────
            KeyCode::Char('q') if ctrl => Action::Quit,
            KeyCode::Char('b') if ctrl => Action::ToggleFileTree,
            KeyCode::Char('p') if ctrl => Action::ToggleSidePanel,
            KeyCode::Char('j') if ctrl => Action::ToggleTerminal,
            KeyCode::Char('t') if ctrl => Action::NewTab,
            KeyCode::Char('w') if ctrl => Action::CloseTab,
            KeyCode::Char('s') if ctrl => Action::Save,
            KeyCode::Char('f') if ctrl => Action::FindInBuffer,
            // Alt+Shift+Z fallback: NVIDIA's overlay registers plain Alt+Z
            // as a global hotkey (RegisterHotKey), so on machines where it
            // runs the terminal never receives the chord. Same pattern as
            // the Ctrl+Up/Down resize fallback below.
            KeyCode::Char('z') | KeyCode::Char('Z') if alt => Action::ToggleWordWrap,

            KeyCode::Char('z') if ctrl => Action::Undo,
            KeyCode::Char('y') if ctrl => Action::Redo,
            KeyCode::Char('c') if ctrl => Action::Copy,
            KeyCode::Char('x') if ctrl => Action::Cut,
            KeyCode::Char('v') if ctrl => Action::Paste,
            // Alt+V: clipboard paste that reaches the app even when the host
            // terminal intercepts Ctrl+V (Windows Terminal image clipboard).
            KeyCode::Char('v') | KeyCode::Char('V') if alt => Action::Paste,
            KeyCode::Char('a') if ctrl => Action::SelectAll,
            KeyCode::Char('k') if ctrl => Action::DeleteLine,
            KeyCode::Char('d') if ctrl => Action::DuplicateLine,
            KeyCode::Char('e') if ctrl => Action::GoToLineEnd,
            KeyCode::Char('h') if ctrl => Action::DeleteWordBack,

            // ── Panel focus: Alt+Number ──────────────────────────
            KeyCode::Char('1') if alt && !shift => Action::FocusLeftPanel,
            KeyCode::Char('2') if alt && !shift => Action::FocusEditor,
            KeyCode::Char('3') if alt && !shift => Action::FocusSidePanel,
            KeyCode::Char('4') if alt && !shift => Action::FocusTerminal,

            // ── Left panel modes: Alt+letter ─────────────────────
            KeyCode::Char('e') if alt => Action::SetLeftModeExplorer,
            KeyCode::Char('f') if alt => Action::SetLeftModeFind,
            KeyCode::Char('c') if alt => Action::SetLeftModeChanges,

            // ── Side panel modes: Alt+letter ─────────────────────
            KeyCode::Char('a') if alt => Action::SetSideModeChat,
            KeyCode::Char('w') if alt => Action::SetSideModeSwarm,
            KeyCode::Char('u') | KeyCode::Char('U') if alt => Action::SetSideModeQueue,
            KeyCode::Char('h') if alt => Action::SetSideModeHistory,
            // Alt+Shift+G fallback: another program can hold plain Alt+G as
            // a global hotkey (RegisterHotKey), and the terminal then never
            // receives it. Same pattern as Alt+Shift+Z.
            KeyCode::Char('g') | KeyCode::Char('G') if alt => Action::SetSideModeGit,
            KeyCode::Char('m') if alt => Action::SetSideModeMemory,
            // Alt+R: open / refresh the code graph panel (Alt+R was unbound).
            KeyCode::Char('r') | KeyCode::Char('R') if alt => Action::SetSideModeGraph,
            // Alt+S: code graph for the symbol under the cursor (Alt+I is
            // previous tab, Alt+F is Find).
            KeyCode::Char('s') | KeyCode::Char('S') if alt => Action::ShowSymbolGraph,
            // Alt+Y: toggle auto-approve permissions for next prompt
            KeyCode::Char('y') if alt => Action::ToggleAutoApprove,

            // ── Layout presets: Alt+5..9 and Alt+0 ───────────────
            // Unshifted digits with Alt: keyboard-layout independent, not
            // grabbed by any common DE, consistent with Alt+1..4 panel focus.
            // Alt+5=layout1, Alt+6=layout2, ..., Alt+9=layout5, Alt+0=layout6
            KeyCode::Char('5') if alt && !ctrl => Action::SwitchLayout(0),
            KeyCode::Char('6') if alt && !ctrl => Action::SwitchLayout(1),
            KeyCode::Char('7') if alt && !ctrl => Action::SwitchLayout(2),
            KeyCode::Char('8') if alt && !ctrl => Action::SwitchLayout(3),
            KeyCode::Char('9') if alt && !ctrl => Action::SwitchLayout(4),
            KeyCode::Char('0') if alt && !ctrl => Action::SwitchLayout(5),

            // ── Tab cycling: Alt+O/I ─────────────────────────────
            KeyCode::Char('o') if alt => Action::CycleTabForward,
            KeyCode::Char('i') if alt => Action::CycleTabBack,

            // ── Preview toggle ───────────────────────────────────
            // Uppercase variant for parity with Alt+Z: Alt+Shift+P stands
            // in wherever a host app claims the plain chord.
            KeyCode::Char('p') | KeyCode::Char('P') if alt => Action::TogglePreview,

            // ── F-keys ───────────────────────────────────────────
            KeyCode::F(2) => Action::Rename,
            KeyCode::F(3) => Action::SearchInWorkspace,
            KeyCode::F(4) => Action::ToggleTerminal,
            KeyCode::F(5) => Action::FormatBuffer,
            KeyCode::F(6) => Action::CycleFormatLevel,
            // Primary word-wrap chord: F-keys have dedicated CSI encodings
            // that survive every host layer on Windows and Linux, unlike
            // Alt+Z (globally registered by NVIDIA's overlay) and unlike
            // Alt/Shift chords that muxes and ConPTY re-encode.
            KeyCode::F(7) => Action::ToggleWordWrap,
            KeyCode::F(8) => Action::NextConflict,
            KeyCode::F(9) => Action::PrevConflict,
            // Code folding. The arrow in the gutter is the primary control;
            // F10 is the keyboard equivalent for the block under the cursor.
            KeyCode::F(10) if shift => Action::ToggleAllFolds,
            KeyCode::F(10) => Action::ToggleFold,
            KeyCode::F(11) => Action::ToggleFullscreen,
            // Go-to-definition. F12 has a dedicated CSI encoding that survives
            // host layers; Alt+. is the muscle-memory shortcut.
            KeyCode::F(12) => Action::GoToDefinition,
            KeyCode::Char('.') if alt => Action::GoToDefinition,
            // Alt+Left, the browser's "back", belongs to the session host and
            // tmux.
            KeyCode::Char('-') if alt => Action::LinkBack,

            // ── Tab character ────────────────────────────────────
            KeyCode::Tab => Action::Tab,

            // ── Horizontal panel resize: Ctrl+Alt+Left/Right ─────
            // Alt+Left/Right navigate tmux/psmux windows; plain Ctrl+arrows
            // are word motion. Ctrl+Alt passes through both host layers.
            KeyCode::Left if ctrl && alt && !shift => Action::ResizePanelLeft,
            KeyCode::Right if ctrl && alt && !shift => Action::ResizePanelRight,

            // ── Word movement: Ctrl+Arrow ────────────────────────
            KeyCode::Left if ctrl && shift => Action::SelectWordLeft,
            KeyCode::Right if ctrl && shift => Action::SelectWordRight,
            KeyCode::Left if ctrl => Action::WordLeft,
            KeyCode::Right if ctrl => Action::WordRight,

            // ── Line movement: Alt+Up/Down ───────────────────────
            KeyCode::Up if alt => Action::MoveLineUp,
            KeyCode::Down if alt => Action::MoveLineDown,

            // ── Panel resize fallback: Ctrl+Up/Down ──────────────
            // Alt+Up/Down also resize the terminal/chat panels, but host
            // terminals often steal Alt+arrows (Windows Terminal binds them
            // to pane navigation); Ctrl+arrows pass through everywhere.
            KeyCode::Up if ctrl && !shift => Action::ResizePanelUp,
            KeyCode::Down if ctrl && !shift => Action::ResizePanelDown,

            // ── Selection: Shift+Arrow ───────────────────────────
            KeyCode::Left if shift => Action::SelectLeft,
            KeyCode::Right if shift => Action::SelectRight,
            KeyCode::Up if shift => Action::SelectUp,
            KeyCode::Down if shift => Action::SelectDown,

            // ── Cursor movement ──────────────────────────────────
            KeyCode::Up => Action::CursorUp,
            KeyCode::Down => Action::CursorDown,
            KeyCode::Left => Action::CursorLeft,
            KeyCode::Right => Action::CursorRight,
            KeyCode::PageUp => Action::PageUp,
            KeyCode::PageDown => Action::PageDown,
            KeyCode::Home => Action::Home,
            KeyCode::End => Action::End,

            // ── Editing ──────────────────────────────────────────
            KeyCode::Backspace if ctrl => Action::DeleteWordBack,
            KeyCode::Delete if ctrl => Action::DeleteToLineEnd,
            KeyCode::Backspace => Action::Backspace,
            KeyCode::Delete => Action::Delete,
            KeyCode::Enter if alt => Action::AltEnter,
            KeyCode::Enter if shift => Action::AltEnter,
            KeyCode::Enter => Action::Enter,
            // AltGr text arrives here as a plain character: the reader
            // normalizes it (`platform::normalize_key`).
            KeyCode::Char(c) if !ctrl && !alt => Action::InsertChar(c),

            // Cancel / close / back in whatever has focus. Never escapes the
            // terminal: Esc belongs to the shell there.
            KeyCode::Esc => Action::Escape,

            _ => Action::None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn test_ctrl_q_quits() {
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Char('q'), KeyModifiers::CONTROL)),
            Action::Quit
        );
    }

    #[test]
    fn test_regular_char_inserts() {
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Char('a'), KeyModifiers::NONE)),
            Action::InsertChar('a')
        );
    }

    #[test]
    fn test_altgr_char_inserts() {
        // AltGr = CONTROL|ALT on Windows; the layout already resolved
        // the char (Spanish AltGr+2 = '@'), and normalization makes it text.
        let altgr = crate::platform::altgr_as_text(key(
            KeyCode::Char('@'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        ));
        assert_eq!(Keymap::resolve(&altgr), Action::InsertChar('@'));
    }

    #[test]
    fn test_escape_is_its_own_action() {
        assert_eq!(Keymap::resolve(&key(KeyCode::Esc, KeyModifiers::NONE)), Action::Escape);
    }

    #[test]
    fn test_ctrl_z_undoes() {
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Char('z'), KeyModifiers::CONTROL)),
            Action::Undo
        );
    }

    #[test]
    fn test_shift_arrow_selects() {
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Up, KeyModifiers::SHIFT)),
            Action::SelectUp
        );
    }

    #[test]
    fn test_ctrl_arrow_word_movement() {
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Left, KeyModifiers::CONTROL)),
            Action::WordLeft
        );
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Right, KeyModifiers::CONTROL)),
            Action::WordRight
        );
    }

    #[test]
    fn test_shift_arrow_selection() {
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Left, KeyModifiers::SHIFT)),
            Action::SelectLeft
        );
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Right, KeyModifiers::SHIFT)),
            Action::SelectRight
        );
    }

    #[test]
    fn alt_g_and_its_shifted_fallback_open_the_git_panel() {
        let shift_alt = KeyModifiers::ALT | KeyModifiers::SHIFT;
        assert_eq!(Keymap::resolve(&key(KeyCode::Char('g'), KeyModifiers::ALT)), Action::SetSideModeGit);
        assert_eq!(Keymap::resolve(&key(KeyCode::Char('G'), shift_alt)), Action::SetSideModeGit);
    }

    #[test]
    fn test_alt_number_focus() {
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Char('1'), KeyModifiers::ALT)),
            Action::FocusLeftPanel
        );
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Char('2'), KeyModifiers::ALT)),
            Action::FocusEditor
        );
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Char('3'), KeyModifiers::ALT)),
            Action::FocusSidePanel
        );
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Char('4'), KeyModifiers::ALT)),
            Action::FocusTerminal
        );
    }

    #[test]
    fn test_alt_letter_panel_modes() {
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Char('e'), KeyModifiers::ALT)),
            Action::SetLeftModeExplorer
        );
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Char('a'), KeyModifiers::ALT)),
            Action::SetSideModeChat
        );
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Char('h'), KeyModifiers::ALT)),
            Action::SetSideModeHistory
        );
        // Ctrl+H stays word-delete; Alt+W opens the swarm panel.
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Char('h'), KeyModifiers::CONTROL)),
            Action::DeleteWordBack
        );
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Char('w'), KeyModifiers::ALT)),
            Action::SetSideModeSwarm
        );
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Char('u'), KeyModifiers::ALT)),
            Action::SetSideModeQueue
        );
    }

    #[test]
    fn test_alt_shift_fallbacks_wrap_and_preview() {
        // Plain chords.
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Char('z'), KeyModifiers::ALT)),
            Action::ToggleWordWrap
        );
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Char('p'), KeyModifiers::ALT)),
            Action::TogglePreview
        );
        // Shifted fallbacks: Windows reports Char('Z') + ALT|SHIFT, the
        // Unix ESC-prefix path reports Char('Z') + ALT only.
        assert_eq!(
            Keymap::resolve(&key(
                KeyCode::Char('Z'),
                KeyModifiers::ALT | KeyModifiers::SHIFT
            )),
            Action::ToggleWordWrap
        );
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Char('Z'), KeyModifiers::ALT)),
            Action::ToggleWordWrap
        );
        assert_eq!(
            Keymap::resolve(&key(
                KeyCode::Char('P'),
                KeyModifiers::ALT | KeyModifiers::SHIFT
            )),
            Action::TogglePreview
        );
        // Ctrl+Z must stay Undo — the uppercase arms are alt-only.
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Char('z'), KeyModifiers::CONTROL)),
            Action::Undo
        );
    }

    #[test]
    fn test_ctrl_j_toggle_terminal() {
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Char('j'), KeyModifiers::CONTROL)),
            Action::ToggleTerminal
        );
    }

    #[test]
    fn test_f7_toggles_word_wrap() {
        assert_eq!(
            Keymap::resolve(&key(KeyCode::F(7), KeyModifiers::NONE)),
            Action::ToggleWordWrap
        );
    }

    #[test]
    fn test_f10_folds_block_and_shift_f10_folds_all() {
        assert_eq!(
            Keymap::resolve(&key(KeyCode::F(10), KeyModifiers::NONE)),
            Action::ToggleFold
        );
        assert_eq!(
            Keymap::resolve(&key(KeyCode::F(10), KeyModifiers::SHIFT)),
            Action::ToggleAllFolds
        );
    }

    #[test]
    fn test_f8_f9_conflict_navigation() {
        assert_eq!(
            Keymap::resolve(&key(KeyCode::F(8), KeyModifiers::NONE)),
            Action::NextConflict
        );
        assert_eq!(
            Keymap::resolve(&key(KeyCode::F(9), KeyModifiers::NONE)),
            Action::PrevConflict
        );
    }

    #[test]
    fn test_layout_preset_alt_digit() {
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Char('5'), KeyModifiers::ALT)),
            Action::SwitchLayout(0)
        );
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Char('9'), KeyModifiers::ALT)),
            Action::SwitchLayout(4)
        );
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Char('0'), KeyModifiers::ALT)),
            Action::SwitchLayout(5)
        );
        // Must not fire without Alt
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Char('5'), KeyModifiers::NONE)),
            Action::InsertChar('5')
        );
    }

    #[test]
    fn test_ctrl_alt_arrow_resizes_horizontal_panels() {
        let ctrl_alt = KeyModifiers::CONTROL | KeyModifiers::ALT;
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Left, ctrl_alt)),
            Action::ResizePanelLeft
        );
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Right, ctrl_alt)),
            Action::ResizePanelRight
        );
        // Ctrl alone stays word motion; Alt alone is not a horizontal resize.
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Left, KeyModifiers::CONTROL)),
            Action::WordLeft
        );
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Left, KeyModifiers::ALT)),
            Action::CursorLeft
        );
    }

    #[test]
    fn test_go_to_definition_bindings() {
        assert_eq!(
            Keymap::resolve(&key(KeyCode::F(12), KeyModifiers::NONE)),
            Action::GoToDefinition
        );
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Char('.'), KeyModifiers::ALT)),
            Action::GoToDefinition
        );
        // A bare '.' is still text.
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Char('.'), KeyModifiers::NONE)),
            Action::InsertChar('.')
        );
    }

    #[test]
    fn alt_minus_goes_back_from_a_link() {
        let minus = |modifiers| Keymap::resolve(&key(KeyCode::Char('-'), modifiers));
        assert_eq!(minus(KeyModifiers::ALT), Action::LinkBack);
        assert_eq!(minus(KeyModifiers::NONE), Action::InsertChar('-'));
    }

    #[test]
    fn alt_r_opens_the_code_graph_panel() {
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Char('r'), KeyModifiers::ALT)),
            Action::SetSideModeGraph
        );
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Char('R'), KeyModifiers::ALT)),
            Action::SetSideModeGraph
        );
        // A bare 'r' is still text (it is the panel's refresh key).
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Char('r'), KeyModifiers::NONE)),
            Action::InsertChar('r')
        );
    }

    #[test]
    fn alt_s_shows_the_symbol_graph() {
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Char('s'), KeyModifiers::ALT)),
            Action::ShowSymbolGraph
        );
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Char('S'), KeyModifiers::ALT)),
            Action::ShowSymbolGraph
        );
        // Ctrl+S stays Save.
        assert_eq!(
            Keymap::resolve(&key(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            Action::Save
        );
    }
}
