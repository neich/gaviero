use chumsky::span::SimpleSpan;

pub use gaviero_core::swarm::plan::ExecutionMode;

pub type Span = SimpleSpan;

/// Top-level parsed script.
#[derive(Debug, Clone)]
pub struct Script {
    pub items: Vec<Item>,
}

/// A top-level declaration in a `.gaviero` file.
#[derive(Debug, Clone)]
pub enum Item {
    /// A `client { … }` declaration. Only model profiles may declare one;
    /// the public compile entry points reject it in scripts.
    Client(ClientDecl),
    Agent(AgentDecl),
    Workflow(WorkflowDecl),
    Prompt(PromptDecl),
    /// A top-level `vars { KEY "value" ... }` block.
    /// Keys defined here are substituted compile-time across all agents.
    Vars(Vec<VarDecl>),
    /// A top-level `tier <name> <client>` alias — a named routing label
    /// that resolves to a concrete client. See [`TierAlias`]. Profile-only,
    /// like [`Item::Client`].
    TierAlias(TierAlias),
    /// `include "path"` — splices the items of another `.gaviero` file into
    /// the current script's top-level. Resolved by `compile_file` before
    /// the compiler runs; the compiler should never observe `Include`
    /// items in a flattened script.
    Include(IncludeDecl),
}

/// A top-level `include "path"` declaration.
///
/// ```text
/// include "lib/prompts.gaviero"
/// include "../shared/prompts.gaviero"
/// ```
///
/// Path is resolved relative to the directory of the file containing this
/// `include` statement. Cycles are rejected. Includes may appear anywhere at
/// top level; their position has no semantic effect since all top-level
/// items are merged into a single namespace before compilation.
#[derive(Debug, Clone)]
pub struct IncludeDecl {
    pub path: String,
    pub path_span: Span,
    pub span: Span,
}

/// What a script-level var holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VarKind {
    #[default]
    String,
    /// `KEY file ["default"]` — the path of an existing input file.
    File,
    /// `KEY dir ["default"]` — a folder. Only changes what the SWARM form
    /// completes; at run time it is a string.
    Dir,
}

impl VarKind {
    /// The word a script uses for this type.
    pub fn keyword(self) -> &'static str {
        match self {
            VarKind::String => "string",
            VarKind::File => "file",
            VarKind::Dir => "dir",
        }
    }
}

/// One entry of a top-level `vars` block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VarDecl {
    pub name: String,
    pub kind: VarKind,
    /// `None` only for a typed `KEY file` / `KEY dir`, which the caller must
    /// supply.
    pub default: Option<String>,
}

/// Top-level `tier <name> <client-ref>` declaration of a model profile.
///
/// ```text
/// client opus  { model "claude:opus" effort high }
/// client terra { model "codex:gpt-6.1-terra" effort medium }
/// tier high   opus
/// tier medium terra
/// ```
///
/// Scripts never bind a client: an agent says `tier high`, and the run's
/// profile says which model `high` is.
#[derive(Debug, Clone)]
pub struct TierAlias {
    /// Alias name. Accepts any identifier-shaped name — conventional values
    /// are `cheap` / `expensive`, but custom names are allowed.
    pub name: String,
    pub name_span: Span,
    /// Name of a `ClientDecl` the alias resolves to.
    pub client_ref: String,
    pub client_ref_span: Span,
    pub span: Span,
    /// Index into the `sources` vec passed to `compile_ast_with_sources`.
    /// Set to 0 by the parser; updated by the include resolver when an item
    /// originates from an included file.
    #[doc(hidden)]
    pub file_id: u32,
}

/// A top-level named prompt declaration.
///
/// ```text
/// prompt refine-body #"
///     You are refining a plan for: {{PROMPT}}
///     ...write to plans/{{AGENT}}-plan-v{N+1}.md.
/// "#
/// ```
///
/// Agents reference it by name: `prompt refine-body`.
/// The `{{AGENT}}` placeholder is substituted with the referencing agent's name at
/// compile time, allowing one shared prompt to produce per-agent output paths.
#[derive(Debug, Clone)]
pub struct PromptDecl {
    pub name: String,
    pub name_span: Span,
    pub content: String,
    pub content_span: Span,
    pub span: Span,
    #[doc(hidden)]
    pub file_id: u32,
}

