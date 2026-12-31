# Harness changes

What was changed in the parts of gaviero that steer agents, why, and whether it worked: the built-in prompts, loop and write gates, retrieval settings and the example workflows in `crates/gaviero-dsl/examples/`.

Read this before changing one of them. An entry is evidence, not a locked decision: it says what was seen at the time, on the model named.

Before you change something:

- Start from something seen in a run, and name it in `Problem`. When an idea comes from somewhere else, say so there: it has less behind it.
- Put the change where it costs least. First a skill, which is read only when it is used. Then a script a skill or a workflow calls. Then a hook, a gate or a check. Text that is always in the prompt comes last: every turn pays for it, and each added rule weakens the others.
- Looking into a run may end without a change. `no lesson` (nothing here would help another run) and `unclear cause` (the failure is real, its reason is not known) are results too. Write one of them in `Observed` rather than inventing a rule.
- Before you adopt a new ban or block, replay past tool calls through it. Write how many calls it would have stopped and how many of those were fine. The entry "Scratch folders are the only place outside the workspace" (2026-12-17) shows how.
- `gaviero-cli --history-stats` compares gaviero versions and models by files kept and reverted and by failed tool calls. It shows where to look, not what caused a difference.

How to keep it:

- Newest entry first. One entry per change, at most ten lines.
- When a result is known, edit the entry. Do not add a second one.
- `Expected` must be something that can be checked. `Observed` says how it was checked, or `not measured yet`.
- `Status` is `open`, `holds`, `did not hold` or `replaced by <date and title>`.
- A changed editor prompt needs a new entry with an `Editor prompt` line. The test `the_newest_recorded_editor_prompt_is_the_current_one` fails without it and prints the digest to write. HISTORY shows the same digest for every turn (section TOTALS).

## Entries

### 2026-12-30 — `deepseek:` / `llamacpp:` agents get web tools, sub-agents, background commands and the run's MCP servers

