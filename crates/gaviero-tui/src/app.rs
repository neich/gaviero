use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;

use crossterm::event::{MouseButton, MouseEventKind};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};

use crate::editor::buffer::Buffer;
use crate::editor::diff_overlay::{self, DiffReviewState};
use crate::editor::highlight::{HighlightConfig, load_highlight_config};
use crate::editor::preview_fold::{HeadingKey, RenderedHeading};
use crate::editor::view::EditorView;
use crate::event::Event;
use crate::keymap::Action;
use crate::panels::agent_chat::AgentChatState;
use crate::panels::file_tree::FileTreeState;
use crate::panels::status_bar::StatusBar;
use crate::theme::{self, Theme};
use crate::widgets::tabs::TabBar;

use gaviero_core::memory::WriterHandle;
use gaviero_core::path_pattern::Pattern;
use gaviero_core::session_state::{self, SessionState, TabState};
use gaviero_core::types::WriteProposal;
use gaviero_core::workspace::Workspace;
use gaviero_core::write_gate::{WriteGatePipeline, WriteMode};

mod agent_writes;
mod auto_consolidate;
mod chat_memory;
mod close_chat;
mod commands;
pub(crate) mod completion;
mod controller;
mod editing;
pub(crate) mod egress;
mod file_paste;
mod instance_status;
pub(crate) mod key_route;
mod layout;
mod left_panel;
pub(crate) mod llamacpp_models;
mod nav;
mod observers;
pub(crate) mod projection;
mod queue_run;
pub(crate) mod remote;
pub(crate) mod remote_files;
pub(crate) mod remote_names;
pub(crate) mod remote_setup;
mod remote_status;
pub(crate) mod render;
mod restart;
mod review;
mod settings_overlay;
pub(crate) mod session;
mod side_panel;
mod state;
mod swarm_run;
mod turn_check;
mod turn_review;

#[cfg(test)]
#[path = "pictures/app_tests.rs"]
mod picture_tests;

pub(crate) use self::turn_review::write_hook_files;
use self::observers::{TuiAcpObserver, TuiWriteGateObserver};
use self::state::{
    BatchReviewState, BulkOpState, ChangesEntry, ChangesState, CodexTrustDialog,
    DiffHighlightCache, DiskConflictDialog, DiffKind, Focus, LayoutAreas, LayoutPreset, LeftPanelMode,
    MarkdownPreviewMode, MoveState, PanelVisibility, ReviewProposal, ScrollbarTarget,
    SettingsErrorDialog, SidePanelMode, SyntaxErrorDialog, TreeDialog, TreeDialogKind,
    build_simple_diff,
};

// ── Constants ────────────────────────────────────────────────────

/// Gutter column width used for mouse hit-testing in diff review mode.
const DIFF_GUTTER_WIDTH: u16 = 5;

/// One git repo + its display name (workspace folder name).
pub struct GitRepoEntry {
    pub name: String,
    /// Canonical working directory — the key for routing a file to the
    /// repository that owns it (`App::git_repo_for_path`).
    pub workdir: std::path::PathBuf,
    pub repo: gaviero_core::git::GitRepo,
}

/// Per-conversation handle for an in-flight chat turn. The cancel token is
/// the primary signal — `cancel_agent` fires it and the session shuts down
/// transactionally (kill subprocess, run revert path). The JoinHandle is
/// kept around only so the App can `abort()` it on shutdown if it never
/// completes; routine cancel does not call `abort()` because that would
/// race the task's revert path.
pub struct AcpTaskHandle {
    pub join: tokio::task::JoinHandle<()>,
    pub cancel: CancellationToken,
}

/// A cached outline-token estimate for the status bar's `ctx:` readout.
///
/// Keyed by snapshot identity rather than `GraphService::stats()`: the startup
/// scan bumps `full_scans` before it publishes, so a generation key could pair
/// the new generation with the old map and stay stale. A `Weak` keeps the
/// allocation (not the map) alive, so a freed snapshot's address cannot be
/// reused by its successor, and the map itself is still freed by the writer.
struct OutlineEstimate {
    root: std::path::PathBuf,
    map: std::sync::Weak<gaviero_core::repo_map::RepoMap>,
    budget: usize,
    tokens: usize,
}

impl OutlineEstimate {
    fn matches(&self, root: &Path, map: &Arc<gaviero_core::repo_map::RepoMap>, budget: usize) -> bool {
        self.budget == budget && self.root == root && std::ptr::eq(self.map.as_ptr(), Arc::as_ptr(map))
    }
}

// ── App ──────────────────────────────────────────────────────────

pub struct App {
    pub workspace: Workspace,
    pub buffers: Vec<Buffer>,
    pub active_buffer: usize,
    pub file_tree: FileTreeState,
    pub search_panel: crate::panels::search::SearchPanelState,
    /// Paths behind the `@` popups and path fields, reused between keys.
    pub(crate) completion_list: completion::CompletionList,
    pub left_panel: LeftPanelMode,
    pub side_panel: SidePanelMode,
    pub focus: Focus,
    pub panel_visible: PanelVisibility,
    pub should_quit: bool,
    /// When true, a quit-confirmation dialog is shown (unsaved files or active agents).
    quit_confirm: bool,
    /// The chat (conversation id) the close question asks about, while it is open.
    close_chat_confirm: Option<String>,
    /// Codex MCP trust prompt. `Some` while the user must answer the
    /// one-time consent modal before a pending codex chat turn proceeds.
    pub(crate) codex_trust_dialog: Option<CodexTrustDialog>,
    /// Settings-parse-error prompt. `Some` from startup until the user
    /// quits or continues; captures every key and mouse event meanwhile.
    pub(crate) settings_error_dialog: Option<SettingsErrorDialog>,
    /// Save-time syntax warning. `Some` after a save whose content the
    /// tree-sitter grammar rejected; any key dismisses it.
    pub(crate) syntax_error_dialog: Option<SyntaxErrorDialog>,
    /// DISK CONFLICT question: open buffers with unsaved edits whose file
    /// changed on disk. `Some` until each has been answered.
    pub(crate) disk_conflict: Option<DiskConflictDialog>,
    /// When true, the main loop should call `terminal.clear()` before the next draw
    /// to force a full redraw and fix any terminal state corruption.
    /// Reserved for cases where the real terminal diverged from ratatui's model
    /// (resize, mux reattach, external writes to the screen). Never set it for
    /// in-app state changes like buffer/tab switches — the diffed draw handles
    /// those, and `terminal.clear()` causes a visible blank-then-repaint flash.
    pub needs_full_redraw: bool,
    #[allow(dead_code)]
    pub event_tx: mpsc::UnboundedSender<Event>,
    pub theme: Theme,
    highlight_configs: HashMap<String, HighlightConfig>,
    indent_query_cache: gaviero_core::indent::config::IndentQueryCache,
    layout: LayoutAreas,

    // Configurable panel sizes. These are the *live* values; they are read
    // back from the workspace's `panels.*.width` settings as the initial
    // default and then persisted per-session in `state.json` (see
    // `app/session.rs`), which is the single source of truth between runs.
    file_tree_width: u16,
    side_panel_width: u16,
    terminal_split_percent: u16,

    // Layout presets (0-9) and fullscreen toggle
    layout_presets: Vec<LayoutPreset>,
    active_preset: Option<usize>,
    fullscreen_panel: Option<Focus>,
    /// Saved visibility before fullscreen toggle.
    pre_fullscreen: Option<PanelVisibility>,

    // Clipboard (system + internal fallback)
    clipboard: Option<arboard::Clipboard>,
    internal_clipboard: String,

    // Mouse state
    mouse_dragging: bool,
    scrollbar_dragging: Option<ScrollbarTarget>,
    last_click: Option<(u16, u16, std::time::Instant)>, // (col, row, time) for double-click
    /// Explorer entry clicked last and when, for double-click on a file.
    last_tree_click: Option<(std::path::PathBuf, std::time::Instant)>,

    // Transient status message (shown for a few seconds, then cleared)
    status_message: Option<(String, std::time::Instant)>,

    /// Highlighted status-bar banner for the latest agent milestone — turn
    /// finished, or blocked on a permission / question (8s TTL). The
    /// [`NotifyEvent`](crate::notify::NotifyEvent) picks the glyph and colour.
    agent_notice_banner: Option<(String, std::time::Instant, crate::notify::NotifyEvent)>,

    /// Whether the host terminal window currently has OS focus.
    terminal_has_focus: bool,

    // File tree dialog (new file/folder, rename, delete)
    tree_dialog: Option<TreeDialog>,
    // File move state (multi-step: select source → select dest → confirm)
    move_state: Option<MoveState>,
    // Bulk operation state (delete / move multiple selected files)
    pub bulk_op_state: Option<BulkOpState>,

    // Editor find bar (Ctrl+F)
    pub find_bar_active: bool,
    pub find_input: crate::widgets::text_input::TextInput,

    // Markdown preview (Alt+P cycles Off → Split → PreviewOnly).
    // The mode and scroll offset live on `Buffer`, reached through
    // `preview_mode()` / `preview_scroll()`; only the derived render state
    // below — which always belongs to the active buffer — is held here.
    /// `(active buffer, editor top source line)` the preview was last synced
    /// to (split view). `None` in preview-only mode, or before the first sync.
    /// Re-syncing only when this changes leaves an explicit preview scroll
    /// alone until the source moves; keying on the buffer re-syncs on a tab
    /// switch even when both buffers sit at the same top line.
    pub preview_synced_top: Option<(usize, usize)>,
    /// Updated each preview render; used for PageUp/PageDown in preview-only mode.
    pub preview_viewport_lines: usize,
    pub preview_line_count: usize,
    /// The PDF drawn last and the rows its pages started at, then the row
    /// after the last one.
    pub preview_pages: Option<(std::path::PathBuf, Vec<usize>)>,
    /// Last formatted preview lines, used for click/hover hit-testing.
    pub preview_lines: Vec<crate::panels::chat_markdown::ChatLine>,
    /// Foldable headings of the last preview render, for click / F10 folding.
    pub preview_headings: Vec<RenderedHeading>,
    /// Destination under the pointer, if any. Drives hover paint + status bar.
    pub preview_hover_href: Option<String>,
    /// Current find-bar match in preview-only mode: `(rendered line, char
    /// offset)` into `preview_lines`. `None` until the first jump.
    pub preview_find_current: Option<(usize, usize)>,
    /// Where the links followed in a preview were followed from, the last one
    /// at the end. `Alt+-` goes back along it.
    pub link_trail: Vec<editing::LinkOrigin>,
    /// Mouse text selection in the rendered preview (drag to select; release
    /// or Ctrl+C copies). Indexes `preview_lines`.
    pub preview_selection: Option<crate::panels::chat_markdown::PreviewSelection>,
    /// Last mouse cell, so preview scroll can re-hit-test without a move event.
    pub last_mouse: Option<(u16, u16)>,
    /// Set by handlers after `RenderScheduler` already ran (preview hover).
    pub needs_immediate_render: bool,

