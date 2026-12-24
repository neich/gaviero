use chumsky::input::ValueInput;
use chumsky::prelude::*;
use miette::NamedSource;

use crate::ast::*;
use crate::error::DslError;
use crate::lexer::Token;

// ── Internal field enums (defined inside parser functions) ─────────────────

#[derive(Debug)]
enum ClientField {
    Tier(TierLit, Span),
    Model(String, Span),
    Effort(String, Span),
    Extra(Vec<ExtraPair>),
    Privacy(PrivacyLit, Span),
    Default,
}

#[derive(Debug)]
enum AgentField {
    Description(String, Span),
    TierRef(String, Span),
    Scope(ScopeBlock),
    DependsOn(Vec<(String, Span)>, Span),
    /// `produces [...]` or `produces json [...]` (the bool).
    Produces(Vec<String>, bool),
    Prompt(PromptSource, Span),
    MaxRetries(u8, Span),
    Timeout(u64, Span),
    Memory(MemoryBlock),
    Context(ContextBlock),
    Vars(Vec<(String, String)>),
    Tools(Vec<String>),
    Template(bool),
}

#[derive(Debug)]
enum ContextField {
    CallersOf(Vec<String>),
    TestsFor(Vec<String>),
    Depth(u32),
}

#[derive(Debug)]
enum ScopeField {
    Owned(Vec<String>),
    ReadOnly(Vec<String>),
    ImpactScope(bool),
}

#[derive(Debug)]
enum WorkflowField {
    Steps(Vec<StepItem>, Span),
    MaxParallel(usize, Span),
    Execution(gaviero_core::swarm::plan::ExecutionMode, Span),
    Memory(MemoryBlock),
    Strategy(StrategyLit, Span),
    TestFirst(bool, Span),
    MaxRetries(u32, Span),
    Attempts(u32, Span),
    EscalateAfter(u32, Span),
    Verify(VerifyBlock),
    Param(ParamDecl),
    Tiers(Vec<AgentTier>),
    Pattern(PatternDecl),
    Budget(BudgetBlock),
}

#[derive(Debug)]
enum BudgetField {
    Wall(String, Span),
    Usd(f64, Span),
}

#[derive(Debug)]
enum MapReduceField {
    Discover(String, Span),
    Reduce(String, Span),
    MaxSpawn(u32, Span),
}

#[derive(Debug)]
enum VerifyField {
    Compile(bool),
    Clippy(bool),
    Test(bool),
    ImpactTests(bool),
}

#[derive(Debug)]
enum LoopField {
    Agents(Vec<(String, Span)>),
    Until(UntilCondition),
    MaxIterations(u32),
    IterStart(u32),
    Stability(u32),
    JudgeTimeout(u32),
    IrreconcilableAfter(u32),
    StrictJudge(bool),
    BranchChain(BranchChainLit),
    Reviewers(ReviewerSource),
    TemplateInit(String, Span),
    TemplateRefine(String, Span),
    ConsensusMode(ConsensusModeLit),
    OnExhausted(OnExhaustedLit),
    For(Box<ForBlock>),
}

#[derive(Debug, Clone)]
enum ForItem {
    Agent(String, Span),
    PeerTemplate(String, Span),
}

#[derive(Debug)]
enum ReviewerField {
    Id(String, Span),
    Tier(String, Span),
    /// Free `<ident> "<string>"` field of a list-param entry.
    Free(String, String, Span),
}

#[derive(Debug)]
enum MemoryField {
    ReadNs(Vec<String>),
    WriteNs(String),
    Importance(f32),
    StalenessSources(Vec<String>),
    ReadQuery(String),
    ReadLimit(usize),
    WriteContent(String),
}

// ── Parser builder ─────────────────────────────────────────────────────────

/// `[ { id "…" [tier <name>] [<ident> "<string>"]* } … ]` — the
/// list-param / roster literal. Shared by the script parser and
/// [`parse_list_literal`] (the `--param NAME=[…]` CLI form).
fn list_entries_parser<'src, I>()
-> impl Parser<'src, I, Vec<ReviewerEntry>, extra::Err<Rich<'src, Token, Span>>> + Clone
where
    I: ValueInput<'src, Token = Token, Span = Span>,
{
    let string = select! {
        Token::Str(s)    => s,
        Token::RawStr(s) => s,
    };
    let kw_id = select! { Token::Ident(s) if s == "id" => () };
    // A tier name, as after an agent's `tier`.
    let tier_name = select! {
        Token::Ident(s)        => s,
        Token::TierCheap       => "cheap".to_owned(),
        Token::TierExpensive   => "expensive".to_owned(),
        Token::TierCoordinator => "coordinator".to_owned(),
        Token::TierReasoning   => "reasoning".to_owned(),
        Token::TierExecution   => "execution".to_owned(),
        Token::TierMechanical  => "mechanical".to_owned(),
    };
    let reviewer_field = choice((
        kw_id
            .ignore_then(string.map_with(|v, e| (v, e.span())))
            .map(|(v, s)| ReviewerField::Id(v, s)),
        just(Token::KwTier)
            .ignore_then(tier_name.map_with(|v, e| (v, e.span())))
            .map(|(v, s)| ReviewerField::Tier(v, s)),
        // Free fields come last so `id` keeps its own meaning. Duplicates are
        // kept (in order) for the `for` expansion to report.
        select! { Token::Ident(s) => s }
            .then(string)
            .map_with(|(k, v), e| ReviewerField::Free(k, v, e.span())),
    ));
    let reviewer_entry = reviewer_field
        .repeated()
        .at_least(1)
        .collect::<Vec<_>>()
        .delimited_by(just(Token::LBrace), just(Token::RBrace))
        .map_with(|fields, e| {
            let mut id: Option<(String, Span)> = None;
            let mut tier: Option<(String, Span)> = None;
            let mut free: Vec<(String, String, Span)> = Vec::new();
            for f in fields {
                match f {
                    // A repeated `id` / `tier` keeps the first value and
                    // lands in `fields` under its own name, so the `for`
                    // expansion can report it as a duplicate field.
                    ReviewerField::Id(v, s) => match id {
                        None => id = Some((v, s)),
                        Some(_) => free.push(("id".to_string(), v, s)),
                    },
                    ReviewerField::Tier(v, s) => match tier {
                        None => tier = Some((v, s)),
                        Some(_) => free.push(("tier".to_string(), v, s)),
                    },
                    ReviewerField::Free(k, v, s) => free.push((k, v, s)),
                }
            }
            let (id_value, id_span) = id.unwrap_or_else(|| (String::new(), e.span()));
            ReviewerEntry {
                id: id_value,
                id_span,
                tier,
                fields: free,
                span: e.span(),
            }
        });
    reviewer_entry
        .repeated()
        .at_least(1)
        .collect::<Vec<_>>()
        .delimited_by(just(Token::LBracket), just(Token::RBracket))
}


