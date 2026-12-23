# Harness changes

What was changed in the parts of gaviero that steer agents, why, and whether it worked: the built-in prompts, loop and write gates, retrieval settings and the example workflows in `crates/gaviero-dsl/examples/`.

Read this before changing one of them. An entry is evidence, not a locked decision: it says what was seen at the time, on the model named.

How to keep it:

- Newest entry first. One entry per change, at most ten lines.
- When a result is known, edit the entry. Do not add a second one.
- `Expected` must be something that can be checked. `Observed` says how it was checked, or `not measured yet`.
- `Status` is `open`, `holds`, `did not hold` or `replaced by <date and title>`.
- A changed editor prompt needs a new entry with an `Editor prompt` line. The test `the_newest_recorded_editor_prompt_is_the_current_one` fails without it and prints the digest to write. HISTORY shows the same digest for every turn (section TOTALS).

## Entries

### 2026-12-21 — `claude:sonnet` means Sonnet 5.6

- Area: model alias pin (`SONNET_ALIAS_CLI_MODEL` in `crates/gaviero-core/src/swarm/backend/shared.rs`): new chats without `agent.model`, `gaviero-cli` without `--model`, Overview summaries, and the `sonnet` client of the example profiles (tier `medium`)
- Problem: the alias still sent `claude-sonnet-5`, two versions behind at the same price ($2 / $10 per million tokens), so no tier could use Sonnet 5.6.
- Change: the bare `sonnet` alias (and `sonnet[1m]`) is sent as `claude-sonnet-5-6`. The example profiles stay as they are: Sonnet at `medium` for tier `medium`, Opus for tier `high`. Do not answer a weak Sonnet result with `xhigh`: on FrontierCode 2.0 Sonnet 5.6 `xhigh` scores 52.1% at $1.61 per task, Opus 5.6 `medium` 56%, and Opus 5.6 `low` costs $1.28 (Anthropic launch page and system card §8.4). Move the agent to the Opus tier instead.
- Expected: `claude:sonnet` turns show `model_resolved` `claude:claude-sonnet-5-6` in HISTORY, with no dispatch error on Claude Code 2.1.354.
- Observed: four read-only questions about this repository, one run each: Sonnet 5.6 `medium` 4 of 4 right for $1.12, Opus 5.5 `xhigh` 4 of 4 for $2.06, Opus 5.6 `medium` 4 of 4 for $2.29, Haiku 5.5 `medium` 3 of 4 for $0.08. No coding task measured yet.
- Model: Sonnet 5.6 (was Sonnet 5)
- Status: open

### 2026-12-21 — `claude:opus` means Opus 5.6

- Area: model alias pin (`OPUS_ALIAS_CLI_MODEL` in `crates/gaviero-core/src/swarm/backend/shared.rs`), so every `claude:opus` chat and every profile tier on the `opus` client (`high` in `default.gaviero`)
- Problem: Opus 5.6 shipped; the Claude Code model catalog (fetched 2026-12-21) now maps `opus` → `claude-opus-5-6`, while gaviero still pinned `opus` to `claude-opus-5-5`.
- Change: the bare `opus` alias (and `opus[1m]`) is sent as `claude-opus-5-6`; the picker offers `claude-opus-5-6` and still `claude-opus-5-5`, which stays a valid explicit pin.
- Expected: new `claude:opus` turns show `model_resolved` `claude:claude-opus-5-6` in HISTORY and `model_reported` `claude-opus-5-6`, with no dispatch error on Claude Code 2.1.354.
- Observed: not measured yet
- Model: Opus 5.6 (was Opus 5.5)
- Status: open

### 2026-12-20 — The ask tool says the user can type their own answer

