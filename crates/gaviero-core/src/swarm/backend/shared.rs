use anyhow::Result;

use crate::context_planner::PlannerSelections;
use crate::types::FileScope;

use super::{
    AgentBackend, BackendConfig, Capabilities, CompletionRequest, RetrievalToolset, create_backend,
};

const HISTORY_TRUNCATION_CHARS: usize = 2000;
const DEFAULT_OLLAMA_BASE_URL: &str = "http://localhost:11434";
pub const SUPPORTED_PROVIDER_PREFIXES: &[&str] = &[
    "claude", "codex", "cursor", "ollama", "local", "deepseek", "dsh", "agy", "llamacpp",
];

/// DeepSeek model ids the picker offers (without the `deepseek:` / `dsh:`
/// provider prefix). Same list for both routes.
///
/// Mirrors DeepSeek's `GET /models` and Models & Pricing page (2026-11-09):
/// `deepseek-flash` is V4.1-Flash and `deepseek-v4-pro` is V4-Pro. Unlike
/// Codex and Cursor this list stays static: dsh only exposes its catalog
/// inside a started ACP session, and the API listing needs a key.
pub const DEEPSEEK_API_MODELS: &[&str] = &["deepseek-flash", "deepseek-v4-pro"];

/// Retired names DeepSeek still accepts and serves with V4.1-Flash. Not
/// offered, but valid in a spec so existing pins keep working.
/// `deepseek-v4-flash-vision-exp` is left out: use `deepseek-flash` for
/// multimodal.
pub const DEEPSEEK_LEGACY_MODELS: &[&str] = &["deepseek-v4-flash"];

/// Canonical Claude model ids the `/model` picker always offers, without the
/// `claude:` prefix. Independent of `claude --help` parsing so the picker
/// stays populated even when the CLI is absent or its help text drifts; CLI
/// discovery ([`crate::acp::session::discover_model_options`]) is merged on
/// top to surface the full names the help text happens to name. Mirrors the
/// documented `/model` aliases; the `[1m]` long-context variants are valid
/// specs (context-window sizing strips the suffix before matching).
///
/// Aliases first, then the concrete ids of the models the Claude Code model
/// catalog currently promotes (surface `cc`, `~/.claude/cache/model-catalog`;
/// the `cc` surface cached 2026-12-21 has `claude-opus-5-6`,
/// `claude-fable-5-2`, `claude-sonnet-5-6` and `claude-haiku-5-5` in its
/// `main` section, and its `provider_alias_targets` map the aliases onto
/// them). Listing the promoted full names lets the picker show those versions
/// explicitly, and [`resolve_claude_cli_model`] independently pins the bare
/// `fable`, `opus` and `sonnet` aliases to them, so neither surface depends on
/// the alias table of whichever CLI is installed (which has lagged the catalog
/// before). Haiku stays alias-only. `claude-opus-5-5` is `overflow` there by
/// now; it stays listed so a task can be compared with the previous Opus.
/// `claude-fable-5-2` carries `min_claude_code_version` 2.1.290; the catalog
/// names no minimum for the 5.6 models (Claude Code 2.1.354 introduced them).
/// Older ids still validate as explicit pins. [`is_preferred_claude_model`]
/// keeps the aliases ahead of the full ids when completions are truncated.
pub const CLAUDE_MODEL_ALIASES: &[&str] = &[
    "fable",
    "sonnet",
    "opus",
    "haiku",
    "opusplan",
    "sonnet[1m]",
    "opus[1m]",
    "claude-fable-5-2",
    "claude-opus-5-6",
    "claude-sonnet-5-6",
    "claude-opus-5-5",
];

/// Codex model ids, without the `codex:` prefix, offered when the installed
/// CLI cannot be asked: [`crate::acp::session::discover_codex_model_options`]
/// reads the live catalog (`codex debug models`) and only falls back to this
/// list when the CLI is missing or fails.
///
/// Mirrors the `visibility: "list"` slugs of that catalog (client 0.167.0,
/// 2026-11-17), in upstream `priority` order. Hidden slugs (the
/// `gpt-daybreak-*-latest` experiments and `codex-auto-review`) are
/// deliberately absent.
///
/// Listing a model an older CLI is not served is deliberate: this is host-side
/// picker UX, and the spec is forwarded verbatim to whichever CLI is installed,
/// so an outdated CLI fails at dispatch rather than silently substituting a
/// model.
///
/// `gpt-5.2` / `gpt-5.3-codex-spark` / `gpt-5.4` / `gpt-5.4-mini` are gone
/// because Codex delisted them upstream; `gpt-5.5` was delisted too and came
/// back as the last `list` entry, so it is offered again. Free-form ids still
/// pass [`validate_model_spec`], so a pin to a delisted id is still sent as
/// written; it just no longer shows up in the picker.
pub const CODEX_MODEL_ALIASES: &[&str] = &[
    "gpt-6.1-sol",
    "gpt-6-astra",
    "gpt-6-sol",
    "gpt-6-luna",
    "gpt-5.6-sol",
    "gpt-6.1-terra",
    "gpt-5.6-terra",
    "gpt-5.6-luna",
    "gpt-5.5",
];

/// Concrete Claude CLI `--model` id that the bare `sonnet` alias resolves to.
///
/// The picker, settings, and `backend.name()` display keep storing the
/// `sonnet` alias (so the provider profiler still recognises the sonnet
/// family for context sizing); this is only the value handed to the CLI so
/// "sonnet" pins to Sonnet 5.6 — the catalog's `sonnet` target since
/// 2026-12-21, at the price of Sonnet 5 — instead of whatever the installed
/// `claude` treats as the current "latest sonnet". Applied unconditionally: a
/// Claude Code older than 2.1.354 fails at dispatch instead of silently
/// substituting a model.
///
/// If Anthropic ships a different Sonnet 5.x id, this one line is the only
/// change needed.
pub const SONNET_ALIAS_CLI_MODEL: &str = "claude-sonnet-5-6";

/// Concrete Claude CLI `--model` id that the bare `opus` alias resolves to.
///
/// Same rationale as [`SONNET_ALIAS_CLI_MODEL`]: forwarding the alias alone
/// leaves the choice to the installed CLI, whose `provider_alias_targets`
/// table has lagged its own model catalog (in 2026-09 it still mapped `opus`
/// → `claude-opus-5` while the catalog already selected `claude-opus-5-5`).
/// Pinning the CLI argument makes `opus` mean Opus 5.6 — the catalog's `opus`
/// target since 2026-12-21 — regardless of which alias table the installed
/// CLI happens to carry. Host-side display keeps the `opus` alias, so the
/// provider profiler still recognises the opus family for context sizing.
///
/// The catalog names no `min_claude_code_version` for `claude-opus-5-6`
/// (Opus 5.5 needed 2.1.280). Like the Codex catalog ids, it is applied
/// unconditionally rather than version-gated: an older CLI fails at dispatch
/// instead of silently substituting a model.
///
/// If Anthropic ships a different Opus 5.x id, this one line is the only
/// change needed.
pub const OPUS_ALIAS_CLI_MODEL: &str = "claude-opus-5-6";

/// Concrete Claude CLI `--model` id that the bare `fable` alias resolves to.
///
/// Same rationale as [`OPUS_ALIAS_CLI_MODEL`]: the installed CLI's alias table
/// still maps `fable` → `claude-fable-5-1`, so the alias is pinned to Fable 5.2
/// host-side. Applied unconditionally — an older CLI that does not serve the id
/// fails at dispatch instead of silently substituting a model. Explicit pins
/// (`claude-fable-5-1`, `claude-fable-5`) still pass through unchanged.
///
/// If Anthropic ships a different Fable 5.x id, this one line is the only
/// change needed.
pub const FABLE_ALIAS_CLI_MODEL: &str = "claude-fable-5-2";

/// Resolve a prefix-stripped Claude model alias/name into the concrete CLI
/// `--model` argument. The bare `sonnet`, `opus` and `fable` aliases are
/// remapped (to [`SONNET_ALIAS_CLI_MODEL`] / [`OPUS_ALIAS_CLI_MODEL`] /
/// [`FABLE_ALIAS_CLI_MODEL`]); the optional `[1m]` long-context suffix is
/// preserved. Every other alias (`haiku`, `opusplan`, …) and every explicit
/// full model id (e.g. `claude-sonnet-4-6`,
/// `claude-opus-4-7`) passes through unchanged so a deliberate pin is always
/// honoured. `opusplan` is a distinct alias (plan mode), not an `opus` variant,
/// so it is never rewritten.
///
/// Expects the `claude:` provider prefix to have already been stripped. Sole
/// call site: [`crate::acp::session::AcpSession::spawn`] (every one-shot /
/// interactive Claude turn).
pub fn resolve_claude_cli_model(model: &str) -> String {
    let trimmed = model.trim();
    let (base, suffix) = match trimmed.strip_suffix("[1m]") {
        Some(base) => (base, "[1m]"),
        None => (trimmed, ""),
    };
    match base {
        "sonnet" => format!("{SONNET_ALIAS_CLI_MODEL}{suffix}"),
        "opus" => format!("{OPUS_ALIAS_CLI_MODEL}{suffix}"),
        "fable" => format!("{FABLE_ALIAS_CLI_MODEL}{suffix}"),
        _ => trimmed.to_string(),
    }
}

pub fn build_enriched_prompt(
    prompt: &str,
    conversation_history: &[(String, String)],
    file_refs: &[(String, String)],
) -> String {
    // `prompt` at TOP keeps user question inside Claude Read 2000-line window
    // when blob is spilled to .gaviero/tmp/prompt-*.md on bootstrap turns.
    // Section boundaries use XML tags so the agent can distinguish injected
    // context from the user's actual request; the tag is the marker, the body
    // keeps the caveman U:/A:/@path scaffolding to stay token-cheap.
    let mut parts = Vec::new();
    parts.push(prompt.to_string());

    if !conversation_history.is_empty() {
        let mut body = String::new();
        for (role, content) in conversation_history {
            let truncated: String = content.chars().take(HISTORY_TRUNCATION_CHARS).collect();
            let ellipsis = if content.chars().count() > HISTORY_TRUNCATION_CHARS {
                "..."
            } else {
                ""
            };
            let sigil = role_sigil(role);
            body.push_str(&format!("{}: {}{}\n", sigil, truncated, ellipsis));
        }
        parts.push(format!("<prev_conv>\n{}</prev_conv>", body));
    }

    if !file_refs.is_empty() {
        let mut body = String::new();
        for (path, content) in file_refs {
            body.push_str(&format!("@{}\n{}\n/@{}\n", path, content, path));
        }
        parts.push(format!("<file_refs>\n{}</file_refs>", body));
    }

    parts.join("\n\n")
}

