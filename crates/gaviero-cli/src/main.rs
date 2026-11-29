mod state;

use std::io::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use clap::Parser;

use gaviero_core::observer::{AcpObserver, SwarmObserver};
use gaviero_core::swarm::live_run::{CliRunStore, LiveRun, LiveRunHandle, LiveUpdate, PlannedAgent};
use gaviero_core::script_profiles::ProfileCatalog;
use gaviero_core::scripts::ScriptCatalog;
use gaviero_core::swarm::models::{AgentStatus, SwarmResult, WorkUnit};

impl std::fmt::Display for OutputFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OutputFormat::Text => f.write_str("text"),
            OutputFormat::Json => f.write_str("json"),
        }
    }
}

/// Output format for results.
#[derive(clap::ValueEnum, Clone, Debug, Default)]
enum OutputFormat {
    #[default]
    Text,
    Json,
}

#[derive(Parser, Debug)]
#[command(name = "gaviero-cli", version, about = "Headless AI agent task runner")]
struct Cli {
    /// Path to the git repository root (`execution repo` workflows).
    #[arg(long, default_value = ".", conflicts_with = "workspace")]
    repo: PathBuf,

    /// Data directory for `execution document` workflows (no git lifecycle).
    /// Defaults to the plan file's directory when `--var PLAN_FILE=...` is set.
    #[arg(long, conflicts_with = "repo")]
    workspace: Option<PathBuf>,

    /// Single task description (creates one WorkUnit with full repo scope).
    #[arg(long, conflicts_with_all = ["work_units", "script", "plan"])]
    task: Option<String>,

    /// JSON array of WorkUnit definitions.
    #[arg(long, conflicts_with_all = ["task", "script", "plan"])]
    work_units: Option<String>,

    /// Path to a .gaviero DSL script file.
    #[arg(long, conflicts_with_all = ["task", "work_units", "plan"])]
    script: Option<PathBuf>,

    /// Path to a PlanDocument JSON file (loops + fanout preserved).
    #[arg(long, conflicts_with_all = ["task", "work_units", "script"])]
    plan: Option<PathBuf>,

    /// Inline value to substitute for every `{{PROMPT}}` placeholder in the
    /// DSL script. Also becomes the full prompt for any agent without a
    /// `prompt` field. Mutually exclusive with `--prompt-file` (use that
    /// when the text is long enough to warrant its own file).
    /// Only valid with `--script`.
    #[arg(long, requires = "script", conflicts_with_all = ["task", "work_units", "prompt_file"])]
    prompt: Option<String>,

    /// Path to a file whose contents replace every `{{PROMPT}}` placeholder in
    /// the DSL script. Also becomes the full prompt for any agent without a
    /// `prompt` field. Only valid with `--script`.
    #[arg(long, requires = "script", conflicts_with_all = ["task", "work_units"])]
    prompt_file: Option<PathBuf>,

    /// Pick a workflow `<name>` declared in the DSL script. Required when
    /// the script defines more than one workflow; for a single-workflow
    /// script (or no workflows at all) the compiler auto-selects.
    /// Only valid with `--script`.
    #[arg(long, requires = "script", conflicts_with_all = ["task", "work_units"])]
    workflow: Option<String>,

    /// Auto-accept all changes (no interactive review).
    #[arg(long)]
    auto_accept: bool,

    /// Maximum parallel agents (reserved for M3b, currently sequential).
    #[arg(long, default_value = "1")]
    max_parallel: usize,

    /// Model spec to use for synthetic task execution and as the default runtime model.
    /// Canonical form is `provider:model` — e.g. `claude:sonnet`, `claude:opus`,
    /// `codex:gpt-6.1-sol`, `ollama:qwen2.5-coder:7b`. Defaults to workspace agent.model,
    /// then `claude:sonnet`.
    #[arg(long)]
    model: Option<String>,

    /// Model spec to use for coordinated planning.
    /// Defaults to --model, then workspace agent.coordinator.model, then `claude:sonnet`.
    #[arg(long)]
    coordinator_model: Option<String>,

    /// Override the Ollama base URL.
    /// Defaults to workspace agent.ollamaBaseUrl, then http://localhost:11434.
    #[arg(long)]
    ollama_base_url: Option<String>,

    /// Override the write namespace (default: from settings or folder name).
    #[arg(long)]
    namespace: Option<String>,

    /// Additional namespaces to read from (can be specified multiple times).
    #[arg(long = "read-ns")]
    read_ns: Vec<String>,

    /// Output format.
    #[arg(long, default_value_t = OutputFormat::Text)]
    format: OutputFormat,

    /// Use coordinated planning: emits a .gaviero plan file for review and exits.
    /// Requires --task. Produces a .gaviero DSL file for review before execution.
    #[arg(long)]
    coordinated: bool,

    /// Resume a previous run that was interrupted. Loads the checkpoint from
    /// `.gaviero/state/<plan-hash>.json` and skips already-completed nodes.
    #[arg(long)]
    resume: bool,

    /// When a provider usage/rate limit stops agents, wait and resume the
    /// run from its checkpoint once the limit clears. Each check sends one
    /// short prompt to every limited model (see --limit-check-minutes).
    #[arg(long = "wait-on-limit")]
    wait_on_limit: bool,

    /// Minutes between provider-limit checks with --wait-on-limit.
    #[arg(
        long = "limit-check-minutes",
        default_value_t = 15,
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    limit_check_minutes: u64,

    /// Ignore artefacts already present in a `loop` block's `OUT_DIR` and
    /// restart every loop at the `iter_start` its script declares.
    ///
    /// By default a consensus loop whose `OUT_DIR` already holds a complete
    /// versioned round (e.g. `<id>-refine-plan-v3.md` for every reviewer)
    /// continues at the next iteration instead of overwriting it. Pass
    /// `--fresh` to start the panel over — existing files are then replaced.
    #[arg(long)]
    fresh: bool,

    /// Run against throwaway state instead of the workspace the TUI would
    /// open here.
    ///
    /// By default a run searches its root and the parent folders for a
    /// gaviero workspace — a folder with `.gaviero/settings.json` or
    /// `.gaviero/memory.db`, loaded through a `*.gaviero-workspace` file
    /// when one lists it — and reads and writes that workspace's memory.
    /// With `--isolated`, or when the search finds nothing, memory, the code
    /// graph and MCP telemetry live in a temp directory removed at exit;
    /// settings are still read. Refused while another gaviero process
    /// serves the run root (close it or pass `--no-mcp`). Runs only:
    /// memory and admin commands always use the discovered workspace.
    #[arg(long)]
    isolated: bool,

    /// Wall-clock cap for the whole run, in seconds (0 = no cap).
    ///
    /// Termination is already guaranteed by each agent's dispatch budget
    /// (DSL `agent { timeout <secs> }`, default 3600); this is the outer cap
    /// for cost and latency. On expiry the run stops between agents and keeps
    /// every artefact written so far, so `--resume` can continue from them.
    #[arg(long, default_value = "0")]
    run_timeout: u64,

    /// Maximum inner-loop retries per attempt (iteration mode).
    #[arg(long, default_value = "5")]
    max_retries: u32,

    /// Number of independent attempts for BestOfN strategy.
    #[arg(long, default_value = "1")]
    attempts: u32,

    /// Generate failing tests before the edit loop (TDD red phase).
    #[arg(long)]
    test_first: bool,

    /// Disable iteration — single pass only (overrides --max-retries).
    #[arg(long)]
    no_iterate: bool,

    /// Write structured JSON trace logs to this file (enables DEBUG-level tracing).
    #[arg(long)]
    trace: Option<PathBuf>,

    /// Enable INFO-level logging to stderr. Use twice (-vv) for DEBUG.
    #[arg(long = "verbose", short = 'v', action = clap::ArgAction::Count)]
    verbose: u8,

    /// Output path for the generated .gaviero DSL plan file (--coordinated only).
    /// Defaults to tmp/gaviero_plan_<timestamp>.gaviero inside the repo.
    #[arg(long, requires = "coordinated")]
    output: Option<PathBuf>,

    /// Build or update the code knowledge graph, print stats, and exit.
    /// Pass `--enrich` to run rustdoc symbol enrichment (S2.1) after the
    /// graph scan. Requires a successful `cargo build` and a nightly
    /// toolchain for `cargo rustdoc --output-format json` (`rustup toolchain install nightly`).
    #[arg(long)]
    graph: bool,

    /// With `--graph`, run rustdoc JSON enrichment into `symbol_docs`
    /// (S2.1 / S2.2). Never runs at workspace-open — explicit only.
    #[arg(long, requires = "graph")]
    enrich: bool,

    /// With `--graph --enrich`, skip embedding vectors (signatures/docs only).
    #[arg(long, requires = "enrich")]
    enrich_no_embed: bool,

    /// Delete local branches matching `gaviero/*` (left over from prior
    /// swarm runs — agent worktrees and stacked-loop iteration branches).
    /// Dry-run by default: prints the matching branches and exits.
    /// Pass `--force` to actually delete. The currently checked-out branch
    /// is always skipped, and `git worktree prune` is run first.
    #[arg(long = "cleanup-branches")]
    cleanup_branches: bool,

    /// With `--cleanup-branches`, actually delete the matched branches
    /// (without this flag the command only previews).
    #[arg(long, requires = "cleanup_branches")]
    force: bool,

    /// Folder name or glob pattern to exclude from repo-map scanning.
    /// Can be specified multiple times and/or as a comma-separated list
    /// (e.g. `--exclude node_modules,docs/**`). A bare name like `node_modules`
    /// matches any directory with that basename at any depth; patterns
    /// containing `/` are glob-matched against paths relative to `--repo`
    /// (e.g. `docs/**`).
    #[arg(long = "exclude", value_delimiter = ',')]
    exclude: Vec<String>,

    /// Override a `vars {}` entry in a DSL script. Format: KEY=VALUE.
    /// Can be specified multiple times (e.g. `--var LOG_DIR=out --var FOO=bar`).
    /// CLI overrides beat script-level vars but not agent-level vars.
    /// Only valid with `--script`.
    #[arg(long = "var", requires = "script")]
    vars: Vec<String>,

    /// Supply a workflow list `param <name>` declared in a DSL script.
    /// Format: `NAME=VALUE`, where the value is a comma-separated list of
    /// `id=tier` entries (e.g. `--param roster=claude=top-claude,codex=top-codex`),
    /// bare ids (`a,b`), or a DSL list literal
    /// (`--param 'topics=[{id "a" focus "x"} {id "b" tier high}]'`).
    /// Required params without a default fail compilation when absent.
    /// Can be specified multiple times. Only valid with `--script`.
    #[arg(long = "param", requires = "script")]
    params: Vec<String>,

    /// Run one agent of a DSL script on another tier. Format: `AGENT=TIER`
    /// (e.g. `--tier verifier=medium-codex`). Overrides the workflow's
    /// `tiers { }` entry for that agent, which overrides the tier the agent
    /// declares. Can be specified multiple times. Only valid with `--script`.
    #[arg(long = "tier", value_name = "AGENT=TIER", requires = "script")]
    agent_tiers: Vec<String>,

    /// Model profile for a DSL script: the name of a
    /// `.gaviero/dsl/profiles/<name>.gaviero` file (workspace folders first, then
    /// the workspace layer, then `$GAVIERO_ROOT`), or a path to a `.gaviero`
    /// file. It is the only place a tier gets its model. Without this flag
    /// the profile named `default` is used. Only valid with `--script`.
    #[arg(long = "profile", value_name = "NAME|PATH", requires = "script")]
    profile: Option<String>,

    /// Point one tier of the model profile at another of the profile's
    /// clients for this run. Format: `TIER=CLIENT` (e.g. `--tier-client
    /// high=sol` runs every `high` agent on the profile's `sol` client). A
    /// tier the profile lacks is added. The profile file is not changed and
    /// stays the only place a model is declared. Can be specified multiple
    /// times. Only valid with `--script`.
    #[arg(long = "tier-client", value_name = "TIER=CLIENT", requires = "script")]
    tier_clients: Vec<String>,

    /// Run one tier of the model profile at another effort for this run.
    /// Format: `TIER=EFFORT` (e.g. `--tier-effort high=xhigh`). Applies to
    /// the tier's client, or the one `--tier-client` gives it; other tiers on
    /// the same client keep theirs. The model must offer that effort.
    /// Can be specified multiple times. Only valid with `--script`.
    #[arg(long = "tier-effort", value_name = "TIER=EFFORT", requires = "script")]
    tier_efforts: Vec<String>,

    /// Print the N most recent retrieval manifests (Tier S / S4) and exit.
    /// Useful for auditing what memory was injected into recent chat turns.
    #[arg(long = "manifest-last")]
    manifest_last: Option<usize>,

    /// Print the manifest(s) for a specific turn id and exit.
    /// Pairs with the `turn_id` logged by the chat path on injection.
    #[arg(long = "manifest-turn")]
    manifest_turn: Option<String>,

    /// Run the Tier 1 retrieval smoke test against the workspace
    /// `memory.db` using the given JSONL fixture and exit. Prints
    /// recall@1/5/10 and MRR. Exit code is non-zero when recall@5
    /// drops more than `--eval-tolerance` against the baseline (if a
    /// baseline file exists at `<fixture>.baseline.json`).
    #[arg(long = "eval-fixture")]
    eval_fixture: Option<PathBuf>,

    /// Recall@5 regression tolerance for `--eval-fixture` (default 0.02).
    #[arg(long = "eval-tolerance", default_value = "0.02")]
    eval_tolerance: f32,

    /// Write the fresh report to this path. With no path supplied,
    /// writes to `<fixture>.last.json`. Has no effect without
    /// `--eval-fixture`.
    #[arg(long = "eval-report-out")]
    eval_report_out: Option<PathBuf>,

    /// Update the baseline at `<fixture>.baseline.json` to the result
    /// of this run. Use after intentional improvements to lock the
    /// regression gate at the new value.
    #[arg(long = "eval-update-baseline")]
    eval_update_baseline: bool,

    /// Tier B / T0: when set, a missing baseline is **not** an error —
    /// the run prints metrics and exits 0. Off by default so CI fails
    /// loudly the first time a fixture lands without a baseline; turn
    /// it on for ad-hoc local runs against a fresh fixture.
    #[arg(long = "eval-allow-missing-baseline")]
    eval_allow_missing_baseline: bool,

    /// Tier B / B2f ablation: run the fixture twice — once with the
    /// reranker enabled, once with it disabled — and print recall@K /
    /// MRR deltas. Uses the workspace's configured rerank model
    /// (or `gte-reranker-modernbert-base` if none) and the workspace's
    /// `RerankConfig` settings. Mutually exclusive with
    /// `--eval-update-baseline` (ablation never updates the baseline;
    /// run the off-mode separately if you want that).
    #[arg(long = "eval-rerank-ablation", conflicts_with = "eval_update_baseline")]
    eval_rerank_ablation: bool,

    /// KB-efficiency S1.1 / B1g: embedder ablation. Backs up
    /// `.gaviero/memory.db`, then for each of `nomic` and
    /// `gte-modernbert` wipes the workspace DB, seeds the fixture's
    /// `gold_must` File paths, and scores at `run` scope. Restores the
    /// backup afterward. Report-only — does not flip defaults.
    #[arg(
        long = "eval-embedder-ablation",
        conflicts_with = "eval_update_baseline"
    )]
    eval_embedder_ablation: bool,

    /// Tier B / T0 rescore mode: replay the fixture against the most
    /// recent N persisted `injection_manifests`. No embedder, no
    /// reranker, no LLM — cheap regression replay for scoring-formula
    /// changes (B4, B3 scope multipliers). Cases whose query never
    /// appeared in a manifest are counted as misses (`absent`).
    #[arg(long = "eval-from-manifests")]
    eval_from_manifests: Option<usize>,

    /// Tier B / T0 bootstrap: read the most recent N injection
    /// manifests from the workspace memory.db and emit a JSONL fixture
    /// (one EvalCase per turn that selected a memory). Hand-prune /
    /// re-tag before checking it in. Combine with `--eval-fixture
    /// <path>` to set the output file.
    #[arg(long = "eval-bootstrap-from-manifests")]
    eval_bootstrap_from_manifests: Option<usize>,

    /// Tier T1 / T1.3 scope-matrix runner: re-run `--eval-fixture`
    /// against multiple scope hints (default: repo, module, run) and
    /// print Recall@K / Precision@K / blast_leakage per scope. Answers
    /// "does narrower scope improve Precision@K?". Each scope swaps
    /// into every case's `scope` before retrieval; gold-set fields on
    /// the case populate the new T1.3 metrics (Precision@5/10,
    /// NDCG@5/10, over/under retrieval, forbid hit rate, blast
    /// leakage). Cases without gold sets contribute 0 to those.
    #[arg(long = "eval-scope-matrix")]
    eval_scope_matrix: bool,

    /// Override the scope chain probed by `--eval-scope-matrix`.
    /// Comma-separated; defaults to `repo,module,run`.
    #[arg(long = "eval-scope-matrix-scopes", default_value = "repo,module,run")]
    eval_scope_matrix_scopes: String,

    /// KB-efficiency S1.3: sweep `memory.chatInjection.maxItems` {3,5,8}
    /// and `agent.graphBudgetTokens` {4k,8k,12k}; print token/quality
    /// tables and write JSON to `--eval-report-out` (default:
    /// `<fixture>.s13-sweep.json`).
    #[arg(long = "eval-budget-sweep", requires = "eval_fixture")]
    eval_budget_sweep: bool,

    /// PUSH→PULL Phase 1 A/B: seed the ranker with each case's primary gold
    /// file (the realistic "open file") and compare gold coverage at the thin
    /// anchor budget (`agent.anchorBudgetTokens`) vs the full push
    /// (`agent.graphBudgetTokens`). Offline — no model/reranker. Prints a
    /// verdict and writes JSON to `--eval-report-out`
    /// (default `<fixture>.anchor-ab.json`).
    #[arg(long = "eval-anchor-ab", requires = "eval_fixture")]
    eval_anchor_ab: bool,

    /// Tier T1 / T2 corpus seeding: walk every `gold_must` File entry
    /// in the supplied `--eval-fixture` and write one Record memory
    /// per file to the workspace store. Each memory's content is the
    /// repo-relative path plus the file's leading rustdoc and the
    /// names of its top-level `pub` symbols, so substring-matching
    /// gold refs (File / Symbol) actually surface. Repeatable: a
    /// second run dedupes against existing rows. Use to make
    /// --eval-scope-matrix produce non-zero Recall@K against a fresh
    /// workspace memory.db without weeks of organic usage.
    #[arg(long = "seed-corpus-from-paths")]
    seed_corpus_from_paths: bool,

    /// Maximum chars taken from each file's leading rustdoc when
    /// seeding via `--seed-corpus-from-paths`. Default 480.
    #[arg(long = "seed-corpus-doc-chars", default_value = "480")]
    seed_corpus_doc_chars: usize,

    /// Tier B / B5: run the sleeptime hygiene pass against the
    /// workspace `memory.db` and exit. Combine with `--sleep-dry-run`
    /// to see what *would* happen without writing.
    #[arg(long = "sleep")]
    sleep: bool,

    /// Tier B / B5: dry-run flag for `--sleep`. No destructive writes;
    /// audit rows still land with `dry_run = 1` for review.
    #[arg(long = "sleep-dry-run")]
    sleep_dry_run: bool,

    /// Tier B / B6: print top-N most / least utilised memories at the
    /// given scope level (0=Global, 1=Workspace, 2=Repo, 3=Module,
    /// 4=Run) and exit.
    #[arg(long = "utilization-scope")]
    utilization_scope: Option<i32>,

    #[arg(long = "utilization-top", default_value = "20")]
    utilization_top: usize,

    #[arg(long = "utilization-asc")]
    utilization_asc: bool,

    /// Tier C / C1: accept the typed-stores schema migration on first
    /// post-upgrade run. Headless contexts cannot prompt the user
    /// interactively, so an explicit opt-in is required when any
    /// reachable `memory.db` is at a pre-v10 schema. Without this flag
    /// the run aborts and prints the affected files plus the proposed
    /// backup path. The TUI (`gaviero`) prompts on stdin instead.
    #[arg(long = "accept-c1-migration")]
    accept_c1_migration: bool,

    /// Tier C / C2.2: list the most recent N audit-table deletions and
    /// exit. Useful to find the audit id to feed `--restore-id`.
    #[arg(long = "deletions-last")]
    deletions_last: Option<usize>,

    /// Tier C / C2.2: restore a single soft-deleted memory by audit id
    /// and exit. Replays the captured row through the dedup pipeline.
    /// Refused for `user_redaction` rows (one-way per the plan).
    #[arg(long = "restore-id")]
    restore_id: Option<i64>,

    /// Tier C / C2.2: restore every still-pending deletion newer than
    /// the given duration (e.g. `2 hours`, `7 days`, `30 minutes`) and
    /// exit. `user_redaction` rows are skipped silently.
    #[arg(long = "restore-since")]
    restore_since: Option<String>,

    /// Tier C / C2.3: bulk-forget filter — fuzzy match against memory
    /// content. Records and Summaries only; History is never matched.
    #[arg(long = "forget-query")]
    forget_query: Option<String>,

    /// Tier C / C2.3: bulk-forget every memory at the given canonical
    /// scope path (`global`, `workspace`, `repo:<id>`,
    /// `repo:<id>/module:<path>`, `repo:<id>/run:<id>`).
    #[arg(long = "forget-scope")]
    forget_scope: Option<String>,

    /// Tier C / C2.3: bulk-forget every memory of the given type
    /// (factual|procedural|decision|pattern|gotcha|convention|invariant
    /// |preference|lesson|error).
    #[arg(long = "forget-type")]
    forget_type: Option<String>,

    /// Tier C / C2.3: bulk-forget every memory whose write source
    /// matches (e.g. `llm_extracted` for a factory-reset of LLM
    /// extractions; `user_remember` for /remember writes).
    #[arg(long = "forget-source")]
    forget_source: Option<String>,

    /// Tier C / C2.3: dry-run flag for any `--forget-*`. Prints the
    /// matched candidate count + breakdowns and exits without
    /// touching any row.
    #[arg(long = "forget-dry-run")]
    forget_dry_run: bool,

    /// Tier C / C2.3: confirmation flag for any `--forget-*`. Without
    /// this, the CLI defaults to dry-run so unscripted invocations
    /// can't silently drop data.
    #[arg(long = "forget-yes")]
    forget_yes: bool,

    /// Tier C / C2.3: optional reason text written to every audit row
    /// produced by a `--forget-*` invocation. Stored in
    /// `deletions.reason` and surfaced by the panel.
    #[arg(long = "forget-reason")]
    forget_reason: Option<String>,

    /// Tier C / C2.4: redact a single history row in place. The
    /// transcript is replaced with a tombstone (sha + timestamp +
    /// reason); the row continues to exist for provenance. **One-way:
    /// not undoable.** Requires `--redact-confirm` (literal `REDACT`)
    /// and `--redact-reason "<text>"` to actually fire.
    #[arg(long = "forget-history-id")]
    forget_history_id: Option<i64>,

    /// Tier C / C2.4: literal-string confirmation for
    /// `--forget-history-id`. Must equal `REDACT` (uppercase) for the
    /// CLI to dispatch the redaction; without it the run aborts with
    /// a preview of the row.
    #[arg(long = "redact-confirm")]
    redact_confirm: Option<String>,

    /// Tier C / C2.4: required reason text for `--forget-history-id`.
    /// Stored verbatim in the tombstone marker and audit row. Must be
    /// non-empty.
    #[arg(long = "redact-reason")]
    redact_reason: Option<String>,

    /// Disable MCP config synthesis and the in-process Gaviero MCP server
    /// for this run. Extra servers from workspace settings are skipped too.
    #[arg(long = "no-mcp")]
    no_mcp: bool,

    /// Extra remote MCP server for every agent worktree. Format: `name=url`
    /// (repeatable). Merged into `.mcp.json` / `.cursor/mcp.json` and
    /// Codex `config.toml` alongside Gaviero's built-in servers. CLI
    /// entries override workspace `mcp.extraServers` with the same name.
    #[arg(long = "mcp-url", value_name = "NAME=URL")]
    mcp_url: Vec<String>,

    /// Extra stdio MCP server. Format: `name=command,arg1,arg2` (repeatable).
    #[arg(long = "mcp-stdio", value_name = "NAME=COMMAND[,ARGS...]")]
    mcp_stdio: Vec<String>,

    /// Codex project trust for synthesized `.codex/config.toml`.
    /// Use `granted` in CI so Codex agents see MCP servers without a TUI prompt.
    #[arg(long = "mcp-codex-trust", value_name = "granted|denied|unknown")]
    mcp_codex_trust: Option<String>,

    /// Skip MCP preflight (shim on PATH, URL shape, optional HTTP probe).
    #[arg(long = "skip-mcp-preflight")]
    skip_mcp_preflight: bool,

    /// KB-efficiency Phase 1: read the MCP tool-call telemetry sink and
    /// print per-tool intrinsic metrics (call count, p50/p95 latency,
    /// error rate, empty-result rate), then exit. Reads
    /// `<repo>/.gaviero/mcp_calls.ndjson` unless `--mcp-stats-path`
    /// overrides it.
    #[arg(long = "mcp-stats")]
    mcp_stats: bool,

    /// Override the NDJSON path read by `--mcp-stats`.
    #[arg(long = "mcp-stats-path", value_name = "PATH", requires = "mcp_stats")]
    mcp_stats_path: Option<PathBuf>,

    /// Per-turn history reader: print the most recent turns recorded by the
    /// TUI in `<repo>/.gaviero/history/turns.ndjson` (current and rotated
    /// generation) — prompt, tool calls, MCP calls, memory call, token
    /// totals — then exit. Estimates are `~`-prefixed; exact numbers are
    /// provider-reported.
    #[arg(long = "history")]
    history: bool,

    /// Show at most N turns (the newest). Default 20.
    #[arg(long = "history-last", value_name = "N", requires = "history")]
    history_last: Option<usize>,

    /// Only turns of this conversation id.
    #[arg(long = "history-conv", value_name = "CONV_ID", requires = "history")]
    history_conv: Option<String>,

    /// Dump every record of one turn.
    #[arg(long = "history-turn", value_name = "TURN_ID", requires = "history")]
    history_turn: Option<String>,

    /// Print the selected records as raw NDJSON instead of a report.
    #[arg(
        long = "history-json",
        requires = "history",
        conflicts_with = "history_stats"
    )]
    history_json: bool,

    /// Print per-provider aggregates (turns, tools, MCP, memory, estimated
    /// vs exact tokens) for the selected turns.
    #[arg(long = "history-stats", requires = "history")]
    history_stats: bool,

    /// Override the history NDJSON path (its `.1` generation is read too).
    #[arg(long = "history-path", value_name = "PATH", requires = "history")]
    history_path: Option<PathBuf>,

    /// Agent hook endpoint (internal): `claude:post-tool-use` |
    /// `cursor:before-read-file` | `cursor:before-shell-execution` |
    /// `agy:pre-tool-use`. Reads the hook JSON on stdin and writes the
    /// decision JSON on stdout; the policy comes from the workspace's
    /// `.gaviero/settings.json`.
    #[arg(long = "hook", value_name = "PROVIDER:EVENT")]
    hook: Option<String>,

    /// Layer-4 MCP reach probe: spawn each vendor CLI, ask it to call
    /// `memory_ping` at depth 0 and (when supported) depth 1, persist
    /// `<repo>/.gaviero/mcp_reach.json`, print the table, and exit.
    #[arg(long = "mcp-reach-probe")]
    mcp_reach_probe: bool,

    /// Comma-separated providers for `--mcp-reach-probe`
    /// (`claude`, `codex`, `cursor`, `dsh`, `agy`). Default: all five.
    #[arg(
        long = "reach-providers",
        value_name = "LIST",
        requires = "mcp_reach_probe"
    )]
    reach_providers: Option<String>,

    /// Nesting depth to verify (0 = top-level only). Default 1.
    #[arg(
        long = "reach-depth",
        default_value_t = 1,
        requires = "mcp_reach_probe"
    )]
    reach_depth: u8,

    /// Probe transport label: `stdio` | `http` | `both`. HTTP is recorded
    /// from P0; the listener lands in P2, so live runs still synthesize
    /// the stdio shim until then.
    #[arg(
        long = "reach-transport",
        default_value = "stdio",
        requires = "mcp_reach_probe"
    )]
    reach_transport: String,

    /// Print the reach record as JSON on stdout instead of the table.
    #[arg(long = "reach-json", requires = "mcp_reach_probe")]
    reach_json: bool,

    /// Register a cwd-resolving `gaviero-memory` MCP server in user-scope
    /// vendor config via `claude mcp add` / `codex mcp add`. Optional
    /// comma list (`claude`, `codex`); omit the value for both.
    #[arg(
        long = "mcp-register-user",
        num_args = 0..=1,
        default_missing_value = "claude,codex",
        value_name = "VENDORS",
        conflicts_with = "mcp_unregister_user"
    )]
    mcp_register_user: Option<String>,

    /// Remove the user-scope `gaviero-memory` entry. Same vendor list as
    /// `--mcp-register-user`.
    #[arg(
        long = "mcp-unregister-user",
        num_args = 0..=1,
        default_missing_value = "claude,codex",
        value_name = "VENDORS"
    )]
    mcp_unregister_user: Option<String>,

    /// Tier A / A2: write a `/remember`-style memory from headless
    /// mode and exit. Goes through the writer task (single-consumer
    /// invariant) — opens [`MemoryServices`] under the hood. Pair with
    /// `--remember-scope` to override the default Repo scope.
    #[arg(long = "remember")]
    remember: Option<String>,

    /// Tier A / A2: scope override for `--remember`. One of `run`,
    /// `module`, `repo`, `workspace`, `global`. Defaults to `repo`
    /// (the plan's recommended default — Run-scoped writes die with
    /// the session).
    #[arg(long = "remember-scope", default_value = "repo")]
    remember_scope: String,

    /// List recent session-consolidator runs and exit. Optional count;
    /// omitting the value (bare `--consolidate-history`) defaults to 10.
    /// A store read — does not go through the writer.
    #[arg(
        long = "consolidate-history",
        num_args = 0..=1,
        default_missing_value = "10",
        value_name = "N"
    )]
    consolidate_history: Option<usize>,

    /// Undo one consolidator batch by the id shown as the first column
    /// of `--consolidate-history` / `/consolidate history`. Goes through
    /// the writer task. The id is the confirmation (no `--yes`).
    #[arg(long = "consolidate-rollback", value_name = "BATCH_ID")]
    consolidate_rollback: Option<String>,
}

