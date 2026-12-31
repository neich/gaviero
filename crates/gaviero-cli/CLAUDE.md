# gaviero-cli

Headless CLI runner. Thin wrapper around `gaviero-core` + `gaviero-dsl` with stderr observers for agent / swarm / write-gate events.

Binary: `gaviero-cli` ([src/main.rs](src/main.rs) ~5.8 KLOC, plus [src/state.rs](src/state.rs) for workspace discovery / isolated state).

## Build & Test

```bash
cargo test -p gaviero-cli
cargo clippy -p gaviero-cli
```

Integration tests: [`tests/remember_cli.rs`](tests/remember_cli.rs), [`tests/history_cli.rs`](tests/history_cli.rs), [`tests/state_modes_cli.rs`](tests/state_modes_cli.rs) (shared / isolated runs against a fake Ollama, null embedder). Live eval example: [`examples/anchor_ab_live.rs`](examples/anchor_ab_live.rs).

## Architecture

[`src/main.rs`](src/main.rs) owns the `Cli` clap struct, mode dispatch, and two observers (`CliAcpObserver`, `CliSwarmObserver` — stderr only). [`src/state.rs`](src/state.rs) decides where a run's gaviero state lives (`RunState`, see Conventions).

**`Cli` is the authoritative flag list.** Read the struct before documenting or inventing flags. There is **no** `--no-memory` flag.

Mode families (flags on `Cli`):

| Family | Entry flags |
|---|---|
| Swarm / script | `--task`, `--work-units`, `--script`, `--plan`, `--coordinated`, `--resume`, `--isolated` |
| Graph | `--graph` (+ `--enrich` / `--enrich-no-embed`) |
| Git hygiene | `--cleanup-branches` (+ `--force`) |
| Memory admin | `--remember`, `--sleep`, `--manifest-*`, `--deletions-*` / `--restore-*`, `--forget-*` |
| MCP | `--mcp-stats` (+ `--mcp-stats-path`); `--mcp-reach-probe` (+ `--reach-providers`, `--reach-depth`, `--reach-transport`, `--reach-json`); `--mcp-register-user` / `--mcp-unregister-user`; runtime: `--no-mcp`, `--mcp-url`, `--mcp-stdio`, `--mcp-codex-trust`, `--skip-mcp-preflight` |
| History | `--history` (+ `--history-last`, `--history-conv`, `--history-turn`, `--history-json`, `--history-stats`, `--history-path`) — reads the TUI's per-turn log via `gaviero_core::history::reader` |
| Eval | `--eval-fixture` alone: chat-path eval on temp stores (`memory::eval_harness`, no workspace); `+ --eval-budget-sweep` / `--eval-anchor-ab`, `--eval-bootstrap-from-manifests`: workspace admin |
| Agent hooks (internal) | `--hook <claude:post-tool-use \| cursor:before-read-file \| cursor:before-shell-execution \| agy:pre-tool-use>` — stdin JSON → decision JSON on stdout, dispatched before tracing/workspace setup ([`agent_guard::hook`](../gaviero-core/src/agent_guard/hook.rs)) |
| Write tracer (internal) | `--write-tracer` (hidden, Linux x86_64) — the helper that notes the file writes of one agent's processes; gaviero starts it, with its configuration on stdin, and it stays until the last of them is gone ([`write_trace`](../gaviero-core/src/write_trace/mod.rs)). Dispatched right after `--hook`: no logging, no workspace setup |

Full user-facing flag tables: [README.md](README.md). Do not duplicate every field here.

## Conventions