/// How an agent's `prompt` field is specified.
#[derive(Debug, Clone)]
pub enum PromptSource {
    /// An inline string literal: `prompt "text"` or `prompt #"text"#`.
    Inline(String),
    /// A reference to a named top-level `prompt` declaration by identifier.
    ///
    /// The `Span` points to the reference site for error reporting.
    Ref(String, Span),
}

// ── client ────────────────────────────────────────────────────────────────

/// Declares an LLM backend configuration.
///
/// ```text
/// client claude_opus {
///     tier coordinator
///     model "claude-opus-4-7"
///     effort high
///     privacy public
///     extra {
///         "thinking_budget" "8000"
///         "max_tokens"      "32768"
///     }
///     default
/// }
/// ```
///
/// `effort` is a provider-neutral string (e.g. `off`/`auto`/`low`/`medium`/`high`/
/// `xhigh`/`max`). Backends map it into their own reasoning/thinking knob and
/// ignore values they don't recognise.
///
/// `extra` is a provider-specific escape hatch: each pair is forwarded verbatim
/// to the backend, which is free to consume or ignore keys it doesn't know
/// about. Values are always strings — backends parse them into their own types.
#[derive(Debug, Clone)]
pub struct ClientDecl {
    pub name: String,
    pub name_span: Span,
    pub tier: Option<(TierLit, Span)>,
    pub model: Option<(String, Span)>,
    pub effort: Option<(String, Span)>,
    pub extra: Vec<ExtraPair>,
    pub privacy: Option<(PrivacyLit, Span)>,
    pub is_default: bool,
    pub span: Span,
    #[doc(hidden)]
    pub file_id: u32,
}

/// A single `key value` pair inside a client's `extra { ... }` block.
///
/// Key spans are carried so the compiler can emit well-located diagnostics
/// when two pairs declare the same key.
#[derive(Debug, Clone)]
pub struct ExtraPair {
    pub key: String,
    pub key_span: Span,
    pub value: String,
    pub value_span: Span,
}

// ── agent ─────────────────────────────────────────────────────────────────