/// CLI observer that prints agent events to stderr.
///
/// Every line is prefixed with `[{agent_id}]` so concurrent agents stay legible.
/// When `verbose` is false (script mode), raw streamed text is suppressed;
/// only tool calls, status updates, file writes, and validation results are shown.
/// In verbose mode, streamed chunks are line-buffered so each emitted line is
/// prefixed with the agent id rather than spliced into other agents' output.
struct CliAcpObserver {
    agent_id: String,
    verbose: bool,
    stream_buffer: Mutex<String>,
    /// The run's published record (`swarm::live_run`), for the phone app.
    live: Option<LiveRunHandle>,
}

impl CliAcpObserver {
    fn new(agent_id: impl Into<String>, verbose: bool) -> Self {
        Self {
            agent_id: agent_id.into(),
            verbose,
            stream_buffer: Mutex::new(String::new()),
            live: None,
        }
    }

    fn publishing(mut self, live: Option<LiveRunHandle>) -> Self {
        self.live = live;
        self
    }

    fn publish(&self, update: impl FnOnce(String) -> LiveUpdate) {
        if let Some(live) = &self.live {
            live.update(update(self.agent_id.clone()));
        }
    }

    fn flush_stream_lines(&self, force_final: bool) {
        let Ok(mut buf) = self.stream_buffer.lock() else {
            return;
        };
        while let Some(idx) = buf.find('\n') {
            let line = buf[..idx].to_string();
            buf.drain(..=idx);
            eprintln!("  [{}] {}", self.agent_id, line);
        }
        if force_final && !buf.is_empty() {
            let line = std::mem::take(&mut *buf);
            eprintln!("  [{}] {}", self.agent_id, line);
        }
    }
}

impl AcpObserver for CliAcpObserver {
    fn on_stream_chunk(&self, text: &str) {
        self.publish(|id| LiveUpdate::Text {
            id,
            text: text.to_string(),
        });
        if !self.verbose {
            return;
        }
        if let Ok(mut buf) = self.stream_buffer.lock() {
            buf.push_str(text);
        }
        self.flush_stream_lines(false);
        let _ = std::io::stderr().flush();
    }

    fn on_tool_call_started(&self, tool_summary: &str) {
        self.publish(|id| LiveUpdate::Tool {
            id,
            summary: tool_summary.to_string(),
        });
        self.flush_stream_lines(true);
        eprintln!("  [{}] ⚙ {}", self.agent_id, tool_summary);
    }

    fn on_message_complete(&self, role: &str, content: &str) {
        if role != "assistant" {
            return;
        }
        self.publish(|id| LiveUpdate::Message {
            id,
            content: content.to_string(),
        });
        self.flush_stream_lines(true);
        if self.verbose {
            return;
        }
        let trimmed = content.trim();
        if trimmed.is_empty() {
            return;
        }
        for line in trimmed.lines() {
            eprintln!("  [{}] ▸ {}", self.agent_id, line);
        }
    }

    fn on_proposal_deferred(
        &self,
        path: &std::path::Path,
        old_content: Option<&str>,
        new_content: &str,
    ) {
        let old_lines = old_content.map(|s| s.lines().count()).unwrap_or(0);
        let new_lines = new_content.lines().count();
        self.publish(|id| LiveUpdate::File {
            id,
            path: path.display().to_string(),
            additions: new_lines.saturating_sub(old_lines),
            deletions: old_lines.saturating_sub(new_lines),
        });
        self.flush_stream_lines(true);
        eprintln!("  [{}] ✎ {}", self.agent_id, path.display());
    }

    fn on_streaming_status(&self, status: &str) {
        self.publish(|id| LiveUpdate::Status {
            id,
            status: status.to_string(),
        });
        self.flush_stream_lines(true);
        eprintln!("  [{}] … {}", self.agent_id, status);
    }

    fn on_validation_result(&self, gate: &str, passed: bool, message: Option<&str>) {
        self.flush_stream_lines(true);
        if passed {
            eprintln!("  [{}] ✓ {}", self.agent_id, gate);
        } else {
            eprintln!(
                "  [{}] ✗ {} — {}",
                self.agent_id,
                gate,
                message.unwrap_or("")
            );
        }
    }

    fn on_validation_retry(&self, attempt: u8, max_retries: u8) {
        self.flush_stream_lines(true);
        eprintln!("  [{}] ↺ retry {}/{}", self.agent_id, attempt, max_retries);
    }
}

/// CLI observer for swarm events. With `live`, every event also goes into
/// the run's published record (`swarm::live_run`) the phone app reads.
#[derive(Default)]
struct CliSwarmObserver {
    live: Option<LiveRunHandle>,
}

impl CliSwarmObserver {
    fn publish(&self, update: LiveUpdate) {
        if let Some(live) = &self.live {
            live.update(update);
        }
    }
}

impl SwarmObserver for CliSwarmObserver {
    fn on_phase_changed(&self, phase: &str) {
        self.publish(LiveUpdate::Phase(phase.to_string()));
        eprintln!("[phase] {}", phase);
    }

    fn on_agent_state_changed(&self, work_unit_id: &str, status: &AgentStatus, detail: &str) {
        self.publish(LiveUpdate::Agent {
            id: work_unit_id.to_string(),
            status: status.clone(),
            detail: detail.to_string(),
        });
        match status {
            AgentStatus::Running => {
                if detail.is_empty() {
                    eprintln!("[{}] starting", work_unit_id);
                } else {
                    eprintln!("[{}] starting — {}", work_unit_id, detail);
                }
            }
            AgentStatus::Completed => {
                let summary = detail.trim();
                if summary.is_empty() {
                    eprintln!("[{}] ✓ done", work_unit_id);
                } else {
                    eprintln!("[{}] ✓ done — {}", work_unit_id, summary);
                }
            }
            AgentStatus::Failed(err) => {
                eprintln!("[{}] ✗ FAILED — {}", work_unit_id, err);
            }
            AgentStatus::Pending => {
                eprintln!("[{}] queued", work_unit_id);
            }
        }
    }

    fn on_tier_started(&self, current: usize, total: usize) {
        self.publish(LiveUpdate::Tier { current, total });
        eprintln!("[tier] {}/{}", current, total);
    }

    fn on_merge_conflict(&self, branch: &str, files: &[String]) {
        self.publish(LiveUpdate::Notice(format!(
            "Merge conflict in {branch}: {}",
            files.join(", ")
        )));
        eprintln!("[conflict] branch={}  files={}", branch, files.join(", "));
    }

    fn on_completed(&self, result: &SwarmResult) {
        let n_ok = result
            .manifests
            .iter()
            .filter(|m| matches!(m.status, AgentStatus::Completed))
            .count();
        let n_fail = result.manifests.len() - n_ok;
        if n_fail == 0 {
            eprintln!("[done] all {} agent(s) succeeded", n_ok);
        } else {
            eprintln!("[done] {}/{} failed", n_fail, result.manifests.len());
        }
    }

    fn on_coordination_started(&self, prompt: &str) {
        eprintln!(
            "[coordinator] planning: {}…",
            &prompt[..prompt.len().min(80)]
        );
    }

    fn on_coordination_complete(&self, dag: &gaviero_core::swarm::coordinator::TaskDAG) {
        eprintln!(
            "[coordinator] planned {} unit(s): {}",
            dag.units.len(),
            dag.plan_summary
        );
    }

    fn on_tier_dispatch(&self, unit_id: &str, tier: gaviero_core::types::ModelTier, backend: &str) {
        self.publish(LiveUpdate::Dispatch {
            id: unit_id.to_string(),
            tier,
            backend: backend.to_string(),
        });
        eprintln!(
            "[dispatch] {}  →  {}  ({})",
            unit_id,
            backend,
            format!("{:?}", tier).to_lowercase()
        );
    }

    fn on_loop_resumed(&self, resume: &gaviero_core::swarm::loop_resume::LoopResume) {
        eprintln!(
            "[resume] {} — found complete iteration v{} from {} reviewer(s): {}",
            resume.out_dir,
            resume.last_complete_iter,
            resume.reviewers.len(),
            resume.reviewers.join(", ")
        );
        for path in &resume.reused {
            eprintln!("[resume]   reuse   {}", path);
        }
        for path in &resume.discarded {
            eprintln!("[resume]   discard {} (partial round)", path);
        }
        for note in &resume.notes {
            eprintln!("[resume]   note    {}", note);
        }
        eprintln!(
            "[resume] continuing at iteration {} (script declared iter_start {}); pass --fresh to restart",
            resume.resume_iter_start, resume.original_iter_start
        );
    }

    fn on_loop_iteration_started(&self, current: u32, max: u32, agents: &[String]) {
        self.publish(LiveUpdate::Notice(format!("Loop pass {current}/{max}")));
        eprintln!(
            "[loop] iteration {}/{}  agents=[{}]",
            current,
            max,
            agents.join(", ")
        );
    }

    fn on_loop_verdict(&self, passed: bool, consecutive: u32, stability: u32) {
        if passed {
            if consecutive >= stability {
                eprintln!(
                    "[loop] verdict PASS — converged (streak {}/{})",
                    consecutive, stability
                );
            } else {
                eprintln!(
                    "[loop] verdict PASS — streak {}/{}, continuing for stability",
                    consecutive, stability
                );
            }
        } else {
            eprintln!("[loop] verdict FAIL — streak reset");
        }
    }

    fn on_loop_gate_failed(&self, probe: &str, status: &str, output: &str) {
        let diagnostic = output.lines().next().unwrap_or_default().trim();
        self.publish(LiveUpdate::Notice(if diagnostic.is_empty() {
            format!("Loop gate failed: {probe} ({status})")
        } else {
            format!("Loop gate failed: {probe} ({status}) - {diagnostic}")
        }));
        eprintln!("[loop] gate FAIL - {} ({})", probe, status);
        if !output.trim().is_empty() {
            eprintln!("{}", output.trim_end());
        }
    }

    fn on_cost_update(&self, estimate: &gaviero_core::swarm::verify::CostEstimate) {
        self.publish(LiveUpdate::Cost(estimate.estimated_usd));
        eprintln!("[cost] ~${:.4}", estimate.estimated_usd);
    }
}

fn parse_var_overrides(raw: &[String]) -> Result<Vec<(String, String)>> {
    raw.iter()
        .map(|s| {
            let (k, v) = s
                .split_once('=')
                .ok_or_else(|| anyhow::anyhow!("--var `{}`: expected KEY=VALUE format", s))?;
            Ok((k.to_string(), v.to_string()))
        })
        .collect()
}

fn cli_repo_is_default(cli: &Cli) -> bool {
    cli.repo.as_os_str() == std::ffi::OsStr::new(".")
}

/// When running a DSL script with `PLAN_FILE`, anchor the workspace to the plan's
/// directory (if `--repo` is still the default `.`) and default `OUT_DIR` there.
struct SwarmWorkspacePrep {
    repo_path: PathBuf,
    /// Set when `--script` is present (vars parsed, plan defaults applied).
    override_vars: Option<Vec<(String, String)>>,
}

fn prepare_swarm_workspace(
    cli: &Cli,
    cwd: &std::path::Path,
    execution_mode: gaviero_core::swarm::plan::ExecutionMode,
) -> Result<SwarmWorkspacePrep> {
    use gaviero_core::swarm::plan::ExecutionMode;

    if cli.script.is_none() {
        return Ok(SwarmWorkspacePrep {
            repo_path: cli.workspace.clone().unwrap_or_else(|| cli.repo.clone()),
            override_vars: None,
        });
    }

    if execution_mode == ExecutionMode::Document && !cli_repo_is_default(cli) {
        anyhow::bail!(
            "workflow declares `execution_mode document`: use --workspace or --var PLAN_FILE=... \
             (omit --repo)"
        );
    }
    if execution_mode == ExecutionMode::Repo && cli.workspace.is_some() {
        anyhow::bail!(
            "workflow declares `execution_mode repo`: --workspace is not allowed (use --repo)"
        );
    }

    let mut vars = parse_var_overrides(&cli.vars)?;
    // A script that cannot be read is reported with its diagnostics at compile.
    if let Some(inspection) = cli
        .script
        .as_deref()
        .and_then(|path| gaviero_dsl::inspect_file(path).ok())
    {
        vars = inspection.with_file_defaults(vars);
        gaviero_core::swarm::script_run::require_file_vars(
            cwd,
            cli.workspace.as_deref().unwrap_or(&cli.repo),
            &inspection.file_var_names(),
            &vars,
        )?;
    }

    let anchor = gaviero_core::swarm::script_run::anchor_script_run(
        cwd,
        &cli.repo,
        cli.workspace.as_deref(),
        cli_repo_is_default(cli),
        execution_mode,
        vars,
    )?;
    for note in &anchor.notes {
        eprintln!("{note}");
    }

    Ok(SwarmWorkspacePrep {
        repo_path: anchor.root,
        override_vars: Some(anchor.vars),
    })
}

fn ensure_parent_dir(path: &std::path::Path) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating parent directory {}", parent.display()))?;
    }
    Ok(())
}

fn mcp_overrides_from_cli(
    cli: &Cli,
    script_vars: &[(String, String)],
) -> Result<gaviero_core::mcp::McpConfigOverrides> {
    use gaviero_core::mcp::{parse_mcp_codex_trust_flag, parse_mcp_stdio_flag, parse_mcp_url_flag};
    use gaviero_core::swarm::script_run::{mcp_urls_from_script_vars, normalize_remote_mcp_url};

    let mut overrides = gaviero_core::mcp::McpConfigOverrides::default();
    if cli.no_mcp {
        overrides.enabled = Some(false);
    }
    for raw in &cli.mcp_url {
        let (name, url) = parse_mcp_url_flag(raw)?;
        overrides
            .extra_urls
            .push((name, normalize_remote_mcp_url(&url)));
    }
    for (name, url) in mcp_urls_from_script_vars(script_vars) {
        if overrides.extra_urls.iter().any(|(n, _)| n == &name) {
            continue;
        }
        eprintln!("[mcp] {name}: remote server from CONSENSUS_MCP_URL");
        overrides.extra_urls.push((name, url));
    }
    for raw in &cli.mcp_stdio {
        let (name, command, args) = parse_mcp_stdio_flag(raw)?;
        overrides.extra_stdio.push((name, command, args));
    }
    if let Some(ref trust) = cli.mcp_codex_trust {
        overrides.codex_trust = Some(parse_mcp_codex_trust_flag(trust)?);
    }
    Ok(overrides)
}

/// Where the headless MCP host lives for one run (see [`state::RunState`]).
struct McpHost<'a> {
    /// Agent root: synthesized configs, served workspace root, graph scan root.
    run_root: &'a std::path::Path,
    /// Root the endpoint, HTTP port and token derive from.
    endpoint_root: &'a std::path::Path,
    /// Root whose `.gaviero/mcp_calls.ndjson` receives tool telemetry.
    telemetry_root: &'a std::path::Path,
    /// Folder whose repo-scoped memory `memory_search` reaches.
    memory_root: &'a std::path::Path,
    /// Code graph database for `run_root`.
    graph_db: PathBuf,
    /// Isolated run: never adopt another process's server, and hand the
    /// synthesized agent configs back afterwards.
    isolated: bool,
}

impl<'a> McpHost<'a> {
    /// Host for a run whose root is the workspace state root itself.
    fn shared_at(root: &'a std::path::Path) -> Self {
        Self {
            run_root: root,
            endpoint_root: root,
            telemetry_root: root,
            memory_root: root,
            graph_db: gaviero_core::repo_map::graph_builder::graph_db_path(root),
            isolated: false,
        }
    }
}

/// Start the in-process MCP server (when memory is available), synthesize
/// per-worktree provider configs at the run root, and return the synth
/// struct for the swarm pipeline (cloned per agent worktree).
///
/// When another gaviero process (e.g. the TUI) already serves the
/// endpoint, no server is spawned — the live endpoint is reused and the
/// returned handle is `None`. Isolated hosts never reuse, refuse to
/// repoint a folder another process serves, and return a
/// [`state::ConfigRestore`] that puts the synthesized configs back.
fn prepare_mcp_for_swarm(
    host: &McpHost<'_>,
    workspace: &gaviero_core::workspace::Workspace,
    cli: &Cli,
    script_vars: &[(String, String)],
    memory: &Option<Arc<gaviero_core::memory::MemoryStores>>,
    // `memory_writer` backs the `memory_flag` signal sink. `None`
    // (extractor off, or no memory) leaves the tool unwired, so a call
    // errors loudly instead of silently no-oping.
    memory_writer: Option<&gaviero_core::memory::WriterHandle>,
    probe_ledger: Option<gaviero_core::mcp::ProbeLedger>,
) -> Result<(
    Option<gaviero_core::mcp::McpConfigSynth>,
    Option<gaviero_core::mcp::McpServerHandle>,
    Option<state::ConfigRestore>,
)> {
    use std::sync::Arc;

    use gaviero_core::mcp::{
        GavieroMcpServer, NdjsonTelemetrySink, PreflightOpts, preflight_mcp,
        resolve_mcp_config_synth, spawn_mcp_server, synthesize_for_worktree,
    };

    let repo = host.run_root;
    // Servers come from settings.json plus this run's explicit flags only —
    // a project `.mcp.json` / `.cursor/mcp.json` is output, never input.
    let overrides = mcp_overrides_from_cli(cli, script_vars)?;
    let endpoint = gaviero_core::mcp::McpEndpoint::for_workspace(host.endpoint_root);
    let mut synth = resolve_mcp_config_synth(workspace, repo, endpoint, &overrides);
    if !synth.enabled {
        return Ok((None, None, None));
    }
    // An isolated run points the run root's agent configs at its own
    // server. A TUI serving the same folder wrote those files once, at
    // startup, so repointing them would strand its agents on a server that
    // dies with this run.
    if host.isolated
        && synth.gaviero_enabled
        && gaviero_core::mcp::McpEndpoint::for_workspace(repo).has_live_server()
    {
        anyhow::bail!(
            "--isolated: another gaviero process (e.g. the TUI) serves {} and its agents \
             use the MCP configs there — close it, drop --isolated, or pass --no-mcp",
            repo.display()
        );
    }
    let config_restore = if host.isolated {
        Some(state::ConfigRestore::capture(repo)?)
    } else {
        None
    };
    // Another gaviero process (typically the TUI editing this workspace)
    // may already be serving the endpoint. Rebinding would fail on
    // Windows (`first_pipe_instance`) and orphan the other listener on
    // Unix, so reuse it: synthesized configs address the endpoint, not a
    // process, and the served tools are identical for the same root.
    let reuse_existing =
        !host.isolated && synth.gaviero_enabled && synth.endpoint.has_live_server();
    // F3: memory being unavailable used to silently disable the gaviero
    // MCP server, downgrading every headless agent below the runtime
    // parity contract. Loud error instead; --no-mcp is the opt-out. A
    // reused external server needs no local stores, so it satisfies the
    // parity contract even without memory.
    if synth.gaviero_enabled && !reuse_existing && memory.is_none() {
        anyhow::bail!(
            "gaviero MCP is enabled but memory stores are unavailable — fix memory \
             initialization (see earlier [memory] errors) or pass --no-mcp"
        );
    }

    if !cli.skip_mcp_preflight {
        preflight_mcp(&synth, PreflightOpts::default())?;
    }

    let mut handle = None;
    if synth.gaviero_enabled {
        if reuse_existing {
            if probe_ledger.is_some() {
                eprintln!(
                    "[mcp] reach probe: reusing the live workspace MCP server — \
                     ProbeLedger cannot attach; pings are recovered from \
                     .gaviero/mcp_calls.ndjson when present. Close the TUI \
                     (or other gaviero instance) to attach an in-process ledger."
                );
            } else {
                eprintln!(
                    "[mcp] reusing gaviero MCP server already listening on {} \
                     (another gaviero instance — e.g. the TUI — serves this workspace; \
                     keep it open for the duration of this run)",
                    synth.endpoint
                );
            }
            if let Some(http) =
                gaviero_core::mcp::reuse_http_endpoint(host.endpoint_root, workspace)
            {
                eprintln!("[mcp] reusing gaviero HTTP {}", http.url);
                synth.http = Some(gaviero_core::mcp::http_synth_from(&http));
            }
        } else if let Some(stores) = memory {
            let retrieval_cfg = workspace.resolve_retrieval_config(Some(repo));
            let rerank_cfg = workspace.resolve_rerank_config(Some(repo));
            let specificity = workspace.resolve_specificity_config(Some(repo));
            let edge_weights = workspace.resolve_all_edge_weights(Some(repo));
            // OD-9 (F4 parity): build the cross-encoder reranker exactly as
            // the TUI does so headless memory_search ranks identically
            // (memory.reranker.enabled defaults to true). Model load is
            // blocking ONNX (+ first-run download) → block_in_place.
            // A missing/broken model degrades to composite-only, but
            // loudly — silence was the OD-9 violation.
            let reranker = if rerank_cfg.enabled {
                let model_name = workspace
                    .resolve_setting(
                        gaviero_core::workspace::settings::MEMORY_RERANKER_MODEL,
                        Some(repo),
                    )
                    .as_str()
                    .unwrap_or("none")
                    .to_string();
                let threads = rerank_cfg.threads;
                let model_for_load = model_name.clone();
                match tokio::task::block_in_place(|| {
                    gaviero_core::memory::build_reranker(&model_for_load, threads)
                }) {
                    Ok(Some(rr)) => Some(rr),
                    Ok(None) => {
                        eprintln!(
                            "[mcp] reranker model {model_name:?} resolved to none — \
                             memory_search runs composite-only this session"
                        );
                        None
                    }
                    Err(e) => {
                        eprintln!(
                            "[mcp] reranker model {model_name:?} failed to load ({e}) — \
                             memory_search runs composite-only this session"
                        );
                        None
                    }
                }
            } else {
                None
            };
            let server = GavieroMcpServer::new(
                stores.clone(),
                repo.to_path_buf(),
                // Phase 1: persist tool-call telemetry to
                // `<telemetry root>/.gaviero/mcp_calls.ndjson` (read back by
                // `--mcp-stats`). Size-rotated, never via the writer.
                Arc::new(NdjsonTelemetrySink::for_workspace(host.telemetry_root)),
                retrieval_cfg,
                rerank_cfg,
                reranker,
            )
            .with_memory_root(host.memory_root.to_path_buf())
            .with_graph_db_path(host.graph_db.clone())
            .with_specificity(specificity)
            .with_edge_weights(edge_weights)
            .with_permissions(synth.permissions.clone())
            .with_exposed_tools(gaviero_core::mcp::resolve_exposed_tools(
                workspace,
                Some(repo),
            ))
            .with_symbol_enrichment(
                workspace
                    .resolve_setting(
                        gaviero_core::workspace::settings::REPO_MAP_SYMBOL_ENRICHMENT_ENABLED,
                        Some(repo),
                    )
                    .as_bool()
                    .unwrap_or(false),
            )
            // G2 / OD-2: symbol-vector queries embed with
            // repoMap.embedder.model; "inherit" → memory embedder.
            .with_symbol_embedder_name(
                workspace
                    .resolve_setting(
                        gaviero_core::workspace::settings::REPO_MAP_EMBEDDER_MODEL,
                        Some(repo),
                    )
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && *s != "inherit")
                    .map(str::to_string),
            )
            .with_graph_excludes(parse_workspace_exclude_patterns(workspace, Some(repo)));
            // D3: memory_flag ships enabled, but it needs a writer to
            // signal. No writer → leave it unwired.
            let flag_enabled = workspace
                .resolve_setting(
                    gaviero_core::workspace::settings::MCP_FLAG_ENABLED,
                    Some(repo),
                )
                .as_bool()
                .unwrap_or(true);
            let server = match memory_writer {
                Some(w) if flag_enabled => {
                    server.with_signal_sink(gaviero_core::memory::WriterSignalSink::arc(w.clone()))
                }
                _ => server,
            };
            let server = match probe_ledger {
                Some(ledger) => server.with_probe_ledger(ledger),
                None => server,
            };
            // Phase 1: warm the graph cache, repo-map cache, and (when
            // configured) the reranker in the background so the first
            // agent tool call doesn't pay a cold start.
            let warm = server.clone();
            tokio::spawn(async move { warm.warmup().await });
            let http_server = server.clone();
            let h = spawn_mcp_server(server, &synth.endpoint).with_context(|| {
                format!(
                    "starting gaviero MCP server at {} — if another gaviero instance \
                     (TUI or CLI) started serving this workspace just now, rerun to \
                     reuse it, or close it to let this process host the server",
                    synth.endpoint
                )
            })?;
            let h = match gaviero_core::mcp::maybe_spawn_http_listener(
                http_server,
                host.endpoint_root,
                workspace,
            ) {
                Ok(Some(http)) => {
                    eprintln!("[mcp] gaviero http {}", http.endpoint.url);
                    synth.http = Some(gaviero_core::mcp::http_synth_from(&http.endpoint));
                    h.with_http_listener(http, repo)
                }
                Ok(None) => h,
                Err(e) => {
                    eprintln!("[mcp] http listener failed: {e}");
                    h
                }
            };
            let h = h.with_endpoint_descriptor(repo);
            eprintln!("[mcp] gaviero server listening on {}", h.endpoint);
            handle = Some(h);
        }
    }

    if !synth.extra_servers.is_empty() {
        eprintln!(
            "[mcp] {} extra server(s): {}",
            synth.extra_servers.len(),
            synth
                .extra_servers
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
        for extra in &synth.extra_servers {
            if let gaviero_core::mcp::ExtraMcpTransport::Url { url } = &extra.transport {
                eprintln!(
                    "[mcp] cursor: invoke MCP tools as {:?} (not display names); url={url}",
                    extra.name
                );
            }
        }
        eprintln!(
            "[mcp] cursor: if MCP tools still fail, set in ~/.cursor/cli-config.json: \
             {{\"approvalMode\":\"unrestricted\",\"sandbox\":{{\"mode\":\"disabled\",\"networkAccess\":\"allow_all\"}}}}",
        );
        if matches!(synth.codex_trust, gaviero_core::mcp::TrustConsent::Granted) {
            eprintln!(
                "[mcp] codex agents will run with --dangerously-bypass-approvals-and-sandbox \
                 (required for MCP tool calls in `codex exec`; sandboxed by per-agent git \
                 worktree + Write Gate). Extras carry `required = true` + \
                 startup_timeout_sec=60 / tool_timeout_sec=60.",
            );
        }
    }

    let paths = synthesize_for_worktree(&synth)
        .context("synthesizing MCP provider config under execution root")?;
    gaviero_core::mcp::validate_synthesized_cursor_remote_mcp(&synth)
        .context("validating Cursor MCP config for remote URL server(s)")?;
    if !paths.is_empty() {
        eprintln!(
            "[mcp] synthesized config at {}{}",
            paths
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", "),
            if config_restore.is_some() {
                " (restored when the run ends)"
            } else {
                ""
            }
        );
    }

    Ok((Some(synth), handle, config_restore))
}