/// Caveman role sigil for transcript turns. `user` → `U`, `assistant` → `A`,
/// `system` → `S`. Falls back to the first uppercase letter for unknown roles
/// so future role names degrade gracefully.
fn role_sigil(role: &str) -> String {
    match role {
        "user" => "U".to_string(),
        "assistant" => "A".to_string(),
        "system" => "S".to_string(),
        other => other
            .chars()
            .next()
            .map(|c| c.to_ascii_uppercase().to_string())
            .unwrap_or_else(|| "?".to_string()),
    }
}

pub fn default_editor_system_prompt(capabilities: &Capabilities) -> String {
    let tool_clause = if capabilities.tool_use {
        "Use the available tools to inspect the workspace before making changes when more context is needed."
    } else {
        "You do not have direct repo tools in this session, so rely on the provided prompt context and referenced files."
    };

    // The in-band file-block channel exists only for backends whose native
    // stream cannot carry tool calls (Codex, Ollama). Backends that emit
    // native tool-use events (Claude) edit files via Write/Edit/MultiEdit
    // and must NOT be instructed about the in-band marker — instructing
    // them causes the model to quote the marker back in prose, which the
    // parser cannot reliably distinguish from a real proposal.
    let file_clause = if capabilities.supports_file_blocks {
        "All code edits must be proposed as complete <file path=\"relative/path\">...</file> \
         blocks so the editor can review them before applying. Do not edit files directly, \
         and do not emit partial file fragments; include the complete final content for each \
         edited file.\n\n"
    } else if capabilities.tool_use {
        "When you need to change files, use the Write, Edit, or MultiEdit tools. \
         Do not paste file contents inline as a substitute for a tool call — only the \
         tool-call channel is reviewed by the editor.\n\n"
    } else {
        ""
    };

    // PUSH→PULL Phase 1 retrieval ("pull") stanza. Emitted only when the
    // read-only graph/memory tools are actually wired, so it never names a
    // tool the session cannot call. Session-stable (no per-turn data) so it
    // stays inside the prompt cache boundary alongside the annotations block.
    let retrieval_clause = retrieval_protocol_clause(&capabilities.retrieval);

    format!(
        "You are a coding assistant working inside the gaviero editor.\n\n{}\n{}{shell}{files}{retrieval_clause}{ann}",
        tool_clause,
        file_clause,
        shell = SHELL_COMMANDS_CONVENTION,
        files = FILE_NAMES_CONVENTION,
        ann = TURN_ANNOTATIONS_CONVENTION,
    )
}

/// How commands the user is meant to run are written, so they always survive
/// copy and paste. A command split across lines (`\`, `` ` ``, `^`) runs as
/// several broken commands once pasted, and each continuation character
/// belongs to one shell only (`\` fails in PowerShell, `` ` `` in bash).
/// Session-stable, so it sits inside the prompt cache boundary.
pub const SHELL_COMMANDS_CONVENTION: &str = "SHELL COMMANDS — when you show the user commands to run, \
     put them in a fenced code block with exactly one complete command per line. Never split a \
     command across lines (no `\\`, `` ` `` or `^` line continuations), however long it is, and \
     never prefix it with a prompt such as `$ ` or `PS>`. Give each step its own line, or chain \
     steps on one line with the shell's own operator (`&&`; Windows PowerShell 5 has none, use `;`). \
     The block must work when pasted as-is into the user's shell.\n\n";

/// How files are named in a reply, so a click on one opens it. The editor
/// looks up a bare name among the workspace files; a full path earlier in the
/// conversation is what tells apart the files that share that name. Asked for
/// the first mention only: repeated long paths make a reply hard to read.
/// Session-stable, so it sits inside the prompt cache boundary.
pub const FILE_NAMES_CONVENTION: &str = "FILE NAMES — the first time a reply mentions a file, write \
     its path from your working directory (absolute if the file is outside it), with the line when \
     it matters: `src/app.rs:42`. The user clicks it to open the file.\n\n";

/// The retrieval-protocol ("pull") stanza for the system prompt.
///
/// Returns `""` when no retrieval tools are live (so the prompt is byte-for-byte
/// unchanged for backends that haven't opted in). The symbol-tool sentence is
/// appended only when `symbols` is live, so the stanza never points the model at
/// `symbol_search`/`symbol_doc` when the enrichment sidecar is absent.
fn retrieval_protocol_clause(retrieval: &RetrievalToolset) -> String {
    let node = retrieval.names("node_doc");
    let blast = retrieval.names("blast_radius");
    let refs = retrieval.names("symbol_refs");
    let memory = retrieval.names("memory_search");
    let symbols = retrieval.names("symbol_search") || retrieval.names("symbol_doc");
    if !node && !blast && !refs && !memory && !symbols {
        return String::new();
    }

    let mut s = String::from(
        "You have read-only repository tools. The <repo_outline> you were given is a thin \
         index — file paths with top symbol names, not full code. Before answering questions \
         that need a definition or body, ",
    );
    let mut parts: Vec<&str> = Vec::new();
    if node {
        parts.push("read it with node_doc(path)");
    }
    if blast {
        parts.push("use blast_radius(path) for callers, affected files, and missing tests");
    }
    if refs {
        parts.push("use symbol_refs(qualified_name) for a function's callers and callees");
    }
    if memory {
        parts.push("use memory_search for prior decisions");
    }
    if parts.is_empty() && symbols {
        s.push_str("use the symbol tools below.");
    } else if !parts.is_empty() {
        s.push_str(&parts.join("; "));
        s.push('.');
    }
    s.push_str(" Do not ask the user to paste code you can retrieve.");
    if symbols {
        s.push_str(
            " For a symbol whose file you don't know yet, search by name with \
             symbol_search(query) and expand it with symbol_doc(qualified_name).",
        );
    }
    s.push_str("\n\n");
    s
}

/// Teaches the LLM the `<turn_annotations>` sidecar convention.
///
/// **Cache discipline (Anthropic prompt caching, plan §A1 risks):** this
/// block is deliberately placed at the end of the system prompt so it
/// lives in the cached segment. It doesn't depend on per-turn context;
/// the cache boundary is correct today because every concatenation in
/// `default_editor_system_prompt` is stable across turns for a given
/// model.
pub const TURN_ANNOTATIONS_CONVENTION: &str = r#"MEMORY SIDECAR — always end your final response with a `<turn_annotations>...</turn_annotations>` JSON block. The editor strips this block before showing your reply to the user, so it is never visible; its sole purpose is to flag durable project facts for future retrieval.

Required shape:

<turn_annotations>
{
  "v": 1,
  "flags": [
    { "type": "decision", "importance": 0.8, "scope": "repo",
      "text": "…≤280 chars…", "refs": ["src/foo.rs:L42"] }
  ],
  "session_thread": "one-line summary of what the current turn is about",
  "open_questions": ["questions you did not resolve this turn"]
}
</turn_annotations>

Rules:
- `type` ∈ { decision, lesson, error, convention, preference, gotcha, invariant }
- `scope` ∈ { run, module, repo, workspace, global }
- `importance` ∈ [0.0, 1.0]; emit only ≥ 0.3. 0.9+ = architectural; 0.6–0.9 = module-level; 0.3–0.6 = local.
- 0–5 flags per turn. `{"flags": []}` is valid; **do not skip the block**.
- A flag may add `"supersedes": ["a1b2c3d4"]`: refs of stored memories (the 8-character code shown in `<project_memory>`, or `ref` in memory_search) that it shows to be wrong or out of date. Replace a wrong memory from `<project_memory>` this way even when the turn was about something else.
- `text` must make sense to someone who never saw this turn: a decision with its reason, a lesson or error with the rule to follow.
- Do NOT flag: generic programming knowledge, restatements of the user's request, tentative plans, assistant intent, or the state of the work (not committed, not tested, step 3 done), which is out of date in a day. Only outcomes.
- Emit valid JSON — no code fences around the block, no trailing commentary."#;

pub fn backend_config_for_model(model_spec: &str, ollama_base_url: Option<&str>) -> BackendConfig {
    let trimmed = model_spec.trim();

    if let Some(model) = trimmed
        .strip_prefix("ollama:")
        .or_else(|| trimmed.strip_prefix("local:"))
    {
        return BackendConfig::Ollama {
            model: model.trim().to_string(),
            base_url: Some(
                ollama_base_url
                    .unwrap_or(DEFAULT_OLLAMA_BASE_URL)
                    .to_string(),
            ),
        };
    }

    if let Some(model) = trimmed.strip_prefix("codex:") {
        let m = model.trim();
        return BackendConfig::Codex {
            model: if m.is_empty() {
                None
            } else {
                Some(m.to_string())
            },
        };
    }

    if let Some(model) = trimmed.strip_prefix("cursor:") {
        let m = model.trim();
        return BackendConfig::Cursor {
            model: if m.is_empty() {
                None
            } else {
                Some(m.to_string())
            },
        };
    }

    if let Some(model) = trimmed.strip_prefix("deepseek:") {
        return BackendConfig::Deepseek {
            model: model.trim().to_string(),
        };
    }

    if let Some(model) = trimmed.strip_prefix("llamacpp:") {
        return BackendConfig::LlamaCpp {
            model: model.trim().to_string(),
        };
    }

    if let Some(model) = trimmed.strip_prefix("dsh:") {
        return BackendConfig::Dsh {
            model: model.trim().to_string(),
        };
    }

    if let Some(model) = trimmed.strip_prefix("agy:") {
        return BackendConfig::Agy {
            model: model.trim().to_string(),
        };
    }

    let claude_model = trimmed.strip_prefix("claude:").unwrap_or(trimmed);

    BackendConfig::ClaudeCode {
        model: if claude_model.is_empty() {
            None
        } else {
            Some(claude_model.to_string())
        },
    }
}