    // Write gate
    pub write_gate: Arc<Mutex<WriteGatePipeline>>,
    /// Unified diff review state — owns the proposal locally (no lock needed).
    pub diff_review: Option<DiffReviewState>,
    /// Batch review state — entered after agent response with deferred writes.
    pub batch_review: Option<BatchReviewState>,
    /// Git changes panel state — populated when cycling to Changes mode via F7.
    pub changes_state: Option<ChangesState>,
    /// Host-side capture of every file a chat turn changes
    /// (`<root>/.gaviero/turns`). Shared by all conversations.
    pub turn_capture: Arc<gaviero_core::turn_capture::TurnCapture>,
    /// The machine-local write-claim journal (`GAVIERO_CLAIMS_DIR`, else the
    /// runtime dir) shared with other gaviero processes: chat turns, the
    /// SWARM panel and the editor publish what they write, and turn reviews
    /// leave out what another writer provably wrote. `None` only where no
    /// runtime dir exists.
    pub claims_journal: Option<gaviero_core::write_claims::ClaimJournal>,
    /// Turns whose changes await the mandatory review, oldest first. A
    /// conversation listed here cannot send its next prompt.
    pub pending_turn_reviews: Vec<gaviero_core::turn_capture::PendingReview>,
    /// Cursor state of the review shown in the TURN REVIEW panel.
    pub(crate) turn_review_view: turn_review::TurnReviewView,
    /// Checks still running after a turn (`turnReview.checkCommand`).
    pub(crate) turn_checks: turn_check::RunningChecks,
    /// HISTORY → FILES `u`: the turn armed for undo and when (confirm window).
    pub(crate) history_undo_armed: Option<(String, std::time::Instant)>,

    // Agent chat
    pub chat_state: AgentChatState,
    /// Whether the llama.cpp server was asked for its models.
    llamacpp_lookup: llamacpp_models::Lookup,
    /// Remote sidecar state: global revision, per-proposal freshness
    /// tokens, and the outbound frame buffer (Plan A A3/A4).
    pub remote: remote::RemoteState,
    /// Per-conversation streaming task + cancel handle. The token signals
    /// the in-task `tokio::select!` to bail; the task always exits cleanly
    /// after it observes the signal (running revert / cleanup paths). The
    /// JoinHandle is retained only as a last-resort `abort()` target — the
    /// token is the primary cancel mechanism.
    acp_tasks: HashMap<String, AcpTaskHandle>,

    // Memory
    pub memory: Option<Arc<gaviero_core::memory::MemoryStores>>,
    /// Single writer handle for all memory writes — see
    /// `gaviero_core::memory::writer`. Populated alongside `memory` once the
    /// store is initialized.
    pub memory_writer: Option<WriterHandle>,
    /// Automatic session consolidation bookkeeping (idle trigger, tab
    /// close, manual `/consolidate-session`).
    auto_consolidate: auto_consolidate::AutoConsolidateState,
    /// Tier B / B2: optional cross-encoder reranker. Populated on
    /// `Event::MemoryReady` only when both `memory.reranker.enabled` is
    /// true and the model file loaded successfully. Retrieval falls
    /// back silently to composite-only ranking when this is `None`.
    pub memory_reranker: Option<Arc<dyn gaviero_core::memory::Reranker>>,
    /// B2: cached reranker config snapshot at memory-ready time.
    pub memory_rerank_cfg: Option<gaviero_core::memory::RerankConfig>,
    /// Tier B / B5 Phase 2: long-running auto-trigger for sleeptime
    /// passes. Spawned in `Event::MemoryReady` next to the writer
    /// task; held here only so a clean shutdown can join it.
    pub memory_sleeptime_scheduler: Option<gaviero_core::memory::SleeptimeScheduler>,

    /// The live code graph of every workspace folder, one writer each
    /// (`<folder>/.gaviero/code_graph.db`). Fed by the file watcher, read
    /// by chat injection and shared with the MCP server, so both see the
    /// same graph. Lazy until `start_all` at startup.
    pub graph_services: gaviero_core::repo_map::GraphServices,
    /// The status bar's `ctx:` outline estimate, computed once per published
    /// graph snapshot. Ranking the whole graph costs several ms, far too much
    /// to repeat on every frame; see [`OutlineEstimate`].
    outline_estimate: std::cell::RefCell<Option<OutlineEstimate>>,
    /// Shallow directory topology cache (per folder root).
    pub topology_cache:
        Arc<tokio::sync::RwLock<std::collections::HashMap<std::path::PathBuf, String>>>,
    /// Workspace root path used for graph rebuilds (first root).
    pub graph_workspace_root: Option<std::path::PathBuf>,

    // Git panel (M4)
    pub git_panel: crate::panels::git_panel::GitPanelState,
    /// Whether the GIT panel was shown, and shown + focused, after the last
    /// event. `side_panel::sync_git_panel_entry` refreshes on either
    /// false → true edge.
    pub git_panel_shown: bool,
    pub git_panel_entered: bool,
    /// One git repo per workspace folder root that opens successfully.
    /// Empty when no folder root is a git repository.
    pub git_repos: Vec<GitRepoEntry>,

    // Memory panel (Tier A / A4)
    pub memory_panel: crate::panels::memory_panel::MemoryPanelState,

    // History panel (per-turn prompt / tools / MCP / memory / totals)
    pub history_panel: crate::panels::history_panel::HistoryPanelState,
    pub swarm_dashboard: crate::panels::swarm_dashboard::SwarmDashboardState,
    /// The project's prompt queue and its QUEUE panel (`Alt+u`,
    /// `app/queue_run.rs`).
    pub queue_panel: crate::panels::queue_panel::QueuePanelState,

    /// CODE GRAPH panel (`Alt+r`): the rendered document for the active file.
    pub code_graph_panel: crate::panels::code_graph_panel::CodeGraphPanel,

    /// The places an ambiguous go-to-definition (`F12` / `Alt+.`) or chat file
    /// link can mean. Modal: while it is open it consumes every key.
    pub location_picker: Option<nav::LocationPicker>,

    /// MCP server handle (Tier A / A5). Spawned on `Event::MemoryReady`
    /// when `mcp.gavieroServer.enabled` is true. On workspace close the
    /// handle's `shutdown` is awaited so the Unix socket file is
    /// cleaned up.
    pub mcp_server: Option<gaviero_core::mcp::McpServerHandle>,

    /// The live in-process MCP server, handed to API providers that run
    /// gaviero's own agent loop (`deepseek:`, `ollama:`) so they can call
    /// `memory_search` / `blast_radius` / `node_doc` without a transport.
    ///
    /// Set on `Event::MemoryReady` *before* the socket bind, because the
    /// in-process route needs no endpoint: if another gaviero instance owns
    /// the socket, subprocess agents degrade but these providers keep their
    /// retrieval tools. `None` until then, and sessions then advertise no
    /// pull stanza rather than naming tools they cannot reach.
    pub mcp_tool_server: Option<Arc<gaviero_core::mcp::GavieroMcpServer>>,

    /// The single per-turn history recorder for this app instance
    /// (`<root>/.gaviero/history/turns.ndjson`). Capture points write through
    /// it; nothing reads through it — the HISTORY panel reads the file.
    pub history: Arc<gaviero_core::history::HistoryRecorder>,

    /// Turn-scoped skill catalog scanned from `.gaviero/skills/` roots.
    pub skill_catalog: Arc<gaviero_core::skills::SkillCatalog>,

    // Terminal (M4) — managed by TerminalManager in gaviero-core
    pub terminal_manager: gaviero_core::terminal::TerminalManager,
    /// Terminal panel text selection state.
    pub terminal_selection: crate::panels::terminal::TerminalSelectionState,
    /// Last time the VT mouse-passthrough request was re-asserted to the
    /// host terminal (see `platform::enable_vt_mouse_passthrough`).
    pub last_vt_mouse_reassert: std::time::Instant,
    /// Set while mouse reporting is suspended so the host terminal can zoom
    /// on Ctrl+wheel; the instant reporting comes back on
    /// (`begin_zoom_passthrough` / `maybe_end_zoom_passthrough`).
    pub zoom_passthrough_until: Option<std::time::Instant>,

    /// Windows: instant of a physical Ctrl+V edge (`platform::take_ctrl_v_press_edge`)
    /// while waiting to see if the terminal delivers a paste. Cleared on any
    /// `Event::Paste` / `Action::Paste`; after `CTRL_V_IMAGE_FALLBACK_MS` with
    /// nothing else, the tick path tries clipboard-image attach.
    pub windows_ctrl_v_pending: Option<std::time::Instant>,

    /// Debounce for clipboard-image attach (empty BP + Ctrl+V fallback can
    /// both fire for one gesture).
    pub last_clipboard_image_attach: Option<std::time::Instant>,

    /// Debounce for text paste (Action::Paste + Event::Paste, or split
    /// Windows bracketed-paste chunks) so one gesture inserts once.
    pub last_text_paste: Option<std::time::Instant>,

    /// Windows: drop InsertChar/Enter/Tab until this instant after a text
    /// paste. ConPTY can still be injecting the key burst after we already
    /// applied the clipboard contents; a lone leftover `\` (below the
    /// Paste coalescer's `RAW_PASTE_MIN_CHARS` bar) would otherwise append at EOF.
    pub windows_paste_settle_until: Option<std::time::Instant>,