/// Declares a work unit (one agent task).
///
/// ```text
/// agent researcher {
///     description "Research the codebase"
///     tier high
///     scope { owned ["docs/"] read_only ["src/**"] }
///     prompt #" ... "#
///     depends_on [other_agent]
///     max_retries 2
/// }
/// ```
#[derive(Debug, Clone)]
pub struct AgentDecl {
    pub name: String,
    pub name_span: Span,
    pub description: Option<(String, Span)>,
    /// The agent's default `tier <name>`, a tier of the run's model profile.
    /// Required: the compiler rejects an agent without one. A workflow's
    /// `tiers { }` block, `--tier`, or a list item's `tier` replace it before
    /// compilation.
    pub tier_ref: Option<(String, Span)>,
    pub scope: Option<ScopeBlock>,
    pub depends_on: Option<(Vec<(String, Span)>, Span)>,
    /// Exact artefact paths this agent must have written when its turn ends.
    ///
    /// Unlike `scope.owned` these are literal paths, not globs, and they may
    /// carry `{{ITER}}` — the runtime substitutes the iteration before
    /// checking. Declaring them turns "the agent completed" into "the agent
    /// delivered": a loop pass in which any declared path is missing or empty
    /// aborts the run instead of handing an incomplete panel to the judge.
    /// Empty means no contract, and the runtime falls back to detecting
    /// whether the agent's owned files changed at all.
    pub produces: Vec<String>,
    /// Paths declared with `produces json [...]` (also in `produces`): the
    /// runtime additionally requires them to parse as JSON.
    pub produces_json: Vec<String>,
    pub prompt: Option<(PromptSource, Span)>,
    pub max_retries: Option<(u8, Span)>,
    /// Wall-clock budget for one dispatch of this agent, in seconds.
    /// `Some(0)` disables the bound; `None` takes the runtime default
    /// ([`gaviero_core::swarm::models::DEFAULT_AGENT_TIMEOUT_SECS`]).
    ///
    /// This is what makes a run finite: provider sessions only give up when
    /// their subprocess exits, so a wedged-but-alive CLI otherwise hangs the
    /// whole workflow with no upper bound.
    pub timeout_secs: Option<(u64, Span)>,
    pub memory: Option<MemoryBlock>,
    pub context: Option<ContextBlock>,
    /// Per-agent compile-time substitution variables.
    /// Override script-level vars; cannot shadow built-ins (PROMPT, AGENT).
    pub vars: Vec<(String, String)>,
    /// Values injected per list item by `for` / roster expansion (keys like
    /// `t.id` or `REVIEWER_ID`); substituted before every other var layer, so
    /// placeholders inside these values still get agent / CLI / script vars.
    pub item_vars: Vec<(String, String)>,
    /// Extra tools requested for this agent on top of the runner's default
    /// read-only set (`Read, Glob, Grep, Write, Edit, MultiEdit`). Names are
    /// passed verbatim to the backend via `--allowedTools`. The backend
    /// rejects unknown names, so the DSL stores raw strings.
    ///
    /// Opting into `Bash` (or any other shell-capable tool) bypasses the
    /// write-gate's guarantees — use sparingly, only for agents that truly
    /// need to run `cargo check` / `cargo test` / etc.
    pub tools: Vec<String>,
    /// When true, this agent is a roster expansion template only — not executed
    /// unless cloned for each `reviewers` entry in a `loop {}` block.
    pub template: bool,
    pub span: Span,
    #[doc(hidden)]
    pub file_id: u32,
}

/// One item of a list param or `reviewers [ { id "…" tier <name> } … ]`
/// roster.
#[derive(Debug, Clone)]
pub struct ReviewerEntry {
    pub id: String,
    pub id_span: Span,
    /// `tier <name>`: the clone made for this item runs on that tier instead
    /// of its body agent's. `None` keeps the body agent's tier.
    pub tier: Option<(String, Span)>,
    /// Free `<ident> "<string>"` fields, in source order (list params used by
    /// `for`; exposed as `{{<var>.<name>}}`).
    pub fields: Vec<(String, String, Span)>,
    pub span: Span,
}

/// Where a `loop { reviewers ... }` field gets its roster.
#[derive(Debug, Clone)]
pub enum ReviewerSource {
    /// No `reviewers` field present; the loop runs only its `agents` list.
    None,
    /// A literal list of reviewer entries in the script.
    Literal(Vec<ReviewerEntry>),
    /// A bare identifier reference to a workflow `param <name>` declaration.
    /// Resolved at compile time against CLI `--param` overrides and the
    /// workflow's default (if any). Missing required params → compile error.
    ParamRef(String, Span),
}

impl ReviewerSource {
    pub fn is_none(&self) -> bool {
        matches!(self, ReviewerSource::None)
    }
}

/// Explicit shape of a workflow `param` when the author writes a default.
#[derive(Debug, Clone)]
pub enum ParamShape {
    /// `param <name> [ { id "a" tier high ... } ]`
    Roster(Vec<ReviewerEntry>),
}

/// A param's resolved kind. Params are lists; models are chosen by tiers
/// alone, so there is no model-valued param.
#[derive(Debug, Clone)]
pub enum ParamKind {
    /// The in-script default, if any.
    Roster(Option<Vec<ReviewerEntry>>),
}

/// A workflow-level list parameter, iterated by `for` or `reviewers`.
///
/// ```text
/// param roster [ { id "a" tier high } { id "b" tier high-codex } ]
/// param roster                                   // required (CLI --param)
/// ```
#[derive(Debug, Clone)]
pub struct ParamDecl {
    pub name: String,
    pub name_span: Span,
    /// `None` for a bare `param <name>`, whose value comes from `--param`.
    pub shape: Option<ParamShape>,
    pub span: Span,
}

