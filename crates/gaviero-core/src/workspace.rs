use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::agent_session::tool_agent::policy as bash_policy;

/// Well-known setting keys. Use these constants instead of raw strings
/// to get compile-time typo detection.
pub mod settings {
    pub const TAB_SIZE: &str = "editor.tabSize";
    pub const INSERT_SPACES: &str = "editor.insertSpaces";
    pub const WORD_WRAP: &str = "editor.wordWrap";
    pub const FORMAT_ON_SAVE: &str = "editor.formatOnSave";
    pub const FILES_EXCLUDE: &str = "files.exclude";
    /// Explorer column width in cells.
    ///
    /// This is the *initial* width only. Panel geometry is per-session state:
    /// once the editor has run, the width the user left behind is stored in
    /// `state.json` (see [`crate::session_state`]) and takes precedence, so
    /// this value seeds a first run or a workspace whose session was cleared —
    /// it is not a live setting that a resize rewrites.
    pub const FILE_TREE_WIDTH: &str = "panels.fileTree.width";
    /// Side panel column width in cells. Layered exactly like
    /// [`FILE_TREE_WIDTH`].
    pub const SIDE_PANEL_WIDTH: &str = "panels.sidePanel.width";
    /// Terminal panel height as a percentage of the main area (10–80). Layered
    /// exactly like [`FILE_TREE_WIDTH`].
    pub const TERMINAL_SPLIT_PERCENT: &str = "panels.terminal.splitPercent";
    pub const GIT_TREE_ALLOW_LIST: &str = "git.treeAllowList";
    /// Gitignored folders (paths relative to each workspace folder) whose
    /// files the TURN REVIEW captures anyway. Default `[]`: only files no
    /// `.gitignore` hides (plus sensitive paths and `.gaviero/settings.json`).
    pub const TURN_REVIEW_INCLUDE_IGNORED: &str = "turnReview.includeIgnored";
    /// Leave files other gaviero writers provably wrote out of a turn's
    /// review, and keep the swarm dsh/agy reconcile from claiming them
    /// ([`crate::write_claims`]). Default `true`; `false` = every change in
    /// every review, as before. Writers publish claims either way.
    pub const TURN_REVIEW_ATTRIBUTION: &str = "turnReview.attribution";
    /// Trace which files an agent's processes write ([`crate::write_trace`]),
    /// so that shell commands count as that agent's writes, too. Default
    /// `true`. Needs [`TURN_REVIEW_ATTRIBUTION`]; read it with
    /// [`Workspace::trace_writes`](super::Workspace::trace_writes).
    pub const TURN_REVIEW_TRACE_WRITES: &str = "turnReview.traceWrites";
    /// A shell command to run after a chat turn that changed files, in the
    /// first workspace folder; its result shows in the TURN REVIEW
    /// ([`crate::turn_check`]). Default `""`: nothing is run.
    pub const TURN_REVIEW_CHECK_COMMAND: &str = "turnReview.checkCommand";
    /// Seconds before that command is stopped and counts as failed. Default
    /// 300.
    pub const TURN_REVIEW_CHECK_TIMEOUT_SECS: &str = "turnReview.checkTimeoutSecs";
    /// Let a model write the session host Overview's plain-language
    /// summaries of a project's recent work ([`crate::overview::summary`]).
    /// Default `true`; `false` = the cards keep the literal activity lines
    /// and nothing from the project's HISTORY is sent to a model.
    pub const OVERVIEW_SUMMARY_ENABLED: &str = "overview.summary.enabled";
    /// `provider:model` that writes those summaries. Default `claude:sonnet`.
    pub const OVERVIEW_SUMMARY_MODEL: &str = "overview.summary.model";

    // Agent / Claude settings
    pub const AGENT_MODEL: &str = "agent.model";
    pub const AGENT_EFFORT: &str = "agent.effort";
    pub const AGENT_MAX_TOKENS: &str = "agent.maxTokens";
    /// Rounds the in-process tool agent (`deepseek:`) may take in one turn
    /// before it stops and asks the model to hand off. Default 40; raise it
    /// for broad refactors that legitimately need many reads. Zero or an
    /// unparseable value falls back to the default rather than unbinding the
    /// loop. See [`LoopLimits::from_workspace`] —
    /// `crates/gaviero-core/src/agent_session/tool_agent/agent_loop.rs`.
    pub const AGENT_TOOL_AGENT_MAX_ROUNDS: &str = "agent.toolAgent.maxRounds";
    /// Dollar budget for one in-process tool-agent (`deepseek:`) turn. When the
    /// turn's accumulated cost — priced per model and per DeepSeek peak window,
    /// or by `providers.deepseek.pricing` — reaches it, the loop stops and asks
    /// for a hand-off, exactly like the round cap. Unset (the default), zero,
    /// or a non-positive value means no dollar ceiling.
    pub const AGENT_TOOL_AGENT_COST_CEILING_USD: &str = "agent.toolAgent.costCeilingUsd";
    /// Address of the SearXNG server that the in-process tool agent
    /// (`deepseek:`, `llamacpp:`) searches the web with, for example
    /// `http://127.0.0.1:8888`. Unset (the default): the agent has no
    /// `WebSearch`. The server must allow the format `json`
    /// (`search.formats` in its `settings.yml`).
    pub const AGENT_TOOL_AGENT_SEARXNG_URL: &str = "agent.toolAgent.searxngUrl";
    pub const AGENT_OLLAMA_BASE_URL: &str = "agent.ollamaBaseUrl";
    /// Token budget for graph-based source-code context injection in simple chat. 0 disables.
    pub const AGENT_GRAPH_BUDGET_TOKENS: &str = "agent.graphBudgetTokens";
    /// Thin-anchor outline budget for strong, tool-capable providers (PUSH→PULL
    /// Phase 1). The first turn injects a small `<repo_outline>` at this budget
    /// and the model pulls bodies on demand via the read-only MCP tools. The
    /// full-push `agent.graphBudgetTokens` still applies to small-local
    /// providers and to any explicit `/inject outline` / `/inject all`.
    pub const AGENT_ANCHOR_BUDGET_TOKENS: &str = "agent.anchorBudgetTokens";
    /// PUSH→PULL Phase 4 tier override. When set to `"strong"` or
    /// `"smalllocal"`, forces the bootstrap tier regardless of the
    /// capability-derived value (`resolve_bootstrap_tier`), so a known-good
    /// local tool-calling model can opt into the thin-anchor path (or a flaky
    /// one be pinned to the full push). Empty = use the derived tier.
    pub const AGENT_BOOTSTRAP_TIER: &str = "agent.bootstrapTier";

    pub const AGENT_TOPOLOGY_ENABLED: &str = "agent.topology.enabled";
    pub const AGENT_TOPOLOGY_MAX_DEPTH: &str = "agent.topology.maxDepth";
    pub const AGENT_TOPOLOGY_MAX_DIRS: &str = "agent.topology.maxDirs";
    pub const AGENT_TOPOLOGY_TOKEN_BUDGET: &str = "agent.topology.tokenBudget";
    /// Default chat bootstrap policy: `auto` | `minimal` | `manual` | `none`.
    pub const AGENT_CONTEXT_BOOTSTRAP: &str = "agent.context.bootstrap";
    /// Tool surface offered to the Claude subprocess via `--tools`.
    /// Anything outside this list is unavailable to the agent regardless
    /// of `--allowedTools`. Default omits `Bash` so agent writes flow
    /// through the Write Gate; opt in per-workspace to enable shell.
    pub const AGENT_AVAILABLE_TOOLS: &str = "agent.availableTools";
    /// Subset of `agent.availableTools` auto-approved without a permission
    /// prompt (passed via `--allowedTools` for Claude; Cursor/Codex and
    /// in-process tool-agent backends honor the same list). Anything available
    /// but not approved triggers a `PermissionRequest` that the host must
    /// answer (Codex cannot prompt, so unapproved commands fall back to
    /// cargo-verification only).
    pub const AGENT_APPROVED_TOOLS: &str = "agent.approvedTools";
    /// Shell permission policy, defined once here and applied to every
    /// backend. Sub-keys: `denylist`, `allowlist`, `timeoutSecs`,
    /// `outputCapBytes` — each resolved through the cascade on its own so
    /// a folder that sets only `denylist` still inherits the default
    /// `allowlist`.
    ///
    /// The single reader is
    /// [`crate::agent_session::tool_agent::policy::ToolPolicy::from_workspace`].
    /// In-process tool-agent backends and the Codex app-server session
    /// enforce the result directly; for subprocess providers the same lists
    /// are translated into native permission rules by
    /// [`crate::mcp::synthesize_for_worktree`] — see
    /// [`crate::mcp::BashPermissions`] for the per-provider fidelity notes.
    pub const AGENT_PERMISSIONS_BASH: &str = "agent.permissions.bash";
    /// Command prefixes that run without a prompt. Default:
    /// [`crate::agent_session::tool_agent::policy::DEFAULT_BASH_ALLOWLIST`].
    /// An explicit `[]` disables auto-approval.
    pub const AGENT_PERMISSIONS_BASH_ALLOWLIST: &str = "agent.permissions.bash.allowlist";
    /// Token-sequence patterns that are always blocked. Default: none.
    pub const AGENT_PERMISSIONS_BASH_DENYLIST: &str = "agent.permissions.bash.denylist";
    /// Wall-clock cap for one in-process shell command (seconds).
    pub const AGENT_PERMISSIONS_BASH_TIMEOUT_SECS: &str = "agent.permissions.bash.timeoutSecs";
    /// Combined stdout+stderr cap for one in-process shell command (bytes).
    pub const AGENT_PERMISSIONS_BASH_OUTPUT_CAP_BYTES: &str =
        "agent.permissions.bash.outputCapBytes";
    /// Path globs exempted from the sensitive block-list (never the hard
    /// floor). Read by [`crate::scope_enforcer::SensitivePolicy::resolve`].
    pub const AGENT_PERMISSIONS_SENSITIVE_ALLOW: &str = "agent.permissions.sensitivePaths.allow";
    /// Extra workspace-relative globs agents may never read. Default: none.
    pub const AGENT_PERMISSIONS_READ_DENY: &str = "agent.permissions.read.deny";
    /// Refuse agent file reads outside the workspace folders (Claude
    /// `permissions.blockReadsOutsideWorkingDirectories`). Default: true.
    pub const AGENT_PERMISSIONS_READ_BLOCK_OUTSIDE: &str =
        "agent.permissions.read.blockOutsideWorkspace";
    /// Folders outside the workspace agents may read but never write
    /// (absolute, `~/…`, or relative to the folder holding the settings).
    /// Not workspace folders: no turn capture, indexing or memory scope.
    /// Read by [`crate::scope_enforcer::SensitivePolicy::resolve`]. Default: none.
    pub const AGENT_PERMISSIONS_READ_EXTRA_FOLDERS: &str = "agent.permissions.read.extraFolders";
    /// Scratch folders outside the workspace that agents may read and write
    /// like a workspace folder, without a permission prompt — for downloaded
    /// packages, clones, git worktrees and experiments. Paths resolve like
    /// `read.extraFolders`. Not workspace folders: no turn review, indexing,
    /// memory scope or `GAVIERO.md` discovery.
    /// See [`crate::agent_guard::scratch_folders`]. Default: none.
    pub const AGENT_PERMISSIONS_SCRATCH_FOLDERS: &str = "agent.permissions.scratchFolders";

    // Egress settings (`crate::egress`)
    /// `off` | `log` | `ask` | `enforce` for the loopback egress proxy every
    /// spawned agent and in-process client is routed through. Default `log`.
    pub const AGENT_NETWORK_MODE: &str = "agent.network.mode";
    /// Host patterns (`host` or `*.suffix`) that never warn, ask or block.
    pub const AGENT_NETWORK_ALLOW: &str = "agent.network.allow";
    /// Seconds an `ask` decision waits before denying. Default 60.
    pub const AGENT_NETWORK_ASK_TIMEOUT_SECS: &str = "agent.network.askTimeoutSecs";
    /// Capture Claude's raw API request bodies for the post-turn secret scan
    /// (only the index and findings are kept). Default true.
    pub const AGENT_EGRESS_CAPTURE_BODIES: &str = "agent.egress.captureClaudeBodies";

    // Memory settings
    /// The namespace to write memories to.
    pub const MEMORY_NAMESPACE: &str = "memory.namespace";
    /// Additional namespaces to search when reading (the write namespace is always included).
    pub const MEMORY_READ_NAMESPACES: &str = "memory.readNamespaces";

    // Coordinator settings (tier routing)
    pub const COORDINATOR_MODEL: &str = "agent.coordinator.model";
    pub const COORDINATOR_MAX_CONTEXT_TOKENS: &str = "agent.coordinator.maxContextTokens";

    // Tier settings
    pub const TIER_REASONING_MODEL: &str = "agent.tiers.reasoning.model";
    pub const TIER_REASONING_MAX_PARALLEL: &str = "agent.tiers.reasoning.maxParallel";
    pub const TIER_EXECUTION_MODEL: &str = "agent.tiers.execution.model";
    pub const TIER_EXECUTION_MAX_PARALLEL: &str = "agent.tiers.execution.maxParallel";
    pub const TIER_MECHANICAL_ENABLED: &str = "agent.tiers.mechanical.enabled";
    pub const TIER_MECHANICAL_BACKEND: &str = "agent.tiers.mechanical.backend";
    pub const TIER_MECHANICAL_MODEL: &str = "agent.tiers.mechanical.ollamaModel";
    pub const TIER_MECHANICAL_BASE_URL: &str = "agent.tiers.mechanical.ollamaBaseUrl";
    pub const TIER_MECHANICAL_MAX_PARALLEL: &str = "agent.tiers.mechanical.maxParallel";

    // Routing settings
    pub const ROUTING_PRIVACY_PATTERNS: &str = "agent.routing.privacyPatterns";
    pub const ROUTING_ESCALATION_ENABLED: &str = "agent.routing.escalationEnabled";
    pub const ROUTING_COST_BUDGET: &str = "agent.routing.costBudget";

    // Verification settings
    pub const VERIFICATION_DEFAULT_STRATEGY: &str = "agent.verification.defaultStrategy";
    pub const VERIFICATION_TEST_COMMAND: &str = "agent.verification.testSuite.command";
    pub const VERIFICATION_TEST_TIMEOUT: &str = "agent.verification.testSuite.timeout";

    // Memory enrichment settings
    pub const MEMORY_ENRICH_COORDINATOR: &str = "agent.memory.enrichCoordinator";
    pub const MEMORY_ENRICH_AGENTS: &str = "agent.memory.enrichAgents";
    pub const MEMORY_COORDINATOR_LIMIT: &str = "agent.memory.coordinatorMemoryLimit";
    pub const MEMORY_AGENT_LIMIT: &str = "agent.memory.agentMemoryLimit";

    // Chat memory injection (Tier S / S1)
    pub const MEMORY_CHAT_INJECTION_ENABLED: &str = "memory.chatInjection.enabled";
    pub const MEMORY_CHAT_INJECTION_SCOPES: &str = "memory.chatInjection.scopes";
    pub const MEMORY_CHAT_INJECTION_MAX_ITEMS: &str = "memory.chatInjection.maxItems";
    pub const MEMORY_CHAT_INJECTION_TOKEN_BUDGET: &str = "memory.chatInjection.tokenBudget";
    pub const MEMORY_CHAT_INJECTION_MIN_SIM: &str = "memory.chatInjection.minSimilarity";
    pub const MEMORY_CHAT_INJECTION_MIN_RERANK_SCORE: &str =
        "memory.chatInjection.minRerankScore";
    pub const MEMORY_CHAT_INJECTION_CONSTITUTION_ONLY: &str =
        "memory.chatInjection.constitutionOnly";
    pub const MEMORY_CHAT_INJECTION_CONSTITUTION_TYPES: &str =
        "memory.chatInjection.constitutionTypes";

    // Retrieval-manifest persistence (Tier S / S4)
    pub const MEMORY_MANIFESTS_ENABLED: &str = "memory.manifests.enabled";
    pub const MEMORY_MANIFESTS_RETENTION_DAYS: &str = "memory.manifests.retentionDays";
    pub const MEMORY_MANIFESTS_CAPTURE_POOL: &str = "memory.manifests.captureCandidatePool";

    // Per-turn extractor (Tier S / S3)
    pub const MEMORY_EXTRACTOR_ENABLED: &str = "memory.extractor.enabled";
    pub const MEMORY_EXTRACTOR_MODEL: &str = "memory.extractor.model";
    pub const MEMORY_EXTRACTOR_EVERY_N_TURNS: &str = "memory.extractor.everyNTurns";
    pub const MEMORY_EXTRACTOR_MAX_PER_TURN: &str = "memory.extractor.maxExtractionsPerTurn";

    // Tier B / B4 — recency floor + decay-exempt types
    pub const MEMORY_SCORING_RECENCY_FLOOR: &str = "memory.scoring.recencyFloor";
    pub const MEMORY_SCORING_DECAY_EXEMPT_TYPES: &str = "memory.scoring.decayExemptTypes";

    // Tier B / B1 — embedder selection + re-embed batch size
    pub const MEMORY_EMBEDDER_MODEL: &str = "memory.embedder.model";
    pub const MEMORY_EMBEDDER_REEMBED_BATCH_SIZE: &str = "memory.embedder.reembedBatchSize";

    // Tier B / B2 — cross-encoder reranker
    pub const MEMORY_RERANKER_ENABLED: &str = "memory.reranker.enabled";
    pub const MEMORY_RERANKER_MODEL: &str = "memory.reranker.model";
    pub const MEMORY_RERANKER_POOL_SIZE: &str = "memory.reranker.candidatePoolSize";
    pub const MEMORY_RERANKER_BLEND_WEIGHT: &str = "memory.reranker.blendWeight";
    pub const MEMORY_RERANKER_MAX_LATENCY_MS: &str = "memory.reranker.maxLatencyMs";
    pub const MEMORY_RERANKER_THREADS: &str = "memory.reranker.threads";