fn parse_param_overrides(raw: &[String]) -> Result<Vec<(String, String)>> {
    raw.iter()
        .map(|s| {
            let (k, v) = s
                .split_once('=')
                .ok_or_else(|| anyhow::anyhow!("--param `{}`: expected NAME=VALUE format", s))?;
            Ok((k.to_string(), v.to_string()))
        })
        .collect()
}

/// `--tier AGENT=TIER` pairs.
fn parse_agent_tiers(raw: &[String]) -> Result<Vec<(String, String)>> {
    parse_pairs(raw, "--tier", "AGENT=TIER")
}

/// `--tier-client TIER=CLIENT` and `--tier-effort TIER=EFFORT`, one override
/// per tier.
fn parse_tier_overrides(
    clients: &[String],
    efforts: &[String],
) -> Result<Vec<gaviero_dsl::TierOverride>> {
    Ok(gaviero_dsl::TierOverride::from_pairs(
        &parse_pairs(clients, "--tier-client", "TIER=CLIENT")?,
        &parse_pairs(efforts, "--tier-effort", "TIER=EFFORT")?,
    ))
}

fn parse_pairs(raw: &[String], flag: &str, shape: &str) -> Result<Vec<(String, String)>> {
    raw.iter()
        .map(|s| {
            let (key, value) = s
                .split_once('=')
                .map(|(k, v)| (k.trim(), v.trim()))
                .filter(|(k, v)| !k.is_empty() && !v.is_empty())
                .ok_or_else(|| anyhow::anyhow!("{flag} `{s}`: expected {shape}"))?;
            Ok((key.to_string(), value.to_string()))
        })
        .collect()
}

fn resolve_model_spec(spec: &str, label: &str) -> Result<String> {
    let trimmed = spec.trim();
    gaviero_core::swarm::backend::shared::validate_model_spec(trimmed)
        .with_context(|| format!("invalid {} model spec '{}'", label, trimmed))?;
    Ok(trimmed.to_string())
}

/// Pretty-print manifest rows to stdout. Used by --manifest-last /
/// --manifest-turn (Tier S / S4). Payload is pretty-printed JSON so the
/// developer can eyeball the candidate pool and selection trace without
/// external tooling.
fn print_manifests(rows: &[gaviero_core::memory::store::InjectionManifestRow]) {
    if rows.is_empty() {
        println!("(no manifests)");
        return;
    }
    for r in rows {
        println!(
            "─── manifest id={} turn={} session={} channel={} at={}",
            r.id, r.turn_id, r.session_id, r.source_channel, r.created_at
        );
        match serde_json::from_str::<serde_json::Value>(&r.payload) {
            Ok(v) => match serde_json::to_string_pretty(&v) {
                Ok(s) => println!("{}", s),
                Err(_) => println!("{}", r.payload),
            },
            Err(_) => println!("{}", r.payload),
        }
    }
}

/// Scope levels `--remember` can write without TUI context.
enum RememberScope {
    Repo,
    Workspace,
    Global,
}

/// Validate `--remember` / `--remember-scope` before any store is opened.
fn parse_remember_args<'a>(text: &'a str, scope: &str) -> Result<(&'a str, RememberScope)> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        anyhow::bail!("--remember: empty text");
    }
    // The CLI is headless — it has no focused buffer (so no Module
    // scope) and no chat session (so no Run scope). Restrict to the
    // three persistent levels callers can express without extra
    // context. The TUI handles `module` / `run` via /remember-here.
    let level = match scope.to_ascii_lowercase().as_str() {
        "repo" => RememberScope::Repo,
        "workspace" => RememberScope::Workspace,
        "global" => RememberScope::Global,
        other @ ("run" | "module") => anyhow::bail!(
            "--remember-scope {other} requires session/file context only the TUI supplies; \
             use the `/remember-here` or `/remember-module` chat commands instead",
        ),
        other => anyhow::bail!("--remember-scope: expected repo|workspace|global, got {other}"),
    };
    Ok((trimmed, level))
}

/// Tier B / B5: drive the sleeptime hygiene pass from the CLI. Reuses
/// the same `run_sleeptime` engine the writer task invokes, so the
/// output matches what the TUI would surface during interactive use.
/// Tier A / A2 + Tier S / S2: headless `/remember`. Bootstraps a
/// full [`MemoryServices`] (multi-DB stores + writer task), enqueues
/// `WriterMessage::UserRemember` through the writer (single-consumer
/// invariant), waits for the ack with a 500 ms timeout, prints the
/// outcome, and exits cleanly.
///
/// `scope` is one of `run | module | repo | workspace | global`. The
/// CLI defaults to `repo` (the plan's recommended default — Run-scoped
/// writes die with the session, which is wrong for `/remember`).
async fn run_remember_cli(ws: &state::Discovered, text: &str, scope: &str) -> Result<()> {
    use gaviero_core::memory::scope::WriteScope;
    let (trimmed, level) = parse_remember_args(text, scope)?;
    let derived = match level {
        RememberScope::Repo => WriteScope::Repo {
            repo_id: gaviero_core::memory::hash_path(&ws.memory_root),
        },
        RememberScope::Workspace => WriteScope::Workspace,
        RememberScope::Global => WriteScope::Global,
    };

    let services = open_memory_services(ws, "remember").await?;

    let result = services
        .writer
        .user_remember_scoped(derived, trimmed.to_string())
        .await
        .context("user_remember_scoped enqueue/ack")?;
    println!(
        "[gaviero-remember] {} (scope={}, len={})",
        match result {
            gaviero_core::memory::WriteResult::Inserted(id) => format!("inserted id={id}"),
            gaviero_core::memory::WriteResult::Deduplicated(id) => format!("deduplicated id={id}"),
            gaviero_core::memory::WriteResult::AlreadyCovered =>
                "already covered by broader scope".to_string(),
            gaviero_core::memory::WriteResult::Skipped => "skipped".to_string(),
            gaviero_core::memory::WriteResult::Queued => "queued".to_string(),
        },
        scope,
        trimmed.len(),
    );
    Ok(())
}

/// `memory.embedder.model` resolved at `root`, else `GAVIERO_EMBEDDER_MODEL`
/// (the headless fallback `MemoryServices::open` applies). Empty = default.
fn resolve_embedder_name(
    workspace: &gaviero_core::workspace::Workspace,
    root: &std::path::Path,
) -> String {
    workspace
        .resolve_setting(
            gaviero_core::workspace::settings::MEMORY_EMBEDDER_MODEL,
            Some(root),
        )
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| std::env::var("GAVIERO_EMBEDDER_MODEL").unwrap_or_default())
}

/// The discovered workspace's memory registry and writer, opened the way
/// the TUI opens them (same folders, same embedder).
async fn open_memory_services(
    ws: &state::Discovered,
    what: &str,
) -> Result<std::sync::Arc<gaviero_core::memory::MemoryServices>> {
    let root = ws.state_root.clone();
    let workspace = ws.workspace.clone();
    let embedder_name = resolve_embedder_name(&workspace, &root);
    tokio::task::spawn_blocking(move || {
        gaviero_core::memory::MemoryServices::open(
            &root,
            &workspace,
            gaviero_core::memory::ServicesOpts {
                embedder_name: Some(embedder_name),
                ..Default::default()
            },
        )
    })
    .await
    .with_context(|| format!("init MemoryServices ({what})"))?
}

/// The discovered workspace's own memory DB, embedded like the TUI embeds it.
async fn open_workspace_store(
    ws: &state::Discovered,
    what: &str,
) -> Result<Arc<gaviero_core::memory::MemoryStore>> {
    let root = ws.state_root.clone();
    let embedder_name = resolve_embedder_name(&ws.workspace, &root);
    tokio::task::spawn_blocking(move || {
        gaviero_core::memory::init_workspace_with_embedder_name(&root, &embedder_name)
    })
    .await
    .with_context(|| format!("init memory ({what})"))?
}

/// The discovered workspace, or an error for commands that must not run
/// against throwaway state.
fn require_workspace<'a>(
    discovered: &'a Option<state::Discovered>,
    start: &std::path::Path,
    flag: &str,
) -> Result<&'a state::Discovered> {
    discovered.as_ref().ok_or_else(|| {
        anyhow::anyhow!(
            "{flag}: no gaviero workspace at or above {} (looked for \
             .gaviero/settings.json or .gaviero/memory.db) — open the folder \
             with `gaviero` once, or point --repo at the workspace",
            start.display()
        )
    })
}

/// The memory/admin flag this invocation selected, if any. These always
/// operate on the discovered workspace.
fn admin_flag(cli: &Cli) -> Option<&'static str> {
    [
        (cli.mcp_stats, "--mcp-stats"),
        (cli.history, "--history"),
        (cli.mcp_reach_probe, "--mcp-reach-probe"),
        (
            cli.manifest_last.is_some() || cli.manifest_turn.is_some(),
            "--manifest-*",
        ),
        (
            cli.eval_fixture.is_some() || cli.eval_bootstrap_from_manifests.is_some(),
            "--eval-*",
        ),
        (cli.remember.is_some(), "--remember"),
        (
            cli.consolidate_history.is_some() || cli.consolidate_rollback.is_some(),
            "--consolidate-*",
        ),
        (cli.sleep, "--sleep"),
        (
            cli.deletions_last.is_some() || cli.restore_id.is_some() || cli.restore_since.is_some(),
            "--deletions-last / --restore-*",
        ),
        (
            cli.forget_history_id.is_some()
                || cli.forget_query.is_some()
                || cli.forget_scope.is_some()
                || cli.forget_type.is_some()
                || cli.forget_source.is_some(),
            "--forget-*",
        ),
        (cli.utilization_scope.is_some(), "--utilization-scope"),
        (cli.graph, "--graph"),
    ]
    .into_iter()
    .find_map(|(selected, flag)| selected.then_some(flag))
}

/// `--consolidate-history [n]`: print the same columns as TUI history.
async fn run_consolidate_history_cli(ws: &state::Discovered, n: usize) -> Result<()> {
    let services = open_memory_services(ws, "consolidate-history").await?;
    let runs = services
        .stores
        .workspace()
        .recent_consolidation_runs(n.max(1))
        .await
        .context("reading consolidation history")?;
    if runs.is_empty() {
        println!("[gaviero-consolidate-history] no consolidation runs recorded yet.");
        return Ok(());
    }
    println!("Consolidation history (newest first):");
    for r in runs {
        println!(
            "  {}  {}/{} applied{}{}  {}  (session {})",
            r.batch_id,
            r.applied,
            r.ops,
            r.scope
                .as_deref()
                .map(|s| format!("  [{s}]"))
                .unwrap_or_default(),
            if r.rolled_back { "  (rolled back)" } else { "" },
            r.started_at,
            r.run_id,
        );
    }
    println!("\nUndo one with: gaviero-cli --consolidate-rollback <id>");
    Ok(())
}

/// `--consolidate-rollback <batch_id>`: inverse ops through the writer.
async fn run_consolidate_rollback_cli(ws: &state::Discovered, batch_id: &str) -> Result<()> {
    let services = open_memory_services(ws, "consolidate-rollback").await?;
    let outcome = services
        .writer
        .consolidation_rollback(batch_id.to_string())
        .await
        .with_context(|| format!("consolidation_rollback {batch_id}"))?;
    let mut out = format!(
        "[gaviero-consolidate-rollback] {}: {} operation(s) reversed",
        outcome.batch_id, outcome.reversed
    );
    if outcome.skipped > 0 {
        out.push_str(&format!(", {} skipped (never applied)", outcome.skipped));
    }
    if !outcome.failed.is_empty() {
        out.push_str(&format!(
            ".\n{} inverse operation(s) failed:\n  {}",
            outcome.failed.len(),
            outcome.failed.join("\n  ")
        ));
    } else {
        out.push('.');
    }
    println!("{out}");
    Ok(())
}

async fn run_sleeptime_cli(ws: &state::Discovered, dry_run: bool) -> Result<()> {
    let repo = ws.state_root.as_path();
    let stores = tokio::task::spawn_blocking({
        let root = ws.state_root.clone();
        let workspace = ws.workspace.clone();
        let embedder_name = resolve_embedder_name(&workspace, &root);
        move || {
            gaviero_core::memory::init_workspace_stores_with_embedder_name(
                &root,
                &workspace,
                &embedder_name,
            )
        }
    })
    .await
    .context("init memory stores (sleeptime)")??;

    let mut cfg = ws
        .workspace
        .resolve_sleeptime_config(Some(ws.state_root.as_path()));
    cfg.dry_run = dry_run;
    let _ = stores.open_all_folders().await;
    let mut targets = vec![stores.workspace().clone()];
    for store in stores.opened_folder_stores().await {
        if !targets.iter().any(|s| Arc::ptr_eq(s, &store)) {
            targets.push(store);
        }
    }
    eprintln!(
        "[gaviero-sleep] {} pass against {} ({} store{})",
        if dry_run { "dry-run" } else { "live" },
        repo.display(),
        targets.len(),
        if targets.len() == 1 { "" } else { "s" }
    );
    let mut decay_flagged = 0usize;
    let mut near_dup_merged = 0usize;
    let mut promoted = 0usize;
    let mut trust_adjusted = 0usize;
    let mut telemetry_pruned = 0usize;
    let mut history_leaks_removed = 0usize;
    let mut last_run_id = String::new();
    for store in &targets {
        let report = gaviero_core::memory::run_sleeptime(store, &cfg, None).await?;
        last_run_id = report.run_id;
        decay_flagged += report.decay_flagged;
        near_dup_merged += report.near_dup_merged;
        promoted += report.promoted;
        trust_adjusted += report.trust_adjusted;
        telemetry_pruned += report.telemetry_pruned;
        history_leaks_removed += report.history_leaks_removed;
    }
    println!("─── Sleeptime report ────────────────────────────────");
    println!("run_id          : {last_run_id}");
    println!("dry_run         : {dry_run}");
    println!(
        "trust_adjust    : {}",
        if cfg.trust_adjust_enabled {
            "enabled"
        } else {
            "disabled"
        }
    );
    println!("decay_flagged   : {decay_flagged}");
    println!("near_dup_merged : {near_dup_merged}");
    println!("promoted        : {promoted}");
    println!("trust_adjusted  : {trust_adjusted}");
    println!("telemetry_pruned: {telemetry_pruned}");
    println!("history_leaks   : {history_leaks_removed}");
    Ok(())
}

/// Tier C / C2.2: list the N most recent audit rows from the
/// workspace memory.db. Output mirrors the columns the TUI Deletions
/// tab will surface (C2.6); use it to pick an audit id for
/// `--restore-id`.
async fn run_deletions_last_cli(ws: &state::Discovered, n: usize) -> Result<()> {
    let store = open_workspace_store(ws, "deletions list").await?;
    let rows = store
        .recent_deletions(n)
        .await
        .context("reading deletions audit")?;
    if rows.is_empty() {
        println!("[gaviero-deletions] no audit rows.");
        return Ok(());
    }
    println!(
        "{:>4}  {:>6}  {:<14}  {:<8}  {:<19}  reason",
        "id", "mem_id", "deleted_by", "kind", "deleted_at"
    );
    for r in rows {
        println!(
            "{:>4}  {:>6}  {:<14}  {:<8}  {:<19}  {}",
            r.id,
            r.memory_id,
            r.deleted_by,
            r.memory_kind,
            r.deleted_at,
            r.reason.as_deref().unwrap_or("—"),
        );
    }
    Ok(())
}

/// Tier C / C2.2: restore a single audit row and print the outcome.
/// Replays the captured row through `MemoryStore::store_scoped` so the
/// dedup pipeline decides whether the row reinserts cleanly, dedups
/// against a newer row, or is already covered.
async fn run_restore_id_cli(ws: &state::Discovered, audit_id: i64) -> Result<()> {
    use gaviero_core::memory::RestoreOutcome;
    let store = open_workspace_store(ws, "restore").await?;
    let outcome = store
        .restore_deletion(audit_id)
        .await
        .with_context(|| format!("restoring audit {audit_id}"))?;
    match outcome {
        RestoreOutcome::Inserted {
            deletion_id,
            new_memory_id,
        } => println!(
            "[gaviero-restore] audit {deletion_id} reinstated as new memory id {new_memory_id}"
        ),
        RestoreOutcome::Deduplicated {
            deletion_id,
            surviving_memory_id,
        } => println!(
            "[gaviero-restore] audit {deletion_id} merged into existing memory \
             {surviving_memory_id} (dedup hit)"
        ),
        RestoreOutcome::AlreadyCovered { deletion_id } => println!(
            "[gaviero-restore] audit {deletion_id} already covered at a broader scope; \
             nothing new written"
        ),
        RestoreOutcome::Refused {
            deletion_id,
            reason,
        } => {
            eprintln!("[gaviero-restore] refused for audit {deletion_id}: {reason}");
            std::process::exit(2);
        }
    }
    Ok(())
}

/// Tier C / C2.2: restore every pending deletion newer than the given
/// human-readable duration (e.g. `2 hours`, `7 days`).
async fn run_restore_since_cli(ws: &state::Discovered, window: &str) -> Result<()> {
    use gaviero_core::memory::RestoreOutcome;
    let since_offset = parse_restore_since_window(window)?;
    let store = open_workspace_store(ws, "restore-since").await?;
    let outcomes = store
        .restore_deletions_since(&since_offset)
        .await
        .with_context(|| format!("restoring deletions since {since_offset}"))?;
    let mut inserted = 0u32;
    let mut deduped = 0u32;
    let mut covered = 0u32;
    let mut refused = 0u32;
    for o in &outcomes {
        match o {
            RestoreOutcome::Inserted { .. } => inserted += 1,
            RestoreOutcome::Deduplicated { .. } => deduped += 1,
            RestoreOutcome::AlreadyCovered { .. } => covered += 1,
            RestoreOutcome::Refused { .. } => refused += 1,
        }
    }
    println!(
        "[gaviero-restore-since] {} processed (inserted {inserted}, deduped {deduped}, \
         covered {covered}, refused {refused})",
        outcomes.len()
    );
    Ok(())
}

/// Translate `"2 hours"` / `"7 days"` / `"30 minutes"` (singular / plural)
/// into the SQLite relative-datetime string the store API expects.
fn parse_restore_since_window(spec: &str) -> Result<String> {
    let s = spec.trim();
    if s.is_empty() {
        return Err(anyhow::anyhow!(
            "missing duration (e.g. `2 hours`, `7 days`, `30 minutes`)"
        ));
    }
    let mut it = s.split_whitespace();
    let n: u32 = it
        .next()
        .ok_or_else(|| anyhow::anyhow!("missing count"))?
        .parse()
        .map_err(|_| anyhow::anyhow!("count must be a positive integer"))?;
    let unit_raw = it.next().ok_or_else(|| anyhow::anyhow!("missing unit"))?;
    let unit = match unit_raw.trim_end_matches('s') {
        "minute" | "min" => "minutes",
        "hour" | "hr" => "hours",
        "day" => "days",
        other => {
            return Err(anyhow::anyhow!(
                "unsupported unit `{other}` (use minutes / hours / days)"
            ));
        }
    };
    Ok(format!("-{n} {unit}"))
}

/// Tier C / C2.3: drive a bulk-forget from the CLI. Reuses the
/// store's `bulk_forget` so the audit trail matches what the TUI and
/// MCP paths produce. Defaults to dry-run unless `--forget-yes` is
/// set, so an accidental `gaviero-cli --forget-source llm_extracted`
/// can't silently flatten the workspace.
async fn run_forget_cli(
    ws: &state::Discovered,
    filter: gaviero_core::memory::ForgetFilter,
    dry_run: bool,
    reason: Option<&str>,
) -> Result<()> {
    use gaviero_core::memory::deletions::DeletedBy;
    let store = open_workspace_store(ws, "forget").await?;
    let report = store
        .bulk_forget(&filter, dry_run, reason, DeletedBy::UserCommand)
        .await
        .context("running bulk forget")?;
    if report.candidates.is_empty() {
        println!("[gaviero-forget] no matches.");
        return Ok(());
    }
    println!(
        "[gaviero-forget] {} ({} candidates)",
        if dry_run { "dry-run" } else { "live" },
        report.candidates.len(),
    );
    for (k, n) in &report.kind_breakdown {
        println!("  kind   {k:<10}  {n}");
    }
    for (s, n) in &report.scope_breakdown {
        println!("  scope  {s:<32} {n}");
    }
    if !dry_run {
        println!("  deleted: {} (audit rows written)", report.deleted);
    } else {
        println!("  re-run with --forget-yes to confirm the soft-delete.");
    }
    Ok(())
}

/// Tier C / C2.4: drive `/forget-history` from the CLI. Two-step
/// confirmation is enforced via the `--redact-confirm REDACT` literal
/// plus a non-empty `--redact-reason`. Without both, the call aborts
/// with a preview of the row.
async fn run_forget_history_cli(
    ws: &state::Discovered,
    memory_id: i64,
    redact_confirm: Option<&str>,
    redact_reason: Option<&str>,
) -> Result<()> {
    let store = open_workspace_store(ws, "forget-history").await?;

    let body = store
        .read_history_content(memory_id)
        .await
        .context("reading history row")?;
    let Some(body) = body else {
        eprintln!("[gaviero-redact] no history row at id {memory_id}.");
        std::process::exit(2);
    };

    let confirmed = redact_confirm.map(|s| s == "REDACT").unwrap_or(false);
    let reason = redact_reason.unwrap_or("").trim();
    if !confirmed || reason.is_empty() {
        println!(
            "[gaviero-redact] preview of row {memory_id}:\n  {}",
            body.lines().take(10).collect::<Vec<_>>().join("\n  ")
        );
        eprintln!(
            "Re-run with `--forget-history-id {memory_id} --redact-confirm REDACT \
             --redact-reason \"<text>\"` to redact. \
             Redaction is one-way and CANNOT be undone."
        );
        std::process::exit(2);
    }

    let audit_id = store
        .redact_history_row(memory_id, reason)
        .await
        .with_context(|| format!("redacting history row {memory_id}"))?;
    println!("[gaviero-redact] row {memory_id} redacted; audit {audit_id} written.");
    Ok(())
}