/// One line of a workflow's `tiers { <agent> <tier> … }` block: run `agent`
/// on `tier` instead of the tier it declares.
#[derive(Debug, Clone)]
pub struct AgentTier {
    pub agent: String,
    pub agent_span: Span,
    pub tier: String,
    pub tier_span: Span,
}

/// How a consensus loop treats judge verdicts and whether a judge runs at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConsensusModeLit {
    /// Only `pass` ends the loop early (after `stability` consecutive passes).
    #[default]
    Strict,
    /// `pass` or `partial` ends the loop early.
    PartialOk,
    /// No judge invocations; run through `max_iterations` only.
    Explore,
}

/// What a loop that ends without passing does to the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OnExhaustedLit {
    /// The run fails; its files stay and later steps still run.
    #[default]
    Fail,
    /// The loop is meant to stop at its limit; the run can still succeed.
    Accept,
}

/// The `context { ... }` block inside an agent declaration.
///
/// Explicit graph queries injected into the agent's prompt context.
///
/// ```text
/// context {
///     callers_of ["src/auth/session.rs"]
///     tests_for  ["src/auth/"]
///     depth      2
/// }
/// ```
#[derive(Debug, Clone)]
pub struct ContextBlock {
    /// Files whose callers should be included in context.
    pub callers_of: Vec<String>,
    /// Paths whose test files should be included in context.
    pub tests_for: Vec<String>,
    /// BFS depth limit for graph traversal (default: 2).
    pub depth: Option<(u32, Span)>,
    pub span: Span,
}

/// The `scope { ... }` block inside an agent declaration.
#[derive(Debug, Clone)]
pub struct ScopeBlock {
    pub owned: Vec<String>,
    pub read_only: Vec<String>,
    /// When true, automatically expand `read_only` with blast-radius files
    /// computed from the code knowledge graph.
    pub impact_scope: Option<(bool, Span)>,
    pub span: Span,
}

/// The `memory { ... }` block inside an agent or workflow declaration.
///
/// Controls per-agent memory namespace routing, importance weighting, and
/// automatic staleness invalidation before the agent runs.
///
/// ```text
/// memory {
///     read_ns            ["prior-audits" "shared"]
///     write_ns           "scan-findings"
///     importance         0.9
///     staleness_sources  ["src/"]
/// }
/// ```
#[derive(Debug, Clone)]
pub struct MemoryBlock {
    /// Namespaces to search when building this agent's memory context.
    /// Additive-merged with any workflow-level `read_ns`.
    pub read_ns: Vec<String>,
    /// Namespace to write this agent's results into.
    /// Overrides any workflow-level `write_ns`.
    pub write_ns: Option<String>,
    /// Retrieval importance weight for memories written by this agent (0.0–1.0).
    /// Agent-only; no workflow-level default. `None` → store default (0.5).
    pub importance: Option<f32>,
    /// Relative paths (from workspace root) whose file hashes are checked for
    /// staleness before this agent runs. Agent-only.
    pub staleness_sources: Vec<String>,
    /// Custom semantic search query. When `Some`, replaces the agent's
    /// `description` as the memory search query. Supports `{{PROMPT}}`.
    pub read_query: Option<(String, Span)>,
    /// Custom search result limit. Overrides the default of 5.
    pub read_limit: Option<(usize, Span)>,
    /// Template for the content written to memory after agent completes.
    /// Supports `{{SUMMARY}}`, `{{FILES}}`, `{{AGENT}}`, `{{DESCRIPTION}}`.
    pub write_content: Option<(String, Span)>,
    pub span: Span,
}

// ── iteration literals ────────────────────────────────────────────────────

/// Parsed strategy literal in a `workflow` block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StrategyLit {
    SinglePass,
    Refine,
    /// `best_of_N` where N is parsed from an identifier like `best_of_3`. The
    /// compiler refuses 0 and more than `MAX_BEST_OF`.
    BestOfN(u32),
}