pub fn validate_model_spec(model_spec: &str) -> Result<()> {
    let trimmed = model_spec.trim();
    if trimmed.is_empty() {
        anyhow::bail!("model spec cannot be empty");
    }

    let Some((prefix, remainder)) = trimmed.split_once(':') else {
        anyhow::bail!(
            "model spec '{}' is missing a provider prefix; \
             use the canonical `provider:model` form \
             (e.g. `claude:opus`, `codex:gpt-5`, `ollama:qwen2.5-coder:7b`). \
             Supported prefixes: {}",
            trimmed,
            SUPPORTED_PROVIDER_PREFIXES.join(", ")
        );
    };

    // Reject doubly-prefixed specs like `claude:cursor:composer-2.5`: the model
    // name must not itself begin with a known provider prefix. (Ollama specs
    // such as `ollama:qwen2.5-coder:7b` are fine — `qwen2.5-coder` is not a
    // provider.)
    if model_id_has_nested_provider(remainder.trim()) {
        anyhow::bail!(
            "model spec '{}' has a nested provider prefix; \
             use a single `provider:model` pair \
             (e.g. `claude:opus`, not `claude:cursor:composer-2.5`)",
            trimmed
        );
    }

    match prefix {
        // agy's catalog comes from the CLI itself (an ACP handshake), so any
        // non-empty id is passed through; `agy acp` rejects an unknown one.
        // `llamacpp:` sends the id as the request's `model`, which a
        // single-model llama-server ignores and a router/llama-swap resolves.
        "ollama" | "local" | "claude" | "codex" | "cursor" | "agy" | "llamacpp" => {
            if remainder.trim().is_empty() {
                anyhow::bail!("model spec '{}' is missing a model name", trimmed);
            }
        }
        // Both DeepSeek routes accept the same model ids.
        "deepseek" | "dsh" => {
            let model = remainder.trim();
            if model.is_empty() {
                anyhow::bail!("model spec '{}' is missing a model name", trimmed);
            }
            if !DEEPSEEK_API_MODELS.contains(&model) && !DEEPSEEK_LEGACY_MODELS.contains(&model) {
                anyhow::bail!(
                    "unsupported DeepSeek model '{}'; supported models: {}",
                    model,
                    DEEPSEEK_API_MODELS.join(", ")
                );
            }
        }
        _ => {
            anyhow::bail!(
                "unknown model prefix '{}'; supported prefixes: {}",
                prefix,
                SUPPORTED_PROVIDER_PREFIXES.join(", ")
            );
        }
    }

    Ok(())
}

/// True when a model id (the part after `provider:`) itself begins with a
/// known `provider:` prefix — e.g. `cursor:composer-2.5`. Used to keep
/// doubly-prefixed specs such as `claude:cursor:composer-2.5` out of the
/// completion candidates and out of `validate_model_spec`.
fn model_id_has_nested_provider(model: &str) -> bool {
    model
        .split_once(':')
        .is_some_and(|(head, _)| SUPPORTED_PROVIDER_PREFIXES.contains(&head.trim()))
}

/// Static (discovery-independent) model ids for a provider, without the
/// provider prefix. Providers whose model lists come only from CLI discovery
/// (cursor, ollama, local) or from the user's own server (llamacpp) have no
/// static entries.
fn static_model_ids(provider: &str) -> Vec<String> {
    match provider {
        "claude" => CLAUDE_MODEL_ALIASES.iter().map(|s| s.to_string()).collect(),
        "codex" => CODEX_MODEL_ALIASES.iter().map(|s| s.to_string()).collect(),
        "deepseek" => DEEPSEEK_API_MODELS.iter().map(|s| s.to_string()).collect(),
        "dsh" => DEEPSEEK_API_MODELS.iter().map(|s| s.to_string()).collect(),
        _ => Vec::new(),
    }
}

/// Static ids to offer for `provider` given what discovery returned. Codex's
/// discovery is the authoritative catalog, so once it has answered, the static
/// list must not bring back a model Codex has since delisted.
fn fallback_model_ids(provider: &str, discovered: &[String]) -> Vec<String> {
    let codex_answered = provider == "codex"
        && discovered
            .iter()
            .any(|spec| spec.to_lowercase().starts_with("codex:"));
    if codex_answered {
        Vec::new()
    } else {
        static_model_ids(provider)
    }
}

/// Cursor's own models — every `composer-*` variant plus the bundled
/// `grok-*` family. `cursor:` completions list these ahead of the many
/// third-party models Cursor proxies (gpt-*, claude-*, gemini-*, …), so they
/// sit at the top of the popup instead of below the proxied ones.
fn is_preferred_cursor_model(model: &str) -> bool {
    let m = model.to_lowercase();
    m.starts_with("composer") || m.starts_with("grok")
}

/// Claude's stable aliases (`fable`, `sonnet`, `opus`, `haiku`, `opusplan`,
/// and the `[1m]` long-context variants) are digit-free, while concrete model
/// ids (`claude-fable-5-2`, `claude-opus-5-6`, …) always carry a version digit.
/// Ranking aliases first keeps them above [`CLAUDE_MODEL_ALIASES`]'s concrete
/// entries in the completion popup.
fn is_preferred_claude_model(model: &str) -> bool {
    !model.chars().any(|c| c.is_ascii_digit())
}

/// Providers whose discovered catalog already comes in the provider's own
/// order, newest family first: agy's ACP `models.availableModels`
/// (`gemini-4-*` before `gemini-3.8-*` … before the proxied Claude ids). Their
/// completions keep that order — the alphabet would put `claude-*` and
/// `gemini-3.1-*` above every `gemini-4-*`. A llama.cpp server's list starts
/// with the model it runs.
fn keeps_catalog_order(provider: &str) -> bool {
    matches!(provider, "agy" | "llamacpp")
}

/// What `/model` offers for `llamacpp:` until the server has been asked. A
/// server with one model ignores the id, so this one reaches whatever it runs.
pub const LLAMACPP_ANY_MODEL: &str = "llamacpp:default";

/// Completion ordering: providers alphabetical, models alphabetical within a
/// provider — except `cursor:`, whose own models
/// ([`is_preferred_cursor_model`]) form a band ahead of the proxied rest,
/// `claude:`, whose aliases ([`is_preferred_claude_model`]) rank ahead of the
/// concrete catalog ids, and `agy:` and `llamacpp:`, whose models keep their
/// position in `discovered` ([`keeps_catalog_order`]).
fn spec_sort_key(spec: &str, discovered: &[String]) -> (String, u8, usize, String) {
    match spec.split_once(':') {
        Some((provider, model)) => {
            let provider = provider.to_lowercase();
            let demoted = (provider == "cursor" && !is_preferred_cursor_model(model))
                || (provider == "claude" && !is_preferred_claude_model(model));
            let catalog_rank = if keeps_catalog_order(&provider) {
                discovered
                    .iter()
                    .position(|d| d.eq_ignore_ascii_case(spec))
                    .unwrap_or(usize::MAX)
            } else {
                0
            };
            (provider, u8::from(demoted), catalog_rank, model.to_lowercase())
        }
        None => (spec.to_lowercase(), 0, 0, String::new()),
    }
}

/// Tab-completion candidates for `/model <spec>`.
///
/// Matches both halves of the canonical `provider:model` schema:
/// * `partial` starts with a known `provider:` → complete model names for
///   that provider only. Candidates are the provider's static ids (Claude /
///   DeepSeek) merged with matching entries from `discovered`
///   (CLI-discovered Claude / Cursor / Ollama specs), filtered by the typed
///   model fragment. `cursor:` candidates rank Cursor's own models
///   (composer / grok variants) ahead of the proxied third-party ones;
///   `agy:` candidates keep agy's catalog order (newest family first).
/// * otherwise the fragment may be the start of a model name rather than a
///   provider: offer matching provider prefixes first, then model ids from
///   every provider that start with the fragment, as full `provider:model`
///   specs (the provider prefix is filled in). An empty fragment lists
///   prefixes only, so providers stay on top. A fragment whose own colon
///   head is not a provider (e.g. the Ollama id `qwen2.5-coder:7b`) is
///   matched as a model id too. A fragment of `llamacpp` puts the model that
///   server runs, once `discovered` has it, on top.
///
/// Every match is returned — the popup scrolls. (A cap here once hid agy's
/// `gemini-4-*` ids: 33 catalog ids, alphabetical, first ten kept.)
///
/// Candidates whose model id is itself a `provider:` prefix are dropped, so a
/// doubly-prefixed spec can never be suggested.
pub fn model_spec_completions(partial: &str, discovered: &[String]) -> Vec<String> {
    let partial = partial.trim();
    let partial_lower = partial.to_lowercase();

    // ── `<known-provider>:model` — complete models for that provider ──
    if let Some((provider, model_part)) = partial.split_once(':') {
        let provider_lower = provider.to_lowercase();
        if SUPPORTED_PROVIDER_PREFIXES.contains(&provider_lower.as_str()) {
            let model_part_lower = model_part.to_lowercase();

            // Static ids always offered for this provider, regardless of CLI
            // discovery (which can be empty or drift across CLI versions).
            let mut model_ids: Vec<String> = fallback_model_ids(&provider_lower, discovered);

            // Merge model ids surfaced by CLI discovery for the same provider.
            let disc_prefix = format!("{provider_lower}:");
            for spec in discovered {
                if spec.to_lowercase().starts_with(&disc_prefix) {
                    let model = &spec[disc_prefix.len()..];
                    if !model.is_empty() {
                        model_ids.push(model.to_string());
                    }
                }
            }

            let mut candidates: Vec<String> = model_ids
                .into_iter()
                .filter(|m| !model_id_has_nested_provider(m))
                .filter(|m| {
                    model_part.is_empty() || m.to_lowercase().starts_with(&model_part_lower)
                })
                .map(|m| format!("{provider_lower}:{m}"))
                .collect();

            candidates.sort_by_cached_key(|s| spec_sort_key(s, discovered));
            candidates.dedup();
            return candidates;
        }
        // Colon head is not a provider — the fragment may be a bare model id
        // with an internal colon (e.g. `qwen2.5-coder:7b`). Fall through to
        // whole-fragment model matching below.
    }

    // ── No provider yet — provider prefixes first… ──
    let mut out: Vec<String> = SUPPORTED_PROVIDER_PREFIXES
        .iter()
        .filter(|p| partial.is_empty() || p.starts_with(&partial_lower))
        .map(|p| format!("{p}:"))
        .collect();
    out.sort();

    // ── …then model names matched across every provider ──
    // A non-empty fragment may be the start of a model name; offer the full
    // spec with the provider prefix filled in. The empty fragment keeps
    // listing prefixes only.
    if !partial.is_empty() {
        let mut model_matches: Vec<String> = Vec::new();
        for provider in SUPPORTED_PROVIDER_PREFIXES {
            for model in fallback_model_ids(provider, discovered) {
                if model.to_lowercase().starts_with(&partial_lower) {
                    model_matches.push(format!("{provider}:{model}"));
                }
            }
        }
        for spec in discovered {
            let Some((provider, model)) = spec.split_once(':') else {
                continue;
            };
            let provider = provider.to_lowercase();
            if SUPPORTED_PROVIDER_PREFIXES.contains(&provider.as_str())
                && !model.is_empty()
                && !model_id_has_nested_provider(model)
                && model.to_lowercase().starts_with(&partial_lower)
            {
                model_matches.push(format!("{provider}:{model}"));
            }
        }
        model_matches.sort_by_cached_key(|s| spec_sort_key(s, discovered));
        model_matches.dedup();
        out.extend(model_matches);
    }

    if !partial.is_empty()
        && "llamacpp".starts_with(&partial_lower)
        && let Some(running) = discovered
            .iter()
            .find(|spec| is_llamacpp_model(spec) && *spec != LLAMACPP_ANY_MODEL)
    {
        out.retain(|spec| spec != running);
        out.insert(0, running.clone());
    }

    out
}

