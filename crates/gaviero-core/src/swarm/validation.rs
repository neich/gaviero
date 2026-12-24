use std::collections::{HashMap, HashSet, VecDeque};

use super::models::WorkUnit;
use super::router::TierRouter;

/// Errors from scope validation.
#[derive(Debug, Clone)]
pub struct ScopeError {
    pub unit_a: String,
    pub unit_b: String,
    pub overlapping_paths: Vec<String>,
}

impl std::fmt::Display for ScopeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "scope overlap between '{}' and '{}': [{}]",
            self.unit_a,
            self.unit_b,
            self.overlapping_paths.join(", ")
        )
    }
}

/// Errors from backend / model-spec preflight.
#[derive(Debug, Clone)]
pub struct BackendError {
    pub unit_id: String,
    pub message: String,
}

impl std::fmt::Display for BackendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "agent '{}': {}", self.unit_id, self.message)
    }
}

/// Resolve every work unit through the tier router and collect failures.
///
/// Catches invalid `provider:model` specs, privacy blocks, and other
/// dispatch-time backend errors **before** any agent is launched.
pub fn validate_backends(units: &[&WorkUnit], router: &TierRouter) -> Vec<BackendError> {
    let mut errors = Vec::new();
    for unit in units {
        if let Err(reason) = router.resolve_backend(unit) {
            errors.push(BackendError {
                unit_id: unit.id.clone(),
                message: reason,
            });
        }
    }
    errors
}

/// Errors from dependency validation.
#[derive(Debug, Clone)]
pub struct CycleError {
    pub cycle: Vec<String>,
}

impl std::fmt::Display for CycleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "dependency cycle: {}", self.cycle.join(" -> "))
    }
}

/// Validate that no two work units have overlapping owned_paths.
///
/// O(n²) pairwise check. Each pair of paths is tested for:
/// - Exact match (both files)
/// - Prefix containment (one or both are directories ending with '/')
///
/// `loop_groups` lists agent-id sets that iterate inside the same
/// `loop { ... }` block. Pairs within the same group are skipped: loop
/// siblings are expected to collaborate on shared paths across iterations,
/// and their relative order is controlled by `depends_on` within the loop.
pub fn validate_scopes(units: &[WorkUnit], loop_groups: &[Vec<String>]) -> Vec<ScopeError> {
    let mut errors = Vec::new();

    for i in 0..units.len() {
        for j in (i + 1)..units.len() {
            if share_loop_group(&units[i].id, &units[j].id, loop_groups) {
                continue;
            }
            let overlaps =
                find_overlapping_paths(&units[i].scope.owned_paths, &units[j].scope.owned_paths);
            if !overlaps.is_empty() {
                errors.push(ScopeError {
                    unit_a: units[i].id.clone(),
                    unit_b: units[j].id.clone(),
                    overlapping_paths: overlaps,
                });
            }
        }
    }

    errors
}

fn share_loop_group(a: &str, b: &str, groups: &[Vec<String>]) -> bool {
    groups
        .iter()
        .any(|g| g.iter().any(|id| id == a) && g.iter().any(|id| id == b))
}

/// Expand loop scope groups to include roster `{id}-init` agents that run
/// immediately before a `reviewers` loop whose body is `{id}-refine`.
///
/// `LoopConfig::agent_ids` lists only refine participants (they iterate);
/// init agents are separate pre-loop steps but intentionally share owned
/// globs with their refine clone. Without this expansion, pairwise scope
/// validation rejects those templates at runtime.
pub fn expand_loop_groups_with_roster_init(
    loop_groups: Vec<Vec<String>>,
    unit_ids: &[&str],
) -> Vec<Vec<String>> {
    use std::collections::HashSet;

    let id_set: HashSet<&str> = unit_ids.iter().copied().collect();
    loop_groups
        .into_iter()
        .map(|mut group| {
            let refiners: Vec<String> = group
                .iter()
                .filter(|id| id.ends_with("-refine"))
                .cloned()
                .collect();
            for refine_id in refiners {
                let Some(prefix) = refine_id.strip_suffix("-refine") else {
                    continue;
                };
                let init_id = format!("{prefix}-init");
                if id_set.contains(init_id.as_str()) && !group.contains(&init_id) {
                    group.push(init_id);
                }
            }
            group
        })
        .collect()
}