    // Tier C / C3-C4 — repo-map specificity and typed edge settings
    pub const REPO_MAP_SPECIFICITY_ENABLED: &str = "repoMap.specificity.enabled";
    pub const REPO_MAP_SPECIFICITY_STOP_SYMBOL_THRESHOLD: &str =
        "repoMap.specificity.stopSymbolThreshold";
    pub const REPO_MAP_TYPED_EDGES_ENABLED: &str = "repoMap.edges.typed";
    /// S2.1 — rustdoc symbol enrichment sidecar (`symbol_docs`). Default
    /// `false`; MCP symbol tools (PR-3) read the sidecar only when enabled.
    /// Manual refresh: `gaviero-cli --graph --enrich` (never workspace-open).
    pub const REPO_MAP_SYMBOL_ENRICHMENT_ENABLED: &str = "repoMap.symbolEnrichment.enabled";
    /// S2.2 — embedder for symbol vectors. `"inherit"` uses the active memory
    /// embedder; otherwise a `memory.embedder.model` alias. Default
    /// `"jina-code"` per the G2 / OD-2 bench (best top-5 ranking + fastest
    /// CPU embeds on the code corpus); memory keeps `nomic`. Sidecars are
    /// stamped with their embedder — after changing this, re-run
    /// `gaviero-cli --graph --enrich` or `symbol_search` errors loudly.
    pub const REPO_MAP_EMBEDDER_MODEL: &str = "repoMap.embedder.model";
    /// C4: per-intent edge weight overrides. Keyed by intent name
    /// (`"impact"`, `"callers"`, `"tests"`, `"implementations"`,
    /// `"all"`); each value is a JSON object whose keys are
    /// camelCase EdgeKind names (`"calls"`, `"imports"`,
    /// `"implements"`, `"defines"`, `"testOf"`,
    /// `"referencesDocstringOf"`, `"declaresContractWith"`) and whose
    /// values are floats clamped to `[0.0, 1.0]`. Missing intents and
    /// missing kinds keep the plan's preset.
    ///
    /// Example settings.json fragment:
    /// ```json
    /// "repoMap.edges.weights": {
    ///     "impact":  { "imports": 0.7, "testOf": 0.1 },
    ///     "callers": { "imports": 0.4 }
    /// }
    /// ```
    pub const REPO_MAP_EDGE_WEIGHTS: &str = "repoMap.edges.weights";

    // Tier B / B3 — merged multi-scope retrieval mode + per-scope cap
    pub const MEMORY_RETRIEVAL_PER_SCOPE_TOP_K: &str = "memory.retrieval.perScopeTopK";
    pub const MEMORY_RETRIEVAL_MAX_MERGED_POOL: &str = "memory.retrieval.maxMergedPool";

    // Tier B / B5 — session consolidator + sleeptime
    /// Run the session consolidator when a chat tab closes (TUI; opt-in;
    /// costs one LLM call).
    pub const MEMORY_SESSION_CONSOLIDATE_ON_CLOSE: &str = "memory.session.consolidateOnClose";
    /// Seconds without a new assistant reply before the TUI runs the
    /// session consolidator on that conversation; 0 = off.
    pub const MEMORY_SESSION_IDLE_TIMEOUT_SEC: &str = "memory.session.idleTimeoutSec";
    pub const MEMORY_SLEEPTIME_ENABLED: &str = "memory.sleeptime.enabled";
    pub const MEMORY_SLEEPTIME_MIN_IDLE_MINUTES: &str = "memory.sleeptime.minIdleMinutes";
    pub const MEMORY_SLEEPTIME_WEEKLY_FORCE_RUN: &str = "memory.sleeptime.weeklyForceRun";
    pub const MEMORY_SLEEPTIME_NEAR_DUP_THRESHOLD: &str = "memory.sleeptime.nearDupThreshold";
    pub const MEMORY_SLEEPTIME_FIRST_RUN_REQUIRE_CONFIRM: &str =
        "memory.sleeptime.firstRunRequireConfirm";

    // /remember scope defaults + UX (Tier A / A2)
    pub const MEMORY_REMEMBER_DEFAULT_SCOPE: &str = "memory.remember.defaultScope";
    pub const MEMORY_REMEMBER_SHOW_SCOPE_BADGE: &str = "memory.remember.showScopeBadge";
    pub const MEMORY_REMEMBER_SHOW_SIMILARITY_ON_REINFORCE: &str =
        "memory.remember.showSimilarityOnReinforce";

    // /forget + audit table retention (Tier C / C2)
    pub const MEMORY_FORGET_USER_RETENTION_DAYS: &str = "memory.forget.userDeletionRetentionDays";
    pub const MEMORY_FORGET_SLEEP_RETENTION_DAYS: &str =
        "memory.forget.sleeptimePruneRetentionDays";
    pub const MEMORY_FORGET_REQUIRE_CONFIRM_BULK: &str = "memory.forget.requireConfirmForBulk";
    pub const MEMORY_FORGET_ALLOW_HISTORY_REDACTION: &str = "memory.forget.allowHistoryRedaction";

    // MCP server + external-memory migration (Tier A / A5)
    pub const MCP_GAVIERO_ENABLED: &str = "mcp.gavieroServer.enabled";
    pub const MCP_GAVIERO_EXPOSED_TOOLS: &str = "mcp.gavieroServer.exposedTools";
    pub const MCP_GAVIERO_DISABLE_EXTERNAL: &str = "mcp.gavieroServer.disableExternalMemory";
    pub const MCP_GAVIERO_SHIM_BINARY: &str = "mcp.gavieroServer.shimBinary";
    pub const MCP_GAVIERO_CODEX_TRUST: &str = "mcp.gavieroServer.codexTrust";
    pub const MCP_GAVIERO_TRANSPORT: &str = "mcp.gavieroServer.transport";
    pub const MCP_GAVIERO_TRANSPORT_BY_PROVIDER: &str = "mcp.gavieroServer.transportByProvider";
    pub const MCP_GAVIERO_HTTP_ENABLED: &str = "mcp.gavieroServer.http.enabled";
    pub const MCP_GAVIERO_HTTP_PORT: &str = "mcp.gavieroServer.http.port";

    /// Expose the `memory_flag` MCP tool. Defaults to `true` (D3). When
    /// false the server is built without a signal sink, so the tool is
    /// still listed but every call errors — never a silent no-op. The
    /// per-deployment off switch that also removes the schema from the
    /// prompt is an `mcp.permissions` deny on `gaviero:memory_flag`.
    pub const MCP_FLAG_ENABLED: &str = "mcp.flag.enabled";

    // context7 docs-lookup MCP server (opt-in, OD-6; when enabled it is
    // injected into every worktree's .mcp.json, .cursor/mcp.json,
    // .codex/config.toml and dsh `session/new` server list alongside the
    // gaviero shim). Enable with `mcp.context7.enabled = true`.
    //
    // Transport: `mcp.context7.url` defaults to the hosted streamable-HTTP
    // endpoint, so no Node install is required and the HTTP-only providers
    // (Cursor's remote mode, dsh's `mcpCapabilities.http`) can register the
    // same server. Set the key to an empty string to fall back to the local
    // `npx` stdio server, which only stdio-capable providers can host.
    pub const MCP_CONTEXT7_ENABLED: &str = "mcp.context7.enabled";
    pub const MCP_CONTEXT7_URL: &str = "mcp.context7.url";
    pub const MCP_CONTEXT7_COMMAND: &str = "mcp.context7.command";
    pub const MCP_CONTEXT7_ARGS: &str = "mcp.context7.args";
    /// REST API base for the in-process native context7 tools. Read only by
    /// `deepseek:`/`ollama:`; ignored by the MCP-serving providers, which use
    /// `mcp.context7.url`.
    pub const MCP_CONTEXT7_REST_URL: &str = "mcp.context7.restUrl";

    /// Extra MCP servers merged into every swarm worktree (Claude/Cursor
    /// `.mcp.json`, Codex `config.toml`). JSON array of objects, each with
    /// `name` plus either `url` or `command` + optional `args`.
    pub const MCP_EXTRA_SERVERS: &str = "mcp.extraServers";

    /// Gaviero-level MCP permission policy applied uniformly to every
    /// provider. JSON object `{ "allow": ["server:tool", …], "deny": [...] }`
    /// of `server:tool` glob patterns (`gaviero:*`, `*:delete_*`). Empty
    /// (default) allows everything; deny wins. Translated per provider by
    /// [`crate::mcp::synthesize_for_worktree`].
    pub const MCP_PERMISSIONS: &str = "mcp.permissions";

    /// When true (default), spawn-time nesting is gated on a fresh
    /// verified `mcp_reach.json` row for that vendor (P0.4).
    pub const MCP_REACH_ENFORCE: &str = "mcp.reach.enforce";
    /// Probe records older than this many days are treated as unknown.
    pub const MCP_REACH_MAX_AGE_DAYS: &str = "mcp.reach.maxAgeDays";

    // TUI memory panel (Tier A / A4)
    pub const UI_MEMORY_PANEL_RECENT_WINDOW_HOURS: &str = "ui.memoryPanel.recentWindowHours";

    // Agent-finish notifications (TUI)
    pub const NOTIFICATIONS_AGENT_FINISHED_ENABLED: &str = "notifications.agentFinished.enabled";
    pub const NOTIFICATIONS_AGENT_FINISHED_DESKTOP: &str = "notifications.agentFinished.desktop";
    pub const NOTIFICATIONS_AGENT_FINISHED_STATUS_BAR: &str =
        "notifications.agentFinished.statusBar";

    /// Agent-waiting notifications (TUI): the agent stopped mid-turn and needs
    /// a permission decision or an answer to `AskUserQuestion`. Separate from
    /// `agentFinished` because the two mean different things to the user — one
    /// is "come read this", the other is "the run is blocked on you".
    pub const NOTIFICATIONS_AGENT_WAITING_ENABLED: &str = "notifications.agentWaiting.enabled";
    pub const NOTIFICATIONS_AGENT_WAITING_DESKTOP: &str = "notifications.agentWaiting.desktop";
    pub const NOTIFICATIONS_AGENT_WAITING_STATUS_BAR: &str = "notifications.agentWaiting.statusBar";

    // Remote sidecar. gaviero-relay is the only transport: the sidecar binds
    // loopback only, terminates TLS with a per-machine private CA the pairing
    // QR carries, and dials OUT to the relay. `remote.port` absent/null means
    // derived from the workspace identity; `0` is a configuration ERROR (it
    // conventionally means OS-assigned ephemeral) — reject it, never bind it.
    // The token is machine-scoped unless `tokenScope` is "workspace".
    pub const REMOTE_ENABLED: &str = "remote.enabled";
    pub const REMOTE_PORT: &str = "remote.port";
    pub const REMOTE_MAX_FRAME_BYTES: &str = "remote.maxFrameBytes";
    pub const REMOTE_MAX_PROMPT_BYTES: &str = "remote.maxPromptBytes";
    pub const REMOTE_COMMAND_RATE_PER_SECOND: &str = "remote.commandRatePerSecond";
    pub const REMOTE_TOKEN_SCOPE: &str = "remote.tokenScope";
    // gaviero-relay. Without `relay.host` + `relay.secret` the sidecar does
    // not start. Phones reach it through the relay by SNI. `relay.machine`
    // defaults to the sanitised hostname; `relay.url` overrides the relay
    // base URL (tests, non-standard ports).
    pub const REMOTE_RELAY_HOST: &str = "remote.relay.host";
    pub const REMOTE_RELAY_SECRET: &str = "remote.relay.secret";
    pub const REMOTE_RELAY_MACHINE: &str = "remote.relay.machine";
    pub const REMOTE_RELAY_URL: &str = "remote.relay.url";

    /// Extra skill roots scanned in addition to `.gaviero/skills` and
    /// `~/.gaviero/skills`. JSON array of paths (a lone string is also
    /// accepted); `~` / `~/…` / `~\…` expanded. Default `[]` — no extra
    /// filesystem reads. Typical entries: `"~/.claude/skills"`,
    /// `"~/.codex/skills"`.
    pub const SKILLS_EXTRA_ROOTS: &str = "skills.extraRoots";
    /// Opt-in: write constitution memories into vendor skill dirs.
    pub const SKILLS_EMIT_ENABLED: &str = "skills.emit.enabled";
    pub const SKILLS_EMIT_MAX_BYTES: &str = "skills.emit.maxBytes";

    /// `dsh --profile acp` launcher (P4). `@deepseek-ai/dsh-acp` is a library.
    /// Base URL of the DeepSeek chat API for `deepseek:` (default
    /// `https://api.deepseek.com`). The legacy snake_case spelling
    /// `providers.deepseek.base_url` is still read when this key is unset.
    pub const PROVIDERS_DEEPSEEK_BASE_URL: &str = "providers.deepseek.baseUrl";
    /// `{ "cache_hit_in", "cache_miss_in", "out" }` in USD per 1M tokens,
    /// overriding the built-in per-model, peak-aware DeepSeek price table for
    /// every model. Unset = the list prices.
    pub const PROVIDERS_DEEPSEEK_PRICING: &str = "providers.deepseek.pricing";
    /// OpenAI-compatible base URL of the llama.cpp `llama-server` for
    /// `llamacpp:` (default `http://127.0.0.1:8080/v1`). An optional bearer
    /// token comes from `LLAMACPP_API_KEY` or `[llamacpp] api_key` in
    /// `.gaviero/secrets.toml`, never from settings.
    pub const PROVIDERS_LLAMACPP_BASE_URL: &str = "providers.llamacpp.baseUrl";
    pub const PROVIDERS_DSH_COMMAND: &str = "providers.dsh.command";
    pub const PROVIDERS_DSH_ARGS: &str = "providers.dsh.args";
    pub const PROVIDERS_DSH_PROFILE: &str = "providers.dsh.profile";
    /// Which DeepSeek key `dsh:` uses. `"gaviero"` (default): gaviero launches
    /// dsh with a `--patch` that disables dsh's own credential store, so the
    /// key gaviero resolves (env, then secrets.toml) is the one dsh uses —
    /// dsh >= 0.2.1-alpha.2 otherwise prefers `~/.dsh/.credentials.yaml`.
    /// `"dsh"`: no patch; dsh's stored key wins when it has one.
    pub const PROVIDERS_DSH_CREDENTIAL_SOURCE: &str = "providers.dsh.credentialSource";
    /// Antigravity CLI binary for `agy:` (launched as `<command> acp`).
    pub const PROVIDERS_AGY_COMMAND: &str = "providers.agy.command";
    /// Extra args after `agy acp`; `--disable-telemetry` is added unless present.
    pub const PROVIDERS_AGY_ARGS: &str = "providers.agy.args";
}

/// Canonical workspace identity (Plan A §3.3) — the ONE portable helper
/// behind the Windows MCP pipe suffix, the remote sidecar's `workspace.id`,
/// its derived port, and the token location. Canonicalizes the root
/// (falling back to the raw path when it does not exist yet) and hashes
/// with SHA-256.
pub mod identity {
    use sha2::{Digest, Sha256};
    use std::path::Path;

    pub fn workspace_id_hash(root: &Path) -> [u8; 32] {
        let canon = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        Sha256::digest(canon.to_string_lossy().as_bytes()).into()
    }

