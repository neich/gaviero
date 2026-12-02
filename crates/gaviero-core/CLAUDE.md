# gaviero-core

All runtime logic: swarm orchestration, memory, MCP server, ACP/agent sessions, write gate, scope + validation gates, git, terminal, repo-map, skills. **No UI or DSL dependencies.**

## Build & Test

```bash
cargo test -p gaviero-core
cargo clippy -p gaviero-core
cargo test -p gaviero-core --features api-embedders   # placeholder factory only
```

Network/model tests (Ollama, embedder downloads, Cursor/Codex/Claude CLI presence) are `#[ignore]`.

## Architecture

**28 pub mods** — enumerate from [`src/lib.rs`](src/lib.rs). Orientation (not a substitute for reading the modules):

| Area | Entry | Notes |
|---|---|---|
| Swarm | [`swarm/`](src/swarm) | Six-phase pipeline; backends in [`swarm/backend/`](src/swarm/backend): `claude_code`, `codex`, `cursor`, `ollama`, `deepseek`, `dsh`, `agy`, `mock`, `Custom` — all behind [`AgentBackend`](src/swarm/backend/mod.rs). |
| Agent session | [`agent_session/`](src/agent_session) | `claude`, `codex_exec`, `codex_app_server`, `cursor`, `ollama`, [`tool_agent/`](src/agent_session/tool_agent) (`deepseek:`), [`agent_client_protocol/`](src/agent_session/agent_client_protocol) (`dsh:`, `agy:`), `registry`. |
| MCP | [`mcp/`](src/mcp) | Eleven tools — nine read-only (incl. `memory_ping`, `symbol_refs`) + write-adjacent `memory_flag` ([`tools.rs`](src/mcp/tools.rs)) + interactive `ask_user_question` ([`ask.rs`](src/mcp/ask.rs): listed only on a loopback-HTTP connection carrying `x-gaviero-conversation`, parks the TUI question overlay, touches no store); stdio endpoint via [`transport.rs`](src/mcp/transport.rs); loopback HTTP ([`http.rs`](src/mcp/http.rs)); reach probe; user-scope registration; signal sink ([`signal.rs`](src/mcp/signal.rs)). |
| Memory | [`memory/`](src/memory) | Multi-DB ONNX store; single writer task ([`writer.rs`](src/memory/writer.rs)); merged multi-scope hybrid retrieval (RRF). |
| Write path | [`write_gate.rs`](src/write_gate.rs), [`scope_enforcer.rs`](src/scope_enforcer.rs) | Modes: Interactive / AutoAccept / Deferred / RejectAll. Swarm, CLI, and the TUI's fallback when turn capture is unavailable. |
| Agent guard | [`agent_guard/`](src/agent_guard) | `.gaviero/settings.json` → per-provider read policy (Claude `--settings`, Cursor `hooks.json`, Codex thread config, agy `.agents/hooks.json` via [`agy.rs`](src/agent_guard/agy.rs)) + `gaviero-cli --hook` decisions (`agy:pre-tool-use` included). Per-conversation `/add-dir` read grants ride `AgentOptions::session_read_folders`. Claude's outside-read safety checks on Bash (`PermissionReason::is_outside_read_check`: no allow rule clears them) are answered by gaviero in `ClaudeSession` when `claude::answer_read_check` finds the command cleared by `ToolPolicy` and every path inside `AcpSession::working_dirs` (the `--add-dir` set); otherwise the prompt names the outside path. |
| Egress | [`egress/`](src/egress) | Loopback CONNECT proxy per provider label (log/ask/enforce), `connections.ndjson`, Claude request-body scan ([`bodies.rs`](src/egress/bodies.rs)). |
| Secret scan | [`secret_scan.rs`](src/secret_scan.rs) | High-precision secret patterns for redaction (memory, transcripts, history, hook output). |
| Turn capture | [`turn_capture/`](src/turn_capture) | Host-side, git-free record of everything a chat turn changed: baseline manifest + SHA-256 blob store (`<root>/.gaviero/turns`, blobs ≤ 8 MiB), `begin`/`end` diff, host-write ledger, overlap marking, sensitive auto-revert, byte-exact file/hunk revert, persisted pending reviews, retention (last 5 reviewed turns + pending). Sessions honour it via `AgentOptions::host_capture`. Attributes changes against write claims (`TurnHandle::attribute`). |
| Write claims | [`write_claims/`](src/write_claims) | Machine-local journal of who wrote what, shared by every gaviero process: `$GAVIERO_CLAIMS_DIR`, else `<runtime dir>/gaviero/claims` (Unix, `0700`) / `%LOCALAPPDATA%\gaviero\claims`, never inside a workspace; one `<id>.writer.json` + append-only `<id>.claims.ndjson` per writer (`ChatTurn`, `SwarmAgent`, `SwarmRun`, `Host` = the editor). `JournalSnapshot::classify`: a change is `Foreign` (left out of a turn's review) only when another writer's latest in-window claim matches the file's current hash, this writer made no claim, and the drop is proven — the claimer is the editor, started no later than the window, or its claim's before-hash ≠ after-hash; both claimed → `Shared` (overlap mark); otherwise `Unclaimed` with the active agent writers over the path (`⚠shared`). Swarm runs publish through `SwarmConfig::claims` (`RunClaims`), and the `dsh:`/`agy:` reconcile drops other writers' paths. `turnReview.attribution: false` stops consuming, never publishing. |
| Instance status | [`instance_status/`](src/instance_status) | Every TUI's machine-local beacon for the session host's Overview: `$GAVIERO_STATUS_DIR`, else `<data local dir>/gaviero/status` (persistent, never in a workspace), one `tui-<pid>-<started_ms>.json` (`InstanceStatus`: target = card key, state root, roots, per-conversation `ConvState` + `state_since_ms` / `last_turn_end_ms` from `ConvStateClock`, SWARM run, latest thread). `StatusBeacon` writes from its own thread on change + every 30 s; clean exit stamps `ended_ms`; ended/crashed files go after 7 days. Liveness: ended / crashed (pid gone) / stale (90 s) / live. |
| Overview | [`overview/`](src/overview) | Builds the Overview `Board` (needs-you items + one `ProjectCard` per opened workspace) from beacons, `LiveRun` records (`workspace` key), each project's HISTORY (`HistoryTail`: incremental, 4 MiB first read; `session_thread`/`open_questions` parsed from `turn_end.assistant_excerpt`), SWARM run records, pending reviews and the user's note (`<card dir>/.gaviero/standing.md`, `read_note`/`write_note`). Read-only; `OverviewCache` lives on one thread. Seen marks come from the caller. On demand, `build_recap` ([`recap.rs`](src/overview/recap.rs)) reads the last 8 MiB of one project's HISTORY (topped up from the rotated `.1`) and returns a `Recap` of **segments** — a conversation's turns from a `turn_start.after_reset` (or its first turn read) to its next reset, id `<conv id>/<first turn id>`: `select_segments` keeps the most recently active segment plus up to 4 more, from any conversation, active within `SEGMENT_LOOKBACK_MS` (48 h) before that segment's start, all within 7 days. Per segment: its newest 12 turns (prompt / `session_thread` / files kept and reverted), `decision` flags vs other flags, the newest open questions, and `response_digest` of the newest response (next steps under next/todo/remaining/not-run headings or `Next:` lead-ins, fenced shell lines, blocked/in-progress/not-run lines, closing lines; fences are never prose), plus `follow_up` reasons. Deterministic; no model call. [`summary.rs`](src/overview/summary.rs) writes the same segments in plain language with a model: `plan_summary` compares them with the machine-local cache (`SummaryStore`: `$GAVIERO_OVERVIEW_DIR`, else `<data local dir>/gaviero/overview`, one `summaries-<hash>.json` per card, entries pruned to the covered segments) and returns the `ProjectSummary` to show (`SummaryState::{Ready, Outdated, Pending, Failed, Off}` per segment) plus the `SummaryJob`s due — a segment is summarised once per content key (finished turns + newest finished turn id; running turns wait), a failure waits `RETRY_AFTER_MS` unless forced; `summarize` runs the job's `provider:model` through the swarm backend from the cache folder with only `Read` offered, 240 s timeout; `record_summary` stores the result. The prompt is secret-redacted. Per project: `overview.summary.enabled` (default true) and `overview.summary.model` (default `claude:sonnet`) via `SummaryConfig::for_project`. |
| Repo map | [`repo_map/`](src/repo_map) | Graph + [`topology.rs`](src/repo_map/topology.rs) + symbol enrichment/search. Live per-folder graph: [`repo_map/service.rs`](src/repo_map/service.rs) (`GraphService`, single writer thread). |
| Skills | [`skills/`](src/skills) | Frontmatter, catalog, planner `ResolvedSkill` seam, opt-in constitution emit ([`skills/emit.rs`](src/skills/emit.rs)). `dsh:` also gets the catalog folders natively — the launch patch [`dsh.rs`](src/agent_session/agent_client_protocol/dsh.rs) sets `skill-filesystem.customSkillDirs` to every workspace member's `.gaviero/skills` plus the user-wide `$GAVIERO_ROOT/.gaviero/skills` (`~/.gaviero/skills` only when `GAVIERO_ROOT` is unset), so dsh's `skill` tool lists what `$name` resolves. |
| Scripts | [`scripts.rs`](src/scripts.rs), [`script_profiles.rs`](src/script_profiles.rs) | Named `.gaviero/dsl/<name>/<name>.gaviero` workflows and `.gaviero/dsl/profiles/<name>.gaviero` model profiles (located here, parsed by `gaviero-dsl`; `profiles` is therefore not a valid script name). Scopes and name resolution are shared with skills in [`scoped_folders.rs`](src/scoped_folders.rs); run preparation shared by CLI and TUI is in [`swarm/script_run.rs`](src/swarm/script_run.rs). Run records for the TUI SWARM panel's History and continue (`<folder>/.gaviero/swarm-runs/`, `resume_checkpoint` over the pipeline's `.gaviero/state/<plan-hash>.json`) are in [`swarm/run_history.rs`](src/swarm/run_history.rs). `gaviero-cli` runs publish a live record for the phone in [`swarm/live_run.rs`](src/swarm/live_run.rs) (machine folder `~/.gaviero/remote/cli-runs/`, `GAVIERO_CLI_RUNS_DIR` overrides; keeps 20; a running record not written for 90 s reads `interrupted`). `CliRunStore::list_json` / `detail_json` build the `GET /v1/cli-runs[/<id>]` bodies the TUI serves. |
| History | [`history/`](src/history) | Per-turn NDJSON log (`.gaviero/history/turns.ndjson`): record model, the single `HistoryRecorder` (keys every capture by `turn_id`), tolerant reader shared by the TUI panel and `gaviero-cli --history`, the one token estimator. `turn_start.after_reset` marks a conversation's first turn after `/reset`/`/clear`/`/handoff` (the conv id survives a reset; omitted when false). Write-only from host capture points; nothing under `memory/`, `context_planner/`, `mcp/`, `agent_session/`, `swarm/` imports it. Size-rotated through [`util::ndjson`](src/util/ndjson.rs), shared with the MCP telemetry sink. |
| Session persistence | [`session_state.rs`](src/session_state.rs), [`session_journal.rs`](src/session_journal.rs) | State + conversations save only on a clean quit; the journal appends each prompt at dispatch (fsync) so a crash can't lose it. All saves are tmp-file + rename. |
| Other | `acp`, `context_planner`, `validation_gate`, `git`, `git_conflict`, `terminal`, `util`, `workspace`, … | See `lib.rs`. |