/// Add each loop's explicit `baseline_units` to its scope group.
///
/// `groups` must be in the same order as `loop_configs` (one group per loop,
/// as built from `LoopConfig::agent_ids`). A baseline unit is the independent
/// first pass a DSL `for … parallel` step runs before a loop over the same
/// list, so it may own the same paths as the loop agents it precedes.
pub fn add_baseline_units_to_loop_groups(
    groups: Vec<Vec<String>>,
    loop_configs: &[crate::swarm::plan::LoopConfig],
) -> Vec<Vec<String>> {
    groups
        .into_iter()
        .enumerate()
        .map(|(i, mut group)| {
            if let Some(lc) = loop_configs.get(i) {
                for unit in &lc.baseline_units {
                    if !group.contains(unit) {
                        group.push(unit.clone());
                    }
                }
            }
            group
        })
        .collect()
}

/// Check if two sets of owned paths overlap.
fn find_overlapping_paths(paths_a: &[String], paths_b: &[String]) -> Vec<String> {
    let mut overlaps = Vec::new();

    for a in paths_a {
        for b in paths_b {
            if paths_overlap(a, b) {
                overlaps.push(format!("{} <-> {}", a, b));
            }
        }
    }

    overlaps
}

/// Check if two path patterns could share a concrete file match.
/// Delegates to the glob-aware pattern overlap check.
fn paths_overlap(a: &str, b: &str) -> bool {
    crate::path_pattern::patterns_overlap(a, b)
}

