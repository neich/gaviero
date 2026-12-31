# gaviero-core

## Overview

Core runtime library for Gaviero. All execution logic — agent orchestration, write gates, memory, git, terminal — lives here. The TUI (`gaviero-tui`), CLI (`gaviero-cli`), and DSL compiler (`gaviero-dsl`) are thin frontends that delegate to this library. The crate has **no UI dependencies**.

Subsystems: chat execution (ACP + provider dispatch), swarm orchestration, Write Gate, iteration/validation, semantic memory, in-process MCP server (read-only), repo map (topology + PageRank outline), git/worktrees, workspace settings, terminal PTY, and skills catalog.

## Installation

```bash
cargo build  -p gaviero-core
cargo test   -p gaviero-core
cargo clippy -p gaviero-core
```

Most tests run offline. Network/model tests (Ollama, embedder downloads, provider CLI presence) are marked `#[ignore]`.

## Usage

### Single-turn chat

```rust
use gaviero_core::acp::client::AcpPipeline;

let pipeline = AcpPipeline::new(workspace);
let response = pipeline.send_prompt("review this code", &file_references)?;
```

### Multi-agent swarm execution

```rust
use gaviero_core::swarm::pipeline;

let result = pipeline::execute(&compiled_plan, &workspace, &swarm_config).await?;
```

### Coordinated planning

```rust
let plan = pipeline::plan_coordinated(&task, &context).await?;
println!("{}", plan.to_gaviero_script()?);
```

## Examples

**Provider model strings** — every spec requires a `provider:model` prefix; bare names are rejected by `validate_model_spec`:

| Provider | Examples | Notes |
|---|---|---|
| Claude | `claude:fable`, `claude:sonnet`, `claude:opus`, `claude:claude-fable-5-2`, `claude:claude-opus-5-6`, `claude:claude-sonnet-5-6`, `claude:claude-opus-5-5` | Subprocess (Claude Code); `fable` → Fable 5.2, `opus` → Opus 5.6, `sonnet` → Sonnet 5.6 — the bare `fable`/`opus`/`sonnet` aliases are pinned to those ids at dispatch, so the installed Claude Code must serve them (Fable 5.2 needs ≥ 2.1.290; Opus 5.6 and Sonnet 5.6 came with 2.1.354) |
| Codex | `codex:gpt-6.1-sol`, `codex:gpt-6-astra`, `codex:gpt-6-sol`, `codex:gpt-6-luna`, `codex:gpt-5.6-sol`, `codex:gpt-6.1-terra`, `codex:gpt-5.6-terra`, `codex:gpt-5.6-luna`, `codex:gpt-5.5` | Subprocess (exec / app-server); the `/model` picker reads the installed CLI's catalog (`codex debug models`) |
| Cursor | `cursor:composer-2.5`, `cursor:grok-4.7-high` | Subprocess (Cursor CLI); ids embed effort — list them with `agent --list-models` |
| Ollama / local | `ollama:qwen2.5-coder:7b`, `local:model-name` | Local server |
| DeepSeek | `deepseek:deepseek-flash`, `deepseek:deepseek-v4-pro` | In-process HTTP (`tool_agent`) |
| llama.cpp | `llamacpp:default`, `llamacpp:qwen3.8-27b` (any id; a single-model `llama-server` ignores it) | In-process HTTP (`tool_agent`) against a local `llama-server`; the `/model` picker asks the server what it runs (`GET /v1/models`) from the letters `ll` on and offers that model first, which starts a server that is started on demand |
| DeepSeek (ACP) | `dsh:deepseek-flash`, `dsh:deepseek-v4-pro` | Subprocess `dsh --profile acp` (Agent Client Protocol) |
| Antigravity (ACP) | `agy:gemini-4-neon-high`, `agy:gemini-3.8-flash-low`, … (effort is part of the id; list from the CLI) | Subprocess `agy acp --disable-telemetry` (Agent Client Protocol, native resume) |