/// Tier B / B6: per-scope utilization report from the CLI.
async fn run_utilization_cli(
    ws: &state::Discovered,
    scope_level: i32,
    top: usize,
    ascending: bool,
) -> Result<()> {
    let store = open_workspace_store(ws, "utilization").await?;

    let rows = store
        .top_utilization_in_scope(scope_level, ascending, top)
        .await
        .context("computing utilization")?;
    if rows.is_empty() {
        eprintln!(
            "[gaviero-util] no utilisation data at scope_level={scope_level} \
             (run a few chat turns with telemetry enabled first)"
        );
        return Ok(());
    }
    println!("─── Utilization @ scope_level={scope_level} ───────────────────");
    println!(
        "{:>5}  {:>9}  {:>5}  {:>5}  {:>6}  last_used",
        "id", "rate", "inj", "used", "unused"
    );
    for (id, util) in rows {
        println!(
            "{:>5}  {:>8.2}%  {:>5}  {:>5}  {:>6}  {}",
            id,
            util.utilization_rate * 100.0,
            util.times_injected,
            util.times_used,
            util.times_unused,
            util.last_used_at.unwrap_or_else(|| "—".into())
        );
    }
    Ok(())
}

/// Tier B / T0 bootstrap: dump the most recent N manifests from `repo`'s
/// `memory.db` into a JSONL fixture so the dev can hand-prune it into a
/// real Tier 1 set. Writes to `out` (or stdout if `None`).
async fn bootstrap_eval_fixture(
    repo: &std::path::Path,
    n: usize,
    out: Option<&std::path::Path>,
) -> Result<()> {
    use gaviero_core::memory::eval::{bootstrap_from_manifests, cases_to_jsonl};

    let store = tokio::task::spawn_blocking({
        let repo = repo.to_path_buf();
        move || gaviero_core::memory::init_workspace(&repo)
    })
    .await
    .context("init memory (eval bootstrap)")??;

    let cases = bootstrap_from_manifests(&store, n).await?;
    if cases.is_empty() {
        anyhow::bail!(
            "no usable manifests found at {} (tried last {n}). Run a few chat \
             turns with manifests enabled first.",
            repo.display()
        );
    }
    let body = cases_to_jsonl(&cases)?;
    match out {
        Some(p) => {
            ensure_parent_dir(p)?;
            std::fs::write(p, &body)
                .with_context(|| format!("writing fixture to {}", p.display()))?;
            eprintln!(
                "[gaviero-eval] wrote {} cases to {}",
                cases.len(),
                p.display()
            );
        }
        None => print!("{body}"),
    }
    Ok(())
}

/// Tier B / T0: Run a Tier 1 retrieval smoke test against `repo`'s
/// workspace `memory.db` using the JSONL fixture. Compares against
/// `<fixture>.baseline.json` (if present) and exits non-zero if
/// recall@5 drops more than `cli.eval_tolerance` on any tag or globally.
async fn run_eval_smoke_test(
    repo: &std::path::Path,
    fixture: &std::path::Path,
    cli: &Cli,
) -> Result<()> {
    use gaviero_core::memory::eval::{
        EvalReport, build_report, load_fixture, run_live, worst_recall5_drop,
    };
    use gaviero_core::memory::{MemoryScope, hash_path};

    let cases = load_fixture(fixture).context("loading eval fixture")?;
    if cases.is_empty() {
        anyhow::bail!("eval fixture {} contained no cases", fixture.display());
    }

    let store = open_eval_store(repo, "eval").await?;

    let scope_ctx = MemoryScope {
        global_db: PathBuf::new(),
        workspace_db: PathBuf::new(),
        repo_db: None,
        workspace_id: hash_path(repo),
        repo_id: Some(hash_path(repo)),
        module_path: None,
        run_id: None,
    };

    // Default retrieval cfg + no reranker for the smoke test path.
    // The B2 ablation gate calls `run_live` with an explicit reranker
    // wrapper around this same harness.
    let report = run_live(&store, &scope_ctx, &cases, None, None, None).await?;
    let _ = build_report; // re-export silencer for unused-import lint
    print_eval_report(&report);

    let report_out = cli
        .eval_report_out
        .clone()
        .unwrap_or_else(|| fixture.with_extension("last.json"));
    if let Ok(json) = serde_json::to_string_pretty(&report)
        && let Err(e) = ensure_parent_dir(&report_out)
            .and_then(|()| std::fs::write(&report_out, json).map_err(Into::into))
    {
        tracing::warn!(
            "failed to write eval report to {}: {}",
            report_out.display(),
            e
        );
    }

    let baseline_path = fixture.with_extension("baseline.json");
    if cli.eval_update_baseline {
        if let Ok(json) = serde_json::to_string_pretty(&report) {
            std::fs::write(&baseline_path, json)
                .with_context(|| format!("writing baseline to {}", baseline_path.display()))?;
            eprintln!(
                "[gaviero-eval] baseline updated at {}",
                baseline_path.display()
            );
        }
        return Ok(());
    }

    if !baseline_path.exists() {
        let msg = format!(
            "no baseline at {}; pass --eval-update-baseline to create one, or \
             --eval-allow-missing-baseline to skip the gate for this run.",
            baseline_path.display()
        );
        if cli.eval_allow_missing_baseline {
            eprintln!("[gaviero-eval] {msg}");
            return Ok(());
        }
        anyhow::bail!("{msg}");
    }

    let baseline_json = std::fs::read_to_string(&baseline_path)
        .with_context(|| format!("reading baseline {}", baseline_path.display()))?;
    let baseline: EvalReport = serde_json::from_str(&baseline_json)
        .with_context(|| format!("parsing baseline {}", baseline_path.display()))?;
    let drop = worst_recall5_drop(&baseline, &report);
    eprintln!(
        "[gaviero-eval] worst recall@5 drop vs baseline: {:.3} (tolerance {:.3})",
        drop, cli.eval_tolerance
    );
    if drop > cli.eval_tolerance {
        anyhow::bail!(
            "eval regression: recall@5 dropped by {:.3} (tolerance {:.3})",
            drop,
            cli.eval_tolerance
        );
    }
    Ok(())
}

/// Resolve `memory.embedder.model` from the workspace settings cascade.
/// Returns the empty string when the setting is absent or non-string —
/// which `init_with_embedder_name` interprets as "use the legacy default
/// (nomic)" — so eval runs match the same embedder the TUI / writer
/// will use at retrieval time.
fn resolve_eval_embedder(repo: &std::path::Path) -> String {
    let mut workspace = gaviero_core::workspace::Workspace::single_folder(repo.to_path_buf());
    workspace.ensure_settings();
    workspace
        .resolve_setting(
            gaviero_core::workspace::settings::MEMORY_EMBEDDER_MODEL,
            Some(repo),
        )
        .as_str()
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// B1 fix: open the eval workspace honouring the configured embedder
/// (`memory.embedder.model`). Pre-fix, the eval CLI always opened with
/// `init_workspace` which silently used the legacy default — so a B1
/// regression test against the new embedder would actually be running
/// the *old* one.
async fn open_eval_store(
    repo: &std::path::Path,
    context: &'static str,
) -> Result<std::sync::Arc<gaviero_core::memory::MemoryStore>> {
    let embedder_name = resolve_eval_embedder(repo);
    tokio::task::spawn_blocking({
        let repo = repo.to_path_buf();
        let name = embedder_name.clone();
        move || gaviero_core::memory::init_workspace_with_embedder_name(&repo, &name)
    })
    .await
    .with_context(|| format!("init memory ({context})"))?
}

/// Tier T2 corpus seeding. Walks every `GoldRef::File` entry in
/// `fixture`'s `gold_must` set and writes one Record memory per file
/// at repo scope. Memory content format:
///
/// ```text
/// File <repo-relative path>
/// <leading rustdoc, truncated to doc_chars>
/// Symbols: name1, name2, ...
/// ```
///
/// The substring-rich content lets corpus `gold_must` File / Symbol
/// refs actually match the seeded rows when retrieval scores them by
/// content (which is how the metric helpers in memory::eval work).
///
/// Idempotent: re-running dedupes against existing rows via the
/// writer task's normal store_with_options dedup path.
async fn run_seed_corpus_from_paths(
    repo: &std::path::Path,
    fixture: &std::path::Path,
    doc_chars: usize,
    embedder_name: Option<&str>,
) -> Result<()> {
    use gaviero_core::memory::eval::{GoldRef, load_fixture};
    use gaviero_core::memory::scope::WriteScope;
    use gaviero_core::memory::writer::WriterMessage;
    use gaviero_core::repo_map::builder::extract_symbols;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    let cases = load_fixture(fixture).context("loading eval fixture")?;
    if cases.is_empty() {
        eprintln!(
            "[gaviero-seed] fixture {} has 0 cases; nothing to seed.",
            fixture.display()
        );
        return Ok(());
    }

    // Collect the set of file paths from every case's gold_must File
    // entries. Dedupe so a path referenced by N cases yields one row.
    let mut paths: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for case in &cases {
        for r in &case.gold_must {
            if let GoldRef::File(p) = r
                && !p.ends_with('/')
            {
                paths.insert(p.clone());
            }
        }
    }
    eprintln!(
        "[gaviero-seed] fixture {}: {} cases → {} unique gold_must File paths",
        fixture.display(),
        cases.len(),
        paths.len()
    );
    if paths.is_empty() {
        eprintln!("[gaviero-seed] no File gold refs to seed; exiting.");
        return Ok(());
    }

    // Aggregate counter observer: per-write timing is not interesting,
    // but we want totals for the end-of-run summary because the
    // fire-and-forget enqueue path doesn't return per-call ack.
    #[derive(Default)]
    struct SeedCounters {
        enqueued: AtomicUsize,
        committed: AtomicUsize,
        failed: AtomicUsize,
        last_failure: Mutex<Option<String>>,
    }
    impl gaviero_core::memory::MemoryObserver for SeedCounters {
        fn on_write_enqueued(&self, _kind: &str) {
            self.enqueued.fetch_add(1, Ordering::Relaxed);
        }
        fn on_write_committed(&self, _kind: &str, _result: &gaviero_core::memory::WriteResult) {
            self.committed.fetch_add(1, Ordering::Relaxed);
        }
        fn on_write_failed(&self, kind: &str, error: &str) {
            self.failed.fetch_add(1, Ordering::Relaxed);
            let mut g = self.last_failure.lock().unwrap();
            *g = Some(format!("{kind}: {error}"));
        }
    }
    let counters = std::sync::Arc::new(SeedCounters::default());

    let repo_buf = repo.to_path_buf();
    let embedder_for_seed = embedder_name.map(str::to_string);
    let observer: std::sync::Arc<dyn gaviero_core::memory::MemoryObserver> = counters.clone();
    let services = tokio::task::spawn_blocking({
        let repo_buf = repo_buf.clone();
        move || -> anyhow::Result<std::sync::Arc<gaviero_core::memory::MemoryServices>> {
            let workspace = gaviero_core::workspace::Workspace::single_folder(repo_buf.clone());
            let opts = gaviero_core::memory::ServicesOpts {
                embedder_name: embedder_for_seed,
                llm: None,
                observer: Some(observer),
                manifest_observer: None,
            };
            gaviero_core::memory::MemoryServices::open(&repo_buf, &workspace, opts)
        }
    })
    .await
    .context("init MemoryServices (seed-corpus)")??;

    let scope = WriteScope::Repo {
        repo_id: gaviero_core::memory::hash_path(repo),
    };

    let mut enqueued_local = 0usize;
    let mut skipped_missing = 0usize;
    let mut skipped_unsupported = 0usize;

    for rel_path in &paths {
        let abs = repo.join(rel_path);
        if !abs.exists() {
            eprintln!("[gaviero-seed]   ⨯ missing on disk: {rel_path}");
            skipped_missing += 1;
            continue;
        }
        let source = match std::fs::read_to_string(&abs) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[gaviero-seed]   ⨯ unreadable {rel_path}: {e}");
                skipped_missing += 1;
                continue;
            }
        };
        let ext = abs.extension().and_then(|e| e.to_str()).unwrap_or("");
        if ext.is_empty() {
            skipped_unsupported += 1;
            continue;
        }

        let leading_doc = extract_leading_doc(&source, doc_chars);
        let symbols = extract_symbols(ext, &source);
        let symbol_names: Vec<String> = symbols.iter().map(|s| s.name.clone()).collect();

        let mut content = String::new();
        content.push_str(&format!("File {rel_path}\n"));
        if !leading_doc.is_empty() {
            content.push_str(&leading_doc);
            content.push('\n');
        }
        if !symbol_names.is_empty() {
            content.push_str("Symbols: ");
            content.push_str(&symbol_names.join(", "));
            content.push('\n');
        }

        // Fire-and-forget. ack: None → no per-call timeout. The
        // writer task processes each message at its own pace; we
        // drain after the loop. ONNX embedding can take 100ms+ per
        // message on a cold model and the legacy `user_remember_scoped`
        // path's 500ms ack timeout cannot accommodate that under
        // back-pressure, so we route through the raw enqueue API.
        let msg = WriterMessage::UserRemember {
            namespace: "user_remember".into(),
            key: "user_remember".into(),
            content,
            metadata: None,
            scope: Some(scope.clone()),
            ack: None,
        };
        if let Err(e) = services.writer.enqueue(msg) {
            eprintln!("[gaviero-seed]   ⨯ enqueue failed for {rel_path}: {e}");
            continue;
        }
        enqueued_local += 1;
    }

    eprintln!("[gaviero-seed] enqueued {enqueued_local} writes; draining writer task…");

    // Drain: loop until queue_depth == 0 AND committed+failed >= enqueued.
    let drain_timeout = Duration::from_secs(120);
    let deadline = Instant::now() + drain_timeout;
    loop {
        let depth = services.writer.queue_depth();
        let enq = counters.enqueued.load(Ordering::Relaxed);
        let com = counters.committed.load(Ordering::Relaxed);
        let fail = counters.failed.load(Ordering::Relaxed);
        if depth == 0 && com + fail >= enq {
            break;
        }
        if Instant::now() >= deadline {
            anyhow::bail!(
                "[gaviero-seed] drain timeout: depth={depth} enq={enq} com={com} fail={fail}"
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let enq = counters.enqueued.load(Ordering::Relaxed);
    let com = counters.committed.load(Ordering::Relaxed);
    let fail = counters.failed.load(Ordering::Relaxed);
    let last_fail = counters.last_failure.lock().unwrap().clone();
    eprintln!("[gaviero-seed] done.");
    eprintln!(
        "  enqueued={enq}  committed={com}  failed={fail}  \
         skipped_missing={skipped_missing}  skipped_unsupported={skipped_unsupported}"
    );
    if let Some(msg) = last_fail {
        eprintln!("  last_failure={msg}");
    }
    if com == 0 && fail == 0 {
        eprintln!("  (note: no commits and no failures — observer wiring likely broken)");
    }
    Ok(())
}

/// Extract the leading `//!` rustdoc block from a Rust source file,
/// or an equivalent `///`-prefixed first comment for non-Rust files
/// where the convention applies. Returns up to `max_chars` characters.
fn extract_leading_doc(source: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for line in source.lines() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("//!") {
            out.push_str(rest.trim_start());
            out.push(' ');
        } else if let Some(rest) = trimmed.strip_prefix("///") {
            out.push_str(rest.trim_start());
            out.push(' ');
        } else if trimmed.is_empty() && out.is_empty() {
            // Skip blank header lines before doc starts.
            continue;
        } else {
            break;
        }
        if out.len() >= max_chars {
            break;
        }
    }
    if out.len() > max_chars {
        out.truncate(max_chars);
    }
    out.trim().to_string()
}

/// Tier T1 / T1.3: scope-matrix runner. Loads `fixture`, runs each
/// case against the live store at every scope in `scopes_csv`, and
/// prints a table with Recall / Precision / NDCG / blast metrics so
/// the dev can see whether narrowing scope improves Precision@K.
async fn run_eval_scope_matrix(
    repo: &std::path::Path,
    fixture: &std::path::Path,
    scopes_csv: &str,
) -> Result<()> {
    use gaviero_core::memory::MemoryScope;
    use gaviero_core::memory::eval::{load_fixture, run_scope_matrix};
    use gaviero_core::memory::hash_path;

    let cases = load_fixture(fixture).context("loading eval fixture")?;
    if cases.is_empty() {
        eprintln!(
            "[gaviero-eval] fixture {} has 0 cases; nothing to score.",
            fixture.display()
        );
        return Ok(());
    }
    let scopes: Vec<String> = scopes_csv
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if scopes.is_empty() {
        anyhow::bail!("--eval-scope-matrix-scopes resolved to empty list");
    }

    let store = open_eval_store(repo, "scope matrix").await?;
    let _ = hash_path(repo);
    let scope_ctx = MemoryScope::from_context(repo, Some(repo), None, None);
    let results = run_scope_matrix(&store, &scope_ctx, &cases, &scopes, None, None, None).await?;
    print_scope_matrix(&scopes, &results);
    Ok(())
}

fn print_scope_matrix(
    scopes: &[String],
    results: &[(String, gaviero_core::memory::eval::EvalReport)],
) {
    println!("─── T1.3 scope matrix ─────────────────────────────────────");
    println!("scopes probed: {}", scopes.join(", "));
    // `r@5` (legacy) keys on `expected_memory_id` and is N/A for gold-set
    // corpora. `1-under` is its gold-set equivalent: 1 - mean(|G_must \ R| / |G_must|).
    println!(
        "{:<10}  {:>5}  {:>6}  {:>6}  {:>6}  {:>6}  {:>6}  {:>6}  {:>6}  {:>6}  {:>6}",
        "scope", "n", "r@5", "1-under", "p@5", "p@10", "ndcg5", "ndcg10", "leak", "over", "forbid"
    );
    for (label, r) in results {
        let gold_recall = (1.0 - r.under_retrieval).clamp(0.0, 1.0);
        println!(
            "{:<10}  {:>5}  {:>6.3}  {:>6.3}  {:>6.3}  {:>6.3}  {:>6.3}  {:>6.3}  {:>6.3}  {:>6.3}  {:>6.3}",
            label,
            r.total,
            r.recall_at_5,
            gold_recall,
            r.precision_at_5,
            r.precision_at_10,
            r.ndcg_at_5,
            r.ndcg_at_10,
            r.blast_leakage,
            r.over_retrieval,
            r.forbid_hit_rate,
        );
    }
}

/// Tier B / T0: replay the fixture against persisted manifests. No
/// embedder, no reranker, no LLM — opens the store with a no-op
/// embedder choice (we only read `injection_manifests`).
async fn run_eval_from_manifests(
    repo: &std::path::Path,
    fixture: &std::path::Path,
    n: usize,
) -> Result<()> {
    use gaviero_core::memory::eval::{load_fixture, run_from_manifests};
    let cases = load_fixture(fixture).context("loading eval fixture")?;
    if cases.is_empty() {
        anyhow::bail!("eval fixture {} contained no cases", fixture.display());
    }
    let store = open_eval_store(repo, "eval rescore").await?;
    let report = run_from_manifests(&store, &cases, n).await?;
    print_eval_report(&report);
    Ok(())
}

/// Backup `.gaviero/memory.db` (+ WAL/SHM sidecars) before a destructive
/// eval arm. Restored by [`restore_memory_db`].
struct MemoryDbBackup {
    db: Option<Vec<u8>>,
    wal: Option<Vec<u8>>,
    shm: Option<Vec<u8>>,
}

fn backup_memory_db(repo: &std::path::Path) -> Result<MemoryDbBackup> {
    let dir = repo.join(".gaviero");
    let read = |name: &str| -> Result<Option<Vec<u8>>> {
        let p = dir.join(name);
        if p.exists() {
            Ok(Some(
                std::fs::read(&p).with_context(|| format!("reading {}", p.display()))?,
            ))
        } else {
            Ok(None)
        }
    };
    Ok(MemoryDbBackup {
        db: read("memory.db")?,
        wal: read("memory.db-wal")?,
        shm: read("memory.db-shm")?,
    })
}

fn remove_memory_db(repo: &std::path::Path) -> Result<()> {
    let dir = repo.join(".gaviero");
    for name in ["memory.db", "memory.db-wal", "memory.db-shm"] {
        let p = dir.join(name);
        if !p.exists() {
            continue;
        }
        // Windows: the previous ablation arm's writer task / store
        // connection tears down asynchronously after its owning Arc
        // drops, and unlinking a still-open file is a sharing violation
        // here (unlike Unix). Retry briefly so the per-arm fresh-DB
        // reset doesn't race a teardown that completes within ms.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match std::fs::remove_file(&p) {
                Ok(()) => break,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(_) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                Err(e) => {
                    return Err(e).with_context(|| format!("removing {}", p.display()));
                }
            }
        }
    }
    Ok(())
}

fn restore_memory_db(repo: &std::path::Path, backup: &MemoryDbBackup) -> Result<()> {
    remove_memory_db(repo)?;
    let dir = repo.join(".gaviero");
    std::fs::create_dir_all(&dir)?;
    let write = |name: &str, bytes: &Option<Vec<u8>>| -> Result<()> {
        if let Some(b) = bytes {
            std::fs::write(dir.join(name), b).with_context(|| format!("restoring {name}"))?;
        }
        Ok(())
    };
    write("memory.db", &backup.db)?;
    write("memory.db-wal", &backup.wal)?;
    write("memory.db-shm", &backup.shm)?;
    Ok(())
}

/// One arm of the embedder ablation (S3.1): `(resolve-name, display
/// label, recall/ranking report, (p50, p95, mean) embed latency ms)`.
type EmbedderArm = (
    String,
    String,
    gaviero_core::memory::eval::EvalReport,
    (f64, f64, f64),
);

/// KB-efficiency S1.1 / B1g + S3.1 / PR-4: compare `nomic` (incumbent),
/// `gte-modernbert`, and `jina-code` on the gold-set fixture with a
/// seeded corpus per arm (fair vector space). Reports per-arm recall /
/// ranking metrics (Δ vs the `nomic` incumbent) **and** per-arm CPU
/// embed latency (p50/p95/mean ms/query), since PR-4's flip gate is
/// "code-recall + CPU-latency vs incumbent".
async fn run_eval_embedder_ablation(
    repo: &std::path::Path,
    fixture: &std::path::Path,
) -> Result<()> {
    use gaviero_core::memory::eval::{EvalReport, load_fixture, run_scope_matrix};
    use gaviero_core::memory::{
        MemoryScope, Reranker, build_reranker, hash_path, init_workspace_with_embedder_name,
    };

    // Incumbent first; Δ columns are computed against `arms[0]` (`nomic`).
    // Each entry is (resolve-name, short display label).
    const ARMS: &[(&str, &str)] = &[
        ("nomic", "nomic"),
        ("gte-modernbert", "gte-mbert"),
        ("jina-code", "jina-code"),
    ];

    let cases = load_fixture(fixture).context("loading eval fixture")?;
    if cases.is_empty() {
        anyhow::bail!("eval fixture {} contained no cases", fixture.display());
    }
    let query_texts: Vec<String> = cases.iter().map(|c| c.query.clone()).collect();

    eprintln!(
        "[gaviero-eval] backing up {} before embedder ablation…",
        repo.join(".gaviero/memory.db").display()
    );
    let backup = backup_memory_db(repo)?;

    let mut workspace = gaviero_core::workspace::Workspace::single_folder(repo.to_path_buf());
    workspace.ensure_settings();
    let workspace_root = repo.to_path_buf();
    let retrieval_cfg = workspace.resolve_retrieval_config(Some(&workspace_root));
    let mut rerank_cfg = workspace.resolve_rerank_config(Some(&workspace_root));
    rerank_cfg.enabled = true;

    let reranker_arc: Option<std::sync::Arc<dyn Reranker>> = {
        let model_name = workspace
            .resolve_setting(
                gaviero_core::workspace::settings::MEMORY_RERANKER_MODEL,
                Some(&workspace_root),
            )
            .as_str()
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "minilm".to_string());
        let threads = rerank_cfg.threads;
        eprintln!("[gaviero-eval] loading reranker `{model_name}` for embedder ablation…");

        tokio::task::spawn_blocking(move || build_reranker(&model_name, threads))
            .await
            .context("loading reranker (embedder ablation)")??
    };
    if let Some(ref rr) = reranker_arc
        && let Err(e) = rr.warmup().await
    {
        tracing::warn!(target: "memory_rerank", error = %e, "rerank warmup failed");
    }

    let scope_ctx = MemoryScope {
        global_db: PathBuf::new(),
        workspace_db: PathBuf::new(),
        repo_db: None,
        workspace_id: hash_path(repo),
        repo_id: Some(hash_path(repo)),
        module_path: None,
        run_id: None,
    };

    // (resolve-name, label, recall/ranking report, (p50, p95, mean) ms)
    let mut arms: Vec<EmbedderArm> = Vec::new();
    for &(resolve_name, label) in ARMS {
        eprintln!("[gaviero-eval] embedder arm `{label}` ({resolve_name}): fresh db + seed…");
        // A failed arm (typically: its model can't be downloaded right
        // now) skips loudly instead of aborting the whole ablation —
        // partial cross-arm data beats none, and the verdict block
        // below already reports an absent arm explicitly.
        let arm_result: Result<EmbedderArm> = async {
            remove_memory_db(repo)?;
            run_seed_corpus_from_paths(repo, fixture, 480, Some(resolve_name)).await?;

            let store = tokio::task::spawn_blocking({
                let repo = repo.to_path_buf();
                let model = resolve_name.to_string();
                move || init_workspace_with_embedder_name(&repo, &model)
            })
            .await
            .with_context(|| format!("init memory (embedder ablation, {resolve_name})"))??;

            let matrix = run_scope_matrix(
                &store,
                &scope_ctx,
                &cases,
                &["run".to_string()],
                Some(&retrieval_cfg),
                reranker_arc.as_deref(),
                Some(&rerank_cfg),
            )
            .await?;
            let report = matrix
                .into_iter()
                .next()
                .map(|(_, r)| r)
                .context("scope matrix returned no rows")?;

            // CPU embed-latency probe: a separate, bare embedder load so the
            // timing is pure embed cost (no retrieval / rerank noise).
            let latency = measure_embed_latency(resolve_name, &query_texts).await?;

            Ok((resolve_name.to_string(), label.to_string(), report, latency))
        }
        .await;
        match arm_result {
            Ok(arm) => arms.push(arm),
            Err(e) => eprintln!(
                "[gaviero-eval] arm `{label}` ({resolve_name}) FAILED and is skipped: {e:#} \
                 — rerun the ablation once its model is downloadable."
            ),
        }
    }

    eprintln!("[gaviero-eval] restoring workspace memory.db…");
    restore_memory_db(repo, &backup)?;
    if arms.is_empty() {
        anyhow::bail!("embedder ablation: every arm failed — nothing to report");
    }

    println!("─── Embedder ablation (B1g / S1.1 + S3.1 / PR-4) ───────");
    println!("fixture     : {}", fixture.display());
    println!("scope       : run (seeded gold_must File corpus per arm)");
    println!("cases       : {}", cases.len());
    println!(
        "reranker    : {} ({})",
        if reranker_arc.is_some() { "on" } else { "off" },
        workspace
            .resolve_setting(
                gaviero_core::workspace::settings::MEMORY_RERANKER_MODEL,
                Some(&workspace_root),
            )
            .as_str()
            .unwrap_or("minilm")
    );

    // ── recall / ranking (Δ vs the incumbent `arms[0]`) ──
    println!("\nrecall / ranking (Δ vs incumbent `{}`):", arms[0].0);
    print!("{:13}", "metric");
    for (_, label, _, _) in &arms {
        print!("  {label:>18}");
    }
    println!();
    let row = |name: &str, get: fn(&EvalReport) -> f32| {
        print!("{name:13}");
        let base = get(&arms[0].2);
        for (i, (_, _, r, _)) in arms.iter().enumerate() {
            let v = get(r);
            if i == 0 {
                print!("  {v:>18.3}");
            } else {
                print!("  {:>9.3} ({:+.3})", v, v - base);
            }
        }
        println!();
    };
    row("precision@5", |r| r.precision_at_5);
    row("precision@10", |r| r.precision_at_10);
    row("ndcg@5", |r| r.ndcg_at_5);
    row("ndcg@10", |r| r.ndcg_at_10);
    row("blast_leak", |r| r.blast_leakage);
    row("over_ret", |r| r.over_retrieval);
    // under_ret = fraction of gold_must MISSED — disambiguates a low
    // over_ret (tight-and-complete vs tight-but-dropping-gold).
    row("under_ret", |r| r.under_retrieval);

    // ── CPU embed latency ──
    println!(
        "\nCPU embed latency (ms/query over {} fixture queries, intra_threads=1):",
        query_texts.len()
    );
    println!("{:13}  {:>8}  {:>8}  {:>8}", "arm", "p50", "p95", "mean");
    for (_, label, _, (p50, p95, mean)) in &arms {
        println!("{label:13}  {p50:>8.1}  {p95:>8.1}  {mean:>8.1}");
    }

    // ── verdict: jina-code vs the `nomic` incumbent ──
    let incumbent = &arms[0].2;
    if let Some((_, _, jina, jlat)) = arms.iter().find(|(n, _, _, _)| n == "jina-code") {
        let ndcg5_d = jina.ndcg_at_5 - incumbent.ndcg_at_5;
        let p5_d = jina.precision_at_5 - incumbent.precision_at_5;
        println!(
            "\nverdict     : jina-code vs nomic — ndcg@5 Δ = {:+.3}, precision@5 Δ = {:+.3}, \
             p50 latency = {:.1} ms/query",
            ndcg5_d, p5_d, jlat.0
        );
        println!(
            "PR-4 gate   : embedder-flip authority. Band (per-kind recall@5): ≥ +5 pt across \
             all 4 kinds → flip; ≤ +1 pt or any-kind regression → no flip; between → widen \
             the corpus. Latency tiebreak: if recall ≈, prefer the faster arm for symbol \
             vectors (`repoMap.embedder.model`); memory may keep `nomic`."
        );
    } else {
        println!("\nverdict     : jina-code arm absent — check the ARMS table.");
    }
    Ok(())
}