/// Compute dependency tiers using Kahn's algorithm (topological sort).
///
/// Returns tiers where each tier is a set of work unit IDs that can execute
/// in parallel (all their dependencies are in earlier tiers).
///
/// Returns `Err(CycleError)` if a dependency cycle is detected.
pub fn dependency_tiers(units: &[WorkUnit]) -> Result<Vec<Vec<String>>, CycleError> {
    let ids: HashSet<&str> = units.iter().map(|u| u.id.as_str()).collect();

    // Build adjacency list and in-degree map
    let mut in_degree: HashMap<&str, usize> = HashMap::new();
    let mut dependents: HashMap<&str, Vec<&str>> = HashMap::new();

    for unit in units {
        in_degree.entry(unit.id.as_str()).or_insert(0);
        for dep in &unit.depends_on {
            if ids.contains(dep.as_str()) {
                *in_degree.entry(unit.id.as_str()).or_insert(0) += 1;
                dependents.entry(dep.as_str()).or_default().push(&unit.id);
            }
        }
    }

    // Kahn's algorithm
    let mut queue: VecDeque<&str> = in_degree
        .iter()
        .filter(|&(_, &deg)| deg == 0)
        .map(|(&id, _)| id)
        .collect();

    let mut tiers: Vec<Vec<String>> = Vec::new();
    let mut processed = 0;

    while !queue.is_empty() {
        let tier: Vec<String> = queue.drain(..).map(|s| s.to_string()).collect();

        // Reduce in-degree for dependents
        let mut next_queue = VecDeque::new();
        for id in &tier {
            if let Some(deps) = dependents.get(id.as_str()) {
                for &dep_id in deps {
                    let deg = in_degree.get_mut(dep_id).unwrap();
                    *deg -= 1;
                    if *deg == 0 {
                        next_queue.push_back(dep_id);
                    }
                }
            }
        }

        processed += tier.len();
        tiers.push(tier);
        queue = next_queue;
    }

    if processed != units.len() {
        // Cycle detected — find nodes still with in-degree > 0
        let cycle: Vec<String> = in_degree
            .iter()
            .filter(|&(_, &deg)| deg > 0)
            .map(|(&id, _)| id.to_string())
            .collect();
        return Err(CycleError { cycle });
    }

    Ok(tiers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::swarm::router::{TierConfig, TierRouter};
    use crate::types::FileScope;
    use std::collections::HashMap;

    fn scope(owned: &[&str]) -> FileScope {
        FileScope {
            owned_paths: owned.iter().map(|s| s.to_string()).collect(),
            read_only_paths: Vec::new(),
            interface_contracts: HashMap::new(),
        }
    }

    fn unit(id: &str, owned: &[&str], deps: &[&str]) -> WorkUnit {
        WorkUnit {
            id: id.to_string(),
            description: format!("Task {}", id),
            scope: scope(owned),
            produces_json: vec![],
            produces: vec![],
            depends_on: deps.iter().map(|s| s.to_string()).collect(),
            backend: Default::default(),
            model: None,
            effort: None,
            extra: Vec::new(),
            tier: Default::default(),
            privacy: Default::default(),
            coordinator_instructions: String::new(),
            estimated_tokens: 0,
            max_retries: 1,
            timeout_secs: 3600,
            escalation_tier: None,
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

    // ── Scope validation tests ──────────────────────────────────

    #[test]
    fn test_no_overlap_clean_separation() {
        let units = vec![
            unit("a", &["src/auth/"], &[]),
            unit("b", &["src/api/"], &[]),
            unit("c", &["src/db/"], &[]),
        ];
        assert!(validate_scopes(&units, &[]).is_empty());
    }

    #[test]
    fn test_overlap_duplicate_paths() {
        let units = vec![
            unit("a", &["src/main.rs"], &[]),
            unit("b", &["src/main.rs"], &[]),
        ];
        let errors = validate_scopes(&units, &[]);
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].unit_a, "a");
        assert_eq!(errors[0].unit_b, "b");
    }

    #[test]
    fn test_overlap_prefix_containment() {
        let units = vec![
            unit("a", &["src/"], &[]),
            unit("b", &["src/auth/login.rs"], &[]),
        ];
        let errors = validate_scopes(&units, &[]);
        assert_eq!(errors.len(), 1);
    }

    #[test]
    fn test_roster_init_refine_overlap_allowed_when_group_expanded() {
        let units = vec![
            unit("claude-init", &["out/claude-conclusion-v*.md"], &[]),
            unit(
                "claude-refine",
                &["out/claude-conclusion-v*.md", "out/claude-summary-v*.md"],
                &[],
            ),
        ];
        let narrow = vec![vec!["claude-refine".to_string()]];
        assert_eq!(validate_scopes(&units, &narrow).len(), 1);
        let expanded =
            expand_loop_groups_with_roster_init(narrow, &["claude-init", "claude-refine"]);
        assert!(validate_scopes(&units, &expanded).is_empty());
    }

    fn loop_with_baseline(agent_ids: &[&str], baseline: &[&str]) -> crate::swarm::plan::LoopConfig {
        crate::swarm::plan::LoopConfig {
            agent_ids: agent_ids.iter().map(|s| s.to_string()).collect(),
            until: crate::swarm::plan::LoopUntilCondition::Agent("judge".into()),
            max_iterations: 3,
            iter_start: 1,
            strict_judge: true,
            stability: 1,
            judge_timeout_secs: 120,
            branch_chain: Default::default(),
            consensus_mode: Default::default(),
            verdict_output_dir: None,
            irreconcilable_after: 2,
            baseline_units: baseline.iter().map(|s| s.to_string()).collect(),
            on_exhausted: Default::default(),
        }
    }

    #[test]
    fn test_baseline_units_may_share_owned_paths_with_their_loop() {
        let units = vec![
            unit("a-x", &["out/a-*.md"], &[]),
            unit("a-y", &["out/a-*.md"], &[]),
        ];
        let configs = vec![loop_with_baseline(&["a-y"], &["a-x"])];
        let groups = add_baseline_units_to_loop_groups(vec![vec!["a-y".to_string()]], &configs);
        assert!(validate_scopes(&units, &groups).is_empty());
    }

    #[test]
    fn test_overlap_rejected_without_baseline_units() {
        let units = vec![
            unit("a-x", &["out/a-*.md"], &[]),
            unit("a-y", &["out/a-*.md"], &[]),
        ];
        let configs = vec![loop_with_baseline(&["a-y"], &[])];
        let groups = add_baseline_units_to_loop_groups(vec![vec!["a-y".to_string()]], &configs);
        assert_eq!(validate_scopes(&units, &groups).len(), 1);
    }

    #[test]
    fn test_overlap_allowed_within_same_loop_group() {
        let units = vec![
            unit("refactor", &["src/", "crates/"], &[]),
            unit("fix_tests", &["tests/", "src/"], &["refactor"]),
        ];
        let loop_groups = vec![vec!["refactor".to_string(), "fix_tests".to_string()]];
        assert!(validate_scopes(&units, &loop_groups).is_empty());
    }

    #[test]
    fn test_overlap_still_fails_across_loop_groups() {
        // Two loops; "a" and "c" overlap but are not in the same loop.
        let units = vec![
            unit("a", &["src/"], &[]),
            unit("b", &["src/"], &["a"]),
            unit("c", &["src/"], &[]),
        ];
        let loop_groups = vec![vec!["a".to_string(), "b".to_string()]];
        let errors = validate_scopes(&units, &loop_groups);
        assert_eq!(errors.len(), 2);
        for err in &errors {
            let pair = (err.unit_a.as_str(), err.unit_b.as_str());
            assert!(pair == ("a", "c") || pair == ("b", "c"));
        }
    }

    #[test]
    fn test_validate_backends_rejects_bare_model_name() {
        let router = TierRouter::new(TierConfig::default(), false);
        let mut bad = unit("writer", &["src/"], &[]);
        bad.model = Some("sonnet".into());
        let errors = validate_backends(&[&bad], &router);
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].unit_id, "writer");
        assert!(
            errors[0].message.to_lowercase().contains("provider")
                || errors[0].message.contains("missing"),
            "expected provider-prefix diagnostic, got: {}",
            errors[0].message
        );
    }

    #[test]
    fn test_validate_backends_accepts_canonical_specs() {
        let router = TierRouter::new(TierConfig::default(), false);
        let mut ok = unit("writer", &["src/"], &[]);
        ok.model = Some("claude:sonnet".into());
        assert!(validate_backends(&[&ok], &router).is_empty());
    }

    // ── Dependency tier tests ───────────────────────────────────

    #[test]
    fn test_linear_chain() {
        let units = vec![
            unit("a", &["src/a/"], &[]),
            unit("b", &["src/b/"], &["a"]),
            unit("c", &["src/c/"], &["b"]),
        ];
        let tiers = dependency_tiers(&units).unwrap();
        assert_eq!(tiers.len(), 3);
        assert_eq!(tiers[0], vec!["a"]);
        assert_eq!(tiers[1], vec!["b"]);
        assert_eq!(tiers[2], vec!["c"]);
    }

    #[test]
    fn test_diamond_dependency() {
        // a -> b, a -> c, b -> d, c -> d
        let units = vec![
            unit("a", &["src/a/"], &[]),
            unit("b", &["src/b/"], &["a"]),
            unit("c", &["src/c/"], &["a"]),
            unit("d", &["src/d/"], &["b", "c"]),
        ];
        let tiers = dependency_tiers(&units).unwrap();
        assert_eq!(tiers.len(), 3);
        assert!(tiers[0].contains(&"a".to_string()));
        // b and c should be in the same tier
        assert!(tiers[1].contains(&"b".to_string()));
        assert!(tiers[1].contains(&"c".to_string()));
        assert!(tiers[2].contains(&"d".to_string()));
    }

    #[test]
    fn test_no_dependencies_single_tier() {
        let units = vec![
            unit("a", &["src/a/"], &[]),
            unit("b", &["src/b/"], &[]),
            unit("c", &["src/c/"], &[]),
        ];
        let tiers = dependency_tiers(&units).unwrap();
        assert_eq!(tiers.len(), 1);
        assert_eq!(tiers[0].len(), 3);
    }

    #[test]
    fn test_cycle_detected() {
        let units = vec![
            unit("a", &["src/a/"], &["b"]),
            unit("b", &["src/b/"], &["a"]),
        ];
        let err = dependency_tiers(&units).unwrap_err();
        assert!(err.cycle.contains(&"a".to_string()));
        assert!(err.cycle.contains(&"b".to_string()));
    }
}
