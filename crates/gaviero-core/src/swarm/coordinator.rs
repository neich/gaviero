#![allow(deprecated)]
//! Coordinator: provider-aware task decomposition with tier annotations.
//!
//! The coordinator replaces the existing planner for coordinated swarm runs.
//! It produces a `TaskDAG` with tier annotations, dependency edges, and a
//! verification strategy selection.

use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use serde::{Deserialize, Deserializer, Serialize};

use super::backend::{CompletionRequest, executor, shared};
use super::models::WorkUnit;
use super::validation;
use super::verify::VerificationStrategy;
use crate::memory::MemoryStores;

/// Configuration for the coordinator.
#[derive(Debug, Clone)]
pub struct CoordinatorConfig {
    pub model: String,
    pub ollama_base_url: Option<String>,
    pub max_context_tokens: u32,
}

impl Default for CoordinatorConfig {
    fn default() -> Self {
        Self {
            model: "claude:opus".into(),
            ollama_base_url: None,
            max_context_tokens: 80000,
        }
    }
}

/// Coordinator-produced task DAG with tier annotations.
///
/// Deserialization is lenient: `dependency_graph` and `verification_strategy`
/// have defaults because LLMs produce varying JSON shapes for these fields.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskDAG {
    #[serde(default)]
    pub plan_summary: String,
    pub units: Vec<WorkUnit>,
    #[serde(default, deserialize_with = "deserialize_dep_graph")]
    pub dependency_graph: Vec<(String, String)>,
    #[serde(default)]
    pub verification_strategy: VerificationStrategy,
    #[serde(default)]
    pub continued_from: Option<String>,
}

/// Deserialize dependency_graph from various LLM shapes:
/// - `[["a","b"], ["c","d"]]` — tuples as arrays
/// - `[{"from":"a","to":"b"}]` — objects
/// - missing/null — empty vec
fn deserialize_dep_graph<'de, D>(
    deserializer: D,
) -> std::result::Result<Vec<(String, String)>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Edge {
        Tuple(String, String),
        Object { from: String, to: String },
    }

    let edges: Vec<Edge> = match Vec::deserialize(deserializer) {
        Ok(v) => v,
        Err(_) => return Ok(Vec::new()),
    };
    Ok(edges
        .into_iter()
        .map(|e| match e {
            Edge::Tuple(a, b) => (a, b),
            Edge::Object { from, to } => (from, to),
        })
        .collect())
}

/// The coordinator: plans tier-annotated task DAGs via a single model call.
pub struct Coordinator {
    memory: Option<Arc<MemoryStores>>,
    config: CoordinatorConfig,
}

impl Coordinator {
    pub fn new(memory: Option<Arc<MemoryStores>>, config: CoordinatorConfig) -> Self {
        Self { memory, config }
    }

    /// Produce a `.gaviero` DSL file from a user prompt + repo context + memory.
    ///
    /// Instead of emitting fragile JSON, the model produces a human-readable, compiler-validated
    /// `.gaviero` DSL file. The caller is responsible for writing this to disk,
    /// presenting it for user review, and compiling it with `gaviero_dsl::compile()`.
    ///
    /// Returning `Result<String>` (raw DSL text) instead of a parsed struct
    /// eliminates all lenient JSON parsing and associated silent failure modes.
    pub async fn plan_as_dsl(
        &self,
        prompt: &str,
        workspace_root: &Path,
        file_list: &[String],
        read_namespaces: &[String],
        observer: Option<Box<dyn crate::observer::AcpObserver>>,
    ) -> Result<String> {
        let obs = observer.as_deref();

        if let Some(o) = obs {
            o.on_streaming_status("Searching memory context...");
        }
        let memory_context = super::context_bundle::build_bundle(
            prompt,
            self.memory.as_ref(),
            workspace_root,
            read_namespaces,
            10,
            &crate::memory::ChatInjectionConfig::default(),
        )
        .await
        .memory_text_for_prompt()
        .unwrap_or_default();

        let system_prompt = build_coordinator_dsl_prompt(file_list, &memory_context);
        let user_prompt = format!(
            "Decompose this task into a `.gaviero` DSL workflow:\n\n{}",
            prompt
        );

        let total_kb = (user_prompt.len() + system_prompt.len()) / 1024;
        if let Some(o) = obs {
            o.on_streaming_status(&format!(
                "Waiting for model response... (~{}KB prompt, this may take a while)",
                total_kb
            ));
        }
        let response = run_coordinator_request(
            &self.config.model,
            self.config.ollama_base_url.as_deref(),
            workspace_root,
            &system_prompt,
            &user_prompt,
            obs,
            "Building DSL plan...",
        )
        .await?;

        // Strip markdown code fences if Opus wrapped the DSL in ```gaviero ... ```
        let dsl = strip_code_fence(&response);
        if dsl.trim().is_empty() {
            anyhow::bail!("coordinator returned empty DSL response");
        }
        Ok(dsl.to_string())
    }