/// CPU embed-latency probe for the embedder ablation (S3.1). Builds the
/// named embedder fresh and times `embed_query` over the fixture queries
/// on CPU (`OnnxEmbedder` builds its session with `intra_threads = 1`).
/// Returns `(p50, p95, mean)` in milliseconds.
async fn measure_embed_latency(model: &str, queries: &[String]) -> Result<(f64, f64, f64)> {
    let embedder = tokio::task::spawn_blocking({
        let model = model.to_string();
        move || gaviero_core::memory::build_embedder_by_name(&model)
    })
    .await
    .with_context(|| format!("building embedder for latency probe ({model})"))??;

    let mut samples_ms = Vec::with_capacity(queries.len());
    for q in queries {
        let started = std::time::Instant::now();
        embedder
            .embed_query(q)
            .await
            .with_context(|| format!("embed_query during latency probe ({model})"))?;
        samples_ms.push(started.elapsed().as_secs_f64() * 1000.0);
    }
    Ok(percentiles_ms(samples_ms))
}

/// `(p50, p95, mean)` of a millisecond sample set; zeros on empty input.
fn percentiles_ms(mut samples: Vec<f64>) -> (f64, f64, f64) {
    if samples.is_empty() {
        return (0.0, 0.0, 0.0);
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = samples.len();
    let pct = |q: f64| -> f64 {
        let idx = ((q * n as f64).ceil() as usize)
            .saturating_sub(1)
            .min(n - 1);
        samples[idx]
    };
    let mean = samples.iter().sum::<f64>() / n as f64;
    (pct(0.5), pct(0.95), mean)
}

/// Tier B / B2f: rerank ablation. Runs the fixture twice — once with
/// the reranker enabled, once without — and prints recall@K / MRR
/// deltas so the dev can decide whether to flip
/// `memory.reranker.enabled = true`.
///
/// On `build_reranker` failure (no model file, network unavailable),
/// the ablation aborts with a clear message — the off-mode alone is
/// just `--eval-fixture` without this flag, so we don't double-run.
async fn run_eval_rerank_ablation(repo: &std::path::Path, fixture: &std::path::Path) -> Result<()> {
    use gaviero_core::memory::eval::{load_fixture, run_live};
    use gaviero_core::memory::{MemoryScope, Reranker, RetrievalConfig, build_reranker, hash_path};

    let cases = load_fixture(fixture).context("loading eval fixture")?;
    if cases.is_empty() {
        anyhow::bail!("eval fixture {} contained no cases", fixture.display());
    }

    let store = open_eval_store(repo, "rerank ablation").await?;

    let mut workspace = gaviero_core::workspace::Workspace::single_folder(repo.to_path_buf());
    workspace.ensure_settings();
    let workspace_root = repo.to_path_buf();
    // Drive the ON-mode config from settings (model / pool_size / threads /
    // blend) so the temp-repo settings.json can sweep configurations; only
    // `enabled` is forced on.
    let mut rerank_cfg = workspace.resolve_rerank_config(Some(&workspace_root));
    rerank_cfg.enabled = true;
    let model_name = workspace
        .resolve_setting(
            gaviero_core::workspace::settings::MEMORY_RERANKER_MODEL,
            Some(&workspace_root),
        )
        .as_str()
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "gte-reranker-modernbert-base-int8".to_string());

    eprintln!(
        "[gaviero-eval] loading reranker `{model_name}` (pool={}, threads={})…",
        rerank_cfg.pool_size, rerank_cfg.threads
    );
    let threads = rerank_cfg.threads;
    let reranker = tokio::task::spawn_blocking({
        let model = model_name.clone();
        move || build_reranker(&model, threads)
    })
    .await
    .context("loading reranker (ablation)")??;
    let Some(rr) = reranker else {
        anyhow::bail!(
            "rerank model `{model_name}` resolved to none — set \
             `memory.reranker.model` to a known reranker (e.g. \
             gte-reranker-modernbert-int8) or download the model file first."
        );
    };
    let rr_arc: std::sync::Arc<dyn Reranker> = rr;
    if let Err(e) = rr_arc.warmup().await {
        tracing::warn!(target: "memory_rerank", error = %e, "rerank warmup failed");
    }

    let scope_ctx = MemoryScope {
        global_db: PathBuf::new(),
        workspace_db: PathBuf::new(),
        repo_db: None,
        workspace_id: hash_path(repo),
        repo_id: Some(hash_path(repo)),
        module_path: None,
        run_id: None,
    };
    let retrieval_cfg = RetrievalConfig::default();

    eprintln!("[gaviero-eval] running OFF-mode (composite-only)…");
    let off = run_live(&store, &scope_ctx, &cases, Some(&retrieval_cfg), None, None).await?;
    eprintln!("[gaviero-eval] running ON-mode (rerank enabled)…");
    let on = run_live(
        &store,
        &scope_ctx,
        &cases,
        Some(&retrieval_cfg),
        Some(rr_arc.as_ref()),
        Some(&rerank_cfg),
    )
    .await?;

    println!("─── Rerank ablation (B2f) ────────────────────────────");
    println!("model       : {model_name}");
    println!(
        "pool/threads: {} / {} (0=auto)",
        rerank_cfg.pool_size, rerank_cfg.threads
    );
    println!("cases       : {}", cases.len());
    println!("             {:>10}  {:>10}  {:>10}", "off", "on", "Δ");
    let row = |label: &str, a: f32, b: f32| {
        println!("{:11}  {:>10.3}  {:>10.3}  {:>+10.3}", label, a, b, b - a);
    };
    row("recall@1", off.recall_at_1, on.recall_at_1);
    row("recall@5", off.recall_at_5, on.recall_at_5);
    row("recall@10", off.recall_at_10, on.recall_at_10);
    row("MRR", off.mrr, on.mrr);
    // Gold-set (T1.3) metrics: these are the ones that move on a
    // gold-set fixture like `code_prompts.jsonl`, where every case
    // expresses ground truth via `gold_must`/`gold_neutral` and carries
    // no `expected_memory_id` (so Recall@K / MRR above stay ~0).
    row("precision@5", off.precision_at_5, on.precision_at_5);
    row("precision@10", off.precision_at_10, on.precision_at_10);
    row("ndcg@5", off.ndcg_at_5, on.ndcg_at_5);
    row("ndcg@10", off.ndcg_at_10, on.ndcg_at_10);
    row("blast_leak", off.blast_leakage, on.blast_leakage);
    let r5_delta = on.recall_at_5 - off.recall_at_5;
    let ndcg5_delta = on.ndcg_at_5 - off.ndcg_at_5;
    println!(
        "\nverdict     : recall@5 Δ = {:+.3}  |  ndcg@5 Δ = {:+.3}\n\
         (legacy fixtures gate on recall@5; gold-set fixtures gate on \
         ndcg@5 — B2 plan target ≥ +0.030)",
        r5_delta, ndcg5_delta
    );
    Ok(())
}

fn print_eval_report(r: &gaviero_core::memory::eval::EvalReport) {
    println!("─── Tier 1 retrieval eval ────────────────────────────");
    println!("total cases : {}", r.total);
    println!("recall@1    : {:.3}", r.recall_at_1);
    println!("recall@5    : {:.3}", r.recall_at_5);
    println!("recall@10   : {:.3}", r.recall_at_10);
    println!("MRR         : {:.3}", r.mrr);
    if !r.per_tag.is_empty() {
        println!("per-tag recall@5:");
        let mut tags: Vec<_> = r.per_tag.iter().collect();
        tags.sort_by(|a, b| a.0.cmp(b.0));
        for (tag, stats) in tags {
            println!(
                "  {:20} n={:3} r@5={:.3}",
                tag, stats.total, stats.recall_at_5
            );
        }
    }
    let misses: Vec<_> = r.outcomes.iter().filter(|o| !o.hit_at(5)).collect();
    if !misses.is_empty() {
        println!("misses (rank > 5):");
        for o in misses {
            let rank = match o.rank {
                Some(r) => format!("rank={}", r),
                None => "absent".to_string(),
            };
            let expected = o
                .expected_memory_id
                .map(|id| id.to_string())
                .unwrap_or_else(|| "<gold-set>".into());
            println!("  {} expected={} {}", o.id, expected, rank);
        }
    }
}

fn parse_workspace_exclude_patterns(
    workspace: &gaviero_core::workspace::Workspace,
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

/// KB-efficiency S1.3: sweep chat `max_items` and graph budget knobs.
async fn run_eval_budget_sweep(
    repo: &std::path::Path,
    fixture: &std::path::Path,
    cli: &Cli,
) -> Result<()> {
    use gaviero_core::memory::eval::{load_fixture, run_s13_budget_sweep};
    use gaviero_core::memory::{MemoryScope, Reranker, build_reranker, hash_path};
    use gaviero_core::repo_map::RepoMap;

    let cases = load_fixture(fixture).context("loading eval fixture")?;
    if cases.is_empty() {
        anyhow::bail!("eval fixture {} contained no cases", fixture.display());
    }

    let store = open_eval_store(repo, "S1.3 budget sweep").await?;

    let mut workspace = gaviero_core::workspace::Workspace::single_folder(repo.to_path_buf());
    workspace.ensure_settings();
    let workspace_root = repo.to_path_buf();
    let excludes = parse_workspace_exclude_patterns(&workspace, Some(&workspace_root));
    let chat_cfg = workspace.resolve_chat_injection_config(Some(&workspace_root));
    let retrieval_cfg = workspace.resolve_retrieval_config(Some(&workspace_root));
    let rerank_cfg = workspace.resolve_rerank_config(Some(&workspace_root));

    let reranker_arc: Option<std::sync::Arc<dyn Reranker>> = if rerank_cfg.enabled {
        let model_name = workspace
            .resolve_setting(
                gaviero_core::workspace::settings::MEMORY_RERANKER_MODEL,
                Some(&workspace_root),
            )
            .as_str()
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "minilm".to_string());
        let threads = rerank_cfg.threads;
        eprintln!("[gaviero-eval] loading reranker `{model_name}` for chat-path sweep…");

        tokio::task::spawn_blocking(move || build_reranker(&model_name, threads))
            .await
            .context("loading reranker (budget sweep)")??
    } else {
        None
    };
    if let Some(ref rr) = reranker_arc
        && let Err(e) = rr.warmup().await
    {
        tracing::warn!(target: "memory_rerank", error = %e, "rerank warmup failed");
    }

    eprintln!("[gaviero-eval] building RepoMap for graph budget sweep (may take a minute)…");
    let repo_map = tokio::task::spawn_blocking({
        let repo = repo.to_path_buf();
        let excludes = excludes.clone();
        move || RepoMap::build(&repo, &excludes)
    })
    .await
    .context("RepoMap build (budget sweep)")??;

    let scope_ctx = MemoryScope {
        global_db: PathBuf::new(),
        workspace_db: PathBuf::new(),
        repo_db: None,
        workspace_id: hash_path(repo),
        repo_id: Some(hash_path(repo)),
        module_path: None,
        run_id: None,
    };

    let report = run_s13_budget_sweep(
        &store,
        &scope_ctx,
        &cases,
        &chat_cfg,
        &retrieval_cfg,
        reranker_arc.as_deref(),
        if reranker_arc.is_some() {
            Some(&rerank_cfg)
        } else {
            None
        },
        &repo_map,
        // PUSH→PULL Phase 0: sweep down to thin-anchor budgets so Phase 1 can
        // read the token/recall trade-off at 600–1200 tokens, not just the
        // legacy 4k–12k push range.
        &[600, 1_200, 2_400, 4_000, 8_000, 12_000],
        &fixture.to_string_lossy(),
        &repo.to_string_lossy(),
    )
    .await?;
    // TODO pass@k: GraphBudgetSweepRow::pass_at_1 stays `None` until a
    // test-execution harness drives the code-prompt fixture end to end (run the
    // prompt through an agent at each budget, execute the repo's tests, score
    // pass/fail). Until then the sweep reports tokens + retrieval recall only;
    // never let such a hook block or fail the sweep.

    print_s13_budget_sweep_report(&report);

    let report_out = cli
        .eval_report_out
        .clone()
        .unwrap_or_else(|| fixture.with_extension("s13-sweep.json"));
    if let Ok(json) = serde_json::to_string_pretty(&report) {
        ensure_parent_dir(&report_out)
            .and_then(|()| std::fs::write(&report_out, json).map_err(Into::into))
            .with_context(|| format!("writing S1.3 sweep report to {}", report_out.display()))?;
        eprintln!(
            "[gaviero-eval] S1.3 sweep report written to {}",
            report_out.display()
        );
    }
    Ok(())
}

fn print_s13_budget_sweep_report(r: &gaviero_core::memory::eval::S13BudgetSweepReport) {
    println!("─── S1.3 budget sweep ────────────────────────────────");
    println!("fixture   : {}", r.fixture);
    println!("workspace : {}", r.workspace);
    println!();
    println!("max_items sweep (chat injection path):");
    println!(
        "  {:>9}  {:>10}  {:>8}  {:>8}  {:>8}  {:>8}",
        "max_items", "mem_tok", "p@5", "ndcg@5", "under", "leak"
    );
    for row in &r.max_items_sweep {
        println!(
            "  {:>9}  {:>10.1}  {:>8.3}  {:>8.3}  {:>8.3}  {:>8.3}",
            row.max_items,
            row.mean_memory_tokens,
            row.precision_at_5,
            row.ndcg_at_5,
            row.under_retrieval,
            row.blast_leakage,
        );
    }
    println!();
    println!("graphBudgetTokens sweep (repo outline):");
    println!(
        "  {:>9}  {:>10}  {:>6}  {:>6}  {:>6}  {:>6}  {:>10}  {:>7}  {:>9}  {:>7}",
        "budget",
        "outline",
        "files",
        "path",
        "sig",
        "full",
        "turn1_tok",
        "rec@5",
        "cover",
        "pass@1"
    );
    for row in &r.graph_budget_sweep {
        let pass_at_1 = row
            .pass_at_1
            .map(|p| format!("{p:.3}"))
            .unwrap_or_else(|| "-".to_string());
        println!(
            "  {:>9}  {:>10}  {:>6}  {:>6}  {:>6}  {:>6}  {:>10.1}  {:>7.3}  {:>9.3}  {:>7}",
            row.graph_budget_tokens,
            row.outline_tokens,
            row.file_count,
            row.path_only,
            row.signature_only,
            row.full_attach,
            row.mean_turn_one_tokens,
            row.recall_at_5,
            row.outline_recall,
            pass_at_1,
        );
    }
    println!();
    println!(
        "recommended: max_items={} graphBudgetTokens={}",
        r.recommended_max_items, r.recommended_graph_budget_tokens
    );
}

/// PUSH→PULL Phase 1: seeded thin-anchor vs full-push A/B. Offline — builds
/// only the RepoMap (no store / reranker / embedder).
async fn run_eval_anchor_ab(
    repo: &std::path::Path,
    fixture: &std::path::Path,
    cli: &Cli,
) -> Result<()> {
    use gaviero_core::memory::eval::{load_fixture, run_anchor_ab};
    use gaviero_core::repo_map::RepoMap;
    use gaviero_core::workspace::settings;

    let cases = load_fixture(fixture).context("loading eval fixture")?;
    if cases.is_empty() {
        anyhow::bail!("eval fixture {} contained no cases", fixture.display());
    }

    let mut workspace = gaviero_core::workspace::Workspace::single_folder(repo.to_path_buf());
    workspace.ensure_settings();
    let workspace_root = repo.to_path_buf();
    let excludes = parse_workspace_exclude_patterns(&workspace, Some(&workspace_root));

    let anchor_budget = workspace
        .resolve_setting(settings::AGENT_ANCHOR_BUDGET_TOKENS, Some(&workspace_root))
        .as_u64()
        .unwrap_or(1_200) as usize;
    let push_budget = workspace
        .resolve_setting(settings::AGENT_GRAPH_BUDGET_TOKENS, Some(&workspace_root))
        .as_u64()
        .unwrap_or(8_000) as usize;

    eprintln!("[gaviero-eval] building RepoMap for anchor A/B (may take a minute)…");
    let repo_map = tokio::task::spawn_blocking({
        let repo = repo.to_path_buf();
        let excludes = excludes.clone();
        move || RepoMap::build(&repo, &excludes)
    })
    .await
    .context("RepoMap build (anchor A/B)")??;

    // Margin = 0.02 (the plan's pre-registered recall non-inferiority margin).
    let report = run_anchor_ab(
        &repo_map,
        &cases,
        anchor_budget,
        push_budget,
        0.02,
        &fixture.to_string_lossy(),
    );
    print_anchor_ab_report(&report);

    let report_out = cli
        .eval_report_out
        .clone()
        .unwrap_or_else(|| fixture.with_extension("anchor-ab.json"));
    if let Ok(json) = serde_json::to_string_pretty(&report) {
        ensure_parent_dir(&report_out)
            .and_then(|()| std::fs::write(&report_out, json).map_err(Into::into))
            .with_context(|| format!("writing anchor A/B report to {}", report_out.display()))?;
        eprintln!(
            "[gaviero-eval] anchor A/B report written to {}",
            report_out.display()
        );
    }
    Ok(())
}

fn print_anchor_ab_report(r: &gaviero_core::memory::eval::AnchorAbReport) {
    let verdict = |ni: bool| if ni { "NON-INFERIOR" } else { "REGRESSION" };
    println!("─── seeded thin-anchor A/B (thin vs full push) ────────");
    println!("fixture : {}", r.fixture);
    println!(
        "A = anchor {} tok   B = push {} tok   margin {:.3}",
        r.budget_a, r.budget_b, r.margin
    );
    println!(
        "cases   : {} ({} seeds resolved)",
        r.n_cases, r.n_seeds_resolved
    );
    println!();
    println!("headline coverage (files + symbols, all cases):");
    println!(
        "  A={:.3}  B={:.3}  B-A={:+.3}  → {}",
        r.mean_coverage_a,
        r.mean_coverage_b,
        r.mean_coverage_b - r.mean_coverage_a,
        verdict(r.headline_non_inferior),
    );
    println!();
    println!(
        "cross-file coverage (non-seed gold files, {} multi-file cases):",
        r.n_cross_file_cases
    );
    println!(
        "  A={:.3}  B={:.3}  B-A={:+.3}  → {}",
        r.mean_cross_coverage_a,
        r.mean_cross_coverage_b,
        r.mean_cross_coverage_b - r.mean_cross_coverage_a,
        verdict(r.cross_non_inferior),
    );
    println!();
    println!(
        "VERDICT: {}",
        if r.pass {
            "PASS — thin anchor non-inferior within margin on both cuts"
        } else {
            "FAIL — thin anchor regresses beyond margin"
        }
    );
}

fn workspace_setting_string(
    workspace: &gaviero_core::workspace::Workspace,
    key: &str,
) -> Option<String> {
    workspace
        .resolve_setting(key, None)
        .as_str()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn resolve_execution_model(
    cli: &Cli,
    workspace: &gaviero_core::workspace::Workspace,
) -> Result<String> {
    let candidate = cli
        .model
        .clone()
        .or_else(|| {
            workspace_setting_string(workspace, gaviero_core::workspace::settings::AGENT_MODEL)
        })
        .unwrap_or_else(|| "claude:sonnet".to_string());
    resolve_model_spec(&candidate, "execution")
}

fn resolve_coordinator_model(
    cli: &Cli,
    workspace: &gaviero_core::workspace::Workspace,
    execution_model: &str,
) -> Result<String> {
    let candidate = cli
        .coordinator_model
        .clone()
        .or_else(|| {
            workspace_setting_string(
                workspace,
                gaviero_core::workspace::settings::COORDINATOR_MODEL,
            )
        })
        .unwrap_or_else(|| execution_model.to_string());
    resolve_model_spec(&candidate, "coordinator")
}

/// KB-efficiency Phase 1: read the MCP tool-call telemetry sink and
/// print per-tool intrinsic metrics to stdout. Intrinsic only — no
/// task-success correlation. A missing/empty sink is not an error.
fn run_mcp_stats(repo: &std::path::Path, path_override: Option<&std::path::Path>) -> Result<()> {
    let path = path_override
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| gaviero_core::mcp::default_telemetry_path(repo));
    let stats = gaviero_core::mcp::compute_stats(&path)
        .with_context(|| format!("reading MCP telemetry from {}", path.display()))?;
    if stats.is_empty() {
        println!("No MCP tool-call telemetry at {}", path.display());
        return Ok(());
    }
    let total: usize = stats.iter().map(|s| s.calls).sum();
    println!(
        "MCP tool-call stats — {} call(s) at {}",
        total,
        path.display()
    );
    println!(
        "{:<16} {:>6} {:>10} {:>10} {:>8} {:>8} {:>9} {:>9} {:>9}",
        "tool", "calls", "p50(ms)", "p95(ms)", "err%", "empty%", "out n", "out p50", "out p95"
    );
    let tokens = |t: Option<usize>| t.map_or_else(|| "n/a".to_string(), |t| t.to_string());
    for s in &stats {
        println!(
            "{:<16} {:>6} {:>10.2} {:>10.2} {:>7.1}% {:>7.1}% {:>9} {:>9} {:>9}",
            s.tool_name,
            s.calls,
            s.p50_ms,
            s.p95_ms,
            s.error_rate * 100.0,
            s.empty_result_rate * 100.0,
            format!("{}/{}", s.output_samples, s.output_samples + s.output_missing),
            tokens(s.output_p50_tokens),
            tokens(s.output_p95_tokens),
        );
    }
    println!(
        "out: estimated tokens of successful payloads (compact JSON bytes / 4); \
         out n = measured / successful calls."
    );
    Ok(())
}

/// Turns shown by `--history` when `--history-last` is not given.
const DEFAULT_HISTORY_LAST: usize = 20;

/// Selection and output mode for `--history`.
struct HistoryQuery<'a> {
    last: usize,
    conv: Option<&'a str>,
    turn: Option<&'a str>,
    json: bool,
    stats: bool,
}

/// `--history` entry point: maps the `--history-*` flags onto a
/// [`HistoryQuery`]. (Adding these flags overflowed the default 1 MiB
/// Windows main-thread stack in debug builds; `build.rs` reserves 8 MiB.)
fn run_history_cli(cli: &Cli, repo: &std::path::Path) -> Result<()> {
    run_history(
        repo,
        cli.history_path.as_deref(),
        &HistoryQuery {
            last: cli.history_last.unwrap_or(DEFAULT_HISTORY_LAST),
            conv: cli.history_conv.as_deref(),
            turn: cli.history_turn.as_deref(),
            json: cli.history_json,
            stats: cli.history_stats,
        },
    )
}

/// Per-turn history reader. Reads both generations of the TUI's history log
/// through `gaviero_core::history::reader` — the parser the HISTORY panel
/// uses — so the two show the same turns. A missing log is not an error; an
/// unknown `--history-turn` is.
fn run_history(
    repo: &std::path::Path,
    path_override: Option<&std::path::Path>,
    query: &HistoryQuery<'_>,
) -> Result<()> {
    let path = path_override
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| gaviero_core::history::history_path(repo));
    let out = gaviero_core::history::read_records(&path, true);
    let turns = select_history_turns(gaviero_core::history::group_turns(out.records), query);
    if let Some(turn_id) = query.turn
        && turns.is_empty()
    {
        anyhow::bail!("no turn `{turn_id}` in {}", path.display());
    }
    print!("{}", render_history(&path, &turns, out.skipped, query));
    Ok(())
}