    /// Restart-on-new-build: watches the installed executable and quits to
    /// restart once idle when a supervisor will relaunch us
    /// ([`crate::supervisor`], `app/restart.rs`).
    pub(crate) restart: restart::RestartState,
    /// Editor-only session (first-run choice for a folder without
    /// `.gaviero/settings.json`): explorer, find, editor and terminal only.
    /// The side panel and the agent-review left modes stay hidden, and no
    /// agent, memory, code-graph, MCP or remote service is started.
    pub(crate) editor_only: bool,
    /// Under a session host (`gaviero --sessions`): the control file the
    /// host writes `quit` into for "quit all", and when it was last checked.
    /// `None` unless `GAVIERO_SESSION_CONTROL` is set.
    pub(crate) session_control: Option<(std::path::PathBuf, std::time::Instant)>,
    /// This TUI's machine-wide status beacon (`app/instance_status.rs`);
    /// `None` in unit tests and until `main` starts it.
    pub(crate) status_beacon: Option<gaviero_core::instance_status::StatusBeacon>,
    /// The last status published (identity fields included).
    pub(crate) status_template: Option<gaviero_core::instance_status::InstanceStatus>,
    /// Stamps conversation state changes and turn ends for the beacon.
    pub(crate) conv_clock: gaviero_core::instance_status::ConvStateClock,
    /// The newest `session_thread` an agent reported in its annotations.
    pub(crate) last_thread: Option<String>,
    /// The status digest last sent to the remote hub (protocol 1.12).
    pub(crate) last_digest: Option<gaviero_remote::dto::InstanceStatusDigest>,
    /// The project note for the remote headline, and when it was read.
    pub(crate) note_cache: Option<(std::time::Instant, Option<String>)>,
    /// Pictures shown in a kitty terminal. Off until `main` turns them on.
    pub(crate) pictures: crate::pictures::Pictures,
}