    /// First 16 lowercase hex chars of the identity hash. On Windows this
    /// MUST stay byte-identical to the historical MCP pipe suffix
    /// (`\\.\pipe\gaviero-<hex16>`) — a pinned test guards the refactor.
    pub fn workspace_id_hex16(root: &Path) -> String {
        workspace_id_hash(root)
            .iter()
            .take(8)
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// Stable IANA-dynamic-range port derived from the identity (§3.3):
    /// identical across restarts, different across workspaces.
    pub fn derive_remote_port(root: &Path) -> u16 {
        let hash = workspace_id_hash(root);
        49152 + (u16::from_be_bytes([hash[0], hash[1]]) % 16384)
    }

    /// Loopback MCP HTTP port, derived from different hash bytes than
    /// [`derive_remote_port`] so the two are independent. A collision is
    /// still possible (1 in 16384 per workspace); the listener's bind
    /// fallback window absorbs it, this function does not prevent it.
    pub fn derive_mcp_http_port(root: &Path) -> u16 {
        let hash = workspace_id_hash(root);
        49152 + (u16::from_be_bytes([hash[2], hash[3]]) % 16384)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use sha2::{Digest, Sha256};

        /// Pin: hex16 equals the first 16 hex chars of SHA-256 over the
        /// (fallback, nonexistent) root path — the exact algorithm
        /// `McpEndpoint::for_workspace` used before the refactor.
        #[test]
        fn hex16_matches_the_historical_pipe_suffix_algorithm() {
            let root = Path::new("/nonexistent/gaviero-identity-pin");
            let digest = Sha256::digest(root.to_string_lossy().as_bytes());
            let full: String = digest.iter().map(|b| format!("{b:02x}")).collect();
            assert_eq!(workspace_id_hex16(root), full[..16]);
        }

        #[test]
        fn derived_port_is_stable_and_in_dynamic_range() {
            let root = Path::new("/nonexistent/gaviero-port-pin");
            let a = derive_remote_port(root);
            let b = derive_remote_port(root);
            assert_eq!(a, b, "identical across calls/restarts");
            assert!((49152..=65535).contains(&a));
            let other = derive_remote_port(Path::new("/nonexistent/gaviero-port-pin-2"));
            assert_ne!(a, other, "distinct workspaces derive distinct ports");
        }

        #[test]
        fn mcp_http_port_is_distinct_from_remote_and_in_range() {
            let root = Path::new("/nonexistent/gaviero-mcp-http-port-pin");
            let http = derive_mcp_http_port(root);
            let remote = derive_remote_port(root);
            assert_eq!(http, derive_mcp_http_port(root));
            assert!((49152..=65535).contains(&http));
            assert_ne!(http, remote);
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkspaceFolder {
    pub path: PathBuf,
    #[serde(default)]
    pub name: Option<String>,
}

impl WorkspaceFolder {
    pub fn display_name(&self) -> &str {
        self.name
            .as_deref()
            .unwrap_or_else(|| self.path.file_name().and_then(|n| n.to_str()).unwrap_or(""))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct WorkspaceFile {
    folders: Vec<WorkspaceFolder>,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    settings: serde_json::Value,
}

#[derive(Clone, Debug)]
pub struct Workspace {
    folders: Vec<WorkspaceFolder>,
    workspace_settings: serde_json::Value,
    workspace_path: Option<PathBuf>,
    /// Cached per-folder `.gaviero/settings.json` contents (keyed by folder root).
    folder_settings_cache: HashMap<PathBuf, serde_json::Value>,
    /// Cached user-level `$GAVIERO_ROOT/.gaviero/settings.json`.
    user_settings_cache: Option<serde_json::Value>,
    /// Settings files that exist but failed to parse on the last
    /// [`Self::reload_settings_cache`]. Each contributes nothing to the
    /// cascade, so hosts surface these instead of letting the keys vanish.
    settings_errors: Vec<SettingsParseError>,
}

/// A settings file that exists but is not valid JSON.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsParseError {
    pub path: PathBuf,
    /// 1-based line where the parser stopped.
    pub line: usize,
    /// 1-based byte column where the parser stopped; 0 means before the
    /// line's first character.
    pub column: usize,
    /// The parser's message without its "at line L column C" suffix.
    pub message: String,
    /// The file ended while an object or array was still open. The
    /// reported position is then the end of the file, not the spot where
    /// the closing `}` or `]` is missing.
    pub unexpected_eof: bool,
}

impl SettingsParseError {
    fn from_serde(path: &Path, error: &serde_json::Error) -> Self {
        let full = error.to_string();
        let suffix = format!(" at line {} column {}", error.line(), error.column());
        Self {
            path: path.to_path_buf(),
            line: error.line(),
            column: error.column(),
            message: full.strip_suffix(&suffix).unwrap_or(&full).to_string(),
            unexpected_eof: error.is_eof(),
        }
    }
}

impl Workspace {
    /// Authoritative settings location: beside the workspace file in workspace
    /// mode, or inside the opened folder in single-folder mode.
    pub fn settings_path(&self) -> PathBuf {
        self.gaviero_dir().join("settings.json")
    }

    /// The main `.gaviero/` directory: beside the workspace file in
    /// workspace mode, inside the opened folder in single-folder mode.
    /// Workspace settings and workspace-level skills live here and take
    /// priority over the user-wide [`user_gaviero_dir`].
    pub fn gaviero_dir(&self) -> PathBuf {
        self.workspace_path
            .as_deref()
            .and_then(Path::parent)
            .or_else(|| self.folders.first().map(|folder| folder.path.as_path()))
            .unwrap_or_else(|| Path::new("."))
            .join(".gaviero")
    }

    /// Root directory for remote-sidecar state (Plan A §3.3): the bearer
    /// token, TLS material, and pairing artifacts. Single-folder:
    /// `<primary-root>/.gaviero/remote`; multi-folder:
    /// `<workspace-file-parent>/.gaviero/remote`.
    pub fn remote_state_dir(&self) -> Option<PathBuf> {
        if self.folders.len() > 1
            && let Some(ws_path) = &self.workspace_path
        {
            return ws_path.parent().map(|p| p.join(".gaviero").join("remote"));
        }
        self.roots()
            .first()
            .map(|r| r.join(".gaviero").join("remote"))
    }

    /// Load a `.gaviero-workspace` file.
    pub fn load(path: &Path) -> Result<Self> {
        let content = std::fs::read_to_string(path).context("reading .gaviero-workspace file")?;
        let file: WorkspaceFile =
            serde_json::from_str(&content).context("parsing .gaviero-workspace file")?;

        let mut ws = Self {
            folders: file.folders,
            workspace_settings: serde_json::Value::Null,
            workspace_path: Some(path.to_path_buf()),
            folder_settings_cache: HashMap::new(),
            user_settings_cache: None,
            settings_errors: Vec::new(),
        };
        ws.reload_settings_cache();
        Ok(ws)
    }

    /// Create a temporary single-root workspace (no file on disk).
    pub fn single_folder(path: PathBuf) -> Self {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();

        // In single-folder mode, load .gaviero/settings.json as workspace settings
        // so that resolve_setting(key, None) finds them.
        let settings_path = path.join(".gaviero").join("settings.json");
        let workspace_settings = match std::fs::read_to_string(&settings_path) {
            Ok(content) => match serde_json::from_str(&content) {
                Ok(val) => {
                    tracing::info!("Loaded settings from {}", settings_path.display());
                    val
                }
                Err(e) => {
                    tracing::warn!(
                        "Invalid JSON in {}: {} — all settings will use defaults",
                        settings_path.display(),
                        e
                    );
                    serde_json::Value::Object(serde_json::Map::new())
                }
            },
            Err(e) => {
                tracing::warn!(
                    "Settings not found at {} ({}): all settings will use defaults",
                    settings_path.display(),
                    e
                );
                serde_json::Value::Object(serde_json::Map::new())
            }
        };

        let mut ws = Self {
            folders: vec![WorkspaceFolder {
                path,
                name: Some(name),
            }],
            workspace_settings,
            workspace_path: None,
            folder_settings_cache: HashMap::new(),
            user_settings_cache: None,
            settings_errors: Vec::new(),
        };
        ws.reload_settings_cache();
        ws
    }

    /// Drop the user layer (`$GAVIERO_ROOT/.gaviero/settings.json`) so every
    /// key resolves from this workspace's own files, then the built-in
    /// defaults. The memory eval harness uses it to measure gaviero's
    /// defaults, not one user's settings.
    pub fn without_user_settings(mut self) -> Self {
        self.user_settings_cache = None;
        self
    }

    /// Ensure the authoritative `.gaviero/settings.json` exists.
    /// Creates the directory and a default settings file if missing.
    pub fn ensure_settings(&mut self) {
        let settings_root = self
            .settings_path()
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        let settings_folders = vec![WorkspaceFolder {
            path: settings_root,
            name: None,
        }];
        for folder in &settings_folders {
            let gaviero_dir = folder.path.join(".gaviero");
            let settings_path = gaviero_dir.join("settings.json");

            if settings_path.exists() {
                continue;
            }

            // Derive namespace from folder name
            let namespace = folder
                .path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("default")
                .to_string();

            let defaults = serde_json::json!({
                "files": {
                    "exclude": {
                        ".DS_Store": true,
                        ".cache": true,
                        ".gradle": true,
                        ".idea": true,
                        ".mvn": true,
                        ".mypy_cache": true,
                        ".next": true,
                        ".nuxt": true,
                        ".parcel-cache": true,
                        ".pytest_cache": true,
                        ".tox": true,
                        ".venv": true,
                        "Thumbs.db": true,
                        "__pycache__": true,
                        "build": true,
                        "coverage": true,
                        "dist": true,
                        "node_modules": true,
                        "out": true,
                        "target": true,
                        "venv": true
                    }
                },
                "git": {
                    "treeAllowList": ["config", "description", "HEAD", "hooks", "info"]
                },
                "memory": {
                    "namespace": namespace,
                    "readNamespaces": []
                },
                "panels": {
                    "fileTree": { "width": 25 },
                    "sidePanel": { "width": 50 },
                    "layouts": {
                        "1": [15, 60, 25],
                        "2": [15, 40, 45],
                        "3": [0, 100, 0],
                        "4": [0, 60, 40]
                    }
                }
            });

            if let Err(e) = std::fs::create_dir_all(&gaviero_dir) {
                tracing::warn!("failed to create {}: {}", gaviero_dir.display(), e);
                continue;
            }

            let content = serde_json::to_string_pretty(&defaults).unwrap_or_default();
            if let Err(e) = std::fs::write(&settings_path, &content) {
                tracing::warn!("failed to write {}: {}", settings_path.display(), e);
                continue;
            }

            tracing::info!("created default settings at {}", settings_path.display());

            // Reload into workspace_settings and cache so the current session uses them
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&content) {
                self.workspace_settings = val.clone();
                self.folder_settings_cache.insert(folder.path.clone(), val);
            }
        }
    }

    /// Return all workspace root paths.
    pub fn roots(&self) -> Vec<&Path> {
        self.folders.iter().map(|f| f.path.as_path()).collect()
    }

    /// Return paths to the `.claude` and `.gaviero` configuration folders
    /// near the workspace file. Each name is searched first in the directory
    /// containing the workspace file, then one level up. The first existing
    /// match per name wins. Empty in single-folder mode (no workspace file).
    ///
    /// Candidates whose parent directory is itself a workspace folder root
    /// are skipped — the `.claude`/`.gaviero` dir is already visible inside
    /// that folder's tree, so adding it again would duplicate the entry.
    pub fn config_roots(&self) -> Vec<PathBuf> {
        let Some(workspace_dir) = self.workspace_path.as_deref().and_then(Path::parent) else {
            return Vec::new();
        };
        let parent_dir = workspace_dir.parent();
        let folder_roots: Vec<PathBuf> = self
            .folders
            .iter()
            .map(|f| canonicalize_path(&f.path))
            .collect();
        let is_folder_root = |dir: &Path| -> bool {
            let canonical = canonicalize_path(dir);
            folder_roots.iter().any(|r| r == &canonical)
        };
        let resolve = |name: &str| -> Option<PathBuf> {
            if !is_folder_root(workspace_dir) {
                let same = workspace_dir.join(name);
                if same.is_dir() {
                    return Some(same);
                }
            }
            let up_dir = parent_dir?;
            if !is_folder_root(up_dir) {
                let up = up_dir.join(name);
                if up.is_dir() {
                    return Some(up);
                }
            }
            None
        };
        let mut out = Vec::new();
        if let Some(p) = resolve(".claude") {
            out.push(p);
        }
        if let Some(p) = resolve(".gaviero") {
            out.push(p);
        }
        out
    }

    /// Return workspace folders.
    pub fn folders(&self) -> &[WorkspaceFolder] {
        &self.folders
    }

    /// Return the workspace folder root that contains `path`, picking
    /// the longest match when folders are nested. Used by the memory
    /// registry to route a file's reads/writes to the correct
    /// per-folder DB.
    ///
    /// Comparison uses canonical paths so symlinks resolve correctly.
    pub fn folder_for_path(&self, path: &Path) -> Option<&Path> {
        let target = canonicalize_path(path);
        let mut best: Option<(&Path, usize)> = None;
        for folder in &self.folders {
            let folder_canonical = canonicalize_path(&folder.path);
            if target.starts_with(&folder_canonical) {
                let len = folder_canonical.as_os_str().len();
                if best.map(|(_, l)| len > l).unwrap_or(true) {
                    best = Some((folder.path.as_path(), len));
                }
            }
        }
        best.map(|(p, _)| p)
    }

    /// Worktree-aware variant of [`Self::folder_for_path`]. When `path`
    /// lives inside a `.gaviero/worktrees/{id}/` subtree, walks up to
    /// the parent folder so memory writes from inside a swarm worktree
    /// land in the parent repo's DB (and survive worktree cleanup).
    pub fn folder_for_worktree_path(&self, path: &Path) -> Option<&Path> {
        let stripped = strip_worktree_segment(path);
        self.folder_for_path(stripped.as_ref().unwrap_or(&path.to_path_buf()))
    }

    /// Add a root folder and optionally save to disk.
    pub fn add_root(&mut self, path: PathBuf, name: Option<String>) {
        self.folders.push(WorkspaceFolder { path, name });
    }

    /// Save the workspace to its file (if it has one).
    pub fn save(&self) -> Result<()> {
        let path = self
            .workspace_path
            .as_ref()
            .context("no workspace file path (single-folder mode)")?;
        let file = WorkspaceFile {
            folders: self.folders.clone(),
            settings: serde_json::Value::Null,
        };
        let content = serde_json::to_string_pretty(&file)?;
        std::fs::write(path, content).context("writing workspace file")?;
        Ok(())
    }

    /// Where [`Self::save_folder_setting`] writes: the workspace root's settings
    /// in workspace mode, `<root>/.gaviero/settings.json` in folder mode.
    pub fn folder_setting_path(&self, root: &Path) -> PathBuf {
        if self.workspace_path.is_some() {
            self.settings_path()
        } else {
            root.join(".gaviero").join("settings.json")
        }
    }

    /// Persist a dotted-key setting into [`Self::folder_setting_path`].
    /// Creates the file (and parent dir) if missing. Refreshes the
    /// cached folder settings so subsequent `resolve_setting` calls see
    /// the new value without a reload.
    pub fn save_folder_setting(
        &mut self,
        root: &Path,
        key: &str,
        value: serde_json::Value,
    ) -> Result<()> {
        let path = self.folder_setting_path(root);
        let gaviero_dir = path.parent().unwrap();
        std::fs::create_dir_all(gaviero_dir)
            .with_context(|| format!("creating {}", gaviero_dir.display()))?;
        // A file that does not parse is refused rather than replaced: writing
        // `{}` plus one key would erase everything the user wrote in it.
        let mut doc: serde_json::Value = match std::fs::read_to_string(&path) {
            Ok(s) => serde_json::from_str(&s).map_err(|e| {
                let err = SettingsParseError::from_serde(&path, &e);
                anyhow::anyhow!(
                    "{} is not valid JSON ({} at line {} column {}); fix it before saving settings",
                    path.display(),
                    err.message,
                    err.line,
                    err.column
                )
            })?,
            Err(_) => serde_json::json!({}),
        };
        dot_set(&mut doc, key, value);
        let content = serde_json::to_string_pretty(&doc)?;
        std::fs::write(&path, content).with_context(|| format!("writing {}", path.display()))?;
        self.folder_settings_cache.insert(root.to_path_buf(), doc);
        self.reload_settings_cache();
        Ok(())
    }

    /// Reload cached settings from disk. Call when the file watcher reports
    /// changes to any `settings.json` file.
    pub fn reload_settings_cache(&mut self) {
        // Cache per-folder settings
        self.folder_settings_cache.clear();
        self.settings_errors.clear();
        let settings_path = self.workspace_layer_path();
        self.workspace_settings = match std::fs::read_to_string(&settings_path) {
            Ok(content) => serde_json::from_str(&content).unwrap_or_else(|error| {
                tracing::warn!("Invalid settings at {}: {error}", settings_path.display());
                self.settings_errors
                    .push(SettingsParseError::from_serde(&settings_path, &error));
                serde_json::Value::Null
            }),
            Err(_) => serde_json::Value::Null,
        };
        self.user_settings_cache = match load_user_settings() {
            Ok(settings) => settings,
            Err(error) => {
                self.settings_errors.push(error);
                None
            }
        };
        // Repo layer: each folder's own file overrides the workspace and
        // user layers for that folder. (Settings embedded in the
        // `.gaviero-workspace` file are not read.)
        for folder in &self.folders {
            let settings_path = folder.path.join(".gaviero").join("settings.json");
            let Ok(content) = std::fs::read_to_string(&settings_path) else {
                continue;
            };
            match serde_json::from_str::<serde_json::Value>(&content) {
                Ok(val) => {
                    self.folder_settings_cache.insert(folder.path.clone(), val);
                }
                // In single-folder mode this is also the workspace file,
                // already recorded above.
                Err(error) if !self.settings_errors.iter().any(|e| e.path == settings_path) => {
                    self.settings_errors
                        .push(SettingsParseError::from_serde(&settings_path, &error));
                }
                Err(_) => {}
            }
        }
    }

    /// The workspace layer's file: [`Self::settings_path`] in workspace mode.
    /// In single-folder mode, the file beside an enclosing
    /// `*.gaviero-workspace` that lists the folder ([`SettingsLocation`]),
    /// else the folder's own — so a session that opens one member folder
    /// still gets user → workspace → repo.
    pub fn workspace_layer_path(&self) -> PathBuf {
        if self.workspace_path.is_none()
            && let [folder] = self.folders.as_slice()
            && let Some(dir) = SettingsLocation::of(&folder.path).workspace_dir
        {
            return dir.join(".gaviero").join("settings.json");
        }
        self.settings_path()
    }

    /// Workspace-level skills: `skills/` in the same `.gaviero/` as the
    /// workspace settings layer ([`Self::workspace_layer_path`]) — beside the
    /// workspace file, also when the workspace lists a single folder or a
    /// member folder is opened on its own. In plain single-folder mode it is
    /// the folder's own `.gaviero/skills`.
    pub fn workspace_skills_dir(&self) -> PathBuf {
        self.workspace_config_subdir("skills")
    }

    /// `<name>/` in the `.gaviero/` holding the workspace settings layer.
    pub fn workspace_config_subdir(&self, name: &str) -> PathBuf {
        let layer = self.workspace_layer_path();
        layer
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.gaviero_dir())
            .join(name)
    }

    /// The repo layer for `root`; in single-folder mode `None` means the
    /// one folder.
    fn repo_layer(&self, root: Option<&Path>) -> Option<&serde_json::Value> {
        let root = match (root, self.workspace_path.as_ref(), self.folders.as_slice()) {
            (Some(root), _, _) => root,
            (None, None, [folder]) => folder.path.as_path(),
            _ => return None,
        };
        self.folder_settings_cache.get(root)
    }

    /// Settings files that failed to parse on the last reload, authoritative
    /// file first. Empty when every existing settings file is valid JSON.
    pub fn settings_errors(&self) -> &[SettingsParseError] {
        &self.settings_errors
    }

    /// Resolve a setting; the first level that defines `key` wins:
    /// 1. The repo: `<root>/.gaviero/settings.json` of the folder `root`
    ///    (with `root` `None`: the one folder in single-folder mode, skipped
    ///    in workspace mode).
    /// 2. The workspace: `.gaviero/settings.json` beside the
    ///    `*.gaviero-workspace` file — in single-folder mode the one beside
    ///    an enclosing workspace file that lists the folder, else the
    ///    folder's own file.
    /// 3. The user: `$GAVIERO_ROOT/.gaviero/settings.json` (`~/.gaviero/…`
    ///    when `GAVIERO_ROOT` is unset).
    /// 4. Hardcoded defaults.
    ///
    /// A layer's `"key+"` adds to the value resolved from the broader
    /// layers instead of replacing it ([`layered_value`]).
    ///
    /// [`LayeredSettings`] applies the same order without a `Workspace`.
    pub fn resolve_setting(&self, key: &str, root: Option<&Path>) -> serde_json::Value {
        self.resolve_setting_opt(key, root)
            .unwrap_or_else(|| hardcoded_default(key))
    }

    /// Same cascade as [`Self::resolve_setting`] but without the
    /// hardcoded-default step: `None` when no folder, workspace, or user
    /// level defines `key` (or `key+`). Lets callers distinguish "unset"
    /// from "set to the default value" (needed for legacy-key fallbacks).
    pub fn resolve_setting_opt(&self, key: &str, root: Option<&Path>) -> Option<serde_json::Value> {
        // Broadest first: user, workspace, repo. In single-folder mode the
        // workspace and repo layers can be the same file; applying it twice
        // is harmless because `key+` additions are idempotent.
        let layers = [
            self.user_settings_cache.as_ref(),
            Some(&self.workspace_settings),
            self.repo_layer(root),
        ];
        layered_value(layers.into_iter().flatten(), key).map(Cow::into_owned)
    }

    /// Whether the writes of agents are traced (`turnReview.traceWrites`).
    /// Without `turnReview.attribution` nobody would read the traces.
    pub fn trace_writes(&self, root: Option<&Path>) -> bool {
        [
            settings::TURN_REVIEW_TRACE_WRITES,
            settings::TURN_REVIEW_ATTRIBUTION,
        ]
        .into_iter()
        .all(|key| self.resolve_setting(key, root).as_bool().unwrap_or(true))
    }

    /// Resolve a language-specific setting.
    /// Checks `[language].key` before `key` at each cascade level.
    pub fn resolve_language_setting(
        &self,
        key: &str,
        language: &str,
        root: Option<&Path>,
    ) -> serde_json::Value {
        let lang_key = format!("[{language}].{key}");
        let val = self.resolve_setting(&lang_key, root);
        if !val.is_null() {
            return val;
        }
        self.resolve_setting(key, root)
    }

    /// Resolve `skills.extraRoots` as tilde-expanded paths.
    ///
    /// Empty default: no extra filesystem reads. A lone JSON string is
    /// treated as a one-element array. Non-array/non-string values yield
    /// an empty vec (the catalog emits a `SkillWarning`).
    pub fn resolve_skill_extra_roots(&self, root: Option<&Path>) -> Vec<PathBuf> {
        extra_root_paths_from_value(&self.resolve_setting(settings::SKILLS_EXTRA_ROOTS, root))
    }

    /// True when `skills.extraRoots` is set to something that is neither
    /// an array, a string, nor null.
    pub fn skill_extra_roots_is_malformed(&self, root: Option<&Path>) -> bool {
        let val = self.resolve_setting(settings::SKILLS_EXTRA_ROOTS, root);
        !val.is_array() && !val.is_null() && val.as_str().is_none()
    }

    /// Resolve the write namespace (where new memories are stored).
    ///
    /// Cascade: per-folder `memory.namespace` → workspace-level → folder name fallback.
    pub fn resolve_namespace(&self, root: Option<&Path>) -> String {
        let val = self.resolve_setting(settings::MEMORY_NAMESPACE, root);
        if let Some(ns) = val.as_str() {
            return ns.to_string();
        }
        // Fallback: derive from the first folder name
        let folder = root.or_else(|| self.roots().first().copied());
        folder
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("default")
            .to_string()
    }

    /// Resolve the full chat-injection config from the settings cascade.
    ///
    /// The returned `ChatInjectionConfig` is the effective config after per-
    /// folder → workspace → user → defaults resolution. Callers at the chat
    /// entry point hand this to `memory::retrieve_for_chat`.
    /// Resolve shallow `<repo_topology>` settings for the workspace root.
    /// Resolve the default chat bootstrap mode from the settings cascade.
    pub fn resolve_bootstrap_mode(
        &self,
        root: Option<&Path>,
    ) -> crate::context_planner::BootstrapMode {
        self.resolve_setting(settings::AGENT_CONTEXT_BOOTSTRAP, root)
            .as_str()
            .and_then(crate::context_planner::BootstrapMode::parse)
            .unwrap_or(crate::context_planner::BootstrapMode::Auto)
    }

    pub fn resolve_topology_config(&self, root: Option<&Path>) -> crate::repo_map::TopologyConfig {
        let enabled = self
            .resolve_setting(settings::AGENT_TOPOLOGY_ENABLED, root)
            .as_bool()
            .unwrap_or(true);
        let max_depth = self
            .resolve_setting(settings::AGENT_TOPOLOGY_MAX_DEPTH, root)
            .as_u64()
            .unwrap_or(2)
            .min(u8::MAX as u64) as u8;
        let max_dirs = self
            .resolve_setting(settings::AGENT_TOPOLOGY_MAX_DIRS, root)
            .as_u64()
            .unwrap_or(64) as usize;
        let max_token_budget = self
            .resolve_setting(settings::AGENT_TOPOLOGY_TOKEN_BUDGET, root)
            .as_u64()
            .unwrap_or(600) as usize;
        crate::repo_map::TopologyConfig {
            enabled,
            max_depth,
            max_dirs,
            max_token_budget,
        }
    }

    pub fn resolve_chat_injection_config(
        &self,
        root: Option<&Path>,
    ) -> crate::memory::ChatInjectionConfig {
        let enabled = self
            .resolve_setting(settings::MEMORY_CHAT_INJECTION_ENABLED, root)
            .as_bool()
            .unwrap_or(true);

        let scope_names: Vec<String> = self
            .resolve_setting(settings::MEMORY_CHAT_INJECTION_SCOPES, root)
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        let scopes = crate::memory::ScopeMix::from_names(&scope_names);

        let max_items = self
            .resolve_setting(settings::MEMORY_CHAT_INJECTION_MAX_ITEMS, root)
            .as_u64()
            .unwrap_or(5) as usize;
        let token_budget = self
            .resolve_setting(settings::MEMORY_CHAT_INJECTION_TOKEN_BUDGET, root)
            .as_u64()
            .unwrap_or(400) as usize;
        let min_similarity = self
            .resolve_setting(settings::MEMORY_CHAT_INJECTION_MIN_SIM, root)
            .as_f64()
            .unwrap_or(0.3) as f32;
        let min_rerank_score = self
            .resolve_setting(settings::MEMORY_CHAT_INJECTION_MIN_RERANK_SCORE, root)
            .as_f64()
            .unwrap_or(0.0) as f32;
        let constitution_only = self
            .resolve_setting(settings::MEMORY_CHAT_INJECTION_CONSTITUTION_ONLY, root)
            .as_bool()
            .unwrap_or(true);
        let constitution_types = match self
            .resolve_setting(settings::MEMORY_CHAT_INJECTION_CONSTITUTION_TYPES, root)
            .as_array()
        {
            Some(arr) => {
                let names: Vec<String> = arr
                    .iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect();
                crate::memory::ChatInjectionConfig::types_from_names(&names)
            }
            None => crate::memory::ChatInjectionConfig::default_constitution_types(),
        };

        crate::memory::ChatInjectionConfig {
            enabled,
            scopes,
            max_items,
            token_budget,
            min_similarity,
            min_rerank_score,
            constitution_only,
            constitution_types,
        }
    }

    /// Resolve the agent tool surface for the given workspace root.
    ///
    /// Returns `(available, approved)`. `available` is the host-owned tool
    /// list every provider must honour: Claude `--tools`, Cursor
    /// `.cursor/cli.json` deny rules, Codex command/file approval, and the
    /// in-process tool-agent registry. `approved` is the auto-approve
    /// subset (Claude `--allowedTools`, Codex host-side allow). Anything
    /// in `approved` not also in `available` is dropped.
    pub fn resolve_agent_tools(&self, root: Option<&Path>) -> (Vec<String>, Vec<String>) {
        let available: Vec<String> = self
            .resolve_setting(settings::AGENT_AVAILABLE_TOOLS, root)
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        let approved: Vec<String> = self
            .resolve_setting(settings::AGENT_APPROVED_TOOLS, root)
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .filter(|name| available.iter().any(|a| a == name))
                    .collect()
            })
            .unwrap_or_default();
        (available, approved)
    }

    /// Tier B / B3: resolve the retrieval-engine config (mode + pool
    /// caps) from `memory.retrieval.*`. The returned struct is what the
    /// central `retrieve_ranked` engine consumes.
    pub fn resolve_retrieval_config(&self, root: Option<&Path>) -> crate::memory::RetrievalConfig {
        let per_scope_top_k = self
            .resolve_setting(settings::MEMORY_RETRIEVAL_PER_SCOPE_TOP_K, root)
            .as_u64()
            .unwrap_or(20) as usize;
        let max_merged_pool = self
            .resolve_setting(settings::MEMORY_RETRIEVAL_MAX_MERGED_POOL, root)
            .as_u64()
            .unwrap_or(50) as usize;
        crate::memory::RetrievalConfig {
            per_scope_top_k,
            max_merged_pool,
        }
    }

    /// Tier B / B2: resolve the reranker stage config from
    /// `memory.reranker.*`.
    /// C3: resolve `repoMap.specificity.*` settings into a
    /// [`crate::repo_map::SpecificityConfig`]. Used by callers that want
    /// the configured behavior instead of the hardcoded default.
    pub fn resolve_specificity_config(
        &self,
        root: Option<&Path>,
    ) -> crate::repo_map::SpecificityConfig {
        let enabled = self
            .resolve_setting(settings::REPO_MAP_SPECIFICITY_ENABLED, root)
            .as_bool()
            .unwrap_or(true);
        let stop_symbol_threshold = self
            .resolve_setting(settings::REPO_MAP_SPECIFICITY_STOP_SYMBOL_THRESHOLD, root)
            .as_f64()
            .unwrap_or(0.5);
        crate::repo_map::SpecificityConfig {
            enabled,
            stop_symbol_threshold,
        }
    }

    /// C4: resolve `repoMap.edges.weights.<intent>` settings into an
    /// [`crate::repo_map::store::EdgeWeights`] map for the requested
    /// mode. Missing settings produce the plan-default preset.
    pub fn resolve_edge_weights(
        &self,
        mode: crate::repo_map::store::BlastRadiusMode,
        root: Option<&Path>,
    ) -> crate::repo_map::store::EdgeWeights {
        let mut weights = crate::repo_map::store::EdgeWeights::default_for(mode);
        let raw = self.resolve_setting(settings::REPO_MAP_EDGE_WEIGHTS, root);
        let Some(map) = raw.as_object() else {
            return weights;
        };
        let intent_key = mode.as_str();
        if let Some(intent_overrides) = map.get(intent_key).and_then(|v| v.as_object()) {
            weights.apply_overrides(intent_overrides);
        }
        weights
    }

    /// Resolve edge weights for every supported mode in one call so
    /// the MCP server can stash them at construction time and avoid
    /// re-walking the settings cascade per `blast_radius` invocation.
    pub fn resolve_all_edge_weights(
        &self,
        root: Option<&Path>,
    ) -> std::collections::HashMap<
        crate::repo_map::store::BlastRadiusMode,
        crate::repo_map::store::EdgeWeights,
    > {
        use crate::repo_map::store::BlastRadiusMode;
        let modes = [
            BlastRadiusMode::Impact,
            BlastRadiusMode::Callers,
            BlastRadiusMode::Tests,
            BlastRadiusMode::Implementations,
            BlastRadiusMode::All,
        ];
        modes
            .into_iter()
            .map(|m| (m, self.resolve_edge_weights(m, root)))
            .collect()
    }

    pub fn resolve_rerank_config(&self, root: Option<&Path>) -> crate::memory::RerankConfig {
        let enabled = self
            .resolve_setting(settings::MEMORY_RERANKER_ENABLED, root)
            .as_bool()
            .unwrap_or(false);
        let pool_size = self
            .resolve_setting(settings::MEMORY_RERANKER_POOL_SIZE, root)
            .as_u64()
            .unwrap_or(20) as usize;
        let blend_weight = self
            .resolve_setting(settings::MEMORY_RERANKER_BLEND_WEIGHT, root)
            .as_f64()
            .unwrap_or(0.6) as f32;
        let max_latency_ms = self
            .resolve_setting(settings::MEMORY_RERANKER_MAX_LATENCY_MS, root)
            .as_u64()
            .unwrap_or(200);
        // `0` = auto (resolved to available parallelism, capped, in the
        // reranker loader). Reranker-only; the embedder stays single-threaded.
        let threads = self
            .resolve_setting(settings::MEMORY_RERANKER_THREADS, root)
            .as_u64()
            .unwrap_or(0) as usize;
        crate::memory::RerankConfig {
            enabled,
            pool_size,
            blend_weight,
            max_latency_ms,
            threads,
        }
    }

    /// Resolve the scoring configuration (`memory.scoring.*`). Unset keys
    /// keep [`crate::memory::ScoringCfg::default`].
    pub fn resolve_scoring_cfg(&self, root: Option<&Path>) -> crate::memory::ScoringCfg {
        let mut cfg = crate::memory::ScoringCfg::default();
        if let Some(v) = self
            .resolve_setting(settings::MEMORY_SCORING_RECENCY_FLOOR, root)
            .as_f64()
        {
            cfg.recency_floor = v as f32;
        }
        if let Some(arr) = self
            .resolve_setting(settings::MEMORY_SCORING_DECAY_EXEMPT_TYPES, root)
            .as_array()
        {
            cfg.decay_exempt_types = arr
                .iter()
                .filter_map(|v| v.as_str())
                .map(crate::memory::MemoryType::parse_str)
                .collect();
        }
        cfg
    }

    /// Resolve the sleeptime pass configuration (`memory.sleeptime.*`).
    /// Unset keys keep [`crate::memory::SleeptimeConfig::default`].
    pub fn resolve_sleeptime_config(&self, root: Option<&Path>) -> crate::memory::SleeptimeConfig {
        let mut cfg = crate::memory::SleeptimeConfig::default();
        if let Some(v) = self
            .resolve_setting(settings::MEMORY_SLEEPTIME_ENABLED, root)
            .as_bool()
        {
            cfg.enabled = v;
        }
        if let Some(v) = self
            .resolve_setting(settings::MEMORY_SLEEPTIME_MIN_IDLE_MINUTES, root)
            .as_u64()
        {
            cfg.min_idle_minutes = v as usize;
        }
        if let Some(v) = self
            .resolve_setting(settings::MEMORY_SLEEPTIME_WEEKLY_FORCE_RUN, root)
            .as_bool()
        {
            cfg.weekly_force_run = v;
        }
        if let Some(v) = self
            .resolve_setting(settings::MEMORY_SLEEPTIME_NEAR_DUP_THRESHOLD, root)
            .as_f64()
        {
            cfg.near_dup_threshold = v as f32;
        }
        if let Some(v) = self
            .resolve_setting(settings::MEMORY_SLEEPTIME_FIRST_RUN_REQUIRE_CONFIRM, root)
            .as_bool()
        {
            cfg.first_run_require_confirm = v;
        }
        cfg
    }

    /// Resolve the read namespaces (searched when querying memory).
    ///
    /// Always includes the write namespace. Additional namespaces come from
    /// `memory.readNamespaces` in settings (a JSON array of strings).
    pub fn resolve_read_namespaces(&self, root: Option<&Path>) -> Vec<String> {
        let write_ns = self.resolve_namespace(root);
        let mut namespaces = vec![write_ns];

        let val = self.resolve_setting(settings::MEMORY_READ_NAMESPACES, root);
        if let Some(arr) = val.as_array() {
            for item in arr {
                if let Some(ns) = item.as_str() {
                    let ns = ns.to_string();
                    if !namespaces.contains(&ns) {
                        namespaces.push(ns);
                    }
                }
            }
        }

        namespaces
    }

    /// List all distinct namespaces across workspace folders.
    pub fn all_namespaces(&self) -> Vec<(String, PathBuf)> {
        self.folders
            .iter()
            .map(|f| {
                let ns = self.resolve_namespace(Some(&f.path));
                (ns, f.path.clone())
            })
            .collect()
    }
}

/// Resolve a dot-notation key like `"editor.tabSize"` into a JSON value.
///
/// Accepts both shapes, since setting keys are dotted strings and users
/// reasonably write them either way:
///   - flat:   `{ "repoMap.symbolEnrichment.enabled": true }`
///   - nested: `{ "repoMap": { "symbolEnrichment": { "enabled": true } } }`
///
/// An exact flat-key match wins; otherwise descend one segment and recurse.
pub fn dot_get<'a>(value: &'a serde_json::Value, key: &str) -> Option<&'a serde_json::Value> {
    if let Some(v) = value.get(key) {
        return Some(v);
    }
    let parts: Vec<&str> = key.splitn(2, '.').collect();
    if parts.len() == 2 {
        return dot_get(value.get(parts[0])?, parts[1]);
    }
    None
}