    /// Validate the coordinator's output beyond JSON parsing.
    pub fn validate_dag(&self, dag: &TaskDAG) -> Result<()> {
        let units = &dag.units;

        // Check scope overlaps (reuse existing validation).
        // TaskDAG has no loop groupings — coordinator-produced DAGs are flat.
        let scope_errors = validation::validate_scopes(units, &[]);
        if !scope_errors.is_empty() {
            anyhow::bail!(
                "coordinator DAG has scope overlaps: {}",
                scope_errors
                    .iter()
                    .map(|e| e.to_string())
                    .collect::<Vec<_>>()
                    .join("; ")
            );
        }

        // Check dependency cycles
        validation::dependency_tiers(units)
            .map_err(|e| anyhow::anyhow!("coordinator DAG has dependency cycle: {}", e))?;

        // Check all depends_on references point to valid unit IDs
        let valid_ids: std::collections::HashSet<&str> =
            units.iter().map(|u| u.id.as_str()).collect();
        for unit in units {
            for dep in &unit.depends_on {
                if !valid_ids.contains(dep.as_str()) {
                    anyhow::bail!(
                        "unit '{}' depends on '{}' which is not in the DAG",
                        unit.id,
                        dep
                    );
                }
            }
        }

        Ok(())
    }
}

async fn run_coordinator_request(
    model: &str,
    ollama_base_url: Option<&str>,
    workspace_root: &Path,
    system_prompt: &str,
    user_prompt: &str,
    observer: Option<&dyn crate::observer::AcpObserver>,
    building_status: &str,
) -> Result<String> {
    if let Some(obs) = observer {
        obs.on_streaming_status(building_status);
    }

    let backend = shared::create_backend_for_model(model, ollama_base_url)?;
    let response = executor::complete_to_text(
        &*backend,
        CompletionRequest {
            prompt: user_prompt.to_string(),
            system_prompt: Some(system_prompt.to_string()),
            workspace_root: workspace_root.to_path_buf(),
            additional_roots: vec![],
            allowed_tools: vec![],
            file_attachments: vec![],
            conversation_history: vec![],
            file_refs: vec![],
            effort: None,
            extra: Vec::new(),
            max_tokens: None,
            auto_approve: true,
            suppress_hooks: true,
            file_scope: crate::types::FileScope::default(),
            tool_policy: None,
            exposed_tools: None,
            write_gate: None,
            claims: None,
            mcp: None,
        },
        observer,
    )
    .await?;

    Ok(response.text)
}

// ── Helpers ─────────────────────────────────────────────────────