impl App {
    pub fn new(workspace: Workspace, event_tx: mpsc::UnboundedSender<Event>) -> Self {
        let excludes = parse_exclude_patterns(&workspace, None);
        let git_allow = parse_git_allow_list(&workspace);
        let config_roots = workspace.config_roots();
        let mut roots: Vec<&Path> = config_roots.iter().map(|p| p.as_path()).collect();
        roots.extend(workspace.roots());
        let file_tree = FileTreeState::from_roots(&roots, &excludes, &git_allow);

        // First-run configuration is handled before the editor starts, by the
        // pre-TUI setup wizard (`crate::setup`), so `App` always opens against
        // a workspace that is already configured (or explicitly left bare).
        let theme = Theme::load(Path::new("themes/default.toml"))
            .unwrap_or_else(|_| Theme::builtin_default());

        // Read panel sizes from settings
        use gaviero_core::workspace::settings;
        // Seed layer only: the sanitised `panels.*` settings, else the built-in
        // defaults. `state.json` carries the live geometry for a workspace that
        // already has a session, and `restore_session` layers it over this.
        let (file_tree_width, side_panel_width, terminal_split_percent) =
            layout::seed_panel_geometry(&workspace);

        let layout_presets = parse_layout_presets(&workspace);

        // Read agent settings before workspace is moved
        let agent_model = workspace
            .resolve_setting(settings::AGENT_MODEL, None)
            .as_str()
            .unwrap_or("claude:sonnet")
            .to_string();
        let agent_effort = workspace
            .resolve_setting(settings::AGENT_EFFORT, None)
            .as_str()
            .unwrap_or("off")
            .to_string();
        let agent_max_tokens = workspace
            .resolve_setting(settings::AGENT_MAX_TOKENS, None)
            .as_u64()
            .unwrap_or(16384) as u32;
        let agent_ollama_base_url = workspace
            .resolve_setting(settings::AGENT_OLLAMA_BASE_URL, None)
            .as_str()
            .unwrap_or("http://localhost:11434")
            .to_string();
        let agent_graph_budget_tokens = workspace
            .resolve_setting(settings::AGENT_GRAPH_BUDGET_TOKENS, None)
            .as_u64()
            .unwrap_or(8_000) as usize;
        let agent_anchor_budget_tokens = workspace
            .resolve_setting(settings::AGENT_ANCHOR_BUDGET_TOKENS, None)
            .as_u64()
            .unwrap_or(1_200) as usize;
        let agent_bootstrap_tier_override = workspace
            .resolve_setting(settings::AGENT_BOOTSTRAP_TIER, None)
            .as_str()
            .unwrap_or("")
            .to_string();

        let write_namespace = workspace.resolve_namespace(None);
        let read_namespaces = workspace.resolve_read_namespaces(None);
        let bootstrap_mode = workspace.resolve_bootstrap_mode(None);

        let (skill_catalog, skill_load_warnings) = gaviero_core::skills::SkillCatalog::scan(
            &workspace,
            &gaviero_core::skills::SkillCatalog::global_skills_dir(),
        );
        for w in &skill_load_warnings {
            tracing::warn!("skill catalog: {} — {}", w.name, w.message);
        }
        let skill_catalog = Arc::new(skill_catalog);

        // Git repos for the git panel: per workspace folder, the repo that
        // contains it plus any repos cloned directly inside it.
        let git_repos = side_panel::scan_git_repos(&workspace);

        // Primary workspace root for code-graph context (first root).
        let graph_workspace_root = workspace.roots().first().map(|p| p.to_path_buf());
        // One live graph per folder, in folder order (the first is primary).
        let graph_services = gaviero_core::repo_map::GraphServices::new(
            workspace
                .roots()
                .iter()
                .map(|root| gaviero_core::repo_map::GraphFolder {
                    root: root.to_path_buf(),
                    db_path: gaviero_core::repo_map::graph_builder::graph_db_path(root),
                    excludes: parse_exclude_patterns(&workspace, Some(root)),
                    specificity: workspace.resolve_specificity_config(Some(root)),
                })
                .collect(),
        );
        // History lives beside the MCP telemetry sink, under the same root the
        // prompt dispatch uses. Constructing the recorder touches no disk.
        let history = gaviero_core::history::HistoryRecorder::for_workspace(
            graph_workspace_root
                .as_deref()
                .unwrap_or_else(|| Path::new(".")),
        );
        // Turn capture state sits beside history under the same root.
        let turn_capture = gaviero_core::turn_capture::TurnCapture::for_workspace(
            graph_workspace_root
                .as_deref()
                .unwrap_or_else(|| Path::new(".")),
        );

        // The prompt queue lives beside history and turn capture too.
        let queue_panel = queue_run::load(graph_workspace_root.as_deref());

        let observer = TuiWriteGateObserver {
            tx: event_tx.clone(),
        };
        let write_gate = Arc::new(Mutex::new(WriteGatePipeline::new(
            WriteMode::Interactive,
            Box::new(observer),
        )));

        let mut app = Self {
            workspace,
            buffers: Vec::new(),
            active_buffer: 0,
            file_tree,
            search_panel: crate::panels::search::SearchPanelState::new(),
            completion_list: completion::CompletionList::default(),
            left_panel: LeftPanelMode::FileTree,
            side_panel: SidePanelMode::AgentChat,
            focus: Focus::FileTree,
            panel_visible: PanelVisibility {
                file_tree: true,
                editor: true,
                side_panel: false,
                terminal: false,
            },
            should_quit: false,
            quit_confirm: false,
            close_chat_confirm: None,
            codex_trust_dialog: None,
            settings_error_dialog: None,
            syntax_error_dialog: None,
            disk_conflict: None,
            needs_full_redraw: false,
            event_tx,
            theme,
            highlight_configs: HashMap::new(),
            indent_query_cache: gaviero_core::indent::config::IndentQueryCache::new(),
            layout: LayoutAreas::default(),
            file_tree_width,
            side_panel_width,
            terminal_split_percent,
            layout_presets,
            active_preset: None,
            fullscreen_panel: None,
            pre_fullscreen: None,
            clipboard: match arboard::Clipboard::new() {
                Ok(cb) => Some(cb),
                Err(e) => {
                    tracing::warn!("System clipboard unavailable: {}", e);
                    None
                }
            },
            internal_clipboard: String::new(),
            mouse_dragging: false,
            scrollbar_dragging: None,
            last_click: None,
            last_tree_click: None,
            status_message: None,
            agent_notice_banner: None,
            terminal_has_focus: true,
            tree_dialog: None,
            move_state: None,
            bulk_op_state: None,
            find_bar_active: false,
            find_input: crate::widgets::text_input::TextInput::new(),
            preview_synced_top: None,
            preview_viewport_lines: 1,
            preview_line_count: 0,
            preview_pages: None,
            preview_lines: Vec::new(),
            preview_headings: Vec::new(),
            preview_hover_href: None,
            preview_find_current: None,
            link_trail: Vec::new(),
            preview_selection: None,
            last_mouse: None,
            needs_immediate_render: false,
            write_gate,
            diff_review: None,
            batch_review: None,
            changes_state: None,
            turn_capture,
            // Pure: nothing is created until a writer registers. Unit tests
            // never publish into the machine's journal (their SWARM runs would).
            claims_journal: if cfg!(test) {
                None
            } else {
                gaviero_core::write_claims::ClaimJournal::machine_default()
            },
            pending_turn_reviews: Vec::new(),
            turn_review_view: turn_review::TurnReviewView::default(),
            turn_checks: turn_check::RunningChecks::new(),
            history_undo_armed: None,
            chat_state: {
                let mut cs = AgentChatState::new();
                cs.agent_settings = crate::panels::agent_chat::AgentSettings {
                    model: agent_model,
                    effort: agent_effort,
                    max_tokens: agent_max_tokens,
                    ollama_base_url: agent_ollama_base_url,
                    write_namespace,
                    read_namespaces,
                    graph_budget_tokens: agent_graph_budget_tokens,
                    anchor_budget_tokens: agent_anchor_budget_tokens,
                    bootstrap_mode,
                    bootstrap_tier_override: agent_bootstrap_tier_override,
                };
                cs
            },
            llamacpp_lookup: Default::default(),
            remote: remote::RemoteState::default(),
            acp_tasks: HashMap::new(),
            memory: None,
            memory_writer: None,
            auto_consolidate: Default::default(),
            memory_reranker: None,
            memory_rerank_cfg: None,
            memory_sleeptime_scheduler: None,
            graph_services,
            outline_estimate: std::cell::RefCell::new(None),
            topology_cache: Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new())),
            graph_workspace_root,
            git_panel: crate::panels::git_panel::GitPanelState::new(),
            git_panel_shown: false,
            git_panel_entered: false,
            memory_panel: crate::panels::memory_panel::MemoryPanelState::new(),
            history_panel: crate::panels::history_panel::HistoryPanelState::new(),
            swarm_dashboard: crate::panels::swarm_dashboard::SwarmDashboardState::new(),
            queue_panel,
            code_graph_panel: Default::default(),
            location_picker: None,
            mcp_server: None,
            mcp_tool_server: None,
            history,
            skill_catalog,
            git_repos,
            terminal_manager: gaviero_core::terminal::TerminalManager::new(
                gaviero_core::terminal::TerminalConfig::default(),
            ),
            terminal_selection: crate::panels::terminal::TerminalSelectionState::default(),
            last_vt_mouse_reassert: std::time::Instant::now(),
            zoom_passthrough_until: None,
            windows_ctrl_v_pending: None,
            last_clipboard_image_attach: None,
            last_text_paste: None,
            windows_paste_settle_until: None,
            restart: restart::RestartState::new(),
            editor_only: false,
            session_control: std::env::var_os("GAVIERO_SESSION_CONTROL")
                .map(|path| (std::path::PathBuf::from(path), std::time::Instant::now())),
            status_beacon: None,
            status_template: None,
            conv_clock: gaviero_core::instance_status::ConvStateClock::new(),
            last_thread: None,
            last_digest: None,
            note_cache: None,
            pictures: crate::pictures::Pictures::off(),
        };
        emit_extra_root_skill_warnings(&mut app, &skill_load_warnings);
        turn_review::restore_on_startup(&mut app);
        app
    }

    /// Switch this session to editor-only. Call before the event loop
    /// starts: the code graph is emptied so nothing (file watcher, panel,
    /// MCP warmup) can lazily start a writer that creates `.gaviero/`.
    pub fn enter_editor_only(&mut self) {
        self.editor_only = true;
        self.graph_services = gaviero_core::repo_map::GraphServices::new(Vec::new());
        self.pending_turn_reviews.clear();
        self.queue_panel = crate::panels::queue_panel::QueuePanelState::disabled();
        self.enforce_editor_only();
    }

    /// Keep an editor-only session inside its surface: whatever an action,
    /// a layout preset or a restored session asked for, the side panel stays
    /// hidden and the left panel shows only the explorer or FIND.
    pub(crate) fn enforce_editor_only(&mut self) {
        if !self.editor_only {
            return;
        }
        self.panel_visible.side_panel = false;
        if self.focus == Focus::SidePanel {
            self.focus = Focus::Editor;
        }
        if !matches!(
            self.left_panel,
            LeftPanelMode::FileTree | LeftPanelMode::Search
        ) {
            self.left_panel = LeftPanelMode::FileTree;
        }
    }

    /// Handle an incoming event.
    pub fn handle_event(&mut self, event: Event) {
        // Hot-event projection (Plan A §2.1 path 1, invariant 12): chunks
        // and status events carry complete wire data and are forwarded
        // before the reducer consumes the event.
        if self.remote.handle.is_some()
            && let Some(frame) = projection::project_hot_event(self, &event)
        {
            self.remote.push_frame(frame);
        }
        // Any user gesture holds off restart-on-new-build for a while.
        let user_input = match &event {
            Event::Key(_) | Event::Paste(_) => true,
            Event::Mouse(m) => !matches!(m.kind, crossterm::event::MouseEventKind::Moved),
            _ => false,
        };
        if user_input {
            self.restart.note_input();
        }
        controller::handle_event(self, event);
        self.enforce_editor_only();
        // The prompt queue starts its next item once the window is idle.
        queue_run::pump(self);
        // Settings-layer highlights for the active buffer: a hash check
        // unless its text or another layer changed.
        settings_overlay::sync(self);
        // Single lifecycle hook for the CODE GRAPH panel: a no-op unless the
        // visible panel's source file no longer matches the active buffer.
        self.maybe_refresh_code_graph_panel();
        // Same for the GIT panel: shell git commands leave it stale, so it
        // reloads whenever it comes into view or gains focus.
        side_panel::sync_git_panel_entry(self);
        // Post-reducer projection + delivery (§2.1 path 2, invariant 11):
        // drain reducer frames and summary changes with try_send only.
        projection::pump_remote(self);
    }

    /// Refresh the CODE GRAPH panel when the active buffer's file changed.
    pub(crate) fn maybe_refresh_code_graph_panel(&mut self) {
        side_panel::maybe_refresh_code_graph_panel(self);
    }

    /// Re-assert the host-terminal VT mouse-passthrough request and (on
    /// Windows) the shared console *input* modes, throttled to
    /// `theme::VT_MOUSE_REASSERT_MS`. `force` skips the throttle — used
    /// on host focus-gain and resize, when a mux switch/reattach/resize is
    /// the likeliest moment for the outer layer to have dropped the pane's
    /// mouse modes.
    pub(crate) fn maybe_reassert_vt_mouse(&mut self, force: bool) {
        let interval = std::time::Duration::from_millis(crate::theme::VT_MOUSE_REASSERT_MS);
        if !force && self.last_vt_mouse_reassert.elapsed() < interval {
            return;
        }
        self.last_vt_mouse_reassert = std::time::Instant::now();
        let mut stdout = std::io::stdout();
        // A console-attached child can revert raw mode / mouse reporting on
        // the shared console with no signal to us; heal within one interval
        // so Ctrl+C keeps arriving as a key event (the console ctrl handler
        // covers the gap in between). See platform.rs for both halves.
        let _ = crate::platform::reassert_console_input_modes(&mut stdout);
        // Mouse reporting is off on purpose while the host terminal zooms;
        // `maybe_end_zoom_passthrough` turns it back on.
        if self.zoom_passthrough_until.is_none() {
            let _ = crate::platform::enable_vt_mouse_passthrough(&mut stdout);
        }
        // Same insurance as mouse: mux/ConPTY can drop `?2004h`, and without
        // it Windows Terminal will not emit empty bracketed paste for images.
        // Over SSH this write also lets the remote `sshd` notice a vanished
        // client (`theme::VT_MOUSE_REASSERT_MS`): keep it on every platform.
        let _ = crate::platform::set_bracketed_paste(&mut stdout, true);
    }

    /// A Ctrl+wheel reached gaviero: mouse reporting is on, so the host
    /// terminal forwarded its zoom gesture instead of zooming
    /// (`platform::is_terminal_zoom_gesture`). Turn reporting off for
    /// `theme::ZOOM_PASSTHROUGH_MS` so the following notches zoom the font.
    /// The notch that got here is spent arming the window: no VT sequence can
    /// zoom on the terminal's behalf.
    pub(crate) fn begin_zoom_passthrough(&mut self) {
        let window = std::time::Duration::from_millis(crate::theme::ZOOM_PASSTHROUGH_MS);
        if self.zoom_passthrough_until.is_none() {
            let _ = crate::platform::suspend_mouse_reporting(&mut std::io::stdout());
        }
        self.zoom_passthrough_until = Some(std::time::Instant::now() + window);
    }

    /// A zoom step changes the cell grid, so a resize inside the window means
    /// the user is still zooming: keep reporting off a while longer.
    pub(crate) fn extend_zoom_passthrough(&mut self) {
        if self.zoom_passthrough_until.is_some() {
            let window = std::time::Duration::from_millis(crate::theme::ZOOM_PASSTHROUGH_MS);
            self.zoom_passthrough_until = Some(std::time::Instant::now() + window);
        }
    }

    /// Tick: once the window has passed, turn mouse reporting back on.
    pub(crate) fn maybe_end_zoom_passthrough(&mut self) {
        if self
            .zoom_passthrough_until
            .is_some_and(|until| std::time::Instant::now() >= until)
        {
            self.zoom_passthrough_until = None;
            let _ = crate::platform::resume_mouse_reporting(&mut std::io::stdout());
            self.last_vt_mouse_reassert = std::time::Instant::now();
        }
    }

    /// Consume the post-handle redraw flag set by paint-only mutations
    /// (markdown-preview link hover) that `RenderScheduler` cannot see.
    pub(crate) fn take_needs_immediate_render(&mut self) -> bool {
        std::mem::take(&mut self.needs_immediate_render)
    }

    /// Record a physical Ctrl+V edge; the tick path may attach a clipboard
    /// image if the terminal never delivers a paste event.
    pub(crate) fn note_windows_ctrl_v(&mut self) {
        if cfg!(windows) {
            self.windows_ctrl_v_pending = Some(std::time::Instant::now());
        }
    }

    /// Terminal delivered a paste (or keymap Paste ran) — cancel the image fallback.
    pub(crate) fn clear_windows_ctrl_v_pending(&mut self) {
        self.windows_ctrl_v_pending = None;
    }

    /// After `CTRL_V_IMAGE_FALLBACK_MS` with no paste event, try attaching a
    /// clipboard image in agent chat. Text pastes are left to the terminal's
    /// key-burst / bracketed-paste path so we do not double-insert.
    pub(crate) fn maybe_windows_image_paste_fallback(&mut self) {
        if !cfg!(windows) {
            return;
        }
        let Some(at) = self.windows_ctrl_v_pending else {
            return;
        };
        let grace = std::time::Duration::from_millis(crate::platform::CTRL_V_IMAGE_FALLBACK_MS);
        if at.elapsed() < grace {
            return;
        }
        self.windows_ctrl_v_pending = None;

        if !self.terminal_has_focus {
            return;
        }
        // Explorer: files copied in Explorer leave no text for Windows
        // Terminal to paste, so it may send nothing at all.
        if file_paste::explorer_focused(self) {
            let ctx = key_route::KeyContext::of(self);
            if !ctx.review
                && ctx.modal().is_none()
                && file_paste::start_paste_clipboard_files(self)
            {
                self.needs_immediate_render = true;
            }
            return;
        }
        if self.focus != Focus::SidePanel || self.side_panel != SidePanelMode::AgentChat {
            return;
        }
        if self.chat_state.active_conv_busy() {
            return;
        }
        // A Tick does not redraw by itself (`RenderScheduler`): without
        // this the attachment stayed invisible until the next input.
        if side_panel::try_attach_clipboard_image(self) {
            self.needs_immediate_render = true;
        }
    }

    /// Rescan skill roots after a `.gaviero/skills/` or extra-root file change.
    pub fn rebuild_skill_catalog(&mut self) {
        let global = gaviero_core::skills::SkillCatalog::global_skills_dir();
        let (fresh, warnings) = gaviero_core::skills::SkillCatalog::scan(&self.workspace, &global);
        for w in &warnings {
            tracing::warn!("skill catalog rebuild: {} — {}", w.name, w.message);
        }
        self.skill_catalog = Arc::new(fresh);
        emit_extra_root_skill_warnings(self, &warnings);
    }

    pub fn agent_chat_visible(&self) -> bool {
        self.side_panel == SidePanelMode::AgentChat
            && (self.panel_visible.side_panel || self.fullscreen_panel == Some(Focus::SidePanel))
    }

    pub fn is_active_chat_conversation(&self, conv_id: &str) -> bool {
        self.chat_state.active_conversation_id() == conv_id
    }

    pub fn active_agent_chat_stream_visible(&self) -> bool {
        self.agent_chat_visible() && self.chat_state.active_conv_busy()
    }

    /// Workspace-aware bootstrap projection inputs for the context indicator.
    pub fn bootstrap_estimate_context(
        &self,
    ) -> gaviero_core::context_planner::BootstrapEstimateContext {
        let graph_root = self
            .graph_workspace_root
            .clone()
            .or_else(|| self.workspace.roots().first().map(|p| p.to_path_buf()))
            .unwrap_or_else(|| std::path::PathBuf::from("."));

        let topology_cfg = self.workspace.resolve_topology_config(Some(&graph_root));
        let memory_cfg = self
            .workspace
            .resolve_chat_injection_config(Some(&graph_root));
        let budgets = gaviero_core::context_planner::BootstrapBudgets::from_workspace(
            &topology_cfg,
            self.chat_state.agent_settings.graph_budget_tokens,
            self.chat_state.agent_settings.anchor_budget_tokens,
            &memory_cfg,
        );

        let mut hints = gaviero_core::context_planner::BootstrapEstimateHints::default();
        if let Ok(guard) = self.topology_cache.try_read()
            && let Some(body) = guard.get(&graph_root)
        {
            hints.topology_chars = Some(body.len());
        }
        if let Some(map) = self
            .graph_services
            .for_root(&graph_root)
            .and_then(|s| s.current())
        {
            let budget = self.chat_state.agent_settings.graph_budget_tokens;
            if budget > 0 {
                hints.outline_tokens = Some(self.outline_token_estimate(&graph_root, &map, budget));
            }
        }
        let conv = self.chat_state.active_conversation();
        if conv.last_memory_injection_tokens > 0 {
            hints.memory_tokens = Some(conv.last_memory_injection_tokens);
        }

        gaviero_core::context_planner::BootstrapEstimateContext { budgets, hints }
    }

    /// Outline tokens a whole-workspace ranking of `map` would inject at
    /// `budget`. Ranked once per (root, budget, snapshot) and cached: the
    /// status bar asks on every frame, and a fresh rank there added ~6 ms to
    /// every keystroke (plus 18 log lines).
    fn outline_token_estimate(
        &self,
        root: &Path,
        map: &Arc<gaviero_core::repo_map::RepoMap>,
        budget: usize,
    ) -> usize {
        if let Some(cached) = self.outline_estimate.borrow().as_ref()
            && cached.matches(root, map, budget)
        {
            return cached.tokens;
        }
        let tokens = map.rank_for_agent(&[], budget).token_estimate;
        *self.outline_estimate.borrow_mut() = Some(OutlineEstimate {
            root: root.to_path_buf(),
            map: Arc::downgrade(map),
            budget,
            tokens,
        });
        tokens
    }

    fn handle_action(&mut self, action: Action) {
        controller::handle_action(self, action);
    }

    // ── Chat panel actions ──────────────────────────────────────

    fn handle_chat_action(&mut self, action: Action) {
        side_panel::handle_chat_action(self, action);
    }

    // ── Git panel actions ────────────────────────────────────

    fn handle_git_panel_action(&mut self, action: Action) {
        side_panel::handle_git_panel_action(self, action);
    }

    fn handle_memory_panel_action(&mut self, action: Action) {
        side_panel::handle_memory_panel_action(self, action);
    }

    /// Refresh the memory panel from `memory.db` (bootstrap fill).
    fn refresh_memory_panel(&mut self) {
        side_panel::refresh_memory_panel(self);
    }

    fn handle_history_panel_action(&mut self, action: Action) {
        side_panel::handle_history_panel_action(self, action);
    }

    fn handle_code_graph_action(&mut self, action: Action) {
        side_panel::handle_code_graph_action(self, action);
    }

    /// Reload the HISTORY panel from `.gaviero/history/turns.ndjson`.
    fn refresh_history_panel(&mut self) {
        side_panel::refresh_history_panel(self);
    }

    /// Read the HEAD version of a file (for diff display).
    fn git_head_content(&self, rel_path: &str) -> Option<String> {
        side_panel::git_head_content(self, rel_path)
    }

    /// Refresh the git panel from the repository if it's visible.
    fn refresh_git_panel(&mut self) {
        side_panel::refresh_git_panel(self);
    }

    /// Collect workspace file paths and update autocomplete matches.
    fn refresh_chat_autocomplete(&mut self) {
        side_panel::refresh_chat_autocomplete(self);
    }

    fn send_chat_message(&mut self) {
        side_panel::send_chat_message(self);
    }

    /// Handle `/remember <text>` command — store text to semantic memory.
    fn handle_remember_command(&mut self) {
        commands::handle_remember_command(self);
    }

    /// Handle `/reembed` command — Tier B / B1 migration trigger.
    fn handle_reembed_command(&mut self) {
        commands::handle_reembed_command(self);
    }

    /// Handle `/consolidate history [n]` and
    /// `/consolidate rollback <batch_id>` — Tier H / H1 audit surface.
    fn handle_consolidate_command(&mut self) {
        commands::handle_consolidate_command(self);
    }

    /// Handle `/consolidate-session` — Tier B / B5 session
    /// consolidator (manual trigger).
    fn handle_consolidate_session_command(&mut self) {
        commands::handle_consolidate_session_command(self);
    }

    /// Handle `/sleep [--dry-run]` — Tier B / B5 sleeptime pass.
    fn handle_sleep_command(&mut self) {
        commands::handle_sleep_command(self);
    }

    /// Handle `/restore <id>` and `/restore --since <duration>` — Tier C / C2.2.
    fn handle_restore_command(&mut self) {
        commands::handle_restore_command(self);
    }

    /// Handle `/forget`, `/forget-scope`, `/forget-type`, `/forget-source` — Tier C / C2.3.
    fn handle_forget_command(&mut self) {
        commands::handle_forget_command(self);
    }

    /// Handle `/forget-history` — Tier C / C2.4 (two-step REDACT confirm).
    fn handle_forget_history_command(&mut self) {
        commands::handle_forget_history_command(self);
    }

    /// Handle `/attach [path]` command.
    fn handle_attach_command(&mut self) {
        commands::handle_attach_command(self);
    }

    /// Handle `/detach [name|all]` command.
    fn handle_detach_command(&mut self) {
        commands::handle_detach_command(self);
    }

    /// Handle `/add-dir [path]` command.
    fn handle_add_dir_command(&mut self) {
        commands::handle_add_dir_command(self);
    }

    /// Handle `/remove-dir [N]` command.
    fn handle_remove_dir_command(&mut self) {
        commands::handle_remove_dir_command(self);
    }

    /// Paste from clipboard into chat — checks for image first, then text.
    fn chat_paste_from_clipboard(&mut self) {
        side_panel::chat_paste_from_clipboard(self);
    }

    fn cancel_agent(&mut self) {
        side_panel::cancel_agent(self);
    }

    // ── Layout presets + fullscreen ────────────────────────────────

    fn toggle_fullscreen(&mut self) {
        layout::toggle_fullscreen(self);
    }

    fn switch_layout(&mut self, n: u8) {
        layout::switch_layout(self, n);
    }

    /// Get the effective layout constraints, honoring active preset.
    fn effective_panel_constraints(&self, total_width: u16) -> (u16, u16) {
        layout::effective_panel_constraints(self, total_width)
    }

    /// Ctrl+Alt+Left/Right — resize explorer / editor / side panel widths.
    fn resize_horizontal_panels(&mut self, delta_cols: i16) {
        layout::resize_horizontal(self, delta_cols);
    }

    // ── Review mode actions ──────────────────────────────────────

    /// Handle an action while in diff review mode. Returns true if consumed.
    fn handle_review_action(&mut self, action: &Action) -> bool {
        review::handle_review_action(self, action)
    }

    /// Enter diff review mode with an owned proposal. No lock needed.
    fn enter_review_mode(&mut self, proposal: WriteProposal) {
        review::enter_review_mode(self, proposal);
    }

    // ── Batch review mode ────────────────────────────────────────

    /// Enter batch review mode with a set of deferred proposals.
    fn enter_batch_review(&mut self, proposals: Vec<WriteProposal>) {
        review::enter_batch_review(self, proposals);
    }

    /// Handle an action while in batch review mode. Returns true if consumed.
    fn handle_batch_review_action(&mut self, action: &Action) -> bool {
        review::handle_batch_review_action(self, action)
    }

    /// Apply all deferred writes to disk and exit review mode.
    fn finalize_batch_review(&mut self) {
        review::finalize_batch_review(self);
    }

    /// Discard all proposals and exit review mode.
    fn cancel_batch_review(&mut self) {
        review::cancel_batch_review(self);
    }

    /// True while a single-file diff overlay or a multi-file batch review is
    /// pending the user's accept/dismiss decision. While active most of the
    /// UI is locked; review keys/clicks and read-only agent-chat scrolling
    /// remain available.
    pub(crate) fn has_active_review(&self) -> bool {
        self.diff_review.is_some() || self.batch_review.is_some()
    }

    /// Render the review file list in the left panel.
    fn render_review_file_list(&mut self, frame: &mut Frame, area: Rect, focused: bool) {
        review::render_review_file_list(self, frame, area, focused);
    }

    /// Render the batch review diff in the editor area.
    fn render_batch_review_diff(&mut self, frame: &mut Frame, area: Rect) {
        review::render_batch_review_diff(self, frame, area);
    }

    // ── Git Changes panel ────────────────────────────────────────

    /// Populate changes_state from `git status` + working-tree diffs.
    fn refresh_git_changes(&mut self) {
        review::refresh_git_changes(self);
    }

    /// Handle a keyboard action while in Changes mode. Returns true if consumed.
    fn handle_changes_action(&mut self, action: &Action) -> bool {
        review::handle_changes_action(self, action)
    }

    /// Render the git changes file list in the left panel.
    fn render_changes_file_list(&mut self, frame: &mut Frame, area: Rect, focused: bool) {
        review::render_changes_file_list(self, frame, area, focused);
    }

    /// Render the git changes diff in the editor area.
    fn render_changes_diff(&mut self, frame: &mut Frame, area: Rect) {
        review::render_changes_diff(self, frame, area);
    }

    // ── Find bar (Ctrl+F) ────────────────────────────────────────

    fn handle_find_bar_action(&mut self, action: Action) {
        editing::handle_find_bar_action(self, action);
    }

    /// Update the editor's search highlight from the find bar input, and jump
    /// to the first match at or after the cursor.
    fn update_find_highlight(&mut self) {
        editing::update_find_highlight(self);
    }

    /// Make sure the editor cursor is within the visible viewport.
    fn ensure_editor_cursor_visible(&mut self) {
        editing::ensure_editor_cursor_visible(self);
    }

    // ── Editor actions ───────────────────────────────────────────

    fn handle_editor_action(&mut self, action: Action) {
        editing::handle_editor_action(self, action);
    }

    // ── Clipboard ───────────────────────────────────────────────

    fn clipboard_copy(&mut self) {
        editing::clipboard_copy(self);
    }

    fn clipboard_cut(&mut self) {
        editing::clipboard_cut(self);
    }

    fn clipboard_paste(&mut self) {
        editing::clipboard_paste(self);
    }

    /// Sets text on both the internal clipboard and the system clipboard.
    /// Tries arboard first, then OSC 52 (for SSH sessions), then falls back to internal only.
    fn set_clipboard(&mut self, text: &str) -> ClipboardResult {
        editing::set_clipboard(self, text)
    }

    fn get_clipboard(&mut self) -> String {
        editing::get_clipboard(self)
    }

    fn handle_search_action(&mut self, action: Action) {
        left_panel::handle_search_action(self, action);
    }

    /// Run search using the current input text.
    fn run_search_from_input(&mut self) {
        left_panel::run_search_from_input(self);
    }

    /// Open the currently selected search result in the editor.
    fn open_selected_search_result(&mut self) {
        left_panel::open_selected_search_result(self);
    }

    fn handle_file_tree_action(&mut self, action: Action) {
        left_panel::handle_file_tree_action(self, action);
    }

    /// Determine the target directory for a new file/folder based on selected entry.
    fn selected_dir(&self) -> Option<std::path::PathBuf> {
        left_panel::selected_dir(self)
    }

    fn start_tree_dialog(&mut self, kind: TreeDialogKind) {
        left_panel::start_tree_dialog(self, kind);
    }

    // ── File move (multi-step) ────────────────────────────────────

    fn start_move(&mut self) {
        left_panel::start_move(self);
    }

    fn handle_move_key(&mut self, key: &crossterm::event::KeyEvent) {
        left_panel::handle_move_key(self, key);
    }

    fn execute_move(&mut self, src: std::path::PathBuf, dest_dir: std::path::PathBuf) {
        left_panel::execute_move(self, src, dest_dir);
    }

    fn render_move_panel_info(&self, frame: &mut Frame, tree_area: Rect) {
        left_panel::render_move_panel_info(self, frame, tree_area);
    }

    fn handle_bulk_move_key(&mut self, key: &crossterm::event::KeyEvent) {
        left_panel::handle_bulk_move_key(self, key);
    }

    fn execute_bulk_delete(&mut self, paths: &[std::path::PathBuf]) {
        left_panel::execute_bulk_delete(self, paths);
    }

    fn execute_bulk_move(&mut self, paths: &[std::path::PathBuf], dest_dir: &std::path::Path) {
        left_panel::execute_bulk_move(self, paths, dest_dir);
    }

    fn render_bulk_op_dialog(&self, frame: &mut Frame, area: Rect) {
        render::render_bulk_op_dialog(self, frame, area);
    }

    fn render_bulk_dest_hint(&self, frame: &mut Frame, area: Rect) {
        render::render_bulk_dest_hint(self, frame, area);
    }

    fn handle_dialog_key(&mut self, key: &crossterm::event::KeyEvent) {
        left_panel::handle_dialog_key(self, key);
    }

    fn confirm_tree_dialog(&mut self) {
        left_panel::confirm_tree_dialog(self);
    }

    /// Select a specific path in the file tree (scrolls to it).
    fn select_path_in_tree(&mut self, path: &std::path::Path) {
        left_panel::select_path_in_tree(self, path);
    }

    fn refresh_file_tree(&mut self) {
        left_panel::refresh_file_tree(self);
    }

    // ── Mouse handling ───────────────────────────────────────────

    fn handle_mouse(&mut self, mouse: crossterm::event::MouseEvent) {
        editing::handle_mouse(self, mouse);
    }

    /// Scroll a panel based on a mouse row within its scrollbar track.
    fn scroll_panel_to_row(&mut self, target: ScrollbarTarget, row: u16) {
        editing::scroll_panel_to_row(self, target, row);
    }

    /// Convert mouse (col, row) to buffer cursor position.
    fn set_cursor_from_mouse(&mut self, col: u16, row: u16) {
        editing::set_cursor_from_mouse(self, col, row);
    }

    /// Handle a bracketed paste event from the terminal.
    fn handle_paste(&mut self, text: &str) {
        editing::handle_paste(self, text);
    }

    /// Search for the selected text (or word at cursor) across the workspace.
    /// If results already exist for the same query, cycles to the next result.
    fn search_selected_in_workspace(&mut self) {
        editing::search_selected_in_workspace(self);
    }

    /// Navigate to the next search result, opening the file and jumping to the line.
    fn goto_next_search_result(&mut self) {
        editing::goto_next_search_result(self);
    }

    fn handle_file_changed(&mut self, path: &Path) {
        editing::handle_file_changed(self, path);
    }

    /// Open a file in a new buffer (or switch to existing).
    pub fn open_file(&mut self, path: &Path) {
        editing::open_file(self, path);
    }

    fn cycle_tab(&mut self, delta: i32) {
        editing::cycle_tab(self, delta);
    }

    fn close_tab(&mut self) {
        editing::close_tab(self);
    }

    /// Check for unsaved files and active agents before quitting.
    /// If anything needs attention, show the confirmation dialog instead.
    fn try_quit(&mut self) {
        session::try_quit(self);
    }

    /// What a session host shows on this session's tab: `attention` while a
    /// permission prompt or an agent's question waits for the user, `busy`
    /// while an agent, swarm or terminal task runs, else `idle`. A pending
    /// turn review is *not* attention: its turn finished and the user can
    /// continue whenever, so it only adds the `review` detail and the host
    /// draws the finished badge. `main` reports the status in the window
    /// title, only under a host, followed by `:` and the work closing this
    /// session would cut off (`restart::work_in_progress`), so the host can
    /// warn before it closes the tab: `busy:agent,unsaved`. Not `;`:
    /// terminals split OSC parameters on it. `shell-input` is added when a
    /// shell command seems to wait for the user, for the host's shell
    /// badge; it is not work the close guard lists.
    pub(crate) fn session_host_status(&self) -> String {
        let waiting = self
            .chat_state
            .conversations
            .iter()
            .any(|c| c.pending_permission.is_some());
        let review = !self.pending_turn_reviews.is_empty();
        let status = if waiting {
            "attention"
        } else if restart::running_task(self).is_some() || turn_check::any_running(self) {
            "busy"
        } else {
            "idle"
        };
        let mut work = restart::work_in_progress(self);
        // A pending review means the turn is over, so it is reported beside
        // the work keywords, never as `attention`; the host reads it as the
        // finished state (`session_host::session::parse_activity`).
        if review {
            work.push("review");
        }
        if restart::terminal_awaiting_input(self) {
            work.push("shell-input");
        }
        if work.is_empty() {
            status.to_string()
        } else {
            format!("{status}:{}", work.join(","))
        }
    }

    /// Under a session host, at most every 500 ms: a control file reading
    /// `quit` is consumed and the app quits through its normal path (which
    /// may ask first); `exit` quits without asking (the host closed the tab).
    fn poll_session_control(&mut self) {
        const EVERY: std::time::Duration = std::time::Duration::from_millis(500);
        let Some((path, last)) = self.session_control.as_mut() else {
            return;
        };
        if last.elapsed() < EVERY {
            return;
        }
        *last = std::time::Instant::now();
        let Ok(text) = std::fs::read_to_string(&*path) else {
            return;
        };
        match text.trim() {
            // Ask first, like Ctrl+Q.
            "quit" => {
                let _ = std::fs::remove_file(&*path);
                self.try_quit();
            }
            // The host is closing this tab: leave now through the normal
            // exit path (session state saved, reviews flushed), no question.
            "exit" => {
                let _ = std::fs::remove_file(&*path);
                self.should_quit = true;
            }
            // The host's Overview jumped here for one conversation.
            other => {
                if let Some(conv_id) = other.strip_prefix("focus ") {
                    let _ = std::fs::remove_file(&*path);
                    self.focus_conversation(conv_id.trim());
                }
            }
        }
    }

    /// Show conversation `conv_id` in the chat and focus it. Unknown ids and
    /// editor-only sessions change nothing.
    pub(crate) fn focus_conversation(&mut self, conv_id: &str) {
        if self.editor_only {
            return;
        }
        let Some(idx) = self
            .chat_state
            .conversations
            .iter()
            .position(|c| c.id == conv_id)
        else {
            return;
        };
        self.chat_state.switch_conversation(idx);
        self.panel_visible.side_panel = true;
        self.side_panel = SidePanelMode::AgentChat;
        self.focus = Focus::SidePanel;
    }

    fn spawn_active_terminal(&mut self) {
        editing::spawn_active_terminal(self);
    }

    fn save_current_buffer(&mut self) {
        editing::save_current_buffer(self);
    }

    fn current_buffer_has_preview(&self) -> bool {
        editing::current_buffer_has_preview(self)
    }

    // ── Markdown preview (per-buffer state) ──────────────────────

    /// Preview layout of the active buffer; `Off` when no buffer is open. A
    /// document tab has one layout only, whatever a saved session says.
    pub(crate) fn preview_mode(&self) -> MarkdownPreviewMode {
        match self.buffers.get(self.active_buffer) {
            Some(buf) if buf.document.is_some() => MarkdownPreviewMode::PreviewOnly,
            Some(buf) => buf.preview_mode,
            None => MarkdownPreviewMode::default(),
        }
    }

    pub(crate) fn set_preview_mode(&mut self, mode: MarkdownPreviewMode) {
        if let Some(buf) = self.buffers.get_mut(self.active_buffer) {
            buf.preview_mode = mode;
        }
    }

    /// Preview scroll offset of the active buffer; 0 when no buffer is open.
    pub(crate) fn preview_scroll(&self) -> usize {
        self.buffers
            .get(self.active_buffer)
            .map(|buf| buf.preview_scroll)
            .unwrap_or(0)
    }

    pub(crate) fn set_preview_scroll(&mut self, scroll: usize) {
        if let Some(buf) = self.buffers.get_mut(self.active_buffer) {
            buf.preview_scroll = scroll;
        }
    }

    // ── Rendering ────────────────────────────────────────────────

    pub fn render(&mut self, frame: &mut Frame) {
        render::render(self, frame);
    }

    fn render_fullscreen(&mut self, frame: &mut Frame, area: Rect, panel: Focus) {
        render::render_fullscreen(self, frame, area, panel);
    }

    fn left_panel_title(&self, fullscreen: bool) -> &'static str {
        render::left_panel_title(self, fullscreen)
    }

    fn side_panel_title(&self, fullscreen: bool) -> &'static str {
        render::side_panel_title(self, fullscreen)
    }

    fn render_left_panel_content(&mut self, frame: &mut Frame, area: Rect, focused: bool) {
        render::render_left_panel_content(self, frame, area, focused);
    }

    fn current_move_source(&self) -> Option<std::path::PathBuf> {
        render::current_move_source(self)
    }

    fn render_tab_bar(&self, frame: &mut Frame, area: Rect) {
        render::render_tab_bar(self, frame, area);
    }

    fn render_editor(&mut self, frame: &mut Frame, area: Rect) {
        render::render_editor(self, frame, area);
    }

    /// Render the find bar at the top of the editor area.
    fn render_find_bar(&self, frame: &mut Frame, area: Rect) {
        render::render_find_bar(self, frame, area);
    }

    fn render_tree_dialog(&self, frame: &mut Frame, tree_area: Rect, dialog: &TreeDialog) {
        render::render_tree_dialog(self, frame, tree_area, dialog);
    }

    fn render_status_bar(&self, frame: &mut Frame, area: Rect) {
        render::render_status_bar(self, frame, area);
    }

    /// Render a 1-line panel header. Returns `(header_area, content_area)`.
    /// Active panel gets a bright colored bar; inactive gets a subtle dark bar.
    /// When `show_cycle_arrow` is true, a clickable "▸" arrow is drawn on the
    /// right side of the header to allow cycling through sub-panels.
    fn render_panel_header(
        frame: &mut Frame,
        area: Rect,
        title: &str,
        focused: bool,
        show_cycle_arrow: bool,
    ) -> (Rect, Rect) {
        render::render_panel_header(frame, area, title, focused, show_cycle_arrow)
    }

    fn render_terminal(&mut self, frame: &mut Frame, area: Rect) {
        render::render_terminal(self, frame, area);
    }

    fn render_markdown_preview(&mut self, frame: &mut Frame, area: Rect) {
        render::render_markdown_preview(self, frame, area);
    }

    fn render_side_panel(&mut self, frame: &mut Frame, area: Rect) {
        render::render_side_panel(self, frame, area);
    }

    // ── Session state persistence ─────────────────────────────────

    fn workspace_key(&self) -> std::path::PathBuf {
        session::workspace_key(self)
    }

    /// Restore session state (open tabs, panel visibility, tree state).
    /// Call after `new()`.
    pub fn restore_session(&mut self) {
        session::restore_session(self);
    }

    /// Save session state. Call before quitting.
    /// The app quit because a new build is installed and a supervisor will
    /// relaunch it — `main` exits with `supervisor::RESTART_EXIT_CODE`.
    pub fn restart_requested(&self) -> bool {
        self.restart.requested
    }

    pub fn save_session(&self) {
        session::save_session(self);
    }

    fn update_cursor_position(&self, frame: &mut Frame, editor_area: Rect) {
        render::update_cursor_position(self, frame, editor_area);
    }

    fn render_quit_confirm(&self, frame: &mut Frame, area: Rect) {
        render::render_quit_confirm(self, frame, area);
    }

    fn render_codex_trust_dialog(&self, frame: &mut Frame, area: Rect) {
        render::render_codex_trust_dialog(self, frame, area);
    }

    fn render_settings_error_dialog(&self, frame: &mut Frame, area: Rect) {
        render::render_settings_error_dialog(self, frame, area);
    }

    fn render_syntax_error_dialog(&self, frame: &mut Frame, area: Rect) {
        render::render_syntax_error_dialog(self, frame, area);
    }

    /// Open the settings-error prompt when any settings file failed to
    /// parse. Called once at startup, after the session is restored, so
    /// continuing leaves the settings file as the active buffer.
    pub fn show_settings_errors(&mut self) {
        let errors = self.workspace.settings_errors().to_vec();
        if !errors.is_empty() {
            self.settings_error_dialog = Some(SettingsErrorDialog { errors });
        }
    }
}