/// Apply `--history-conv` / `--history-turn`, then keep the newest
/// `--history-last` turns (oldest first, like the file).
fn select_history_turns(
    turns: Vec<gaviero_core::history::TurnRecords>,
    query: &HistoryQuery<'_>,
) -> Vec<gaviero_core::history::TurnRecords> {
    let mut selected: Vec<_> = turns
        .into_iter()
        .filter(|t| query.conv.is_none_or(|c| t.conv_id.as_deref() == Some(c)))
        .filter(|t| query.turn.is_none_or(|id| t.turn_id.as_deref() == Some(id)))
        .collect();
    if selected.len() > query.last {
        selected.drain(..selected.len() - query.last);
    }
    selected
}

fn render_history(
    path: &std::path::Path,
    turns: &[gaviero_core::history::TurnRecords],
    skipped: usize,
    query: &HistoryQuery<'_>,
) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    if query.json {
        for turn in turns {
            for event in &turn.records {
                if let Ok(line) = serde_json::to_string(&event.record) {
                    let _ = writeln!(out, "{line}");
                }
            }
        }
        return out;
    }
    if turns.is_empty() {
        let _ = writeln!(out, "No history turns at {}", path.display());
    } else if query.stats {
        out.push_str(&render_history_stats(path, turns));
    } else {
        let _ = writeln!(
            out,
            "History — {} turn(s) at {}",
            turns.len(),
            path.display()
        );
        for turn in turns {
            out.push('\n');
            out.push_str(&render_history_turn_summary(turn));
            if query.turn.is_some() {
                for event in &turn.records {
                    let _ = writeln!(
                        out,
                        "\n── #{} {} ──",
                        event.record.seq,
                        event.record.payload.kind_str()
                    );
                    let _ = writeln!(
                        out,
                        "{}",
                        serde_json::to_string_pretty(&event.record).unwrap_or_default()
                    );
                }
            }
        }
    }
    let _ = writeln!(
        out,
        "\n~ = estimate ({} for text, {} for JSON) · exact = provider-reported usage{}",
        gaviero_core::history::Estimator::WordsX13.label(),
        gaviero_core::history::Estimator::CharsDiv4.label(),
        if skipped > 0 {
            format!(" · {skipped} unreadable line(s) skipped")
        } else {
            String::new()
        },
    );
    out
}

fn render_history_turn_summary(turn: &gaviero_core::history::TurnRecords) -> String {
    use gaviero_core::history::{HistoryKind, compact_count as est, grouped_count as exact};
    use std::fmt::Write as _;

    let s = &turn.summary;
    let mut out = String::new();
    if !turn.attributed {
        let _ = writeln!(
            out,
            "UNATTRIBUTED · {} MCP call(s) issued while zero or several conversations streamed",
            s.mcp_count
        );
        return out;
    }
    let _ = writeln!(
        out,
        "turn {} · {} · {} · {}",
        s.turn_id.as_deref().unwrap_or("?"),
        s.started_at.as_deref().unwrap_or("?"),
        s.model.as_deref().unwrap_or("?"),
        s.status.label(),
    );
    let _ = writeln!(
        out,
        "  conv    {} ({})",
        s.conv_title.as_deref().unwrap_or("(untitled)"),
        s.conv_id.as_deref().unwrap_or("?"),
    );
    let _ = writeln!(
        out,
        "  prompt  {} B · ~{} tok · {}",
        s.prompt_bytes,
        est(s.in_tokens_est),
        s.prompt_preview,
    );
    let _ = writeln!(
        out,
        "  tools   {} call(s){} · ~{} in / ~{} out",
        s.tool_count,
        if s.summary_only_tools > 0 {
            format!(" ({} summary-only)", s.summary_only_tools)
        } else {
            String::new()
        },
        est(s.tool_in_tokens_est),
        est(s.tool_out_tokens_est),
    );
    let _ = writeln!(
        out,
        "  mcp     {} call(s) · ~{} in / ~{} out",
        s.mcp_count,
        est(s.mcp_in_tokens_est),
        est(s.mcp_out_tokens_est),
    );
    let memory = turn.records.iter().find_map(|e| match &e.record.payload {
        HistoryKind::MemoryInjection(m) => Some(m),
        _ => None,
    });
    let _ = writeln!(
        out,
        "  memory  {}",
        match memory {
            Some(m) => format!(
                "{}/{} item(s) · ~{}/{} tok",
                m.items_injected,
                m.pool_size,
                est(m.tokens_used_est),
                est(m.token_budget)
            ),
            None => "no memory call".to_string(),
        }
    );
    let _ = writeln!(
        out,
        "  totals  ~{} out · {} · {}",
        est(s.out_tokens_est),
        s.bootstrap_tokens_est
            .map(|b| format!("~{} boot", est(b)))
            .unwrap_or_else(|| "no bootstrap".to_string()),
        match s.exact_usage {
            Some(u) => format!(
                "exact {} in / {} out",
                exact(u.prefix_tokens()),
                exact(u.output_tokens)
            ),
            None => "no exact usage".to_string(),
        },
    );
    out
}

fn render_history_stats(
    path: &std::path::Path,
    turns: &[gaviero_core::history::TurnRecords],
) -> String {
    use gaviero_core::history::{
        HistoryKind, TurnStatus, compact_count as est, grouped_count as exact,
    };
    use std::collections::BTreeMap;
    use std::fmt::Write as _;

    #[derive(Default)]
    struct Row {
        turns: usize,
        tools: usize,
        summary_only: usize,
        mcp: usize,
        memory_calls: usize,
        prompt_est: usize,
        output_est: usize,
        exact_turns: usize,
        exact_in: u64,
        exact_out: u64,
    }

    let mut rows: BTreeMap<String, Row> = BTreeMap::new();
    let mut statuses: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut unattributed_mcp = 0usize;
    for turn in turns {
        let s = &turn.summary;
        if !turn.attributed {
            unattributed_mcp += s.mcp_count;
            continue;
        }
        *statuses.entry(s.status.label()).or_default() += 1;
        let row = rows
            .entry(s.provider.clone().unwrap_or_else(|| "?".to_string()))
            .or_default();
        row.turns += 1;
        row.tools += s.tool_count;
        row.summary_only += s.summary_only_tools;
        row.mcp += s.mcp_count;
        row.memory_calls += usize::from(
            turn.records
                .iter()
                .any(|e| matches!(e.record.payload, HistoryKind::MemoryInjection(_))),
        );
        row.prompt_est += s.in_tokens_est;
        row.output_est += s.out_tokens_est;
        if let Some(u) = s.exact_usage {
            row.exact_turns += 1;
            row.exact_in += u.prefix_tokens();
            row.exact_out += u.output_tokens;
        }
    }

    let mut out = String::new();
    let attributed: usize = rows.values().map(|r| r.turns).sum();
    let _ = writeln!(
        out,
        "History stats — {attributed} turn(s) at {}",
        path.display()
    );
    let status_line: Vec<String> = [
        TurnStatus::Complete,
        TurnStatus::Cancelled,
        TurnStatus::Failed,
        TurnStatus::Incomplete,
    ]
    .iter()
    .map(|st| {
        format!(
            "{} {}",
            statuses.get(st.label()).copied().unwrap_or(0),
            st.label()
        )
    })
    .collect();
    let _ = writeln!(out, "status: {}", status_line.join(" · "));
    if unattributed_mcp > 0 {
        let _ = writeln!(out, "unattributed MCP calls: {unattributed_mcp}");
    }
    let _ = writeln!(
        out,
        "{:<10} {:>6} {:>6} {:>7} {:>5} {:>5} {:>9} {:>9} {:>12} {:>10}",
        "provider",
        "turns",
        "tools",
        "s-only",
        "mcp",
        "mem",
        "~prompt",
        "~output",
        "exact-in",
        "exact-out"
    );
    for (provider, r) in &rows {
        let (exact_in, exact_out) = if r.exact_turns > 0 {
            (exact(r.exact_in), exact(r.exact_out))
        } else {
            ("-".to_string(), "-".to_string())
        };
        let _ = writeln!(
            out,
            "{:<10} {:>6} {:>6} {:>7} {:>5} {:>5} {:>9} {:>9} {:>12} {:>10}",
            provider,
            r.turns,
            r.tools,
            r.summary_only,
            r.mcp,
            r.memory_calls,
            format!("~{}", est(r.prompt_est)),
            format!("~{}", est(r.output_est)),
            exact_in,
            exact_out,
        );
    }
    out
}

async fn run_mcp_reach_probe(cli: &Cli, ws: &state::Discovered) -> Result<()> {
    if cli.no_mcp {
        anyhow::bail!("--mcp-reach-probe needs the gaviero MCP server; omit --no-mcp");
    }
    let repo = ws.state_root.as_path();
    let memory = open_memory_services(ws, "mcp-reach-probe").await?;
    let ledger = gaviero_core::mcp::ProbeLedger::new();
    let (synth, handle, _) = prepare_mcp_for_swarm(
        &McpHost::shared_at(repo),
        &ws.workspace,
        cli,
        &[],
        &Some(memory.stores.clone()),
        Some(&memory.writer),
        Some(ledger.clone()),
    )?;
    let Some(synth) = synth else {
        anyhow::bail!(
            "MCP is disabled for this workspace — enable mcp.gavieroServer.enabled \
             or omit --no-mcp"
        );
    };

    let mut cfg = gaviero_core::mcp::ReachProbeConfig::default();
    if let Some(raw) = cli.reach_providers.as_deref() {
        cfg.providers = raw
            .split(',')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        if cfg.providers.is_empty() {
            anyhow::bail!("--reach-providers is empty");
        }
    }
    cfg.depth = cli.reach_depth;
    cfg.transport = gaviero_core::mcp::ReachTransport::parse(&cli.reach_transport)?;

    eprintln!(
        "[mcp] reach probe providers={} depth={} transport={}",
        cfg.providers.join(","),
        cfg.depth,
        cfg.transport.as_str()
    );
    let report = gaviero_core::mcp::run_reach_probe(repo, &synth, &ledger, &cfg).await?;
    let record = gaviero_core::mcp::ReachRecord::from(report);
    gaviero_core::mcp::ReachStore::merge_save(repo, &record)?;
    eprintln!(
        "[mcp] wrote {}",
        gaviero_core::mcp::ReachRecord::path(repo).display()
    );
    if cli.reach_json {
        println!("{}", serde_json::to_string_pretty(&record)?);
    } else {
        print!("{}", gaviero_core::mcp::format_reach_table(&record));
    }
    let missing = gaviero_core::mcp::report_user_agent_definitions(repo, "gaviero");
    if !missing.is_empty() {
        eprintln!("user agent definitions missing an explicit gaviero server reference:");
        for p in missing {
            eprintln!("  {}", p.display());
        }
    }
    if let Some(h) = handle {
        h.shutdown().await;
    }
    Ok(())
}

fn parse_user_scope_vendors(raw: &str) -> Result<Vec<gaviero_core::mcp::UserScopeVendor>> {
    let mut out = Vec::new();
    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        out.push(gaviero_core::mcp::UserScopeVendor::parse(part)?);
    }
    if out.is_empty() {
        anyhow::bail!("user-scope vendor list is empty");
    }
    Ok(out)
}

fn run_mcp_user_scope(register: bool, raw: &str) -> Result<()> {
    let vendors = parse_user_scope_vendors(raw)?;
    let shim = gaviero_core::mcp::default_shim_abs();
    if register && !shim.is_absolute() {
        anyhow::bail!(
            "gaviero-mcp-shim is not next to this binary ({}); \
             install it or set mcp.gavieroServer.shimBinary to an absolute path",
            shim.display()
        );
    }
    for vendor in vendors {
        let outcome = if register {
            gaviero_core::mcp::register_user_scope(vendor, &shim)?
        } else {
            gaviero_core::mcp::unregister_user_scope(vendor)?
        };
        println!("{}: {:?}", vendor.as_str(), outcome);
    }
    Ok(())
}

/// Dispatch a memory/admin command (see [`admin_flag`]) against the
/// discovered workspace. `--mcp-stats` and `--history` are handled earlier.
async fn run_admin_command(cli: &Cli, ws: &state::Discovered) -> Result<()> {
    let repo = ws.state_root.clone();

    if cli.mcp_reach_probe {
        return run_mcp_reach_probe(cli, ws).await;
    }

    // ── Manifest introspection (Tier S / S4): print and exit ─────
    if cli.manifest_last.is_some() || cli.manifest_turn.is_some() {
        let store = open_workspace_store(ws, "manifest introspection").await?;

        if let Some(turn_id) = &cli.manifest_turn {
            let rows = store
                .manifests_for_turn(turn_id)
                .await
                .context("fetching manifests for turn")?;
            print_manifests(&rows);
        }
        if let Some(n) = cli.manifest_last {
            let rows = store
                .recent_manifests(n.max(1))
                .await
                .context("fetching recent manifests")?;
            print_manifests(&rows);
        }
        return Ok(());
    }

    // ── Tier B / T0: bootstrap a fixture from existing manifests ─
    if let Some(n) = cli.eval_bootstrap_from_manifests {
        return bootstrap_eval_fixture(&repo, n, cli.eval_fixture.as_deref()).await;
    }

    // ── Tier B / T0: Tier 1 retrieval smoke test ─────────────────
    if let Some(fixture_path) = cli.eval_fixture.clone() {
        if let Some(n) = cli.eval_from_manifests {
            return run_eval_from_manifests(&repo, &fixture_path, n).await;
        }
        if cli.eval_embedder_ablation {
            return run_eval_embedder_ablation(&repo, &fixture_path).await;
        }
        if cli.eval_rerank_ablation {
            return run_eval_rerank_ablation(&repo, &fixture_path).await;
        }
        if cli.seed_corpus_from_paths {
            return run_seed_corpus_from_paths(
                &repo,
                &fixture_path,
                cli.seed_corpus_doc_chars,
                None,
            )
            .await;
        }
        if cli.eval_scope_matrix {
            return run_eval_scope_matrix(&repo, &fixture_path, &cli.eval_scope_matrix_scopes)
                .await;
        }
        if cli.eval_budget_sweep {
            return run_eval_budget_sweep(&repo, &fixture_path, cli).await;
        }
        if cli.eval_anchor_ab {
            return run_eval_anchor_ab(&repo, &fixture_path, cli).await;
        }
        return run_eval_smoke_test(&repo, &fixture_path, cli).await;
    }

    // ── Tier A / A2: headless `/remember` ────────────────────────
    if let Some(text) = cli.remember.as_deref() {
        return run_remember_cli(ws, text, &cli.remember_scope).await;
    }

    if let Some(n) = cli.consolidate_history {
        return run_consolidate_history_cli(ws, n.max(1)).await;
    }
    if let Some(batch_id) = cli.consolidate_rollback.as_deref() {
        return run_consolidate_rollback_cli(ws, batch_id).await;
    }

    // ── Tier B / B5: sleeptime hygiene ───────────────────────────
    if cli.sleep {
        return run_sleeptime_cli(ws, cli.sleep_dry_run).await;
    }

    // ── Tier C / C2.2: deletions list / restore ──────────────────
    if let Some(n) = cli.deletions_last {
        return run_deletions_last_cli(ws, n.max(1)).await;
    }
    if let Some(audit_id) = cli.restore_id {
        return run_restore_id_cli(ws, audit_id).await;
    }
    if let Some(window) = cli.restore_since.as_deref() {
        return run_restore_since_cli(ws, window).await;
    }

    // ── Tier C / C2.4: /forget-history ───────────────────────────
    if let Some(id) = cli.forget_history_id {
        return run_forget_history_cli(
            ws,
            id,
            cli.redact_confirm.as_deref(),
            cli.redact_reason.as_deref(),
        )
        .await;
    }

    // ── Tier C / C2.3: bulk forget ───────────────────────────────
    {
        use gaviero_core::memory::ForgetFilter;
        use gaviero_core::memory::scope::MemoryType;
        use gaviero_core::memory::trust_defaults::MemorySource;
        let dry_run = cli.forget_dry_run || !cli.forget_yes;
        let reason = cli.forget_reason.as_deref();
        if let Some(q) = cli.forget_query.as_deref() {
            return run_forget_cli(ws, ForgetFilter::ByQuery(q.to_string()), dry_run, reason).await;
        }
        if let Some(scope_path) = cli.forget_scope.as_deref() {
            let scope_level = if scope_path == "global" {
                gaviero_core::memory::scope::SCOPE_GLOBAL
            } else if scope_path == "workspace" {
                gaviero_core::memory::scope::SCOPE_WORKSPACE
            } else if scope_path.contains("/run:") {
                gaviero_core::memory::scope::SCOPE_RUN
            } else if scope_path.contains("/module:") {
                gaviero_core::memory::scope::SCOPE_MODULE
            } else {
                gaviero_core::memory::scope::SCOPE_REPO
            };
            return run_forget_cli(
                ws,
                ForgetFilter::ByScope {
                    scope_level,
                    scope_path: scope_path.to_string(),
                },
                dry_run,
                reason,
            )
            .await;
        }
        if let Some(t) = cli.forget_type.as_deref() {
            return run_forget_cli(
                ws,
                ForgetFilter::ByType(MemoryType::parse_str(&t.to_lowercase())),
                dry_run,
                reason,
            )
            .await;
        }
        if let Some(s) = cli.forget_source.as_deref() {
            return run_forget_cli(
                ws,
                ForgetFilter::BySource(MemorySource::parse_str(&s.to_lowercase())),
                dry_run,
                reason,
            )
            .await;
        }
    }

    // ── Tier B / B6: per-scope utilization report ────────────────
    if let Some(scope_level) = cli.utilization_scope {
        return run_utilization_cli(
            ws,
            scope_level,
            cli.utilization_top.max(1),
            cli.utilization_asc,
        )
        .await;
    }

    // ── --graph: build/update the workspace code knowledge graph ──
    if cli.graph {
        eprintln!(
            "[graph] building code knowledge graph for {}...",
            repo.display()
        );
        let (store, result) =
            gaviero_core::repo_map::graph_builder::build_graph(&repo, &cli.exclude)
                .context("building code knowledge graph")?;
        let (nodes, edges) = store.stats()?;
        eprintln!("[graph] done");
        eprintln!("  files scanned:   {}", result.files_scanned);
        eprintln!("  files changed:   {}", result.files_changed);
        eprintln!("  files unchanged: {}", result.files_unchanged);
        eprintln!("  files removed:   {}", result.files_removed);
        eprintln!("  total nodes:     {}", nodes);
        eprintln!("  total edges:     {}", edges);

        if cli.enrich {
            use gaviero_core::repo_map::symbol_enrichment::{SymbolEnrichOpts, enrich_graph};
            use gaviero_core::workspace::settings;

            let embedder_setting = ws
                .workspace
                .resolve_setting(settings::REPO_MAP_EMBEDDER_MODEL, Some(&repo))
                .as_str()
                .map(str::to_string)
                .filter(|s| !s.is_empty() && s != "inherit");
            let embed = !cli.enrich_no_embed;
            let opts = SymbolEnrichOpts {
                embed,
                embedder_name: embedder_setting,
            };
            eprintln!("[graph] enriching symbols (rustdoc JSON)…");
            let enrich_result = enrich_graph(&store, &repo, &opts).await?;
            eprintln!("[graph] enrich done");
            eprintln!("  crates processed: {}", enrich_result.crates_processed);
            eprintln!("  symbols written:  {}", enrich_result.symbols_written);
            eprintln!("  unmatched:        {}", enrich_result.symbols_unmatched);
            eprintln!("  skipped (hash):   {}", enrich_result.symbols_skipped_hash);
            eprintln!("  symbol_docs rows: {}", store.symbol_doc_count()?);
            if !enrich_result.rustdoc_failures.is_empty() {
                eprintln!("  rustdoc failures:");
                for f in &enrich_result.rustdoc_failures {
                    eprintln!("    - {f}");
                }
            }
        }
        return Ok(());
    }

    anyhow::bail!("internal error: no handler for the selected admin command")
}

/// Egress proxy observer for headless runs: warn on stderr the first time a
/// provider reaches an unlisted host; `ask` is refused (no prompt).
struct CliEgressObserver;

impl gaviero_core::egress::EgressObserver for CliEgressObserver {
    fn on_egress(&self, event: &gaviero_core::egress::EgressEvent) {
        if event.first_seen && event.decision != "allowed" {
            tracing::warn!(
                provider = %event.provider,
                host = %event.host,
                port = event.port,
                decision = event.decision,
                "egress: host not in agent.network.allow"
            );
        }
    }
}

