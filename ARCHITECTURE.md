# Gaviero — Architecture

Terminal editor + headless CLI for AI agent orchestration. Rust 2024.

**Binaries:** `gaviero` (TUI), `gaviero-cli` (headless), `gaviero-mcp-shim` (stdio↔endpoint bridge)
**Build:** `cargo build` — see [CLAUDE.md](CLAUDE.md).
**Per-crate depth:** each `crates/<crate>/ARCHITECTURE.md`.

---

## Topology

```
                ┌──────────────────────────────┐
                │          Workspace           │
                └──────────────┬───────────────┘
                               │
   ┌───────┬─────────┬─────────┼─────────┬─────────────┐
   ▼       ▼         ▼         ▼         ▼             ▼
┌──────┐ ┌────┐ ┌────────┐ ┌──────┐ ┌──────────┐ ┌──────────────┐
│ core │ │tui │ │  cli   │ │ dsl  │ │ mcp-shim │ │ tree-sitter- │
│ lib  │ │bin │ │  bin   │ │ lib  │ │   bin    │ │   gaviero    │
└──┬───┘ └─┬──┘ └───┬────┘ └──┬───┘ └────┬─────┘ └──────┬───────┘
   │       │        │         │          │              │
   │       └───┬────┴─────────┘          │              │
   │           │ tui+cli → core+dsl      │              │
   │           │ dsl → core              │              │
   │           │ shim: standalone        │              │
   │           ▼                         │              │
   │    McpEndpoint ◄────────────────────┘              │
   │    $XDG_RUNTIME_DIR/gaviero/mcp-<hash>.sock |       │
   │    \\.\pipe\gaviero-<hash>                         │
   └─── re-exports tree-sitter ─────────────────────────┘
```

| Crate | Type | Role | Detail |
|---|---|---|---|
| [`gaviero-core`](crates/gaviero-core/) | lib (**27** pub mods) | Swarm, memory, MCP (stdio + loopback HTTP), ACP/agent-session (`deepseek:` tool_agent, `dsh:` / `agy:` ACP), write gate, repo-map, skills | [ARCHITECTURE](crates/gaviero-core/ARCHITECTURE.md) |
| [`gaviero-tui`](crates/gaviero-tui/) | bin `gaviero` | Ratatui UI, observers, slash commands | [ARCHITECTURE](crates/gaviero-tui/ARCHITECTURE.md) |
| [`gaviero-cli`](crates/gaviero-cli/) | bin `gaviero-cli` | Clap runner (~4000-line `main.rs`), eval/memory admin | [ARCHITECTURE](crates/gaviero-cli/ARCHITECTURE.md) |
| [`gaviero-dsl`](crates/gaviero-dsl/) | lib (**9** pub mods) | `.gaviero` compiler → `CompiledPlan` | [ARCHITECTURE](crates/gaviero-dsl/ARCHITECTURE.md) |
| [`gaviero-remote`](crates/gaviero-remote/) | lib | WSS sidecar + wire protocol (`gaviero.v1`); in-process rustls, loopback-only bind reached through gaviero-relay | [PROTOCOL](crates/gaviero-remote/PROTOCOL.md) |
| [`gaviero-relay`](crates/gaviero-relay/) | bin `gaviero-relay` (VPS only, never installed with gaviero) | SNI-routed rendezvous relay for Gaviero Remote + phone notification stream; depends only on `gaviero-remote`'s plain wire types (`relay_proto`) | [PROTOCOL](crates/gaviero-relay/PROTOCOL.md) |
| [`gaviero-mcp-shim`](crates/gaviero-mcp-shim/) | bin | stdio↔`McpEndpoint` bridge; zero workspace deps | [ARCHITECTURE](crates/gaviero-mcp-shim/ARCHITECTURE.md) |
| [`tree-sitter-gaviero`](crates/tree-sitter-gaviero/) | grammar | Editor syntax tree for `.gaviero` | [ARCHITECTURE](crates/tree-sitter-gaviero/ARCHITECTURE.md) |

**Dependency rules:** core has no UI/DSL deps. tui + cli depend on core + dsl. dsl depends on core. mcp-shim is self-contained and reaches core only over the MCP endpoint. Downstream crates must not depend on `tree-sitter` directly — use [`gaviero_core`](crates/gaviero-core/src/lib.rs) re-exports.

---

## Modules

### Core (25) — [`lib.rs`](crates/gaviero-core/src/lib.rs)

