# gaviero-cli

## Overview

Headless CLI runner for AI agent tasks. Execute single tasks, run DSL workflows, or generate coordinated plans from the command line or CI pipelines. All logic delegates to `gaviero-core` + `gaviero-dsl`. Results go to stdout; progress and observer telemetry go to stderr.

Four ways to define work:

1. **Single task** — description with auto-generated full-repo scope
2. **Workflow script** — compiled `.gaviero` DSL file
3. **Work units JSON** — explicit structured task definitions
4. **Coordinated planning** — auto-decompose into a reviewable `.gaviero` plan

## Installation

```bash
cargo build  -p gaviero-cli
cargo test   -p gaviero-cli
cargo clippy -p gaviero-cli
```

Binary name: `gaviero-cli`.

## Usage

```bash
# Single task
gaviero-cli --repo ~/my-project --task "Fix compilation errors" --auto-accept

# DSL workflow
gaviero-cli --script workflows/review_and_fix.gaviero --var PLANS=output

# Coordinated planning
gaviero-cli --coordinated --task "Refactor auth module" --output tmp/plan.gaviero
gaviero-cli --script tmp/plan.gaviero

# Work units
gaviero-cli --work-units '[{"id":"design","description":"Plan","scope":{"owned_paths":["src/"]}}]'
```

**Model precedence:** `--model` → workspace `agent.model` → `claude:sonnet`. Every spec requires `provider:model` — bare names are rejected.

| Provider | Examples |
|---|---|
| Claude | `claude:fable`, `claude:sonnet`, `claude:opus`, `claude:claude-fable-5-2`, `claude:claude-opus-5-6`, `claude:claude-sonnet-5-6`, `claude:claude-opus-5-5` |
| Codex | `codex:gpt-6.1-sol`, `codex:gpt-6-astra`, `codex:gpt-6-sol`, `codex:gpt-6-luna`, `codex:gpt-5.6-sol`, `codex:gpt-6.1-terra`, `codex:gpt-5.6-terra`, `codex:gpt-5.6-luna`, `codex:gpt-5.5` |
| Cursor | `cursor:composer-2.5`, `cursor:grok-4.7-high` (ids embed effort — see `agent --list-models`) |
| Ollama / local | `ollama:qwen2.5-coder:7b`, `local:qwen2.5-coder:14b` |
| DeepSeek | `deepseek:deepseek-flash`, `deepseek:deepseek-v4-pro` (legacy: `deepseek:deepseek-v4-flash`) |
| DeepSeek (ACP) | `dsh:deepseek-flash`, `dsh:deepseek-v4-pro` (legacy: `dsh:deepseek-v4-flash`) |
| Antigravity (ACP) | `agy:gemini-4-neon-high`, `agy:gemini-3.8-flash-low`, … (effort is part of the id) |

## Examples

```bash
# Simple task with auto-accept
gaviero-cli --repo ~/my-project \
  --task "Add error handling to API routes" --auto-accept

# Multi-agent workflow, test-first
gaviero-cli --script workflows/feature.gaviero --test-first --max-retries 3

# Pick the model's reasoning effort
gaviero-cli --task "Untangle the retry logic" --model claude:opus --effort xhigh

# Local Ollama
gaviero-cli --task "Update docstrings" \
  --model ollama:qwen2.5-coder:7b --ollama-base-url http://localhost:11434

# Document workflow with remote MCP (plan-anchored: workspace = the plan's folder)
gaviero-cli --script examples/scientific_research.gaviero \
  --workflow scientific-research-consensus \
  --prompt "Sparse attention study" \
  --var PLAN_FILE=/path/to/draft-research-plan.md \
  --mcp-url consensus=https://YOUR-MCP-ENDPOINT \
  --mcp-codex-trust granted

# Store a memory
gaviero-cli --remember "Auth uses bcrypt" --remember-scope repo

# Capture JSON results
gaviero-cli --task "Refactor schema" --attempts 3 --max-parallel 2 --format json > results.json 2> progress.log
```

## Workspace state

A run shares memory with the TUI by default. The CLI searches the run root (`--repo`, `--workspace`, or the `PLAN_FILE` folder) and its parent folders for the workspace `gaviero` would open there:

- A folder counts once it has `.gaviero/settings.json` or `.gaviero/memory.db`. A bare `.gaviero/` holding only worktrees, run state or spilled prompts does not. The home directory is skipped (`~/.gaviero/` holds user settings).
- A `*.gaviero-workspace` file in that folder, or in a parent folder that lists it, selects multi-folder mode, as `gaviero --workspace` does.
- Found: the run opens that workspace's memory (global, workspace and per-folder DBs, configured `memory.embedder.model`). It writes findings and consolidation into the repo scope of the workspace folder containing the run root. A run root below the workspace root gets its own MCP server and a code graph under `<workspace>/.gaviero/graphs/`. At the workspace root, a live TUI server is reused.