- Area: tool description (`ask_user_question` for `dsh:` / `agy:`, `AskUserQuestion` of the in-process loop — `ASK_TOOL_DESCRIPTION` and the `options` schema in `crates/gaviero-core/src/ask_user.rs`)
- Problem: the TUI question overlay now always offers a "type your own answer" row after the model's options, but these models were not told, unlike Claude, whose native tool says "Other" is always there. They could add their own "Other" option or read a typed answer as an unknown label.
- Change: the description says the user can always type their own answer and it comes back as written; the `options` description says not to add an "Other" option.
- Expected: no "Other" / "Something else" options in `dsh:` / `agy:` / `deepseek:` questions, and a typed answer acted on like a picked one. Check the questions in HISTORY over two weeks of use.
- Observed: not measured yet
- Model: any using these tools (DeepSeek, Gemini through agy, local models)
- Status: open

### 2026-12-17 — Scratch folders are the only place outside the workspace

- Area: prompt block `<scratch_folders>`, permissions
- Problem: agents used `/tmp`, the home folder and folders beside the repository for tests and clones, because the block only offered the scratch folders for downloads and experiments. Codex and dsh could not even write there.
- Change: the block names them as the only place, says they may be deleted at any time, and asks for results and the script behind them in the workspace. `TMPDIR` points there, the Codex and dsh sandboxes open them, and a write elsewhere asks or is refused.
- Expected: no new agent files in `/tmp`, the home folder or beside a repository. `decision: ask|deny` rows in `.gaviero/egress/hooks.ndjson` get rarer within two weeks and are real writes elsewhere, not misread commands.
- Observed: before use, 6,000 past Claude calls of this project were put through the check: 160 stopped, every one looked at was a real write elsewhere. One small run each of Claude and `agy:`, and `dsh:` against a fake server: scratch and `mktemp` worked, the folder beside the repository was refused. A script that picks its own path is not seen. Effect on daily work: not measured yet.
- Model: any
- Status: open

### 2026-12-16 — Turns and runs record the gaviero version and the real model

- Area: logs
- Problem: a log line said `claude:opus`, which has meant different models over time, and no record told which gaviero build or prompt produced a turn.
- Change: HISTORY turns and swarm run records store the build, the digests of the editor prompt and of the injected GAVIERO.md files, and the resolved model id.
- Expected: for any later turn, the build, the prompt and the model can be read from the log alone.
- Observed: not measured yet
- Model: any
- Editor prompt: `64dcd6b92013`
- Status: open

### 2026-12-16 — Loop prompts can list the earlier failed passes

- Area: loops
- Problem: the judge's reason for refusing a pass never reached the next pass; only test output did.
- Change: opt-in placeholder `{{ATTEMPTS}}`, first used in `fix_loop.gaviero`.
- Expected: fewer passes refused for a reason already given in the same loop. Compare at least ten `fix_loop` runs with and ten without the placeholder.
- Observed: not measured yet. Outside evidence: telling a model which proposals were rejected cut repeats from 0.30 to 0.09 (https://arxiv.org/abs/2610.15738).
- Model: any
- Status: open

### 2026-12-09 — Memory search without full-text matching

- Area: retrieval
- Problem: a full-text arm ran next to vector search without proof that it helped.
- Change: the full-text arm was removed; retrieval is vector-only. The `memories_fts` table is kept but not queried.
- Expected: keep the arm only if it adds at least 0.02 to mean nDCG@5.
- Observed: it added 0.0000 in the ablation.
- Model: none (no language model involved)
- Status: holds

### 2026-08-20 — codebase_review stops on the module count, not on a judge

- Area: example workflow, loop gate
- Problem: the loop has to stop after the last module. A judge decided that (`bbb3bf3c`, 2026-05-02) and was replaced by a command probe after runs hit the iteration limit (`3fef9014`, 2026-05-04). The rewrite of 2026-08-20 (`0a7e7294`) brought a judge back and overran again: an unreadable verdict counted as "not done".
- Change: gaviero reads `MODULE_COUNT` from the inventory itself before it asks the judge (`f59d076c`).
- Expected: the loop ends at the module count whatever the judge writes.
- Observed: not measured since the change
- Model: claude:sonnet as judge
- Status: open. Lesson so far: use a deterministic check for anything that can be counted.
