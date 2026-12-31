# gaviero-tui

## Overview

Interactive terminal editor and workspace for Gaviero. A multi-tab code editor, file tree, git integration, agent chat, turn history, and embedded terminal in one full-screen TUI. All execution logic lives in [`gaviero-core`](../gaviero-core/README.md); this crate handles rendering and input only.

## Installation

```bash
cargo build  -p gaviero-tui
cargo run    -p gaviero-tui        # launch in current directory
cargo test   -p gaviero-tui
cargo clippy -p gaviero-tui
```

Binary name: `gaviero`.

## Usage

```bash
gaviero                                        # current directory
gaviero /path/to/repo                          # single-folder workspace
gaviero /path/to/workspace.gaviero-workspace   # multi-folder workspace
gaviero --folder /path/to/dir                  # plain folder, even if it holds a workspace file
gaviero --sessions                             # session host: reopen the last set of sessions
gaviero --sessions /path/to/repo               # session host with only this session
gaviero --pick [PATH]                          # choose the folder in a folder browser first (starts at PATH)
```

`gaviero --sessions` runs several gaviero sessions in one terminal, each a full `gaviero` process, under a one-row tab bar. Alt+Left / Alt+Right switch sessions (or click a tab), Alt+Shift+Left / Alt+Shift+Right (or Alt+J / Alt+K) move the current tab one place (the order is kept for the next start), Alt+N opens a new one in a folder browser over the whole disk (the empty box lists recent paths, the start folder, home and every drive; type a folder / `.gaviero-workspace` path with Tab completion, → enters the selected folder, ← goes to the parent, Enter opens the selection — a listed folder shows itself first), Alt+Q or a click on the `x` at the start of a tab closes that tab and ends its gaviero (it saves its session state; a session that has not exited after 3 s is killed), and the tab before it becomes current. Ctrl+Q quits the host the same way, keeping every tab for the next start; inside the host Ctrl+Q never reaches a session. (Alt+X is not used: Windows keeps it.) Both act at once unless something would be lost — an agent, a swarm or a shell command running, or unsaved files — in which case a popup lists it per tab and only `y` goes ahead. A tab, the current one included, ends in up to two badges, each a letter the size of the tab's label (`A`, `S`) on a cell of the state's colour; the tab widens while they show. `A` is the agent's: green while an agent or a swarm runs, yellow while it waits for you to continue the turn (a permission prompt or an agent's question), blue once it finished — while a turn review is pending, or once it ended while you were elsewhere. `S` is the shells': green while a command runs in one of the session's shells, yellow when that command seems to wait for you, blue once one finished while you were elsewhere. Yellow is certain when the program rings the bell or sends a desktop notification (OSC 9, 777 or 99); otherwise it is a guess, made after 5 seconds with no output and no typing: a full-screen program sitting idle (vim, less), or a line left unfinished like `Password: ` or `[y/N] `. A long silent step that leaves a half-written line can show yellow by mistake. Typing in that shell turns it green again (seen through the shell integration gaviero injects into bash, zsh, fish and PowerShell 7.2+; other shells never show it). Making a tab current keeps both; a finished badge clears when you leave the tab again, or as soon as new work starts in it. A tab closes when its gaviero exits; the host exits after the last one. Without a path the host reopens the sessions open when it last ended, else the current directory. Only one host runs at a time: a second `gaviero --sessions` (for example from a shell profile in a new terminal) prints a warning and exits without opening anything — switch to the running host instead. When a new build is installed (`scripts/deploy.ps1`), the host restarts itself and every tab onto it once no tab has an agent, a swarm or a shell command running or unsaved files and you have not typed into it for 15 s; the same tabs reopen, with the same one current. Until then the tab bar says what it is waiting for. A host started with `GAVIERO_NO_SUPERVISOR` (or without a terminal) cannot restart itself and says so once. On Linux and macOS, Shift+Enter reaches a session (as its chat newline) only when the terminal speaks the kitty keyboard protocol: kitty, foot, Alacritty, WezTerm, Ghostty, or Konsole with its profile's "Kitty keyboard protocol" option on. Elsewhere use Alt+Enter. Windows is the tested platform.