**Observer traits** — implement to receive execution events:

```rust
// observer::WriteGateObserver  — proposal changes
// observer::AcpObserver       — agent chat events
// observer::SwarmObserver     — multi-agent coordination events
```

## Configuration

Reads `.gaviero/settings.json` (cascade documented in [gaviero-tui](../gaviero-tui/README.md#configuration)):

| Setting | Default | Effect |
|---|---|---|
| `agent.model` | `claude:sonnet` | Default execution model spec |
| `agent.ollamaBaseUrl` | `http://localhost:11434` | Ollama server URL |
| `memory.embedder.model` | `nomic` | Embedder: `nomic`, `gte-modernbert`, `jina-code`, `e5-small-v2`, or `dual:<a>,<b>` |
| `memory.chatInjection.minRerankScore` | `0` | Lowest reranker score a memory needs to be injected into a chat automatically; raise it for fewer, `-100` turns the cutoff off. `memory_search` is not affected |
| `memory.reranker.enabled` | `true` | Cross-encoder reranker |
| `memory.sleeptime.enabled` | `true` | Background hygiene pass; does not auto-run until a first manual `gaviero-cli --sleep` (`memory.sleeptime.firstRunRequireConfirm`) |
| `repoMap.symbolEnrichment.enabled` | `false` | Enables `symbol_search` / `symbol_doc` MCP tools |
| `skills.extraRoots` | `[]` | Extra skill directories (`~` expanded); missing roots warn in the TUI |
| `agent.toolAgent.maxRounds` | `40` | Tool rounds per `deepseek:` turn before it stops and asks for a hand-off |
| `agent.toolAgent.costCeilingUsd` | unset | Dollar budget per `deepseek:` turn (priced per model, peak-aware); the turn hands off when reached |
| `agent.toolAgent.searxngUrl` | unset | SearXNG server for `WebSearch` of `deepseek:` and `llamacpp:`, for example `http://127.0.0.1:8888`; it needs `json` in `search.formats`. No web search without it |
| `providers.deepseek.baseUrl` | `https://api.deepseek.com` | DeepSeek chat API base URL (legacy `base_url` still read) |
| `providers.deepseek.pricing` | list prices | `{ "cache_hit_in", "cache_miss_in", "out" }` USD / 1M tokens, overriding the per-model table |
| `providers.llamacpp.baseUrl` | `http://127.0.0.1:8080/v1` | OpenAI-compatible base URL of the `llama-server` for `llamacpp:` |

**API key** (`deepseek:` and `dsh:`), first match wins: `DEEPSEEK_API_KEY`, then `[deepseek] api_key = "sk-…"` in `<workspace>/.gaviero/secrets.toml`, then the same in `~/.gaviero/secrets.toml`. For `dsh:`, gaviero launches dsh with `--patch ~/.gaviero/dsh/gaviero-acp.patch.yml`, which disables dsh's own credential store so this key is the one dsh uses. Set `providers.dsh.credentialSource` to `"dsh"` to let a key saved in `~/.dsh/.credentials.yaml` win instead (dsh ≥ 0.2.1-alpha.2 prefers it over the environment).

`deepseek:` always runs in thinking mode. The effort maps onto DeepSeek's `low | high | max`, and an unset, `off`, or `auto` effort becomes `high`. `max_tokens` is left to the API's thinking default (64K, or 128K at `max`). The agent reaches `mcp.extraServers` (stdio and URL) through gaviero's in-process MCP client, and a TUI conversation names any `agent.availableTools` entry it cannot serve.

`llamacpp:` runs the same in-process agent loop, with the same tools and MCP servers, against a llama.cpp `llama-server` started with `--jinja`, so the model's chat template parses tool calls. It needs no key; for a server started with `--api-key`, set `LLAMACPP_API_KEY` or `[llamacpp] api_key` in `secrets.toml`. Turns cost $0, so `agent.toolAgent.costCeilingUsd` never trips. A session first asks the server `GET /props`: the levels in `chat_template_caps.reasoning_effort_levels` become the model's effort levels (`/effort`, scripts, `fit_effort`), `default_generation_settings.n_ctx` is the context window, for the chat's context bar too, and `modalities.vision` says whether images are sent. Until a session has asked, effort offers `low | high`, the levels every known template accepts (Qwen3.x takes `low | medium | high`, Qwen4 `low | high | xhigh` and answers `medium` with HTTP 400), and replay is sized for a 64K window. A chosen level is sent as `reasoning_effort`, moved onto the nearest level the server accepts. An unset, `off` or `auto` effort sends nothing, so the template's default or the server's `--reasoning-effort` / `--chat-template-kwargs` applies. Every request carries a `reasoning_budget_message` that tells the model to act once the reasoning reaches the server's `--reasoning-budget`. gaviero sends no budget size of its own. An image goes to a server that reports `modalities.vision: true`; for any other server the request holds a note in its place. While the server loads its model (HTTP 503, or a socket-activated server that does not answer yet), the turn waits up to 5 minutes, says so and can be cancelled. A swarm unit with `LocalOnly` privacy may use `llamacpp:`, as it may use `ollama:`.

Both offer, beside the file tools and `Bash`, what `agent.availableTools` names of these:
- `WebFetch` returns a web page as Markdown, in parts of up to 24,000 bytes. `WebSearch` asks the SearXNG server of `agent.toolAgent.searxngUrl`. Both go through `agent.network.*` and ask first unless they are in `agent.approvedTools` or the turn runs with auto-approve, as every swarm agent does.
- `Agent` gives one task to a sub-agent with a conversation of its own, the same folders and the same rules; `Explore` has no tool that changes a file or runs a command. Sub-agents run one after another and start none themselves. What they write belongs to the turn, what they cost counts towards it.
- `Bash` takes a `timeout` per call (up to 600 s, or `agent.permissions.bash.timeoutSecs` when that is more) and `run_in_background`; `BashOutput` reads what a background command wrote, or waits for its end, and `KillShell` stops it. At most 8 run at once. When a command times out or the turn is cancelled, everything the command started ends too; background commands end with the turn, a sub-agent's with the sub-agent.
- In swarm and `gaviero-cli` runs an agent also gets gaviero's own MCP tools, context7 and `mcp.extraServers`, as far as the settings allow them.

Both keep a conversation inside the context window. When it is 80 % full, the results of old tools are emptied first; if that is not enough, the model writes a summary that takes the place of everything but the current request and the last rounds. A request that the server still refuses as too long is shortened and sent once more. One `Read` returns at most 64 KB and says how to go on.

A chat's tool calls and results are saved, so that the next turn knows them: `conversations/<chat id>.transcript.jsonl` in the workspace's folder under the data directory (on Linux `~/.local/share/gaviero/workspaces/`), readable by the user only, with secrets redacted. A reset or an undone turn drops them at the next turn; closing or deleting the chat removes the file.

Both run the same loop guards:
- A tool call whose arguments are not valid JSON is not run: the model gets the error as its result and can send it again. The other calls of that reply run.
- A round with neither text nor a tool call (for example a reasoning-only reply) is retried once per turn, with a short nudge as the last message. A second such round ends the turn with a visible marker.
- A reply the server cut off at its token limit (`finish_reason: "length"`) ends the turn with a marker instead of passing for an answer.
- The 3rd identical call (same tool, same arguments) since the last successful `Write` / `Edit` / `MultiEdit` gets a note in its result telling the model to stop repeating itself. The 5th is not run, and the turn hands off as it does at the round cap. `BashOutput` is not counted: asking again is how a model waits.

## API

### Primary entry points

| Subsystem | Entry point | Purpose |
|---|---|---|
| Chat | `acp::client::AcpPipeline` | Single-turn agent execution |
| Swarm | `swarm::pipeline::execute()` | Multi-agent orchestration |
| Planning | `swarm::pipeline::plan_coordinated()` | Generate reviewable `.gaviero` plans |
| Backend | `swarm::backend::AgentBackend` | Provider abstraction |
| Routing | `swarm::router::TierRouter` | Model tier resolution |
| Iteration | `iteration::IterationEngine` | Retry loops with verification |
| Write Gate | `write_gate::WriteGatePipeline` | Diff review + file application |
| Validation | `validation_gate::ValidationGate` | Syntax/compilation checks |
| Memory | `memory::MemoryStore` | Scoped semantic embeddings |
| Workspace | `workspace::Workspace` | Settings and namespace resolution |
| Git | `git::{GitRepo, WorktreeManager}` | Repository and worktree operations |
| Terminal | `terminal::TerminalManager` | PTY lifecycle |

### Module map (25 public modules)

| Module | Purpose |
|---|---|
| `acp/` | Claude subprocess protocol, file-block routing |
| `agent_session/` | Per-provider sessions: `claude`, `codex_exec`, `codex_app_server`, `cursor`, `ollama`, `tool_agent` (`deepseek:`, `llamacpp:`), `agent_client_protocol` (`dsh:`, `agy:`), `registry` |
| `swarm/` | Orchestration, tier routing, DAG execution, best-of-N, backends, verification, git merge |
| `mcp/` | In-process MCP server (eleven tools: nine read-only incl. `memory_ping` and `symbol_refs` + write-adjacent `memory_flag` + interactive `ask_user_question`, listed only for a loopback-HTTP connection that names its conversation), config synthesis, stdio + loopback HTTP transport, reach probe |
| `memory/` | Five-level scoped embeddings, vector retrieval, consolidation, soft-delete |
| `write_gate/` | Diff review, hunk acceptance, scope enforcement |
| `validation_gate/` | tree-sitter syntax, cargo compile, test verification |
| `iteration/` | One attempt of an agent: retry loops, escalation |
| `context_planner/` | Repo-map queries, `callers_of`, `tests_for`, compaction |
| `repo_map/` | PageRank outline, code graph, `topology.rs`, symbol enrichment |
| `skills/` | Turn-scoped instruction templates (frontmatter, catalog) |
| `session_state/` | Persistent session state, checkpoint/resume |
| `workspace/` | Settings cascade, namespace resolution |
| `git/` | `git2` wrapper, worktree management, merge |
| `git_conflict.rs` | Merge conflict resolution helpers |
| `terminal/` | PTY lifecycle, OSC 133, `vt100` emulation |
| `tree_sitter/` | Language registry (16 langs), query loader |
| `diff_engine/` | Hunk computation, context extraction |
| `scope_enforcer/` | File path validation, write boundaries |
| `path_pattern/` | Glob matching, scope overlap detection |
| `query_loader/` | tree-sitter query loading |
| `observer/` | `WriteGateObserver`, `AcpObserver`, `SwarmObserver` |
| `indent/` | Smart indentation strategies |
| `util/` | Shared filesystem and spawn helpers |
| `types/` | `FileScope`, `WriteProposal`, `ModelTier`, … |

`tree-sitter` types are re-exported from this crate; downstream crates must not depend on `tree-sitter` directly.

### Design invariants

- No `Mutex` held across I/O, embedding, or parsing; the memory writer task owns SQLite writes.
- Memory writes require an explicit `WriteScope`.
- MCP tools are read-only by construction — no write tools for subprocess agents.

## See Also

- [CLAUDE.md](CLAUDE.md) — internal conventions and invariants
- [ARCHITECTURE.md](ARCHITECTURE.md) — module dependency graph, pipelines
- [Root README](../../README.md) — user-facing feature overview

## License

Apache-2.0 — see the workspace [LICENSE](../../LICENSE).