/// `key` across settings `layers`, broadest first. The most specific layer
/// that sets `key` wins, as before; a layer's `"key+"` (nested
/// `"…": { "lastSegment+": … }` or flattened `"a.b+"`) instead adds to the
/// value resolved so far — from the broader layers, or the built-in default
/// when none sets it. A layer may set both: `key` first, then `key+` on top.
/// See [`append_setting`] for what "adds" means per value type.
///
/// Only a lookup of `key` itself sees the addition; a lookup of a child
/// path (`key.x`) does not descend into `key+`.
pub fn layered_value<'a, I>(layers: I, key: &str) -> Option<Cow<'a, serde_json::Value>>
where
    I: DoubleEndedIterator<Item = &'a serde_json::Value> + Clone,
{
    let plus = format!("{key}+");
    if !layers.clone().any(|doc| dot_get(doc, &plus).is_some()) {
        return layers.rev().find_map(|doc| dot_get(doc, key)).map(Cow::Borrowed);
    }
    let mut acc: Option<serde_json::Value> = None;
    for doc in layers {
        if let Some(value) = dot_get(doc, key) {
            acc = Some(value.clone());
        }
        if let Some(addition) = dot_get(doc, &plus) {
            let base = acc.take().unwrap_or_else(|| hardcoded_default(key));
            acc = Some(append_setting(base, addition));
        }
    }
    acc.map(Cow::Owned)
}