**Overview tab.** The host's first tab, `Overview` (gold), is always there: it cannot be closed, moved or renamed, Alt+Left/Right reach it (it sits before the first tab and after the last) and Alt+Home jumps to it — Alt+Home again goes back to the tab you came from. It shows every gaviero project on this machine, whether its gaviero runs in this host, in another terminal, or as a `gaviero-cli` run: projects with something running, plus any active in the last 7 days. At the top, **NEEDS YOU** lists, oldest first, what waits for you: a permission or an agent's question, a pending turn review (also of projects whose gaviero is closed), a run that failed or was interrupted, and turns or runs that finished while you were elsewhere. Below, one card per project (a `.gaviero-workspace` is one card): what runs now, today's turns and run cost, a plain-language **summary** of the recent work and where you stand. The summary covers the latest stretch of work since a `/reset`, plus up to four earlier stretches (from any of the project's conversations) that were active in the 48 h before it; each gets one line naming its conversation (`14:05–15:30 · 'Parser' — Added the lexer and chose logos`), newest first, mixed with the SWARM and `gaviero-cli` runs of that window. A model writes them — `claude:sonnet` unless `overview.summary.model` says otherwise — only while the Overview is on screen, once per stretch, and again for the current stretch only after new turns ended in it; the cache lives in `~/.local/share/gaviero/overview/` (`%LOCALAPPDATA%\gaviero\overview\`, `GAVIERO_OVERVIEW_DIR` moves it). `↻` marks a summary being updated, `…` one not written yet. Set `"overview": { "summary": { "enabled": false } }` in a project's settings to keep its history away from any model; its card then shows the last things done literally (the agent's one-line summary of each turn, files changed and how many you kept or reverted). Then comes where you stand — your own note, else the agent's latest summary, plus how many follow-ups you pinned, how many of them an agent says are done (`done?`), and how many open questions the agents left. A footer at the bottom of the tab lists the keys that work where you are (the board's, the summary view's or the follow-ups view's; up to three rows on a narrow terminal, none when the window is too short to spare them). Keys: ↑/↓ (or j/k) select, PgUp/PgDn move five rows, Home/End go to the first/last, Enter goes there (the project's tab, and the conversation that waits; opens a tab for a closed project; says so when it runs in another terminal; a `gaviero-cli` run goes to the shell tab that started it on Linux, else shows its result), Space expands a card (every summary line, every open question), `s` opens the project's **summary view** (each stretch of work with its conversation, its turns and model, the model's few sentences about it, and "more work described" or "no follow-up described"; Space unfolds the details of each — what each prompt asked and what the agent said it did, files kept and reverted, the decisions and notes the agents flagged, the open questions, and what the latest response says is left: next steps, commands to run, blocked / in-progress / not-run lines and its closing lines — read from the project's HISTORY without a model; then the runs of the window; ↑/↓ and PgUp/PgDn scroll, Enter goes there, `r` refreshes and retries failed summaries, Esc goes back; turns from before `/reset` was recorded in HISTORY show as "no /reset recorded"), `d` dismisses a finished or failed item, `n` edits the project's note (stored in its `.gaviero/standing.md`, never shown to agents; empty removes it), `f` opens the project's **follow-ups** (your pinned items, `★`, then the agents' open questions, `?`; `p` pins a question or unpins an item, `d` closes a pinned item or dismisses a question, `x` says an agent's "done" is wrong, Esc or `f` goes back — up to 5 pins, stored in the project's `.gaviero/follow-ups.json`, go into every new chat of the project, which can only mark one `done?` for you to confirm), `r` refreshes (it also refreshes every 2 s). The tab's label counts the strip: amber for waits and failures, blue for reviews and finishes. Finished items also clear when you visit their tab. Every gaviero writes a small status file for this (`~/.local/share/gaviero/status/`, `%LOCALAPPDATA%\gaviero\status\`; `GAVIERO_STATUS_DIR` moves it); SSH tabs are listed with their badge state only.

**SSH tabs.** In the Alt+N picker, Ctrl+T switches between **Local** and **SSH**. In SSH mode type `host` or `host:/path` (`host:~/path` works too); the list offers the `Host` aliases from `~/.ssh/config` and recent SSH tabs. The tab runs Windows' own OpenSSH (`%SystemRoot%\System32\OpenSSH\ssh.exe`; `ssh` elsewhere), which starts gaviero on that machine through your login shell, so keys, mouse, tab badges and the close guard work as in a local tab, and ssh's own prompts (password, host key) appear in the tab. With no path the remote gaviero opens its folder browser (`gaviero --pick`) and the tab takes the folder you choose there as its name (`host:folder`) and for reopening. gaviero must be installed on the remote; when it is not on the login PATH, set its location in the host state file (`session-host.json` in gaviero's data folder — `%APPDATA%\gaviero\` on Windows, `~/.local/share/gaviero/` on Linux): `"sshHosts": { "myhost": { "gaviero": "~/.cargo/bin/gaviero" } }`. Closing an SSH tab ends the connection at once and the remote gaviero saves its session as it exits. No gaviero stays behind on the remote when its connection closes, however it was started (an SSH tab, or `gaviero` typed in an `ssh` shell). When the network disappears instead, the remote gaviero ends once the SSH server there gives the connection up: about 15 minutes with Linux defaults; with `ClientAliveInterval 15` in that machine's `sshd_config`, a little over a minute once no agent is running in it. A dropped connection keeps the tab with a **Disconnected** box. The tab reconnects by itself every 5 minutes, and the box counts down to the next try; Enter reconnects at once (the remote session is restored; an agent turn that was running is lost), Alt+Q closes it. Text the remote gaviero copies lands on this machine's clipboard, and Ctrl+V in an SSH tab pastes this machine's clipboard text (images do not cross). Remote machines must have a POSIX login shell (sh, bash, zsh, fish); paths containing `'`, `"`, `\`, `$` or a backtick are refused.

**Shell tabs.** Alt+T opens a tab that runs just your shell — the one gaviero's own terminal panel uses: PowerShell 7.2+ on Windows (with your profile; a missing pwsh is reported on the tab bar), `$SHELL` elsewhere — in the current tab's folder (a workspace file's folder, a shell tab's current directory; with an SSH tab, the folder the host started in). In the Alt+N picker, Ctrl+T cycles **Local**, **SSH** and **Shell**; Shell mode browses folders like Local mode and opens a shell in the one you choose. A shell tab is drawn in teal, active or not, and named `>_ <folder>`, renamed as you `cd`. It keeps your own shell history. Its `S` badge is the shell's own command: green while a command runs, yellow while it seems to wait for you (the same signs as above: a bell or notification, or 5 quiet seconds on a full-screen program or an unfinished line), blue once it finished while you were elsewhere; it never shows `A`. This comes from the shell integration gaviero injects (bash, zsh, fish, PowerShell 7.2+); another shell runs without a badge. The mouse wheel scrolls back through the last 10 000 lines (a mark at the top right says how far; typing or wheeling down returns), and goes to a program that asks for the mouse; in a full-screen program that does not, it sends arrow keys. The scrollbar on the right column shows where the view is in that history; click or drag it to jump there (gaviero's own terminal panel has the same bar; a full-screen program has no history, so its bar is one full-height thumb). Drag with the left button to select text (dragging onto the tab bar scrolls back further): it stays highlighted and is copied to the clipboard when you let go; typing or the next click clears it. In a program that takes the mouse, Shift+drag gives your terminal's own selection. Closing a shell tab ends the shell at once, after the usual question while a command runs; `exit` in the shell closes the tab. Shell tabs reopen at the next start (and after a restart onto a new build) in the folder they were last in, as fresh shells: scrollback and shell variables are not kept. Shift+Enter reaches the shell as the terminal sends it.