/// Result of a clipboard write attempt.
enum ClipboardResult {
    /// Written to the OS/display-server clipboard via arboard.
    System,
    /// Written via OSC 52 escape sequence (SSH-friendly, terminal must support it).
    Osc52,
    /// Neither arboard nor OSC 52 worked; text is in the internal clipboard only.
    Unavailable,
}

/// Write `text` to the terminal emulator's clipboard via the OSC 52 escape sequence.
/// Returns `true` on success.  Works over SSH when the terminal supports OSC 52
/// (kitty, iTerm2, WezTerm, alacritty, etc.).
fn osc52_copy(text: &str) -> bool {
    // A test that drops the OS clipboard must not reach the developer's
    // terminal (and its clipboard) through stdout instead.
    if cfg!(test) {
        return false;
    }
    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    // OSC 52 ; c ; <base64> ST
    let seq = format!("\x1b]52;c;{}\x07", encoded);
    use std::io::Write as _;
    std::io::stdout()
        .write_all(seq.as_bytes())
        .and_then(|_| std::io::stdout().flush())
        .is_ok()
}

// Single source of truth for the gutter geometry: the renderer owns it, and
// the hit-testing in `app/editing.rs` reads the same function through the
// module glob. A second copy here once drifted from it by a column.
pub(crate) use crate::editor::view::gutter_width;

