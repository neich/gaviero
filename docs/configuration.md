# Configuration

Reference for gaviero's settings, agent permissions, protected files and outbound-traffic logging. Back to the [README](../README.md).

Settings are loaded in three layers, and each later layer overrides the one before it, key by key:

1. **User** — `$GAVIERO_ROOT/.gaviero/settings.json`, or `~/.gaviero/settings.json` when `GAVIERO_ROOT` is unset (same home-dir path on Windows and Linux). `GAVIERO_ROOT` shares one user directory between gaviero instances: `settings.json`, `secrets.toml` and `skills/` are read from there. Per-machine state (`remote/`, `dsh/`) stays in `~/.gaviero`. The old `~/.config/gaviero/settings.json` / `%APPDATA%\gaviero\settings.json` is not read.
2. **Workspace** — the `.gaviero/settings.json` beside the `*.gaviero-workspace` file. In a single-folder workspace this is the folder's own file, so layers 2 and 3 are the same file.
3. **Repo** — each workspace folder's own `.gaviero/settings.json`, for that folder.

Built-in defaults apply to keys no layer sets. Objects merge key by key; any other value, lists included, is replaced whole by the more specific layer. To add to an inherited value instead of replacing it, write the key with a trailing `+` (`"mcp.extraServers+": [...]`, or nested `"mcp": { "extraServers+": [...] }`): list entries are appended (duplicates skipped, and an entry whose `"name"` matches an inherited one replaces it), object keys are merged in, and with no broader layer setting the key the built-in default is extended (`"agent.network.allow+": ["example.com"]`). A plain key still replaces everything above it, and a layer may set both (`key` first, then `key+`). Relative `agent.permissions.read.extraFolders` entries resolve against the layer that wrote them. Settings embedded in the `.gaviero-workspace` file itself are not read. Settings gaviero writes for you (such as the Codex trust answer) go to the workspace layer, so a repo file that sets the same key still wins for its folder. Agent policy (`agent.permissions.*`, `agent.network.*`, tools, MCP servers) follows the same order, so a repo's `.gaviero/settings.json` can loosen what the workspace or user file sets.

`/settings` opens the global file in an editor tab labelled `global:settings.json`, drawn in violet because every gaviero instance under your user account reads it (it is created as `{}` when missing). `/settings workspace` and `/settings repo` open the other two layers (`repo` = the active buffer's folder). In any open layer, a key that another layer also sets is highlighted: struck out and grey when a more specific layer overrides it, amber and underlined when it overrides a broader one, with a note at the end of the line naming the layers (`← overridden by repo gaviero`, `overrides global`; a `key+` reads `adds to global` / `← extended by repo gaviero` and is not struck out). Keys are compared by dotted path, nested and flattened (`"a.b": …`) alike; keys inside arrays are not compared. Saving a layer reloads the settings and refreshes the highlights in the other open layers.

```json
{
  "editor": { "tabSize": 4, "insertSpaces": true, "wordWrap": false },
  "files": { "exclude": { "target": true, "node_modules": true } },
  "agent": { "model": "claude:sonnet", "maxTokens": 16384 },
  "memory": { "namespace": "my-project" },
  "panels": { "fileTree": { "width": 25 }, "terminal": { "splitPercent": 30 } }
}
```

Language-specific overrides use bracket syntax: `"[rust]": { "editor.tabSize": 4 }`.

**Overview summaries** — the session host's Overview tab (`gaviero --sessions`) has a model summarise each project's recent work in plain language: the latest stretch since a `/reset` and up to four earlier ones from the 48 h before it. Each project's own settings decide, under `overview.summary`: `enabled` (default `true`; `false` sends nothing from that project's history to any model, and its card keeps the literal activity lines) and `model` (default `claude:sonnet`, any `provider:model`). The calls run only while the Overview is on screen, once per stretch of work; secrets are redacted from the prompt, and the model runs outside the project, in the summary cache folder, with read-only tools.

**A check after each turn** — `"turnReview": { "checkCommand": "cargo test", "checkTimeoutSecs": 300 }` runs that command after every chat turn that changed files, and shows in the TURN REVIEW whether it passed. Both keys are optional: `checkCommand` is empty by default, which runs nothing, and `checkTimeoutSecs` is 300. What to know before you set it:

- It is **your** command: it runs with your rights in the first workspace folder, through `sh -c` (Git Bash on Windows, else `pwsh`), outside the agent's sandbox and permission rules. It has no terminal, so it cannot ask you anything. Do not put a command there that you would not run on code an agent just wrote.
- It runs once per turn, after turns that ended normally. A turn that was stopped, failed or changed nothing gets no check. Swarm runs and `gaviero-cli` do not use it.
- The command is the one set when the turn started, so a turn cannot change its own check. While a review holds a change to `.gaviero/settings.json` you have not decided on, no check starts, and the conversation says so.
- At the time limit, when you send the next prompt in that conversation, and when you quit, the command and everything it started are stopped (on Windows only the shell itself). A stop at the limit counts as failed.
- Files the command writes come after the turn, so they are not part of its review. When another conversation's turn is running at that moment, that turn's review may list them. Gitignored files, such as build output, are listed in neither.
- The last 8 KB of the output are saved with the open review under `.gaviero/turns/pending/`, with secret-looking values redacted.
- The prompt queue waits for the check and pauses when it fails.

**Write tracing** — on Linux (x86_64), gaviero records which files each agent writes and what was in them before: with its edit tools, shell commands, scripts and everything these start. When several agents work in the same folders, each TURN REVIEW then lists only its own agent's files, and a file that two agents changed shows who changed which line ([Turn review](../crates/gaviero-tui/README.md)). It covers chat turns, SWARM runs and `gaviero-cli` runs, and is on by default. `"turnReview": { "traceWrites": false }` switches it off, and so does `"turnReview": { "attribution": false }`, which also makes every review list every change, except in files that you changed last in gaviero itself (a save in its editor, say). What it changes for an agent:

- `sudo` and other programs that change rights do not work inside a traced agent.
- `io_uring` is refused, as on a system without it. Most programs, Node included, then use ordinary calls. One that works only with `io_uring` fails.

What it cannot do:

- It needs Linux on x86_64 and `kernel.yama.ptrace_scope` at 0 (`sysctl kernel.yama.ptrace_scope` shows it; Ubuntu sets 1). Without tracing, or when it did not work for a whole turn, the review goes by what the agents' edit tools report. A file that nobody reported and that changed while another agent was running then stays in, marked `⚠shared`, and when a trace was started but is not complete, the review says why. A reject then takes back everything that changed in the file during the turn, also what others changed.
- When folders get other names again and again in one turn, working out who changed what can take very long. gaviero stops after 10 seconds, or earlier when a file can have had too many names. The review then says so and goes by what the agents' edit tools report, as without tracing. A turn that moves thousands of files a few times stays well below that.
- Not traced are containers run by Docker, daemons that already ran and 32-bit programs. gaviero does not notice that one of them wrote something: it counts as written by a program outside gaviero.
- Another agent that could not be traced (one started by an older gaviero, say) is known only by what its edit tools report. What it writes with a shell command in a file that this agent changes too can count as this agent's, and a reject then removes it.
- What a program outside gaviero changes in a file that an agent also changes can count as that agent's. No trace sees a rename made by such a program. When an agent changes the file under its new name, everything in it counts as that agent's, and a reject takes the lines of others too. A file that an agent wrote with a shell command and such a program then renamed is left out of the review and named.
- Commands you type in gaviero's terminal panel are not traced either, so they count as programs outside gaviero. What you do in its editor, its file tree and its git panel (discard, switch branch) and by undoing a SWARM run is known to be yours, also at a symbolic link or through one. When the agent's turn has no complete trace, some of it is still listed as the agent's, such as a rename that you make in another gaviero window, or what is gone when you rename or remove a link that `turnReview.includeIgnored` names as a folder. With a complete trace the note names a program outside gaviero for the latter.
- Without a complete trace gaviero knows what you do in its editor, file tree and git panel, but not what the agent does in between. A file that you saved or removed there last is left out, also when the agent had changed it before or had put another file in its place, or when you then gave the file that you saved another name. When the agent had removed the file before you saved a new one, the review does list it, and a reject brings the old text back in place of yours. When the agent puts another file there after you removed it, and that one is gone again too, the review shows neither. A file that the agent moved and changed is listed as a new file, and rejecting that deletes it: reject the deletion of the old one, too.
- Opening a file is what gets recorded, not each write. A program that keeps a file open while another agent writes it can have its later lines counted for that agent, and two agents, or an agent and gaviero itself, that write the same file within milliseconds can be put in the wrong order. The warning during a turn can name an agent that only opened the file when a program outside gaviero changed it. A rename is recorded when it is tried, also when it then fails. When an agent could not move a folder to a place in the workspace, gaviero sees that nothing came there. An agent that could not move a single file, or a folder out of the workspace, can be shown the files as removed when somebody else moves the folder later. And when two agents move a folder out of the workspace one after the other (or the folder above it, or a new one with its name) and no agent touches the files in between, nothing says who took them along: both reviews list them as removed. The files are then normally marked as shared, and the review cannot take them back.
- Text that an agent copied from another agent's file, or moved over an existing file, counts as its own. What the other agent had changed in the file that was moved is then not in that agent's review; the note names the file. `mv --exchange` counts as writing both files. A line that one agent added and another rewrote is the second one's.
- An agent that only deleted lines which another agent, or you in the editor, added in the same turn is not shown the file. When an agent only puts back a change that somebody else had taken away from its author, its review normally shows the file too, but without names in the diff, and a reject is refused. The same goes for a change that the review of its author could not show: their turn had ended, and only then did another agent put the change back, make it again, or give the file its present name. Or the change was in the file when their turn began, and they made it again: then the agent that had made it before is shown the file, also when it has another name by now.
- A review compares the files at the start and at the end of the turn. When an agent makes a change again that was in the file when its turn began, its own review has nothing to show. If the turn of the agent that had made it first ended while the change was gone, no review shows it.
- When a folder's name has become a link, or a link that `turnReview.includeIgnored` names leads to another folder than before the turn, a file that was in that folder is not restored while there is another file of that name where the link leads. Remove the link first.
- When you or another agent rename a file and this agent then removes it or puts another file in its place, the review lists it under the name it had when the turn began, also when another file has that name by now. The diff then goes from the one file to the other. A file made again counts as the next version of the old one, and not as another file, when one agent removed the old one and wrote the new one with some of its lines, or when it has all of its lines. When another agent renames a file, this one moves the file's folder out of the workspace, and the other one then writes a file there again with some of the old lines, this agent's review lists only the new file, marked as shared, and not the old name. When this agent removes the backup of another agent's edit (`sed -i.bak` leaves one) and the edit had taken out or replaced a line, the review shows the file too, normally without names in the diff.
- What an agent does in a folder that the review does not list, such as a gitignored one, is in no review. A file that an agent moves into such a folder is followed when it comes out again. When it was copied there, or moved around in there, its text or its place in the folder must tell which one it is; when they do not, it counts as a new file. When somebody else was at work in the folder as well, a file that comes out can be marked as shared, without names in the diff. When another agent moves a file into such a folder, this agent's review leaves the file out, and the other agent's review tells it. When one agent removes a file and the file's folder is then moved there, or out of the workspace, the review of everyone who moved the folder since can list the removal too, also of an agent that only gave the folder another name before that. A review that marks it as shared cannot take it back. A file or folder that an agent moves out of the workspace and that then comes back under another name counts as removed and new: when another agent removes it after that, only the first one's review lists it. The same can happen when it comes back under its old name, and when an agent swaps two folders (`mv --exchange`).
- A file that was in such a folder, or outside the workspace, before the turn and that an agent moved into the workspace cannot be rejected, because that would delete the only copy. The same goes when the agent wrote it again after that (`sed -i` does), when it moved it by way of another such folder or place, and when `mv` had to copy it from another file system (often `/tmp`). gaviero goes by when the file was made or last written, whichever is earlier, so what was made there during the turn can be rejected, such as the new version in `t=$(mktemp); sed 2d f > $t; mv $t f`. Now and then a reject is refused without need: for a file that was made there in the turn, came in with its whole folder and was written again after that; for a new one from there with an older date, such as one that was unpacked there with `tar` or copied there with `cp -p`; for a file of the workspace that was moved to another file system and back and then written again; and for a file that is written again after a program tried in vain to move another one over it (`mv -n`). Delete it by hand.
- gaviero does not notice every only copy. A reject deletes the file when it is a copy of the one that was in such a folder or outside the workspace (`cp`, or what a program made of it under another name), also when that one is gone since; when the agent wrote it again there and only then moved it into the workspace, even if it had moved the file from one such place to the other itself; when `mv` had copied it with its whole folder from one file system to another, and it was written again after it had come in from there; when the agent removed it and then wrote a new version without one line of the old one; when one agent removed it and another one put the new version in its place; when it was swapped with another file (`mv --exchange`) and written again; and when a hard link brought it in and it was written again. In a turn without a complete trace it also deletes a file that the agent wrote again after it had moved it out. On Windows it always does.
- A file that is deleted and written again, or moved about, is followed by the lines it has in common with its earlier versions. When an agent takes a file out of a folder, somebody else renames the folder and the agent puts the file back into it, the file counts as moved by the other one only. In long chains of moves more can go wrong: an agent's own change can then be left out of its review (the note names the file), or the diff can name the wrong agent for a line, and a reject can then take out a line of another agent.
- When a change is undone and made again, it normally counts as made by who made it first, unless they had undone it themselves. When other changes came with the undoing or in between, it can count as made by who made it last instead. Either way it is in the review of one of them, but in long chains of changes and renames a line can be in none. The note then names the file.
- When you move or delete a folder with more than 1,000 files in the file tree, the files past the first 1,000 (files that an ignore rule names count last) are named as left out (`editor`). Without tracing the review lists them as the agent's.
- A file with several names (hard links) is known only under the name that was written. A file over 8 MiB counts as changed once it was opened for writing.
- Two other agents in chats with the same title share one name in the review.