/// The `verify { ... }` block inside a `workflow` declaration.
#[derive(Debug, Clone)]
pub struct VerifyBlock {
    pub compile: bool,
    pub clippy: bool,
    pub test: bool,
    /// When true, run only tests affected by the blast radius of modified files.
    pub impact_tests: bool,
    pub span: Span,
}

// ── loop / step items ────────────────────────────────────────────────────

/// A single step in a workflow's `steps [...]` list.
#[derive(Debug, Clone)]
pub enum StepItem {
    /// A reference to a named agent.
    Agent(String, Span),
    /// An explicit loop over a sequence of agents.
    Loop(LoopBlock),
    /// `for <var> in <list> parallel|sequential { … }` — expanded into
    /// per-item agent clones before compilation.
    For(ForBlock),
}

/// How the clones of a `for` block relate to each other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForMode {
    /// Clones run concurrently (no inter-item dependencies).
    Parallel,
    /// Item k's clones depend on item k−1's; `{{<var>.prev}}` names it.
    Sequential,
}

/// `for <var> in <list-param> parallel|sequential { <agent>+ [peer_template "…"] }`
///
/// ```text
/// for t in topics parallel {
///     analyst
///     peer_template #"- {{OUT_DIR}}/{{peer}}-notes.md"#
/// }
/// ```
///
/// Expanded by `for_loops::expand_for_blocks` into one clone per item and
/// body agent, named `<item-id>-<agent>`.
#[derive(Debug, Clone)]
pub struct ForBlock {
    pub var: String,
    pub var_span: Span,
    pub list: String,
    pub list_span: Span,
    pub mode: ForMode,
    pub mode_span: Span,
    pub agents: Vec<(String, Span)>,
    pub peer_template: Option<(String, Span)>,
    /// `for <var> in json "<path>" …` — the list is read from this JSON file
    /// at run time instead of a list param. When set, `list` holds the
    /// literal `"json"`. The block is not cloned at compile time: its single
    /// body agent compiles as a template and the runtime materialises one
    /// clone per item (`gaviero_core::swarm::plan::RuntimeForOp`).
    pub json_source: Option<(String, Span)>,
    /// `max <N>` after the mode: cap on runtime items (json source only).
    pub max_items: Option<(u32, Span)>,
    pub span: Span,
}

/// Exit condition for a `loop` block.
#[derive(Debug, Clone)]
pub enum UntilCondition {
    /// Reuses the verify grammar: `{ compile true test true clippy false }`.
    Verify(VerifyBlock),
    /// A named agent that acts as a judge — returns pass/fail.
    Agent(String, Span),
    /// A shell command — exit code 0 means condition met.
    Command(String, Span),
    /// `until <cond> and <cond> …` — every sub-condition must pass.
    ///
    /// Always flattened: `a and b and c` is one `All` of three, never
    /// nested. At most one `Agent` may appear inside, which the compiler
    /// enforces.
    All(Vec<UntilCondition>, Span),
}

impl UntilCondition {
    /// Every judge agent named by this condition, with its span.
    ///
    /// Returns more than one only for a malformed `All`, which is
    /// exactly the case the compiler needs to diagnose.
    pub fn agents(&self) -> Vec<(&String, &Span)> {
        match self {
            Self::Agent(name, span) => vec![(name, span)],
            Self::All(conditions, _) => conditions.iter().flat_map(Self::agents).collect(),
            _ => Vec::new(),
        }
    }
}

/// How successive iterations of a `loop {}` block relate to each other in
/// terms of git branches and worktree HEAD.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchChainLit {
    /// Default — each iteration runs in a worktree provisioned from the
    /// workflow's pre-swarm HEAD; the branch is reused (`gaviero/{id}`)
    /// and overwritten each iteration. Suitable for loops whose agents
    /// only write artifacts in non-tracked / non-source paths
    /// (`phased_plan`, `plan_refinement`).
    None,
    /// Each iteration's worktree HEAD is the previous iteration's last
    /// committed branch tip; iterations get distinct branch names of the
    /// form `gaviero/{id}-iter{N}`. Source-mutating loops MUST use this
    /// mode — otherwise prior iterations' edits are wiped on each
    /// re-provision. Final state: the chain `iter-1 ← iter-2 ← … ← iter-N`
    /// remains in the repository's refs after the workflow exits; merge
    /// is intentionally skipped so the chain is the deliverable.
    Stacked,
}