/// Build the system prompt for DSL-output coordination.
///
/// Instead of JSON, the coordinator produces a `.gaviero` file that:
/// 1. Can be inspected and edited by the user before execution
/// 2. Is validated by the DSL compiler (miette errors on bad syntax)
/// 3. Explicitly shows which files will be created vs. which exist
fn build_coordinator_dsl_prompt(file_list: &[String], memory_context: &str) -> String {
    let mut prompt = String::from(
        "You are a code architect decomposing a development task into a `.gaviero` DSL workflow.\n\n\
         OUTPUT FORMAT — you MUST respond with ONLY a valid `.gaviero` file, no prose:\n\n\
         ```\n\
         // Optional comment\n\
         agent <id> {\n\
             description \"<one-line summary>\"\n\
             tier <low | medium | high>\n\
             scope {\n\
                 owned    [\"path/\" \"file.rs\"]   // files this agent may write\n\
                 read_only [\"other/\"]             // files this agent may only read\n\
             }\n\
             depends_on [<other-agent-id> ...]    // omit if no dependencies\n\
             produces [\"path/exact-file.md\"]   // optional: exact files the agent must write\n\
             timeout <secs>    // optional: per-dispatch seconds, default 3600\n\
             prompt #\"\n\
                 <self-contained task specification>\n\
             \"#\n\
             max_retries <n>   // optional, default 1\n\
         }\n\n\
         workflow main {\n\
             steps [<agent-ids in any order — DAG handles ordering>]\n\
             max_parallel <n>   // optional\n\
         }\n\
         ```\n\n\
         SCOPE RULES:\n\
         - owned_paths MUST be disjoint across all agents — each file in at most ONE agent's owned list\n\
         - If a file does not yet exist in the workspace, add a comment `// (will be created)` after its path\n\
         - read_only paths may overlap freely\n\n\
         PARALLELISM:\n\
         - Maximize agents that can run simultaneously (same tier with no depends_on)\n\
         - Only add depends_on when an agent TRULY needs another's output\n\
         - Prefer wide shallow DAGs (2-3 tiers) over deep linear chains\n\n\
         TIER ASSIGNMENT — every agent declares exactly one `tier`:\n\
         - high: multi-file semantic changes, interface redesigns, complex logic\n\
         - medium: single-file focused changes, test writing, error handling\n\
         - low: renames, import updates, call-site propagation, formatting\n\
         - Never declare `client` blocks, `tier <name> <client>` lines or model names: the run's\n\
           model profile decides which model each tier uses.\n\n\
         OUTPUTS AND TIME:\n\
         - `produces` lists literal file paths (not globs) the agent must have written when it\n\
           finishes; the run fails the agent if one is missing. Use it for deliverables.\n\
         - `timeout` bounds one dispatch in seconds (default 3600); raise it for long tasks.\n\n\
         PROMPT CONTENT:\n\
         - Each agent's prompt must be SELF-CONTAINED — include all context needed\n\
         - Agents run in isolated git worktrees; they cannot access tmp/ or gitignored files\n\
         - If task requires content from an inlined [File: path]...[End of file: path] block,\n\
           copy the COMPLETE relevant sections verbatim into the prompt block\n\n\
         Respond with ONLY the `.gaviero` file. No explanation, no prose.\n\n",
    );

    if !file_list.is_empty() {
        prompt.push_str("Workspace files:\n");
        for f in file_list.iter().take(200) {
            prompt.push_str(&format!("  {}\n", f));
        }
        prompt.push('\n');
    }

    if !memory_context.is_empty() {
        prompt.push_str("MEMORY CONTEXT:\n");
        prompt.push_str(memory_context);
        prompt.push('\n');
    }

    prompt
}