/// Replace `<file path="...">...</file>` blocks with a short summary for chat display.
pub(crate) fn collapse_file_blocks(text: &str) -> String {
    let mut result = String::new();
    let mut search_from = 0;

    loop {
        let Some(tag_start) = text[search_from..].find("<file path=\"") else {
            result.push_str(&text[search_from..]);
            break;
        };
        let tag_start = search_from + tag_start;

        // Copy text before the tag
        result.push_str(&text[search_from..tag_start]);

        let after_attr = tag_start + "<file path=\"".len();
        let Some(quote_end) = text[after_attr..].find('"') else {
            result.push_str(&text[tag_start..]);
            break;
        };
        let path_str = &text[after_attr..after_attr + quote_end];

        // Find closing </file>
        let Some(close_pos) = text[after_attr..].find("</file>") else {
            result.push_str(&text[tag_start..]);
            break;
        };
        let after_close = after_attr + close_pos + "</file>".len();

        // Count lines in the file content
        let content_start = after_attr + quote_end + 1; // skip the >
        let content_end = after_attr + close_pos;
        let line_count = text[content_start..content_end].lines().count();

        result.push_str(&format!("[wrote {} ({} lines)]", path_str, line_count));
        search_from = after_close;
    }

    result
}

pub(crate) fn parse_exclude_patterns(
    workspace: &Workspace,
    root: Option<&std::path::Path>,
) -> Vec<String> {
    use gaviero_core::workspace::settings;
    let val = workspace.resolve_setting(settings::FILES_EXCLUDE, root);
    let mut patterns = Vec::new();
    if let Some(obj) = val.as_object() {
        for (pattern, enabled) in obj {
            if enabled.as_bool().unwrap_or(false) {
                patterns.push(pattern.clone());
            }
        }
    }
    patterns
}