/// The `loop { ... }` block inside a workflow's `steps` list.
///
/// ```text
/// loop {
///     agents [implement verify]
///     max_iterations 5
///     iter_start 2
///     until { compile true test true }
/// }
/// ```
#[derive(Debug, Clone)]
pub struct LoopBlock {
    /// Agents to execute each iteration, in order.
    pub agents: Vec<(String, Span)>,
    /// Termination condition.
    pub until: UntilCondition,
    /// Hard upper bound on iterations.
    pub max_iterations: u32,
    /// Absolute value of `{{ITER}}` on the first loop pass.
    /// Subsequent passes increment by 1. Defaults to 1.
    pub iter_start: u32,
    /// Require K consecutive PASS verdicts from the judge before exiting.
    /// Defaults to 1 (single PASS exits, matching legacy behaviour).
    /// Only meaningful for `until agent <name>`.
    pub stability: u32,
    /// Hard timeout for each judge invocation, in seconds. 0 = disabled.
    /// Only meaningful for `until agent <name>`.
    pub judge_timeout_secs: u32,
    /// Stop the loop once the judge reports the same blocking disagreement
    /// this many consecutive times (default 2; `0` disables). The mirror of
    /// `stability` on the failure side.
    pub irreconcilable_after: u32,
    /// When `true` (default), unparseable judge output is treated as a hard
    /// failure; when `false`, legacy silent-FAIL behaviour.
    pub strict_judge: bool,
    /// How iterations relate to each other in git terms. See
    /// [`BranchChainLit`] for the semantics. Defaults to `None` (the
    /// legacy reset-each-iteration behaviour).
    pub branch_chain: BranchChainLit,
    /// Roster of reviewers. When non-`None` the compiler expands
    /// `template_init` / `template_refine` into per-id agents. A literal
    /// list lives in the script; a `ParamRef` resolves at compile time
    /// against the workflow's `param` declarations and CLI overrides.
    pub reviewers: ReviewerSource,
    /// Template agent name for the independent first pass.
    pub template_init: Option<(String, Span)>,
    /// Template agent name for each refinement iteration.
    pub template_refine: Option<(String, Span)>,
    /// `for … parallel { … }` blocks inside the loop. Expansion appends their
    /// clones to `agents` and clears this list.
    pub fors: Vec<ForBlock>,
    /// Units that form this loop's baseline pass: clones of top-level `for`
    /// steps before the loop that iterate the same list. Filled by expansion;
    /// emitted as `LoopConfig::baseline_units`.
    pub baseline_units: Vec<String>,
    pub consensus_mode: ConsensusModeLit,
    /// `on_exhausted fail|accept`: whether the run fails when the loop ends
    /// without passing. Defaults to `fail`.
    pub on_exhausted: OnExhaustedLit,
    pub span: Span,
}

// ── workflow ──────────────────────────────────────────────────────────────

/// A workflow-level `pattern <kind> { ... }` sugar block.
///
/// Currently only [`PatternDecl::MapReduce`] is supported. Consensus-style
/// multi-reviewer workflows use existing `loop { reviewers ... }` (see
/// `examples/generic_consensus.gaviero`) — there is no `pattern consensus` sugar.
#[derive(Debug, Clone)]
pub enum PatternDecl {
    /// After `discover` succeeds, fan out workers from a SpawnManifest, then
    /// continue to `reduce` (which should `depends_on` the discover agent).
    ///
    /// ```text
    /// pattern map_reduce {
    ///     discover discoverer
    ///     reduce   aggregator
    ///     max_spawn 8
    /// }
    /// ```
    MapReduce(MapReducePattern),
}