- **stdout = results, stderr = telemetry.** Observers always log to stderr.
- **Every `execute` run is published for the phone app.** `start_live_run` creates a core [`live_run`](../gaviero-core/src/swarm/live_run.rs) record under `~/.gaviero/remote/cli-runs/<id>/`, and both observers feed it (`LiveRunHandle`, flushed at most once a second, heartbeat every 30 s, finished on `execute`'s result). `--coordinated` planning is not published. `GAVIERO_CLI_RUNS_DIR` moves the folder; integration tests must set it so they never write into the user's list. The record carries the harness stamp (`harness`: this build's `GAVIERO_BUILD` and the prompt digests, core [`harness.rs`](../gaviero-core/src/harness.rs)) and each agent's `model_resolved`; the phone bodies leave both out. The record also keeps `root` (the canonical run root) and `workspace` (what `state::discover` finds: the `.gaviero-workspace` file, else the marker folder) for the session host's Overview; both stay machine-local — `list_json`/`detail_json` never send them to the phone. Runs also publish write claims (`SwarmConfig::claims`, label `gaviero-cli '<run_display_name>'`) to the machine journal; integration tests set `GAVIERO_CLAIMS_DIR` beside `GAVIERO_CLI_RUNS_DIR` for the same reason.
- **Model spec:** `provider:model` required. Accepted prefixes include `claude:`, `codex:`, `cursor:`, `ollama:`, `local:`, `deepseek:`, `dsh:`, `agy:`, `llamacpp:` ([`validate_model_spec`](../gaviero-core/src/swarm/backend/shared.rs)). Default: workspace `agent.model`, then `claude:sonnet`.
- **`--repo` vs `--workspace`:** `execution repo` vs `execution document` ([`workflow_execution_mode`](../gaviero-dsl/src/lib.rs)). Conflicts with each other; `--workspace` defaults to the plan file's directory when `--var PLAN_FILE=...` is set.
- **DSL precedence.** Models: `--profile` (else the profile named `default`) says what each tier means; an agent's tier is `--tier AGENT=TIER` > the workflow's `tiers { }` > its own `tier`; `--tier-client TIER=CLIENT` points a tier at another client of the same profile and `--tier-effort TIER=EFFORT` changes its effort, for one run (merged per tier by `gaviero_dsl::TierOverride::from_pairs`). Vars: agent-level > `--var` > script-level. Params: `--param` (see [`workflow_params`](../gaviero-dsl/src/workflow_params.rs)).
- **State follows the TUI.** [`state::discover`](src/state.rs) walks the run root and its parents for `.gaviero/settings.json` or `.gaviero/memory.db` (never `$HOME`) and honours a `*.gaviero-workspace` listing that folder. Runs share that workspace's memory (`MemoryStores::open` at its state root, configured embedder, repo scope = the member folder containing the run root). `--isolated`, or no workspace found, means throwaway memory/graph/telemetry in a temp dir; settings are still read, skills are off, and synthesized agent configs are restored at exit. Admin commands require a discovered workspace; `--history` / `--mcp-stats` fall back to the run root.
- **Never build a code graph for one root into another root's DB.** A build deletes every file it did not scan. A run from a workspace folder uses the graph the TUI keeps for that folder; subfolder runs use `<state_root>/.gaviero/graphs/<hash>/` (`RunState::graph_db`).
- **Memory ops open the same `MemoryServices`** as the TUI; never bypass the writer task.
- **Exit codes:** `0` success; non-zero on compile/validation/runtime error, and on a run whose `SwarmResult::incomplete` is not empty (a loop that ended without passing, a spent budget); structured failures print `MietteReport` to stderr. On Unix a Ctrl+C (`130`), `SIGTERM` (`143`) and a closed terminal (`129`; ignored under `nohup`) end the run and the commands of in-process agents: core `util::spawn::install_cli_interrupt_handler`.

## Rules

- **Never add a flag without adding the field on `Cli` first.** Docs trail the struct.
- **Never write directly to a file.** Synthetic-task mode still goes through the Write Gate (`AutoAccept` when `--auto-accept`).
- **Models come from tiers only.** There is no `--tiers-file` and no model-valued `--param`; do not add one. `--tier-client` names a client the profile declares, never a model string. `--param` values are list items (`id=tier`).
- **Always validate the model spec via core** — do not re-parse prefixes in CLI code.
- **Never document `--no-memory`.** It does not exist on `Cli`.

## Dependencies

- `gaviero-core`, `gaviero-dsl` — pipeline + DSL compilation.
- `clap 4` (derive) — flag parsing.
- `miette` — diagnostics from `gaviero-dsl`.
- `tokio`, `tracing`, `tracing-subscriber`, `serde_json`, `anyhow`, `dirs`.
- `tempfile 3` — isolated-run scratch state.

## See Also

- [README.md](README.md) — examples and complete flag reference.
- [ARCHITECTURE.md](ARCHITECTURE.md) — coordinated mode, memory integration, exit codes, observer wiring.
- [`../gaviero-dsl/CLAUDE.md`](../gaviero-dsl/CLAUDE.md) — script semantics, var/tier/param precedence.
- [../../CLAUDE.md](../../CLAUDE.md) — workspace rules; **`plans/` + `research/` are history, not spec** (a newer prompt may contradict them and wins).