/// `base` with a `"key+"` value added:
/// - list + list: each new entry is appended unless an equal one is already
///   there; an object entry whose `"name"` matches an existing entry's
///   replaces it in place (so `mcp.extraServers+` can redefine an
///   inherited server);
/// - list + single value: that value is appended the same way;
/// - object + object: keys are merged, the addition's winning;
/// - unset (`null`) + anything: the addition, a single value as a
///   one-element list.
///
/// Anything else (adding to a number, string or boolean, or an object to a
/// list) leaves `base` unchanged. Adding the same value twice is a no-op.
fn append_setting(base: serde_json::Value, addition: &serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    let additions: &[Value] = match addition {
        Value::Array(items) => items,
        Value::Object(_) | Value::Null => &[],
        single => std::slice::from_ref(single),
    };
    match (base, addition) {
        (base, Value::Null) => base,
        (Value::Object(mut map), Value::Object(extra)) => {
            for (k, v) in extra {
                map.insert(k.clone(), v.clone());
            }
            Value::Object(map)
        }
        (Value::Null, Value::Object(extra)) => Value::Object(extra.clone()),
        (Value::Array(mut items), _) => {
            for item in additions {
                push_setting_entry(&mut items, item);
            }
            Value::Array(items)
        }
        (Value::Null, _) => {
            let mut items = Vec::new();
            for item in additions {
                push_setting_entry(&mut items, item);
            }
            Value::Array(items)
        }
        (base, _) => base,
    }
}

fn push_setting_entry(items: &mut Vec<serde_json::Value>, item: &serde_json::Value) {
    fn name_of(v: &serde_json::Value) -> Option<&str> {
        v.get("name").and_then(|n| n.as_str()).map(str::trim)
    }
    if let Some(name) = name_of(item)
        && let Some(slot) = items.iter_mut().find(|existing| name_of(existing) == Some(name))
    {
        *slot = item.clone();
        return;
    }
    if !items.contains(item) {
        items.push(item.clone());
    }
}

/// Dotted paths of the keys `doc` adds to with `"key+"`, without the `+`.
fn appended_keys(doc: &serde_json::Value, prefix: &str, out: &mut Vec<String>) {
    let Some(map) = doc.as_object() else {
        return;
    };
    for (k, v) in map {
        let path = if prefix.is_empty() {
            k.clone()
        } else {
            format!("{prefix}.{k}")
        };
        match path.strip_suffix('+') {
            Some(key) => {
                if !out.iter().any(|seen| seen == key) {
                    out.push(key.to_string());
                }
            }
            None => appended_keys(v, &path, out),
        }
    }
}

fn dot_set(target: &mut serde_json::Value, key: &str, value: serde_json::Value) {
    let parts: Vec<&str> = key.splitn(2, '.').collect();
    if !target.is_object() {
        *target = serde_json::Value::Object(serde_json::Map::new());
    }
    let obj = target.as_object_mut().expect("ensured object above");
    if parts.len() == 1 {
        obj.insert(parts[0].to_string(), value);
    } else {
        let child = obj
            .entry(parts[0].to_string())
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
        dot_set(child, parts[1], value);
    }
}

fn hardcoded_default(key: &str) -> serde_json::Value {
    match key {
        settings::TAB_SIZE => serde_json::json!(4),
        settings::INSERT_SPACES => serde_json::json!(true),
        settings::FORMAT_ON_SAVE => serde_json::json!(false),
        settings::FILES_EXCLUDE => serde_json::json!({}),
        settings::TURN_REVIEW_INCLUDE_IGNORED => serde_json::json!([]),
        settings::TURN_REVIEW_ATTRIBUTION => serde_json::json!(true),
        settings::TURN_REVIEW_TRACE_WRITES => serde_json::json!(true),
        settings::TURN_REVIEW_CHECK_COMMAND => serde_json::json!(""),
        settings::TURN_REVIEW_CHECK_TIMEOUT_SECS => {
            serde_json::json!(crate::turn_check::DEFAULT_TIMEOUT_SECS)
        }
        settings::OVERVIEW_SUMMARY_ENABLED => serde_json::json!(true),
        settings::OVERVIEW_SUMMARY_MODEL => {
            serde_json::json!(crate::overview::DEFAULT_SUMMARY_MODEL)
        }
        settings::FILE_TREE_WIDTH => serde_json::json!(30),
        settings::SIDE_PANEL_WIDTH => serde_json::json!(40),
        settings::TERMINAL_SPLIT_PERCENT => serde_json::json!(30),
        settings::AGENT_MODEL => serde_json::json!("claude:sonnet"),
        settings::AGENT_EFFORT => serde_json::json!("off"),
        settings::AGENT_MAX_TOKENS => serde_json::json!(16384),
        // Mirrors `agent_loop::DEFAULT_MAX_ROUNDS`. Every round is one billed
        // API call, so this is a cost bound; the cap is mandatory (the plan
        // that introduced it forbids an unbounded tool loop).
        settings::AGENT_TOOL_AGENT_MAX_ROUNDS => serde_json::json!(40),
        // 4000 (was 8000, was 12000): PR-8 / G3 of v2 §8, backed by the
        // T1 task-success A/B (2026-07-19, claude:sonnet, 5 tasks × 3
        // runs): success 66.7%±11.5 @4000 vs 46.7%±11.5 @8000 with no
        // per-task regression and no MCP-call inflation — the leaner
        // outline outperformed, not just held. Per-workspace override:
        // `agent.graphBudgetTokens`. Do not lower further without a new
        // A/B (G3 revert rule: any success drop beyond variance → 8000).
        settings::AGENT_GRAPH_BUDGET_TOKENS => serde_json::json!(4000),
        // PUSH→PULL Phase 1: thin first-turn outline for strong providers.
        settings::AGENT_ANCHOR_BUDGET_TOKENS => serde_json::json!(1200),
        // PUSH→PULL Phase 4: empty = derive the tier from provider capabilities.
        settings::AGENT_BOOTSTRAP_TIER => serde_json::json!(""),
        settings::AGENT_CONTEXT_BOOTSTRAP => serde_json::json!("auto"),
        settings::AGENT_AVAILABLE_TOOLS => {
            serde_json::json!(["Read", "Glob", "Grep", "Write", "Edit", "MultiEdit"])
        }
        settings::AGENT_APPROVED_TOOLS => {
            serde_json::json!(["Read", "Glob", "Grep"])
        }
        // Shell policy defaults. One definition for every consumer: the
        // in-process tool-agent, the Codex app-server gate, and the
        // provider config synth all read these through
        // `ToolPolicy::from_workspace`, so a workspace with no explicit
        // policy auto-approves exactly the built-in read-only/cargo set on
        // every provider and denies nothing beyond the built-in denylist.
        settings::AGENT_PERMISSIONS_BASH => serde_json::json!({
            "allowlist": bash_policy::DEFAULT_BASH_ALLOWLIST,
            "denylist": [],
            "timeoutSecs": bash_policy::DEFAULT_BASH_TIMEOUT_SECS,
            "outputCapBytes": bash_policy::DEFAULT_BASH_OUTPUT_CAP,
        }),
        settings::AGENT_PERMISSIONS_BASH_ALLOWLIST => {
            serde_json::json!(bash_policy::DEFAULT_BASH_ALLOWLIST)
        }
        settings::AGENT_PERMISSIONS_BASH_DENYLIST => serde_json::json!([]),
        settings::AGENT_PERMISSIONS_SENSITIVE_ALLOW => serde_json::json!([]),
        settings::AGENT_PERMISSIONS_READ_DENY => serde_json::json!([]),
        settings::AGENT_PERMISSIONS_READ_BLOCK_OUTSIDE => serde_json::json!(true),
        settings::AGENT_PERMISSIONS_READ_EXTRA_FOLDERS => serde_json::json!([]),
        settings::AGENT_PERMISSIONS_SCRATCH_FOLDERS => serde_json::json!([]),
        settings::AGENT_NETWORK_MODE => serde_json::json!("log"),
        settings::AGENT_NETWORK_ALLOW => serde_json::json!([
            "*.anthropic.com",
            "chatgpt.com",
            "*.chatgpt.com",
            "api.openai.com",
            "*.openai.com",
            "*.cursor.sh",
            "api.deepseek.com",
            "context7.com",
            "*.context7.com"
        ]),
        settings::AGENT_NETWORK_ASK_TIMEOUT_SECS => serde_json::json!(60),
        settings::AGENT_EGRESS_CAPTURE_BODIES => serde_json::json!(true),
        settings::AGENT_PERMISSIONS_BASH_TIMEOUT_SECS => {
            serde_json::json!(bash_policy::DEFAULT_BASH_TIMEOUT_SECS)
        }
        settings::AGENT_PERMISSIONS_BASH_OUTPUT_CAP_BYTES => {
            serde_json::json!(bash_policy::DEFAULT_BASH_OUTPUT_CAP)
        }

        // Chat memory injection (S1)
        settings::MEMORY_CHAT_INJECTION_ENABLED => serde_json::json!(true),
        settings::MEMORY_CHAT_INJECTION_SCOPES => {
            serde_json::json!(["workspace", "repo", "module"])
        }
        settings::MEMORY_CHAT_INJECTION_MAX_ITEMS => serde_json::json!(5),
        settings::MEMORY_CHAT_INJECTION_TOKEN_BUDGET => serde_json::json!(400),
        settings::MEMORY_CHAT_INJECTION_MIN_SIM => serde_json::json!(0.3),
        settings::MEMORY_CHAT_INJECTION_MIN_RERANK_SCORE => serde_json::json!(0.0),
        settings::MEMORY_CHAT_INJECTION_CONSTITUTION_ONLY => serde_json::json!(true),
        settings::MEMORY_CHAT_INJECTION_CONSTITUTION_TYPES => {
            serde_json::json!(["decision", "convention", "invariant", "preference"])
        }

        // Retrieval manifests (S4)
        settings::MEMORY_MANIFESTS_ENABLED => serde_json::json!(true),
        settings::MEMORY_MANIFESTS_RETENTION_DAYS => serde_json::json!(30),
        settings::MEMORY_MANIFESTS_CAPTURE_POOL => serde_json::json!(true),

        // Per-turn extractor (S3)
        settings::MEMORY_EXTRACTOR_ENABLED => serde_json::json!(true),
        settings::MEMORY_EXTRACTOR_MODEL => serde_json::json!(""),
        settings::MEMORY_EXTRACTOR_EVERY_N_TURNS => serde_json::json!(1),
        settings::MEMORY_EXTRACTOR_MAX_PER_TURN => serde_json::json!(5),

        // Recency floor + decay-exempt types (B4)
        settings::MEMORY_SCORING_RECENCY_FLOOR => serde_json::json!(0.35),
        settings::MEMORY_SCORING_DECAY_EXEMPT_TYPES => serde_json::json!([
            "decision",
            "convention",
            "invariant",
            "preference",
            "gotcha"
        ]),

        // Embedder selection (B1).
        // Default = "nomic" until B1g/S3.1 flips after the eval ablation.
        // Accepted: "nomic" | "gte-modernbert" | "jina-code"
        // (jinaai/jina-embeddings-v2-base-code, the code-specialized PR-4
        // candidate; all three are 768-dim so no vector migration).
        settings::MEMORY_EMBEDDER_MODEL => serde_json::json!("nomic"),
        settings::MEMORY_EMBEDDER_REEMBED_BATCH_SIZE => serde_json::json!(32),

        // Cross-encoder reranker (B2).
        // Enabled by default as of the B2f viability ablation (2026-06-17):
        // runs in its fast, CPU-viable configuration. The default model is
        // the int8 ms-marco-MiniLM-L6 cross-encoder (~22M): on the B2f code
        // gold set it matched the int8 gte-reranker-modernbert (~150M) on
        // ndcg@5 to within noise (+0.261 vs +0.270) at ~8× lower latency
        // (~540 ms vs ~4 s/query). `gte-reranker-modernbert-int8` remains
        // selectable for the quality ceiling (tolerable only at chat
        // frequency, or on GPU). Threads = auto, pool = 20; see reranker.rs.
        settings::MEMORY_RERANKER_ENABLED => serde_json::json!(true),
        settings::MEMORY_RERANKER_MODEL => serde_json::json!("minilm"),
        settings::MEMORY_RERANKER_POOL_SIZE => serde_json::json!(20),
        settings::MEMORY_RERANKER_BLEND_WEIGHT => serde_json::json!(0.6),
        settings::MEMORY_RERANKER_MAX_LATENCY_MS => serde_json::json!(200),
        settings::MEMORY_RERANKER_THREADS => serde_json::json!(0),

        // Repo-map graph precision (C3/C4).
        settings::REPO_MAP_SPECIFICITY_ENABLED => serde_json::json!(true),
        settings::REPO_MAP_SPECIFICITY_STOP_SYMBOL_THRESHOLD => serde_json::json!(0.5),
        settings::REPO_MAP_TYPED_EDGES_ENABLED => serde_json::json!(true),
        settings::REPO_MAP_SYMBOL_ENRICHMENT_ENABLED => serde_json::json!(false),
        // G2 / OD-2 (2026-07-19): symbol vectors default to the
        // code-specialized embedder (ndcg@5 +0.093 vs nomic, ~25%
        // faster CPU embeds on the PR-6 corpus); memory stays `nomic`.
        settings::REPO_MAP_EMBEDDER_MODEL => serde_json::json!("jina-code"),

        // Merged multi-scope retrieval (B3).
        // "merged" → no 0.70 early-exit, every scope flows into one
        // pool (the new default). "cascade" → legacy kill-switch path,
        // kept one release for debugging.
        settings::MEMORY_RETRIEVAL_PER_SCOPE_TOP_K => serde_json::json!(20),
        settings::MEMORY_RETRIEVAL_MAX_MERGED_POOL => serde_json::json!(50),

        // /remember UX (A2)
        settings::MEMORY_REMEMBER_DEFAULT_SCOPE => serde_json::json!("repo"),
        settings::MEMORY_REMEMBER_SHOW_SCOPE_BADGE => serde_json::json!(true),
        settings::MEMORY_REMEMBER_SHOW_SIMILARITY_ON_REINFORCE => serde_json::json!(true),

        // /forget + audit retention (Tier C / C2)
        settings::MEMORY_FORGET_USER_RETENTION_DAYS => serde_json::json!(30),
        settings::MEMORY_FORGET_SLEEP_RETENTION_DAYS => serde_json::json!(14),
        settings::MEMORY_FORGET_REQUIRE_CONFIRM_BULK => serde_json::json!(true),
        settings::MEMORY_FORGET_ALLOW_HISTORY_REDACTION => serde_json::json!(true),

        // MCP server (A5)
        settings::MCP_GAVIERO_ENABLED => serde_json::json!(true),
        settings::MCP_GAVIERO_EXPOSED_TOOLS => serde_json::json!([
            "memory_search",
            "memory_get",
            "memory_ping",
            "blast_radius",
            "node_doc",
            "repo_outline",
            "symbol_refs",
            "symbol_search",
            "symbol_doc",
            "memory_flag"
        ]),
        settings::MCP_GAVIERO_DISABLE_EXTERNAL => serde_json::json!(true),
        settings::MCP_GAVIERO_SHIM_BINARY => serde_json::json!("gaviero-mcp-shim"),
        settings::MCP_GAVIERO_CODEX_TRUST => serde_json::json!("unknown"),
        settings::MCP_GAVIERO_TRANSPORT => serde_json::json!("stdio"),
        settings::MCP_GAVIERO_TRANSPORT_BY_PROVIDER => serde_json::json!({}),
        settings::MCP_GAVIERO_HTTP_ENABLED => serde_json::json!(true),
        // No default on purpose: `Null` means "derive from the workspace
        // identity" (`identity::derive_mcp_http_port`).
        settings::MCP_GAVIERO_HTTP_PORT => serde_json::Value::Null,
        // D3: memory_flag ships enabled. The blast radius is bounded —
        // trust never drops below FLAG_TRUST_FLOOR, user and History rows
        // are untouchable, repeat flags are no-ops, and every applied
        // flag writes a reversible audit row.
        settings::MCP_FLAG_ENABLED => serde_json::json!(true),

        // context7 docs-lookup MCP server: opt-in (OD-6). It is a
        // network dependency, so a local-first default must not carry it
        // silently — set `mcp.context7.enabled = true` per workspace to
        // inject it. `url` defaults to the hosted streamable-HTTP endpoint
        // (no Node needed); empty string selects the `npx` stdio server.
        settings::MCP_CONTEXT7_ENABLED => serde_json::json!(false),
        settings::MCP_CONTEXT7_URL => {
            serde_json::json!(crate::mcp::config_synth::CONTEXT7_REMOTE_URL)
        }
        settings::MCP_CONTEXT7_COMMAND => serde_json::json!("npx"),
        settings::MCP_CONTEXT7_ARGS => serde_json::json!(["-y", "@upstash/context7-mcp"]),
        settings::MCP_CONTEXT7_REST_URL => {
            serde_json::json!(crate::mcp::config_synth::CONTEXT7_REST_BASE)
        }
        settings::MCP_EXTRA_SERVERS => serde_json::json!([]),
        // MCP permission policy: empty allow/deny = allow everything (the
        // historical default before the gaviero-level policy existed).
        settings::MCP_PERMISSIONS => serde_json::json!({ "allow": [], "deny": [] }),
        settings::MCP_REACH_ENFORCE => serde_json::json!(true),
        settings::MCP_REACH_MAX_AGE_DAYS => serde_json::json!(30),

        // Memory panel (A4)
        settings::UI_MEMORY_PANEL_RECENT_WINDOW_HOURS => serde_json::json!(24),

        // Agent-finish notifications (TUI)
        settings::NOTIFICATIONS_AGENT_FINISHED_ENABLED => serde_json::json!(true),
        settings::NOTIFICATIONS_AGENT_FINISHED_DESKTOP => serde_json::json!(true),
        settings::NOTIFICATIONS_AGENT_FINISHED_STATUS_BAR => serde_json::json!(true),

        // Agent-waiting notifications (TUI) — permission / AskUserQuestion
        settings::NOTIFICATIONS_AGENT_WAITING_ENABLED => serde_json::json!(true),
        settings::NOTIFICATIONS_AGENT_WAITING_DESKTOP => serde_json::json!(true),
        settings::NOTIFICATIONS_AGENT_WAITING_STATUS_BAR => serde_json::json!(true),

        // Tier B / B5 — session consolidator + sleeptime
        settings::MEMORY_SESSION_CONSOLIDATE_ON_CLOSE => serde_json::json!(false),
        settings::MEMORY_SESSION_IDLE_TIMEOUT_SEC => serde_json::json!(0),
        settings::MEMORY_SLEEPTIME_ENABLED => serde_json::json!(true),
        settings::MEMORY_SLEEPTIME_MIN_IDLE_MINUTES => serde_json::json!(10),
        settings::MEMORY_SLEEPTIME_WEEKLY_FORCE_RUN => serde_json::json!(true),
        settings::MEMORY_SLEEPTIME_NEAR_DUP_THRESHOLD => serde_json::json!(0.92),
        settings::MEMORY_SLEEPTIME_FIRST_RUN_REQUIRE_CONFIRM => serde_json::json!(true),


        // Remote sidecar. `REMOTE_PORT` deliberately has NO default:
        // absent/null means "derive from the workspace identity". Enabled by
        // default, but it only starts once `remote.relay.host` is set.
        settings::REMOTE_ENABLED => serde_json::json!(true),
        settings::REMOTE_MAX_FRAME_BYTES => serde_json::json!(262_144),
        settings::REMOTE_MAX_PROMPT_BYTES => serde_json::json!(131_072),
        settings::REMOTE_COMMAND_RATE_PER_SECOND => serde_json::json!(10),
        settings::REMOTE_TOKEN_SCOPE => serde_json::json!("machine"),
        settings::REMOTE_RELAY_HOST => serde_json::json!(""),
        settings::REMOTE_RELAY_SECRET => serde_json::json!(""),
        settings::REMOTE_RELAY_MACHINE => serde_json::json!(""),
        settings::REMOTE_RELAY_URL => serde_json::json!(""),

        // H3 PR-9 — opt-in foreign skill roots (empty = no extra FS reads).
        settings::SKILLS_EXTRA_ROOTS => serde_json::json!([]),
        settings::SKILLS_EMIT_ENABLED => serde_json::json!(false),
        settings::SKILLS_EMIT_MAX_BYTES => serde_json::json!(8192),
        settings::PROVIDERS_DSH_COMMAND => serde_json::json!("dsh"),
        settings::PROVIDERS_DSH_ARGS => serde_json::json!([]),
        settings::PROVIDERS_DSH_PROFILE => serde_json::json!("acp"),
        settings::PROVIDERS_DSH_CREDENTIAL_SOURCE => serde_json::json!("gaviero"),
        settings::PROVIDERS_AGY_COMMAND => serde_json::json!("agy"),
        settings::PROVIDERS_AGY_ARGS => serde_json::json!([]),

        _ => serde_json::Value::Null,
    }
}