fn script_parser<'src, I>()
-> impl Parser<'src, I, Script, extra::Err<Rich<'src, Token, Span>>> + Clone
where
    I: ValueInput<'src, Token = Token, Span = Span>,
{
    // ── Primitives ───────────────────────────────────────────────

    // Some keywords are also common agent/workflow names (e.g. "verify", "compile",
    // "test"). We allow them as identifiers in name positions (after `agent`,
    // `workflow`, `client`, inside `steps []`, `depends_on []`) so that existing
    // example files continue to work.
    let ident = select! {
        Token::Ident(s) => s,
        // contextual keywords allowed as names
        Token::KwVerify     => "verify".to_owned(),
        Token::KwCompile    => "compile".to_owned(),
        Token::KwClippy     => "clippy".to_owned(),
        Token::KwTest       => "test".to_owned(),
        Token::KwStrategy   => "strategy".to_owned(),
        Token::KwTestFirst  => "test_first".to_owned(),
        Token::KwAttempts   => "attempts".to_owned(),
        Token::KwEscalateAfter => "escalate_after".to_owned(),
        Token::StratSinglePass => "single_pass".to_owned(),
        Token::StratRefine  => "refine".to_owned(),
        // loop-related contextual keywords
        Token::KwLoop       => "loop".to_owned(),
        Token::KwUntil      => "until".to_owned(),
        Token::KwAgents     => "agents".to_owned(),
        Token::KwMaxIterations => "max_iterations".to_owned(),
        Token::KwIterStart  => "iter_start".to_owned(),
        Token::KwStability  => "stability".to_owned(),
        Token::KwJudgeTimeout => "judge_timeout".to_owned(),
        Token::KwStrictJudge => "strict_judge".to_owned(),
        Token::KwCommand    => "command".to_owned(),
        // graph/impact contextual keywords
        Token::KwImpactScope => "impact_scope".to_owned(),
        Token::KwImpactTests => "impact_tests".to_owned(),
        Token::KwContext    => "context".to_owned(),
        Token::KwCallersOf  => "callers_of".to_owned(),
        Token::KwTestsFor   => "tests_for".to_owned(),
        Token::KwDepth      => "depth".to_owned(),
        // vars contextual keyword
        Token::KwVars       => "vars".to_owned(),
        Token::KwPattern    => "pattern".to_owned(),
    };

    let string = select! {
        Token::Str(s)    => s,
        Token::RawStr(s) => s,
    };

    let tier_lit = select! {
        Token::TierCoordinator => TierLit::Coordinator,
        Token::TierReasoning   => TierLit::Reasoning,
        Token::TierExecution   => TierLit::Execution,
        Token::TierMechanical  => TierLit::Mechanical,
        Token::TierCheap       => TierLit::Cheap,
        Token::TierExpensive   => TierLit::Expensive,
    };

    let privacy_lit = select! {
        Token::PrivPublic    => PrivacyLit::Public,
        Token::PrivLocalOnly => PrivacyLit::LocalOnly,
    };

    let integer = select! { Token::Int(n) => n };
    let float_lit = select! { Token::Float(v) => v };

    // ── tier name: accepts TierLit tokens (cheap/expensive/etc.) or a bare
    // ident. Always produces a String — the compiler treats tier names as
    // opaque strings so custom aliases are allowed alongside the conventional
    // `cheap` / `expensive`.
    let tier_name = choice((
        select! {
            Token::TierCheap       => "cheap".to_owned(),
            Token::TierExpensive   => "expensive".to_owned(),
            Token::TierCoordinator => "coordinator".to_owned(),
            Token::TierReasoning   => "reasoning".to_owned(),
            Token::TierExecution   => "execution".to_owned(),
            Token::TierMechanical  => "mechanical".to_owned(),
        },
        ident,
    ));

    // ── String list: [ "a" "b" ... ] ─────────────────────────────

    let str_list = string
        .repeated()
        .collect::<Vec<_>>()
        .delimited_by(just(Token::LBracket), just(Token::RBracket));

    // ── Ident list with spans: [ foo bar ... ] ───────────────────

    let ident_list = ident
        .map_with(|s, e| (s, e.span()))
        .repeated()
        .collect::<Vec<_>>()
        .delimited_by(just(Token::LBracket), just(Token::RBracket));

    // ── vars block: { IDENT "value" ... } ────────────────────────
    //
    // Used at top level (Item::Vars) and inside agent declarations.
    // Keys are identifiers (or contextual keywords); values are strings.

    let vars_pair = ident.then(string).map(|(k, v)| (k, v));

    let vars_block = just(Token::KwVars).ignore_then(
        vars_pair
            .repeated()
            .collect::<Vec<_>>()
            .delimited_by(just(Token::LBrace), just(Token::RBrace)),
    );

    // Top-level entries are a run's inputs, so they may also carry a type:
    // `KEY file "default"`, or `KEY file` for a file the caller must supply;
    // `dir` likewise for a folder.
    let var_kind = select! {
        Token::Ident(s) if s == "file" => VarKind::File,
        Token::Ident(s) if s == "dir" => VarKind::Dir,
    };
    let script_var = choice((
        ident.then(string).map(|(name, value)| VarDecl {
            name,
            kind: VarKind::String,
            default: Some(value),
        }),
        ident
            .then(var_kind)
            .then(string.or_not())
            .map(|((name, kind), default)| VarDecl {
                name,
                kind,
                default,
            }),
    ));
    let script_vars_block = just(Token::KwVars).ignore_then(
        script_var
            .repeated()
            .collect::<Vec<_>>()
            .delimited_by(just(Token::LBrace), just(Token::RBrace)),
    );

    // ── client declaration ────────────────────────────────────────

    // `effort <ident-or-string>` — accept bare identifiers (e.g. `effort high`)
    // and quoted strings (e.g. `effort "xhigh"`). Values are validated by the
    // backend, so the parser just captures the token text verbatim.
    let effort_value = choice((
        string,
        ident,
        // Allow tier/privacy/strategy tokens as bare values too so users aren't
        // surprised when a keyword happens to collide with a reasoning level.
        select! {
            Token::TierCheap       => "cheap".to_owned(),
            Token::TierExpensive   => "expensive".to_owned(),
            Token::TierCoordinator => "coordinator".to_owned(),
            Token::TierReasoning   => "reasoning".to_owned(),
            Token::TierExecution   => "execution".to_owned(),
            Token::TierMechanical  => "mechanical".to_owned(),
        },
    ));

    // ── extra block: { (ident | str) str ... } ──────────────────
    //
    // Provider-specific pass-through. Keys are idents or strings (strings let
    // users escape reserved-word collisions); values are always quoted strings.
    // Backends parse values into native types.
    let extra_key = choice((ident, string));

    let extra_pair = extra_key
        .map_with(|s, e| (s, e.span()))
        .then(string.map_with(|s, e| (s, e.span())))
        .map(|((k, ks), (v, vs))| ExtraPair {
            key: k,
            key_span: ks,
            value: v,
            value_span: vs,
        });

    let extra_block = just(Token::KwExtra).ignore_then(
        extra_pair
            .repeated()
            .collect::<Vec<_>>()
            .delimited_by(just(Token::LBrace), just(Token::RBrace)),
    );

    let client_field = choice((
        just(Token::KwTier)
            .ignore_then(tier_lit.map_with(|v, e| (v, e.span())))
            .map(|(v, s)| ClientField::Tier(v, s)),
        just(Token::KwModel)
            .ignore_then(string.map_with(|s, e| (s, e.span())))
            .map(|(v, s)| ClientField::Model(v, s)),
        just(Token::KwEffort)
            .ignore_then(effort_value.map_with(|v, e| (v, e.span())))
            .map(|(v, s)| ClientField::Effort(v, s)),
        extra_block.map(ClientField::Extra),
        just(Token::KwPrivacy)
            .ignore_then(privacy_lit.map_with(|v, e| (v, e.span())))
            .map(|(v, s)| ClientField::Privacy(v, s)),
        just(Token::KwDefault).map(|_| ClientField::Default),
    ));

    let client_decl = just(Token::KwClient)
        .ignore_then(ident.map_with(|n, e| (n, e.span())))
        .then(
            client_field
                .clone()
                .repeated()
                .collect::<Vec<_>>()
                .delimited_by(just(Token::LBrace), just(Token::RBrace)),
        )
        .map_with(|((name, name_span), fields), e| {
            let mut tier = None;
            let mut model = None;
            let mut effort = None;
            let mut extra: Vec<ExtraPair> = Vec::new();
            let mut privacy = None;
            let mut is_default = false;
            for f in fields {
                match f {
                    ClientField::Tier(v, s) => {
                        tier.get_or_insert((v, s));
                    }
                    ClientField::Model(v, s) => {
                        model.get_or_insert((v, s));
                    }
                    ClientField::Effort(v, s) => {
                        effort.get_or_insert((v, s));
                    }
                    ClientField::Extra(pairs) => {
                        // Multiple `extra { ... }` blocks in one client are merged
                        // (later blocks append). Duplicate-key detection happens
                        // in the compiler where spans can be surfaced nicely.
                        extra.extend(pairs);
                    }
                    ClientField::Privacy(v, s) => {
                        privacy.get_or_insert((v, s));
                    }
                    ClientField::Default => {
                        is_default = true;
                    }
                }
            }
            ClientDecl {
                name,
                name_span,
                tier,
                model,
                effort,
                extra,
                privacy,
                is_default,
                span: e.span(),
                file_id: 0,
            }
        });

    // ── scope block ───────────────────────────────────────────────

    let scope_field = choice((
        just(Token::KwOwned)
            .ignore_then(str_list.clone())
            .map(ScopeField::Owned),
        just(Token::KwReadOnly)
            .ignore_then(str_list.clone())
            .map(ScopeField::ReadOnly),
        just(Token::KwImpactScope)
            .ignore_then(select! {
                Token::Ident(s) if s == "true"  => true,
                Token::Ident(s) if s == "false" => false,
            })
            .map(ScopeField::ImpactScope),
    ));

    let scope_block = just(Token::KwScope)
        .ignore_then(
            scope_field
                .repeated()
                .collect::<Vec<_>>()
                .delimited_by(just(Token::LBrace), just(Token::RBrace)),
        )
        .map_with(|fields, e| {
            let mut owned = Vec::new();
            let mut read_only = Vec::new();
            let mut impact_scope = None;
            for f in fields {
                match f {
                    ScopeField::Owned(v) => owned.extend(v),
                    ScopeField::ReadOnly(v) => read_only.extend(v),
                    ScopeField::ImpactScope(v) => {
                        impact_scope.get_or_insert((v, e.span()));
                    }
                }
            }
            ScopeBlock {
                owned,
                read_only,
                impact_scope,
                span: e.span(),
            }
        });

    // ── memory block ──────────────────────────────────────────────

    let memory_field = choice((
        just(Token::KwReadNs)
            .ignore_then(str_list.clone())
            .map(MemoryField::ReadNs),
        just(Token::KwWriteNs)
            .ignore_then(string)
            .map(MemoryField::WriteNs),
        just(Token::KwImportance)
            .ignore_then(float_lit)
            .map(MemoryField::Importance),
        just(Token::KwStalenessSources)
            .ignore_then(str_list.clone())
            .map(MemoryField::StalenessSources),
        just(Token::KwReadQuery)
            .ignore_then(string)
            .map(MemoryField::ReadQuery),
        just(Token::KwReadLimit)
            .ignore_then(integer)
            .map(|n| MemoryField::ReadLimit(n as usize)),
        just(Token::KwWriteContent)
            .ignore_then(string)
            .map(MemoryField::WriteContent),
    ));

    let memory_block = just(Token::KwMemory)
        .ignore_then(
            memory_field
                .repeated()
                .collect::<Vec<_>>()
                .delimited_by(just(Token::LBrace), just(Token::RBrace)),
        )
        .map_with(|fields, e| {
            let mut read_ns = Vec::new();
            let mut write_ns = None;
            let mut importance = None;
            let mut staleness_sources = Vec::new();
            let mut read_query = None;
            let mut read_limit = None;
            let mut write_content = None;
            for f in fields {
                match f {
                    MemoryField::ReadNs(v) => read_ns.extend(v),
                    MemoryField::WriteNs(s) => {
                        write_ns.get_or_insert(s);
                    }
                    MemoryField::Importance(v) => {
                        importance.get_or_insert(v);
                    }
                    MemoryField::StalenessSources(v) => staleness_sources.extend(v),
                    MemoryField::ReadQuery(s) => {
                        read_query.get_or_insert((s, e.span()));
                    }
                    MemoryField::ReadLimit(n) => {
                        read_limit.get_or_insert((n, e.span()));
                    }
                    MemoryField::WriteContent(s) => {
                        write_content.get_or_insert((s, e.span()));
                    }
                }
            }
            MemoryBlock {
                read_ns,
                write_ns,
                importance,
                staleness_sources,
                read_query,
                read_limit,
                write_content,
                span: e.span(),
            }
        });

    // ── bool literal (true/false as Ident) ───────────────────────

    let bool_lit = select! {
        Token::Ident(s) if s == "true"  => true,
        Token::Ident(s) if s == "false" => false,
    };

    // ── strategy literal ──────────────────────────────────────────

    let strategy_lit = choice((
        just(Token::StratSinglePass).map(|_| StrategyLit::SinglePass),
        just(Token::StratRefine).map(|_| StrategyLit::Refine),
        // best_of_N: lex as Ident("best_of_N"), parse the trailing number.
        // The guard ensures we only match tokens of the form "best_of_<digits>".
        select! {
            Token::Ident(s) if s.starts_with("best_of_") && s["best_of_".len()..].parse::<u32>().is_ok() => {
                s["best_of_".len()..].parse::<u32>().unwrap()
            }
        }.map(StrategyLit::BestOfN),
    ));

    // ── verify block ──────────────────────────────────────────────

    let verify_field = {
        let b1 = bool_lit;
        let b2 = bool_lit;
        let b3 = bool_lit;
        let b4 = bool_lit;
        choice((
            just(Token::KwCompile)
                .ignore_then(b1)
                .map(VerifyField::Compile),
            just(Token::KwClippy)
                .ignore_then(b2)
                .map(VerifyField::Clippy),
            just(Token::KwTest).ignore_then(b3).map(VerifyField::Test),
            just(Token::KwImpactTests)
                .ignore_then(b4)
                .map(VerifyField::ImpactTests),
        ))
    };

    let verify_block = just(Token::KwVerify)
        .ignore_then(
            verify_field
                .repeated()
                .collect::<Vec<_>>()
                .delimited_by(just(Token::LBrace), just(Token::RBrace)),
        )
        .map_with(|fields, e| {
            let mut compile = false;
            let mut clippy = false;
            let mut test = false;
            let mut impact_tests = false;
            for f in fields {
                match f {
                    VerifyField::Compile(v) => compile = v,
                    VerifyField::Clippy(v) => clippy = v,
                    VerifyField::Test(v) => test = v,
                    VerifyField::ImpactTests(v) => impact_tests = v,
                }
            }
            VerifyBlock {
                compile,
                clippy,
                test,
                impact_tests,
                span: e.span(),
            }
        });

    // ── context block ─────────────────────────────────────────────

    let context_field = choice((
        just(Token::KwCallersOf)
            .ignore_then(str_list.clone())
            .map(ContextField::CallersOf),
        just(Token::KwTestsFor)
            .ignore_then(str_list.clone())
            .map(ContextField::TestsFor),
        just(Token::KwDepth)
            .ignore_then(integer)
            .map(|n| ContextField::Depth(n as u32)),
    ));

    let context_block = just(Token::KwContext)
        .ignore_then(
            context_field
                .repeated()
                .collect::<Vec<_>>()
                .delimited_by(just(Token::LBrace), just(Token::RBrace)),
        )
        .map_with(|fields, e| {
            let mut callers_of = Vec::new();
            let mut tests_for = Vec::new();
            let mut depth = None;
            for f in fields {
                match f {
                    ContextField::CallersOf(v) => callers_of.extend(v),
                    ContextField::TestsFor(v) => tests_for.extend(v),
                    ContextField::Depth(n) => {
                        depth.get_or_insert((n, e.span()));
                    }
                }
            }
            ContextBlock {
                callers_of,
                tests_for,
                depth,
                span: e.span(),
            }
        });

    // ── agent declaration ─────────────────────────────────────────

    let agent_field = choice((
        just(Token::KwDescription)
            .ignore_then(string.map_with(|s, e| (s, e.span())))
            .map(|(v, s)| AgentField::Description(v, s)),
        // `tier <name>` — the agent's default tier, bound by the profile.
        just(Token::KwTier)
            .ignore_then(tier_name.map_with(|s, e| (s, e.span())))
            .map(|(v, s)| AgentField::TierRef(v, s)),
        scope_block.map(AgentField::Scope),
        just(Token::KwDependsOn)
            .ignore_then(ident_list.clone().map_with(|v, e| (v, e.span())))
            .map(|(v, s)| AgentField::DependsOn(v, s)),
        just(Token::KwProduces)
            .ignore_then(select! { Token::Ident(s) if s == "json" => () }.or_not())
            .then(str_list.clone())
            .map(|(json, paths)| AgentField::Produces(paths, json.is_some())),
        just(Token::KwPrompt)
            .ignore_then(choice((
                string.map_with(|s, e| (PromptSource::Inline(s), e.span())),
                ident.map_with(|s, e| (PromptSource::Ref(s, e.span()), e.span())),
            )))
            .map(|(src, s)| AgentField::Prompt(src, s)),
        just(Token::KwMaxRetries)
            .ignore_then(integer.map_with(|n, e| (n, e.span())))
            .map(|(n, s)| AgentField::MaxRetries(n.min(255) as u8, s)),
        just(Token::KwTimeout)
            .ignore_then(integer.map_with(|n, e| (n, e.span())))
            .map(|(n, s)| AgentField::Timeout(n, s)),
        memory_block.clone().map(AgentField::Memory),
        context_block.map(AgentField::Context),
        vars_block.clone().map(AgentField::Vars),
        just(Token::KwTools)
            .ignore_then(str_list.clone())
            .map(AgentField::Tools),
        just(Token::KwTemplate)
            .ignore_then(bool_lit)
            .map(AgentField::Template),
    ));

    let agent_decl = just(Token::KwAgent)
        .ignore_then(ident.map_with(|n, e| (n, e.span())))
        .then(
            agent_field
                .repeated()
                .collect::<Vec<_>>()
                .delimited_by(just(Token::LBrace), just(Token::RBrace)),
        )
        .map_with(|((name, name_span), fields), e| {
            let mut description = None;
            let mut tier_ref = None;
            let mut scope = None;
            let mut depends_on = None;
            let mut prompt = None;
            let mut max_retries = None;
            let mut timeout_secs = None;
            let mut memory = None;
            let mut context = None;
            let mut vars: Vec<(String, String)> = Vec::new();
            let mut tools: Vec<String> = Vec::new();
            let mut produces: Vec<String> = Vec::new();
            let mut produces_json: Vec<String> = Vec::new();
            let mut template = false;
            for f in fields {
                match f {
                    AgentField::Description(v, s) => {
                        description.get_or_insert((v, s));
                    }
                    AgentField::TierRef(v, s) => {
                        tier_ref.get_or_insert((v, s));
                    }
                    AgentField::Scope(b) => {
                        scope.get_or_insert(b);
                    }
                    AgentField::DependsOn(v, s) => {
                        depends_on.get_or_insert((v, s));
                    }
                    AgentField::Produces(paths, json) => {
                        if json {
                            produces_json.extend(paths.iter().cloned());
                        }
                        produces.extend(paths);
                    }
                    AgentField::Prompt(v, s) => {
                        prompt.get_or_insert((v, s));
                    }
                    AgentField::MaxRetries(n, s) => {
                        max_retries.get_or_insert((n, s));
                    }
                    AgentField::Timeout(n, s) => {
                        timeout_secs.get_or_insert((n, s));
                    }
                    AgentField::Memory(b) => {
                        memory.get_or_insert(b);
                    }
                    AgentField::Context(b) => {
                        context.get_or_insert(b);
                    }
                    AgentField::Vars(pairs) => {
                        vars.extend(pairs);
                    }
                    AgentField::Tools(ts) => {
                        tools.extend(ts);
                    }
                    AgentField::Template(v) => {
                        template = v;
                    }
                }
            }
            AgentDecl {
                name,
                name_span,
                description,
                tier_ref,
                scope,
                depends_on,
                produces,
                produces_json,
                prompt,
                max_retries,
                timeout_secs,
                memory,
                context,
                vars,
                item_vars: Vec::new(),
                tools,
                template,
                span: e.span(),
                file_id: 0,
            }
        });

    // ── loop block (inside workflow steps) ─────────────────────────

    // until condition: verify block | agent <name> | command "..."
    let until_condition = {
        let b1 = bool_lit;
        let b2 = bool_lit;
        let b3 = bool_lit;
        let b4 = bool_lit;
        let until_verify_field = choice((
            just(Token::KwCompile)
                .ignore_then(b1)
                .map(VerifyField::Compile),
            just(Token::KwClippy)
                .ignore_then(b2)
                .map(VerifyField::Clippy),
            just(Token::KwTest).ignore_then(b3).map(VerifyField::Test),
            just(Token::KwImpactTests)
                .ignore_then(b4)
                .map(VerifyField::ImpactTests),
        ));
        let until_verify = until_verify_field
            .repeated()
            .collect::<Vec<_>>()
            .delimited_by(just(Token::LBrace), just(Token::RBrace))
            .map_with(|fields, e| {
                let mut compile = false;
                let mut clippy = false;
                let mut test = false;
                let mut impact_tests = false;
                for f in fields {
                    match f {
                        VerifyField::Compile(v) => compile = v,
                        VerifyField::Clippy(v) => clippy = v,
                        VerifyField::Test(v) => test = v,
                        VerifyField::ImpactTests(v) => impact_tests = v,
                    }
                }
                UntilCondition::Verify(VerifyBlock {
                    compile,
                    clippy,
                    test,
                    impact_tests,
                    span: e.span(),
                })
            });

        let until_agent = just(Token::KwAgent)
            .ignore_then(ident.map_with(|s, e| (s, e.span())))
            .map(|(name, span)| UntilCondition::Agent(name, span));

        let until_command = just(Token::KwCommand)
            .ignore_then(string.map_with(|s, e| (s, e.span())))
            .map(|(cmd, span)| UntilCondition::Command(cmd, span));

        let single = choice((until_verify, until_agent, until_command));

        // `and` is a soft keyword — matched as an identifier rather than
        // reserved in the lexer, so a script may still name an agent or
        // var `and`. Same trick as `id` in the roster block below.
        let kw_and = select! { Token::Ident(s) if s == "and" => () };

        single
            .separated_by(kw_and)
            .at_least(1)
            .collect::<Vec<_>>()
            .map_with(|mut conditions, e| {
                if conditions.len() == 1 {
                    // A lone condition stays exactly what it was, so
                    // every existing script compiles byte-identically.
                    conditions.pop().expect("at_least(1)")
                } else {
                    // Flatten: `a and b and c` is one `All` of three.
                    // Nesting can only arrive from a future grouping
                    // syntax, but flattening now keeps the runtime's
                    // ordering rule total.
                    let flat = conditions
                        .into_iter()
                        .flat_map(|c| match c {
                            UntilCondition::All(inner, _) => inner,
                            other => vec![other],
                        })
                        .collect();
                    UntilCondition::All(flat, e.span())
                }
            })
    };

    let reviewer_literal_list = list_entries_parser();
    // `reviewers` accepts either a literal list or a bare identifier that
    // references a workflow `param` declaration.
    let reviewers_source = choice((
        reviewer_literal_list.clone().map(ReviewerSource::Literal),
        ident.map_with(|name, e| ReviewerSource::ParamRef(name, e.span())),
    ));

    // ── for block: `for <var> in <list> parallel|sequential { … }` ──
    //
    // Every word is a contextual keyword (matched as an identifier), so no
    // existing script that names an agent `for`, `parallel`, … breaks.
    let kw_for = select! { Token::Ident(s) if s == "for" => () };
    let kw_in = select! { Token::Ident(s) if s == "in" => () };
    let kw_peer_template = select! { Token::Ident(s) if s == "peer_template" => () };
    let for_mode = select! {
        Token::Ident(s) if s == "parallel"   => ForMode::Parallel,
        Token::Ident(s) if s == "sequential" => ForMode::Sequential,
    };
    let for_item = choice((
        kw_peer_template
            .ignore_then(string.map_with(|v, e| (v, e.span())))
            .map(|(v, s)| ForItem::PeerTemplate(v, s)),
        ident.map_with(|n, e| ForItem::Agent(n, e.span())),
    ));
    // `in json "<path>"` (runtime list) or `in <list-param>`. The json form
    // is tried first, so a list param that happens to be named `json` still
    // parses: it is followed by a mode word, not a string.
    let kw_json = select! { Token::Ident(s) if s == "json" => () };
    let kw_max = select! { Token::Ident(s) if s == "max" => () };
    let for_list = choice((
        kw_json
            .map_with(|_, e| e.span())
            .then(string.map_with(|v, e| (v, e.span())))
            .map(|(json_span, (path, path_span))| {
                (("json".to_string(), json_span), Some((path, path_span)))
            }),
        ident.map_with(|s, e| ((s, e.span()), None)),
    ));
    // Range checks (`max 0`, `max` without a json source, …) are semantic and
    // live in `for_loops`, where the diagnostic text survives backtracking.
    let for_max = kw_max.ignore_then(integer.map_with(|n, e| {
        (u32::try_from(n).unwrap_or(u32::MAX), e.span())
    }));
    let for_block = kw_for
        .ignore_then(ident.map_with(|s, e| (s, e.span())))
        .then_ignore(kw_in)
        .then(for_list)
        .then(for_mode.map_with(|m, e| (m, e.span())))
        .then(for_max.or_not())
        .then(
            for_item
                .repeated()
                .collect::<Vec<_>>()
                .delimited_by(just(Token::LBrace), just(Token::RBrace)),
        )
        .try_map(
            |(
                ((((var, var_span), ((list, list_span), json_source)), (mode, mode_span)), max_items),
                items,
            ),
             span| {
            let mut agents = Vec::new();
            let mut peer_template: Option<(String, Span)> = None;
            for item in items {
                match item {
                    ForItem::Agent(n, s) => agents.push((n, s)),
                    ForItem::PeerTemplate(t, s) => {
                        if peer_template.is_some() {
                            return Err(Rich::custom(
                                s,
                                "a `for` block takes at most one `peer_template`",
                            ));
                        }
                        peer_template = Some((t, s));
                    }
                }
            }
            if agents.is_empty() {
                return Err(Rich::custom(
                    span,
                    "a `for` block needs at least one agent in its body",
                ));
            }
            Ok(ForBlock {
                var,
                var_span,
                list,
                list_span,
                mode,
                mode_span,
                agents,
                peer_template,
                json_source,
                max_items,
                span,
            })
        },
        );

    let loop_field = choice((
        for_block.clone().map(|fb| LoopField::For(Box::new(fb))),
        just(Token::KwReviewers)
            .ignore_then(reviewers_source)
            .map(LoopField::Reviewers),
        just(Token::KwAgents)
            .ignore_then(ident_list.clone())
            .map(LoopField::Agents),
        just(Token::KwUntil)
            .ignore_then(until_condition)
            .map(LoopField::Until),
        just(Token::KwMaxIterations)
            .ignore_then(integer)
            .map(|n| LoopField::MaxIterations(n as u32)),
        just(Token::KwIterStart)
            .ignore_then(integer)
            .map(|n| LoopField::IterStart(n as u32)),
        just(Token::KwStability)
            .ignore_then(integer)
            .map(|n| LoopField::Stability(n as u32)),
        just(Token::KwJudgeTimeout)
            .ignore_then(integer)
            .map(|n| LoopField::JudgeTimeout(n as u32)),
        just(Token::KwIrreconcilableAfter)
            .ignore_then(integer)
            .map(|n| LoopField::IrreconcilableAfter(n as u32)),
        just(Token::KwStrictJudge)
            .ignore_then(bool_lit)
            .map(LoopField::StrictJudge),
        // branch_chain <stacked|none>
        just(Token::KwBranchChain)
            .ignore_then(select! {
                Token::Ident(s) if s == "stacked" => BranchChainLit::Stacked,
                Token::Ident(s) if s == "none"    => BranchChainLit::None,
            })
            .map(LoopField::BranchChain),
        just(Token::KwTemplateInit)
            .ignore_then(ident.map_with(|s, e| (s, e.span())))
            .map(|(n, s)| LoopField::TemplateInit(n, s)),
        just(Token::KwTemplateRefine)
            .ignore_then(ident.map_with(|s, e| (s, e.span())))
            .map(|(n, s)| LoopField::TemplateRefine(n, s)),
        just(Token::KwConsensusMode)
            .ignore_then(select! {
                Token::Ident(s) if s == "strict"      => ConsensusModeLit::Strict,
                Token::Ident(s) if s == "partial_ok"  => ConsensusModeLit::PartialOk,
                Token::Ident(s) if s == "explore"     => ConsensusModeLit::Explore,
            })
            .map(LoopField::ConsensusMode),
        // on_exhausted <fail|accept> — soft keywords, so the three words stay
        // usable as names.
        select! { Token::Ident(s) if s == "on_exhausted" => () }
            .ignore_then(ident.try_map(|s, span| match s.as_str() {
                "fail" => Ok(OnExhaustedLit::Fail),
                "accept" => Ok(OnExhaustedLit::Accept),
                other => Err(Rich::custom(
                    span,
                    format!("`on_exhausted` takes `fail` or `accept`, not `{other}`"),
                )),
            }))
            .map(LoopField::OnExhausted),
    ));

    let loop_block = just(Token::KwLoop)
        .ignore_then(
            loop_field
                .repeated()
                .collect::<Vec<_>>()
                .delimited_by(just(Token::LBrace), just(Token::RBrace)),
        )
        .map_with(|fields, e| {
            let mut agents = Vec::new();
            let mut until = None;
            let mut max_iterations = None;
            let mut iter_start = None;
            let mut stability = None;
            let mut judge_timeout_secs = None;
            let mut irreconcilable_after = None;
            let mut strict_judge = None;
            let mut branch_chain: Option<BranchChainLit> = None;
            let mut reviewers: ReviewerSource = ReviewerSource::None;
            let mut template_init = None;
            let mut template_refine = None;
            let mut consensus_mode = ConsensusModeLit::Strict;
            let mut on_exhausted = None;
            let mut fors: Vec<ForBlock> = Vec::new();
            for f in fields {
                match f {
                    LoopField::For(fb) => fors.push(*fb),
                    LoopField::Reviewers(v) => reviewers = v,
                    LoopField::Agents(v) => agents = v,
                    LoopField::Until(c) => {
                        until.get_or_insert(c);
                    }
                    LoopField::MaxIterations(n) => {
                        max_iterations.get_or_insert(n);
                    }
                    LoopField::IterStart(n) => {
                        iter_start.get_or_insert(n);
                    }
                    LoopField::Stability(n) => {
                        stability.get_or_insert(n);
                    }
                    LoopField::JudgeTimeout(n) => {
                        judge_timeout_secs.get_or_insert(n);
                    }
                    LoopField::IrreconcilableAfter(n) => {
                        irreconcilable_after.get_or_insert(n);
                    }
                    LoopField::StrictJudge(b) => {
                        strict_judge.get_or_insert(b);
                    }
                    LoopField::BranchChain(v) => {
                        branch_chain.get_or_insert(v);
                    }
                    LoopField::TemplateInit(n, s) => {
                        template_init.get_or_insert((n, s));
                    }
                    LoopField::TemplateRefine(n, s) => {
                        template_refine.get_or_insert((n, s));
                    }
                    LoopField::ConsensusMode(m) => consensus_mode = m,
                    LoopField::OnExhausted(v) => {
                        on_exhausted.get_or_insert(v);
                    }
                }
            }
            LoopBlock {
                agents,
                until: until.unwrap_or(UntilCondition::Verify(VerifyBlock {
                    compile: false,
                    clippy: false,
                    test: false,
                    impact_tests: false,
                    span: e.span(),
                })),
                max_iterations: max_iterations.unwrap_or(10),
                iter_start: iter_start.unwrap_or(1),
                stability: stability.unwrap_or(1),
                judge_timeout_secs: judge_timeout_secs.unwrap_or(120),
                irreconcilable_after: irreconcilable_after.unwrap_or(2),
                strict_judge: strict_judge.unwrap_or(true),
                branch_chain: branch_chain.unwrap_or(BranchChainLit::None),
                reviewers,
                template_init,
                template_refine,
                fors,
                baseline_units: Vec::new(),
                consensus_mode,
                on_exhausted: on_exhausted.unwrap_or_default(),
                span: e.span(),
            }
        });

    // ── step item (agent ref or loop block) ──────────────────────

    let step_item = choice((
        loop_block.map(StepItem::Loop),
        for_block.map(StepItem::For),
        ident.map_with(|s, e| StepItem::Agent(s, e.span())),
    ));

    let step_list = step_item
        .repeated()
        .collect::<Vec<_>>()
        .delimited_by(just(Token::LBracket), just(Token::RBracket));

    // ── workflow declaration ──────────────────────────────────────

    // `param <name> [ <list> ]`, or bare `param <name>` (value from `--param`).
    let param_decl = just(Token::KwParam)
        .ignore_then(ident.map_with(|n, e| (n, e.span())))
        .then(
            reviewer_literal_list
                .clone()
                .map(ParamShape::Roster)
                .or_not(),
        )
        .map_with(|((name, name_span), shape), e| {
            WorkflowField::Param(ParamDecl {
                name,
                name_span,
                shape,
                span: e.span(),
            })
        });

    // ── pattern map_reduce { discover … reduce … max_spawn … } ───
    //
    // Field names are Ident-matched (not reserved keywords) so agents may
    // still be named `discover` / `reduce`. Only `pattern` is a keyword.
    let map_reduce_field = choice((
        select! { Token::Ident(s) if s == "discover" => () }
            .ignore_then(ident.map_with(|n, e| (n, e.span())))
            .map(|(n, s)| MapReduceField::Discover(n, s)),
        select! { Token::Ident(s) if s == "reduce" => () }
            .ignore_then(ident.map_with(|n, e| (n, e.span())))
            .map(|(n, s)| MapReduceField::Reduce(n, s)),
        select! { Token::Ident(s) if s == "max_spawn" => () }
            .ignore_then(integer.map_with(|n, e| (n, e.span())))
            .map(|(n, s)| MapReduceField::MaxSpawn(n as u32, s)),
    ));

    let pattern_block = just(Token::KwPattern)
        .ignore_then(select! { Token::Ident(s) if s == "map_reduce" => () })
        .ignore_then(
            map_reduce_field
                .repeated()
                .collect::<Vec<_>>()
                .delimited_by(just(Token::LBrace), just(Token::RBrace)),
        )
        .map_with(|fields, e| {
            let mut discover = None;
            let mut reduce = None;
            let mut max_spawn = None;
            for f in fields {
                match f {
                    MapReduceField::Discover(n, s) => {
                        discover.get_or_insert((n, s));
                    }
                    MapReduceField::Reduce(n, s) => {
                        reduce.get_or_insert((n, s));
                    }
                    MapReduceField::MaxSpawn(n, s) => {
                        max_spawn.get_or_insert((n, s));
                    }
                }
            }
            // Missing required fields are reported as empty names; the
            // patterns expander / compiler emits a proper diagnostic.
            PatternDecl::MapReduce(MapReducePattern {
                discover: discover.unwrap_or_else(|| (String::new(), e.span())),
                reduce: reduce.unwrap_or_else(|| (String::new(), e.span())),
                max_spawn,
                span: e.span(),
            })
        });

    // `budget { wall "<dur>" usd <n> }` — contextual keywords; values are
    // validated by the compiler.
    let kw_budget = select! { Token::Ident(s) if s == "budget" => () };
    let kw_wall = select! { Token::Ident(s) if s == "wall" => () };
    let kw_usd = select! { Token::Ident(s) if s == "usd" => () };
    let usd_value = select! {
        Token::Int(n) => n as f64,
        Token::Float(v) => v as f64,
    };
    let budget_field = choice((
        kw_wall
            .ignore_then(string.map_with(|v, e| (v, e.span())))
            .map(|(v, s)| BudgetField::Wall(v, s)),
        kw_usd
            .ignore_then(usd_value.map_with(|v, e| (v, e.span())))
            .map(|(v, s)| BudgetField::Usd(v, s)),
    ));
    let budget_block = kw_budget
        .ignore_then(
            budget_field
                .repeated()
                .collect::<Vec<_>>()
                .delimited_by(just(Token::LBrace), just(Token::RBrace)),
        )
        .map_with(|fields, e| {
            let mut block = BudgetBlock {
                wall: None,
                usd: None,
                span: e.span(),
            };
            for field in fields {
                match field {
                    BudgetField::Wall(v, s) => {
                        block.wall.get_or_insert((v, s));
                    }
                    BudgetField::Usd(v, s) => {
                        block.usd.get_or_insert((v, s));
                    }
                }
            }
            block
        });

    // `tiers { <agent> <tier> … }` — `tiers` is contextual, so an agent may
    // still be named `tiers`.
    let kw_tiers = select! { Token::Ident(s) if s == "tiers" => () };
    let agent_tier = ident
        .map_with(|n, e| (n, e.span()))
        .then(tier_name.map_with(|t, e| (t, e.span())))
        .map(|((agent, agent_span), (tier, tier_span))| AgentTier {
            agent,
            agent_span,
            tier,
            tier_span,
        });
    let tiers_block = kw_tiers.ignore_then(
        agent_tier
            .repeated()
            .collect::<Vec<_>>()
            .delimited_by(just(Token::LBrace), just(Token::RBrace)),
    );

    let workflow_field = choice((
        param_decl,
        tiers_block.map(WorkflowField::Tiers),
        just(Token::KwSteps)
            .ignore_then(step_list.map_with(|v, e| (v, e.span())))
            .map(|(v, s)| WorkflowField::Steps(v, s)),
        just(Token::KwMaxParallel)
            .ignore_then(integer.map_with(|n, e| (n, e.span())))
            .map(|(n, s)| WorkflowField::MaxParallel(n as usize, s)),
        just(Token::KwExecutionMode)
            .ignore_then(select! {
                Token::Ident(s) if s == "repo" => gaviero_core::swarm::plan::ExecutionMode::Repo,
                Token::Ident(s) if s == "document" => {
                    gaviero_core::swarm::plan::ExecutionMode::Document
                },
            })
            .map_with(|mode, e| WorkflowField::Execution(mode, e.span())),
        memory_block.map(WorkflowField::Memory),
        just(Token::KwStrategy)
            .ignore_then(strategy_lit.map_with(|v, e| (v, e.span())))
            .map(|(v, s)| WorkflowField::Strategy(v, s)),
        just(Token::KwTestFirst)
            .ignore_then(bool_lit.map_with(|v, e| (v, e.span())))
            .map(|(v, s)| WorkflowField::TestFirst(v, s)),
        just(Token::KwMaxRetries)
            .ignore_then(integer.map_with(|n, e| (n, e.span())))
            .map(|(n, s)| WorkflowField::MaxRetries(n as u32, s)),
        just(Token::KwAttempts)
            .ignore_then(integer.map_with(|n, e| (n, e.span())))
            .map(|(n, s)| WorkflowField::Attempts(n as u32, s)),
        just(Token::KwEscalateAfter)
            .ignore_then(integer.map_with(|n, e| (n, e.span())))
            .map(|(n, s)| WorkflowField::EscalateAfter(n as u32, s)),
        verify_block.map(WorkflowField::Verify),
        pattern_block.map(WorkflowField::Pattern),
        budget_block.map(WorkflowField::Budget),
    ));

    let workflow_decl = just(Token::KwWorkflow)
        .ignore_then(ident.map_with(|n, e| (n, e.span())))
        .then(
            workflow_field
                .repeated()
                .collect::<Vec<_>>()
                .delimited_by(just(Token::LBrace), just(Token::RBrace)),
        )
        .map_with(|((name, name_span), fields), e| {
            let mut steps = None;
            let mut max_parallel = None;
            let mut execution = None;
            let mut memory = None;
            let mut strategy = None;
            let mut test_first = None;
            let mut max_retries = None;
            let mut attempts = None;
            let mut escalate_after = None;
            let mut verify = None;
            let mut params: Vec<ParamDecl> = Vec::new();
            let mut tiers: Vec<AgentTier> = Vec::new();
            let mut pattern = None;
            let mut budget = None;
            for f in fields {
                match f {
                    WorkflowField::Tiers(entries) => {
                        tiers.extend(entries);
                    }
                    WorkflowField::Steps(v, s) => {
                        steps.get_or_insert((v, s));
                    }
                    WorkflowField::MaxParallel(n, s) => {
                        max_parallel.get_or_insert((n, s));
                    }
                    WorkflowField::Execution(m, s) => {
                        execution.get_or_insert((m, s));
                    }
                    WorkflowField::Memory(b) => {
                        memory.get_or_insert(b);
                    }
                    WorkflowField::Strategy(v, s) => {
                        strategy.get_or_insert((v, s));
                    }
                    WorkflowField::TestFirst(v, s) => {
                        test_first.get_or_insert((v, s));
                    }
                    WorkflowField::MaxRetries(n, s) => {
                        max_retries.get_or_insert((n, s));
                    }
                    WorkflowField::Attempts(n, s) => {
                        attempts.get_or_insert((n, s));
                    }
                    WorkflowField::EscalateAfter(n, s) => {
                        escalate_after.get_or_insert((n, s));
                    }
                    WorkflowField::Verify(b) => {
                        verify.get_or_insert(b);
                    }
                    WorkflowField::Param(p) => {
                        params.push(p);
                    }
                    WorkflowField::Pattern(p) => {
                        pattern.get_or_insert(p);
                    }
                    WorkflowField::Budget(b) => {
                        budget.get_or_insert(b);
                    }
                }
            }
            WorkflowDecl {
                name,
                name_span,
                steps,
                max_parallel,
                execution,
                memory,
                strategy,
                test_first,
                max_retries,
                attempts,
                escalate_after,
                verify,
                params,
                tiers,
                pattern,
                runtime_fors: Vec::new(),
                budget,
                span: e.span(),
                file_id: 0,
            }
        });

    // ── top-level prompt declaration ──────────────────────────────
    //
    // prompt <name> <string>
    //
    // Agents reference it by identifier: `prompt <name>`

    let prompt_decl = just(Token::KwPrompt)
        .ignore_then(ident.map_with(|n, e| (n, e.span())))
        .then(string.map_with(|s, e| (s, e.span())))
        .map_with(
            |((name, name_span), (content, content_span)), e| PromptDecl {
                name,
                name_span,
                content,
                content_span,
                span: e.span(),
                file_id: 0,
            },
        );

    // ── top-level tier alias: `tier <name> <client-ref>` ──────────
    //
    // A one-line declaration that binds a (possibly new) tier label to a
    // concrete `client` profile. The compiler validates that `client_ref`
    // names an existing `ClientDecl`. Names may be tier literals (`cheap`,
    // `expensive`, …) or arbitrary idents — the compiler treats them as
    // opaque strings.
    let tier_alias_decl = just(Token::KwTier)
        .ignore_then(tier_name.map_with(|n, e| (n, e.span())))
        .then(ident.map_with(|n, e| (n, e.span())))
        .map_with(
            |((name, name_span), (client_ref, client_ref_span)), e| TierAlias {
                name,
                name_span,
                client_ref,
                client_ref_span,
                span: e.span(),
                file_id: 0,
            },
        );

    // ── top-level include: `include "path"` ──────────────────────
    let include_decl = just(Token::KwInclude)
        .ignore_then(string.map_with(|s, e| (s, e.span())))
        .map_with(|(path, path_span), e| IncludeDecl {
            path,
            path_span,
            span: e.span(),
        });

    // ── top-level ─────────────────────────────────────────────────

    let item = choice((
        include_decl.map(Item::Include),
        client_decl.map(Item::Client),
        agent_decl.map(Item::Agent),
        workflow_decl.map(Item::Workflow),
        prompt_decl.map(Item::Prompt),
        script_vars_block.map(Item::Vars),
        tier_alias_decl.map(Item::TierAlias),
    ));

    item.repeated()
        .collect::<Vec<_>>()
        .then_ignore(end())
        .map(|items| Script { items })
}