/// `--hook <provider:event>`: decide one agent hook event (stdin JSON →
/// stdout JSON) and append an audit row under `.gaviero/egress/`.
fn run_hook(arg: &str) -> Result<()> {
    use std::io::{Read, Write};
    use gaviero_core::agent_guard::hook;

    let (provider, event) = hook::parse_hook_arg(arg)?;
    let mut raw = String::new();
    std::io::stdin()
        .read_to_string(&mut raw)
        .context("reading hook input from stdin")?;
    let input: serde_json::Value = serde_json::from_str(&raw).unwrap_or(serde_json::Value::Null);
    let root = hook::hook_root(provider, &input);
    let outcome = hook::handle_hook_at(provider, event, &input, root.clone());
    if let Some(root) = root {
        hook::append_audit(&root, &outcome.audit);
    }
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(outcome.stdout.as_bytes())?;
    stdout.flush()?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    // Hook mode answers an agent CLI mid-tool-call: stdout must carry only
    // the decision JSON and nothing may slow it down, so it runs before
    // tracing, the job object and any workspace setup.
    if let Some(arg) = &cli.hook {
        return run_hook(arg);
    }

    // Initialize tracing: JSON to file when --trace is set, human-readable to stderr otherwise.
    // --verbose/-v = INFO, -vv = DEBUG.
    if let Some(ref trace_path) = cli.trace {
        ensure_parent_dir(trace_path)?;
        let file = std::fs::File::create(trace_path)
            .with_context(|| format!("creating trace file: {}", trace_path.display()))?;
        tracing_subscriber::fmt()
            .json()
            .with_writer(file)
            .with_max_level(tracing::Level::DEBUG)
            .init();
    } else {
        let level = match cli.verbose {
            0 => tracing::Level::WARN,
            1 => tracing::Level::INFO,
            _ => tracing::Level::DEBUG,
        };
        tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .with_max_level(level)
            .init();
    }

    // The agent process tree must die with the CLI. On Windows the kernel
    // enforces it: a kill-on-close Job Object adopted here is inherited by
    // every descendant, and any CLI death closes the handle and terminates
    // the whole tree (agent children run on private consoles — see
    // util::spawn::isolate_console — so the old shared-console Ctrl+C
    // broadcast no longer reaches them). No-op on Unix, where the terminal
    // already signals the foreground process group.
    if let Err(e) = gaviero_core::util::spawn::kill_tree_on_exit() {
        tracing::warn!(
            "could not arm kill-on-exit job object: {e} — \
             Ctrl+C will fall back to Toolhelp process-tree kill"
        );
    }
    // Windows: synchronous SetConsoleCtrlHandler calls TerminateJobObject /
    // Toolhelp on the ctrl thread. Do **not** also register tokio's
    // ctrl_c handler here — it is LIFO and would swallow the event before
    // our handler runs, leaving teardown to an async task that may not be
    // scheduled promptly (and `process::exit` skips kill_on_drop).
    // Unix: tokio swallows SIGINT for this process; children in the
    // foreground group already received SIGINT from the terminal.
    gaviero_core::util::spawn::install_cli_interrupt_handler();
    #[cfg(unix)]
    tokio::spawn(async {
        if tokio::signal::ctrl_c().await.is_ok() {
            eprintln!("Interrupted — terminating agent process tree.");
            let _ = std::io::Write::flush(&mut std::io::stderr());
            gaviero_core::util::spawn::terminate_agent_tree();
            // 130 = 128 + SIGINT
            std::process::exit(130);
        }
    });

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let script_execution_mode = cli
        .script
        .as_ref()
        .map(|p| {
            gaviero_dsl::workflow_execution_mode(p, cli.workflow.as_deref()).map_err(|e| {
                eprintln!("{:?}", e);
                anyhow::anyhow!("failed to read workflow execution_mode from script")
            })
        })
        .transpose()?
        .unwrap_or(gaviero_core::swarm::plan::ExecutionMode::Repo);
    let swarm_workspace = prepare_swarm_workspace(&cli, &cwd, script_execution_mode)?;
    let repo = std::fs::canonicalize(&swarm_workspace.repo_path).with_context(|| {
        format!(
            "resolving repo path: {}",
            swarm_workspace.repo_path.display()
        )
    })?;

    if let Some(vendors) = &cli.mcp_register_user {
        return run_mcp_user_scope(true, vendors);
    }
    if let Some(vendors) = &cli.mcp_unregister_user {
        return run_mcp_user_scope(false, vendors);
    }

    // The workspace a TUI would open here. Admin commands require it; runs
    // share its memory unless `--isolated` (or nothing is found).
    let admin = admin_flag(&cli);
    if cli.isolated
        && let Some(flag) = admin
    {
        anyhow::bail!(
            "--isolated applies to runs (--task, --work-units, --script, --plan); \
             {flag} always uses the workspace found at or above the run root"
        );
    }
    let discovered = state::discover(&repo)?;
    if let Some(d) = &discovered {
        for note in &d.notes {
            eprintln!("[state] {note}");
        }
    }

    // Pure reads (`--mcp-stats`, `--history`) look where the discovered
    // workspace keeps its logs and otherwise fall back to the run root: a
    // missing log is "nothing recorded", not an error, and nothing is
    // written that could be lost.
    let read_root = discovered
        .as_ref()
        .map_or_else(|| repo.clone(), |d| d.state_root.clone());

    // ── KB-efficiency Phase 1: MCP telemetry report ──────────────
    // A pure read of the NDJSON sink. Placed before the C1 migration
    // probe so `--mcp-stats` never forces a migration prompt.
    if cli.mcp_stats {
        return run_mcp_stats(&read_root, cli.mcp_stats_path.as_deref());
    }
    // Per-turn history: a pure read of the TUI's history log, same placement
    // rationale as `--mcp-stats`.
    if cli.history {
        return run_history_cli(&cli, &read_root);
    }

    // Reject malformed `--remember` input before requiring a workspace.
    if let Some(text) = cli.remember.as_deref() {
        parse_remember_args(text, &cli.remember_scope)?;
    }

    // ── Tier C / C1: enforce explicit consent for the typed-stores
    // migration. Headless invocation cannot prompt; require the
    // `--accept-c1-migration` flag if any reachable memory.db is at a
    // pre-v10 schema. Plan §"Anti-patterns to avoid": no silent
    // migration on first run. Isolated runs open no existing store.
    if let Some(d) = discovered
        .as_ref()
        .filter(|_| admin.is_some() || !cli.isolated)
    {
        let pending = gaviero_core::memory::MemoryStores::probe_pending_c1_migrations(
            &d.state_root,
            &d.workspace,
        )
        .context("probing for pending C1 typed-stores migration")?;
        if !pending.is_empty() && !cli.accept_c1_migration {
            eprintln!("Gaviero's memory schema requires a one-time typed-stores upgrade (C1).");
            eprintln!("Affected databases:");
            for p in &pending {
                eprintln!(
                    "  - {}  (v{} → v{})",
                    p.db_path.display(),
                    p.current_version,
                    p.target_version
                );
                eprintln!("    backup → {}", p.proposed_backup_path.display());
            }
            eprintln!();
            eprintln!(
                "Re-run with `--accept-c1-migration` to proceed. Each DB will be \
                 snapshotted to the path shown above before migration."
            );
            std::process::exit(2);
        }
    }

    if let Some(flag) = admin {
        let ws = require_workspace(&discovered, &repo, flag)?;
        return run_admin_command(&cli, ws).await;
    }

    // ── --cleanup-branches: delete leftover gaviero/* branches and exit ──
    if cli.cleanup_branches {
        let report = gaviero_core::swarm::pipeline::cleanup_gaviero_branches(&repo, !cli.force)
            .context("cleaning up gaviero/* branches")?;

        if report.matched.is_empty() {
            eprintln!(
                "[cleanup] no gaviero/* branches found in {}",
                repo.display()
            );
            return Ok(());
        }

        if cli.force {
            eprintln!("[cleanup] deleted {} branch(es):", report.deleted.len());
            for b in &report.deleted {
                eprintln!("  - {}", b);
            }
            for b in &report.skipped_current {
                eprintln!("  ! skipped (current branch): {}", b);
            }
        } else {
            eprintln!(
                "[cleanup] would delete {} branch(es) (dry-run; pass --force to execute):",
                report.matched.len() - report.skipped_current.len()
            );
            for b in &report.matched {
                if report.skipped_current.contains(b) {
                    eprintln!("  ! skipped (current branch): {}", b);
                } else {
                    eprintln!("  - {}", b);
                }
            }
        }
        return Ok(());
    }

    // Where this run's state lives: the discovered workspace, or throwaway
    // state for `--isolated` and for folders no gaviero workspace covers.
    let run_state = match discovered {
        Some(d) if !cli.isolated => state::RunState::Shared(d),
        discovered => {
            if discovered.is_none() && !cli.isolated {
                eprintln!(
                    "[state] no gaviero workspace at or above {} (no .gaviero/settings.json \
                     or .gaviero/memory.db) — running isolated",
                    repo.display()
                );
            }
            state::RunState::isolated(discovered, &repo)?
        }
    };
    eprintln!("[state] {}", run_state.describe());
    // Settings cascade of the discovered workspace (also for isolated runs,
    // which only swap out memory, graph and telemetry).
    let workspace = run_state.workspace().clone();

    // Egress proxy (`agent.network.mode`): every agent spawned by this run is
    // routed through it. The CLI has no prompt, so `ask` acts as `enforce`.
    {
        let config = gaviero_core::egress::EgressConfig::from_workspace(&workspace, &repo);
        if config.mode != gaviero_core::egress::NetworkMode::Off {
            if config.mode == gaviero_core::egress::NetworkMode::Ask {
                eprintln!(
                    "[egress] agent.network.mode = \"ask\" has no prompt in gaviero-cli; \
                     unlisted hosts are refused"
                );
            }
            gaviero_core::egress::install(gaviero_core::egress::EgressService::new(
                config,
                std::sync::Arc::new(CliEgressObserver),
            ));
        }
    }

    // Resolve namespaces: CLI flags override settings, which override folder name
    let write_ns = cli
        .namespace
        .clone()
        .unwrap_or_else(|| workspace.resolve_namespace(None));
    let mut read_nss = workspace.resolve_read_namespaces(None);
    let execution_model = resolve_execution_model(&cli, &workspace)?;
    let coordinator_model = if cli.coordinated {
        Some(resolve_coordinator_model(
            &cli,
            &workspace,
            &execution_model,
        )?)
    } else {
        None
    };
    let ollama_base_url = cli.ollama_base_url.clone().or_else(|| {
        workspace_setting_string(
            &workspace,
            gaviero_core::workspace::settings::AGENT_OLLAMA_BASE_URL,
        )
    });
    // Merge CLI --read-ns flags
    for ns in &cli.read_ns {
        if !read_nss.contains(ns) {
            read_nss.push(ns.clone());
        }
    }
    // Ensure write namespace is in the read list
    if !read_nss.contains(&write_ns) {
        read_nss.insert(0, write_ns.clone());
    }

    eprintln!(
        "[namespace] write={}, read=[{}]",
        write_ns,
        read_nss.join(", ")
    );
    if let Some(ref coord_model) = coordinator_model {
        eprintln!(
            "[model] execution={}, coordinator={}",
            execution_model, coord_model
        );
    } else {
        eprintln!("[model] execution={}", execution_model);
    }

    // Open memory (graceful if it fails — offline, corrupt model, etc.).
    // Shared: the discovered workspace's registry — global, workspace and
    // per-folder DBs with the configured embedder, exactly as the TUI opens
    // it. Isolated: one throwaway DB standing in for every scope.
    let memory: Option<Arc<gaviero_core::memory::MemoryStores>> = {
        let embedder_name = resolve_embedder_name(&workspace, run_state.settings_root(&repo));
        let init = match &run_state {
            state::RunState::Shared(d) => {
                let root = d.state_root.clone();
                let registry_workspace = d.workspace.clone();
                tokio::task::spawn_blocking(move || {
                    gaviero_core::memory::MemoryStores::open(
                        &root,
                        &registry_workspace,
                        &embedder_name,
                    )
                })
            }
            state::RunState::Isolated { scratch, .. } => {
                let db = scratch.memory_db();
                tokio::task::spawn_blocking(move || {
                    gaviero_core::memory::init_with_embedder_name(Some(&db), &embedder_name)
                        .map(gaviero_core::memory::MemoryStores::from_single_store)
                })
            }
        };
        match init.await {
            Ok(Ok(stores)) => {
                eprintln!("[memory] ready");
                Some(stores)
            }
            Ok(Err(e)) => {
                eprintln!("[memory] disabled: {}", e);
                None
            }
            Err(e) => {
                eprintln!("[memory] init panicked: {}", e);
                None
            }
        }
    };

    // Parse work units
    let mut worktree_context_paths = Vec::new();
    let mut plan = if let Some(ref script_path) = cli.script {
        let runtime_prompt = if let Some(ref text) = cli.prompt {
            Some(text.clone())
        } else if let Some(ref p) = cli.prompt_file {
            Some(
                std::fs::read_to_string(p)
                    .with_context(|| format!("reading prompt file: {}", p.display()))?,
            )
        } else {
            None
        };
        let mut override_vars = swarm_workspace
            .override_vars
            .clone()
            .expect("script mode always pre-parses --var overrides");
        for note in gaviero_core::swarm::script_run::materialize_external_vars(
            &repo,
            &mut override_vars,
        )? {
            eprintln!("{note}");
        }
        worktree_context_paths = gaviero_core::swarm::script_run::worktree_context_paths(
            &repo,
            &cwd,
            &override_vars,
            cli.prompt_file.as_deref(),
        );
        let override_params = parse_param_overrides(&cli.params)?;
        let agent_tiers = parse_agent_tiers(&cli.agent_tiers)?;
        let tier_overrides = parse_tier_overrides(&cli.tier_clients, &cli.tier_efforts)?;
        let profile = ProfileCatalog::scan(&workspace, &ScriptCatalog::global_scripts_dir())
            .select(
                cli.profile.as_deref(),
                Some(&gaviero_core::memory::scope::hash_path(&repo)),
                &cwd,
            )
            .map_err(|message| anyhow::anyhow!(message))?;
        if let Some(profile) = &profile {
            eprintln!("[profile] {} ({})", profile.name, profile.path.display());
        }
        // Resolves any `include "..."` directives transitively, so multi-file
        // scripts (shared clients/prompts/etc.) work here.
        for o in &tier_overrides {
            eprintln!(
                "[tier] {} -> client {}, effort {}",
                o.tier,
                o.client.as_deref().unwrap_or("(profile's)"),
                o.effort.as_deref().unwrap_or("(client's)")
            );
        }
        gaviero_dsl::compile_file_with_models(
            script_path,
            profile.as_ref(),
            &tier_overrides,
            cli.workflow.as_deref(),
            runtime_prompt.as_deref(),
            &override_vars,
            &agent_tiers,
            &override_params,
        )
        .map_err(|report| {
            eprintln!("{:?}", report);
            anyhow::anyhow!("DSL compilation failed")
        })?
    } else if let Some(ref task) = cli.task {
        let units = vec![WorkUnit {
            id: "task-0".to_string(),
            description: task.clone(),
            scope: gaviero_core::types::FileScope {
                owned_paths: vec![".".to_string()],
                read_only_paths: Vec::new(),
                interface_contracts: std::collections::HashMap::new(),
            },
            produces_json: vec![],
            produces: vec![],
            depends_on: Vec::new(),
            #[allow(deprecated)]
            backend: Default::default(),
            model: Some(execution_model.clone()),
            effort: None,
            extra: Vec::new(),
            tier: Default::default(),
            privacy: Default::default(),
            coordinator_instructions: String::new(),
            estimated_tokens: 0,
            max_retries: cli.max_retries.min(u8::MAX as u32) as u8,
            timeout_secs: 3600,
            escalation_tier: None,
            read_namespaces: None,
            write_namespace: None,
            memory_importance: None,
            staleness_sources: Vec::new(),
            memory_read_query: None,
            memory_read_limit: None,
            memory_write_content: None,
            impact_scope: false,
            context_callers_of: vec![],
            context_tests_for: vec![],
            context_depth: 2,
            extra_allowed_tools: vec![],
        }];
        gaviero_core::swarm::plan::CompiledPlan::from_work_units(units, None)
    } else if let Some(ref json) = cli.work_units {
        let units =
            serde_json::from_str::<Vec<WorkUnit>>(json).context("parsing --work-units JSON")?;
        gaviero_core::swarm::plan::CompiledPlan::from_work_units(units, None)
    } else if let Some(ref plan_path) = cli.plan {
        let text = std::fs::read_to_string(plan_path)
            .with_context(|| format!("reading --plan {}", plan_path.display()))?;
        let doc: gaviero_core::swarm::plan_document::PlanDocument =
            serde_json::from_str(&text).context("parsing PlanDocument JSON")?;
        // Apply memory defaults from the document onto SwarmConfig later via fields on doc;
        // compiled plan carries fanout/loops.
        doc.into_compiled()
    } else {
        anyhow::bail!("Either --task, --work-units, --script, or --plan is required");
    };

    // Apply iteration CLI flags (override DSL / defaults).
    {
        use gaviero_core::iteration::Strategy;
        if cli.no_iterate {
            plan.iteration_config.strategy = Strategy::SinglePass;
        } else if cli.attempts > 1 {
            plan.iteration_config.strategy = Strategy::BestOfN { n: cli.attempts };
        }
        plan.iteration_config.max_retries = cli.max_retries;
        plan.iteration_config.test_first = cli.test_first;
    }

    // When a --script is in play, the earlier `[model]` banner is only the
    // fallback for DSL units without a `client`/`tier`. Print the actual
    // per-agent resolution so the user sees what will be dispatched.
    if cli.script.is_some() {
        let ordered = plan
            .work_units_ordered()
            .map_err(|e| anyhow::anyhow!("plan graph error: {}", e))?;
        let name_width = ordered
            .iter()
            .chain(plan.loop_judge_units.iter())
            .map(|u| u.id.len())
            .max()
            .unwrap_or(0);
        let fmt_unit = |u: &WorkUnit| {
            let model = u.model.as_deref().unwrap_or("<fallback>");
            format!(
                "  {:<width$}  {:?}  {}",
                u.id,
                u.tier,
                model,
                width = name_width
            )
        };
        eprintln!("[plan] {} agent(s):", ordered.len());
        for u in &ordered {
            eprintln!("{}", fmt_unit(u));
        }
        if !plan.loop_judge_units.is_empty() {
            eprintln!("[plan] {} loop judge(s):", plan.loop_judge_units.len());
            for u in &plan.loop_judge_units {
                eprintln!("{}", fmt_unit(u));
            }
        }
        for (i, lc) in plan.loop_configs.iter().enumerate() {
            eprintln!(
                "[plan] loop {}  agents=[{}]  max_iterations={}  stability={}  iter_start={}",
                i + 1,
                lc.agent_ids.join(", "),
                lc.max_iterations,
                lc.stability,
                lc.iter_start,
            );
        }
    }

    // Fail fast on invalid model specs / unresolvable backends before MCP
    // setup or any agent launch. Pipeline execute repeats this check, but
    // catching it here avoids spending time on memory/MCP for a doomed plan.
    gaviero_core::swarm::pipeline::preflight_plan_models(
        &plan,
        &execution_model,
        ollama_base_url.as_deref(),
    )?;
    eprintln!("[plan] model preflight ok");

    // PR-6-replacement (scope-B follow-up): give the headless swarm an
    // extraction-LLM-equipped writer so completed agents' findings flow
    // through the per-turn extractor, mirroring the TUI. Falls back to no
    // extraction (writer = None → swarm's own raw-only writer) when the
    // extractor is disabled or the backend can't be built.
    //
    // Built before MCP setup because the `memory_flag` signal sink needs
    // this same handle — the tool is the only MCP surface that can cause
    // a write, and it goes through this writer task like everything else.
    let extractor_enabled = workspace
        .resolve_setting(
            gaviero_core::workspace::settings::MEMORY_EXTRACTOR_ENABLED,
            Some(&repo),
        )
        .as_bool()
        .unwrap_or(true);
    let swarm_memory_writer = build_swarm_extractor_writer(
        &workspace,
        &repo,
        &memory,
        extractor_enabled,
        &execution_model,
        ollama_base_url.as_deref(),
    );
    let extract_agent_findings = swarm_memory_writer.is_some();
    // Keep a handle to drain in-flight extractions before the process exits.
    let swarm_writer_drain = swarm_memory_writer.clone();

    // MCP: synthesize per-worktree provider configs + optional in-process server.
    let mcp_script_vars = swarm_workspace.override_vars.as_deref().unwrap_or(&[]);
    let mcp_host = McpHost {
        run_root: &repo,
        endpoint_root: run_state.endpoint_root(&repo),
        telemetry_root: run_state.telemetry_root(),
        memory_root: run_state.mcp_memory_root(&repo),
        graph_db: run_state.graph_db(&repo),
        isolated: run_state.is_isolated(),
    };
    let (mcp_config, mcp_server, config_restore) = prepare_mcp_for_swarm(
        &mcp_host,
        &workspace,
        &cli,
        mcp_script_vars,
        &memory,
        swarm_memory_writer.as_ref(),
        None,
    )?;
    if let Some(ref synth) = mcp_config {
        gaviero_core::mcp::validate_codex_trust_for_extras(synth, &plan, &execution_model)?;
    }

    // plan.max_parallel overrides the CLI flag when declared.
    let effective_max_parallel = plan.max_parallel.unwrap_or(cli.max_parallel);
    eprintln!("[execution] mode={:?}", plan.execution_mode);
    if plan.execution_mode == gaviero_core::swarm::plan::ExecutionMode::Repo
        && effective_max_parallel > 1
        && cli.max_parallel <= 1
    {
        eprintln!(
            "[parallel] workflow requests max_parallel={effective_max_parallel} \
             (CLI default is 1) — using worktree isolation"
        );
    }
    if !worktree_context_paths.is_empty() {
        eprintln!(
            "[worktree] injecting CLI context file(s): {}",
            worktree_context_paths.join(", ")
        );
    }

    // Execute via swarm pipeline
    let swarm_observer = CliSwarmObserver::default();
    let specificity = workspace.resolve_specificity_config(Some(&repo));
    let (swarm_extra_tools, _) = workspace.resolve_agent_tools(Some(&repo));
    // Shell policy from the workspace cascade; agents run in worktrees
    // where `.gaviero/settings.json` does not exist, so it travels here.
    let tool_policy = Some(
        gaviero_core::agent_session::tool_agent::policy::ToolPolicy::from_workspace(
            &workspace,
            Some(&repo),
        ),
    );
    let config = gaviero_core::swarm::pipeline::SwarmConfig {
        execution_mode: plan.execution_mode,
        max_parallel: effective_max_parallel,
        workspace_root: repo.clone(),
        model: execution_model.clone(),
        ollama_base_url: ollama_base_url.clone(),
        use_worktrees: plan.execution_mode == gaviero_core::swarm::plan::ExecutionMode::Repo
            && effective_max_parallel > 1,
        read_namespaces: read_nss,
        write_namespace: write_ns,
        context_files: vec![],
        worktree_context_paths,
        excludes: cli.exclude.clone(),
        memory_writer: swarm_memory_writer,
        mcp_config,
        specificity,
        swarm_extra_tools,
        tool_policy,
        exposed_tools: Some(gaviero_core::mcp::resolve_exposed_tools(
            &workspace,
            Some(&repo),
        )),
        extract_agent_findings,
        resume_from_artifacts: !cli.fresh,
        knowledge_invalidation: None,
        run_timeout_secs: cli.run_timeout,
        chat_injection: workspace.resolve_chat_injection_config(Some(&repo)),
        // Isolated runs neither read the skill catalogs nor emit into them.
        skills_emit: {
            let mut emit =
                gaviero_core::skills::emit::EmitSettings::from_workspace(&workspace, Some(&repo));
            emit.enabled &= !run_state.is_isolated();
            emit
        },
        skill_catalog: (!run_state.is_isolated()).then(|| {
            let global = gaviero_core::skills::SkillCatalog::global_skills_dir();
            let (catalog, _) = gaviero_core::skills::SkillCatalog::scan(&workspace, &global);
            std::sync::Arc::new(catalog)
        }),
        memory_root: run_state.swarm_memory_root(),
        graph_db_path: run_state.swarm_graph_db(&repo),
        // Write claims: the run and its agents publish what they write, so a
        // TUI chat turn running in the same tree leaves those files out of
        // its review (and the dsh/agy reconcile leaves out the TUI's).
        claims: gaviero_core::write_claims::ClaimJournal::machine_default().map(|journal| {
            gaviero_core::write_claims::SwarmClaimConfig {
                journal,
                label: format!("gaviero-cli '{}'", run_display_name(&cli)),
                consume: workspace
                    .resolve_setting(
                        gaviero_core::workspace::settings::TURN_REVIEW_ATTRIBUTION,
                        Some(&repo),
                    )
                    .as_bool()
                    .unwrap_or(true),
            }
        }),
    };

    // --coordinated: produce a DSL plan file for review, then exit.
    // The user reviews the file and runs it with: gaviero --script <path>
    if cli.coordinated {
        if cli.script.is_some() {
            anyhow::bail!("--coordinated requires --task, not --script");
        }
        let task = cli
            .task
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("--coordinated requires --task"))?;
        let coord_config = gaviero_core::swarm::coordinator::CoordinatorConfig {
            model: coordinator_model
                .clone()
                .unwrap_or_else(|| execution_model.clone()),
            ollama_base_url,
            ..Default::default()
        };
        eprintln!("[mode] coordinated — planning DSL ({})", coord_config.model);
        let dsl_text = gaviero_core::swarm::pipeline::plan_coordinated(
            task,
            &config,
            coord_config,
            memory,
            &swarm_observer,
            |agent_id| {
                Box::new(CliAcpObserver::new(agent_id, true))
                    as Box<dyn gaviero_core::observer::AcpObserver>
            },
        )
        .await?;

        let plan_path = if let Some(ref out) = cli.output {
            if out.is_absolute() {
                out.clone()
            } else {
                config.workspace_root.join(out)
            }
        } else {
            let timestamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            config
                .workspace_root
                .join("tmp")
                .join(format!("gaviero_plan_{}.gaviero", timestamp))
        };
        if let Some(parent) = plan_path.parent() {
            std::fs::create_dir_all(parent).context("creating output directory")?;
        }
        std::fs::write(&plan_path, &dsl_text).context("writing plan file")?;

        // Validate immediately so the user gets early feedback on syntax errors.
        // The plan's agents name tiers, so it compiles against the profile a
        // `--script` run of it would use: the `default` one.
        let plan_filename = plan_path.display().to_string();
        let profile = ProfileCatalog::scan(&workspace, &ScriptCatalog::global_scripts_dir())
            .select(None, Some(&gaviero_core::memory::scope::hash_path(&repo)), &cwd)
            .map_err(|message| anyhow::anyhow!(message))?;
        match gaviero_dsl::compile(&dsl_text, &plan_filename, profile.as_ref(), None, None) {
            Ok(compiled) => {
                let agent_count = compiled.graph.node_count();
                let units = compiled.work_units_ordered().unwrap_or_default();
                let tier_count = gaviero_core::swarm::validation::dependency_tiers(&units)
                    .map(|t| t.len())
                    .unwrap_or(1);
                eprintln!(
                    "[plan] valid — {} agents, {} tiers",
                    agent_count, tier_count
                );
            }
            Err(report) => {
                eprintln!("{:?}", report);
                eprintln!("[plan] DSL has errors — edit before running with --script");
            }
        }

        eprintln!("[plan] saved to {}", plan_path.display());
        eprintln!("[plan] review it, then run with:");
        eprintln!("         gaviero --script {}", plan_path.display());
        println!("{}", plan_path.display());
        return Ok(());
    }

    // Load checkpoint for --resume
    let initial_state = if cli.resume {
        let hash = plan.hash();
        match gaviero_core::swarm::execution_state::ExecutionState::load(
            &config.workspace_root,
            &hash,
        ) {
            Ok(Some(state)) => {
                let completed = state
                    .node_states
                    .values()
                    .filter(|s| {
                        s.status == gaviero_core::swarm::execution_state::NodeStatus::Completed
                    })
                    .count();
                eprintln!(
                    "[resume] loaded checkpoint: {}/{} nodes already completed",
                    completed,
                    state.node_states.len()
                );
                Some(state)
            }
            Ok(None) => {
                eprintln!("[resume] no checkpoint found for this plan (starting fresh)");
                None
            }
            Err(e) => {
                eprintln!("[resume] failed to load checkpoint: {} (starting fresh)", e);
                None
            }
        }
    } else {
        None
    };

    // Publish the run for the phone app (any TUI with remote on this machine
    // serves `~/.gaviero/remote/cli-runs`).
    let live = start_live_run(&cli, &plan, &repo);
    let flusher = live.as_ref().map(LiveRunHandle::spawn_flusher);
    let swarm_observer = CliSwarmObserver { live: live.clone() };
    // `--wait-on-limit`: when a provider usage/rate limit stops agents, wait
    // until it clears and resume from the checkpoint. One live record spans
    // every attempt.
    let mut initial_state = initial_state;
    let result = loop {
        let result = gaviero_core::swarm::pipeline::execute(
            &plan,
            &config,
            initial_state.take(),
            memory.clone(),
            &swarm_observer,
            |agent_id| {
                let verbose = cli.script.is_none();
                Box::new(CliAcpObserver::new(agent_id, verbose).publishing(live.clone()))
                    as Box<dyn gaviero_core::observer::AcpObserver>
            },
        )
        .await;
        if !cli.wait_on_limit {
            break result;
        }
        let Some((limited, models)) = limit_models(&result, &plan, &config) else {
            break result;
        };
        wait_for_limits(limited, &models, &config, limit_check_interval(&cli)).await;
        initial_state = match gaviero_core::swarm::execution_state::ExecutionState::load(
            &config.workspace_root,
            &plan.hash(),
        ) {
            Ok(state) => state,
            Err(e) => {
                eprintln!("[limit] could not reload the run checkpoint ({e:#}); stopping");
                break result;
            }
        };
    };
    // The stores must be released before an isolated run deletes its state.
    drop(memory);
    if let Some(flusher) = flusher {
        flusher.stop().await;
    }
    if let Some(live) = live {
        let outcome = match &result {
            Ok(result) => LiveUpdate::Completed(Box::new(result.clone())),
            Err(e) => LiveUpdate::Failed(format!("{e:#}")),
        };
        let _ = tokio::task::spawn_blocking(move || live.finish(outcome)).await;
    }
    let result = result?;

    // Drain the extractor writer before the runtime shuts down, so in-flight
    // swarm-finding extraction (slow LLM calls enqueued right up to the end
    // of `execute`) is not cancelled mid-flight. FIFO `flush` resolves once
    // every enqueued extraction has been processed.
    if let Some(w) = &swarm_writer_drain
        && let Err(e) = w.flush().await
    {
        eprintln!("[memory] swarm extractor flush failed: {e}");
    }

    // Isolated: stop our MCP server, hand the agent configs back, then
    // delete the throwaway state once the writer and server have let go of
    // its databases (`config` and the drain handle hold the last writer
    // handles).
    if run_state.is_isolated() {
        drop(config);
        drop(swarm_writer_drain);
        if let Some(server) = mcp_server {
            server.shutdown().await;
        }
        if let Some(mut restore) = config_restore {
            for error in restore.restore() {
                eprintln!("[state] could not restore agent config {error}");
            }
        }
        if let Some(scratch) = run_state.into_scratch() {
            let path = scratch.root().to_path_buf();
            if let Err(e) = scratch.remove().await {
                eprintln!("[state] isolated state left at {}: {e}", path.display());
            }
        }
    }

    // Output results
    match cli.format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&result)?);
        }
        OutputFormat::Text => {
            for m in &result.manifests {
                let status_str = match &m.status {
                    AgentStatus::Completed => "OK".to_string(),
                    AgentStatus::Failed(e) => format!("FAIL: {}", e),
                    other => format!("{:?}", other),
                };
                println!(
                    "{}: {} ({})",
                    m.work_unit_id,
                    status_str,
                    m.modified_files
                        .iter()
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
        }
    }

    if result.success {
        Ok(())
    } else {
        anyhow::bail!("swarm execution reported failure")
    }
}