/// Environment variable that relocates the user-wide `.gaviero/` directory
/// to `$GAVIERO_ROOT/.gaviero`.
pub const GAVIERO_ROOT_ENV: &str = "GAVIERO_ROOT";

/// Folder holding the user-wide `.gaviero/` directory: `$GAVIERO_ROOT` when
/// set and non-blank, otherwise the home directory (`$HOME` /
/// `%USERPROFILE%`). `None` only when neither resolves.
pub fn user_gaviero_root() -> Option<PathBuf> {
    gaviero_root_from(std::env::var_os(GAVIERO_ROOT_ENV), dirs::home_dir())
}

fn gaviero_root_from(
    env: Option<std::ffi::OsString>,
    home: Option<PathBuf>,
) -> Option<PathBuf> {
    let from_env = env
        .filter(|raw| !raw.to_string_lossy().trim().is_empty())
        .map(|raw| match raw.to_str() {
            Some(s) => expand_tilde_path(s),
            None => PathBuf::from(raw),
        })
        .map(|p| std::path::absolute(&p).unwrap_or(p));
    from_env.or(home)
}

/// User-wide gaviero directory: `<user_gaviero_root>/.gaviero`, holding
/// what every gaviero instance shares — `settings.json`, `secrets.toml`,
/// `skills/`. The workspace's own [`Workspace::gaviero_dir`] overrides it.
/// Machine state stays in [`home_gaviero_dir`].
pub fn user_gaviero_dir() -> Option<PathBuf> {
    user_gaviero_root().map(|root| root.join(".gaviero"))
}

/// Per-machine gaviero directory, always `~/.gaviero` regardless of
/// `GAVIERO_ROOT` (which may be shared between machines): remote token,
/// pinned TLS material and instance registry, dsh credential patch.
pub fn home_gaviero_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(".gaviero"))
}

/// Machine-level remote state root (Plan C V1 §2.1): `~/.gaviero/remote/`,
/// holding the machine bearer token, the shared TLS pair, and the instance
/// registry. `None` only when no home directory can be determined; callers
/// then fall back to the workspace root (Plan C invariant 17).
pub fn remote_machine_state_dir() -> Option<PathBuf> {
    home_gaviero_dir().map(|dir| dir.join("remote"))
}

/// User-wide settings file: `~/.gaviero/settings.json` on every OS
/// (`%USERPROFILE%\.gaviero\settings.json` on Windows; see
/// [`user_gaviero_root`] for `GAVIERO_ROOT`). Same tree as `remote/`.
/// `None` only when the root cannot be resolved.
pub fn user_settings_path() -> Option<PathBuf> {
    user_gaviero_dir().map(|dir| dir.join("settings.json"))
}

/// The user layer ([`user_settings_path`]); `Ok(None)` when it is missing.
/// The former `dirs::config_dir()/gaviero/settings.json` is never read.
fn load_user_settings() -> Result<Option<serde_json::Value>, SettingsParseError> {
    match user_settings_path() {
        Some(path) if path.is_file() => parse_user_settings_file(&path),
        _ => Ok(None),
    }
}

fn parse_user_settings_file(path: &Path) -> Result<Option<serde_json::Value>, SettingsParseError> {
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("failed to read user settings {}: {}", path.display(), e);
            return Ok(None);
        }
    };
    match serde_json::from_str(&content) {
        Ok(v) => Ok(Some(v)),
        Err(e) => {
            tracing::warn!("failed to parse user settings {}: {}", path.display(), e);
            Err(SettingsParseError::from_serde(path, &e))
        }
    }
}

/// Expand a leading `~` / `~/` / `~\` to the user's home directory.
pub fn expand_tilde_path(raw: &str) -> PathBuf {
    let raw = raw.trim();
    if raw == "~" {
        return dirs::home_dir().unwrap_or_else(|| PathBuf::from("~"));
    }
    let rest = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\"));
    if let Some(rest) = rest
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

fn extra_root_paths_from_value(val: &serde_json::Value) -> Vec<PathBuf> {
    if let Some(s) = val.as_str() {
        let s = s.trim();
        if s.is_empty() {
            return Vec::new();
        }
        return vec![expand_tilde_path(s)];
    }
    let Some(arr) = val.as_array() else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(expand_tilde_path)
        .collect()
}

/// Where the settings governing `folder` live: the directory holding the
/// nearest `*.gaviero-workspace` file that sits in `folder` or lists a folder
/// containing it, and the workspace folder (repo) `folder` belongs to. A path
/// inside `.gaviero/worktrees/` resolves for the folder owning the worktree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsLocation {
    /// Directory holding the `*.gaviero-workspace` file, when one applies.
    pub workspace_dir: Option<PathBuf>,
    /// The workspace folder containing `folder` (the listed folder, the
    /// worktree owner, or `folder` itself).
    pub repo: PathBuf,
}

impl SettingsLocation {
    pub fn of(folder: &Path) -> Self {
        let canonical = canonicalize_path(folder);
        let owner = strip_worktree_segment(&canonical);
        let start = owner.clone().unwrap_or(canonical);
        for dir in start.ancestors() {
            let files = workspace_files_in(dir);
            if files.is_empty() {
                continue;
            }
            if dir == start {
                return Self {
                    workspace_dir: Some(dir.to_path_buf()),
                    repo: dir.to_path_buf(),
                };
            }
            if let Some(repo) = files
                .iter()
                .find_map(|f| workspace_folder_containing(f, dir, &start))
            {
                return Self {
                    workspace_dir: Some(dir.to_path_buf()),
                    repo,
                };
            }
        }
        Self {
            workspace_dir: None,
            repo: owner.unwrap_or_else(|| folder.to_path_buf()),
        }
    }

    /// The folders whose `.gaviero/settings.json` apply, broadest first:
    /// [`user_gaviero_root`], the workspace directory, the repo. A folder
    /// that is two layers at once (single-folder mode) is listed once.
    pub fn layer_bases(&self) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = Vec::new();
        let candidates = user_gaviero_root()
            .into_iter()
            .chain(self.workspace_dir.clone())
            .chain(std::iter::once(self.repo.clone()));
        for base in candidates {
            let key = canonicalize_path(&base);
            if !out.iter().any(|b| canonicalize_path(b) == key) {
                out.push(base);
            }
        }
        out
    }
}

/// The directory holding the workspace-level `.gaviero/settings.json` for
/// `folder`: beside the `*.gaviero-workspace` file, else the repo folder
/// ([`SettingsLocation`]). In workspace mode it usually lies outside every
/// workspace folder.
pub fn settings_root_for(folder: &Path) -> PathBuf {
    let location = SettingsLocation::of(folder);
    location.workspace_dir.unwrap_or(location.repo)
}

/// The settings governing `folder`, layered like
/// [`Workspace::resolve_setting`]: `GAVIERO_ROOT/.gaviero/settings.json`,
/// then the workspace's, then the repo's; for each key the most specific
/// layer that sets it wins, and a layer's `"key+"` adds to it instead
/// ([`layered_value`]). Keys are looked up like `resolve_setting`
/// (`"a.b.c"` matches nested objects and flattened `"a.b"` keys alike). For
/// the readers that run without a [`Workspace`] (agent read policy, hooks,
/// spawn-time flags).
#[derive(Clone, Debug, Default)]
pub struct LayeredSettings {
    /// `(folder holding .gaviero/, parsed file)`, broadest first. Missing and
    /// unparseable files are left out.
    layers: Vec<(PathBuf, serde_json::Value)>,
    broken: Vec<PathBuf>,
    /// The resolved value of every key some layer sets as `"key+"`.
    appended: HashMap<String, serde_json::Value>,
}

impl LayeredSettings {
    pub fn for_folder(folder: &Path) -> Self {
        Self::from_bases(&SettingsLocation::of(folder).layer_bases())
    }

    /// Layers read from `<base>/.gaviero/settings.json`, broadest first.
    pub fn from_bases(bases: &[PathBuf]) -> Self {
        let mut out = Self::default();
        for base in bases {
            let path = base.join(".gaviero").join("settings.json");
            let Ok(body) = std::fs::read_to_string(&path) else {
                continue;
            };
            match serde_json::from_str::<serde_json::Value>(&body) {
                Ok(doc) => out.layers.push((base.clone(), doc)),
                Err(error) => {
                    tracing::warn!("Invalid settings at {}: {error}", path.display());
                    out.broken.push(path);
                }
            }
        }
        let mut keys = Vec::new();
        for (_, doc) in &out.layers {
            appended_keys(doc, "", &mut keys);
        }
        for key in keys {
            if let Some(value) = layered_value(out.layers.iter().map(|(_, doc)| doc), &key) {
                let value = value.into_owned();
                out.appended.insert(key, value);
            }
        }
        out
    }

    /// `key` (`a.b.c`) from the most specific layer that sets it, with any
    /// `"key+"` additions applied.
    pub fn get(&self, key: &str) -> Option<&serde_json::Value> {
        if let Some(value) = self.appended.get(key) {
            return Some(value);
        }
        self.layers.iter().rev().find_map(|(_, doc)| dot_get(doc, key))
    }

    /// The entries of the list `key`, each with the folder holding the
    /// `.gaviero/` of the layer that wrote it — the base for a relative
    /// path in that entry. Resolved like [`Self::get`]: a layer's `key`
    /// replaces the list, its `"key+"` appends to it. Entries are not
    /// deduplicated (the same relative path means different folders in
    /// different layers). A non-list `key` counts as an empty list.
    pub fn list_with_bases(&self, key: &str) -> Vec<(&Path, &serde_json::Value)> {
        let plus = format!("{key}+");
        let mut out: Vec<(&Path, &serde_json::Value)> = Vec::new();
        for (base, doc) in &self.layers {
            if let Some(value) = dot_get(doc, key) {
                out.clear();
                if let Some(items) = value.as_array() {
                    out.extend(items.iter().map(|item| (base.as_path(), item)));
                }
            }
            match dot_get(doc, &plus) {
                Some(serde_json::Value::Array(items)) => {
                    out.extend(items.iter().map(|item| (base.as_path(), item)));
                }
                Some(serde_json::Value::Null) | None => {}
                Some(single) => out.push((base.as_path(), single)),
            }
        }
        out
    }

    /// The folder holding the `.gaviero/` of the most specific layer that
    /// sets `key` — the base for relative paths in that value.
    pub fn defining_base(&self, key: &str) -> Option<&Path> {
        self.layers
            .iter()
            .rev()
            .find(|(_, doc)| dot_get(doc, key).is_some())
            .map(|(base, _)| base.as_path())
    }

    /// Settings files that exist but do not parse.
    pub fn broken(&self) -> &[PathBuf] {
        &self.broken
    }
}

/// `*.gaviero-workspace` files directly in `dir`.
fn workspace_files_in(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "gaviero-workspace") && p.is_file())
        .collect();
    files.sort();
    files
}

/// The folder listed in the workspace file `file` (in `dir`) that contains
/// `path`, the deepest when folders nest.
fn workspace_folder_containing(file: &Path, dir: &Path, path: &Path) -> Option<PathBuf> {
    let parsed = std::fs::read_to_string(file)
        .ok()
        .and_then(|body| serde_json::from_str::<WorkspaceFile>(&body).ok())?;
    parsed
        .folders
        .iter()
        .map(|f| {
            canonicalize_path(&if f.path.is_absolute() {
                f.path.clone()
            } else {
                dir.join(&f.path)
            })
        })
        .filter(|folder| path.starts_with(folder))
        .max_by_key(|folder| folder.as_os_str().len())
}

fn canonicalize_path(p: &Path) -> PathBuf {
    // Simplify away Windows' `\\?\` verbatim prefix — workspace folder
    // paths flow into shell cwds, prompts, and synthesized configs.
    p.canonicalize()
        .map(|c| crate::util::fs::simplify_path(&c))
        .unwrap_or_else(|_| p.to_path_buf())
}