pub fn create_backend_for_model(
    model_spec: &str,
    ollama_base_url: Option<&str>,
) -> Result<Box<dyn AgentBackend>> {
    validate_model_spec(model_spec)?;
    let config = backend_config_for_model(model_spec, ollama_base_url);
    create_backend(&config)
}

pub fn is_ollama_model(model_spec: &str) -> bool {
    model_spec.trim().starts_with("ollama:") || model_spec.trim().starts_with("local:")
}

pub fn is_codex_model(model_spec: &str) -> bool {
    let t = model_spec.trim();
    t.starts_with("codex:")
}

pub fn is_cursor_model(model_spec: &str) -> bool {
    model_spec.trim().starts_with("cursor:")
}

pub fn is_deepseek_model(model_spec: &str) -> bool {
    model_spec.trim().starts_with("deepseek:")
}

pub fn is_dsh_model(model_spec: &str) -> bool {
    model_spec.trim().starts_with("dsh:")
}

pub fn is_llamacpp_model(model_spec: &str) -> bool {
    model_spec.trim().starts_with("llamacpp:")
}

pub fn is_agy_model(model_spec: &str) -> bool {
    model_spec.trim().starts_with("agy:")
}

/// Render planner selections back into the legacy single-string prompt swarm
/// backends consume today.
///
/// **Byte-identical guarantee** (M1, preserved through M3) — the output of
/// this function for the selections produced by
/// [`crate::context_planner::ContextPlanner::plan`] must equal the output
/// of the legacy `runner::build_prompt` for the same inputs.
///
/// M3 distinguishes two selection shapes:
/// * **Structured** (`path.is_some()` / `id.is_some()`): one selection per
///   ranked file or memory hit; renderer combines them into the legacy
///   `## Repository context:\n  ...` and `[Memory context]:\n- ...` blocks.
/// * **Pre-rendered** (`path.is_none()` / `id.is_none()`): a single
///   selection whose `content` already contains the formatted block
///   (M1/M2 carrier from chat path). Renderer emits as-is.
///
/// Order matches `runner::build_prompt`: graph block, memory block, scope
/// clause, task text. Joined with `"\n\n"`.
pub fn render_swarm_prompt(
    selections: &PlannerSelections,
    scope: &FileScope,
    task_text: &str,
) -> String {
    let mut parts: Vec<String> = Vec::new();

    if let Some(block) = render_graph_block(&selections.graph_selections) {
        parts.push(block);
    }
    if let Some(block) = render_memory_block(&selections.memory_selections) {
        parts.push(block);
    }
    if let Some(block) = render_skill_block(&selections.skill_selections) {
        parts.push(block);
    }

    let scope_clause = scope.to_prompt_clause();
    if !scope_clause.is_empty() {
        parts.push(format!("<file_scope>\n{}</file_scope>", scope_clause));
    }

    parts.push(format!("<user_message>\n{}\n</user_message>", task_text));

    parts.join("\n\n")
}

/// Format graph selections into the legacy `## Repository context:` block.
///
/// Public so the chat adapter (`gaviero_tui::app::session`) can reuse it
/// instead of duplicating the structured-vs-pre-rendered logic.
pub fn render_graph_block(
    graph_selections: &[crate::context_planner::GraphSelection],
) -> Option<String> {
    use crate::context_planner::GraphSelectionKind;

    let topology: Vec<&crate::context_planner::GraphSelection> = graph_selections
        .iter()
        .filter(|g| g.kind == GraphSelectionKind::Topology)
        .collect();
    let structured: Vec<&crate::context_planner::GraphSelection> = graph_selections
        .iter()
        .filter(|g| g.path.is_some())
        .collect();
    let pre_rendered: Vec<&crate::context_planner::GraphSelection> = graph_selections
        .iter()
        .filter(|g| g.path.is_none() && g.kind != GraphSelectionKind::Topology)
        .collect();

    let mut chunks: Vec<String> = Vec::new();

    for g in topology {
        if !g.content.is_empty() {
            chunks.push(format!("<repo_topology>\n{}\n</repo_topology>", g.content));
        }
    }

    if !structured.is_empty() {
        let lines: Vec<String> = structured
            .iter()
            .filter(|g| !g.content.is_empty())
            .map(|g| g.content.clone())
            .collect();
        if !lines.is_empty() {
            chunks.push(format!(
                "<repo_outline>\n{}\n</repo_outline>",
                lines.join("\n")
            ));
        }
    }
    for g in pre_rendered {
        if !g.content.is_empty() {
            chunks.push(g.content.clone());
        }
    }

    if chunks.is_empty() {
        None
    } else {
        Some(chunks.join("\n\n"))
    }
}

/// Format memory selections into the legacy `[Memory context]:` block.
pub fn render_memory_block(
    memory_selections: &[crate::context_planner::MemorySelection],
) -> Option<String> {
    let structured: Vec<&crate::context_planner::MemorySelection> = memory_selections
        .iter()
        .filter(|m| m.id.is_some())
        .collect();
    let pre_rendered: Vec<&crate::context_planner::MemorySelection> = memory_selections
        .iter()
        .filter(|m| m.id.is_none())
        .collect();

    let mut chunks: Vec<String> = Vec::new();

    if !structured.is_empty() {
        let mut body = String::new();
        for m in structured {
            let ns = m.namespace.as_deref().unwrap_or("");
            let score = m.score.unwrap_or(0.0);
            let content = crate::secret_scan::redact(&m.content).0;
            body.push_str(&format!("{}|{}|s{:.2}\n", ns, content, score));
        }
        chunks.push(format!("<project_memory>\n{}</project_memory>", body));
    }
    for m in pre_rendered {
        if !m.content.is_empty() {
            chunks.push(m.content.clone());
        }
    }

    if chunks.is_empty() {
        None
    } else {
        Some(chunks.join("\n\n"))
    }
}

/// Format skill selections into `<skill name="…">` blocks. A skill whose
/// folder ships more than `SKILL.md` opens with its base directory, so the
/// relative paths in its body (`scripts/…`, `references/…`) resolve.
pub fn render_skill_block(
    skill_selections: &[crate::context_planner::SkillSelection],
) -> Option<String> {
    if skill_selections.is_empty() {
        return None;
    }
    let blocks: Vec<String> = skill_selections
        .iter()
        .map(|s| {
            let base = s
                .folder
                .as_ref()
                .map(|dir| format!("Base directory for this skill: {}\n\n", dir.display()))
                .unwrap_or_default();
            format!("<skill name=\"{}\">\n{base}{}\n</skill>", s.name, s.rendered_body)
        })
        .collect();
    Some(blocks.join("\n\n"))
}