`acp`, `agent_session` (+ `tool_agent/`), `context_planner`, `diff_engine`, `git`, `git_conflict`, `history`, `indent`, `iteration`, `mcp`, `memory`, `observer`, `path_pattern`, `query_loader`, `repo_map` (+ topology / symbol enrichment), `scope_enforcer`, `session_state`, `skills`, `swarm` (+ backends incl. `deepseek`), `terminal`, `tree_sitter`, `types`, `util`, `validation_gate`, `workspace`, `write_gate`.

### DSL (11) — [`lib.rs`](crates/gaviero-dsl/src/lib.rs)

`ast`, `compiler`, `reviewers`, `workflow_params`, `error`, `lexer`, `parser`, `resolver`, `profile`, `patterns`, `inspect`. A script names tiers only; the model profile (`profile.rs`) is the one place a tier becomes a model.

### Other crates

- TUI: `app/`, `editor/` (wrap, diff), `panels/`, `platform.rs` — [tui ARCHITECTURE](crates/gaviero-tui/ARCHITECTURE.md).
- CLI: single [`main.rs`](crates/gaviero-cli/src/main.rs) (~4000 lines); `Cli` is authoritative for flags (no `--no-memory`).
- Shim: [`main.rs`](crates/gaviero-mcp-shim/src/main.rs) (~187 lines).
- Grammar: `grammar.js` → generated `parser.c`.

---

## Abstractions

### Scope + plan

- [`FileScope`](crates/gaviero-core/src/types.rs) — glob owned/read-only paths; overlap via [`path_pattern::patterns_overlap`](crates/gaviero-core/src/path_pattern.rs).
- [`WorkUnit`](crates/gaviero-core/src/swarm/models.rs) / [`CompiledPlan`](crates/gaviero-core/src/swarm/plan.rs) — DAG + iteration/verify/loop config. From DSL [`compile_file`](crates/gaviero-dsl/src/lib.rs) or [`coordinator::plan_coordinated`](crates/gaviero-core/src/swarm/coordinator.rs).

### Provider transport

- [`AgentBackend`](crates/gaviero-core/src/swarm/backend/mod.rs) + [`UnifiedStreamEvent`](crates/gaviero-core/src/swarm/backend/mod.rs) — ClaudeCode, Codex, Cursor, Ollama, Deepseek, **Dsh**, Mock.
- [`AgentSession`](crates/gaviero-core/src/agent_session/mod.rs) + [`Turn`](crates/gaviero-core/src/agent_session/mod.rs) — claude, codex_exec, codex_app_server, cursor, ollama, **tool_agent** (`deepseek:`), **agent_client_protocol** (`dsh:`, `agy:`), registry.
- Model spec: `provider:model`. Prefixes in [`SUPPORTED_PROVIDER_PREFIXES`](crates/gaviero-core/src/swarm/backend/shared.rs): `claude`, `codex`, `cursor`, `ollama`, `local`, `deepseek`, `dsh`, `agy`. Bare names rejected by [`validate_model_spec`](crates/gaviero-core/src/swarm/backend/shared.rs).

### Memory + MCP + write path

- [`MemoryStores`](crates/gaviero-core/src/memory/stores.rs) + [`WriterHandle`](crates/gaviero-core/src/memory/writer.rs) — multi-DB; single writer task.
- [`GavieroMcpServer`](crates/gaviero-core/src/mcp/server.rs) — eleven tools over [`McpEndpoint`](crates/gaviero-core/src/mcp/transport.rs) (stdio shim) plus a loopback streamable-HTTP listener ([`mcp/http.rs`](crates/gaviero-core/src/mcp/http.rs)). Nine read-only (including `memory_ping` and the function-level `symbol_refs`) plus write-adjacent `memory_flag`, plus the interactive `ask_user_question` — that last one exists only on a connection that names its chat conversation with `x-gaviero-conversation` (the `dsh:` path) and parks the TUI's question overlay. Nested-agent reach is probed (`--mcp-reach-probe`) and recorded in `.gaviero/mcp_reach.json`. `gaviero-mcp-shim --resolve` walks up for `mcp-endpoint.json`. User-scope MCP registration: `--mcp-register-user`. Lean tool list: `mcp.gavieroServer.exposedTools`. DeepSeek `deepseek:` does not use the shim; `dsh:` mounts gaviero MCP on `session/new`.
- [`WriteGatePipeline`](crates/gaviero-core/src/write_gate.rs) — every agent file change.

### Observers

[`WriteGateObserver`](crates/gaviero-core/src/observer.rs), [`AcpObserver`](crates/gaviero-core/src/observer.rs), [`SwarmObserver`](crates/gaviero-core/src/observer.rs) (+ memory/MCP observers). TUI and CLI implement; core never imports UI types.