- Area: tools of the in-process agent loop (`crates/gaviero-core/src/agent_session/tool_agent/tools/`, `mcp_servers.rs`), chat and SWARM
- Problem: the user's `agent.availableTools` named `WebFetch`, `WebSearch` and `Agent`, and the loop had none of them (a probe). SWARM agents got no MCP server, though Claude's get all; `Bash` had one timeout for every command and no background mode (both read in the code).
- Change: `WebFetch` (a page as Markdown, in parts), `WebSearch` (the user's own SearXNG, only with `agent.toolAgent.searxngUrl`), `Agent` (one level deep, same rules as its parent), a timeout per `Bash` call, `run_in_background` with `BashOutput` and `KillShell`. SWARM agents reach gaviero's tools, context7 and `mcp.extraServers`. What a command started ends with its timeout, background commands with the turn.
- Expected: no notice in chat about `WebFetch` or `Agent`; long builds run without stopping at 120 s. It is wrong if small models lose themselves in the longer tool list: compare failed tool calls with `gaviero-cli --history-stats`.
- Observed: unit tests beside each tool, `tests/tool_agent_swarm.rs` for both providers; live with qwen4-35b-a3b: `the_model_searches_the_web`, `a_sub_agent_finds_a_word`. A long background build, a SWARM run with MCP and a DeepSeek run: not measured yet.
- Model: any on these two providers
- Status: open

### 2026-12-30 — `deepseek:` / `llamacpp:` turns stay inside the context window and remember earlier tool results

- Area: context of the in-process agent loop (`tool_agent/conversation.rs`, `transcript.rs`), chat replay
- Problem: a turn that filled the window failed with HTTP 400 (a probe); only the replay between turns was ever shortened. The next turn knew the text of earlier ones, not which tools had run or what they returned (read in the code).
- Change: at 80 % of the window the results of old tools are emptied; if that is not enough, the model writes a summary that takes the place of all but the last rounds. A request refused as too long is shortened and sent once more. `Read` returns at most 64 KB. A chat's tool calls and results are saved beside it, secrets redacted, and replayed.
- Expected: no turn ends with `exceed_context_size_error`, and "what did that file say?" is answered without reading it again. It is wrong if agents repeat work after the status line "Context nearly full: shortened it...".
- Observed: live with qwen4-35b-a3b (window 131,072): one shortening from 115,291 to 3,109 tokens, after which the answer still named what was agreed at the start; the next turn quoted a tool result. How good summaries of real, long work are, and DeepSeek: not measured yet.
- Model: any on these two providers
- Status: open

### 2026-12-30 — `deepseek:` / `llamacpp:` turns survive a broken tool call and a loading server

- Area: the in-process agent loop (`tool_agent/agent_loop.rs`, `client.rs`, `loading.rs`), chat and SWARM
- Problem: a tool call whose arguments were not valid JSON ended the turn, and a server that was still loading its model ended it after about 8 s (two probes). The user's server stops when idle and loads again on demand.
- Change: a call that cannot be read gets an error as its result, with the text that was sent, so the model can send it again; other calls of the same reply still run. While the server loads, the turn waits up to 5 minutes, says so, and can be cancelled.
- Expected: no turn ends with a JSON error or "Loading model". It is wrong if a model sends the same broken call again and again until the repeat guard stops it.
- Observed: tests in the three files, with scripted replies and a mock server; the probe that ended with a JSON error now prints `recovered`. How often a real model corrects its call, and a real cold start: not measured yet.
- Model: any on these two providers
- Status: open

### 2026-12-30 — Swarm agents on `deepseek:` / `llamacpp:` answer in order, run commands and stop when told

- Area: the in-process agent loop in SWARM, `gaviero-cli` and one-shot calls (`crates/gaviero-core/src/swarm/backend/deepseek.rs`, `agent_session/tool_agent/`)
- Problem: with a mock server 20 of 20 long answers came back scrambled or cut, reasoning stood in the answer that merge, judge and planner parse, `Bash` always failed ("missing observer"), a call that allows no tools was offered Write and Edit, and a cancelled agent wrote 29 more files in 3 s.
- Change: events keep their order, reasoning travels apart from the answer, no tools allowed means none, and `Bash` runs under the usual policy; what would need a question is refused. When its stream is dropped the agent stops, closes its request, ends a running command and takes back what its edit tools wrote.
- Expected: judges and merges on these providers parse as often as on Claude, and `Bash` calls stop failing with "missing observer". It is wrong if work is missing after a timeout that Claude would have left in place.
- Observed: `tests/tool_agent_swarm.rs` for both providers; `tests/llamacpp_live.rs` with qwen4-35b-a3b on a local llama-server. A whole SWARM run: not measured yet.
- Model: any on these two providers
- Status: open

### 2026-12-26 — The Write Gate writes exactly what was decided

- Area: Write Gate (`crates/gaviero-core/src/diff_engine.rs`, `write_gate.rs`), review of `dsh:` / `agy:` writes in SWARM and `gaviero-cli`
- Problem: with every hunk accepted the file was not the proposed one in 19 % of 20,000 random texts with many equal lines, and in 94 % of those with Windows line ends. Files with uncommitted edits skipped the review of `dsh:` / `agy:` writes altogether (reproduced by a test).
- Change: hunk positions are counted, the gate works on the same lines as the diff and no longer repairs the last newline. A file that was changed before the turn is compared with what it held then.
- Expected: accepting everything gives the agent's file byte for byte, also when it adds or drops the last newline. In SWARM runs without worktrees more files are named as changed: those that had uncommitted edits before.
- Observed: random tests over all line ends pass (`what_is_decided_is_what_is_written`, `splice_and_the_write_gate_agree`). Real runs: not measured yet.
- Model: any
- Status: open

### 2026-12-26 — The newest memory wins

- Area: memory writes and retrieval (`crates/gaviero-core/src/memory/store/write.rs`, `near_duplicates.rs`)
- Problem: a correction that read almost like the old memory was dropped as a duplicate, and the old text stayed (reproduced). Where both were stored, both could reach the prompt: in 134 memories of this repo, 14 pairs of one type corrected or repeated each other.
- Change: a new text replaces near-duplicates at its scope (cosine 0.95 and 75 % of the words), but an agent never replaces a memory the user wrote. Automatic injection leaves out a record when a newer one of its type is at least 0.89 similar. The clean-up pass keeps the newer row; it kept the older one on equal trust.
- Expected: no two versions of one fact in a `<project_memory>` block. It is wrong if a needed memory shows `outdated_by_newer` in `gaviero-cli --manifest-last`: look after two weeks.
- Observed: 9 real pairs separate at 0.89 (ignored test in `memory_eval_harness.rs`); the three eval fixtures do not change. Real use: not measured yet.
- Model: any
- Status: open

### 2026-12-26 — What to write into a memory flag

- Area: editor prompt (`TURN_ANNOTATIONS_CONVENTION`)
- Problem: many stored flags describe the state of the work and are wrong a day later: 268 memories of this workspace contain "uncommitted" (`gaviero-cli --forget-query uncommitted --forget-dry-run`). Agents also left a wrong memory in place when the turn was about something else.
- Change: no work status; a decision with its reason, a lesson with the rule to follow; replace a wrong injected memory even off topic. About 85 tokens more per system prompt.
- Expected: fewer new flags with "uncommitted" or "not executed", more flags with `supersedes`: compare the two weeks before and after.
- Observed: not measured yet
- Model: any
- Editor prompt: `968d4db76426`
- Status: open

### 2026-12-23 — `best_of_N` runs separate attempts and a judge that does not know them picks

- Area: workflow strategy (`strategy best_of_N`, `gaviero-cli --attempts`; `crates/gaviero-core/src/swarm/best_of.rs`)
- Problem: the attempts ran in the same folder, so each one built on the one before, and "best" meant the most changed files. Found by reading the code, not in a run.
- Change: every attempt starts from the same commit in its own worktree. One that fails, or does not pass the workflow's `verify` checks, is dropped. The agent's own model picks among the rest from the task and the diffs, without knowing which attempt is which. At most 5 attempts, one per pass in loops, an error without worktrees. Off unless a script or `--attempts` asks for it.
- Expected: fewer runs that end with a broken result, for N times the cost plus one judge call. It is wrong if the pick is no better than the first attempt that passed: over ten runs, compare the two yourself.
- Observed: tests with scripted agents only: attempts stay apart, failing ones are dropped, the judge's prompt names no attempt. A first version checked attempts in the cargo folder all worktrees share and gave two agents running side by side each other's results; each agent has its own folder now. Quality of the pick: not measured yet.
- Model: any
- Status: open

### 2026-12-23 — A check of your own after each chat turn

- Area: chat turns (`turnReview.checkCommand`; `crates/gaviero-core/src/turn_check.rs`, `crates/gaviero-tui/src/app/turn_check.rs`)
- Problem: a chat turn ended with the agent's own word that the work is done; whether it builds came out only when the user tried. This comes from the outcome checks of google-research/harness2, not from one of our runs.
- Change: with a command set (empty by default), gaviero runs it after a completed turn that changed files, for every provider, and shows the result in the TURN REVIEW. `f` types a failure into the chat box and the user sends it. A failed check pauses the prompt queue. The command is the one from when the turn started, never one from an undecided settings change.
- Expected: broken turns are seen before they are accepted. It is wrong if checks make reviews wait or `f` is never used: look after two weeks with a command set.
- Observed: tests with scripted agents only; no real use yet.
- Model: any
- Status: open

### 2026-12-23 — Loop judges see the diff before the worker's own account

- Area: judge prompts (`{{ITER_EVIDENCE}}`, `crates/gaviero-core/src/swarm/iter_diff.rs`; the judge of `fix_loop.gaviero`)
- Problem: a judge got the worker's summary and file names, and `fix_loop` sent it to the worker's note first. A judge that starts from the worker's account tends to agree with it.
- Change: the placeholder adds the diff of every file the loop changed since the run started: at most 20 KB, the workers' `produces` files last, protected files only named, a file list without git. `fix_loop` tells the judge to decide from the diff and the code, then read the note as a claim to check.
- Expected: fewer passes accepted that a person later rejects. Compare the first verdicts of ten `fix_loop` runs with your own reading of the diff. Judge prompts grow by up to about 6,000 tokens.
- Observed: mock runs only: the diff reaches the judge from the working tree and from a worktree branch. Verdict quality: not measured yet.
- Model: any
- Status: open

### 2026-12-23 — A rejected turn lowers the trust of what it taught

- Area: retrieval (memory trust; `demote_rejected_turn` in `crates/gaviero-core/src/memory/writer.rs`)
- Problem: when the user threw away every change of a turn, the "decisions" and "lessons" that turn wrote kept full trust and came back in later prompts as project facts.
- Change: a review that rejects every file, or an undo, lowers the trust of that turn's memories the way `memory_flag` does, with a `turn_rejected` audit row holding the old value. User-written memories and preferences keep theirs; a partly rejected turn changes nothing.
- Expected: memories of rejected turns appear less often in `<project_memory>`. It is wrong when a good memory sinks because only the edits were bad: look at the `turn_rejected` rows after two weeks.
- Observed: not measured yet
- Model: any
- Status: open

### 2026-12-23 — A loop that does not pass fails the run

- Area: loop gates (`loop { }` in scripts; `SwarmResult::incomplete` in `crates/gaviero-core/src/swarm/pipeline.rs`)
- Problem: a loop that used up `max_iterations` with a gate or judge that always failed ended as `success`, and `gaviero-cli` exited with 0. A run cut short by its budget did the same. Nobody reading the exit code could tell "fixed" from "gave up".
- Change: such a run ends as "completed with failures" and names the loop or the budget; files stay and later steps run. `on_exhausted accept` in the loop opts out; the `deep-explore` example uses it.
- Expected: every run whose loop did not pass shows an `INCOMPLETE` line. Loops written to stop at their limit need `on_exhausted accept`; look for false failures in the SWARM history over two weeks.
- Observed: mock runs of both gate kinds, an irreconcilable judge, a repeated refusal and a spent budget all fail now. Real use: not measured yet.
- Model: any
- Status: open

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