**Multi-folder workspaces** — create a `.gaviero-workspace` file:

```json
{
  "folders": [
    { "path": "/home/user/frontend", "name": "Frontend" },
    { "path": "/home/user/backend", "name": "Backend" }
  ],
  "settings": { "agent": { "model": "claude:sonnet" } }
}
```

**Model specs** use `provider:model` — bare names are rejected. Providers: `claude:`, `codex:`, `cursor:`, `ollama:`, `local:`, `deepseek:`.

**Agent permissions** are defined once under `agent` and pushed to every provider. Do not author shell rules in `.claude/settings.json`, `.cursor/cli.json` or `.codex/` — gaviero regenerates those from these keys on every launch and inside every swarm worktree (hand-written entries survive, but they never reach the other providers).

**Project instructions** come from `GAVIERO.md`, one file for every provider. When a repository (or an enclosing `*.gaviero-workspace` folder) has one, gaviero switches off the provider's own `CLAUDE.md` / `AGENTS.md` discovery — Claude `claudeMdExcludes`, Codex `project_doc_max_bytes=0`, dsh's `agent-instructions` row, and a managed `.cursorignore` block for Cursor — and injects `GAVIERO.md` instead. agy (`agy:`) is the exception: its `AGENTS.md` / `GEMINI.md` discovery cannot be switched off, so it receives `GAVIERO.md` in its system prompt and still loads its own files (the chat says so). Files are read from the repository root down to the workspace folder, so the deepest file wins; `$GAVIERO_ROOT/.gaviero/GAVIERO.md` is the user-wide baseline and never hides a project file on its own. Nested `GAVIERO.md` files are listed for the agent to read when it works in that folder, the way nested `CLAUDE.md` files are. There is no opt-out: a `GAVIERO.md` in the tree is always in effect. Claude's own `/compact` is not special — gaviero re-reads the file on the next turn, so edits apply after a compaction or reset.