### Remote sidecar

The TUI process hosts an in-process WSS sidecar ([`gaviero-remote`](crates/gaviero-remote/)) bound to loopback only. It dials out to [gaviero-relay](crates/gaviero-relay/README.md), which passes the phone's TLS through by SNI; the leaf comes from a per-machine private CA the pairing QR pins ([docs/remote-relay.md](docs/remote-relay.md)). Without `remote.relay.host` it does not start. It starts in a background task (never blocking the first frame), writes a machine-level heartbeat, and every instance serves the machine's `GET /v1/instances`. The phone is a mirror: every conversation is addressable by `conv_id`; `/remote` is the pairing surface. Wire contract: [`PROTOCOL.md`](crates/gaviero-remote/PROTOCOL.md).

---

## Data Flow

### Agent write

```
Agent stream (ACP / Codex / Cursor / Ollama / DeepSeek tool_agent / dsh + agy ACP)
  → UnifiedStreamEvent::FileBlock | native tool write | PathsModified
  → scope check (brief lock) → diff + enrich (no lock)
  → WriteGatePipeline::insert_proposal → fs::write when finalized
```

### Swarm — [`pipeline::execute`](crates/gaviero-core/src/swarm/pipeline.rs)

`VALIDATE → EXECUTE → MERGE → VERIFY → CLEANUP → CONSOLIDATE`
Per unit: git worktree + MCP config synth → `ContextPlanner` → `AgentSession` → Write Gate → validation retries. With `strategy best_of_N`, N times in separate worktrees; one result that passes the workflow's checks goes on to MERGE ([`best_of.rs`](crates/gaviero-core/src/swarm/best_of.rs)). Detail: [core ARCHITECTURE](crates/gaviero-core/ARCHITECTURE.md).

### Memory

Writes: `WriterHandle` → embed outside lock → brief DB insert.
Retrieval: [`retrieve_ranked`](crates/gaviero-core/src/memory/retrieval.rs) (merged multi-scope vector retrieval by default).
Two-layer graph: `<repo_topology>` + `<repo_outline>`; TUI `/lite` drops outline/memory/impact.

---

## Concurrency

Shared tokio runtime.

| Subsystem | Rule |
|---|---|
| Write gate / memory SQLite | Brief `Mutex`; never across await / parse / fs / embed |
| Memory writes | Single writer task only |
| TUI | One `mpsc` event channel; only main loop mutates `App` |
| Parallel agents | `Semaphore` per tier |

Enforced in writer via `#![deny(clippy::await_holding_lock)]`.

---

## Error Handling

| Layer | Strategy |
|---|---|
| DSL | `miette::Report` + source spans |
| Write scope | Reject proposal; observer |
| Agent / validation | Retry / escalate |
| Memory init | Non-fatal `Option` |
| C1 migration | Consent required (CLI `--accept-c1-migration` / TUI prompt) |
| MCP bind | Log; fall back |

CLI exit codes: 0 success, 1 failure, 2 args, 3 setup — [cli ARCHITECTURE](crates/gaviero-cli/ARCHITECTURE.md).

---

## API

```rust
// gaviero-core — 27 pub mods (crates/gaviero-core/src/lib.rs)
pub mod acp; pub mod agent_session; pub mod context_planner;
pub mod diff_engine; pub mod git; pub mod git_conflict;
pub mod history; pub mod indent; pub mod iteration; pub mod mcp; pub mod memory;
pub mod observer; pub mod path_pattern; pub mod query_loader;
pub mod repo_map; pub mod scope_enforcer; pub mod session_state;
pub mod skills; pub mod swarm; pub mod terminal; pub mod tree_sitter;
pub mod types; pub mod util; pub mod validation_gate;
pub mod workspace; pub mod write_gate;
pub use ::tree_sitter::{Language, Parser, Tree, Node, Query, QueryCursor, Point, InputEdit};

// gaviero-dsl
pub fn compile(...) -> Result<CompiledPlan, miette::Report>;
pub fn compile_with_vars(source, filename, profile, ..., override_vars, agent_tiers, override_params) -> …;
pub fn compile_file_with_profile(path, profile, ..., override_vars, agent_tiers, override_params) -> …;
pub fn workflow_execution_mode(...) -> Result<ExecutionMode, miette::Report>;
```

Binaries expose no library API.

**Hard constraints:** Write Gate for all agent writes; MCP read-only; explicit `WriteScope`; `provider:model` specs; no Mutex across I/O/await; core free of UI/DSL types — [CLAUDE.md](CLAUDE.md).