// ── Public API ─────────────────────────────────────────────────────────────

/// Parse a token stream into a [`Script`].
///
/// Returns `(Some(script), [])` on success.
/// Returns `(None, errors)` on failure.
/// May return `(Some(partial), errors)` if chumsky partially recovers.
pub fn parse(
    tokens: &[(Token, Span)],
    source: &str,
    filename: &str,
) -> (Option<Script>, Vec<DslError>) {
    let eoi = SimpleSpan::from(source.len()..source.len());
    let stream = tokens.split_token_span(eoi);

    let (ast, errors) = script_parser().parse(stream).into_output_errors();

    let dsl_errors = errors
        .into_iter()
        .map(|e| {
            let span = e.span();
            let offset = span.start;
            let len = span.end.saturating_sub(span.start).max(1);
            DslError::Parse {
                src: NamedSource::new(filename, source.to_string()),
                span: (offset, len).into(),
                reason: format!("{}", e),
            }
        })
        .collect();

    (ast, dsl_errors)
}

/// Parse a list-param literal (`[ { id "a" focus "x" } … ]`) supplied as a
/// `--param NAME=[…]` value. The error string carries the first lexer or
/// parse problem.
pub(crate) fn parse_list_literal(text: &str) -> Result<Vec<ReviewerEntry>, String> {
    let (tokens, lex_errors) = crate::lexer::lex(text);
    if let Some(span) = lex_errors.first() {
        return Err(format!(
            "list literal: unexpected character at offset {}",
            span.start
        ));
    }
    let eoi = SimpleSpan::from(text.len()..text.len());
    let stream = tokens.as_slice().split_token_span(eoi);
    let (entries, errors) = list_entries_parser()
        .then_ignore(end())
        .parse(stream)
        .into_output_errors();
    if let Some(e) = errors.first() {
        return Err(format!("list literal: {e}"));
    }
    entries.ok_or_else(|| "list literal: could not parse".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer;

    fn parse_str(src: &str) -> (Option<Script>, Vec<DslError>) {
        let (tokens, _) = lexer::lex(src);
        parse(&tokens, src, "test.gaviero")
    }

    #[test]
    fn empty_script() {
        let (ast, errs) = parse_str("");
        assert!(errs.is_empty());
        assert!(ast.is_some());
        assert_eq!(ast.unwrap().items.len(), 0);
    }

    #[test]
    fn client_decl_full() {
        let src = r#"client c { tier coordinator model "claude-opus-4-7" privacy public }"#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "parse errors: {:?}", errs);
        let ast = ast.unwrap();
        assert_eq!(ast.items.len(), 1);
        if let Item::Client(c) = &ast.items[0] {
            assert_eq!(c.name, "c");
            assert!(matches!(c.tier, Some((TierLit::Coordinator, _))));
            assert!(matches!(&c.model, Some((m, _)) if m == "claude-opus-4-7"));
            assert!(matches!(c.privacy, Some((PrivacyLit::Public, _))));
            assert!(c.effort.is_none());
        } else {
            panic!("expected Client item");
        }
    }

    #[test]
    fn client_decl_with_effort_ident() {
        let src = r#"client c { model "opus" effort high }"#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "parse errors: {:?}", errs);
        if let Item::Client(c) = &ast.unwrap().items[0] {
            assert!(matches!(&c.effort, Some((v, _)) if v == "high"));
        } else {
            panic!("expected Client item");
        }
    }

    #[test]
    fn client_decl_with_effort_string() {
        // Quoted form allows values that don't lex as bare idents.
        let src = r#"client c { model "opus" effort "xhigh" }"#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "parse errors: {:?}", errs);
        if let Item::Client(c) = &ast.unwrap().items[0] {
            assert!(matches!(&c.effort, Some((v, _)) if v == "xhigh"));
        } else {
            panic!("expected Client item");
        }
    }

    #[test]
    fn client_decl_with_extra_block() {
        let src = r#"
            client c {
                model "opus"
                extra {
                    thinking_budget "8000"
                    max_tokens      "32768"
                }
            }
        "#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "parse errors: {:?}", errs);
        if let Item::Client(c) = &ast.unwrap().items[0] {
            assert_eq!(c.extra.len(), 2);
            assert_eq!(c.extra[0].key, "thinking_budget");
            assert_eq!(c.extra[0].value, "8000");
            assert_eq!(c.extra[1].key, "max_tokens");
            assert_eq!(c.extra[1].value, "32768");
        } else {
            panic!("expected Client item");
        }
    }

    #[test]
    fn client_decl_extra_empty_is_ok() {
        let src = r#"client c { model "opus" extra { } }"#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "parse errors: {:?}", errs);
        if let Item::Client(c) = &ast.unwrap().items[0] {
            assert!(c.extra.is_empty());
        } else {
            panic!("expected Client item");
        }
    }

    #[test]
    fn top_level_tier_alias_parses() {
        let src = r#"
            client deep { model "opus" }
            tier expensive deep
        "#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "parse errors: {:?}", errs);
        let ast = ast.unwrap();
        assert_eq!(ast.items.len(), 2);
        if let Item::TierAlias(ta) = &ast.items[1] {
            assert_eq!(ta.name, "expensive");
            assert_eq!(ta.client_ref, "deep");
        } else {
            panic!("expected TierAlias item at index 1");
        }
    }

    #[test]
    fn top_level_tier_alias_with_custom_name() {
        // Non-tier-literal alias names should also work.
        let src = r#"
            client c { model "opus" }
            tier fast c
        "#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "parse errors: {:?}", errs);
        if let Item::TierAlias(ta) = &ast.unwrap().items[1] {
            assert_eq!(ta.name, "fast");
            assert_eq!(ta.client_ref, "c");
        } else {
            panic!("expected TierAlias item");
        }
    }

    #[test]
    fn agent_tier_field_parses() {
        let src = r#"
            client deep { model "opus" }
            tier expensive deep
            agent a { tier expensive description "task" }
        "#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "parse errors: {:?}", errs);
        if let Item::Agent(a) = &ast.unwrap().items[2] {
            assert!(matches!(&a.tier_ref, Some((n, _)) if n == "expensive"));
        } else {
            panic!("expected Agent item");
        }
    }

    #[test]
    fn client_decl_merges_multiple_extra_blocks() {
        // A user might (by accident or on purpose) split extras into multiple
        // blocks. The parser concatenates; duplicate detection happens later
        // in the compiler.
        let src = r#"
            client c {
                model "opus"
                extra { a "1" }
                extra { b "2" }
            }
        "#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "parse errors: {:?}", errs);
        if let Item::Client(c) = &ast.unwrap().items[0] {
            assert_eq!(c.extra.len(), 2);
            assert_eq!(c.extra[0].key, "a");
            assert_eq!(c.extra[1].key, "b");
        } else {
            panic!("expected Client item");
        }
    }

    #[test]
    fn agent_decl_minimal() {
        let src = r#"agent foo { description "do stuff" }"#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "{:?}", errs);
        let ast = ast.unwrap();
        if let Item::Agent(a) = &ast.items[0] {
            assert_eq!(a.name, "foo");
            assert!(matches!(&a.description, Some((d, _)) if d == "do stuff"));
        } else {
            panic!("expected Agent");
        }
    }

    #[test]
    fn agent_with_scope_and_deps() {
        let src = r#"
            agent worker {
                scope { owned ["src/"] read_only ["docs/"] }
                depends_on [other]
                max_retries 3
            }
        "#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "{:?}", errs);
        let ast = ast.unwrap();
        if let Item::Agent(a) = &ast.items[0] {
            let scope = a.scope.as_ref().unwrap();
            assert_eq!(scope.owned, vec!["src/"]);
            assert_eq!(scope.read_only, vec!["docs/"]);
            let (deps, _) = a.depends_on.as_ref().unwrap();
            assert_eq!(deps[0].0, "other");
            assert!(matches!(a.max_retries, Some((3, _))));
        }
    }

    #[test]
    fn agent_with_raw_prompt() {
        let src = "#\"\nFix the bug.\n\"#";
        let full = format!("agent x {{ prompt {} }}", src);
        let (ast, errs) = parse_str(&full);
        assert!(errs.is_empty(), "{:?}", errs);
        let ast = ast.unwrap();
        if let Item::Agent(a) = &ast.items[0] {
            assert!(a.prompt.is_some());
        }
    }

    #[test]
    fn workflow_decl() {
        let src = r#"workflow wf { steps [a b] max_parallel 2 }"#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "{:?}", errs);
        let ast = ast.unwrap();
        if let Item::Workflow(w) = &ast.items[0] {
            assert_eq!(w.name, "wf");
            let (steps, _) = w.steps.as_ref().unwrap();
            assert_eq!(steps.len(), 2);
            assert!(matches!(w.max_parallel, Some((2, _))));
        }
    }

    #[test]
    fn full_example_three_items() {
        let src = r#"
            client c { tier execution model "sonnet" }
            agent a { tier c description "task" }
            workflow w { steps [a] }
        "#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "{:?}", errs);
        assert_eq!(ast.unwrap().items.len(), 3);
    }

    /// `client` is no longer an agent field: an agent names a tier.
    #[test]
    fn agent_client_field_is_a_parse_error() {
        let (_, errs) = parse_str(r#"agent a { client c }"#);
        assert!(!errs.is_empty());
    }

    #[test]
    fn workflow_tiers_block_parses() {
        let src = r#"
            agent a { tier t }
            agent b { tier t }
            workflow w {
                tiers { a high b medium-codex }
                steps [a b]
            }
        "#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "{:?}", errs);
        let Item::Workflow(w) = &ast.unwrap().items[2] else {
            panic!("expected workflow");
        };
        let pairs: Vec<(&str, &str)> = w
            .tiers
            .iter()
            .map(|t| (t.agent.as_str(), t.tier.as_str()))
            .collect();
        assert_eq!(pairs, [("a", "high"), ("b", "medium-codex")]);
    }

    #[test]
    fn parse_error_missing_brace() {
        let src = "agent bad { description \"x\" ";
        let (_, errs) = parse_str(src);
        assert!(!errs.is_empty(), "expected parse error");
    }

    #[test]
    fn agent_with_memory_block_minimal() {
        let src = r#"agent x { memory { write_ns "findings" } }"#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "{:?}", errs);
        if let Item::Agent(a) = &ast.unwrap().items[0] {
            let mem = a.memory.as_ref().expect("memory block");
            assert_eq!(mem.write_ns.as_deref(), Some("findings"));
            assert!(mem.read_ns.is_empty());
            assert!(mem.importance.is_none());
        }
    }

    #[test]
    fn agent_with_memory_block_full() {
        let src = r#"
            agent scan {
                memory {
                    read_ns ["prior-audits" "shared"]
                    write_ns "scan-findings"
                    importance 0.9
                    staleness_sources ["src/"]
                }
            }
        "#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "{:?}", errs);
        if let Item::Agent(a) = &ast.unwrap().items[0] {
            let mem = a.memory.as_ref().expect("memory block");
            assert_eq!(mem.read_ns, vec!["prior-audits", "shared"]);
            assert_eq!(mem.write_ns.as_deref(), Some("scan-findings"));
            assert!(matches!(mem.importance, Some(v) if (v - 0.9).abs() < 1e-5));
            assert_eq!(mem.staleness_sources, vec!["src/"]);
        }
    }

    #[test]
    fn workflow_with_memory_block() {
        let src = r#"workflow wf { steps [a] memory { read_ns ["shared"] write_ns "wf-out" } }"#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "{:?}", errs);
        if let Item::Workflow(w) = &ast.unwrap().items[0] {
            let mem = w.memory.as_ref().expect("memory block");
            assert_eq!(mem.read_ns, vec!["shared"]);
            assert_eq!(mem.write_ns.as_deref(), Some("wf-out"));
        }
    }

    #[test]
    fn agent_memory_read_query_and_limit() {
        let src = r#"
            agent x {
                memory {
                    read_query "security vulnerabilities in auth"
                    read_limit 10
                }
            }
        "#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "{:?}", errs);
        if let Item::Agent(a) = &ast.unwrap().items[0] {
            let mem = a.memory.as_ref().expect("memory block");
            assert_eq!(
                mem.read_query.as_ref().map(|(s, _)| s.as_str()),
                Some("security vulnerabilities in auth")
            );
            assert_eq!(mem.read_limit.as_ref().map(|(n, _)| *n), Some(10));
        }
    }

    #[test]
    fn agent_memory_write_content_template() {
        let src = r##"
            agent scan {
                memory {
                    write_ns "findings"
                    write_content #"Findings: {{SUMMARY}} Files: {{FILES}}"#
                }
            }
        "##;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "{:?}", errs);
        if let Item::Agent(a) = &ast.unwrap().items[0] {
            let mem = a.memory.as_ref().expect("memory block");
            assert_eq!(mem.write_ns.as_deref(), Some("findings"));
            let (content, _) = mem.write_content.as_ref().expect("write_content");
            assert!(content.contains("{{SUMMARY}}"));
            assert!(content.contains("{{FILES}}"));
        }
    }

    #[test]
    fn agent_memory_all_new_fields_combined() {
        let src = r##"
            agent full {
                memory {
                    read_ns ["shared"]
                    write_ns "output"
                    importance 0.8
                    read_query "prior analysis results"
                    read_limit 15
                    write_content #"Agent: {{AGENT}} Summary: {{SUMMARY}}"#
                }
            }
        "##;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "{:?}", errs);
        if let Item::Agent(a) = &ast.unwrap().items[0] {
            let mem = a.memory.as_ref().expect("memory block");
            assert_eq!(mem.read_ns, vec!["shared"]);
            assert_eq!(mem.write_ns.as_deref(), Some("output"));
            assert!(matches!(mem.importance, Some(v) if (v - 0.8).abs() < 1e-5));
            assert_eq!(
                mem.read_query.as_ref().map(|(s, _)| s.as_str()),
                Some("prior analysis results")
            );
            assert_eq!(mem.read_limit.as_ref().map(|(n, _)| *n), Some(15));
            assert!(mem.write_content.is_some());
        }
    }

    // ── Loop tests ───────────────────────────────────────────────

    #[test]
    fn workflow_with_loop_verify_until() {
        let src = r#"
            agent a { description "impl" }
            agent b { description "test" }
            workflow w {
                steps [
                    a
                    loop {
                        agents [a b]
                        max_iterations 5
                        until { compile true test true }
                    }
                ]
            }
        "#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "{:?}", errs);
        if let Item::Workflow(w) = &ast.unwrap().items[2] {
            let (steps, _) = w.steps.as_ref().unwrap();
            assert_eq!(steps.len(), 2);
            assert!(matches!(&steps[0], StepItem::Agent(name, _) if name == "a"));
            if let StepItem::Loop(lb) = &steps[1] {
                assert_eq!(lb.agents.len(), 2);
                assert_eq!(lb.agents[0].0, "a");
                assert_eq!(lb.agents[1].0, "b");
                assert_eq!(lb.max_iterations, 5);
                assert!(matches!(&lb.until, UntilCondition::Verify(vb) if vb.compile && vb.test));
            } else {
                panic!("expected Loop step");
            }
        }
    }

    #[test]
    fn loop_branch_chain_default_is_none() {
        let src = r#"
            agent a { description "a" }
            agent j { description "j" }
            workflow w {
                steps [
                    loop {
                        agents [a]
                        max_iterations 3
                        until agent j
                    }
                ]
            }
        "#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "{:?}", errs);
        if let Item::Workflow(w) = &ast.unwrap().items[2] {
            let (steps, _) = w.steps.as_ref().unwrap();
            if let StepItem::Loop(lb) = &steps[0] {
                assert!(matches!(lb.branch_chain, BranchChainLit::None));
            }
        }
    }

    #[test]
    fn loop_branch_chain_stacked_parses() {
        let src = r#"
            agent a { description "a" }
            agent j { description "j" }
            workflow w {
                steps [
                    loop {
                        agents [a]
                        max_iterations 3
                        branch_chain stacked
                        until agent j
                    }
                ]
            }
        "#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "{:?}", errs);
        if let Item::Workflow(w) = &ast.unwrap().items[2] {
            let (steps, _) = w.steps.as_ref().unwrap();
            if let StepItem::Loop(lb) = &steps[0] {
                assert!(matches!(lb.branch_chain, BranchChainLit::Stacked));
            } else {
                panic!("expected Loop step");
            }
        }
    }

    #[test]
    fn workflow_with_loop_agent_until() {
        let src = r#"
            agent impl_agent { description "implement" }
            agent judge { description "evaluate" }
            workflow w {
                steps [
                    loop {
                        agents [impl_agent]
                        max_iterations 3
                        until agent judge
                    }
                ]
            }
        "#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "{:?}", errs);
        if let Item::Workflow(w) = &ast.unwrap().items[2] {
            let (steps, _) = w.steps.as_ref().unwrap();
            if let StepItem::Loop(lb) = &steps[0] {
                assert!(matches!(&lb.until, UntilCondition::Agent(name, _) if name == "judge"));
                assert_eq!(lb.max_iterations, 3);
            } else {
                panic!("expected Loop step");
            }
        }
    }

    // ── H0 / PR-4: `until … and …` ───────────────────────────────────

    /// Parse one loop block and hand back its `until` condition.
    fn until_of(body: &str) -> UntilCondition {
        let src = format!(
            r#"
            agent impl_agent {{ description "implement" }}
            agent judge {{ description "evaluate" }}
            workflow w {{
                steps [
                    loop {{
                        agents [impl_agent]
                        max_iterations 3
                        {body}
                    }}
                ]
            }}
        "#
        );
        let (ast, errs) = parse_str(&src);
        assert!(errs.is_empty(), "{errs:?}");
        let Item::Workflow(w) = &ast.unwrap().items[2] else {
            panic!("expected workflow");
        };
        let (steps, _) = w.steps.as_ref().unwrap();
        let StepItem::Loop(lb) = &steps[0] else {
            panic!("expected Loop step");
        };
        lb.until.clone()
    }

    #[test]
    fn until_composes_a_command_and_a_judge_with_and() {
        let until = until_of(r#"until command "cargo test --quiet" and agent judge"#);

        let UntilCondition::All(conditions, _) = until else {
            panic!("expected All, got {until:?}");
        };
        assert_eq!(conditions.len(), 2);
        assert!(
            matches!(&conditions[0], UntilCondition::Command(c, _) if c == "cargo test --quiet")
        );
        assert!(matches!(&conditions[1], UntilCondition::Agent(n, _) if n == "judge"));
    }

    #[test]
    fn until_and_accepts_a_verify_block_on_either_side() {
        let until = until_of("until { compile true test true } and agent judge");

        let UntilCondition::All(conditions, _) = until else {
            panic!("expected All, got {until:?}");
        };
        assert_eq!(conditions.len(), 2);
        assert!(matches!(&conditions[0], UntilCondition::Verify(v) if v.compile && v.test));
        assert!(matches!(&conditions[1], UntilCondition::Agent(n, _) if n == "judge"));
    }

    #[test]
    fn until_and_flattens_a_three_way_composition() {
        let until = until_of(r#"until { compile true } and command "cargo test" and agent judge"#);

        let UntilCondition::All(conditions, _) = until else {
            panic!("expected All, got {until:?}");
        };
        assert_eq!(conditions.len(), 3, "no nesting: {conditions:?}");
        assert!(
            conditions
                .iter()
                .all(|c| !matches!(c, UntilCondition::All(..))),
            "nested All survived flattening"
        );
    }

    #[test]
    fn a_single_until_condition_is_not_wrapped_in_all() {
        // Every existing script must keep parsing to exactly what it
        // parsed to before `and` existed.
        assert!(matches!(
            until_of("until agent judge"),
            UntilCondition::Agent(..)
        ));
        assert!(matches!(
            until_of(r#"until command "cargo check""#),
            UntilCondition::Command(..)
        ));
        assert!(matches!(
            until_of("until { compile true }"),
            UntilCondition::Verify(..)
        ));
    }

    #[test]
    fn and_is_a_soft_keyword_and_still_usable_as_a_name() {
        // `and` is matched as an identifier, not reserved in the lexer,
        // so a script that already has an agent called `and` keeps
        // working.
        let src = r#"
            agent and { description "unfortunately named" }
            workflow w {
                steps [and]
            }
        "#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "{errs:?}");
        assert!(ast.is_some());
    }

    #[test]
    fn workflow_with_loop_command_until() {
        let src = r#"
            agent fixer { description "fix" }
            workflow w {
                steps [
                    loop {
                        agents [fixer]
                        max_iterations 10
                        until command "cargo test --quiet"
                    }
                ]
            }
        "#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "{:?}", errs);
        if let Item::Workflow(w) = &ast.unwrap().items[1] {
            let (steps, _) = w.steps.as_ref().unwrap();
            if let StepItem::Loop(lb) = &steps[0] {
                assert!(
                    matches!(&lb.until, UntilCondition::Command(cmd, _) if cmd == "cargo test --quiet")
                );
                assert_eq!(lb.max_iterations, 10);
            } else {
                panic!("expected Loop step");
            }
        }
    }

    #[test]
    fn workflow_mixed_steps_and_loops() {
        let src = r#"
            agent a { description "first" }
            agent b { description "second" }
            agent c { description "third" }
            workflow w {
                steps [
                    a
                    loop {
                        agents [b]
                        max_iterations 3
                        until { test true }
                    }
                    c
                ]
            }
        "#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "{:?}", errs);
        if let Item::Workflow(w) = &ast.unwrap().items[3] {
            let (steps, _) = w.steps.as_ref().unwrap();
            assert_eq!(steps.len(), 3);
            assert!(matches!(&steps[0], StepItem::Agent(n, _) if n == "a"));
            assert!(matches!(&steps[1], StepItem::Loop(_)));
            assert!(matches!(&steps[2], StepItem::Agent(n, _) if n == "c"));
        }
    }

    // ── Graph / impact tests ─────────────────────────────────────

    #[test]
    fn scope_with_impact_scope() {
        let src = r#"
            agent x {
                scope {
                    owned ["src/"]
                    read_only ["docs/"]
                    impact_scope true
                }
            }
        "#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "{:?}", errs);
        if let Item::Agent(a) = &ast.unwrap().items[0] {
            let scope = a.scope.as_ref().unwrap();
            assert_eq!(scope.impact_scope.as_ref().map(|(v, _)| *v), Some(true));
        }
    }

    #[test]
    fn verify_with_impact_tests() {
        let src = r#"
            agent a { description "t" }
            workflow w {
                steps [a]
                verify { compile true impact_tests true }
            }
        "#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "{:?}", errs);
        if let Item::Workflow(w) = &ast.unwrap().items[1] {
            let v = w.verify.as_ref().unwrap();
            assert!(v.compile);
            assert!(v.impact_tests);
            assert!(!v.test);
        }
    }

    #[test]
    fn loop_until_impact_tests() {
        let src = r#"
            agent a { description "impl" }
            workflow w {
                steps [
                    loop {
                        agents [a]
                        max_iterations 3
                        until { compile true impact_tests true }
                    }
                ]
            }
        "#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "{:?}", errs);
        if let Item::Workflow(w) = &ast.unwrap().items[1] {
            let (steps, _) = w.steps.as_ref().unwrap();
            if let StepItem::Loop(lb) = &steps[0] {
                if let UntilCondition::Verify(vb) = &lb.until {
                    assert!(vb.compile);
                    assert!(vb.impact_tests);
                } else {
                    panic!("expected Verify until condition");
                }
            } else {
                panic!("expected Loop step");
            }
        }
    }

    #[test]
    fn agent_with_context_block() {
        let src = r#"
            agent x {
                description "impl"
                context {
                    callers_of ["src/auth/session.rs"]
                    tests_for  ["src/auth/"]
                    depth      3
                }
            }
        "#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "{:?}", errs);
        if let Item::Agent(a) = &ast.unwrap().items[0] {
            let ctx = a.context.as_ref().expect("context block");
            assert_eq!(ctx.callers_of, vec!["src/auth/session.rs"]);
            assert_eq!(ctx.tests_for, vec!["src/auth/"]);
            assert_eq!(ctx.depth.as_ref().map(|(n, _)| *n), Some(3));
        }
    }

    #[test]
    fn agent_context_block_minimal() {
        let src = r#"
            agent x {
                context {
                    callers_of ["src/lib.rs"]
                }
            }
        "#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "{:?}", errs);
        if let Item::Agent(a) = &ast.unwrap().items[0] {
            let ctx = a.context.as_ref().expect("context block");
            assert_eq!(ctx.callers_of, vec!["src/lib.rs"]);
            assert!(ctx.tests_for.is_empty());
            assert!(ctx.depth.is_none());
        }
    }

    // ── Named prompt declaration tests ────────────────────────────────────────

    #[test]
    fn prompt_decl_parses() {
        let src = r#"prompt my-prompt "do the thing""#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "{:?}", errs);
        let ast = ast.unwrap();
        assert_eq!(ast.items.len(), 1);
        if let Item::Prompt(p) = &ast.items[0] {
            assert_eq!(p.name, "my-prompt");
            assert_eq!(p.content, "do the thing");
        } else {
            panic!("expected Prompt item");
        }
    }

    #[test]
    fn prompt_decl_raw_string_parses() {
        let src = "prompt body #\"write to {{AGENT}}.md\"#";
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "{:?}", errs);
        if let Item::Prompt(p) = &ast.unwrap().items[0] {
            assert_eq!(p.name, "body");
            assert!(p.content.contains("{{AGENT}}"));
        } else {
            panic!("expected Prompt item");
        }
    }

    #[test]
    fn agent_prompt_ref_parses() {
        let src = r#"
            prompt my-p "text"
            agent x { prompt my-p }
        "#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "{:?}", errs);
        let ast = ast.unwrap();
        // items[0] = Prompt, items[1] = Agent
        if let Item::Agent(a) = &ast.items[1] {
            match a.prompt.as_ref().expect("prompt field") {
                (PromptSource::Ref(name, _), _) => assert_eq!(name, "my-p"),
                (PromptSource::Inline(_), _) => panic!("expected Ref, got Inline"),
            }
        } else {
            panic!("expected Agent item at index 1");
        }
    }

    #[test]
    fn agent_tools_field_parses() {
        let src = r#"agent x { tools ["Bash" "WebFetch"] }"#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "{:?}", errs);
        if let Item::Agent(a) = &ast.unwrap().items[0] {
            assert_eq!(a.tools, vec!["Bash", "WebFetch"]);
        } else {
            panic!("expected Agent item");
        }
    }

    #[test]
    fn agent_without_tools_has_empty_vec() {
        let src = r#"agent x { description "noop" }"#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "{:?}", errs);
        if let Item::Agent(a) = &ast.unwrap().items[0] {
            assert!(a.tools.is_empty());
        } else {
            panic!("expected Agent item");
        }
    }

    #[test]
    fn agent_prompt_inline_is_inline_variant() {
        let src = r#"agent x { prompt "inline text" }"#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "{:?}", errs);
        if let Item::Agent(a) = &ast.unwrap().items[0] {
            match a.prompt.as_ref().expect("prompt field") {
                (PromptSource::Inline(s), _) => assert_eq!(s, "inline text"),
                (PromptSource::Ref(_, _), _) => panic!("expected Inline, got Ref"),
            }
        } else {
            panic!("expected Agent item");
        }
    }

    // ── list entries with free fields / `for` blocks ──────────────

    fn workflow_steps(src: &str) -> Vec<StepItem> {
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "{:?}", errs);
        ast.unwrap()
            .items
            .into_iter()
            .find_map(|i| match i {
                Item::Workflow(w) => w.steps.map(|(s, _)| s),
                _ => None,
            })
            .expect("workflow steps")
    }

    #[test]
    fn list_param_entry_with_free_field() {
        let src = r#"
            agent a { description "a" }
            workflow w {
                param p [ { id "a" focus "x" } ]
                steps [a]
            }
        "#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "{:?}", errs);
        let Item::Workflow(w) = &ast.unwrap().items[1] else {
            panic!("expected workflow");
        };
        let Some(ParamShape::Roster(entries)) = &w.params[0].shape else {
            panic!("expected list param");
        };
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, "a");
        assert!(entries[0].tier.is_none());
        assert_eq!(entries[0].fields.len(), 1);
        assert_eq!(entries[0].fields[0].0, "focus");
        assert_eq!(entries[0].fields[0].1, "x");
    }

    #[test]
    fn list_param_repeated_builtin_field_is_kept_for_diagnostics() {
        let src = r#"
            agent a { description "a" }
            workflow w {
                param p [ { id "a" id "b" tier high } ]
                steps [a]
            }
        "#;
        let (ast, errs) = parse_str(src);
        assert!(errs.is_empty(), "{:?}", errs);
        let Item::Workflow(w) = &ast.unwrap().items[1] else {
            panic!("expected workflow");
        };
        let Some(ParamShape::Roster(entries)) = &w.params[0].shape else {
            panic!("expected list param");
        };
        assert_eq!(entries[0].id, "a");
        assert_eq!(entries[0].tier.as_ref().map(|(t, _)| t.as_str()), Some("high"));
        assert!(entries[0].fields.iter().any(|(k, v, _)| k == "id" && v == "b"));
    }

    #[test]
    fn for_block_parallel_with_peer_template_as_step() {
        let steps = workflow_steps(
            r##"
            agent a { description "a" }
            agent b { description "b" }
            agent c { description "c" }
            workflow w {
                steps [
                    for t in topics parallel { a b peer_template #"- {{peer}}"# }
                    c
                ]
            }
        "##,
        );
        assert_eq!(steps.len(), 2);
        let StepItem::For(fb) = &steps[0] else {
            panic!("expected For step");
        };
        assert_eq!(fb.var, "t");
        assert_eq!(fb.list, "topics");
        assert_eq!(fb.mode, ForMode::Parallel);
        let names: Vec<&str> = fb.agents.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["a", "b"]);
        assert_eq!(fb.peer_template.as_ref().map(|(t, _)| t.as_str()), Some("- {{peer}}"));
        assert!(matches!(&steps[1], StepItem::Agent(n, _) if n == "c"));
    }

    #[test]
    fn for_block_sequential_parses() {
        let steps = workflow_steps(
            r#"
            agent e { description "e" }
            workflow w { steps [ for c in chapters sequential { e } ] }
        "#,
        );
        let StepItem::For(fb) = &steps[0] else {
            panic!("expected For step");
        };
        assert_eq!(fb.mode, ForMode::Sequential);
        assert!(fb.peer_template.is_none());
    }

    #[test]
    fn for_block_inside_loop_parses() {
        let steps = workflow_steps(
            r#"
            agent r { description "r" }
            agent j { description "j" }
            workflow w {
                steps [
                    loop {
                        for t in topics parallel { r }
                        until agent j
                    }
                ]
            }
        "#,
        );
        let StepItem::Loop(lb) = &steps[0] else {
            panic!("expected Loop step");
        };
        assert_eq!(lb.fors.len(), 1);
        assert!(lb.agents.is_empty());
        assert!(lb.baseline_units.is_empty());
    }

    #[test]
    fn for_block_unknown_mode_is_a_parse_error() {
        let (_, errs) = parse_str(
            r#"
            agent a { description "a" }
            workflow w { steps [ for t in topics sideways { a } ] }
        "#,
        );
        assert!(!errs.is_empty());
    }

    #[test]
    fn for_block_with_empty_body_is_a_parse_error() {
        let (_, errs) = parse_str(
            r#"
            agent a { description "a" }
            workflow w { steps [ for t in topics parallel { } ] }
        "#,
        );
        // chumsky reports the alternative it backtracked to, not the custom
        // message, so only the presence of an error is asserted.
        assert!(!errs.is_empty());
    }

    #[test]
    fn for_block_with_two_peer_templates_is_a_parse_error() {
        let (_, errs) = parse_str(
            r#"
            agent a { description "a" }
            workflow w { steps [ for t in topics parallel { a peer_template "x" peer_template "y" } ] }
        "#,
        );
        assert!(!errs.is_empty());
    }

    #[test]
    fn for_block_over_a_json_file_parses() {
        let steps = workflow_steps(
            r#"
            agent worker { description "w" }
            workflow w { steps [ for q in json "out/items.json" parallel max 4 { worker } ] }
        "#,
        );
        let StepItem::For(fb) = &steps[0] else {
            panic!("expected For step");
        };
        assert_eq!(fb.var, "q");
        assert_eq!(fb.list, "json");
        assert_eq!(
            fb.json_source.as_ref().map(|(p, _)| p.as_str()),
            Some("out/items.json")
        );
        assert_eq!(fb.max_items.map(|(n, _)| n), Some(4));
        assert_eq!(fb.mode, ForMode::Parallel);
    }

    #[test]
    fn for_block_over_a_json_file_without_max_parses() {
        let steps = workflow_steps(
            r#"
            agent worker { description "w" }
            workflow w { steps [ loop { for q in json "out/i-v{{PREV_ITER}}.json" parallel { worker } until agent worker } ] }
        "#,
        );
        let StepItem::Loop(lb) = &steps[0] else {
            panic!("expected Loop step");
        };
        assert_eq!(
            lb.fors[0].json_source.as_ref().map(|(p, _)| p.as_str()),
            Some("out/i-v{{PREV_ITER}}.json")
        );
        assert!(lb.fors[0].max_items.is_none());
    }

    #[test]
    fn a_list_param_named_json_is_still_a_list_param() {
        let steps = workflow_steps(
            r#"
            agent a { description "a" }
            workflow w { steps [ for t in json parallel { a } ] }
        "#,
        );
        let StepItem::For(fb) = &steps[0] else {
            panic!("expected For step");
        };
        assert_eq!(fb.list, "json");
        assert!(fb.json_source.is_none());
    }

    #[test]
    fn agent_named_parallel_still_works_as_a_step() {
        let steps = workflow_steps(
            r#"
            agent parallel { description "p" }
            agent for { description "f" }
            workflow w { steps [ parallel for ] }
        "#,
        );
        assert!(matches!(&steps[0], StepItem::Agent(n, _) if n == "parallel"));
        assert!(matches!(&steps[1], StepItem::Agent(n, _) if n == "for"));
    }

    #[test]
    fn list_literal_parses_free_fields_and_tiers() {
        let entries =
            parse_list_literal(r#"[{id "a" focus "x"} {id "b" tier high-codex}]"#).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].fields[0].0, "focus");
        assert_eq!(entries[1].tier.as_ref().map(|(t, _)| t.as_str()), Some("high-codex"));
        // A model is never an item field: models live in the profile.
        assert!(parse_list_literal(r#"[{id "b" model "claude:opus"}]"#).is_err());
    }

    #[test]
    fn list_literal_rejects_trailing_garbage() {
        assert!(parse_list_literal(r#"[{id "a"}] extra"#).is_err());
    }
}