/// If `path` lives inside a `.gaviero/worktrees/{id}/...` subtree,
/// return the parent of that segment (i.e., the folder that owns the
/// worktree). Otherwise `None`.
fn strip_worktree_segment(path: &Path) -> Option<PathBuf> {
    let components: Vec<_> = path.components().collect();
    for i in 0..components.len().saturating_sub(2) {
        if components[i].as_os_str() == ".gaviero" && components[i + 1].as_os_str() == "worktrees" {
            let parent: PathBuf = components[..i].iter().collect();
            return Some(parent);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn test_single_folder_workspace() {
        let ws = Workspace::single_folder(PathBuf::from("/tmp/test-project"));
        assert_eq!(ws.roots().len(), 1);
        assert_eq!(ws.roots()[0], Path::new("/tmp/test-project"));
    }

    #[test]
    fn trace_writes_needs_attribution() {
        let traced = |settings: &str| {
            let dir = tempfile::tempdir().unwrap();
            fs::create_dir_all(dir.path().join(".gaviero")).unwrap();
            fs::write(dir.path().join(".gaviero/settings.json"), settings).unwrap();
            let ws = Workspace::single_folder(dir.path().to_path_buf()).without_user_settings();
            ws.trace_writes(Some(dir.path()))
        };
        assert!(traced("{}"));
        assert!(!traced(r#"{ "turnReview": { "traceWrites": false } }"#));
        assert!(!traced(r#"{ "turnReview": { "attribution": false } }"#));
        assert!(!traced(
            r#"{ "turnReview": { "attribution": false, "traceWrites": true } }"#
        ));
    }

    #[test]
    fn test_load_workspace_file() {
        let dir = tempfile::tempdir().unwrap();
        let ws_path = dir.path().join("test.gaviero-workspace");
        let content = r#"{
            "folders": [
                { "path": "/home/user/project-a", "name": "Project A" },
                { "path": "/home/user/project-b" },
                { "path": "/home/user/project-c", "name": "Project C" }
            ],
            "settings": {
                "editor": { "tabSize": 2 }
            }
        }"#;
        fs::write(&ws_path, content).unwrap();

        let ws = Workspace::load(&ws_path).unwrap();
        assert_eq!(ws.roots().len(), 3);
        assert_eq!(ws.folders()[0].display_name(), "Project A");
        assert_eq!(ws.folders()[1].display_name(), "project-b");
    }

    #[test]
    fn repo_settings_override_the_workspace_file_across_reload_and_save() {
        let dir = tempfile::tempdir().unwrap();
        let member = dir.path().join("member");
        fs::create_dir_all(member.join(".gaviero")).unwrap();
        let member_settings = member.join(".gaviero/settings.json");
        let conflicting = r#"{"agent.permissions.bash.allowlist":["cargo"],"memberOnly":true}"#;
        fs::write(&member_settings, conflicting).unwrap();
        let ws_path = dir.path().join("custom.gaviero-workspace");
        fs::write(
            &ws_path,
            serde_json::to_string(&serde_json::json!({
                "folders": [{"path": member}],
                "settings": {"agent.permissions.bash.allowlist": ["git"], "embeddedOnly": true}
            }))
            .unwrap(),
        )
        .unwrap();
        fs::create_dir_all(dir.path().join(".gaviero")).unwrap();
        let settings_path = dir.path().join(".gaviero/settings.json");
        fs::write(
            &settings_path,
            r#"{"agent":{"permissions":{"bash":{"allowlist":["flutter"]}}}}"#,
        )
        .unwrap();
        let allowlist = settings::AGENT_PERMISSIONS_BASH_ALLOWLIST;
        let mut ws = Workspace::load(&ws_path).unwrap();
        assert_eq!(ws.settings_path(), settings_path);
        // The repo layer wins for its folder; without a folder, the
        // workspace file applies. Settings embedded in the workspace file
        // are never read.
        assert_eq!(
            ws.resolve_setting(allowlist, Some(&member)),
            serde_json::json!(["cargo"])
        );
        assert_eq!(ws.resolve_setting(allowlist, None), serde_json::json!(["flutter"]));
        assert_eq!(
            ws.resolve_setting_opt("memberOnly", Some(&member)),
            Some(serde_json::json!(true))
        );
        assert_eq!(ws.resolve_setting_opt("memberOnly", None), None);
        for root in [None, Some(member.as_path())] {
            assert_eq!(ws.resolve_setting_opt("embeddedOnly", root), None);
        }
        // Saves go to the workspace file; the repo file is left alone and
        // keeps overriding for its folder.
        ws.save_folder_setting(&member, allowlist, serde_json::json!([]))
            .unwrap();
        ws.save().unwrap();
        let mut ws = Workspace::load(&ws_path).unwrap();
        assert_eq!(ws.resolve_setting(allowlist, None), serde_json::json!([]));
        assert_eq!(
            ws.resolve_setting(allowlist, Some(&member)),
            serde_json::json!(["cargo"])
        );
        assert_eq!(fs::read_to_string(&member_settings).unwrap(), conflicting);
        fs::write(&settings_path, "{}").unwrap();
        fs::write(&member_settings, "{}").unwrap();
        ws.reload_settings_cache();
        ws.user_settings_cache = None;
        assert_eq!(ws.resolve_setting_opt(allowlist, Some(&member)), None);
        fs::remove_file(&settings_path).unwrap();
        ws.ensure_settings();
        assert!(settings_path.exists());
    }

    #[test]
    fn test_resolve_setting_workspace_level() {
        let ws = Workspace {
            folders: vec![],
            workspace_settings: serde_json::json!({
                "editor": { "tabSize": 2 }
            }),
            workspace_path: None,
            folder_settings_cache: HashMap::new(),
            user_settings_cache: None,
            settings_errors: Vec::new(),
        };
        assert_eq!(
            ws.resolve_setting("editor.tabSize", None),
            serde_json::json!(2)
        );
    }

    #[test]
    fn chat_injection_min_rerank_score_resolves() {
        let with = |settings: serde_json::Value| Workspace {
            folders: vec![],
            workspace_settings: settings,
            workspace_path: None,
            folder_settings_cache: HashMap::new(),
            user_settings_cache: None,
            settings_errors: Vec::new(),
        };
        let default = with(serde_json::json!({})).resolve_chat_injection_config(None);
        assert_eq!(default.min_rerank_score, 0.0);
        let set = with(serde_json::json!({
            "memory": { "chatInjection": { "minRerankScore": -3.5 } }
        }))
        .resolve_chat_injection_config(None);
        assert_eq!(set.min_rerank_score, -3.5);
    }

    #[test]
    fn test_resolve_setting_falls_to_default() {
        let ws = Workspace::single_folder(PathBuf::from("/tmp/test"));
        assert_eq!(
            ws.resolve_setting("editor.tabSize", None),
            serde_json::json!(4)
        );
    }

    #[test]
    fn extra_roots_default_empty() {
        let ws = Workspace::single_folder(PathBuf::from("/tmp/test"));
        assert_eq!(
            ws.resolve_setting(settings::SKILLS_EXTRA_ROOTS, None),
            serde_json::json!([])
        );
        assert!(ws.resolve_skill_extra_roots(None).is_empty());
        assert!(!ws.skill_extra_roots_is_malformed(None));
    }

    #[test]
    fn remote_relay_defaults_are_empty() {
        let dir = tempfile::tempdir().unwrap();
        let mut ws = Workspace::single_folder(dir.path().to_path_buf());
        ws.user_settings_cache = None;
        assert_eq!(
            ws.resolve_setting(settings::REMOTE_RELAY_HOST, None),
            serde_json::json!("")
        );
        assert_eq!(
            ws.resolve_setting(settings::REMOTE_RELAY_SECRET, None),
            serde_json::json!("")
        );
    }

    #[test]
    fn remote_relay_nested_json_overrides_reach_resolve_setting() {
        let dir = tempfile::tempdir().unwrap();
        let gaviero_dir = dir.path().join(".gaviero");
        fs::create_dir_all(&gaviero_dir).unwrap();
        fs::write(
            gaviero_dir.join("settings.json"),
            r#"{ "remote": { "relay": { "host": "gaviero.example.com", "secret": "s" } } }"#,
        )
        .unwrap();
        let ws = Workspace::single_folder(dir.path().to_path_buf());
        assert_eq!(
            ws.resolve_setting(settings::REMOTE_RELAY_HOST, None),
            serde_json::json!("gaviero.example.com")
        );
        assert_eq!(
            ws.resolve_setting(settings::REMOTE_RELAY_SECRET, None),
            serde_json::json!("s")
        );
        assert_eq!(
            ws.resolve_setting(settings::REMOTE_RELAY_MACHINE, None),
            serde_json::json!(""),
            "unset machine stays the empty default"
        );
    }

    #[test]
    fn resolve_sleeptime_config_reads_settings() {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::single_folder(dir.path().to_path_buf());
        let cfg = ws.resolve_sleeptime_config(None);
        assert!((cfg.near_dup_threshold - 0.92).abs() < 1e-6);

        let gaviero_dir = dir.path().join(".gaviero");
        fs::create_dir_all(&gaviero_dir).unwrap();
        fs::write(
            gaviero_dir.join("settings.json"),
            r#"{ "memory": {
                "sleeptime": { "nearDupThreshold": 0.8, "minIdleMinutes": 3 } } }"#,
        )
        .unwrap();
        let ws = Workspace::single_folder(dir.path().to_path_buf());
        let cfg = ws.resolve_sleeptime_config(None);
        assert_eq!(cfg.min_idle_minutes, 3);
        assert!((cfg.near_dup_threshold - 0.8).abs() < 1e-6);
    }

    #[test]
    fn user_settings_path_is_home_gaviero_not_xdg() {
        let path = user_settings_path().expect("home dir");
        assert_eq!(
            path.file_name().and_then(|n| n.to_str()),
            Some("settings.json")
        );
        assert_eq!(
            path.parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str()),
            Some(".gaviero")
        );
    }

    #[test]
    fn gaviero_root_defaults_to_home() {
        let home = PathBuf::from("/home/someone");
        assert_eq!(gaviero_root_from(None, Some(home.clone())), Some(home.clone()));
        assert_eq!(
            gaviero_root_from(Some("   ".into()), Some(home.clone())),
            Some(home),
            "a blank GAVIERO_ROOT is ignored"
        );
        assert_eq!(gaviero_root_from(None, None), None);
    }

    #[test]
    fn gaviero_root_env_wins_over_home() {
        let dir = tempfile::tempdir().unwrap();
        let root = gaviero_root_from(
            Some(dir.path().as_os_str().to_owned()),
            Some(PathBuf::from("/home/someone")),
        );
        assert_eq!(root.as_deref(), Some(dir.path()));
        assert_eq!(
            gaviero_root_from(Some(dir.path().as_os_str().to_owned()), None).as_deref(),
            Some(dir.path()),
            "GAVIERO_ROOT works without a home directory"
        );
    }

    #[test]
    fn gaviero_root_env_relative_is_made_absolute() {
        let root = gaviero_root_from(Some("relative/root".into()), None).unwrap();
        assert!(root.is_absolute());
        assert!(root.ends_with(Path::new("relative").join("root")));
    }

    #[test]
    fn malformed_user_settings_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(&path, "not json").unwrap();
        let err = parse_user_settings_file(&path).unwrap_err();
        assert_eq!(err.path, path);
        assert_eq!(err.line, 1);
    }

    #[test]
    fn unclosed_settings_object_is_reported_with_eof_position() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        fs::create_dir_all(root.join(".gaviero")).unwrap();
        let settings_path = root.join(".gaviero/settings.json");
        // `agent` is never closed — the shape of a real-world template bug.
        fs::write(
            &settings_path,
            "{\n  \"agent\": {\n    \"permissions\": {}\n  },\n  \"x\": 1\n",
        )
        .unwrap();
        let mut ws = Workspace::single_folder(root);
        ws.user_settings_cache = None;

        let errors: Vec<_> = ws
            .settings_errors()
            .iter()
            .filter(|e| e.path == settings_path)
            .collect();
        assert_eq!(errors.len(), 1, "recorded once, not per cascade level");
        let err = errors[0];
        assert!(err.unexpected_eof);
        assert_eq!(err.line, 6);
        assert_eq!(err.column, 0);
        assert_eq!(err.message, "EOF while parsing an object");
        assert_eq!(ws.resolve_setting_opt("x", None), None);

        fs::write(&settings_path, r#"{ "x": 1 }"#).unwrap();
        ws.reload_settings_cache();
        assert!(ws.settings_errors().iter().all(|e| e.path != settings_path));
        assert_eq!(
            ws.resolve_setting_opt("x", None),
            Some(serde_json::json!(1))
        );
    }

    #[test]
    fn workspace_mode_reports_the_authoritative_settings_file() {
        let dir = tempfile::tempdir().unwrap();
        let ws_path = dir.path().join("w.gaviero-workspace");
        fs::write(&ws_path, r#"{ "folders": [] }"#).unwrap();
        fs::create_dir_all(dir.path().join(".gaviero")).unwrap();
        let settings_path = dir.path().join(".gaviero/settings.json");
        fs::write(&settings_path, "{\n  \"a\": 1,\n  \"b\" 2\n}\n").unwrap();

        let ws = Workspace::load(&ws_path).unwrap();
        let err = ws
            .settings_errors()
            .iter()
            .find(|e| e.path == settings_path)
            .expect("authoritative file error recorded");
        assert!(!err.unexpected_eof);
        assert_eq!((err.line, err.column), (3, 7));
        assert_eq!(err.message, "expected `:`");
    }

    #[test]
    fn save_folder_setting_refuses_to_overwrite_unparseable_settings() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        fs::create_dir_all(root.join(".gaviero")).unwrap();
        let settings_path = root.join(".gaviero/settings.json");
        let broken = "{ \"keep\": \"me\"\n";
        fs::write(&settings_path, broken).unwrap();
        let mut ws = Workspace::single_folder(root.clone());

        let err = ws
            .save_folder_setting(
                &root,
                "mcp.gavieroServer.codexTrust",
                serde_json::json!("granted"),
            )
            .unwrap_err();
        assert!(err.to_string().contains("not valid JSON"), "{err}");
        assert_eq!(fs::read_to_string(&settings_path).unwrap(), broken);
    }

    #[test]
    fn extra_roots_tilde_and_array() {
        let dir = tempfile::tempdir().unwrap();
        let gaviero_dir = dir.path().join(".gaviero");
        fs::create_dir_all(&gaviero_dir).unwrap();
        fs::write(
            gaviero_dir.join("settings.json"),
            r#"{ "skills": { "extraRoots": ["~/.claude/skills", "  ", "C:/abs/codex"] } }"#,
        )
        .unwrap();
        let ws = Workspace::single_folder(dir.path().to_path_buf());
        let roots = ws.resolve_skill_extra_roots(None);
        assert_eq!(roots.len(), 2);
        if let Some(home) = dirs::home_dir() {
            assert_eq!(roots[0], home.join(".claude").join("skills"));
        }
        assert_eq!(roots[1], PathBuf::from("C:/abs/codex"));
    }

    #[test]
    fn extra_roots_accepts_lone_string() {
        let val = serde_json::json!("~/.codex/skills");
        let roots = extra_root_paths_from_value(&val);
        assert_eq!(roots.len(), 1);
        if let Some(home) = dirs::home_dir() {
            assert_eq!(roots[0], home.join(".codex").join("skills"));
        }
    }

    #[test]
    fn expand_tilde_path_identity_for_absolute() {
        let p = expand_tilde_path(" /tmp/skills ");
        assert_eq!(p, PathBuf::from("/tmp/skills"));
        assert_eq!(
            expand_tilde_path("~"),
            dirs::home_dir().unwrap_or_else(|| PathBuf::from("~"))
        );
    }

    #[test]
    fn test_resolve_setting_folder_override() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let gaviero_dir = root.join(".gaviero");
        fs::create_dir_all(&gaviero_dir).unwrap();
        fs::write(
            gaviero_dir.join("settings.json"),
            r#"{ "editor": { "tabSize": 8 } }"#,
        )
        .unwrap();

        let mut ws = Workspace {
            folders: vec![WorkspaceFolder {
                path: root.to_path_buf(),
                name: None,
            }],
            workspace_settings: serde_json::json!({
                "editor": { "tabSize": 2 }
            }),
            workspace_path: None,
            folder_settings_cache: HashMap::new(),
            user_settings_cache: None,
            settings_errors: Vec::new(),
        };
        ws.reload_settings_cache();
        assert_eq!(
            ws.resolve_setting("editor.tabSize", Some(root)),
            serde_json::json!(8)
        );
    }

    #[test]
    fn test_add_root_and_save() {
        let dir = tempfile::tempdir().unwrap();
        let ws_path = dir.path().join("test.gaviero-workspace");
        fs::write(&ws_path, r#"{"folders":[],"settings":{}}"#).unwrap();

        let mut ws = Workspace::load(&ws_path).unwrap();
        ws.add_root(PathBuf::from("/new/root"), Some("New Root".into()));
        ws.save().unwrap();

        let ws2 = Workspace::load(&ws_path).unwrap();
        assert_eq!(ws2.roots().len(), 1);
    }

    #[test]
    fn settings_root_for_member_folder_is_the_workspace_file_dir() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonicalize_path(dir.path());
        let member = root.join("app");
        let other = root.join("other");
        fs::create_dir_all(member.join("src")).unwrap();
        fs::create_dir_all(&other).unwrap();
        let doc = serde_json::json!({"folders": [{"path": member}, {"path": "other"}]});
        fs::write(root.join("ws.gaviero-workspace"), doc.to_string()).unwrap();

        assert_eq!(settings_root_for(&member), root);
        // Relative entries resolve against the workspace file's directory.
        assert_eq!(settings_root_for(&other), root);
        // A subdirectory (a Bash `cd`) and a worktree resolve the same way.
        assert_eq!(settings_root_for(&member.join("src")), root);
        let worktree = member.join(".gaviero").join("worktrees").join("w1");
        fs::create_dir_all(&worktree).unwrap();
        assert_eq!(settings_root_for(&worktree), root);
    }

    fn write_layer(base: &Path, body: &str) {
        fs::create_dir_all(base.join(".gaviero")).unwrap();
        fs::write(base.join(".gaviero/settings.json"), body).unwrap();
    }

    #[test]
    fn layered_settings_later_layers_override_earlier_ones() {
        let dir = tempfile::tempdir().unwrap();
        let (user, ws, repo) = (
            dir.path().join("user"),
            dir.path().join("ws"),
            dir.path().join("repo"),
        );
        write_layer(&user, r#"{"a":{"x":1,"y":1,"z":1},"list":[1],"u":true}"#);
        write_layer(&ws, r#"{"a.y":2,"a":{"z":2},"list":[2,2]}"#);
        write_layer(&repo, r#"{"a":{"z":3}}"#);
        let layered = LayeredSettings::from_bases(&[user.clone(), ws.clone(), repo.clone()]);
        let get = |k| layered.get(k).cloned();
        assert_eq!(get("a.x"), Some(serde_json::json!(1)));
        // A flattened key counts like a nested one.
        assert_eq!(get("a.y"), Some(serde_json::json!(2)));
        assert_eq!(get("a.z"), Some(serde_json::json!(3)));
        assert_eq!(get("list"), Some(serde_json::json!([2, 2])));
        assert_eq!(layered.defining_base("a.z"), Some(repo.as_path()));
        assert_eq!(layered.defining_base("a.y"), Some(ws.as_path()));
        assert_eq!(layered.defining_base("u"), Some(user.as_path()));
        assert!(layered.broken().is_empty());

        write_layer(&repo, "{ broken");
        let layered = LayeredSettings::from_bases(&[user, ws, repo.clone()]);
        assert_eq!(layered.get("a.z"), Some(&serde_json::json!(2)));
        assert_eq!(layered.broken(), [repo.join(".gaviero/settings.json")]);
    }

    #[test]
    fn plus_keys_add_to_the_broader_layers() {
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let (user, ws, repo) = (
            dir.path().join("user"),
            dir.path().join("ws"),
            dir.path().join("repo"),
        );
        write_layer(
            &user,
            r#"{"mcp":{"extraServers":[{"name":"a","url":"u1"},{"name":"b","url":"u2"}]},
                "list":["x"],"obj":{"k":1,"j":1},"n":1,
                "agent.permissions.read.extraFolders":["u-dir"]}"#,
        );
        write_layer(
            &ws,
            r#"{"mcp.extraServers+":[{"name":"b","url":"u3"},{"name":"c","url":"u4"}],
                "list+":"y","obj+":{"j":2},"n+":[5],
                "agent.network.allow+":["example.com"]}"#,
        );
        write_layer(
            &repo,
            r#"{"mcp":{"extraServers+":[{"name":"d","command":"x"}]},
                "list":["z"],"list+":["z","w"],
                "agent":{"permissions":{"read":{"extraFolders+":["r-dir"]}}}}"#,
        );
        let layered = LayeredSettings::from_bases(&[user.clone(), ws.clone(), repo.clone()]);
        // Appended in order; a same-named entry replaces the inherited one.
        assert_eq!(
            layered.get("mcp.extraServers"),
            Some(&json!([
                {"name":"a","url":"u1"},
                {"name":"b","url":"u3"},
                {"name":"c","url":"u4"},
                {"name":"d","command":"x"}
            ]))
        );
        // A plain key resets the list; the same layer's `+` then adds,
        // skipping values already present.
        assert_eq!(layered.get("list"), Some(&json!(["z", "w"])));
        assert_eq!(layered.get("obj"), Some(&json!({"k": 1, "j": 2})));
        // Nothing can be added to a scalar.
        assert_eq!(layered.get("n"), Some(&json!(1)));
        // With no layer setting the key, `+` adds to the built-in default.
        let allow = layered.get(settings::AGENT_NETWORK_ALLOW).unwrap();
        let allow = allow.as_array().unwrap();
        assert!(allow.contains(&json!("*.anthropic.com")) && allow.last() == Some(&json!("example.com")));
        // Entries keep the folder of the layer that wrote them.
        let folders: Vec<(&Path, &serde_json::Value)> =
            layered.list_with_bases(settings::AGENT_PERMISSIONS_READ_EXTRA_FOLDERS);
        assert_eq!(
            folders,
            [(user.as_path(), &json!("u-dir")), (repo.as_path(), &json!("r-dir"))]
        );

    }

    #[test]
    fn workspace_resolve_setting_applies_plus_keys() {
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let root = canonicalize_path(dir.path());
        let app = root.join("app");
        let lib = root.join("lib");
        fs::create_dir_all(&app).unwrap();
        fs::create_dir_all(&lib).unwrap();
        let ws_path = root.join("ws.gaviero-workspace");
        let doc = json!({"folders": [{"path": app}, {"path": lib}]});
        fs::write(&ws_path, doc.to_string()).unwrap();
        write_layer(&root, r#"{"mcp.extraServers+":[{"name":"plus-test-ws","url":"u1"}]}"#);
        write_layer(&app, r#"{"mcp":{"extraServers+":[{"name":"plus-test-app","url":"u2"}]}}"#);
        write_layer(&lib, r#"{"mcp.extraServers":[{"name":"plus-test-lib","url":"u3"}]}"#);

        let ws = Workspace::load(&ws_path).unwrap();
        let names = |root: Option<&Path>| -> Vec<String> {
            ws.resolve_setting(settings::MCP_EXTRA_SERVERS, root)
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|s| s["name"].as_str())
                .map(str::to_string)
                .collect()
        };
        // The user layer is the real `$GAVIERO_ROOT`, so only the workspace
        // and repo entries (always last, in order) are checked.
        let app_names = names(Some(&app));
        assert!(app_names.ends_with(&["plus-test-ws".into(), "plus-test-app".into()]), "{app_names:?}");
        let ws_names = names(None);
        assert!(ws_names.ends_with(&["plus-test-ws".into()]), "{ws_names:?}");
        // A plain repo key still replaces everything above it.
        assert_eq!(names(Some(&lib)), ["plus-test-lib"]);
        assert_eq!(ws.resolve_setting_opt("never.set", Some(&app)), None);
    }

    #[test]
    fn settings_location_names_the_workspace_and_the_repo() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonicalize_path(dir.path());
        let member = root.join("app");
        fs::create_dir_all(member.join("src")).unwrap();
        let doc = serde_json::json!({"folders": [{"path": member}]});
        fs::write(root.join("ws.gaviero-workspace"), doc.to_string()).unwrap();
        let location = SettingsLocation::of(&member.join("src"));
        assert_eq!(location.workspace_dir.as_deref(), Some(root.as_path()));
        assert_eq!(location.repo, member);
        let bases = location.layer_bases();
        assert_eq!(&bases[bases.len() - 2..], [root.clone(), member.clone()]);
    }

    #[test]
    fn workspace_mode_repo_settings_override_workspace_settings() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonicalize_path(dir.path());
        let app = root.join("app");
        let lib = root.join("lib");
        fs::create_dir_all(&app).unwrap();
        fs::create_dir_all(&lib).unwrap();
        let ws_path = root.join("ws.gaviero-workspace");
        let doc = serde_json::json!({"folders": [{"path": app}, {"path": lib}]});
        fs::write(&ws_path, doc.to_string()).unwrap();
        write_layer(&root, r#"{"editor":{"tabSize":4,"insertSpaces":false}}"#);
        write_layer(&app, r#"{"editor":{"tabSize":2}}"#);

        let ws = Workspace::load(&ws_path).unwrap();
        assert_eq!(ws.resolve_setting("editor.tabSize", Some(&app)), serde_json::json!(2));
        assert_eq!(
            ws.resolve_setting("editor.insertSpaces", Some(&app)),
            serde_json::json!(false)
        );
        assert_eq!(ws.resolve_setting("editor.tabSize", Some(&lib)), serde_json::json!(4));
        assert_eq!(ws.resolve_setting("editor.tabSize", None), serde_json::json!(4));
    }

    #[test]
    fn single_folder_member_still_gets_the_workspace_layer() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonicalize_path(dir.path());
        let app = root.join("app");
        fs::create_dir_all(&app).unwrap();
        let doc = serde_json::json!({"folders": [{"path": app}]});
        fs::write(root.join("ws.gaviero-workspace"), doc.to_string()).unwrap();
        write_layer(&root, r#"{"editor":{"tabSize":4},"mcp.extraServers":{"x":{}}}"#);
        write_layer(&app, r#"{"editor.tabSize":2}"#);

        let ws = Workspace::single_folder(app.clone());
        for root in [None, Some(app.as_path())] {
            assert_eq!(ws.resolve_setting("editor.tabSize", root), serde_json::json!(2));
            assert_eq!(
                ws.resolve_setting("mcp.extraServers", root),
                serde_json::json!({"x": {}})
            );
        }
        let layered = LayeredSettings::for_folder(&app);
        assert_eq!(layered.get("editor.tabSize"), Some(&serde_json::json!(2)));
        assert_eq!(layered.get("mcp.extraServers"), Some(&serde_json::json!({"x": {}})));
    }

    #[test]
    fn settings_root_for_unlisted_folder_is_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonicalize_path(dir.path());
        let listed = root.join("listed");
        let loose = root.join("loose");
        fs::create_dir_all(&listed).unwrap();
        fs::create_dir_all(&loose).unwrap();
        let doc = serde_json::json!({"folders": [{"path": listed}]});
        fs::write(root.join("ws.gaviero-workspace"), doc.to_string()).unwrap();

        assert_eq!(settings_root_for(&loose), loose);
        let worktree = loose.join(".gaviero").join("worktrees").join("w1");
        fs::create_dir_all(&worktree).unwrap();
        assert_eq!(settings_root_for(&worktree), loose);
        // A workspace file inside the folder itself is the one it opens.
        fs::write(loose.join("own.gaviero-workspace"), r#"{"folders":[]}"#).unwrap();
        assert_eq!(settings_root_for(&loose), loose);
    }

    #[test]
    fn config_roots_finds_dot_dirs_at_workspace_file_level() {
        let dir = tempfile::tempdir().unwrap();
        let ws_path = dir.path().join("project.gaviero-workspace");
        fs::write(&ws_path, r#"{"folders":[],"settings":{}}"#).unwrap();
        fs::create_dir_all(dir.path().join(".claude")).unwrap();
        fs::create_dir_all(dir.path().join(".gaviero")).unwrap();

        let ws = Workspace::load(&ws_path).unwrap();
        let roots = ws.config_roots();
        assert_eq!(roots.len(), 2);
        assert!(roots[0].ends_with(".claude"));
        assert!(roots[1].ends_with(".gaviero"));
    }

    #[test]
    fn config_roots_falls_back_to_parent_level() {
        let outer = tempfile::tempdir().unwrap();
        let inner = outer.path().join("nested");
        fs::create_dir_all(&inner).unwrap();
        let ws_path = inner.join("project.gaviero-workspace");
        fs::write(&ws_path, r#"{"folders":[],"settings":{}}"#).unwrap();
        fs::create_dir_all(outer.path().join(".gaviero")).unwrap();

        let ws = Workspace::load(&ws_path).unwrap();
        let roots = ws.config_roots();
        assert_eq!(roots.len(), 1);
        assert!(roots[0].starts_with(outer.path()));
        assert!(roots[0].ends_with(".gaviero"));
    }

    #[test]
    fn config_roots_prefers_same_level_over_parent() {
        let outer = tempfile::tempdir().unwrap();
        let inner = outer.path().join("nested");
        fs::create_dir_all(&inner).unwrap();
        let ws_path = inner.join("project.gaviero-workspace");
        fs::write(&ws_path, r#"{"folders":[],"settings":{}}"#).unwrap();
        fs::create_dir_all(outer.path().join(".claude")).unwrap();
        fs::create_dir_all(inner.join(".claude")).unwrap();

        let ws = Workspace::load(&ws_path).unwrap();
        let roots = ws.config_roots();
        assert_eq!(roots.len(), 1);
        assert!(roots[0].starts_with(&inner));
    }

    #[test]
    fn config_roots_empty_for_single_folder_mode() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".gaviero")).unwrap();
        let ws = Workspace::single_folder(dir.path().to_path_buf());
        assert!(ws.config_roots().is_empty());
    }

    #[test]
    fn config_roots_skips_dirs_already_inside_a_folder_root() {
        let dir = tempfile::tempdir().unwrap();
        let ws_path = dir.path().join("project.gaviero-workspace");
        let folder = canonicalize_path(dir.path()).to_string_lossy().to_string();
        let body = format!(
            r#"{{"folders":[{{"path":"{}"}}],"settings":{{}}}}"#,
            folder.replace('\\', "\\\\")
        );
        fs::write(&ws_path, body).unwrap();
        fs::create_dir_all(dir.path().join(".claude")).unwrap();
        fs::create_dir_all(dir.path().join(".gaviero")).unwrap();

        let ws = Workspace::load(&ws_path).unwrap();
        assert!(
            ws.config_roots().is_empty(),
            "config dirs at folder root should not be re-listed"
        );
    }

    #[test]
    fn config_roots_skips_parent_level_dirs_already_inside_a_folder_root() {
        let outer = tempfile::tempdir().unwrap();
        let inner = outer.path().join("nested");
        fs::create_dir_all(&inner).unwrap();
        let ws_path = inner.join("project.gaviero-workspace");
        let folder = canonicalize_path(outer.path())
            .to_string_lossy()
            .to_string();
        let body = format!(
            r#"{{"folders":[{{"path":"{}"}}],"settings":{{}}}}"#,
            folder.replace('\\', "\\\\")
        );
        fs::write(&ws_path, body).unwrap();
        fs::create_dir_all(outer.path().join(".gaviero")).unwrap();

        let ws = Workspace::load(&ws_path).unwrap();
        assert!(
            ws.config_roots().is_empty(),
            "parent-level config dir already inside a folder root should not be re-listed"
        );
    }

    #[test]
    fn config_roots_kept_when_no_folder_root_owns_them() {
        let dir = tempfile::tempdir().unwrap();
        let ws_path = dir.path().join("project.gaviero-workspace");
        let other = dir.path().join("other");
        fs::create_dir_all(&other).unwrap();
        let folder = canonicalize_path(&other).to_string_lossy().to_string();
        let body = format!(
            r#"{{"folders":[{{"path":"{}"}}],"settings":{{}}}}"#,
            folder.replace('\\', "\\\\")
        );
        fs::write(&ws_path, body).unwrap();
        fs::create_dir_all(dir.path().join(".gaviero")).unwrap();

        let ws = Workspace::load(&ws_path).unwrap();
        let roots = ws.config_roots();
        assert_eq!(roots.len(), 1);
        assert!(roots[0].ends_with(".gaviero"));
    }

    #[test]
    fn test_dot_get() {
        let val = serde_json::json!({"a": {"b": {"c": 42}}});
        assert_eq!(dot_get(&val, "a.b.c"), Some(&serde_json::json!(42)));
        assert_eq!(dot_get(&val, "a.b"), Some(&serde_json::json!({"c": 42})));
        assert_eq!(dot_get(&val, "x.y"), None);

        // Flat dotted keys written as a single top-level key also resolve.
        let flat = serde_json::json!({"repoMap.symbolEnrichment.enabled": true});
        assert_eq!(
            dot_get(&flat, "repoMap.symbolEnrichment.enabled"),
            Some(&serde_json::json!(true))
        );
        // Exact flat-key match wins over a partial nested object…
        let mixed = serde_json::json!({"a": {"z": 1}, "a.b": 2});
        assert_eq!(dot_get(&mixed, "a.b"), Some(&serde_json::json!(2)));
        // …and nested traversal still works when no flat key exists.
        assert_eq!(dot_get(&mixed, "a.z"), Some(&serde_json::json!(1)));
    }

    #[test]
    fn folder_for_path_picks_longest_match() {
        let outer = tempfile::tempdir().unwrap();
        let inner = outer.path().join("nested");
        fs::create_dir_all(&inner).unwrap();

        let mut ws = Workspace::single_folder(outer.path().to_path_buf());
        ws.add_root(inner.clone(), None);

        let file_in_inner = inner.join("file.rs");
        fs::write(&file_in_inner, "").unwrap();
        let resolved = ws.folder_for_path(&file_in_inner).unwrap();
        // Both folders contain file_in_inner; longer (inner) wins.
        let resolved_canonical = canonicalize_path(resolved);
        assert_eq!(resolved_canonical, canonicalize_path(&inner));
    }

    #[test]
    fn folder_for_path_returns_none_when_outside() {
        let outer = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let ws = Workspace::single_folder(outer.path().to_path_buf());
        let file_outside = other.path().join("file.rs");
        fs::write(&file_outside, "").unwrap();
        assert!(ws.folder_for_path(&file_outside).is_none());
    }

    #[test]
    fn folder_for_worktree_path_strips_worktree_segment() {
        let folder = tempfile::tempdir().unwrap();
        let worktree_file = folder.path().join(".gaviero/worktrees/abc123/src/lib.rs");
        std::fs::create_dir_all(worktree_file.parent().unwrap()).unwrap();
        std::fs::write(&worktree_file, "").unwrap();

        let ws = Workspace::single_folder(folder.path().to_path_buf());
        let resolved = ws.folder_for_worktree_path(&worktree_file).unwrap();
        assert_eq!(
            canonicalize_path(resolved),
            canonicalize_path(folder.path())
        );
    }

    #[test]
    fn folder_for_worktree_path_falls_back_to_normal_lookup() {
        let folder = tempfile::tempdir().unwrap();
        let normal_file = folder.path().join("src/lib.rs");
        std::fs::create_dir_all(normal_file.parent().unwrap()).unwrap();
        std::fs::write(&normal_file, "").unwrap();

        let ws = Workspace::single_folder(folder.path().to_path_buf());
        let resolved = ws.folder_for_worktree_path(&normal_file).unwrap();
        assert_eq!(
            canonicalize_path(resolved),
            canonicalize_path(folder.path())
        );
    }

    #[test]
    fn strip_worktree_segment_no_match() {
        let p = PathBuf::from("/foo/bar/.gaviero/settings.json");
        assert!(strip_worktree_segment(&p).is_none());
    }
}
