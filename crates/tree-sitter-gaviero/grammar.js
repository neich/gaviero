/// <reference types="tree-sitter-cli/dsl" />

module.exports = grammar({
  name: "gaviero",

  extras: ($) => [/\s/, $.comment],

  rules: {
    source_file: ($) => repeat($._definition),

    _definition: ($) =>
      choice(
        $.include_declaration,
        $.client_declaration,
        $.agent_declaration,
        $.workflow_declaration,
        $.prompt_declaration,
        $.tier_alias_declaration,
        $.vars_block,
      ),

    // ── Include ──────────────────────────────────────────────────
    // include "path/to/lib.gaviero"
    // Path is resolved relative to the including file's directory by the
    // gaviero-dsl resolver. Cycle detection happens at compile time.
    include_declaration: ($) =>
      seq("include", $._string_value),

    // ── Comments ─────────────────────────────────────────────────
    comment: (_) => token(seq("//", /.*/)),

    // ── Client ───────────────────────────────────────────────────
    // Model profiles only (`.gaviero/dsl/profiles/*.gaviero`); gaviero-dsl
    // rejects a client in a script. Parsed everywhere so profiles highlight
    // and the compiler, not the grammar, explains the rule.
    client_declaration: ($) =>
      seq("client", $.identifier, "{", repeat($.client_field), "}"),

    client_field: ($) =>
      choice(
        seq("tier", $.tier_value),
        seq("model", $._string_value),
        seq("effort", $._effort_value),
        seq("privacy", $.privacy_value),
        $.extra_block,
        "default",
      ),

    _effort_value: ($) =>
      choice($._string_value, $.identifier, $.tier_value),

    // ── Extra block: `extra { (ident | str) str ... }` ───────────
    extra_block: ($) =>
      seq("extra", "{", repeat($.extra_pair), "}"),

    extra_pair: ($) =>
      seq(choice($.identifier, $._string_value), $._string_value),

    // ── Vars block: `vars { IDENT "value" ... }` ─────────────────
    // Used at top-level and inside agent declarations.
    vars_block: ($) =>
      seq("vars", "{", repeat($.vars_pair), "}"),

    // `KEY "value"`, or a typed top-level input: `KEY file|dir ["default"]`.
    vars_pair: ($) =>
      choice(
        seq($.identifier, $._string_value),
        seq($.identifier, $.var_type, optional($._string_value)),
      ),

    var_type: ($) => choice("file", "dir"),

    // ── Top-level tier alias: `tier <name> <client-ref>` ─────────
    // A model profile's tier → client mapping (profile-only, like `client`).
    tier_alias_declaration: ($) =>
      seq("tier", $.tier_alias_name, $.identifier),

    tier_alias_name: ($) =>
      choice(
        $.identifier,
        "cheap",
        "expensive",
        "coordinator",
        "reasoning",
        "execution",
        "mechanical",
      ),

    // ── Top-level prompt declaration: `prompt <name> <string>` ───
    prompt_declaration: ($) =>
      seq("prompt", $.identifier, $._string_value),

    // ── Agent ────────────────────────────────────────────────────
    agent_declaration: ($) =>
      seq("agent", $.identifier, "{", repeat($.agent_field), "}"),

    agent_field: ($) =>
      choice(
        seq("description", $._string_value),
        // The agent's default tier; a profile says which model it is.
        seq("tier", $.tier_alias_name),
        $.scope_block,
        seq("depends_on", $.identifier_list),
        seq("produces", optional("json"), $.string_list),
        seq("prompt", choice($._string_value, $.identifier)),
        seq("max_retries", $.integer),
        seq("timeout", $.integer),
        $.memory_block,
        $.context_block,
        $.vars_block,
        seq("tools", $.string_list),
        seq("template", $.boolean),
      ),

    // ── Scope block ──────────────────────────────────────────────
    scope_block: ($) =>
      seq("scope", "{", repeat($.scope_field), "}"),

    scope_field: ($) =>
      choice(
        seq("owned", $.string_list),
        seq("read_only", $.string_list),
        seq("impact_scope", $.boolean)
      ),

    // ── Memory block ─────────────────────────────────────────────
    memory_block: ($) =>
      seq("memory", "{", repeat($.memory_field), "}"),

    memory_field: ($) =>
      choice(
        seq("read_ns", $.string_list),
        seq("write_ns", $._string_value),
        seq("importance", $.float),
        seq("staleness_sources", $.string_list),
        seq("read_query", $._string_value),
        seq("read_limit", $.integer),
        seq("write_content", $._string_value)
      ),

    // ── Verify block ─────────────────────────────────────────────
    verify_block: ($) =>
      seq("verify", "{", repeat($.verify_field), "}"),

    verify_field: ($) =>
      choice(
        seq("compile", $.boolean),
        seq("clippy", $.boolean),
        seq("test", $.boolean),
        seq("impact_tests", $.boolean)
      ),

    // ── Context block ────────────────────────────────────────────
    context_block: ($) =>
      seq("context", "{", repeat($.context_field), "}"),

    context_field: ($) =>
      choice(
        seq("callers_of", $.string_list),
        seq("tests_for", $.string_list),
        seq("depth", $.integer)
      ),

    // ── Loop block ───────────────────────────────────────────────
    loop_block: ($) =>
      seq("loop", "{", repeat($.loop_field), "}"),

    loop_field: ($) =>
      choice(
        seq("agents", $.identifier_list),
        // `for t in list parallel { … }` inside a loop (parallel only; the
        // compiler rejects `sequential` here).
        $.for_block,
        // `reviewers` accepts either a literal list (anonymous roster) or
        // a bare identifier that names a workflow `param` declaration.
        seq("reviewers", choice($.reviewer_list, $.identifier)),
        seq("template_init", $.identifier),
        seq("template_refine", $.identifier),
        seq("consensus_mode", $.consensus_mode_value),
        $.until_clause,
        seq("max_iterations", $.integer),
        seq("iter_start", $.integer),
        seq("stability", $.integer),
        seq("judge_timeout", $.integer),
        seq("irreconcilable_after", $.integer),
        seq("strict_judge", $.boolean),
        seq("branch_chain", $.branch_chain_value),
        seq("on_exhausted", $.on_exhausted_value),
      ),

    reviewer_list: ($) => seq("[", repeat1($.reviewer_entry), "]"),

    reviewer_entry: ($) =>
      seq("{", repeat1($.reviewer_field), "}"),

    reviewer_field: ($) =>
      choice(
        seq("id", $._string_value),
        // The tier this item's clone runs on instead of its agent's.
        seq("tier", $.tier_alias_name),
        // Free `<ident> "<string>"` field of a list param (`{{t.<ident>}}`).
        seq($.identifier, $._string_value),
      ),

    // ── For block ────────────────────────────────────────────────
    // `for <var> in <list-param> parallel|sequential { <agent>+ [peer_template "…"] }`
    // `for <var> in json "<path>" parallel [max <n>] { <agent> }` — runtime list.
    for_block: ($) =>
      seq(
        "for",
        $.identifier,
        "in",
        choice($.identifier, $.for_json_source),
        $.for_mode,
        optional(seq("max", $.integer)),
        "{",
        repeat1(choice($.identifier, $.peer_template)),
        "}",
      ),

    for_mode: (_) => choice("parallel", "sequential"),

    for_json_source: ($) => seq("json", $._string_value),

    peer_template: ($) => seq("peer_template", $._string_value),

    consensus_mode_value: (_) =>
      choice("strict", "partial_ok", "explore"),

    branch_chain_value: (_) => choice("stacked", "none"),

    on_exhausted_value: (_) => choice("fail", "accept"),

    // ── Until clause (3 variants) ────────────────────────────────
    // `until <cond> and <cond> …` — every condition must pass.
    until_clause: ($) =>
      seq("until", $._until_condition, repeat(seq("and", $._until_condition))),

    _until_condition: ($) =>
      choice($.until_verify, $.until_agent, $.until_command),

    until_verify: ($) => seq("{", repeat($.verify_field), "}"),

    until_agent: ($) => seq("agent", $.identifier),

    until_command: ($) => seq("command", $._string_value),

    // ── Workflow ─────────────────────────────────────────────────
    workflow_declaration: ($) =>
      seq("workflow", $.identifier, "{", repeat($.workflow_field), "}"),

    workflow_field: ($) =>
      choice(
        seq("steps", $.step_list),
        seq("max_parallel", $.integer),
        seq("execution_mode", $.execution_mode_value),
        $.memory_block,
        seq("strategy", $.strategy_value),
        seq("test_first", $.boolean),
        seq("max_retries", $.integer),
        seq("attempts", $.integer),
        seq("escalate_after", $.integer),
        $.verify_block,
        $.param_declaration,
        $.tiers_block,
        $.pattern_block,
        $.budget_block,
      ),

    // `tiers { <agent> <tier> … }` — agents that run on another tier than
    // the one they declare, in this workflow.
    tiers_block: ($) => seq("tiers", "{", repeat($.agent_tier), "}"),

    agent_tier: ($) => seq($.identifier, $.tier_alias_name),

    // `budget { wall "8h" usd 40 }`
    budget_block: ($) => seq("budget", "{", repeat($.budget_field), "}"),

    budget_field: ($) =>
      choice(
        seq("wall", $._string_value),
        seq("usd", choice($.float, $.integer)),
      ),

    // `pattern map_reduce { discover <agent> reduce <agent> max_spawn <n> }`
    pattern_block: ($) =>
      seq("pattern", $.identifier, "{", repeat($.map_reduce_field), "}"),

    map_reduce_field: ($) =>
      choice(
        seq("discover", $.identifier),
        seq("reduce", $.identifier),
        seq("max_spawn", $.integer),
      ),

    // `param <name> [ <reviewer_entry>* ]` — a list param with its default.
    // `param <name>`                      — the CLI supplies `--param <name>=...`.
    param_declaration: ($) =>
      seq("param", $.identifier, optional($.reviewer_list)),

    // ── Step list (identifiers + loop blocks + for blocks) ───────
    step_list: ($) =>
      seq("[", repeat(choice($.loop_block, $.for_block, $.identifier)), "]"),

    // ── Lists ────────────────────────────────────────────────────
    string_list: ($) => seq("[", repeat($._string_value), "]"),

    identifier_list: ($) => seq("[", repeat($.identifier), "]"),

    // ── Values ───────────────────────────────────────────────────
    tier_value: (_) =>
      choice(
        "cheap",
        "expensive",
        "coordinator",
        "reasoning",
        "execution",
        "mechanical"
      ),

    privacy_value: (_) => choice("public", "local_only"),

    strategy_value: ($) => choice("single_pass", "refine", $.identifier),

    execution_mode_value: (_) => choice("repo", "document"),

    boolean: (_) => choice("true", "false"),

    // ── Literals ─────────────────────────────────────────────────
    _string_value: ($) => choice($.string, $.raw_string),

    string: (_) =>
      token(seq('"', repeat(choice(/[^"\\]/, /\\./)), '"')),

    // Raw string: #"..."#
    raw_string: (_) =>
      token(
        seq(
          "#\"",
          repeat(choice(/[^"\n]/, /\n/, seq("\"", /[^#\n]/), seq("\"", /\n/))),
          "\"#"
        )
      ),

    float: (_) => token(/[0-9]+\.[0-9]+/),

    integer: (_) => token(/[0-9]+/),

    identifier: (_) => token(/[a-zA-Z_][a-zA-Z0-9_-]*/),
  },
});