`--isolated` runs against throwaway state instead. A run also falls back to isolated mode when the search finds nothing.

| Isolated run | |
|---|---|
| Memory, code graph, MCP telemetry | temp directory, removed at exit |
| Settings (`.gaviero/settings.json`, `~/.gaviero/settings.json`) | still read |
| Skills catalog / `skills.emit` | not read / off |
| Agent MCP configs at the run root | written for the run, restored at exit |
| Run files (`.gaviero/worktrees`, `state`, `tmp`, `injected`) | under the run root, as usual |

An isolated run refuses a folder another gaviero process serves: rewriting its agent configs would strand that process's agents. Close it, drop `--isolated`, or pass `--no-mcp`. Memory and admin commands (`--remember`, `--forget-*`, `--sleep`, `--consolidate-*`, `--graph`, `--eval-budget-sweep` / `--eval-anchor-ab` / `--eval-bootstrap-from-manifests`, `--manifest-*`, `--mcp-reach-probe`, …) always use the discovered workspace and fail when there is none. A bare `--eval-fixture` runs on temp stores and needs none. `--history` and `--mcp-stats` only read, so they fall back to the run root instead.

## Configuration

Reads the same `.gaviero/settings.json` cascade as the editor (see [gaviero-tui](../gaviero-tui/README.md#configuration)), from the discovered workspace.

**gaviero's own MCP server** is on and pre-approved for every provider by default — no `agent.approvedTools` or `codexTrust` entry is needed (Claude `--allowedTools mcp__gaviero`, Codex `default_tools_approval_mode = "approve"`, Cursor `Mcp(gaviero:*)`). Turn it off with:

```json
{ "mcp.gavieroServer.enabled": false }
```

Per-tool limits still go through `mcp.permissions` (e.g. `"deny": ["gaviero:memory_flag"]`).

**Only settings.json activates MCP servers.** Agents see gaviero's own server, context7 (`mcp.context7.enabled`, off by default) and `mcp.extraServers` — plus, for one run, `--mcp-url` / `--mcp-stdio` — and nothing else. The server lists in `.mcp.json` and `.cursor/mcp.json` are rewritten from settings (hand-added entries are dropped, other keys kept), and emptied under `--no-mcp`. Servers the vendors would load on their own stay off: Claude runs with `--strict-mcp-config` (no `~/.claude.json`, plugin or claude.ai connector servers), Codex gets `mcp_servers.<name>.enabled=false` for each server in `~/.codex/config.toml` and `features.apps=false`, and Cursor's `~/.cursor/mcp.json` servers are denied (`Mcp(<name>:*)`) in `.cursor/cli.json`.

**MCP extra servers** — merged into every agent worktree (`--mcp-url` overrides same-named entries). Codex receives them (and context7) only with `codexTrust` granted:

```json
{
  "mcp.extraServers": [
    { "name": "consensus", "url": "https://YOUR-MCP-ENDPOINT" }
  ],
  "mcp.gavieroServer.codexTrust": "granted"
}
```

**MCP permissions** — allow/deny list of `server:tool` glob patterns (deny wins):

```json
{
  "mcp.permissions": {
    "allow": ["gaviero:*", "context7:*"],
    "deny":  ["*:delete_*"]
  }
}
```

## API

No public library API. The `Cli` struct in `src/main.rs` is authoritative; this reference trails it.

### Core execution

| Flag | Argument | Purpose |
|---|---|---|
| `--repo` | `<path>` | Git repository root for `execution repo` workflows (default: `.`) |
| `--workspace` | `<path>` | Data directory for `execution document` workflows |
| `--task` | `<text>` | Single-task mode — auto-scoped, full repo |
| `--work-units` | `<json>` | Explicit `WorkUnit` array |
| `--script` | `<path>` | `.gaviero` DSL workflow file |
| `--workflow` | `<name>` | Pick a workflow when the script defines several (requires `--script`) |
| `--prompt` | `<text>` | Inline text replacing every `{{PROMPT}}` (requires `--script`) |
| `--prompt-file` | `<path>` | File contents replacing every `{{PROMPT}}` (requires `--script`) |
| `--var` | `KEY=VALUE` | Override a `vars {}` entry (repeatable, requires `--script`) |
| `--param` | `NAME=VALUE` | Supply a workflow list `param`: `id=tier,…`, ids, or a list literal (repeatable, requires `--script`) |
| `--profile` | `<name|path>` | Model profile from `.gaviero/dsl/profiles/` or a file path (`client` + `tier` only; requires `--script`); default: the profile named `default` |
| `--tier` | `AGENT=TIER` | Run one agent on another tier; beats the workflow's `tiers { }` entry (repeatable; requires `--script`) |
| `--tier-client` | `TIER=CLIENT` | For this run, point a tier at another client of the selected profile; a tier the profile lacks is added (repeatable; requires `--script`) |
| `--tier-effort` | `TIER=EFFORT` | For this run, run a tier at another effort (on its client, or the `--tier-client` one); other tiers sharing that client keep theirs (repeatable; requires `--script`) |
| `--coordinated` | — | Emit a reviewable plan and exit (requires `--task`) |
| `--output` | `<path>` | Save the generated plan (`--coordinated` only) |

### Model selection

| Flag | Argument | Purpose |
|---|---|---|
| `--model` | `<spec>` | Execution model (default: workspace `agent.model`, then `claude:sonnet`) |
| `--effort` | `<effort>` | Reasoning effort for the `--task` agent (`low`, `medium`, `high`, `xhigh`, `max`, … or `auto` / `off`). The model must offer it — a wrong pair is refused before the agent starts; `cursor:` / `agy:` set effort in the model id instead. Requires `--task`; not with `--coordinated` (scripts use `--tier-effort`) |
| `--coordinator-model` | `<spec>` | Planner model for `--coordinated` |
| `--ollama-base-url` | `<url>` | Ollama server URL |

### Execution control

| Flag | Argument | Purpose |
|---|---|---|
| `--auto-accept` | — | Skip interactive review; apply through Write Gate in `AutoAccept` mode |
| `--max-parallel` | `<n>` | Parallel-agent cap (default `1`) |
| `--max-retries` | `<n>` | Inner validation-feedback retries (default `5`) |
| `--attempts` | `<n>` | Do each agent's task `<n>` times (at most 5), each time in its own git worktree, and keep the best result (default `1`). The same as [`strategy best_of_N`](../gaviero-dsl/README.md#several-attempts-one-kept-strategy-best_of_n) in a script; it needs a git repository with a commit and `--max-parallel` of at least 2 |
| `--test-first` | — | Generate failing tests before the edit loop (TDD) |
| `--no-iterate` | — | Single pass only (overrides `--max-retries`) |
| `--resume` | — | Resume from `.gaviero/state/<plan-hash>.json`. The checkpoint is found by the agents' names and descriptions, so it still applies after you edit a prompt or a model: finished agents keep their results, and a warning names the ones whose prompt, model, effort or tier changed since they ran |
| `--wait-on-limit` | — | When a provider usage/rate limit stops agents, send each limited model a one-line test prompt every `--limit-check-minutes` and resume from the checkpoint once none still reports a limit (no cap; Ctrl+C stops) |
| `--limit-check-minutes` | `<n>` | Minutes between those limit checks (default `15`, minimum `1`) |
| `--fresh` | — | Ignore artefacts in a `loop` block's `OUT_DIR`; restart every loop at its script `iter_start` |
| `--isolated` | — | Throwaway memory/graph/telemetry instead of the discovered workspace (see [Workspace state](#workspace-state)) |
| `--run-timeout` | `<secs>` | Wall-clock cap on the whole run (default `0` = no cap) |

### Bounding a run

A run is already finite without `--run-timeout`: every agent dispatch is bounded
by the DSL's `agent { timeout <secs> }` (default 3600), so the worst case for a
loop workflow is `(1 + max_iterations) × (agents × timeout + judge_timeout)`.
That bound is what stops a wedged provider subprocess from hanging the workflow —
provider sessions only give up when their process *exits*, not when it goes quiet.

`--run-timeout` is the outer cap for cost and latency. It is checked between
agents, so the run stops cleanly and keeps every artefact written so far;
re-running the same command resumes from them.

### When a run counts as failed

`gaviero-cli` exits with an error when an agent, a merge or the workflow's
`verify` block failed, and also when every agent finished but the goal was not
reached: a loop ended without passing (unless its script says `on_exhausted
accept`), or a budget or `--run-timeout` stopped the run. Those two print an
`INCOMPLETE: …` line that names the loop or the budget (`incomplete` in
`--format json`). Files written so far stay, and the steps after a loop still run.

### Resuming a consensus loop

A `loop { }` block writes one versioned artefact set per reviewer per
iteration under `OUT_DIR` (`<id>-refine-plan-v3.md`, `<id>-conclusion-v3.md`,
…). Re-running the same command against that `OUT_DIR` **continues the panel
instead of overwriting it** — no flag required:

```bash
# First run: rounds v1..v3, then interrupted
gaviero-cli --script crates/gaviero-dsl/examples/plan_refinement.gaviero \
  --workflow feature-plan-refinement \
  --prompt-file brief.md --var OUT_DIR=plans/my-feature \
  --param roster=claude=top-claude,codex=high-codex

# Same command again: detects v3, resumes at v4 reading the v3 plans
```

The runtime picks the newest iteration for which **every** reviewer produced
its full artefact set, and starts at the next one. A round only some
reviewers finished — or one with an empty file — is reported and re-run from
scratch, so no agent reads peer input its peers never saw. Baseline
(`<id>-init`) agents are skipped when the artefacts already cover them.
`--verbose` is not needed; the `[resume]` lines list every file reused and
discarded.

Two things to know:

- `max_iterations` is a budget for *this* run, counted from the resumed
  start — resuming at v4 with `max_iterations 5` runs v4–v8.
- The `stability` PASS streak is not carried across runs; it restarts at
  zero and the judge re-evaluates as usual.

Use a new `OUT_DIR` (or `--fresh`) when the problem statement or roster
changed — the existing artefacts answer a different question. This is
independent of `--resume`, which restores the node-level checkpoint.

### Output

| Flag | Argument | Purpose |
|---|---|---|
| `--format` | `text\|json` | Output format on stdout |
| `--verbose` / `-v` | — | INFO logging to stderr; `-vv` for DEBUG |
| `--trace` | `<file>` | Write DEBUG-level JSON trace log |

### Memory

| Flag | Argument | Purpose |
|---|---|---|
| `--namespace` | `<ns>` | Memory write namespace |
| `--read-ns` | `<ns>` | Additional read namespaces (repeatable) |
| `--remember` | `<text>` | Store a memory and exit |
| `--remember-scope` | `<scope>` | Scope for `--remember`: `repo\|workspace\|global` (`run` / `module` need the TUI); `repo` = the workspace folder containing the run root |

### Repo-map

| Flag | Argument | Purpose |
|---|---|---|
| `--graph` | — | Build/update code knowledge graph and exit |
| `--enrich` | — | With `--graph`, run rustdoc JSON symbol enrichment |
| `--enrich-no-embed` | — | With `--graph --enrich`, skip embedding vectors |
| `--exclude` | `<pattern>` | Exclude folders from repo-map scanning (repeatable) |

### MCP (swarm / `--script` runs)

| Flag | Argument | Purpose |
|---|---|---|
| `--no-mcp` | — | Skip MCP config synthesis and in-process Gaviero MCP server |
| `--mcp-url` | `name=url` | Extra remote MCP server (repeatable) |
| `--mcp-stdio` | `name=cmd,args…` | Extra stdio MCP server (repeatable) |
| `--mcp-codex-trust` | `granted\|denied\|unknown` | Codex trust for synthesized config |
| `--skip-mcp-preflight` | — | Skip shim/URL validation before agents run |
| `--mcp-stats` | — | Print per-tool MCP telemetry and exit: calls, latency p50/p95, error and empty rates, and estimated output tokens (p50/p95 of successful payloads, compact JSON bytes ÷ 4) |
| `--mcp-stats-path` | `<path>` | Override NDJSON path for `--mcp-stats` |
| `--mcp-reach-probe` | — | Probe vendor CLIs for nested MCP reach and write `.gaviero/mcp_reach.json` |
| `--reach-providers` | `claude,codex,…` | Providers to probe (default: claude,codex,cursor,dsh,agy) |
| `--reach-depth` | `<n>` | Nesting depth to verify (default 1) |
| `--reach-transport` | `stdio\|http\|both` | Transport(s) to probe; `http` needs the loopback listener up, `both` keeps the better verdict per provider (tie → http) |
| `--reach-json` | — | Print the reach record as JSON instead of the table |

### History (per-turn log written by the TUI)

Reads `.gaviero/history/turns.ndjson` of the discovered workspace (else the run root) and its rotated `.1` generation through the same parser as the TUI HISTORY panel, prints, and exits. Token numbers prefixed `~` are estimates (words×1.3 for text, chars÷4 for JSON); `exact` numbers are provider-reported usage.

| Flag | Argument | Purpose |
|---|---|---|
| `--history` | — | Summarize the newest turns: prompt, the skills in it, tool calls, MCP calls, memory call, token totals |
| `--history-last` | `<n>` | Newest N turns (default 20) |
| `--history-conv` | `<conv_id>` | Only turns of one conversation |
| `--history-turn` | `<turn_id>` | Dump every record of one turn (fails if the turn is absent) |
| `--history-json` | — | Raw NDJSON of the selected records |
| `--history-stats` | — | Per-provider aggregates: turns, tools, MCP, memory, ~estimated vs exact tokens. Then one row per gaviero version (build, editor prompt, `GAVIERO.md`) and model: files kept, reverted and partly reverted in the turn reviews (the last decision counts, so an undo is a revert), and failed tool calls of those whose result was recorded. Turns from before these stamps share one row. The comparison is observational: tasks and days differ between rows |
| `--history-path` | `<path>` | Override the log path |
| `--mcp-register-user` | `[claude,codex]` | Register gaviero MCP in the user-scope vendor config |
| `--mcp-unregister-user` | `[claude,codex]` | Remove that user-scope registration |

### Branch cleanup

| Flag | Argument | Purpose |
|---|---|---|
| `--cleanup-branches` | — | Preview stale `gaviero/*` branches (dry-run) and exit |
| `--force` | — | With `--cleanup-branches`, delete matched branches |

### Memory admin

| Flag | Argument | Purpose |
|---|---|---|
| `--manifest-last` | `<n>` | Print N most recent retrieval manifests and exit |
| `--manifest-turn` | `<id>` | Print manifest for a specific turn id |
| `--deletions-last` | `<n>` | List the N most recent soft-deletions of every memory store, ids as `<store>/<id>` |
| `--restore-id` | `<store>/<id>` | Restore a soft-deleted memory by audit id (a bare id works when only one store has it) |
| `--consolidate-history` | `[n]` | List recent consolidator batches (default 10) and exit |
| `--consolidate-rollback` | `<batch_id>` | Undo one consolidator batch through the writer |
| `--restore-since` | `<when>` | Restore deletions newer than duration (`7 days`), in every store |
| `--forget-query` | `<text>` | Bulk-forget by fuzzy content match (every `--forget-*` covers every store) |
| `--forget-scope` | `<path>` | Bulk-forget at a canonical scope path |
| `--forget-type` | `<type>` | Bulk-forget by memory type |
| `--forget-source` | `<source>` | Bulk-forget by write source |
| `--forget-dry-run` / `--forget-yes` | — | Preview or confirm `--forget-*` |
| `--forget-reason` | `<text>` | Reason on `--forget-*` audit rows |
| `--forget-history-id` | `<id>` | Redact a history row (needs `--redact-confirm REDACT`) |
| `--redact-confirm` | `REDACT` | Confirmation for `--forget-history-id` |
| `--redact-reason` | `<text>` | Required reason for `--forget-history-id` |
| `--accept-c1-migration` | — | Accept C1 typed-stores schema migration |

### Sleeptime, eval

| Flag | Argument | Purpose |
|---|---|---|
| `--sleep` / `--sleep-dry-run` | — | Run or simulate the memory clean-up: of two near-identical memories the user's own, else the newer one, stays (`--restore-id` undoes a removal). The dry run lists each pair. A live run also deletes injection manifests older than 90 days |
| `--eval-fixture` | `<path>` | Run the chat retrieval path (built-in settings, reranker included) on temp stores seeded from the fixture: one memory per gold `File` path, read under `--repo`, plus its `{"seed": …}` lines. Needs no workspace, touches no real memory DB. Prints nDCG@5 / P@5 / forbid hit rate |
| `--eval-tolerance` | `<f>` | nDCG@5 / P@5 regression tolerance (default `0.02`) |
| `--eval-report-out` | `<path>` | Write report (default `<fixture>.last.json`) |
| `--eval-update-baseline` | — | Lock `<fixture>.baseline.json` to this run |
| `--eval-allow-missing-baseline` | — | No baseline is not an error |
| `--eval-bootstrap-from-manifests` | `<n>` | Write a fixture from the workspace's N latest injection manifests |
| `--eval-budget-sweep` | — | Sweep `maxItems` × `graphBudgetTokens` (workspace) |
| `--eval-anchor-ab` | — | Thin-anchor vs full-push A/B (workspace) |

**Output:** stdout = results; stderr = progress/logs. Exit `0` on success.

## See Also

- [Root README](../../README.md) — feature overview
- [gaviero-core](../gaviero-core/README.md) — execution engine
- [gaviero-dsl](../gaviero-dsl/README.md) — workflow language

## License

Apache-2.0 — see the workspace [LICENSE](../../LICENSE).