/// `turnReview.includeIgnored` for `root`: gitignored folders the turn review
/// captures anyway.
pub(crate) fn parse_include_ignored_folders(
    workspace: &Workspace,
    root: Option<&std::path::Path>,
) -> Vec<String> {
    use gaviero_core::workspace::settings;
    let val = workspace.resolve_setting(settings::TURN_REVIEW_INCLUDE_IGNORED, root);
    let mut folders = Vec::new();
    if let Some(arr) = val.as_array() {
        for item in arr {
            if let Some(s) = item.as_str() {
                folders.push(s.to_string());
            }
        }
    }
    folders
}

fn parse_git_allow_list(workspace: &Workspace) -> Vec<String> {
    use gaviero_core::workspace::settings;
    let val = workspace.resolve_setting(settings::GIT_TREE_ALLOW_LIST, None);
    let mut items = Vec::new();
    if let Some(arr) = val.as_array() {
        for item in arr {
            if let Some(s) = item.as_str() {
                items.push(s.to_string());
            }
        }
    }
    items
}

/// Parse layout presets from `panels.layouts` setting.
/// Format: `{ "0": [15, 70, 15], "1": [0, 100, 0], ... }`
/// Each value is `[fileTree%, editor%, sidePanel%]`.
///
/// Built-in defaults (used when the setting is absent or incomplete):
///   0 → standard     [15, 60, 25]
///   1 → chat focused [15, 40, 45]
///   2 → full editor  [ 0,100,  0]
///   3 → code+notes   [ 0, 60, 40]
fn parse_layout_presets(workspace: &Workspace) -> Vec<LayoutPreset> {
    layout::parse_layout_presets(workspace)
}

fn emit_extra_root_skill_warnings(app: &mut App, warnings: &[gaviero_core::skills::SkillWarning]) {
    let mut unloaded = 0;
    for w in warnings {
        if w.name == gaviero_core::skills::EXTRA_ROOT_WARNING_NAME {
            app.chat_state
                .add_system_message(&format!("Skill warning ({}): {}", w.name, w.message));
        } else {
            unloaded += 1;
        }
    }
    // A skill that fails to parse is otherwise only in the log.
    if unloaded > 0 {
        app.chat_state.add_system_message(&format!(
            "{unloaded} skill(s) could not be loaded — /skills shows which and why."
        ));
    }
}

/// List files in a workspace directory (up to `limit`), for the task planner.
/// Save clipboard image data as a temporary PNG file.
///
/// Encodes RGBA pixel data to PNG using the `png` crate.
/// Returns the path to the saved temporary file.
fn save_clipboard_image_as_png(img: &arboard::ImageData) -> anyhow::Result<std::path::PathBuf> {
    use std::io::BufWriter;

    let cache_dir = dirs::cache_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("/tmp"))
        .join("gaviero")
        .join("attachments");
    std::fs::create_dir_all(&cache_dir)?;

    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let path = cache_dir.join(format!("clipboard_{}.png", timestamp));

    let file = std::fs::File::create(&path)?;
    let writer = BufWriter::new(file);

    let mut encoder = png::Encoder::new(writer, img.width as u32, img.height as u32);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);

    let mut png_writer = encoder.write_header()?;
    png_writer.write_image_data(&img.bytes)?;

    Ok(path)
}