| Key | Meaning | Default |
|---|---|---|
| `agent.availableTools` | Hard tool surface. Claude `--tools`; Cursor `Shell(*)` / `Write(**)` deny rules when `Bash` / write tools are absent; Codex chat declines commands and file changes that are off the surface; tool registry of the in-process agent (`deepseek:`, `llamacpp:`), which also knows `WebFetch`, `WebSearch` and `Agent` and gives `BashOutput` and `KillShell` with `Bash`. | `Read, Glob, Grep, Write, Edit, MultiEdit` |
| `agent.toolAgent.searxngUrl` | Address of the SearXNG server that `WebSearch` of the in-process agent (`deepseek:`, `llamacpp:`) asks, for example `http://127.0.0.1:8888`. There is no web search without it. SearXNG needs `json` in `search.formats` of its `settings.yml`; `search.default_lang` there decides which language is preferred. `WebSearch` must also be in `agent.availableTools`. | none |
| `agent.approvedTools` | Subset that never prompts. Claude `--allowedTools`; Cursor gets `--force` only when this contains `Bash`; Codex chat and the in-process agent skip the prompt. | `Read, Glob, Grep` |
| `agent.permissions.bash.allowlist` | Command prefixes that run without a prompt even when `Bash` is not approved. Claude `Bash(prefix:*)` and Cursor `Shell(prefix*)` allow rules; enforced directly by Codex chat and the in-process agent, where a command that matches still asks when it writes to a file through a redirect (`> notes.md`), starts something with `&`, uses a flag that writes or runs something (`find -delete`, `find -exec`, `rg --pre`, `git diff / log / show --output`; an entry that names the flag clears it), defines a function or runs a subshell, or names something gaviero cannot work out (`$(…)`, a variable without a value). Set `[]` to disable. | read-only commands plus `cargo check / test / build / clippy` |
| `agent.permissions.bash.denylist` | Command token sequences that never run, whatever else is approved. Claude and Cursor deny rules; Codex `.codex/rules/gaviero.rules` (`forbidden`, enforced even under the swarm bypass flag); enforced directly by Codex chat and the in-process agent. | none (a built-in list blocks `sudo`, `rm -rf`, `curl … \| sh`) |
| `agent.permissions.bash.timeoutSecs` / `outputCapBytes` | Limits for one in-process shell command. | `120` / `30720` |
| `agent.permissions.sensitivePaths.allow` | Path globs exempted from the sensitive-file list (`.env*`, keys, `*.pem`, `.npmrc`, `.docker/config.json`, …). Never exempts the hard floor: agent credentials (`~/.claude/.credentials.json`, `~/.codex/auth.json`, `~/.gaviero/remote`, `~/.gaviero/secrets.toml`) and gaviero's own state (`.gaviero/history`, `turns`, `egress`, `remote`, `mcp-http-token`, `memory.db*`, …). | none |
| `agent.permissions.read.deny` | Extra workspace-relative globs agents may never read. | none |
| `agent.permissions.read.blockOutsideWorkspace` | Refuse agent file reads outside the workspace folders (Claude `blockReadsOutsideWorkingDirectories`, which also covers Bash). Claude also asks about Bash commands whose reads it cannot resolve (`for` loops, `python3 -c`, `eval`, `cd X && a; b`); gaviero answers those itself when its shell policy clears the command and every path it names is inside the workspace folders, `extraFolders` or `scratchFolders`. A read outside still prompts, naming the path. | `true` |
| `agent.permissions.read.extraFolders` | Folders outside the workspace that agents may read but not edit — absolute, `~/…`, or relative to the folder holding `.gaviero/settings.json`. They are not workspace folders: no turn review, indexing, memory scope or `GAVIERO.md` discovery. Entries that don't exist, or that lie inside or contain a workspace folder, are skipped. | none |
| `agent.permissions.scratchFolders` | The only folders outside the workspace where agents may write: temporary files, test runs, build output, downloaded packages, cloned repos, git worktrees and experiments. Every agent may read and write there without a prompt; a write anywhere else outside the workspace asks you in chat and is refused where nobody can answer ([how](#scratch-folders)). Everything there may be deleted at any time. Paths resolve like `read.extraFolders`. Changes there are **not** part of turn review, and the folders get no indexing, memory scope or `GAVIERO.md` discovery; the sensitive-file and hard-floor rules still apply. A folder that doesn't exist is created. Entries that lie inside or contain a workspace folder, or that lie inside a `read.extraFolders` entry, are skipped. With no folder set, writes outside the workspace are not checked. | none |
| `agent.network.mode` | `off` · `log` · `ask` · `enforce`. Every agent CLI and gaviero's own HTTP clients go through a loopback CONNECT proxy (no TLS decryption) that records host:port per provider in `.gaviero/egress/connections.ndjson`. `log` warns in chat on hosts not in `agent.network.allow`, `ask` holds the connection for your decision, and `enforce` refuses it. `gaviero-cli` treats `ask` as `enforce`. | `log` |
| `agent.network.allow` | Host patterns that never warn (`host` or `*.suffix`). | `*.anthropic.com`, `chatgpt.com`, `*.chatgpt.com`, `api.openai.com`, `*.openai.com`, `*.cursor.sh`, `api.deepseek.com`, `context7.com`, `*.context7.com` |
| `agent.network.askTimeoutSecs` | How long an `ask` waits before denying. | `60` |
| `agent.egress.captureClaudeBodies` | Have Claude write each raw API request body (`OTEL_LOG_RAW_API_BODIES`). After the turn, gaviero scans the bodies for secrets, warns in chat, logs one row per request (size, SHA-256, redacted findings) to `.gaviero/egress/claude-requests.ndjson`, and deletes them. | `true` |

**When a change counts.** The hooks of Claude, Cursor and `agy:` apply the rules from when the turn started. A change to `.gaviero/settings.json` counts from the next turn, whoever makes it, so an agent cannot widen its own access by editing the file. gaviero passes the rules to the agent in `GAVIERO_HOOK_POLICY`; never set that variable by hand. (Whether the Cursor CLI hands its environment on to hooks has not been checked; if it does not, Cursor's hooks read the file as it is at that moment.) A hook that finds it but cannot read it refuses the call (for Claude, withholds the Bash output): install `gaviero` and `gaviero-cli` from the same build. If the lists under `agent.permissions` are too long to pass on (about 32,000 bytes), the agent is not started and the message names the size.

Matching: an allowlist entry is a prefix on a word boundary, and every segment of a compound command (`&&`, `||`, `;`, `|`) must match one — `cargo test && curl x` is not cleared by `cargo test`. A denylist entry matches as a token sequence anywhere in the command, last token as a prefix — `git push --force` catches `cd x && git push --force-with-lease`; `gh` catches `gh pr create` but not `echo high`. Claude and Cursor only support prefix rules natively, and Codex only token prefixes, so a denied sequence buried mid-segment is caught by gaviero's own gate (Codex chat, DeepSeek) but not by Claude or Cursor.

What happens to a command that is available but neither approved nor allow-listed: Claude, Codex chat and DeepSeek prompt you; headless Cursor auto-rejects it. Swarm agents always run auto-approved, so only the denylist applies there.

### Protected files and outbound traffic

`.gaviero/settings.json` decides which files agents may read and where they may connect. Gaviero compiles that policy into each provider's own form at every launch; never edit the provider files by hand.

**Choose which files are off-limits:**

```json
{
  "agent": {
    "permissions": {
      "read": {
        "deny": ["private/**", "config/prod.yaml"],
        "blockOutsideWorkspace": true,
        "extraFolders": ["../shared-docs", "~/reference/api-specs"]
      },
      "sensitivePaths": {
        "allow": ["tests/fixtures/**"]
      }
    }
  }
}
```

| Category | Files | Can you exempt it? |
|---|---|---|
| Your additions | Globs listed in `agent.permissions.read.deny`, relative to the folder | You remove the entry |
| Built-in sensitive files | `.env` and `.env.*` (templates such as `.env.example` stay readable), `id_rsa`, `id_ed25519`, `id_dsa`, `id_ecdsa`, `.ssh/`, `.aws/`, `credentials`, `.netrc`, `secrets.{toml,yaml,json}`, `*.pem`, `*.key`, `*.p12`, `*.pfx`, `*.jks`, `*.keystore`, `.npmrc`, `.pypirc`, `.git-credentials`, `.pgpass`, `.docker/config.json`, `.kube/config` | Yes, with `agent.permissions.sensitivePaths.allow` |
| Hard floor | `~/.claude/.credentials.json`, `~/.codex/auth.json`, `~/.gaviero/remote`, `~/.gaviero/secrets.toml`, and gaviero's own state: `.gaviero/history`, `turns`, `egress`, `remote`, `mcp-http-token`, `secrets.toml`, `mcp_calls.ndjson`, `memory.db*`, `code_graph.db*` | Never |
| Outside the workspace | Anything outside the workspace folders, while `agent.permissions.read.blockOutsideWorkspace` is `true` (the default) | Set it to `false`, or list specific folders in `agent.permissions.read.extraFolders` (read-only; the built-in sensitive files and the hard floor stay blocked inside them) |

`.gaviero/settings.json`, `.gaviero/skills/` and `.gaviero/tmp/` stay readable; spilled prompts live in `.gaviero/tmp/`.

These rules come from the same three settings layers as everything else (user, workspace, repo). In a multi-folder workspace the workspace's `.gaviero` folder, beside the `*.gaviero-workspace` file, usually lies outside every workspace folder, so agents get it as a read-only folder (like `agent.permissions.read.extraFolders`) and can check the settings without a permission prompt. Its hard-floor entries stay blocked.

Skill folders outside the workspace are read-only folders too: the user-wide `$GAVIERO_ROOT/.gaviero/skills` (`~/.gaviero/skills` when `GAVIERO_ROOT` is unset), the workspace's `.gaviero/skills`, and every `skills.extraRoots` entry (dropped while a settings layer does not parse). So a skill's own files, such as `scripts/` and `references/` next to its `SKILL.md`, can be read without a prompt. Agents cannot edit them. When a `$skill` folder holds more than `SKILL.md`, its `<skill>` block starts with `Base directory for this skill: <folder>`, so the agent can find the paths the skill names.

**Antigravity CLI (`agy:`).** `providers.agy.command` (default `"agy"`) is the binary gaviero launches as `<command> acp`; `providers.agy.args` (default `[]`) are extra arguments after `acp`, and `--disable-telemetry` is added unless they already carry it. agy uses its own Google sign-in (run `agy` once to log in). Effort is part of the model id (`agy:gemini-4-neon-high`), and `/model` lists what agy offers. Besides `.agents/hooks.json`, gaviero adds a `.gaviero/skills` entry to `<folder>/.agents/skills.json` when that folder exists, so agy's own skill list includes the repository's gaviero skills.

**How each provider gets the policy:**

| Provider | How the policy is applied |
|---|---|
| Claude | `--setting-sources user,project` plus a `--settings` layer of `Read(...)` deny rules (they cover the Read tool, Grep and Bash `cat`) and the outside-workspace block. A `PostToolUse` Bash hook (`gaviero-cli --hook claude:post-tool-use`) withholds output lines from protected files, e.g. `grep -r` hits, and redacts secret-looking values. A startup chat message lists any `~/.claude/settings.json` allow rules that would skip gaviero's prompts. |
| Cursor | `.cursor/hooks.json`, written in each workspace folder at startup (`beforeReadFile`, `beforeShellExecution`, `preToolUse` → `gaviero-cli --hook cursor:…`). Cursor's `cli.json` `Read()` denies do not stop reads. |
| Codex (chat) | A deny-read permission profile in `thread/start`, running under the MXC sandbox on Windows. If Codex cannot enforce it, the session fails closed with an explanation. Shell environment variables named `*KEY*`, `*SECRET*` or `*TOKEN*` are filtered out. |
| `deepseek:` | Enforced in-process, Bash file arguments included. |
| `agy:` | gaviero's `"gaviero"` entry in `<folder>/.agents/hooks.json`, merged at startup and before every agy spawn (a `PreToolUse` hook → `gaviero-cli --hook agy:pre-tool-use`). It refuses sensitive and outside-workspace reads (`/add-dir` grants and `read.extraFolders` allowed), writes outside the workspace, into read-only folders or to `.agents/hooks.json` itself, `run_command` without `Bash` in `agent.availableTools` or touching a protected path, tools missing from `agent.availableTools`, and MCP servers gaviero did not register. With `Bash` offered, a shell command can still write files the edit tools may not, `.agents/hooks.json` included. agy blocks every tool call when the hook command fails, so keep the `gaviero-cli` beside the TUI current. |

`agent.permissions.read.extraFolders` reaches each provider as: Claude — `--add-dir` per folder plus `Edit(//folder/**)` denies (they cover Edit, Write and MultiEdit, not Bash) and the sensitive-file denies anchored there; Codex chat — a `"read"` entry per folder in the permission profile (sensitive-file globs are not repeated under it); `deepseek:` — Read, Grep and Glob accept paths there, writes stay workspace-only. Every provider is told about the folders and that they are read-only in its system prompt; Cursor and `dsh:` get only that notice. A Bash command that writes into one of these folders is not caught by turn review, which only covers workspace folders; with a scratch folder set, the check below asks about it or refuses it.

#### Scratch folders

Agents keep everything temporary in `agent.permissions.scratchFolders`, for example `"agent": {"permissions": {"scratchFolders": ["~/gaviero-scratch"]}}`. Set it in the user-wide settings to use one folder for all projects. You can delete what is in it at any time: agents are told to keep results, and the script or steps that produce them, in the workspace. gaviero never cleans the folder.

With a folder set, every agent gets three things:

- **The rule**, in its system prompt.
- **`TMPDIR`** (also `TMP` and `TEMP`) set to `tmp/` in the first folder, so `mktemp`, compilers and test runners stay out of `/tmp` without being told.
- **A check** of each edit and shell command that writes outside the workspace and these folders. In chat you are asked under the name "Write outside the workspace"; "allow for this session" and "allow everything for this prompt" do not cover it. With `/autoapprove`, for swarm agents and `gaviero-cli`, and for Cursor and `agy:`, whose hooks cannot ask, the write is refused and the agent is told where to put the file.

| Provider | Access to the folders | Check on writes elsewhere |
|---|---|---|
| Claude | `--add-dir` per folder, plus the sensitive-file denies anchored there | `PreToolUse` hook (`gaviero-cli --hook claude:pre-tool-use`) on Bash, Write, Edit, MultiEdit and NotebookEdit. Claude's own notes (`~/.claude/projects/<project>/memory/`) are exempt. |
| Codex (chat) | a `"write"` entry per folder in the sandbox profile; file changes accepted there | Codex's sandbox, then the approval request of a command that has to leave it |
| Codex (swarm) | the same `"write"` entries | Codex's sandbox. None when `--mcp-codex-trust granted` turns the sandbox off: only the prompt and `TMPDIR` then |
| `dsh:` | `additionalWritableRoots` in dsh's sandbox policy, through a launch patch in `~/.gaviero/dsh/` | dsh's sandbox, then its approval request |
| `deepseek:`, `llamacpp:` | the file tools accept paths there | the in-process Bash tool; the file tools refuse paths elsewhere |
| `agy:` | `additionalDirectories` | the `PreToolUse` hook |
| Cursor | the shell writes there as anywhere | `preToolUse` (edits) and `beforeShellExecution` hooks |

The check reads the command's text: redirections, `cp`, `mkdir`, `git clone`, `cargo --target-dir` and similar, through `cd`, variables and loops. It cannot see a path that a program chooses itself — a Python script that opens `/tmp/x`, or a package manager's cache — unless the provider has a sandbox (Codex, `dsh:` on Linux and macOS). A command that is approved to run outside that sandbox is no longer held by it, and `dsh:` asks for that approval when a command fails in it; with `/autoapprove` and in a swarm, gaviero approves it unless the command's text names an outside path. A swarm agent's git worktree itself stays in the cache folder (`~/.cache/gaviero-worktrees`), since it holds work that is not merged yet; its scratch folders are those of the project it belongs to.

Gaviero itself refuses to inline a protected `@`-mention or attachment; a chat message says which rule matched. It also redacts secret-looking values from injected memory, memory-extractor transcripts and the history log.

**Watch outbound traffic:**

```json
{
  "agent": {
    "network": {
      "mode": "log",
      "allow": ["*.anthropic.com", "chatgpt.com", "*.cursor.sh"],
      "askTimeoutSecs": 60
    },
    "egress": { "captureClaudeBodies": true }
  }
}
```

`mode` can be:
- `off`: no proxy.
- `log` (default): warn in chat the first time a provider reaches a host not on the allowlist.
- `ask`: hold the connection until you answer in the permission overlay. `gaviero-cli` has no prompt, so it refuses instead.
- `enforce`: refuse hosts not on the allowlist.

**Logs**, in `<folder>/.gaviero/egress/` (agents cannot read this directory):

| File | What it records |
|---|---|
| `connections.ndjson` | One row per connection: time, provider (`claude`, `codex`, `agent` for Cursor, `deepseek`, `context7`, …), host, port, decision, bytes up and down, duration. Destinations only: the proxy does not decrypt TLS. |
| `claude-requests.ndjson` | One row per Claude API request: session, model, size, SHA-256, and any secret-looking values found (redacted excerpts only), each with its `classification` and, when known, the `source` file it was read from. The raw bodies are deleted after the scan. |
| `hooks.ndjson` | Every Claude and Cursor hook decision: the path or command, and whether it was allowed, denied or redacted, with the reason. |

Only Claude's request contents are captured; for the other providers the log shows which hosts they reached, not what they sent.

**Fixture classification.** Each secret-looking value in a Claude request is traced to the file it came from: the `Read` call behind a tool result, or the `path:` prefix of a `grep` line. It is then classified, checking in this order:

| Classification | When |
|---|---|
| `allowlisted` | The value's line carries an allowlist marker: `pragma: allowlist secret`, `gitleaks:allow` or `trufflehog:ignore`. |
| `test-path` | The source is test code or data: a `tests/`, `test/`, `__tests__/`, `fixtures/`, `testdata/` or `spec/` folder; a name like `*_test.*`, `test_*.py`, `*.test.*`, `*.spec.*` or `conftest.py`; or, in a Rust file, every occurrence sits after `#[cfg(test)]`. |
| `dummy-pattern` | The value doesn't look random: sequential (`ABCDEFGH…`, `123456…`), repetitive (`aaaa…`, few distinct characters), a placeholder word (`EXAMPLE`, `dummy`, `fake`, `test`, `canary`, …), or a PEM block with a tiny body. |
| `unclassified` | None of the above. |

Only `unclassified` values get a chat warning each. The others are summed into one line ("N fixture-like secret values … not shown") and kept in full in the log. These signals are hints, not proof: an agent or a planted file can add a marker, so nothing is dropped.

**Known gaps:**
- Cursor recursive searches (`grep -r`, `rg`) can surface protected content, since Cursor offers no shell-output redaction.
- Cursor reads `.cursor/hooks.json` from the enclosing git repository's root, so a workspace folder nested inside another repository is unprotected unless that root carries the hooks too.
- Claude `sensitivePaths.allow` exemptions do not reach sibling workspace folders.
- Codex ignores `sensitivePaths.allow` exemptions, and its swarm `codex exec` path has no deny profile.
- The proxy observes only clients that honour `HTTPS_PROXY`.

Per-crate configuration details: [gaviero-tui](../crates/gaviero-tui/README.md#configuration), [gaviero-core](../crates/gaviero-core/README.md#configuration), [gaviero-cli](../crates/gaviero-cli/README.md#configuration).