/// Fields for `pattern map_reduce { ... }`.
#[derive(Debug, Clone)]
pub struct MapReducePattern {
    /// Agent that writes `spawn_manifest.json` / posts the SpawnManifest.
    pub discover: (String, Span),
    /// Downstream agent that waits on discover (and thus on the fan-out wave).
    pub reduce: (String, Span),
    /// Cap on materialized workers. When omitted, core's `DEFAULT_MAX_SPAWN`.
    pub max_spawn: Option<(u32, Span)>,
    pub span: Span,
}

/// Declares an optional execution plan (ordered steps, concurrency cap).
///
/// ```text
/// workflow feature_dev {
///     steps [
///         researcher
///         loop {
///             agents [implementer verifier]
///             max_iterations 5
///             until { compile true test true }
///         }
///     ]
///     max_parallel 2
///     strategy refine
/// }
/// ```
#[derive(Debug, Clone)]
pub struct WorkflowDecl {
    pub name: String,
    pub name_span: Span,
    pub steps: Option<(Vec<StepItem>, Span)>,
    pub max_parallel: Option<(usize, Span)>,
    /// `execution repo` (default) or `execution document`.
    pub execution: Option<(ExecutionMode, Span)>,
    pub memory: Option<MemoryBlock>,
    pub strategy: Option<(StrategyLit, Span)>,
    pub test_first: Option<(bool, Span)>,
    pub max_retries: Option<(u32, Span)>,
    pub attempts: Option<(u32, Span)>,
    pub escalate_after: Option<(u32, Span)>,
    pub verify: Option<VerifyBlock>,
    /// Workflow-level parameter declarations. Resolved at compile time via
    /// CLI `--param NAME=VALUE` overrides; required when no default present.
    pub params: Vec<ParamDecl>,
    /// `tiers { <agent> <tier> … }` — agents that run on another tier than
    /// the one they declare in this workflow. `--tier agent=tier` overrides
    /// entries of this block.
    pub tiers: Vec<AgentTier>,
    /// Optional pattern sugar (`pattern map_reduce { ... }`). Expanded into
    /// `CompiledPlan.fanout_ops` at compile time.
    pub pattern: Option<PatternDecl>,
    /// `for … in json` blocks, recorded by `for` expansion (which replaces
    /// each with a plain step / loop agent naming its body agent). Always
    /// empty straight out of the parser. Emitted as
    /// `CompiledPlan::runtime_fors`.
    pub runtime_fors: Vec<RuntimeForDecl>,
    /// `budget { wall "<dur>" usd <n> }` — run limits (see [`BudgetBlock`]).
    pub budget: Option<BudgetBlock>,
    pub span: Span,
    #[doc(hidden)]
    pub file_id: u32,
}

/// The workflow-level `budget { wall "8h" usd 40 }` block.
///
/// Values are kept as written; the compiler validates them (a duration is
/// `<digits>[s|m|h]`, `usd` must be positive, at least one field is set) so
/// the diagnostics carry their own text and span. A repeated field keeps its
/// first value, like every other workflow field.
#[derive(Debug, Clone)]
pub struct BudgetBlock {
    pub wall: Option<(String, Span)>,
    pub usd: Option<(f64, Span)>,
    pub span: Span,
}

/// One `for <var> in json "<path>" parallel [max <N>] { <agent> }` block
/// after expansion: the body agent compiles as a template unit and the
/// runtime clones it once per item of the JSON list.
#[derive(Debug, Clone)]
pub struct RuntimeForDecl {
    pub var: String,
    pub agent: String,
    /// Path as written (compile-time vars are substituted by the compiler;
    /// `{{ITER}}` / `{{PREV_ITER}}` survive to the runtime).
    pub source: String,
    pub max_items: Option<u32>,
    pub span: Span,
}

// ── value literals ────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TierLit {
    // New canonical values
    Cheap,
    Expensive,
    // Deprecated aliases (kept for backward compat — map to Cheap/Expensive in compiler)
    Coordinator,
    Reasoning,
    Execution,
    Mechanical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivacyLit {
    Public,
    LocalOnly,
}