Opening a directory that holds a `.gaviero-workspace` file asks first whether to open that workspace (preselected) or the directory as a plain folder (Esc). A plain folder keeps its own memory, code graph and turn history under its `.gaviero/` and ignores the members' `.gaviero/settings.json`. `--folder` skips the question, `--workspace` opens the workspace directly, and a restart onto a new build reuses the answer. The session host also remembers each tab's answer in `session-host.json`, so `gaviero --sessions` reopens that tab the same way (workspace or plain folder) instead of asking again.

In a folder without `.gaviero/settings.json` — or a `.gaviero-workspace` file without one beside it — a setup screen offers an editor-only session (nothing written), a minimal `{}` settings file, or full settings — a copy of the global `$GAVIERO_ROOT/.gaviero/settings.json` (built-in full settings when it does not exist).

**Panel focus:** Alt+1/2/3/4 (left/editor/side/terminal). **Side panels:** Alt+A (chat), Alt+W (swarm), Alt+U (prompt queue), Alt+H (history), Alt+G, or Alt+Shift+G when another program holds Alt+G (git — every repository in one list, each under a title with its folder name and branch: the one containing each opened folder plus every repository cloned directly inside it, a versioned `.gaviero` included, so a plain folder of clones works without a workspace file. The selected title or file decides which repository commit, amend, the branch picker and stage / unstage / discard act on, and the commit box names it; Alt+O/I jump between repositories while the panel is focused), Alt+M (memory), Alt+R (code graph for the active file). **Code graph:** F12 / Alt+. / Ctrl+click go to the definition under the cursor (a visible CODE GRAPH panel follows the jump); Alt+S shows the CODE GRAPH panel for the symbol under the cursor without leaving the editor. The panel scrolls with the wheel once focused (click it or Alt+3) and has a scrollbar you can click or drag. **Left panel:** Alt+E (explorer), Alt+F (find — Tab switches between file contents and file names; gitignored folders are skipped), Alt+C (changes).

## Examples

**Review a file** (agent chat, Alt+A):

```
review src/auth/session.rs for race conditions
```

**Switch model:**

```
/model claude:opus
```

**Inspect what a turn did** (history panel, Alt+H): pick a turn, then `Tab` / `1`–`7` through PROMPT, RESPONSE (the agent's full response for that turn, rendered as markdown like the chat), TOOLS, MCP, MEMORY, TOTALS, FILES (what the turn changed on disk and how its review resolved; `u` twice restores a reviewed turn's files, last 5 turns only); `Enter` expands a section, `/` filters (prompt, response, title, tool names), `a` toggles all / active conversation, `r` reloads, `c` copies the section's records, `y` copies it as plain text (the prompt or response verbatim). Token numbers prefixed `~` are estimates (words×1.3 for text, chars÷4 for JSON); `exact` numbers are provider-reported. The same log is readable headless with `gaviero-cli --history`.