/// Strip markdown code fences if the model wrapped the DSL in ```gaviero ... ``` or ``` ... ```.
///
/// The model may emit prose before the opening fence (e.g. "Here's the plan:\n```gaviero\n…").
/// We find the first fence anywhere in the text, not just at the very start.
fn strip_code_fence(text: &str) -> &str {
    let trimmed = text.trim();

    // Find the first opening fence (prefer the language-tagged one)
    let fence_pos = trimmed.find("```gaviero").or_else(|| trimmed.find("```"));

    if let Some(pos) = fence_pos {
        let after_fence = &trimmed[pos..];
        // Skip past the opening fence line to the first newline
        let inner_start = after_fence
            .find('\n')
            .map(|p| p + 1)
            .unwrap_or(after_fence.len());
        let inner = &after_fence[inner_start..];
        // Remove trailing ```
        if let Some(end) = inner.rfind("```") {
            return inner[..end].trim_end();
        }
        return inner.trim_end();
    }
    trimmed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{FileScope, ModelTier, PrivacyLevel};
    use std::collections::HashMap;

    /// Scripts choose models by tier only, so the template teaches `tier`
    /// on every agent and no `client` blocks — a plan with clients fails to
    /// compile. It also teaches the output contract and the dispatch timeout.
    #[test]
    fn coordinator_prompt_teaches_tiers_only() {
        let prompt = build_coordinator_dsl_prompt(&[], "");
        assert!(!prompt.contains("client deep"), "prompt still declares clients");
        assert!(!prompt.contains("client <"), "prompt still binds agents to clients");
        for needed in ["tier <low | medium | high>", "produces", "timeout"] {
            assert!(prompt.contains(needed), "prompt lacks {needed}");
        }
    }

    fn make_unit(id: &str, deps: &[&str]) -> WorkUnit {
        WorkUnit {
            id: id.into(),
            description: format!("Task {}", id),
            scope: FileScope {
                owned_paths: vec![format!("src/{}/", id)],
                read_only_paths: vec![],
                interface_contracts: HashMap::new(),
            },
            produces_json: vec![],
            produces: vec![],
            depends_on: deps.iter().map(|s| s.to_string()).collect(),
            backend: Default::default(),
            model: None,
            effort: None,
            extra: Vec::new(),
            tier: ModelTier::Cheap,
            privacy: PrivacyLevel::Public,
            coordinator_instructions: String::new(),
            estimated_tokens: 4000,
            max_retries: 1,
            timeout_secs: crate::swarm::models::DEFAULT_AGENT_TIMEOUT_SECS,
            escalation_tier: Some(ModelTier::Expensive),
            read_namespaces: None,
            write_namespace: None,
            memory_importance: None,
            staleness_sources: vec![],
            memory_read_query: None,
            memory_read_limit: None,
            memory_write_content: None,
            impact_scope: false,
            context_callers_of: vec![],
            context_tests_for: vec![],
            context_depth: 2,
            extra_allowed_tools: vec![],
        }
    }

    #[test]
    fn test_validate_dag_valid() {
        let dag = TaskDAG {
            plan_summary: "Test plan".into(),
            units: vec![make_unit("a", &[]), make_unit("b", &["a"])],
            dependency_graph: vec![("a".into(), "b".into())],
            verification_strategy: VerificationStrategy::StructuralOnly,
            continued_from: None,
        };
        let coord = Coordinator::new(None, CoordinatorConfig::default());
        assert!(coord.validate_dag(&dag).is_ok());
    }

    #[test]
    fn test_validate_dag_invalid_dep_reference() {
        let dag = TaskDAG {
            plan_summary: "Test".into(),
            units: vec![make_unit("a", &["nonexistent"])],
            dependency_graph: vec![],
            verification_strategy: VerificationStrategy::StructuralOnly,
            continued_from: None,
        };
        let coord = Coordinator::new(None, CoordinatorConfig::default());
        let err = coord.validate_dag(&dag).unwrap_err();
        assert!(err.to_string().contains("nonexistent"));
    }

    #[test]
    fn test_validate_dag_scope_overlap() {
        let mut u1 = make_unit("a", &[]);
        let mut u2 = make_unit("b", &[]);
        // Give them overlapping paths
        u1.scope.owned_paths = vec!["src/shared.rs".into()];
        u2.scope.owned_paths = vec!["src/shared.rs".into()];

        let dag = TaskDAG {
            plan_summary: "overlap test".into(),
            units: vec![u1, u2],
            dependency_graph: vec![],
            verification_strategy: VerificationStrategy::StructuralOnly,
            continued_from: None,
        };
        let coord = Coordinator::new(None, CoordinatorConfig::default());
        assert!(coord.validate_dag(&dag).is_err());
    }

    #[test]
    fn test_validate_dag_cycle() {
        let dag = TaskDAG {
            plan_summary: "cycle test".into(),
            units: vec![make_unit("a", &["b"]), make_unit("b", &["a"])],
            dependency_graph: vec![],
            verification_strategy: VerificationStrategy::StructuralOnly,
            continued_from: None,
        };
        let coord = Coordinator::new(None, CoordinatorConfig::default());
        assert!(coord.validate_dag(&dag).is_err());
    }

    #[test]
    fn test_task_dag_serde_roundtrip() {
        let dag = TaskDAG {
            plan_summary: "Refactor auth".into(),
            units: vec![make_unit("a", &[])],
            dependency_graph: vec![],
            verification_strategy: VerificationStrategy::Combined {
                review_tiers: vec![ModelTier::Cheap],
                test_command: Some("cargo test".into()),
            },
            continued_from: None,
        };
        let json = serde_json::to_string(&dag).unwrap();
        let back: TaskDAG = serde_json::from_str(&json).unwrap();
        assert_eq!(back.plan_summary, "Refactor auth");
        assert_eq!(back.units.len(), 1);
    }

    // ── Lenient parser tests ────────────────────────────────────

    // ── Scope overlap resolution tests ──────────────────────────

}