/// `--wait-on-limit`: the number of agents a provider usage/rate limit
/// stopped and the distinct `provider:model` specs to check, or `None` when
/// no limit stopped this attempt. A unit not in the compiled plan (a runtime
/// `for` clone) and a limit that failed the whole run are checked against
/// the run's model.
fn limit_models(
    result: &Result<gaviero_core::swarm::models::SwarmResult>,
    plan: &gaviero_core::swarm::plan::CompiledPlan,
    config: &gaviero_core::swarm::pipeline::SwarmConfig,
) -> Option<(usize, Vec<String>)> {
    use gaviero_core::swarm::provider_limit::{is_provider_limit, limited_unit_ids};
    let limited = match result {
        Ok(result) => limited_unit_ids(result),
        Err(e) if is_provider_limit(&format!("{e:#}")) => {
            return Some((1, vec![config.model.clone()]));
        }
        Err(_) => return None,
    };
    if limited.is_empty() {
        return None;
    }
    let router = gaviero_core::swarm::pipeline::tier_router_for_model(
        &config.model,
        config.ollama_base_url.as_deref(),
    );
    let units = plan.work_units_ordered().unwrap_or_default();
    let mut models: Vec<String> = Vec::new();
    for id in &limited {
        let spec = units
            .iter()
            .find(|u| &u.id == id)
            .and_then(|u| router.resolve(u).model_spec())
            .unwrap_or_else(|| config.model.clone());
        if !models.contains(&spec) {
            models.push(spec);
        }
    }
    Some((limited.len(), models))
}

/// Time between limit checks: `--limit-check-minutes`, or the
/// `GAVIERO_LIMIT_CHECK_SECS` test hook (seconds).
fn limit_check_interval(cli: &Cli) -> std::time::Duration {
    std::env::var("GAVIERO_LIMIT_CHECK_SECS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .map(std::time::Duration::from_secs)
        .unwrap_or_else(|| std::time::Duration::from_secs(cli.limit_check_minutes * 60))
}

/// First line of a provider message, cut for one stderr line.
fn limit_message_line(msg: &str) -> String {
    let line = msg.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    let mut cut: String = line.chars().take(200).collect();
    if line.chars().count() > 200 {
        cut.push('…');
    }
    cut
}

/// Block until no limited model still reports a limit: every `interval`,
/// send each model one short prompt. A check that fails for another reason
/// (network, auth) ends the wait too; the resumed run reports that failure.
async fn wait_for_limits(
    limited: usize,
    models: &[String],
    config: &gaviero_core::swarm::pipeline::SwarmConfig,
    interval: std::time::Duration,
) {
    use gaviero_core::swarm::provider_limit::{ProbeOutcome, probe_model, wait_until_clear};
    let every = if interval.as_secs() % 60 == 0 {
        format!("{} min", interval.as_secs() / 60)
    } else {
        format!("{} s", interval.as_secs())
    };
    eprintln!(
        "[limit] {limited} agent(s) stopped by a provider limit ({}); checking every {every} (Ctrl+C stops)",
        models.join(", ")
    );
    let root = config.workspace_root.clone();
    let ollama = config.ollama_base_url.clone();
    wait_until_clear(
        interval,
        || {
            let models = models.to_vec();
            let root = root.clone();
            let ollama = ollama.clone();
            async move {
                let mut unavailable: Option<String> = None;
                for model in &models {
                    match probe_model(model, ollama.as_deref(), &root).await {
                        ProbeOutcome::Clear => {}
                        ProbeOutcome::Limited(msg) => {
                            return ProbeOutcome::Limited(format!("{model}: {msg}"));
                        }
                        ProbeOutcome::Unavailable(msg) => {
                            unavailable.get_or_insert(format!("{model}: {msg}"));
                        }
                    }
                }
                match unavailable {
                    Some(msg) => ProbeOutcome::Unavailable(msg),
                    None => ProbeOutcome::Clear,
                }
            }
        },
        |n, outcome| match outcome {
            ProbeOutcome::Limited(msg) => {
                eprintln!("[limit] check {n}: still limited — {}", limit_message_line(msg));
            }
            ProbeOutcome::Unavailable(msg) => eprintln!(
                "[limit] check {n}: check failed ({}) — resuming anyway",
                limit_message_line(msg)
            ),
            ProbeOutcome::Clear => eprintln!("[limit] check {n}: limit cleared — resuming"),
        },
    )
    .await;
}

/// Start the run's published record (`swarm::live_run`): every planned agent
/// queued, labelled like the SWARM panel labels a run. None when there is no
/// machine folder; a write failure only logs.
/// What a run is called for people: the script (or plan) file stem, or
/// `work units` / `task`, plus ` · <workflow>` when one is picked. Shown by
/// the phone's run list and in write-claim labels (`gaviero-cli '<name>'`).
fn run_display_name(cli: &Cli) -> String {
    let stem = |p: &std::path::Path| {
        p.file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| p.display().to_string())
    };
    let mut script = if let Some(path) = &cli.script {
        stem(path)
    } else if let Some(path) = &cli.plan {
        stem(path)
    } else if cli.work_units.is_some() {
        "work units".to_string()
    } else {
        "task".to_string()
    };
    if let Some(workflow) = &cli.workflow {
        script = format!("{script} · {workflow}");
    }
    script
}

fn start_live_run(
    cli: &Cli,
    plan: &gaviero_core::swarm::plan::CompiledPlan,
    run_root: &std::path::Path,
) -> Option<LiveRunHandle> {
    let store = CliRunStore::machine_default()?;
    let script = run_display_name(cli);
    let folder = run_root
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let planned = plan
        .work_units_ordered()
        .unwrap_or_default()
        .iter()
        .chain(plan.loop_judge_units.iter())
        .map(|unit| PlannedAgent {
            id: unit.id.clone(),
            tier: unit.tier,
            model: unit.model.clone(),
        })
        .collect();
    let mut run = LiveRun::new(CliRunStore::new_run_id(), script, folder, planned);
    // Machine-local only (the phone bodies never carry paths): lets the
    // session host's Overview put the run on its workspace's card.
    let root = run_root
        .canonicalize()
        .unwrap_or_else(|_| run_root.to_path_buf());
    run.workspace = state::discover(&root)
        .ok()
        .flatten()
        .map(|found| found.workspace_file.unwrap_or(found.marker_root));
    run.root = Some(root);
    Some(LiveRunHandle::start(store, run))
}

/// Build an extraction-LLM-equipped memory writer for the headless swarm
/// (PR-6-replacement, scope-B follow-up). Mirrors the TUI: resolve
/// `memory.extractor.model` (falling back to the agent model), build the
/// backend, and spawn a writer task carrying a `BackendConsolidationLlm`.
/// Returns `None` — meaning "no swarm-finding extraction"; the swarm then
/// falls back to its own raw-only writer — when the extractor is disabled,
/// there is no memory store, or the backend cannot be built.
fn build_swarm_extractor_writer(
    workspace: &gaviero_core::workspace::Workspace,
    repo: &std::path::Path,
    memory: &Option<std::sync::Arc<gaviero_core::memory::MemoryStores>>,
    extractor_enabled: bool,
    agent_model: &str,
    ollama_base_url: Option<&str>,
) -> Option<gaviero_core::memory::WriterHandle> {
    use gaviero_core::memory::{
        BackendConsolidationLlm, ConsolidationLlm, WriterConfig, spawn_writer_task,
    };
    if !extractor_enabled {
        return None;
    }
    let stores = memory.as_ref()?.clone();
    let extractor_model = workspace
        .resolve_setting(
            gaviero_core::workspace::settings::MEMORY_EXTRACTOR_MODEL,
            Some(repo),
        )
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| agent_model.to_string());
    let backend = match gaviero_core::swarm::backend::shared::create_backend_for_model(
        &extractor_model,
        ollama_base_url,
    ) {
        Ok(b) => b,
        Err(e) => {
            eprintln!(
                "[memory] swarm-finding extractor disabled (backend `{extractor_model}`: {e})"
            );
            return None;
        }
    };
    let backend: std::sync::Arc<dyn gaviero_core::swarm::backend::AgentBackend> = backend.into();
    let llm: std::sync::Arc<dyn ConsolidationLlm> =
        std::sync::Arc::new(BackendConsolidationLlm::new(backend, repo.to_path_buf()));
    eprintln!("[memory] swarm-finding extractor on (model `{extractor_model}`)");
    Some(spawn_writer_task(WriterConfig {
        stores,
        llm: Some(llm),
        observer: None,
        manifest_observer: None,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gaviero_core::swarm::script_run::reanchor_out_dir_to_workspace;
    use std::fs;
    use std::path::PathBuf;

    fn temp_workspace(name: &str, settings_json: &str) -> PathBuf {
        let base =
            std::env::temp_dir().join(format!("gaviero-cli-test-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join(".gaviero")).unwrap();
        fs::write(base.join(".gaviero/settings.json"), settings_json).unwrap();
        base
    }

    #[test]
    fn wait_on_limit_flags_parse() {
        let cli = Cli::try_parse_from(["gaviero-cli", "--task", "x"]).unwrap();
        assert!(!cli.wait_on_limit);
        assert_eq!(cli.limit_check_minutes, 15);

        let cli = Cli::try_parse_from([
            "gaviero-cli",
            "--task",
            "x",
            "--wait-on-limit",
            "--limit-check-minutes",
            "5",
        ])
        .unwrap();
        assert!(cli.wait_on_limit);
        assert_eq!(cli.limit_check_minutes, 5);

        assert!(
            Cli::try_parse_from(["gaviero-cli", "--task", "x", "--limit-check-minutes", "0"])
                .is_err()
        );
    }

    #[test]
    fn cli_accepts_provider_aware_model_flags() {
        let cli = Cli::try_parse_from([
            "gaviero-cli",
            "--task",
            "fix it",
            "--model",
            "ollama:qwen2.5-coder:7b",
            "--coordinator-model",
            "claude:sonnet",
            "--ollama-base-url",
            "http://localhost:11434",
        ])
        .unwrap();

        assert_eq!(cli.model.as_deref(), Some("ollama:qwen2.5-coder:7b"));
        assert_eq!(cli.coordinator_model.as_deref(), Some("claude:sonnet"));
        assert_eq!(
            cli.ollama_base_url.as_deref(),
            Some("http://localhost:11434")
        );
    }

    #[test]
    fn cli_accepts_repeated_exclude_flags() {
        let cli = Cli::try_parse_from([
            "gaviero-cli",
            "--task",
            "fix it",
            "--exclude",
            "node_modules",
            "--exclude",
            "docencia",
            "--exclude",
            "data/**",
        ])
        .unwrap();
        assert_eq!(
            cli.exclude,
            vec![
                "node_modules".to_string(),
                "docencia".to_string(),
                "data/**".to_string(),
            ]
        );
    }

    #[test]
    fn cli_accepts_comma_separated_exclude_values() {
        let cli = Cli::try_parse_from([
            "gaviero-cli",
            "--task",
            "fix it",
            "--exclude",
            "node_modules,docencia,data/**",
            "--exclude",
            "target,dist",
        ])
        .unwrap();
        assert_eq!(
            cli.exclude,
            vec![
                "node_modules".to_string(),
                "docencia".to_string(),
                "data/**".to_string(),
                "target".to_string(),
                "dist".to_string(),
            ]
        );
    }

    #[test]
    fn cli_accepts_var_with_script() {
        let cli = Cli::try_parse_from([
            "gaviero-cli",
            "--script",
            "workflow.gaviero",
            "--var",
            "LOG_DIR=out/log",
            "--var",
            "FOO=bar",
        ])
        .unwrap();
        assert_eq!(
            cli.vars,
            vec!["LOG_DIR=out/log".to_string(), "FOO=bar".to_string()]
        );
    }

    #[test]
    fn parse_var_overrides_splits_on_first_equals() {
        let raw = vec!["KEY=val=ue".to_string(), "FOO=bar".to_string()];
        let pairs = parse_var_overrides(&raw).unwrap();
        assert_eq!(pairs[0], ("KEY".to_string(), "val=ue".to_string()));
        assert_eq!(pairs[1], ("FOO".to_string(), "bar".to_string()));
    }

    #[test]
    fn parse_var_overrides_rejects_missing_equals() {
        let raw = vec!["BADVAR".to_string()];
        assert!(parse_var_overrides(&raw).is_err());
    }

    #[test]
    fn prepare_swarm_workspace_anchors_repo_and_out_dir_to_plan_file() {
        let dir = tempfile::tempdir().unwrap();
        let plan = dir.path().join("draft.md");
        std::fs::write(&plan, "# draft").unwrap();
        let cli = Cli::try_parse_from([
            "gaviero-cli",
            "--script",
            "workflow.gaviero",
            "--var",
            &format!("PLAN_FILE={}", plan.display()),
        ])
        .unwrap();
        let prep = prepare_swarm_workspace(
            &cli,
            dir.path(),
            gaviero_core::swarm::plan::ExecutionMode::Document,
        )
        .unwrap();
        assert_eq!(
            std::fs::canonicalize(prep.repo_path).unwrap(),
            std::fs::canonicalize(dir.path()).unwrap()
        );
        let vars = prep.override_vars.unwrap();
        assert_eq!(
            vars.iter()
                .find(|(k, _)| k == "OUT_DIR")
                .map(|(_, v)| v.as_str()),
            Some(".")
        );
        assert_eq!(
            vars.iter()
                .find(|(k, _)| k == "PLAN_FILE")
                .map(|(_, v)| v.as_str()),
            Some("draft.md")
        );
    }

    fn out_dir_of(vars: &[(String, String)]) -> &str {
        vars.iter()
            .find(|(k, _)| k == "OUT_DIR")
            .map(|(_, v)| v.as_str())
            .unwrap()
    }

    /// The production failure: `--var OUT_DIR=plans/out` written for a
    /// repo-root invocation stayed repo-root-relative after PLAN_FILE
    /// anchored the workspace to `plans/`, so it resolved to
    /// `plans/plans/out` and in-band file proposals landed nowhere.
    #[test]
    fn reanchor_out_dir_rewrites_a_repo_relative_value() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let workspace = cwd.join("plans");
        std::fs::create_dir_all(workspace.join("out")).unwrap();

        let mut vars = vec![("OUT_DIR".to_string(), "plans/out".to_string())];
        reanchor_out_dir_to_workspace(&mut vars, &cwd, &workspace).unwrap();
        assert_eq!(out_dir_of(&vars), "out");
    }

    /// A bare `research` from an unrelated cwd was always meant to be
    /// workspace-relative — rewriting it would point outside the workspace.
    #[test]
    fn reanchor_out_dir_leaves_workspace_relative_values_alone() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let workspace = cwd.join("plans");
        std::fs::create_dir_all(&workspace).unwrap();

        let mut vars = vec![("OUT_DIR".to_string(), "research".to_string())];
        reanchor_out_dir_to_workspace(&mut vars, &cwd, &workspace).unwrap();
        assert_eq!(out_dir_of(&vars), "research");
    }

    /// Running from inside the plan's own directory already resolves
    /// correctly; the value must survive untouched.
    #[test]
    fn reanchor_out_dir_noop_when_cwd_is_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(workspace.join("out")).unwrap();

        let mut vars = vec![("OUT_DIR".to_string(), "out".to_string())];
        reanchor_out_dir_to_workspace(&mut vars, &workspace, &workspace).unwrap();
        assert_eq!(out_dir_of(&vars), "out");
    }

    #[test]
    fn reanchor_out_dir_relativizes_an_absolute_value_inside_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let workspace = cwd.join("plans");
        let out = workspace.join("out");
        std::fs::create_dir_all(&out).unwrap();

        let mut vars = vec![("OUT_DIR".to_string(), out.display().to_string())];
        reanchor_out_dir_to_workspace(&mut vars, &cwd, &workspace).unwrap();
        assert_eq!(out_dir_of(&vars), "out");
    }

    #[test]
    fn reanchor_out_dir_rejects_an_absolute_value_outside_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let workspace = cwd.join("plans");
        let elsewhere = cwd.join("elsewhere");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();

        let mut vars = vec![("OUT_DIR".to_string(), elsewhere.display().to_string())];
        let err = reanchor_out_dir_to_workspace(&mut vars, &cwd, &workspace).unwrap_err();
        assert!(
            err.to_string().contains("outside the document workspace"),
            "got: {err}"
        );
    }

    #[test]
    fn reanchor_out_dir_is_a_noop_without_the_var() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let mut vars: Vec<(String, String)> = vec![];
        reanchor_out_dir_to_workspace(&mut vars, &cwd, &cwd).unwrap();
        assert!(vars.is_empty());
    }

    #[test]
    fn cli_accepts_history_flags() {
        let cli = Cli::try_parse_from([
            "gaviero-cli",
            "--history",
            "--history-last",
            "5",
            "--history-conv",
            "c1",
            "--history-path",
            "turns.ndjson",
        ])
        .unwrap();
        assert!(cli.history);
        assert_eq!(cli.history_last, Some(5));
        assert_eq!(cli.history_conv.as_deref(), Some("c1"));
        assert!(Cli::try_parse_from(["gaviero-cli", "--history-stats"]).is_err());
        assert!(
            Cli::try_parse_from([
                "gaviero-cli",
                "--history",
                "--history-json",
                "--history-stats"
            ])
            .is_err()
        );
    }

    #[test]
    fn history_selection_filters_then_keeps_the_newest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("turns.ndjson");
        let r = gaviero_core::history::HistoryRecorder::with_path_and_cap(path.clone(), 1 << 20);
        for (conv, turn) in [
            ("c1", "c1-1"),
            ("c2", "c2-1"),
            ("c1", "c1-2"),
            ("c1", "c1-3"),
        ] {
            r.begin_turn(
                conv,
                turn,
                gaviero_core::history::TurnStart {
                    provider: "claude".into(),
                    model: "claude:sonnet".into(),
                    conv_title: None,
                    workspace_root: ".".into(),
                    prompt: format!("prompt {turn}"),
                    prompt_bytes: 0,
                    prompt_truncated: false,
                    input_tokens_est: None,
                    estimator: None,
                    after_reset: false,
                },
                false,
            );
            r.end_turn(turn, gaviero_core::history::TurnEnd::new(false, None, 0));
        }
        let turns = || {
            gaviero_core::history::group_turns(
                gaviero_core::history::read_records(&path, true).records,
            )
        };
        let query = |last, conv, turn| HistoryQuery {
            last,
            conv,
            turn,
            json: false,
            stats: false,
        };
        let ids = |sel: Vec<gaviero_core::history::TurnRecords>| {
            sel.into_iter()
                .map(|t| t.turn_id.unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids(select_history_turns(turns(), &query(2, Some("c1"), None))),
            vec!["c1-2", "c1-3"]
        );
        assert_eq!(
            ids(select_history_turns(
                turns(),
                &query(20, None, Some("c2-1"))
            )),
            vec!["c2-1"]
        );
        let report = render_history(
            &path,
            &select_history_turns(turns(), &query(20, None, None)),
            0,
            &query(20, None, None),
        );
        assert!(report.contains("History — 4 turn(s)"));
        assert!(report.contains("~ = estimate"));
    }

    #[test]
    fn cli_accepts_mcp_url_flags() {
        let cli = Cli::try_parse_from([
            "gaviero-cli",
            "--task",
            "x",
            "--mcp-url",
            "consensus=https://example/mcp",
            "--mcp-codex-trust",
            "granted",
        ])
        .unwrap();
        let overrides = mcp_overrides_from_cli(&cli, &[]).unwrap();
        assert_eq!(overrides.extra_urls.len(), 1);
        assert_eq!(
            overrides.codex_trust,
            Some(gaviero_core::mcp::TrustConsent::Granted)
        );
    }

    #[test]
    fn cli_accepts_mcp_reach_probe_flags() {
        let cli = Cli::try_parse_from([
            "gaviero-cli",
            "--mcp-reach-probe",
            "--reach-providers",
            "claude,codex",
            "--reach-depth",
            "1",
            "--reach-transport",
            "stdio",
            "--reach-json",
        ])
        .unwrap();
        assert!(cli.mcp_reach_probe);
        assert_eq!(cli.reach_providers.as_deref(), Some("claude,codex"));
        assert_eq!(cli.reach_depth, 1);
        assert_eq!(cli.reach_transport, "stdio");
        assert!(cli.reach_json);

        let defaults = Cli::try_parse_from(["gaviero-cli", "--mcp-reach-probe"]).unwrap();
        assert_eq!(defaults.reach_depth, 1);
        assert_eq!(defaults.reach_transport, "stdio");
        assert!(!defaults.reach_json);
        assert!(defaults.reach_providers.is_none());
    }

    #[test]
    fn cli_accepts_mcp_register_user_flags() {
        let both = Cli::try_parse_from(["gaviero-cli", "--mcp-register-user"]).unwrap();
        assert_eq!(both.mcp_register_user.as_deref(), Some("claude,codex"));
        let one = Cli::try_parse_from(["gaviero-cli", "--mcp-register-user", "claude"]).unwrap();
        assert_eq!(one.mcp_register_user.as_deref(), Some("claude"));
        let off = Cli::try_parse_from(["gaviero-cli", "--mcp-unregister-user", "codex"]).unwrap();
        assert_eq!(off.mcp_unregister_user.as_deref(), Some("codex"));
    }

    #[test]
    #[ignore = "live vendor CLIs; run: cargo run -p gaviero-cli -- --mcp-reach-probe --reach-providers claude"]
    fn live_mcp_reach_probe_claude() {}

    #[test]
    fn cli_accepts_prompt_file_with_script() {
        let cli = Cli::try_parse_from([
            "gaviero-cli",
            "--script",
            "workflow.gaviero",
            "--prompt-file",
            "prompt.txt",
        ])
        .unwrap();
        assert_eq!(
            cli.prompt_file.as_deref(),
            Some(std::path::Path::new("prompt.txt"))
        );
    }

    #[test]
    fn cli_rejects_prompt_file_without_script() {
        let err = Cli::try_parse_from([
            "gaviero-cli",
            "--task",
            "fix it",
            "--prompt-file",
            "prompt.txt",
        ])
        .unwrap_err();
        assert!(err.to_string().contains("--prompt-file"));
    }

    #[test]
    fn cli_accepts_prompt_with_script() {
        let cli = Cli::try_parse_from([
            "gaviero-cli",
            "--script",
            "workflow.gaviero",
            "--prompt",
            "Short topic title for logs",
        ])
        .unwrap();
        assert_eq!(cli.prompt.as_deref(), Some("Short topic title for logs"));
        assert!(cli.prompt_file.is_none());
    }

    #[test]
    fn cli_rejects_prompt_without_script() {
        let err =
            Cli::try_parse_from(["gaviero-cli", "--task", "fix it", "--prompt", "Short topic"])
                .unwrap_err();
        assert!(err.to_string().contains("--prompt"));
    }

    #[test]
    fn cli_rejects_prompt_with_prompt_file() {
        let err = Cli::try_parse_from([
            "gaviero-cli",
            "--script",
            "workflow.gaviero",
            "--prompt",
            "inline",
            "--prompt-file",
            "prompt.txt",
        ])
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("--prompt") && msg.contains("--prompt-file"));
    }

    #[test]
    fn cli_accepts_workflow_with_script() {
        let cli = Cli::try_parse_from([
            "gaviero-cli",
            "--script",
            "workflow.gaviero",
            "--workflow",
            "consensus_review",
        ])
        .unwrap();
        assert_eq!(cli.workflow.as_deref(), Some("consensus_review"));
    }

    #[test]
    fn cli_rejects_workflow_without_script() {
        let err = Cli::try_parse_from([
            "gaviero-cli",
            "--task",
            "fix it",
            "--workflow",
            "consensus_review",
        ])
        .unwrap_err();
        assert!(err.to_string().contains("--workflow"));
    }

    #[test]
    fn cli_accepts_consolidate_history_flag() {
        let bare = Cli::try_parse_from(["gaviero-cli", "--consolidate-history"]).unwrap();
        assert_eq!(bare.consolidate_history, Some(10));

        let counted = Cli::try_parse_from(["gaviero-cli", "--consolidate-history", "3"]).unwrap();
        assert_eq!(counted.consolidate_history, Some(3));
    }

    #[test]
    fn cli_accepts_consolidate_rollback_flag() {
        let cli = Cli::try_parse_from(["gaviero-cli", "--consolidate-rollback", "abc"]).unwrap();
        assert_eq!(cli.consolidate_rollback.as_deref(), Some("abc"));
    }

    #[test]
    fn ensure_parent_dir_creates_nested_path() {
        let tmp = std::env::temp_dir().join(format!(
            "gaviero-cli-ensure-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let nested = tmp.join("a/b/c/file.json");
        assert!(!tmp.exists());
        ensure_parent_dir(&nested).unwrap();
        assert!(nested.parent().unwrap().is_dir());
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn ensure_parent_dir_handles_bare_filename() {
        ensure_parent_dir(std::path::Path::new("foo.json")).unwrap();
    }

    #[test]
    fn resolve_model_spec_rejects_unknown_provider_prefix() {
        let err = resolve_model_spec("openai:gpt-4.1", "execution").unwrap_err();
        assert!(err.to_string().contains("invalid execution model spec"));
    }

    #[test]
    fn resolve_execution_model_prefers_cli_over_workspace() {
        let root = temp_workspace(
            "execution-model",
            r#"{
              "agent": {
                "model": "claude:opus"
              }
            }"#,
        );
        let workspace = gaviero_core::workspace::Workspace::single_folder(root.clone());
        let cli = Cli::try_parse_from([
            "gaviero-cli",
            "--task",
            "fix it",
            "--model",
            "ollama:qwen2.5-coder:7b",
        ])
        .unwrap();

        let resolved = resolve_execution_model(&cli, &workspace).unwrap();
        assert_eq!(resolved, "ollama:qwen2.5-coder:7b");

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn resolve_coordinator_model_uses_workspace_before_execution_fallback() {
        let root = temp_workspace(
            "coordinator-model",
            r#"{
              "agent": {
                "model": "claude:haiku",
                "coordinator": {
                  "model": "claude:sonnet"
                }
              }
            }"#,
        );
        let workspace = gaviero_core::workspace::Workspace::single_folder(root.clone());
        let cli =
            Cli::try_parse_from(["gaviero-cli", "--task", "plan it", "--coordinated"]).unwrap();

        let execution = resolve_execution_model(&cli, &workspace).unwrap();
        let coordinator = resolve_coordinator_model(&cli, &workspace, &execution).unwrap();

        assert_eq!(execution, "claude:haiku");
        assert_eq!(coordinator, "claude:sonnet");

        let _ = fs::remove_dir_all(root);
    }
}