**Run a DSL workflow** (SWARM panel, Alt+W): pick a script from `.gaviero/dsl/<name>/<name>.gaviero` or type a path, fill in its inputs, and move down to **Run**. A list input (a roster or a `for` list) shows one editable row per item: click the `x` before an item or press `Backspace` on an empty one to remove it, and click the `+` after `(list)` or press `Alt+Enter` to add one. While it runs, `↑`/`↓` choose an agent and its output shows below; `Enter` expands the output, `Tab` scrolls it, and `x` twice stops the run. Afterwards, `d` shows an agent's diff, `u` twice undoes the run's merges, and `n` starts another. The same scripts run headless with `gaviero-cli --script`.

**Queue prompts** (QUEUE panel, Alt+U): one queue per project, saved in `.gaviero/queue.json`. Type a prompt in the box at the bottom (`@file` and `$skill` complete as in chat) and press Enter to add it; `Tab` moves between the box and the list. In the list, `j`/`k` select, `Enter` or `e` edits a waiting item, `d` twice deletes an item, `s` (or Space) starts and pauses the queue, and `v` opens the newest queue review. Items run one after another in a chat tab titled `QUEUE` that opens in the background, each on top of the previous one's result. An item waits while any other agent turn, permission prompt or SWARM run is active in this window; you can still chat in other tabs. An item whose whole text is `/reset` starts the agent afresh for the items after it. Each item's turn is a *block*, tagged with the item's id (`queue_item`) in HISTORY, and its TURN REVIEW does not stop the queue: it opens in the left panel without taking the keyboard, and you decide it later. Keeping a file works at any time. Rejecting waits until no queue item runs, and goes newest block first: a file a later block also changed must be decided in that block's review first. A block keeps its contents, and HISTORY → FILES can undo it, until its item is deleted; after that the usual last-5 rule applies. With a check set (`turnReview.checkCommand`, see *Turn review*), the queue waits for it after each block and pauses when it fails. The queue also pauses when a turn is cancelled or fails, or when its changes could not be captured; a permission prompt just waits. Closing gaviero keeps the queue, which reopens paused, and a running item counts as work for the restart-on-new-build check. The phone sees the `QUEUE` tab but cannot change the queue.