pub fn request_prompt(request: &CompletionRequest) -> String {
    build_enriched_prompt(
        &request.prompt,
        &request.conversation_history,
        &request.file_refs,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_memory_block_redacts_secrets() {
        let selection = crate::context_planner::MemorySelection {
            id: Some(7),
            namespace: Some("ws".into()),
            scope_label: None,
            score: Some(0.5),
            trust: None,
            content: "ci uses AKIAABCDEFGHIJKLMNOP".into(), // pragma: allowlist secret
            source_hash: None,
            updated_at: None,
        };
        let block = render_memory_block(&[selection]).unwrap();
        assert!(block.contains("[REDACTED:aws-access-key-id]"), "{block}");
        assert!(!block.contains("AKIAABCDEFGHIJKLMNOP")); // pragma: allowlist secret
    }

    #[test]
    fn retrieval_stanza_gated_on_live_tools() {
        // No retrieval tools → no stanza, prompt unchanged.
        let mut caps = Capabilities {
            tool_use: true,
            supports_system_prompt: true,
            ..Capabilities::default()
        };
        let none = default_editor_system_prompt(&caps);
        assert!(!none.contains("read-only repository tools"));
        assert!(!none.contains("node_doc"));
        // Every provider gets the copy-paste-safe shell command rule and the
        // clickable file name rule.
        assert!(none.contains(SHELL_COMMANDS_CONVENTION));
        assert!(none.contains(FILE_NAMES_CONVENTION));

        // graph_and_memory live → stanza names node_doc/blast_radius/memory_search
        // but NOT the symbol tools (enrichment off).
        caps.retrieval = RetrievalToolset {
            graph_and_memory: true,
            symbols: false,
            exposed: vec![],
        };
        let graph = default_editor_system_prompt(&caps);
        assert!(graph.contains("node_doc(path)"));
        assert!(graph.contains("blast_radius(path)"));
        assert!(graph.contains("memory_search"));
        assert!(graph.contains("symbol_refs(qualified_name)"));
        assert!(!graph.contains("symbol_search"));

        // symbols live → the symbol-tool sentence is appended.
        caps.retrieval.symbols = true;
        let sym = default_editor_system_prompt(&caps);
        assert!(sym.contains("symbol_search(query)"));
        assert!(sym.contains("symbol_doc(qualified_name)"));
        // The annotations convention still terminates the prompt (cache tail).
        assert!(sym.trim_end().ends_with("no trailing commentary."));

        // Lean preset names memory_search only.
        caps.retrieval = RetrievalToolset::from_exposed(
            &crate::mcp::LEAN_EXPOSED_TOOLS
                .iter()
                .map(|s| (*s).to_string())
                .collect::<Vec<_>>(),
        );
        let lean = default_editor_system_prompt(&caps);
        assert!(lean.contains("memory_search"));
        assert!(!lean.contains("node_doc"));
        assert!(!lean.contains("blast_radius"));
        assert!(!lean.contains("symbol_refs"));
    }

    #[test]
    fn render_memory_block_concatenates_structured_and_pre_rendered() {
        use crate::context_planner::MemorySelection;
        let mixed = vec![
            MemorySelection {
                id: Some(1),
                namespace: Some("ws".into()),
                scope_label: None,
                score: Some(0.9),
                trust: None,
                content: "structured hit".into(),
                source_hash: None,
                updated_at: None,
            },
            MemorySelection {
                id: None,
                namespace: None,
                scope_label: None,
                score: None,
                trust: None,
                content: "<project_memory>\n- [ws] decision: pre-rendered\n</project_memory>"
                    .into(),
                source_hash: None,
                updated_at: None,
            },
        ];
        let block = render_memory_block(&mixed).expect("mixed selections still concatenate");
        assert!(block.contains("structured hit"));
        assert!(block.contains("pre-rendered"));
        assert!(
            block.matches("<project_memory>").count() >= 2,
            "documents the double-inject trap: structured + pre-rendered both emit"
        );
    }

    #[test]
    fn render_skill_block_formats_xml() {
        use crate::context_planner::SkillSelection;
        let block = render_skill_block(&[SkillSelection {
            name: "lint".to_string(),
            scope_level: 2,
            rendered_body: "run clippy".to_string(),
            folder: None,
        }])
        .expect("block");
        assert_eq!(block, "<skill name=\"lint\">\nrun clippy\n</skill>");
    }

    #[test]
    fn render_skill_block_names_the_folder_of_a_skill_with_files() {
        use crate::context_planner::SkillSelection;
        let dir = std::path::PathBuf::from("/srv/skills/explain");
        let block = render_skill_block(&[SkillSelection {
            name: "explain".to_string(),
            scope_level: 0,
            rendered_body: "Run scripts/check.sh".to_string(),
            folder: Some(dir.clone()),
        }])
        .expect("block");
        assert_eq!(
            block,
            format!(
                "<skill name=\"explain\">\nBase directory for this skill: {}\n\nRun scripts/check.sh\n</skill>",
                dir.display()
            )
        );
    }

    #[test]
    fn render_skill_block_empty_returns_none() {
        assert!(render_skill_block(&[]).is_none());
    }

    #[test]
    fn render_skill_block_byte_identical_across_swarm_and_chat_edges() {
        use crate::context_planner::{PlannerSelections, SkillSelection};
        use crate::types::FileScope;

        let selections = PlannerSelections {
            skill_selections: vec![SkillSelection {
                name: "migrate-component".to_string(),
                scope_level: 2,
                rendered_body: "Migrate the SearchBar component from React to Vue.".to_string(),
                folder: None,
            }],
            ..PlannerSelections::default()
        };

        let skill_xml = render_skill_block(&selections.skill_selections).expect("skill block");
        let swarm = render_swarm_prompt(&selections, &FileScope::default(), "do it");
        let chat = format!("do it\n\n{}", skill_xml);

        assert!(swarm.contains(&skill_xml));
        assert!(chat.contains(&skill_xml));
        assert_eq!(
            swarm
                .find(&skill_xml)
                .map(|p| &swarm[p..p + skill_xml.len()]),
            chat.find(&skill_xml).map(|p| &chat[p..p + skill_xml.len()])
        );
    }

    #[test]
    fn test_build_enriched_prompt_includes_history_and_refs() {
        let prompt = build_enriched_prompt(
            "Implement it",
            &[("user".into(), "first question".into())],
            &[("src/lib.rs".into(), "fn demo() {}".into())],
        );

        // XML tags mark section boundaries; caveman body (U:/A: sigils, @path
        // fences) stays inside so the agent can distinguish injected context
        // from the user's actual request without paying for verbose markers.
        assert!(prompt.contains("<prev_conv>\nU: first question\n</prev_conv>"));
        assert!(
            prompt.contains("<file_refs>\n@src/lib.rs\nfn demo() {}\n/@src/lib.rs\n</file_refs>")
        );
        // Prompt at TOP, not appended after context.
        assert!(prompt.starts_with("Implement it"));
    }

    #[test]
    fn test_backend_config_for_model_parses_claude_prefix() {
        let config = backend_config_for_model("claude:sonnet", None);
        assert_eq!(
            config,
            BackendConfig::ClaudeCode {
                model: Some("sonnet".into())
            }
        );
    }

    #[test]
    fn resolve_claude_cli_model_pins_sonnet_alias_to_sonnet_5_6() {
        assert_eq!(resolve_claude_cli_model("sonnet"), SONNET_ALIAS_CLI_MODEL);
        assert_eq!(SONNET_ALIAS_CLI_MODEL, "claude-sonnet-5-6");
        // The `[1m]` long-context suffix is preserved on the resolved id.
        assert_eq!(
            resolve_claude_cli_model("sonnet[1m]"),
            format!("{SONNET_ALIAS_CLI_MODEL}[1m]")
        );
        // Surrounding whitespace is trimmed before matching.
        assert_eq!(
            resolve_claude_cli_model("  sonnet  "),
            SONNET_ALIAS_CLI_MODEL
        );
    }

    #[test]
    fn resolve_claude_cli_model_pins_opus_alias_to_opus_5_6() {
        assert_eq!(resolve_claude_cli_model("opus"), OPUS_ALIAS_CLI_MODEL);
        assert_eq!(OPUS_ALIAS_CLI_MODEL, "claude-opus-5-6");
        // The `[1m]` long-context suffix is preserved on the resolved id.
        assert_eq!(
            resolve_claude_cli_model("opus[1m]"),
            format!("{OPUS_ALIAS_CLI_MODEL}[1m]")
        );
        // Surrounding whitespace is trimmed before matching.
        assert_eq!(resolve_claude_cli_model("  opus  "), OPUS_ALIAS_CLI_MODEL);
        // An explicit pin inside the opus family is a deliberate choice — the
        // alias remap must not drag it forward to Opus 5.6.
        for pinned in ["claude-opus-5-5", "claude-opus-5", "claude-opus-4-7", "claude-opus-4-6"] {
            assert_eq!(resolve_claude_cli_model(pinned), pinned);
        }
    }

    #[test]
    fn resolve_claude_cli_model_pins_fable_alias_to_fable_5_2() {
        assert_eq!(resolve_claude_cli_model("fable"), FABLE_ALIAS_CLI_MODEL);
        assert_eq!(FABLE_ALIAS_CLI_MODEL, "claude-fable-5-2");
        assert_eq!(
            resolve_claude_cli_model("fable[1m]"),
            format!("{FABLE_ALIAS_CLI_MODEL}[1m]")
        );
        assert_eq!(resolve_claude_cli_model("  fable  "), FABLE_ALIAS_CLI_MODEL);
        // An explicit older Fable pin is a deliberate choice — never dragged
        // forward to 5.2.
        for pinned in ["claude-fable-5", "claude-fable-5-1"] {
            assert_eq!(resolve_claude_cli_model(pinned), pinned);
        }
    }

    #[test]
    fn resolve_claude_cli_model_passes_through_other_specs() {
        // Only the `sonnet`, `opus` and `fable` aliases are remapped.
        // `opusplan` is a distinct alias (plan mode), not an `opus` variant.
        for alias in ["haiku", "opusplan"] {
            assert_eq!(resolve_claude_cli_model(alias), alias);
        }
        // An explicit full model id is a deliberate pin — never rewritten,
        // including an explicit older Sonnet.
        for pinned in ["claude-sonnet-5-5", "claude-sonnet-5", "claude-sonnet-4-6"] {
            assert_eq!(resolve_claude_cli_model(pinned), pinned);
        }
        // Idempotent: each resolved id resolves to itself, with and without
        // the long-context suffix.
        for resolved in [SONNET_ALIAS_CLI_MODEL, OPUS_ALIAS_CLI_MODEL, FABLE_ALIAS_CLI_MODEL] {
            assert_eq!(resolve_claude_cli_model(resolved), resolved);
            let long = format!("{resolved}[1m]");
            assert_eq!(resolve_claude_cli_model(&long), long);
        }
    }

    #[test]
    fn test_backend_config_for_model_parses_ollama_prefix() {
        let config = backend_config_for_model("ollama:qwen2.5-coder:7b", Some("http://ollama"));
        assert_eq!(
            config,
            BackendConfig::Ollama {
                model: "qwen2.5-coder:7b".into(),
                base_url: Some("http://ollama".into())
            }
        );
    }

    #[test]
    fn test_validate_model_spec_accepts_supported_forms() {
        for spec in [
            "claude:sonnet",
            "claude:opus",
            "claude:fable",
            "claude:claude-fable-5",
            "claude:opusplan",
            "claude:sonnet[1m]",
            "ollama:qwen2.5-coder:7b",
            "local:qwen2.5-coder:14b",
            "codex:gpt-5.5",
            "cursor:auto",
            "cursor:gpt-5.2",
            "cursor:claude-4.6-opus-high-thinking",
            "deepseek:deepseek-flash",
            "deepseek:deepseek-v4-pro",
            "deepseek:deepseek-v4-flash",
            "dsh:deepseek-flash",
            "dsh:deepseek-v4-flash",
            "dsh:deepseek-v4-pro",
        ] {
            validate_model_spec(spec).unwrap();
        }
        // `dsh:` is as strict as `deepseek:` about model ids.
        assert!(validate_model_spec("dsh:gpt-4").is_err());
        assert!(validate_model_spec("dsh:").is_err());
    }

    #[test]
    fn test_backend_config_for_model_parses_cursor_prefix() {
        let config = backend_config_for_model("cursor:auto", None);
        assert_eq!(
            config,
            BackendConfig::Cursor {
                model: Some("auto".into())
            }
        );
    }

    #[test]
    fn test_is_cursor_model_recognises_prefix() {
        assert!(is_cursor_model("cursor:auto"));
        assert!(is_cursor_model("cursor:gpt-5.2"));
        assert!(!is_cursor_model("claude:sonnet"));
        assert!(!is_cursor_model("codex:gpt-5"));
        assert!(!is_cursor_model("auto"));
    }

    #[test]
    fn test_agy_specs_validate_route_and_parse() {
        validate_model_spec("agy:gemini-3.8-flash-low").unwrap();
        validate_model_spec("agy:gemini-4-neon-xhigh").unwrap();
        assert!(validate_model_spec("agy:").is_err());
        assert!(validate_model_spec("claude:agy:x").is_err());
        assert_eq!(
            backend_config_for_model("agy:gemini-4-neon-high", None),
            BackendConfig::Agy {
                model: "gemini-4-neon-high".into()
            }
        );
        assert!(is_agy_model("agy:x"));
        assert!(!is_agy_model("dsh:x"));
        assert!(SUPPORTED_PROVIDER_PREFIXES.contains(&"agy"));
        // Discovery-only, like cursor: no static ids are offered.
        assert!(static_model_ids("agy").is_empty());
    }

    #[test]
    fn test_backend_config_for_model_parses_dsh_prefix() {
        let config = backend_config_for_model("dsh:deepseek-v4-flash", None);
        assert_eq!(
            config,
            BackendConfig::Dsh {
                model: "deepseek-v4-flash".into()
            }
        );
        let flash = backend_config_for_model("dsh:deepseek-flash", None);
        assert_eq!(
            flash,
            BackendConfig::Dsh {
                model: "deepseek-flash".into()
            }
        );
    }

    #[test]
    fn test_is_dsh_model() {
        assert!(is_dsh_model("dsh:deepseek-v4-flash"));
        assert!(!is_dsh_model("deepseek:deepseek-v4-flash"));
        assert!(!is_dsh_model("claude:sonnet"));
    }

    #[test]
    fn test_backend_config_for_model_parses_deepseek_prefix() {
        let config = backend_config_for_model("deepseek:deepseek-v4-pro", None);
        assert_eq!(
            config,
            BackendConfig::Deepseek {
                model: "deepseek-v4-pro".into()
            }
        );
        let flash = backend_config_for_model("deepseek:deepseek-flash", None);
        assert_eq!(
            flash,
            BackendConfig::Deepseek {
                model: "deepseek-flash".into()
            }
        );
    }

    #[test]
    fn test_backend_config_for_model_parses_codex_prefix() {
        let config = backend_config_for_model("codex:gpt-5.5", None);
        assert_eq!(
            config,
            BackendConfig::Codex {
                model: Some("gpt-5.5".into())
            }
        );
    }

    #[test]
    fn test_is_codex_model() {
        assert!(is_codex_model("codex:gpt-5"));
        assert!(!is_codex_model("claude:sonnet"));
        assert!(!is_codex_model("ollama:qwen"));
        assert!(!is_codex_model("sonnet"));
    }

    #[test]
    fn test_validate_model_spec_rejects_empty_and_unknown_prefixes() {
        assert!(validate_model_spec("").is_err());
        assert!(validate_model_spec("ollama:").is_err());
        let err = validate_model_spec("openai:gpt-4.1").unwrap_err();
        assert!(err.to_string().contains("unknown model prefix"));
    }

    #[test]
    fn test_validate_model_spec_rejects_bare_names_without_provider_prefix() {
        for spec in ["sonnet", "opus", "haiku", "opusplan", "gpt-5.5", "qwen2.5"] {
            let err = validate_model_spec(spec).unwrap_err();
            assert!(
                err.to_string().contains("provider prefix"),
                "expected `provider prefix` complaint for `{spec}`, got: {err}"
            );
        }
    }

    #[test]
    fn test_validate_model_spec_rejects_unknown_deepseek_models() {
        let err = validate_model_spec("deepseek:deepseek-v4").unwrap_err();
        assert!(err.to_string().contains("unsupported DeepSeek model"));
        validate_model_spec("deepseek:deepseek-flash").unwrap();
        validate_model_spec("deepseek:deepseek-v4-flash").unwrap();
        validate_model_spec("dsh:deepseek-flash").unwrap();
    }

    #[test]
    fn test_model_spec_completions_provider_prefix() {
        let hits = model_spec_completions("dee", &[]);
        assert!(hits.iter().any(|h| h == "deepseek:"));
    }

    #[test]
    fn test_model_spec_completions_dsh_models() {
        let hits = model_spec_completions("dsh:deep", &[]);
        assert!(hits.contains(&"dsh:deepseek-flash".to_string()));
        assert!(hits.contains(&"dsh:deepseek-v4-pro".to_string()));
        assert!(!hits.contains(&"dsh:deepseek-v4-flash".to_string()), "retired: {hits:?}");
    }

    #[test]
    fn test_model_spec_completions_deepseek_models() {
        let hits = model_spec_completions("deepseek:deep", &[]);
        assert!(hits.contains(&"deepseek:deepseek-flash".to_string()));
        assert!(hits.contains(&"deepseek:deepseek-v4-pro".to_string()));
        assert!(!hits.contains(&"deepseek:deepseek-v4-flash".to_string()), "retired: {hits:?}");
    }

    #[test]
    fn test_model_spec_completions_claude_models_from_static_aliases() {
        // Regression: typing `claude:` must surface Claude models even with no
        // CLI discovery (empty `discovered`). The static alias list backs this.
        let hits = model_spec_completions("claude:", &[]);
        assert!(hits.contains(&"claude:fable".to_string()), "got {hits:?}");
        assert!(hits.contains(&"claude:sonnet".to_string()), "got {hits:?}");
        assert!(hits.contains(&"claude:opus".to_string()), "got {hits:?}");
    }

    #[test]
    fn test_model_spec_completions_codex_models_from_static_aliases() {
        // Regression: when the Codex CLI cannot be asked, `/model codex:` and
        // bare `gpt` fragments would otherwise only surface Cursor's proxied
        // gpt models — Codex looks unavailable.
        let hits = model_spec_completions("codex:", &[]);
        for current in CODEX_MODEL_ALIASES {
            assert!(hits.contains(&format!("codex:{current}")), "got {hits:?}");
        }
        assert!(
            hits.contains(&"codex:gpt-6-astra".to_string()),
            "got {hits:?}"
        );
        assert!(
            hits.contains(&"codex:gpt-5.6-sol".to_string()),
            "got {hits:?}"
        );
        assert!(
            hits.contains(&"codex:gpt-5.6-terra".to_string()),
            "got {hits:?}"
        );
        assert!(
            hits.contains(&"codex:gpt-5.6-luna".to_string()),
            "got {hits:?}"
        );
        // Delisted upstream, so they are no longer offered — but an explicit
        // pin must still validate, since the picker list is UX only.
        // (`gpt-5.5` is listed again and is covered by the alias loop above.)
        for delisted in [
            "codex:gpt-5.2",
            "codex:gpt-5.4",
            "codex:gpt-5.4-mini",
            "codex:gpt-5.3-codex-spark",
        ] {
            assert!(!hits.contains(&delisted.to_string()), "got {hits:?}");
            validate_model_spec(delisted).unwrap();
        }

        let astra = model_spec_completions("codex:gpt-6", &[]);
        assert!(
            astra.contains(&"codex:gpt-6-astra".to_string()),
            "got {astra:?}"
        );

        let family = model_spec_completions("codex:gpt-5.6", &[]);
        assert!(
            family.contains(&"codex:gpt-5.6-sol".to_string()),
            "got {family:?}"
        );
        assert!(
            family.contains(&"codex:gpt-5.6-luna".to_string()),
            "got {family:?}"
        );

        let gpt_hits = model_spec_completions("gpt", &[]);
        assert!(
            gpt_hits.contains(&"codex:gpt-5.6-sol".to_string()),
            "bare gpt fragment must offer Codex specs: {gpt_hits:?}"
        );
    }

    #[test]
    fn test_discovered_codex_models_replace_the_static_list() {
        let discovered = vec!["codex:gpt-9-nova".to_string()];

        let scoped = model_spec_completions("codex:", &discovered);
        assert_eq!(scoped, vec!["codex:gpt-9-nova".to_string()]);

        let bare = model_spec_completions("gpt", &discovered);
        assert!(bare.contains(&"codex:gpt-9-nova".to_string()), "got {bare:?}");
        assert!(!bare.contains(&"codex:gpt-5.6-sol".to_string()), "got {bare:?}");
    }

    #[test]
    fn test_model_spec_completions_claude_filters_by_fragment() {
        let hits = model_spec_completions("claude:op", &[]);
        assert!(
            hits.iter().all(|h| h.starts_with("claude:op")),
            "got {hits:?}"
        );
        assert!(hits.contains(&"claude:opus".to_string()), "got {hits:?}");
        assert!(
            hits.contains(&"claude:opusplan".to_string()),
            "got {hits:?}"
        );
    }

    #[test]
    fn test_model_spec_completions_merges_discovered_with_statics() {
        // `claude --help` currently names only `claude-fable-5`; the static
        // list contributes the newer Fable 5.2, Opus 5.6 / 5.5 and Sonnet 5.6
        // catalog ids. All are offered alongside the discovered full name.
        let discovered = vec!["claude:claude-fable-5".to_string()];
        let hits = model_spec_completions("claude:claude", &discovered);
        assert_eq!(
            hits,
            vec![
                "claude:claude-fable-5".to_string(),
                "claude:claude-fable-5-2".to_string(),
                "claude:claude-opus-5-5".to_string(),
                "claude:claude-opus-5-6".to_string(),
                "claude:claude-sonnet-5-6".to_string(),
            ]
        );
    }

    #[test]
    fn test_model_spec_completions_claude_ranks_aliases_ahead_of_catalog_ids() {
        // Adding concrete catalog ids must not push the stable aliases down
        // the list.
        let hits = model_spec_completions("claude:", &[]);
        let alias_end = hits
            .iter()
            .position(|h| h.contains("claude-5"))
            .unwrap_or(hits.len());
        for alias in ["claude:fable", "claude:sonnet", "claude:opus"] {
            let pos = hits
                .iter()
                .position(|h| h == alias)
                .unwrap_or_else(|| panic!("{alias} missing from {hits:?}"));
            assert!(
                pos < alias_end,
                "{alias} ranked after the concrete catalog ids: {hits:?}"
            );
        }
        assert!(
            hits.contains(&"claude:claude-fable-5-2".to_string()),
            "got {hits:?}"
        );
        assert!(
            hits.contains(&"claude:claude-opus-5-6".to_string()),
            "got {hits:?}"
        );
    }

    #[test]
    fn test_model_spec_completions_cursor_from_discovered() {
        // Cursor has no static list — its models come only from discovery.
        let discovered = vec!["cursor:composer-2.5".to_string(), "cursor:auto".to_string()];
        let hits = model_spec_completions("cursor:comp", &discovered);
        assert_eq!(hits, vec!["cursor:composer-2.5".to_string()]);
    }

    #[test]
    fn test_model_spec_completions_empty_partial_lists_prefixes_only() {
        // With nothing typed the picker offers provider prefixes, not full
        // discovered specs — keeps it aligned with `provider:model` and keeps
        // providers on top. Model-name matching only kicks in once a fragment
        // is typed.
        let discovered = vec!["cursor:composer-2.5".to_string()];
        let hits = model_spec_completions("", &discovered);
        assert!(hits.contains(&"cursor:".to_string()), "got {hits:?}");
        assert!(hits.contains(&"claude:".to_string()), "got {hits:?}");
        assert!(
            !hits.iter().any(|h| h == "cursor:composer-2.5"),
            "empty view must not list full discovered specs: {hits:?}"
        );
    }

    #[test]
    fn test_model_spec_completions_bare_model_fragment_gets_provider_prefix() {
        // Typing a model name without a provider must offer the full spec
        // with the provider prefix filled in.
        let hits = model_spec_completions("opu", &[]);
        assert!(hits.contains(&"claude:opus".to_string()), "got {hits:?}");
        assert!(
            hits.contains(&"claude:opusplan".to_string()),
            "got {hits:?}"
        );

        let discovered = vec!["cursor:composer-2.5".to_string()];
        let hits = model_spec_completions("comp", &discovered);
        assert_eq!(hits, vec!["cursor:composer-2.5".to_string()]);
    }

    #[test]
    fn test_model_spec_completions_bare_fragment_lists_providers_before_models() {
        // `c` is both a provider fragment (claude/codex/cursor) and a model
        // fragment — providers stay on top, model specs follow. The Claude
        // catalog ids start with `c` too, so they join the model band.
        let discovered = vec!["cursor:claude-4.6-sonnet".to_string()];
        let hits = model_spec_completions("c", &discovered);
        assert_eq!(
            hits,
            vec![
                "claude:".to_string(),
                "codex:".to_string(),
                "cursor:".to_string(),
                "claude:claude-fable-5-2".to_string(),
                "claude:claude-opus-5-5".to_string(),
                "claude:claude-opus-5-6".to_string(),
                "claude:claude-sonnet-5-6".to_string(),
                "cursor:claude-4.6-sonnet".to_string(),
            ]
        );
    }

    #[test]
    fn test_model_spec_completions_bare_ollama_id_with_internal_colon() {
        // `qwen2.5-coder:7b` contains a colon but `qwen2.5-coder` is not a
        // provider — the whole fragment must be matched as a model id and
        // offered with the `ollama:` prefix.
        let discovered = vec!["ollama:qwen2.5-coder:7b".to_string()];
        let hits = model_spec_completions("qwen2.5-coder:7", &discovered);
        assert_eq!(hits, vec!["ollama:qwen2.5-coder:7b".to_string()]);
    }

    #[test]
    fn test_model_spec_completions_cursor_prefers_composer_and_grok() {
        // Cursor proxies many third-party models; its own composer/grok
        // variants must rank ahead of them regardless of alphabet.
        let discovered: Vec<String> = [
            "cursor:auto",
            "cursor:claude-4.6-sonnet",
            "cursor:composer-2.5",
            "cursor:composer-2-fast",
            "cursor:gemini-3-pro",
            "cursor:gpt-5.2",
            "cursor:grok-4-fast",
            "cursor:grok-code",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let hits = model_spec_completions("cursor:", &discovered);
        assert_eq!(
            hits,
            vec![
                "cursor:composer-2-fast".to_string(),
                "cursor:composer-2.5".to_string(),
                "cursor:grok-4-fast".to_string(),
                "cursor:grok-code".to_string(),
                "cursor:auto".to_string(),
                "cursor:claude-4.6-sonnet".to_string(),
                "cursor:gemini-3-pro".to_string(),
                "cursor:gpt-5.2".to_string(),
            ]
        );
    }

    #[test]
    fn test_model_spec_completions_cursor_preference_tops_a_long_list() {
        // More alphabetically-early proxied models than the popup shows —
        // composer/grok still come first, and nothing is cut.
        let mut discovered: Vec<String> = (0..12)
            .map(|i| format!("cursor:aaa-proxied-{i:02}"))
            .collect();
        discovered.push("cursor:grok-4".to_string());
        discovered.push("cursor:composer-2.5".to_string());
        let hits = model_spec_completions("cursor:", &discovered);
        assert_eq!(hits.len(), 14);
        assert_eq!(hits[0], "cursor:composer-2.5");
        assert_eq!(hits[1], "cursor:grok-4");
    }

    /// agy's ACP catalog as `session/new` returns it (agy 1.5.18): newest
    /// family first, 33 ids with the effort in each.
    fn agy_catalog() -> Vec<String> {
        [
            "gemini-4-carbon-medium",
            "gemini-4-carbon-high",
            "gemini-4-carbon-low",
            "gemini-4-neon-high",
            "gemini-4-neon-xhigh",
            "gemini-4-neon-medium",
            "gemini-4-neon-low",
            "gemini-4-hydrogen-high",
            "gemini-4-hydrogen-medium",
            "gemini-4-hydrogen-low",
            "gemini-4-argon-medium",
            "gemini-4-argon-high",
            "gemini-4-argon-low",
            "gemini-3.8-flash-medium",
            "gemini-3.8-flash-high",
            "gemini-3.8-flash-low",
            "gemini-3.7-flash-medium",
            "gemini-3.7-flash-high",
            "gemini-3.7-flash-low",
            "gemini-3.6-flash-medium",
            "gemini-3.6-flash-high",
            "gemini-3.6-flash-low",
            "gemini-3.1-pro-low",
            "gemini-3.1-pro-high",
            "claude-opus-5-5-max",
            "claude-opus-5-5-high",
            "claude-opus-5-5-medium",
            "claude-opus-5-5-low",
            "claude-sonnet-5-5-max",
            "claude-sonnet-5-5-high",
            "claude-sonnet-5-5-medium",
            "claude-sonnet-5-5-low",
            "gemini-pro-orchestrator",
        ]
        .iter()
        .map(|id| format!("agy:{id}"))
        .collect()
    }

    #[test]
    fn test_model_spec_completions_agy_lists_the_whole_catalog_in_its_order() {
        // Regression: sorted alphabetically and cut at ten, `agy:gem` stopped
        // at gemini-3.8 and no gemini-4 model (Neon, Hydrogen, …) could be
        // picked.
        let catalog = agy_catalog();
        assert_eq!(model_spec_completions("agy:", &catalog), catalog);

        let gemini = model_spec_completions("agy:gem", &catalog);
        let expected: Vec<String> = catalog
            .iter()
            .filter(|s| s.starts_with("agy:gem"))
            .cloned()
            .collect();
        assert_eq!(gemini, expected);
        assert_eq!(gemini[0], "agy:gemini-4-carbon-medium");

        let neon = model_spec_completions("agy:gemini-4-n", &catalog);
        assert_eq!(
            neon,
            [
                "agy:gemini-4-neon-high",
                "agy:gemini-4-neon-xhigh",
                "agy:gemini-4-neon-medium",
                "agy:gemini-4-neon-low",
            ]
        );
    }

    #[test]
    fn test_model_spec_completions_bare_fragment_keeps_every_agy_match() {
        // A bare `gemini-4` fragment fills in `agy:` and keeps all thirteen
        // gemini-4 ids, newest family first.
        let catalog = agy_catalog();
        let hits = model_spec_completions("gemini-4", &catalog);
        assert_eq!(hits.len(), 13, "got {hits:?}");
        assert_eq!(hits[0], "agy:gemini-4-carbon-medium");
        assert!(hits.contains(&"agy:gemini-4-hydrogen-low".to_string()));
        assert!(hits.contains(&"agy:gemini-4-argon-low".to_string()));
    }

    #[test]
    fn test_model_spec_completions_never_emits_nested_provider_prefix() {
        // Even if a malformed doubly-prefixed spec leaks into `discovered`, it
        // must never be offered as a completion.
        let discovered = vec!["claude:cursor:composer-2.5".to_string()];
        let hits = model_spec_completions("claude:", &discovered);
        assert!(
            hits.iter().all(|h| !h.contains("cursor:")),
            "nested provider prefix leaked into completions: {hits:?}"
        );
    }

    #[test]
    fn test_validate_model_spec_rejects_nested_provider_prefix() {
        let err = validate_model_spec("claude:cursor:composer-2.5").unwrap_err();
        assert!(
            err.to_string().contains("nested provider prefix"),
            "got: {err}"
        );
        // The colon-bearing Ollama form is NOT a nested prefix and stays valid.
        validate_model_spec("ollama:qwen2.5-coder:7b").unwrap();
        validate_model_spec("local:qwen2.5-coder:14b").unwrap();
    }

    /// `llamacpp:` takes any non-empty id — llama-server's `--alias`, a GGUF
    /// path (what a server without `--alias` reports in `/v1/models`), or a
    /// llama-swap model name — and routes to the in-process tool agent, not
    /// to Ollama's `/api/chat`, which llama-server does not serve.
    #[test]
    fn llamacpp_specs_validate_and_route_to_the_tool_agent() {
        for spec in [
            "llamacpp:qwen3.8-27b",
            "llamacpp:/models/Qwen3.8-27B-UD-Q4_K_XL.gguf",
            "llamacpp:default",
        ] {
            validate_model_spec(spec).unwrap_or_else(|e| panic!("{spec}: {e}"));
            assert!(is_llamacpp_model(spec));
            assert!(!is_ollama_model(spec) && !is_deepseek_model(spec));
        }
        assert!(validate_model_spec("llamacpp:").is_err());
        assert!(validate_model_spec("llamacpp:deepseek:x").is_err(), "nested prefix");
        assert_eq!(
            backend_config_for_model("llamacpp:qwen3.8-27b", None),
            BackendConfig::LlamaCpp {
                model: "qwen3.8-27b".into()
            }
        );
        assert!(model_spec_completions("llam", &[]).contains(&"llamacpp:".to_string()));
    }

    /// The server lists what it runs first; that model is what `/model` offers
    /// first, already while the provider is typed.
    #[test]
    fn the_model_a_llama_server_runs_is_offered_first() {
        let listed = ["claude:opus", "llamacpp:zeta", "llamacpp:llama-4", "llamacpp:alpha"];
        let listed = listed.map(str::to_string);
        assert_eq!(model_spec_completions("llamacpp:", &listed), listed[1..]);
        let all = model_spec_completions("l", &listed);
        assert_eq!(all, ["llamacpp:zeta", "llamacpp:", "local:", "llamacpp:llama-4"]);
        // Named once, also when its own name matches the text.
        let its_name = [listed[2].clone()];
        assert_eq!(model_spec_completions("llama", &its_name), ["llamacpp:llama-4", "llamacpp:"]);

        // Nothing is known of a server that was not asked.
        let not_asked = [LLAMACPP_ANY_MODEL.to_string()];
        assert_eq!(model_spec_completions("llama", &not_asked), ["llamacpp:"]);
        assert_eq!(model_spec_completions("llamacpp:", &not_asked), not_asked);
        assert!(!model_spec_completions("", &listed).contains(&listed[1]));
    }

    // ── Tagged-prompt format tests ────────────────────────────────
    //
    // The renderer is no longer byte-identical to the legacy
    // `runner::build_prompt` — XML section tags were introduced to give the
    // agent unambiguous boundaries between injected context and the user's
    // request. These tests pin the new format directly.

    use crate::context_planner::{
        GraphSelection, GraphSelectionKind, MemorySelection, PlannerSelections,
    };
    use crate::types::FileScope;

    fn graph_outline_selection(content: &str, tokens: usize) -> GraphSelection {
        GraphSelection {
            path: None,
            kind: GraphSelectionKind::OutlineOnly,
            token_estimate: tokens,
            content: content.to_string(),
            rank_score: None,
            confidence: None,
            symbols: Vec::new(),
            content_digest: None,
        }
    }

    fn memory_selection(content: &str) -> MemorySelection {
        MemorySelection {
            id: None,
            namespace: None,
            scope_label: None,
            score: None,
            trust: None,
            content: content.to_string(),
            source_hash: None,
            updated_at: None,
        }
    }

    #[test]
    fn render_swarm_prompt_wraps_user_message_only_when_no_context() {
        let scope = FileScope::default();
        let task = "do the thing";
        let selections = PlannerSelections::default();

        let rendered = render_swarm_prompt(&selections, &scope, task);
        let expected = "<user_message>\ndo the thing\n</user_message>";
        assert_eq!(rendered, expected);
    }

    #[test]
    fn render_swarm_prompt_wraps_graph_scope_and_user_message() {
        let scope = FileScope {
            owned_paths: vec!["src/lib.rs".into()],
            ..Default::default()
        };
        let task = "implement foo";
        let outline = "[Repo outline]\nfile1.rs\nfile2.rs";
        let mut selections = PlannerSelections::default();
        selections
            .graph_selections
            .push(graph_outline_selection(outline, 2000));

        let rendered = render_swarm_prompt(&selections, &scope, task);
        // Pre-rendered graph content passes through verbatim (no auto-wrap),
        // while scope and user message are wrapped in their tags.
        let expected = "[Repo outline]\nfile1.rs\nfile2.rs\n\n\
                        <file_scope>\n**Owned paths** (read/write):\n- `src/lib.rs`\n</file_scope>\n\n\
                        <user_message>\nimplement foo\n</user_message>";
        assert_eq!(rendered, expected);
    }

    fn structured_graph_selection(
        path: &str,
        decision: crate::repo_map::GraphDecision,
        line: &str,
        tokens: usize,
    ) -> GraphSelection {
        GraphSelection {
            path: Some(std::path::PathBuf::from(path)),
            kind: match decision {
                crate::repo_map::GraphDecision::PathOnly => GraphSelectionKind::PathOnly,
                crate::repo_map::GraphDecision::SignatureOnly => GraphSelectionKind::SignatureOnly,
                crate::repo_map::GraphDecision::OutlineOnly => GraphSelectionKind::OutlineOnly,
                crate::repo_map::GraphDecision::FullAttach => GraphSelectionKind::FullContent,
            },
            token_estimate: tokens,
            content: line.to_string(),
            rank_score: Some(0.5),
            confidence: Some(crate::repo_map::GraphConfidence::High),
            symbols: Vec::new(),
            content_digest: None,
        }
    }

    fn structured_memory_selection(
        id: i64,
        namespace: &str,
        body: &str,
        score: f32,
    ) -> MemorySelection {
        MemorySelection {
            id: Some(id),
            namespace: Some(namespace.to_string()),
            scope_label: Some(namespace.to_string()),
            score: Some(score),
            trust: None,
            content: body.to_string(),
            source_hash: None,
            updated_at: None,
        }
    }

    #[test]
    fn topology_renders_before_repo_outline() {
        let scope = FileScope::default();
        let mut sel = PlannerSelections::default();
        sel.graph_selections.push(GraphSelection {
            path: None,
            kind: GraphSelectionKind::Topology,
            token_estimate: 100,
            content: "  crates/\n    gaviero-core/".to_string(),
            rank_score: None,
            confidence: None,
            symbols: Vec::new(),
            content_digest: None,
        });
        sel.graph_selections.push(structured_graph_selection(
            "src/lib.rs",
            crate::repo_map::GraphDecision::OutlineOnly,
            "  OWN src/lib.rs",
            50,
        ));

        let rendered = render_swarm_prompt(&sel, &scope, "task");
        let topo_pos = rendered.find("<repo_topology>").unwrap();
        let outline_pos = rendered.find("<repo_outline>").unwrap();
        assert!(topo_pos < outline_pos);
    }

    #[test]
    fn structured_graph_renders_repo_outline_tag() {
        // Structured per-file selections collapse into a single
        // `<repo_outline>` block. Per-row sigils (`OWN`, `(s0.92)`) live in
        // `repo_map::rank_for_agent_structured`; here we pin the tag wrapper
        // + line concatenation.
        let scope = FileScope::default();
        let mut sel = PlannerSelections::default();
        sel.graph_selections.push(structured_graph_selection(
            "src/lib.rs",
            crate::repo_map::GraphDecision::FullAttach,
            "  OWN src/lib.rs",
            500,
        ));
        sel.graph_selections.push(structured_graph_selection(
            "src/util.rs",
            crate::repo_map::GraphDecision::SignatureOnly,
            "  src/util.rs (foo, bar)",
            20,
        ));

        let rendered = render_swarm_prompt(&sel, &scope, "the task");
        let expected = "<repo_outline>\n  OWN src/lib.rs\n  src/util.rs (foo, bar)\n</repo_outline>\n\n\
                        <user_message>\nthe task\n</user_message>";
        assert_eq!(rendered, expected);
    }

    #[test]
    fn structured_memory_renders_project_memory_tag() {
        // Per-entry format inside the tag: `{ns}|{content}|s{score:.2}\n`.
        let scope = FileScope::default();
        let mut sel = PlannerSelections::default();
        sel.memory_selections.push(structured_memory_selection(
            10,
            "workspace",
            "remember to use git2",
            3.05,
        ));
        sel.memory_selections.push(structured_memory_selection(
            11,
            "workspace",
            "tests must hit real db",
            2.42,
        ));

        let rendered = render_swarm_prompt(&sel, &scope, "the task");
        let expected = "<project_memory>\n\
                        workspace|remember to use git2|s3.05\n\
                        workspace|tests must hit real db|s2.42\n\
                        </project_memory>\n\n\
                        <user_message>\nthe task\n</user_message>";
        assert_eq!(rendered, expected);
    }

    #[test]
    fn mixed_structured_full_pipeline_tagged() {
        // End-to-end tagged rendering: graph + memory + scope + user message.
        let scope = FileScope {
            owned_paths: vec!["src/lib.rs".into()],
            ..Default::default()
        };
        let mut sel = PlannerSelections::default();
        sel.graph_selections.push(structured_graph_selection(
            "src/lib.rs",
            crate::repo_map::GraphDecision::FullAttach,
            "  OWN src/lib.rs",
            500,
        ));
        sel.memory_selections.push(structured_memory_selection(
            42,
            "repo",
            "key invariant",
            1.5,
        ));

        let rendered = render_swarm_prompt(&sel, &scope, "do the task");
        let expected = "<repo_outline>\n  OWN src/lib.rs\n</repo_outline>\n\n\
                        <project_memory>\nrepo|key invariant|s1.50\n</project_memory>\n\n\
                        <file_scope>\n**Owned paths** (read/write):\n- `src/lib.rs`\n</file_scope>\n\n\
                        <user_message>\ndo the task\n</user_message>";
        assert_eq!(rendered, expected);
    }

    #[test]
    fn pre_rendered_blocks_pass_through_unchanged() {
        // Pre-rendered graph/memory selections (id/path = None) already
        // carry their own framing — the renderer must not double-wrap them.
        // The chat-injection path is the producer today; this pins the
        // contract so additions to that path don't get auto-wrapped.
        let scope = FileScope {
            owned_paths: vec!["src/lib.rs".into()],
            read_only_paths: vec!["Cargo.toml".into()],
            ..Default::default()
        };
        let outline = "[Repo outline]\nlib.rs";
        let impact = "[Impact analysis] lib.rs touches main.rs";
        let memory = "<project_memory>\n- [repo] lesson: past lesson\n</project_memory>";
        let task = "do task";

        let mut selections = PlannerSelections::default();
        selections
            .graph_selections
            .push(graph_outline_selection(outline, 1000));
        selections
            .graph_selections
            .push(graph_outline_selection(impact, 0));
        selections.memory_selections.push(memory_selection(memory));

        let rendered = render_swarm_prompt(&selections, &scope, task);
        let expected = format!(
            "{outline}\n\n{impact}\n\n{memory}\n\n\
             <file_scope>\n**Owned paths** (read/write):\n- `src/lib.rs`\n**Read-only paths**:\n- `Cargo.toml`\n</file_scope>\n\n\
             <user_message>\n{task}\n</user_message>"
        );
        assert_eq!(rendered, expected);
    }
}