`tree-sitter` types are re-exported here; downstream crates **must not** depend on `tree-sitter` directly.

**DeepSeek path:** `deepseek:<id>` → [`BackendConfig::Deepseek`](src/swarm/backend/mod.rs) → [`DeepseekBackend`](src/swarm/backend/deepseek.rs) → [`tool_agent`](src/agent_session/tool_agent) (in-process fallback). `dsh:<id>` → [`DshBackend`](src/swarm/backend/dsh.rs) → [`AcpClientSession`](src/agent_session/agent_client_protocol) over `dsh --profile acp` (`@deepseek-ai/dsh`; `@deepseek-ai/dsh-acp` is a library). Outside host capture (swarm), writes for `dsh:` go through ACP `fs/write_text_file` when the child asks, otherwise git dirty-set minus gate-written paths (`PathsModified`); in TUI chat both providers simply write and `turn_capture` records the turn. Allowed model ids: `DEEPSEEK_API_MODELS` in [`shared.rs`](src/swarm/backend/shared.rs). Both DeepSeek paths share `DEEPSEEK_CONTEXT_WINDOW` (1M), `deepseek_supports_vision` (the Flash family), and the effort map in [`swarm/backend/deepseek.rs`](src/swarm/backend/deepseek.rs); thinking is always on. `tool_agent` invariants:
- Every assistant message in a request carries `reasoning_content`, `""` when unknown — the API returns 400 on a tools-bearing history without it.
- `max_tokens` is never sent; the thinking default (64K) beats `agent.maxTokens`.
- Pricing is per model and peak-aware ([`config.rs`](src/agent_session/tool_agent/config.rs)), unless `providers.deepseek.pricing` overrides it.
- `mcp.extraServers` are connected lazily on the first turn by the in-process client ([`mcp/client.rs`](src/mcp/client.rs), stdio via `util::spawn` + HTTP via [`mcp/client_http.rs`](src/mcp/client_http.rs) over reqwest 0.12; rmcp's `transport-child-process` and `…-reqwest` features stay off).

**agy path:** `agy:<id>` → [`BackendConfig::Agy`](src/swarm/backend/mod.rs) → [`AgyBackend`](src/swarm/backend/agy.rs) (swarm) or the registry's `NativeResume` arm (chat) → [`AcpClientSession`](src/agent_session/agent_client_protocol) over `agy acp --disable-telemetry` ([`agy.rs`](src/agent_session/agent_client_protocol/agy.rs), `providers.agy.command` / `providers.agy.args`). Verified against agy 1.5.18:
- The system prompt (editor prompt + `GAVIERO.md`, plus an `ask_user_question` steering line when that tool is reachable) rides `_meta.antigravity.systemPrompt.append` on `session/new` and persists across `session/resume`; agy's `AGENTS.md` / `GEMINI.md` discovery cannot be switched off.
- Continuity: the session id round-trips as `ContinuityHandle::AcpSessionId` (`AcpObserver::on_acp_session_started`); the next turn calls `session/resume`, then `session/set_model` + `session/set_mode accept-edits` again (resume resets both). Never `session/load` — it replays the history as updates.
- Effort is part of the model id (`EffortSupport::InModelId`); `thought_level` is never sent. A model `session/set_model` rejects fails the turn. The picker's list comes from an ACP handshake (`discover_agy_model_options`); the catalog is account-specific.
- `run_command` permission requests follow the Bash policy; `mcp_gaviero_*` is auto-allowed. agy edits files itself, so outside host capture its writes come back through the git dirty-set reconcile.

**MCP endpoint:** `<runtime dir>/mcp-<hash>.sock` (Unix; `$XDG_RUNTIME_DIR/gaviero`, else `/run/user/<uid>/gaviero`, else `<tmp>/gaviero-<uid>`, created `0700` and refused when another user owns it — [`transport::unix_socket_dir`](src/mcp/transport.rs)) or `\\.\pipe\gaviero-<hash>` (Windows), described in `.gaviero/mcp-endpoint.json`. The socket never lives inside the workspace: sync clients (Dropbox) cannot sync it and re-index it for as long as it exists; a dead legacy `<root>/.gaviero/mcp.sock` is unlinked when a server takes the root. Subprocess agents reach it via `gaviero-mcp-shim` (optionally `--resolve`). Loopback HTTP: `127.0.0.1:<derived-port>/mcp` with a bearer token in `.gaviero/mcp-http-token`. `deepseek:` does not use the shim; `dsh:` mounts gaviero MCP on `session/new`.

**Memory defaults:** embedder `nomic-embed-text-v1.5` (`memory.embedder.model = "nomic"`); symbol vectors `jina-code`; retrieval RRF (vector 0.7 + FTS 0.3); cascade mode is a kill-switch (`memory.retrieval.mode = "cascade"`).

## Conventions

- Lock discipline: never hold `Mutex` across I/O, parsing, or embedding. The memory writer task is the **single** owner of SQLite writes.
- `AgentBackend` is object-safe; every backend in [`swarm/backend/`](src/swarm/backend) implements it.
- Memory writes require explicit `WriteScope` — never infer. All writes flow through the writer task.
- Scoring ([`memory/scoring.rs`](src/memory/scoring.rs)): 50% similarity + 20% importance + 15% recency + 15% base, scaled by scope/trust. Decay-exempt types: `Decision` / `Convention` / `Invariant` / `Preference` / `Gotcha`.
- Model spec is `provider:model`. `validate_model_spec` ([`swarm/backend/shared.rs`](src/swarm/backend/shared.rs)) rejects bare names. Prefixes: `claude`, `codex`, `cursor`, `ollama`, `local`, `deepseek`, `dsh`, `agy`, `llamacpp` (`SUPPORTED_PROVIDER_PREFIXES`).
- Tree-sitter access goes through `gaviero_core::{Language, Parser, Query, …}` re-exports.

## Rules

- **A wrong model + effort pair never reaches a provider.** [`swarm/backend/effort.rs`](src/swarm/backend/effort.rs) is the only source of what each model accepts. Swarm refuses in `preflight_plan_models` and fan-out (`effort_problem`); TUI chat refuses on `/effort`, moves the level on `/model`, and applies `fit_effort` at dispatch.
- **Every new edit path in a session must emit `on_files_written` (chat) or `UnifiedStreamEvent::FilesWritten` (swarm)** — a write without a claim stays in concurrent reviews as unclaimed.
- **Turn capture owns TUI chat review.** A session must not revert or re-propose anything when `AgentOptions::host_capture` is set — the host diffs the tree after the session is gone. A new session type that keeps its own snapshot must gate it on that flag.
- **Every write goes through the writer task or the Write Gate.** No MCP tool may touch a store directly. The read-only surface is the default posture, not a hard rule — `memory_flag` is the one write-adjacent tool, and it signals through [`mcp/signal.rs`](src/mcp/signal.rs) into the writer task. Each added tool costs ~150–250 prompt tokens on every subprocess turn; make it earn that.
- **No UI deps.** Compiles without `ratatui` / `crossterm`. `vt100`/`portable-pty` are allowed (embedded terminal lives here).
- **No DSL deps.** Must not depend on `gaviero-dsl`.
- **History rows are immutable** except via the C2.4 redaction path (`forget_history` requires explicit literal-string confirm + reason).
- **Decay-exempt types** must not be aged out by sleeptime.

## Dependencies

- `tree-sitter 0.25` + 17 grammars (incl. `tree-sitter-gaviero`, `tree-sitter-powershell`).
- `git2 0.19` — worktrees, branches, diff.
- `rusqlite 0.32` (bundled) + `sqlite-vec 0.1.8` — memory store.
- `ort 2.0.0-rc.15` + `tokenizers 0.21` + `ndarray 0.17` — ONNX inference. Every `Session` is built from the one process-wide environment, `memory::onnx_embedder::ort_environment()` (ort allows only one per process). Earlier rcs break on Rust ≥ 1.100's `build/<pkg>/<hash>/out` build-dir layout (the Windows `copy-dylibs` panic). `tokenizers` without default `esaxx_fast` (CRT `/MT` vs ort `/MD` on windows-msvc — see [Cargo.toml](Cargo.toml)).
- `rustdoc-types 0.57` + `syn 2` — rustdoc-JSON symbol enrichment.
- `petgraph 0.8` — swarm DAG.
- `portable-pty 0.9` + `vt100 0.16` — terminal emulation.
- `rmcp 1.5` + `schemars 1.2` + `axum 0.8` — in-process MCP server (stdio + streamable HTTP).
- `zstd 0.13` + `bincode 1.3` — History compression.
- `windows-sys 0.59` (Windows only) — kill-on-close Job Objects ([`util::spawn`](src/util/spawn.rs)).
- `ignore 0.4` — turn capture's `.gitignore` / `files.exclude` walk with `require_git(false)` (no repository needed); `include_ignored` folders are walked with ignore files off.
- `reqwest`, `async-trait`, `futures`, `tokio-stream`, `tokio-util`, `chrono`, `regex`, `walkdir`, `toml`, `tempfile`, `ropey`, `similar`, …
- Dev: `wiremock 0.6`, `insta 1` ([tests/snapshots/](tests/snapshots)).

## See Also

- [ARCHITECTURE.md](ARCHITECTURE.md) — module map, swarm/memory pipelines, MCP topology, write-gate flow.
- [README.md](README.md) — public-API reference.
- [../../ARCHITECTURE.md](../../ARCHITECTURE.md) — workspace-wide design.
- [../../CLAUDE.md](../../CLAUDE.md) — workspace rules; **`plans/` + `research/` are history, not spec** (a newer prompt may contradict them and wins).