**Past runs** (SWARM panel, `Tab` from the script list): every run started here is recorded under `<folder>/.gaviero/swarm-runs/` (the last 50 per folder) with its inputs, each agent's final state and its output, saved as the run goes. A run cut short — the editor closed, the machine slept — shows as `interrupted`. `Enter` opens a run as it ended; `↑`/`↓` and `Enter` inspect each agent's output there. A run marked `⟳ can continue` (it stopped, failed, or ended with failed agents, for example when a provider's usage limit ran out) continues with `c` pressed twice: the agents it completed are not run again, and the rest run with the inputs the run was started with. `c` is also offered on a run that just ended that way. Branches of agents that finished before an interruption and were never merged are merged when the continued run ends. Only the newest run of a script can continue: a later run whose agents have the same names and descriptions replaces its checkpoint. A run that was undone with `u` cannot continue. Continuing is refused when the script's agents (names and descriptions) changed since; an edited agent prompt is simply used as edited.

**Turn review** — agents edit files directly while they work (edit tools, shell commands, formatters — whatever they need to test). When a turn ends, gaviero compares the workspace with a snapshot taken before the prompt (no git needed; `.gitignore` and `files.exclude` paths are skipped, except the gitignored folders you list in `turnReview.includeIgnored`, e.g. `"turnReview": { "includeIgnored": ["plans", "docs/private"] }` — paths relative to each workspace folder; gaviero's own `.gaviero/` folder is skipped too, except `settings.json`, `dsl/` and `skills/`, and any other folder in it you list there, such as `".gaviero/plans"`) and, if anything changed, opens the TURN REVIEW panel. That conversation cannot send its next prompt until every changed file is accepted or rejected; other conversations keep working. Accepted edits stay as the agent left them; rejected ones go back to the pre-prompt version. Sensitive files (`.env`, keys) an agent changed are restored automatically. Cancelled and failed turns are reviewed too.

**Several agents at once** — two conversations, a `gaviero-cli` run, the SWARM panel: each review lists only the files its own agent changed, also those changed by a shell command or a script. Files that others changed are left out, and the conversation names them: `3 files left out of this review: src/b.rs, src/c.rs (chat 'opus-2'); notes.md (a program outside gaviero)`. HISTORY → FILES lists them as `left out`. Files you changed yourself in gaviero (saved in the editor, renamed or deleted in the file tree, discarded in the git panel) are left out without a word.

A file that this agent and somebody else both changed is marked `with chat 'opus-2'` in the review. Its diff (`Enter`) names who changed each line, `← this agent` or `← chat 'opus-2'`, with other colours for the others' lines, and `m` switches to this agent's changes only and back. While both agents still run, each conversation is told as soon as they change the same file: `⚠ chat 'opus-2' is changing the same files as this agent: src/a.rs.` Rejecting such a file takes back only this agent's lines and keeps the others'. When both changed the same lines, the reject is refused and says which ones: accept the file, or correct it by hand and then accept it. It is also refused when this agent created or deleted the file and somebody else changed it. A file whose versions are not all known (binary, say) is marked but has no names in its diff, and cannot be rejected either. A file that this agent moved, or a copy whose original is gone, cannot be rejected while the review cannot bring the original back under its old name, because something else has that name by now, say: the reject would delete the only copy. The message names the old name. The same goes for a file from before the turn that the agent moved out of a folder that no review covers, such as a gitignored one, or in from outside the workspace, also when it wrote the file again since: delete it by hand if you do not want it. gaviero does not notice every such file; [the limits](../../docs/configuration.md) name the cases in which a reject still deletes it. A reject is also refused when a later change has put back what this agent had taken out of the file.

This needs [write tracing](../../docs/configuration.md), which works on Linux (x86_64); its limits are listed there. Without it, gaviero goes by what the agents' edit tools report: a file that nobody reported and that changed while another agent was running stays in, marked `⚠shared`. `"turnReview": { "traceWrites": false }` switches only the tracing off. With `"turnReview": { "attribution": false }` every review lists every change, except in files that you changed last in gaviero itself.

Four decisions, each applied immediately — the review ends when every file has one:

| Key | Action |
|---|---|
| `a` / `r` | Accept / reject the selected file (reject = back to its pre-prompt version; for a file that others changed too, see above) |
| `A` / `R` | Accept / reject the whole turn (every file not decided yet) |

`j` / `k` move between files, `Enter` opens the selected file's diff in the editor, `Tab` switches between pending reviews. When a file was changed after the turn, by you or by an agent, a reject keeps those later changes. When they cannot be kept, it asks you to press the key again, which overwrites them. In a file marked `with …` nothing is overwritten: there the reject is refused. When something is in the way of a deleted file (a folder with its name that is not empty, or a file with the name of its folder), the reject fails and the file stays undecided: move that away and reject again.

**A check after each turn** — set `"turnReview": { "checkCommand": "cargo test" }` and gaviero runs that command after every turn that changed files. The review shows `… Check running`, then `✓ Check passed` or `✗ Check failed` with the last lines of the output, and the conversation says it too. After a failure, `f` in the review types the command, its result and its output into that conversation's chat box, behind whatever you already typed there. Nothing is sent until you press Enter, and the review has to be finished first. The command runs with your rights, outside the agent's sandbox: [what it can and cannot do](../../docs/configuration.md).

Pending reviews survive a restart. The phone (remote) has the same four decisions. When an agent proposes changes outside chat turns (or turn capture is unavailable), the classic Write Gate diff overlay opens instead: `]h`/`[h` navigate, `a`/`r` accept/reject a hunk, `A`/`R` all, `f` finalize, `q` exit.

### Chat commands

| Command | Purpose |
|---|---|
| `/model <spec>` | Switch model (`claude:sonnet`, `deepseek:deepseek-flash`, `dsh:deepseek-flash`, `agy:gemini-4-neon-high`, …). Picking a provider in the list goes on to its models. From `/model ll` on, your llama.cpp server is asked which model it runs, and that one is the first choice |
| `/remember <text>` | Store a fact (`-here`, `-module`, `-workspace`, `-global` scope it) |
| `/forget <query>` | Soft-delete matching memories |
| `/skills [search <q>]` | List or search loaded skills |
| `/mcp` / `/mcp probe` | MCP reach record + endpoint; probe pointer (CLI) |
| `/attach <path>` / `/detach` | Add/remove file context |
| `/add-dir [path]` | Let the agent read a folder outside the workspace (read-only) for this conversation until `/reset`, `/clear` or `/handoff`; bare form lists the grants. Enforced for `claude:`, `codex:`, `cursor:` (prompt only, like `read.extraFolders`), `deepseek:`, `llamacpp:` and `agy:` (through its `.agents/hooks.json` hook); not for `dsh:`, `ollama:`, `local:`. Desktop only. |
| `/lite` | Minimal-context turn (topology only) |
| `/compact [text\|N]` | Claude: the CLI compacts its own session (optional extra guidance). Other providers: keep the last N messages of the transcript gaviero replays |
| `/clear` | Clear agent context (alias of `/reset`) |
| `/keep [clear]` / `/handoff [to <tab\|new>]` | Mark exchanges to keep in browse mode (Ctrl+C with nothing selected, ↑/↓, **Space** → `★`), then `/handoff` starts a fresh session carrying only those exchanges, verbatim; detours are left out. `/handoff to <n\|title>` seeds an existing tab instead (the source is left untouched), `/handoff to new` opens one. `/keep` lists them. |

Chat input supports `$skill` invocation with `$`-prefix autocomplete. Full slash inventory: [CLAUDE.md](CLAUDE.md).

While the model reasons, the chat shows `Thinking...` with the time so far. The reasoning itself is not shown, whatever the provider, and is not part of the conversation.

### Keybindings (selected)

| Keys | Action |
|---|---|
| Ctrl+B / Ctrl+P / Ctrl+J | Toggle file tree / side panel / terminal |
| Ctrl+S / Ctrl+Z / Ctrl+Y | Save / undo / redo |
| Ctrl+F / F3 | Find in file / workspace search |
| Alt+P (markdown, `.tex`) | Cycle source → split → preview-only. Each switch keeps the line you are reading at the top; leaving preview-only also moves a cursor left off screen into view. Everything below for the markdown preview works on a `.tex` preview too. In the kitty terminal a preview also shows pictures and typeset equations ([Pictures](#pictures-kitty)); an image or PDF tab has no source, so Alt+P does nothing there |
| Alt+P (`.tex`) | A reading view of the LaTeX, not a typeset page: the preamble is skipped (`\title` / `\author` / `\date` show at `\maketitle`); sections become numbered headings (`\section` → `#` when it is the top level); `\ref` / `\eqref` show section, figure, table and `equation` numbers; lists, quotes, `abstract`, theorem-like environments, `tabular` (as a table), `verbatim` / `lstlisting` / `minted` (as code); math as one line of Unicode (`$\alpha \leq \beta^2$` → `α ≤ β²`, display math in a block, one line per `\\` row — in kitty it is typeset, and `\includegraphics` shows the picture); TikZ pictures as a `[tikzpicture]` line. Unknown commands show their last argument. `.sty` / `.cls` / `.bib` have no preview |
| Ctrl+F (markdown preview-only, Alt+P) | Find in the rendered preview: the bar takes the preview's top row; Enter / Down / F3 next, Up previous, Esc closes. A match hidden in a collapsed section expands the sections |
| Alt+- (after following a link in a preview) | Go back to where the link was clicked, scrolled and folded as it was then; a tab closed since is opened again. Press it again to go back through earlier links. While the terminal has the focus, the key goes to the shell |
| F5 / F7 | Format buffer / toggle word wrap |
| F10 / Shift+F10 | Fold block at cursor / fold all — or click the `▾` in the gutter |
| F10 / Shift+F10 (markdown preview-only, Alt+P) | Fold the `#`–`###` section at the top of the preview / step the outline: `#` only → down to `##` → down to `###` → all expanded. Clicking a heading folds it in split view too |
| Drag (markdown preview, split or preview-only) | Select rendered text; the release copies it and Ctrl+C copies it again. Soft-wrapped lines rejoin and screen-only indents are dropped, like a chat selection. Dragging past the top / bottom scrolls. A click without a drag still follows a link or folds a heading |
| Ctrl+T / Ctrl+W | New tab / close tab (an agent chat asks first: `y` closes it, any other key keeps it) |
| Alt+Up/Down (Ctrl+Up/Down fallback) | Resize terminal split / chat input height |
| Ctrl+Alt+Left/Right | Resize explorer / editor / side panel widths |
| Double-click (explorer) | On a file the editor cannot open as text (archives, …; outside kitty also images and PDFs): show it selected in the OS file manager (Explorer / Finder / the freedesktop file manager) so you can open it with another app |
| Click a `▸` tool call (agent chat) | A tool-call marker (`[Bash: …]`, `[Task: …]`) longer than two rows starts closed: one `▸` row cut with `…`. A click anywhere on it opens the whole call under a `▾` (a shell command's line breaks show as ` ⏎ `); a click on it again, except on a file link, closes it. In browse mode → opens and ← closes every long call of the selected message. Copying a closed one gives the whole call. Open state is not saved. Markers written before this change were cut when recorded and stay cut. Summaries longer than 2,000 characters end in `…` even when open; HISTORY has the full tool input |
| Click `[copy]` (agent chat) | Every finished fenced code block in an agent reply has a header row with its language and a `[copy]` button: one click copies the block exactly as the agent wrote it (tabs kept, no screen wrapping or indent, no trailing newline). It appears once the closing fence has arrived, never on a half-streamed block. Drag-select copies also rejoin wrapped rows and leave the header out |
| Click a file reference (agent chat) | File references in an agent reply — `src/app.rs:42`, `` `Cargo.toml` ``, `path#L42`, a `[label](path#L42)` or `[label](path:42)` link, the path in a `[Read …]` marker or a table cell — are underlined and open in the editor at that line (the pointer highlights them). A path that exists as written, from the first workspace folder and then the others, opens. Any other is searched for by its name and as many of the folders before it as match, so a bare `mod.rs`, a `panels/mod.rs` that starts further down and a path written from another folder are all found. Files FIND does not list — in hidden or gitignored folders, elsewhere in the same git repository, in `/add-dir`, read-only and scratch folders — are found when no listed file has the whole path. One match opens; several are listed to pick from (click a row, or ↑/↓ and Enter; Esc cancels), those the conversation names by a longer path first. A bare name that is also a file at the top of the workspace opens that one, unless the conversation names another. A name without a `/` counts only with a common file extension, so `app.status` or `Node.js` stay text; code blocks and your own prompts are not linked. A missing file only says so on the status bar. http(s) links open in the browser. A drag still selects instead |
| Ctrl+V (explorer) | Copy the files or folders copied in the OS file manager (Explorer / Finder / Files) into the selected folder — or the folder of the selected file — after a `y` confirmation. Dropping files on the terminal window works too where the terminal pastes their paths. Never overwrites: a taken name becomes `name (copy).ext`. Text that is not a list of existing paths copies nothing |
| Alt+Left/Right (`--sessions` host) | Previous / next session (wrapping through the pinned Overview tab) |
| Alt+Home (`--sessions` host) | The Overview tab; again: back to the tab you came from |
| `s` (Overview tab) | Summary of the selected project: its recent stretches of work in plain language; Space shows each one's turns, decisions, open questions and next steps; `r` retries failed summaries; Esc back |
| `f` (Overview tab) | Follow-ups of the selected project: `p` pin, `d` done/dismiss, `x` not done; up to 5 pins go into every new chat |
| Alt+Shift+Left/Right or Alt+J/K (`--sessions` host) | Move the current tab one place left / right (stops at the ends; the order is kept for the next start). Use Alt+J/K where Alt+Shift does not arrive (an Alt+Shift keyboard-layout toggle) |
| Alt+N (`--sessions` host) | New session picker; Ctrl+T in the picker switches Local / SSH (`host` or `host:/path`) / Shell (a shell tab in the chosen folder) |
| Alt+T (`--sessions` host) | New shell tab in the current tab's folder |
| Ctrl+Alt+R (`--sessions` host) | Rename the active tab in a small popup; once renamed, the name stays locked (never changed by `cd`, SSH folder reports, reconnects, restarts, or reopening) |
| Ctrl+V (SSH tab, `--sessions` host) | Paste this machine's clipboard into the remote session |
| Alt+Q (`--sessions` host) | Close the active tab and end its gaviero (or click the `x` on a tab; asks first when work is in progress) |
| Ctrl+Q (`--sessions` host) | Quit the host; every tab reopens next start (asks first when work is in progress) |

F7 is the reliable word-wrap chord on every host. See [Root README](../../README.md) for the full editor keybinding tables.

### Pictures (kitty)

In the [kitty](https://sw.kovidgoyal.net/kitty/) terminal gaviero shows pictures. In every other terminal everything looks as it does without them. What shows:

- **Image files** (PNG, JPEG, GIF, WebP, BMP) and **PDF files** open in a tab of their own. A PDF's pages are stacked as wide as the tab; recompile it while it is open and the tab follows, at the same place.
- **In Alt+P previews**, an image on a line of its own — `![…](plot.png)` in Markdown, `\includegraphics{plot}` in LaTeX, where a PDF figure shows its first page — and display equations: `\[ … \]`, `equation`, `align` and the like in LaTeX; `$$ … $$`, `\[ … \]` and ` ```math ` blocks in Markdown. LaTeX equations keep their numbers and know the `\newcommand`s of their own file. One that cannot be typeset stays Unicode text.
- **In agent replies**, the same, with images at most 8 rows tall. Click a picture to open it in a tab. Inline formulas (`$x_i$`) become Unicode, as they do in a Markdown preview.

| Keys (image or PDF tab) | Action |
|---|---|
| ↑ / ↓, PgUp / PgDn, Home / End, mouse wheel | Scroll |
| `o` | Open the file in your desktop's image or PDF app |
| Ctrl+F (PDF) | Go to a page: type its label, such as `7 / 12` |

- Pictures in previews and replies come only from the workspace folders, the configured scratch folders and the document's own folder. Nothing is downloaded: a picture on the web stays a link.
- PDF needs `poppler-utils` (`pdfinfo` and `pdftocairo`).
- Text inside a PDF page or a typeset equation cannot be found or selected. Selecting across an equation or an image copies its source.
- `GAVIERO_PICTURES=0` turns pictures off: `GAVIERO_PICTURES=0 gaviero`. The session host (`gaviero --sessions`) passes its own choice on to its tabs.

## Configuration

Settings layers, each overriding the one before it key by key:

1. User — `$GAVIERO_ROOT/.gaviero/settings.json` (`~/.gaviero/settings.json` when unset; the old XDG/AppData path is not read)
2. Workspace — `.gaviero/settings.json` beside the `*.gaviero-workspace` file (the folder's own file in single-folder mode)
3. Repo — each workspace folder's `.gaviero/settings.json`, for that folder

Built-in defaults fill the keys no layer sets. A key written with a trailing `+` (`"mcp.extraServers+": [...]`) adds to the inherited value instead of replacing it — lists append (same `"name"` replaces), objects merge — see the root README. Settings embedded in the `.gaviero-workspace` file are not read.

`/settings` opens the global file in an editor tab labelled `global:settings.json`, drawn in violet because every gaviero instance under your user account reads it (it is created as `{}` when missing). `/settings workspace` and `/settings repo` open the other two layers (`repo` = the active buffer's folder). In any open layer, a key that another layer also sets is highlighted: struck out and grey when a more specific layer overrides it, amber and underlined when it overrides a broader one, with a note at the end of the line naming the layers (`← overridden by repo gaviero`, `overrides global`; a `key+` reads `adds to global` / `← extended by repo gaviero`). Keys are compared by dotted path, nested and flattened (`"a.b": …`) alike; keys inside arrays are not compared. Saving a layer reloads the settings and refreshes the highlights in the other open layers.

A settings file that is not valid JSON contributes nothing to the cascade. At startup a modal names the file, line, column, and parser message: `q` quits, `Enter` continues and opens the file with the cursor at the error.

```json
{
  "editor": { "tabSize": 4, "insertSpaces": true, "wordWrap": false },
  "agent": {
    "model": "claude:sonnet",
    "maxTokens": 16384,
    "ollamaBaseUrl": "http://localhost:11434",
    "coordinator": { "model": "claude:opus" }
  },
  "memory": { "namespace": "my-project" },
  "skills": { "extraRoots": ["~/.claude/skills", "~/.codex/skills"] }
}
```

Language-specific overrides: `"[rust]": { "editor.tabSize": 4 }`.

`skills.extraRoots` is an optional array of extra skill directories (default `[]`, `~`/`~/` expanded). Typical values are `"~/.claude/skills"` and `"~/.codex/skills"`. A configured path that does not exist or is unreadable is shown as a chat system message. Unqualified `$name` still prefers a workspace/repo/global skill over a foreign one; collisions complete as `$source/name`.

Remote access goes through [gaviero-relay](../gaviero-relay/README.md) only: run it behind nginx on one subdomain of a VPS you control, then put the same two keys on every machine (`~/.gaviero/settings.json`). Without `remote.relay.host` the sidecar does not start.

```json
{
  "remote": {
    "relay": {
      "host": "gaviero.example.com",
      "secret": "<the relay's --secret-file contents>"
    }
  }
}
```

- **gaviero dials out:** the listener binds loopback only, and gaviero registers `<workspace-id>-<machine>.<host>` with the relay.
- **The relay stays blind:** the phone reaches the instance by SNI through the relay, with TLS end to end against a per-machine CA (`~/.gaviero/remote/tls/pinned/`) that the app pins from the pairing QR.
- **Notifications go to the relay:** AgentFinished/AgentWaiting are sent there for the app's background alert service.
- **Optional keys:** `remote.enabled` (default `true`), `remote.port` (default: derived from the workspace), `remote.tokenScope` (`"machine"` or `"workspace"`), `remote.relay.machine` (default: the hostname), `remote.relay.url` (default `wss://<host>`). The bearer token lives in `~/.gaviero/remote/` unless `tokenScope` is `"workspace"`.

Full setup: [docs/remote-relay.md](../../docs/remote-relay.md).

### Agent notifications

Two chat milestones announce themselves, each with its own `enabled` / `desktop` / `statusBar` switches (all default `true`). Notifications are silent: gaviero never rings the terminal bell or plays a system sound.

| Setting group | Fires when |
|---|---|
| `notifications.agentFinished.*` | The turn ended — an answer (or an error) is on screen |
| `notifications.agentWaiting.*` | The turn is blocked on you — a tool permission prompt or an `AskUserQuestion` |

The two use different glyphs and banner colours (`✓` green vs `?` amber) so they are distinguishable at a glance.

- **Desktop toasts fire only while the terminal is unfocused** — with gaviero on screen the status-bar banner already carries the news. (No-op on Windows: see `spawn_desktop_notification`.)
- **The status-bar banner and fullscreen toast** are drawn while you are looking, for 8s.

```json
{
  "notifications": {
    "agentFinished": { "desktop": false },
    "agentWaiting": { "statusBar": true }
  }
}
```

Phone alerts for the same two milestones go through gaviero-relay (see above) and reach the Gaviero Remote app's background alert service even when the phone is locked.

## API

The TUI is a binary, not a library. Internally it implements the `WriteGateObserver`, `AcpObserver`, memory and MCP observer traits from `gaviero-core`, bridging core callbacks into an `mpsc` event channel.

**Event-loop rule:** `draw → recv event → handle → repeat`. No background task mutates `App` directly.

| Module | Role |
|---|---|
| `app.rs` + `app/` | `App` struct, layout, focus, slash commands |
| `editor/` | Ropey buffer, tree-sitter highlight, diff overlay, word wrap |
| `panels/` | `agent_chat`, `history_panel`, `git_panel`, `memory_panel`, `terminal`, … |
| `keymap.rs` / `event.rs` | Keybindings and event variants |
| `platform.rs` | Windows/ConPTY, AltGr, paste coalescing |

## See Also

- [CLAUDE.md](CLAUDE.md) — event loop, panel patterns, full slash list
- [Root README](../../README.md) — feature overview
- [gaviero-core](../gaviero-core/README.md) — runtime the TUI drives

## License

Apache-2.0 — see the workspace [LICENSE](../../LICENSE).