fn list_workspace_files(root: &std::path::Path, limit: usize, excludes: &[String]) -> Vec<String> {
    list_workspace_entries(root, limit, excludes, false)
}

fn list_workspace_dirs(root: &std::path::Path, limit: usize, excludes: &[String]) -> Vec<String> {
    list_workspace_entries(root, limit, excludes, true)
}

/// Paths under `root`, at most `limit`, level by level and in name order
/// within a folder: when the limit cuts the list, the deepest paths go first
/// and the same ones every time. Skips `.git`, `files.exclude` and gaviero's
/// own state in `.gaviero/` (turn snapshots, history, databases), which no
/// `@` reference may read, and its swarm `worktrees/`, copies of the
/// repository: each can hold thousands of files.
fn list_workspace_entries(
    root: &std::path::Path,
    limit: usize,
    excludes: &[String],
    want_dirs: bool,
) -> Vec<String> {
    let excludes = Excludes::new(excludes);
    let mut found = Vec::new();
    let mut queue = std::collections::VecDeque::from([(root.to_path_buf(), String::new())]);
    while let Some((dir, prefix)) = queue.pop_front() {
        let Ok(read) = std::fs::read_dir(&dir) else {
            continue;
        };
        let in_gaviero = dir
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case(".gaviero"));
        let mut entries: Vec<(String, bool)> = read
            .flatten()
            .filter(|entry| {
                !in_gaviero
                    || (entry.file_name() != "worktrees"
                        && gaviero_core::scope_enforcer::read_floor_match(&entry.path()).is_none())
            })
            .map(|entry| {
                let name = entry.file_name().to_string_lossy().to_string();
                let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
                (name, is_dir)
            })
            .filter(|(name, _)| name != ".git")
            .collect();
        entries.sort_by_cached_key(|(name, _)| (name.to_lowercase(), name.clone()));
        for (name, is_dir) in entries {
            if found.len() >= limit {
                return found;
            }
            let rel_path = format!("{prefix}{name}");
            if excludes.matches(&rel_path) {
                continue;
            }
            if is_dir {
                queue.push_back((dir.join(&name), format!("{rel_path}/")));
                if want_dirs {
                    found.push(rel_path);
                }
            } else if !want_dirs {
                found.push(rel_path);
            }
        }
    }
    found
}

/// The `files.exclude` patterns, parsed once for checking many paths. The one
/// reading of that setting: the `@` listing, file search, the file watcher
/// and the GIT panel's repo scan all use it. Gitignore-style rules:
/// - `*` matches any sequence within a single path segment
/// - `**` matches any sequence including `/`
/// - `?` matches one non-`/` character
/// - Patterns without `/` match any path component at any depth (like gitignore)
/// - Patterns with an inner `/` match the whole path from the root; a leading
///   `/` changes nothing there
/// - A leading `/` without an inner one (`/build`) matches nothing
/// - Trailing `/` is accepted; files are not told apart from directories
#[derive(Debug, Clone, Default)]
pub(crate) struct Excludes {
    /// Patterns with a `/` in their body, matched against the whole path.
    whole_path: Vec<Pattern>,
    /// The others, matched against the last component.
    name: Vec<Pattern>,
}

impl Excludes {
    pub(crate) fn new(patterns: &[String]) -> Self {
        let mut excludes = Self::default();
        for pattern in patterns {
            let body = pattern.trim_start_matches('/').trim_end_matches('/');
            if body.contains('/') {
                let anchored = pattern.trim_start_matches('/');
                excludes.whole_path.push(Pattern::new(anchored));
            } else {
                excludes.name.push(Pattern::new(pattern.trim_end_matches('/')));
            }
        }
        excludes
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.whole_path.is_empty() && self.name.is_empty()
    }

    /// Whether the entry at `rel_path` (`/`-separated, relative to its root)
    /// is excluded itself. A path inside an excluded folder is not: a walk
    /// never gets there, and other callers check each ancestor.
    pub(crate) fn matches(&self, rel_path: &str) -> bool {
        let name = rel_path.rsplit('/').next().unwrap_or(rel_path);
        self.name.iter().any(|p| p.matches(name))
            || self.whole_path.iter().any(|p| p.matches(rel_path))
    }
}

#[cfg(test)]
mod exclude_tests {
    use super::Excludes;

    #[test]
    fn excludes_keep_the_meaning_of_each_pattern_form() {
        for (pattern, path, excluded) in [
            // No inner slash: the entry's own name, at any depth.
            ("target", "target", true),
            ("target", "crates/x/target", true),
            ("target", "target/debug", false),
            ("target", "targets", false),
            ("build/", "a/build", true),
            ("*.log", "a/b/c.log", true),
            ("*.log", "c.log.txt", false),
            ("v?", "v1", true),
            // An inner slash: the whole path from the root.
            ("docs/old", "docs/old", true),
            ("docs/old", "x/docs/old", false),
            ("docs/old/", "docs/old/a.md", true),
            ("/docs/old", "docs/old", true),
            ("docs/*.md", "docs/a.md", true),
            ("docs/*.md", "docs/sub/a.md", false),
            ("**/gen/*.rs", "a/b/gen/x.rs", true),
        ] {
            let excludes = Excludes::new(&["unrelated".to_string(), pattern.to_string()]);
            assert_eq!(excludes.matches(path), excluded, "{pattern:?} on {path:?}");
        }
        assert!(Excludes::new(&[]).is_empty());
        assert!(!Excludes::new(&[]).matches("anything"));
    }
}

#[cfg(test)]
mod session_host_tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// An `App` over a throwaway workspace (as `app/editing.rs` tests do).
    fn host_app(dir: &Path) -> App {
        std::fs::create_dir_all(dir.join(".gaviero")).unwrap();
        std::fs::write(dir.join(".gaviero/settings.json"), "{}").unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        App::new(Workspace::single_folder(dir.to_path_buf()), tx)
    }

    /// `App::new` keys session state under the OS data dir by workspace path.
    fn cleanup_session(dir: &Path) {
        if let Some(state_dir) = session_state::state_dir_for(dir) {
            let _ = std::fs::remove_dir_all(state_dir);
        }
    }

    #[test]
    fn session_host_status_is_idle_then_busy_while_streaming() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = host_app(dir.path());
        assert_eq!(app.session_host_status(), "idle");
        app.chat_state.conversations[0].is_streaming = true;
        assert_eq!(app.session_host_status(), "busy:agent");
        cleanup_session(dir.path());
    }

    #[test]
    fn session_host_status_reports_a_turn_review_as_finished() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = host_app(dir.path());
        let set = gaviero_core::turn_capture::TurnChangeSet {
            turn_id: "t1".into(),
            conv_id: None,
            started_at_ms: 0,
            ended_at_ms: 1,
            outcome: gaviero_core::turn_capture::TurnOutcome::Completed,
            files: Vec::new(),
            warnings: Vec::new(),
            auto_reverted: Vec::new(),
            left_out: Vec::new(),
        };
        app.pending_turn_reviews
            .push(gaviero_core::turn_capture::PendingReview::new(set));
        // The review's turn is over, so the host is told `review` (finished,
        // blue) and never `attention` (waiting, yellow).
        assert_eq!(app.session_host_status(), "idle:review");
        cleanup_session(dir.path());
    }

    #[test]
    fn session_host_status_lists_unsaved_files_while_idle() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = host_app(dir.path());
        app.buffers.push(crate::editor::buffer::Buffer::empty());
        app.buffers.last_mut().unwrap().modified = true;
        assert_eq!(app.session_host_status(), "idle:unsaved");
        cleanup_session(dir.path());
    }

    #[test]
    fn a_quit_control_file_quits_through_the_normal_path() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = host_app(dir.path());
        let control = dir.path().join("1.ctl");
        std::fs::write(&control, "quit\n").unwrap();
        let long_ago = Instant::now()
            .checked_sub(Duration::from_secs(1))
            .unwrap_or_else(Instant::now);
        app.session_control = Some((control.clone(), long_ago));

        app.handle_event(Event::Tick);

        assert!(app.should_quit || app.quit_confirm, "quit was not requested");
        assert!(!control.exists(), "the request is consumed");
        cleanup_session(dir.path());
    }

    #[test]
    fn an_exit_control_file_quits_without_asking() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = host_app(dir.path());
        // Unsaved work or a running agent would make `quit` ask first.
        app.chat_state.conversations[0].is_streaming = true;
        let control = dir.path().join("1.ctl");
        std::fs::write(&control, "exit").unwrap();
        let long_ago = Instant::now()
            .checked_sub(Duration::from_secs(1))
            .unwrap_or_else(Instant::now);
        app.session_control = Some((control.clone(), long_ago));

        app.handle_event(Event::Tick);

        assert!(app.should_quit && !app.quit_confirm);
        assert!(!control.exists(), "the request is consumed");
        cleanup_session(dir.path());
    }

    #[test]
    fn focus_control_switches_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = host_app(dir.path());
        app.chat_state.new_conversation();
        let first = app.chat_state.conversations[0].id.clone();
        app.chat_state.active_conv = 1;
        app.focus = Focus::Editor;
        let control = dir.path().join("1.ctl");
        let long_ago = || {
            Instant::now()
                .checked_sub(Duration::from_secs(1))
                .unwrap_or_else(Instant::now)
        };
        std::fs::write(&control, format!("focus {first}")).unwrap();
        app.session_control = Some((control.clone(), long_ago()));
        app.handle_event(Event::Tick);
        assert_eq!(app.chat_state.active_conv, 0);
        assert_eq!(app.focus, Focus::SidePanel);
        assert!(!control.exists(), "the request is consumed");
        assert!(!app.should_quit);

        // An unknown id changes nothing.
        app.chat_state.active_conv = 1;
        std::fs::write(&control, "focus nope").unwrap();
        app.session_control = Some((control.clone(), long_ago()));
        app.handle_event(Event::Tick);
        assert_eq!(app.chat_state.active_conv, 1);
        cleanup_session(dir.path());
    }

    #[test]
    fn the_control_file_is_checked_at_most_every_500_ms() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = host_app(dir.path());
        let control = dir.path().join("1.ctl");
        std::fs::write(&control, "quit").unwrap();
        app.session_control = Some((control.clone(), Instant::now()));

        app.handle_event(Event::Tick);

        assert!(!app.should_quit && !app.quit_confirm);
        assert!(control.exists());
        cleanup_session(dir.path());
    }
}
