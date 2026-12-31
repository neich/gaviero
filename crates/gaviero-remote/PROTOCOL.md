# Gaviero Remote Protocol — v1.13 (1.0 frozen; 1.1 through 1.13 additive)

Normative wire contract between the gaviero TUI sidecar (server) and the mobile client.
1.0 was frozen by Plan A V3 unit A0 on 2026-08-05; 1.1 was added by Plan C V1 unit C0 on
2026-09-09 and changes nothing a 1.0 client relies on. The machine-readable form is
`protocol.schema.json` (generated from the Rust DTOs in this crate — Rust is the source of
truth); one example fixture per frame lives in [`fixtures/`](fixtures/). Where prose and
schema disagree, the schema wins.

```
PROTOCOL_VERSION  = { major: 1, minor: 13 }
WebSocket path    = /v1/ws
Subprotocol       = gaviero.v1
Instances path    = /v1/instances      (HTTPS GET, 1.1, on every instance)
CLI runs path     = /v1/cli-runs       (HTTPS GET, 1.11, on every instance)
```

The document version of the plan that produced this (V3 / Plan C V1) is unrelated to the wire
version.

## 1.1 additions (Plan C V1 §4)

Feature-detect through `hello.capabilities`, never through `minor`.

| Where | Addition | Capability |
|---|---|---|
| `hello.capabilities` | contains `"latest_page"` and `"instances"` | — |
| `hello.machine` | optional `MachineInfo { host, directory_url? }` — the machine host the certificate covers (`<machine>.<relay host>`) and `https://<route>/v1/instances` | — |
| `request_messages.before_seq` | **optional**; absent ⇒ the newest page, exactly as if `u64::MAX` had been sent | `latest_page` |
| `GET /v1/instances` | HTTPS resource on every instance listener, so any instance's relay route lists the whole machine. `Authorization: Bearer` required (`401` otherwise), `Cache-Control: no-store`, `429` above 10 requests/s per listener. Body is `InstanceDirectory` (§DTOs). Only instances with a fresh heartbeat (≤ 90 s) are listed. | `instances` |
| QR payload | optional `workspace_id`, `machine`, `directory_url` (§QR pairing payload) | — |
| Token scope | one bearer token per **machine** by default (`~/.gaviero/remote/token`); a workspace may opt out with `remote.tokenScope: "workspace"` and then has its own token. Rotation propagates to every running instance on the machine (each closes its client with `4006`). | — |

Compatibility: a 1.0 client talking to a 1.1 server ignores the new fields and works unchanged. A
1.1 client talking to a 1.0 server must send `before_seq` (any value ≥ the newest `seq`, e.g.
`9007199254740991`) and treat the instance as directory-less.

## 1.2 additions — turn review

Feature-detect through the `turn_review` capability. In TUI chat every file a turn changed on disk
is captured by the desktop; when a turn changed anything its review is **mandatory**: the
conversation refuses `send_prompt` (`command_error { turn_review_pending }`) until the review is
finalized, from either side.

| Where | Addition |
|---|---|
| server frame `turn_review_pending` | `{ review: TurnReview }` — a review opened (upsert by `turn_id`) |
| server frame `turn_review_updated` | `{ review: TurnReview }` — decisions or overlap marks changed (upsert) |
| server frame `turn_review_resolved` | `{ turn_id, conv_id?, kept, reverted, failed? }` — finalized; drop it, the conversation is unblocked |
| `snapshot.open_turn_reviews` | optional `[TurnReview]`, omitted when empty; a snapshot replaces the client's set |
| client frame `turn_review_action` | `{ turn_id, action, path? }` — the four decisions, each applied immediately: `keep_file` (accept) / `revert_file` (reject: back to the pre-prompt version, but for what others changed, see below) for one file, `keep_all` / `revert_all` for every file still `pending`. The review ends (`turn_review_resolved`) once no file is `pending`. `finalize` is accepted as `keep_all`. `path` (a `TurnReviewFile.path`) required for the per-file actions. |
| `command_error.code` | `turn_review_pending`, `unknown_turn_review` (already finalized — usually by the desktop; refresh, do not retry) |

A reject keeps what was changed in the file *after* the turn and, when the desktop traced the writes,
what others changed in it *during* the turn. When that is not possible, `revert_file` / `revert_all`
fails for that file with `invalid_payload` and leaves it `pending`. Overwriting changes made after the
turn needs a confirmation that is desktop-only.

Compatibility: a 1.1 client ignores the new frames and the snapshot field; its `send_prompt` on a
blocked conversation fails with a code it maps to `unrecognized`.

- **major** bumps on incompatible envelope or semantic changes. The server rejects a
  different major.
- **minor** bumps on backward-compatible additions (new optional fields, new ignorable
  server events, new capability strings). Clients MUST ignore unknown frame types and
  unknown fields.

## Transport and handshake

- TLS is terminated in-process (rustls). The sidecar binds loopback only and is reached
  through gaviero-relay ([docs/remote-relay.md](../../docs/remote-relay.md)). The QR URL is
  `wss://<route>/v1/ws`, where the route `<workspace-id>-<machine>.<relay host>` is the
  TLS server name the client sends in SNI to the relay on 443 — never an IP or `localhost`.
- Trust: the leaf is issued by a per-machine private CA delivered in the QR as `tls_ca`; a
  client MUST trust only that CA for the machine (no system roots) and keep host-name
  verification on. The relay only passes TCP through; it never terminates TLS.
- The bearer token is accepted **only** in the HTTP upgrade header
  `Authorization: Bearer <token>`. Never in the URL, query string, subprotocol, or any
  frame. The server rejects the upgrade otherwise.
- The client MUST request subprotocol `gaviero.v1`.
- After upgrade, the client MUST send `client_hello` before any other frame. The server
  replies with `hello`. A newly authenticated **and version-compatible** client evicts any
  previous client with close code 4005; a failed handshake never evicts.
- All frames are text frames containing one JSON object. Binary frames, malformed JSON,
  and frames over `limits.max_frame_bytes` are protocol errors (close 4003 / 4004).
- The server pings every 20 s and closes after 60 s without pong or traffic. A
  backgrounded phone hitting this is normal; reconnect and resnapshot.

## Envelopes

Client → server:

```json
{ "version": {"major":1,"minor":0}, "instance_id": "…", "command_id": "…",
  "type": "…", "payload": { } }
```

Server → client:

```json
{ "version": {"major":1,"minor":0}, "instance_id": "…", "seq": 42, "revision": 7,
  "type": "…", "payload": { } }
```

- `instance_id` is random per TUI launch, delivered in `hello`. The client echoes it on
  every frame. **Exception:** on `client_hello` (the only frame sent before `hello`) it is
  `null`. An incoming server frame with a different `instance_id` means the TUI restarted:
  drop local state and resnapshot.
- `command_id` is client-generated and unique per command (monotonic counter + session
  nonce). The server deduplicates repeats within a bounded recent-ID cache, so retrying a
  flaky send is safe.
- `seq` is monotonic per `instance_id`, assigned only when a frame is emitted, and
  continues across socket generations. A gap means missed frames → send
  `request_snapshot`.
- `revision` is the global snapshot generation. It orders snapshots and signals staleness.
  It is **never** sent back as a command precondition — freshness is per entity (below).
- Optional fields are **omitted** when absent (not `null`); the single exception is
  `client_hello`'s envelope `instance_id`, which is literally `null`.

## Command correlation

Every command receives exactly one terminal response: `command_result { command_id,
status, result? }` or `command_error { command_id, code, message }`.
`status: "accepted"` **is terminal** — it means validated-and-started; the outcome then
arrives as ordinary lifecycle events keyed by the `turn_id` / `proposal_id` carried in
`result`. A command never gets both an `accepted` and a later `completed`.

`command_error.code` (frozen; additions are minor bumps):

```
invalid_payload      unknown_type          unknown_conversation  unknown_request
unknown_proposal     invalid_hunk          stale_request         stale_proposal
stale_conversation   conversation_streaming  slash_not_allowed   confirm_required
too_large            rate_limited          duplicate_command     internal_error
turn_review_pending  unknown_turn_review                                         (1.2)
```

## Per-entity freshness — first-writer-wins

The desktop and the phone are both live; losing a race is normal, not an error. Never
retry a stale command blindly — re-read the entity and let the user decide.

| Command | Token sent | On mismatch |
|---|---|---|
| `permission_decision` | `request_id` | `stale_request`. First valid answer (either side) takes the oneshot sender and wins; the loser's command fails without mutation; **both** sides then see `permission_closed` with `answered_by`. |
| `review_action` (all actions incl. `finalize`) | `proposal_revision` | `stale_proposal`, no mutation. Re-read from the last `proposal_updated`. Actions are absolute sets, not toggles. |
| `rename_conversation`, `reset_conversation` | `conv_revision` | `stale_conversation`, no mutation. Refresh from `conversation_state_changed`. |
| `send_prompt`, `slash`, `switch_conversation`, `new_conversation`, `interrupt`, `request_*` | none (id validity only) | `send_prompt` additionally fails with `conversation_streaming` on a streaming target. |

Every reducer that mutates an entity bumps that entity's revision in the same transition
that emits the outbound event, so a client that applied the last event it received always
holds the current token.

## Close codes

```
4001 unauthorized          4005 replaced
4002 unsupported_version   4006 token_rotated
4003 protocol_error        4007 server_shutdown
4004 frame_too_large       4008 slow_client
```

## Client frames

| type | payload |
|---|---|
| `client_hello` | `{ protocol_version, client_name, client_version }` |
| `send_prompt` | `{ conv_id, text }` |
| `slash` | `{ conv_id, line, confirmed }` — `confirmed: true` required for entries in `hello.confirm_required` |
| `permission_decision` | `{ request_id, allow, answers?, typed_answers?, message?, grant? }` — see Permission safety; `grant` since 1.4 (`permission_turn_grant`), more values since 1.6 (`permission_grants`); `typed_answers` since 1.13 (`typed_answers`) |
| `review_action` | `{ proposal_id, proposal_revision, action, hunk_index? }` — `action ∈ accept_hunk \| reject_hunk \| accept_all \| reject_all \| finalize`; `hunk_index` required for the per-hunk actions |
| `new_conversation` | `{ }` |
| `switch_conversation` | `{ conv_id }` |
| `rename_conversation` | `{ conv_id, conv_revision, title }` |
| `reset_conversation` | `{ conv_id, conv_revision }` |
| `interrupt` | `{ conv_id, turn_id? }` |
| `request_snapshot` | `{ }` |
| `request_messages` | `{ conv_id, before_seq?, limit }` — `limit` clamped to 1–200; `before_seq` optional since 1.1 (absent ⇒ newest page) |
| `request_proposal` | `{ proposal_id }` |
| `request_terminals` | `{ terminal_id?, history? }` — requires `shell_sessions`; lists tabs and reads the selected screen; `history` since 1.7 (`shell_history`) |
| `terminal_input` | `{ terminal_id, text }` — requires `shell_sessions`; writes UTF-8 input and control keys to the named PTY |
| `request_file_completions` | `{ query, limit? }` — requires `file_completions`; workspace paths for an `@` reference |
| `list_directory` | `{ path? }` — requires `file_browser`; absent/empty ⇒ the workspace roots. `path` is an explorer display path `<root-label>/<rel>`. |
| `read_file` | `{ path }` — requires `file_browser`; reads one regular UTF-8 file, read-only. |
| `turn_review_action` | `{ turn_id, action, path?, folder? }` — requires `turn_review` (1.2); see §1.2 additions; `folder` since 1.5 (§Turn review folders) |
| `request_skill_completions` | `{ query, limit? }` — requires `skill_completions` (1.8); catalog skills for a `$skill` invocation |
| `request_swarm` | `{ agent_id?, output_token? }` — requires `swarm_activity` (1.10); the desktop SWARM panel's run and one agent's output, read-only |

There is **no** `rotate_token` command. Rotation is desktop-only and reaches the client as
close 4006.

## Server frames

| type | payload |
|---|---|
| `hello` | `{ protocol_version, instance_id, tui_version, workspace: { id, display_name }, capabilities, confirm_required, allowed_slash_commands, limits, machine? }` — `machine` since 1.1 |
| `snapshot` | `{ revision, conversations: [ConversationSummary], active_id, active_conversation: ConversationState, open_permissions: [PermissionRequest], open_proposals: [ProposalSummary], settings: RemoteSettings, open_turn_reviews? }` — `open_turn_reviews` since 1.2 |
| `conversation_state_changed` | `{ conversation: ConversationSummary, active_id }` — upsert by `conv_id` |
| `conversation_removed` | `{ conv_id, active_id }` |
| `message_page` | `{ conv_id, messages: [Message], oldest_seq, has_older_messages }` |
| `stream_chunk` | `{ conv_id, turn_id, text }` — coalesced ~50 ms; append-only within a turn |
| `streaming_status` | `{ conv_id, turn_id, status }` — `status` is a free-form display string |
| `streaming_ended` | `{ conv_id, turn_id, cancelled, error?, proposal_count }` |
| `tool_call_started` | `{ conv_id, turn_id, tool_name }` |
| `message_complete` | `{ conv_id, message: Message }` |
| `permission_request` | `{ conv_id, request_id, tool_name, description, input, ask?, mcp_server?, grants? }` — `input` is display-only; `mcp_server` since 1.4; `grants` since 1.6 |
| `permission_closed` | `{ conv_id, request_id, outcome, answered_by }` — `outcome ∈ allowed \| denied \| superseded \| cancelled`; `answered_by ∈ desktop \| remote \| system` |
| `proposal_created` | `{ proposal: Proposal }` |
| `proposal_updated` | `{ proposal: Proposal }` |
| `proposal_detail` | `{ proposal: Proposal }` — response to `request_proposal` |
| `proposal_finalized` | `{ proposal_id, path, outcome }` — `outcome ∈ accepted \| partially_accepted \| rejected` |
| `token_usage` | `{ conv_id, turn_id, usage }` |
| `cost_update` | `{ conv_id, turn_id, usd }` |
| `command_result` | `{ command_id, status, result? }` — `status ∈ accepted \| completed` |
| `command_error` | `{ command_id, code, message }` |
| `turn_review_pending` / `turn_review_updated` | `{ review: TurnReview }` — 1.2 |
| `turn_review_resolved` | `{ turn_id, conv_id?, kept, reverted, failed? }` — 1.2 |

`workspace.display_name` (in `hello`, `GET /v1/instances` and relay presence) is the workspace
root's folder name, unique among the workspaces that started a sidecar on the machine: when two
share a folder name, each gains the nearest parent folder that tells them apart
(`gaviero (git)` / `gaviero (Dropbox)`). The desktop decides it at sidecar start.

`hello.capabilities` is an array of strings, **empty in 1.0**; the shape is frozen so
minor versions can advertise features. 1.1 advertises `latest_page` and `instances`; 1.2 adds
`turn_review`; 1.3 adds `file_browser`; 1.4 adds `permission_turn_grant`; 1.6 adds `permission_grants`; 1.7 adds `shell_history`; 1.8 adds `skill_completions`; 1.10 adds `swarm_activity`; 1.11 adds `cli_runs`; 1.13 adds `typed_answers`. Clients
ignore unknown entries.

## DTOs

```text
ProtocolVersion      { major: u16, minor: u16 }

MachineInfo          { host, directory_url? }                                   (1.1)
InstanceInfo         { instance_id, workspace: { id, display_name }, url, port,
                       tui_version, started_at, client_connected,
                       last_activity_at?, status? }   (1.1; last_activity_at 1.9; status 1.12)
  url is wss://<host>:<port>/v1/ws; started_at is RFC 3339; never a path or a token;
  conversation content only in status.headline (Plan C invariant 14, narrowed in 1.12).
  last_activity_at (RFC 3339) is the instance's latest prompt sent, permission request or
  question, turn review pending, or turn end — whether or not a phone was attached; absent
  until the first one since the instance started. The heartbeat is rewritten at once when it
  moves. Clients order their instance list by it.
InstanceStatusDigest { working, waiting, review, headline? }                    (1.12)
  Conversation counts: working (streaming or background agents running), waiting (a
  permission or question for the user), review (turn reviews pending). headline is one line,
  at most 80 characters, secret-scanned, absolute paths reduced to their last component: the
  oldest wait or review with its conversation title, else the user's note for the project,
  else the agent's latest session thread. Rewritten in the heartbeat when it changes. Older
  servers omit status; clients show no chip then.
InstanceDirectory    { protocol_version, host, generated_at, instances: [InstanceInfo] }  (1.1)
  Body of GET /v1/instances. Fixture: fixtures/http/instances.json.

ConversationSummary  { conv_id, conv_revision, title, model?, effort?, namespace?,
                       is_streaming, pending_turn_id?, context_pressure?, auto_approve,
                       last_message_preview? }
  model is a full `provider:model` spec. context_pressure = { used_tokens, max_tokens }.

ConversationState    { summary: ConversationSummary, messages: [Message],
                       oldest_seq, has_older_messages }
  At most the latest 100 messages and 512 KiB encoded.

Message              { seq, role, content, truncated, full_bytes?, tool_calls: [string],
                       code_blocks: [CodeBlock] }
  role ∈ user | assistant | system. seq is monotonic per conversation, survives
  /compact and /reset, and is NOT the envelope seq. Over 128 KiB the head is sent with
  truncated: true and full_bytes set.

CodeBlock            { start_byte, end_byte, language?, truncated, spans: [Span] }
Span                 { start_byte, end_byte, class }

PermissionRequest    { conv_id, request_id, tool_name, description, input, ask?, mcp_server?,
                       grants? }                                 (grants 1.6)
PermissionGrant      "mcp_server_turn"                                        (1.4)
                   | "tool_session" | "mcp_server_session" | "turn_all"      (1.6)
Ask                  { questions: [AskQuestion] }
AskQuestion          { question, header, multi_select, options: [AskOption] }
AskOption            { label, description }

Proposal             { proposal_id, proposal_revision, conv_id?, source, path, status,
                       is_deletion, conflicts_with: [u64], hunks: [Hunk] }
  status ∈ pending | partially_accepted | accepted | rejected | superseded
  path is workspace-relative. source is a free-form producer label.

Hunk                 { index, original_range, proposed_range, original_text,
                       proposed_text, truncated, hunk_type, description, status }
  hunk_type ∈ added | removed | modified;  status ∈ pending | accepted | rejected
  original_range / proposed_range = { start_line, end_line } — 0-indexed, display-only.
  index is the position in the gate's structural_hunks at creation, stable for the
  proposal lifetime, and is what review_action sends back.

ProposalSummary      { proposal_id, proposal_revision, conv_id?, source, path, status,
                       is_deletion, conflicts_with, hunk_count, added_lines,
                       removed_lines, hunks: [HunkSummary] }
HunkSummary          { index, hunk_type, description, status }
  Never carries hunk text.

TurnReview           { turn_id, conv_id?, outcome, files: [TurnReviewFile], warnings? }  (1.2)
  outcome ∈ completed | cancelled | failed
TurnReviewFile       { path, folder?, change, decision, revertible, binary, overlap_with? }  (1.2; folder 1.5)
  change ∈ added | modified | deleted
  decision ∈ pending | keep | revert | revert_hunks — pending = not decided yet; keep =
  accepted; revert = rejected (the turn's changes are already undone on disk);
  revert_hunks is not produced by current desktops.
  path is workspace-folder-relative; folder (1.5) labels that workspace folder. revertible: false ⇒ keep is the only option.
  overlap_with lists turn ids whose window overlapped and changed the same path, and the
  names of other agents that changed it (`chat 'x'`, `editor`, …).

RemoteSettings       { default_model?, default_effort? }
  Explicit allow-list; never raw workspace settings. Additions are minor bumps.

TokenUsage           { input_tokens, cache_creation_input_tokens,
                       cache_read_input_tokens, output_tokens }

Limits               { max_frame_bytes, max_prompt_bytes, command_rate_per_second }
```

### Highlighting offsets (normative)

**All `CodeBlock` and `Span` offsets are UTF-8 byte offsets into `Message.content`, with
exclusive ends.** A `CodeBlock` range covers the entire fenced block **including** the
opening and closing fences; `Span` offsets are absolute into `content` (not relative to
the block). Dart strings are UTF-16 — the client must slice `utf8.encode(content)` (or
build an offset table), never `String.substring`. `class` is a semantic tree-sitter
capture name (`keyword`, `string`, `function.method`, …); unknown classes render as plain
text; the server never sends colors. `truncated: true` on a block (over 256 KiB) means no
spans — render plain. Span fields exist from 1.0 and may be empty until highlighting
ships (A7).

### Permission safety (normative)

A permission decision cannot change *what* executes. The wire carries `answers: [[u32]]`
— per question, the selected option indices — never a tool-input document. The server
rejects `answers` on a non-`AskUserQuestion` permission, validates
`answers.len == questions.len`, every index in range, exactly one selection when
`multi_select` is false, then rebuilds the tool input server-side through the same code
path the desktop uses. A plain allow carries no `answers` and echoes the original input
unchanged. `permission_request.input` is display-only. `message?` on a deny is free
text, size-limited, control-character-filtered, and never reaches tool input. Since 1.13
`typed_answers?` carries the user's own answer per question (see Typed answers); it is
only ever that question's answer text in the rebuilt input, never a tool-input document.

## Caps and limits (frozen)

| What | Cap |
|---|---|
| Frame | `remote.maxFrameBytes`, default 256 KiB |
| Prompt | `remote.maxPromptBytes`, default 128 KiB |
| Command rate | `remote.commandRatePerSecond`, default 10 |
| Snapshot active tail | 100 messages / 512 KiB |
| `request_messages` page | limit clamp 1–200 / 512 KiB |
| Single message | 128 KiB, then `truncated` + `full_bytes` |
| Hunk side | 64 KiB, then hunk `truncated` |
| Proposal | 512 KiB, then affected hunks `truncated` |
| Highlighted block | 256 KiB, then block `truncated`, no spans |

A truncated hunk is still fully reviewable: the client sends
`{ proposal_id, hunk_index, action }` and the server assembles the file from its own
copy. The client never sends file content.

## Slash command policy

The server owns the allow-list; the client builds its entire command surface from
`hello.allowed_slash_commands` and confirm-gates `hello.confirm_required`. Initial
allow-list:

```
/model /thinking /effort /compact /context /inject /no-inject /reset /clear
/rename /namespace /ns /autoapprove /yolo /workspace /ws /lite /minimal /help /skills
```

Initial confirm-required: `/autoapprove /yolo /reset /clear`. Denied remotely (returned
as `slash_not_allowed`, never forwarded to the agent): `/attach`, `/detach`,
memory write/delete/restore/reembed/sleeptime commands, and any command not explicitly
allow-listed. Matching preserves the desktop parser's token boundary — `/modelx` does
not match `/model`.

## QR pairing payload

```json
{ "kind": "gaviero-remote",
  "url": "wss://0b7d245998c0e8c3-desk.gaviero.example.com/v1/ws",
  "token": "SECRET", "workspace": "display-name", "protocol_major": 1,
  "workspace_id": "0b7d245998c0e8c3", "machine": "desk.gaviero.example.com",
  "directory_url": "https://0b7d245998c0e8c3-desk.gaviero.example.com/v1/instances",
  "tls_ca": "MIIBhDCCASqgAwIBAgIU…",
  "relay_host": "gaviero.example.com", "relay_secret": "RELAY-SECRET" }
```

`workspace_id`, `machine` and `directory_url` are optional (1.1) and omitted when unknown;
1.0 apps ignore them. The desktop always sends `tls_ca`, `relay_host` and `relay_secret`.
`tls_ca` is the machine CA certificate as base64 DER (the PEM body without armor or line
breaks); it is never a private key, and a malformed value should fail pairing rather than be
ignored. `relay_host` is where the client dials (port 443); `relay_secret` authenticates the
client's `/v1/phone/stream` alert subscription at the relay.
`token` is the machine token unless the workspace opted out (`remote.tokenScope`). The QR is
the only intentional display of the token.

**gaviero-relay** (`remote.relay.host` set) adds `"relay_host": "gaviero.example.com"` and
`"relay_secret": "…"`, and the `url` becomes `wss://<workspace-id>-<machine>.<relay host>/v1/ws`
with no port. The client:
- dials `relay_host` on 443 (or `host:port`) for every connection to that machine;
- starts TLS with SNI = the URL host, which is the route and is never resolved, against the
  pinned `tls_ca`;
- uses `relay_secret` only for the relay's notification stream
  ([`crates/gaviero-relay/PROTOCOL.md`](../gaviero-relay/PROTOCOL.md); types in
  `relay_proto`).

A relay pairing without `tls_ca` or `relay_secret` must be refused.

## Shell sessions (`shell_sessions` capability)

Servers advertising `hello.capabilities: ["shell_sessions", ...]` support two
additional client frames on the existing authenticated WebSocket:

* `request_terminals`: `{ "terminal_id": 2 }`. The ID is optional. The completed
  `command_result.result` contains `terminals: [{id, title, cwd, spawned}]`,
  `selected_id` (nullable), `screen: {text, rows, cols}` (nullable), and
  `roots: [{label, path}]` — the workspace folders with the explorer's labels
  and absolute paths, for display only (a client may show cwds and prompt paths
  relative to them; older servers omit it). Tabs are
  ordered as on the desktop. An absent or removed selection falls back to the
  first existing tab. This request never creates a tab or changes desktop focus,
  but it starts the selected tab's shell when that tab is still lazy (restored
  from the last session and never focused on the desktop), so the client mirrors
  a live prompt and its first input reaches a running shell. A shell that fails
  to start returns `command_error` (`internal_error`).
  Since 1.7, servers advertising `shell_history` accept an optional
  `"history": N` (clamped to 1–500): the result then also carries
  `history: [string]`, the selected tab's most recent distinct commands from
  its own shell-history file, oldest first — the list ↑ walks at the desktop
  prompt, so it includes commands typed on the desktop and sent remotely.
  Multi-line commands are joined with `
`. Empty when there is no tab or
  the shell's history is unknown (fish, unsupported shells).
* `terminal_input`: `{ "terminal_id": 2, "text": "echo hello\r" }`. Writes
  1–4096 UTF-8 bytes to that PTY, spawning an existing lazy tab if necessary.
  Missing tabs, invalid size, and spawn/write failures return `command_error`.
  Completion means the input was written, not that the shell command finished.

The Flutter chat toolbar opens **Shell sessions**. Tabs select independently of
the desktop. The screen is read-only output; every command is composed in the
input box. ↑/↓ recall the tab's shell history into the box (from `history`, or
from commands sent in this session on servers without `shell_history`), where it
is edited before Enter sends it with `
`. Text already in the box when ↑ starts a
recall filters it on the client: only commands containing that text (ignoring
case) are walked, and ↓ past the newest match restores the typed text; a
filtered recall asks for `history: 500` instead of 200. Ctrl+C and Esc are the
only keys sent
straight to the PTY.
The screen polls at 750 ms while visible in the foreground, with at most one
request outstanding. It shows the current terminal viewport as plain text
(up to 16,384 Unicode characters), without ANSI styling or scrollback history;
desktop terminal dimensions remain authoritative. This is access to Gaviero's
terminal tabs, not unrelated shells elsewhere on the computer.

Input uses the existing instance validation, authentication, command-ID dedupe,
and rate limits. The client clears shell state and disables input on disconnect;
it never replays input automatically. Older servers receive no shell requests.

## File completions (`file_completions` capability)

Servers advertising `hello.capabilities: ["file_completions", ...]` answer
`request_file_completions`: `{ "query": "src/ma", "limit": 10 }`. `query` is the
text after `@` (without the `@`, at most 1024 bytes, else `invalid_payload`);
`limit` is clamped to 1–50 and defaults to 10. The completed
`command_result.result` is `{ query, files: [string] }` — `query` echoed so the
client can drop stale replies.

`files` come from the same list and matcher as the desktop `@` popup: a
case-insensitive substring match over workspace-relative paths (`/`-separated,
prefixed with the folder label in multi-root workspaces), honoring
`files.exclude`, in listing order. An empty query returns the first `limit`
files. Only files under the workspace roots are offered; directories are not.

Completion is read-only and reveals names, never contents. File contents reach
the agent only through `send_prompt`, which resolves `@path` references exactly
as a desktop prompt does. The Flutter composer opens suggestions when the caret
sits in an `@` token that starts the text or follows whitespace, debounces
typing, keeps one request in flight, and on tap replaces the token with
`@<path> `. Older servers receive no completion requests.

## Skill completions (`skill_completions` capability, 1.8)

Servers advertising `skill_completions` answer `request_skill_completions`:
`{ "query": "rev", "limit": 10 }`. `query` is the skill-name prefix after `$`
(without the `$`, at most 1024 bytes, else `invalid_payload`); `limit` is
clamped to 1–50 and defaults to 10. The completed `command_result.result` is
`{ query, skills: [{ insert, name, description, argument_hint? }] }` — `query`
echoed so the client can drop stale replies.

`skills` come from the same catalog, matcher and ranking as the desktop `$`
popup: a case-sensitive name-prefix match, the desktop's focused folder's repo
skills first. `insert` is exactly what the desktop inserts — `$name`,
`$label/name` when two scopes define the same name, plus `()` when the skill
takes arguments. An empty query lists every skill up to `limit`.

Completion is read-only and reveals names and descriptions, never skill
bodies. A skill reaches the agent only through `send_prompt`, which resolves
`$skill` invocations exactly as a desktop prompt does. The Flutter composer
uses the desktop trigger — a `$` that starts the text or follows whitespace
and is not escaped, with at least two characters typed and no space between it
and the caret — and on tap replaces the token with `insert` plus a space.
Older servers receive no skill completion requests.

## Swarm activity (`swarm_activity` capability, 1.10)

Servers advertising `swarm_activity` answer `request_swarm` with what the desktop SWARM panel
(`Alt+w`) shows for its run: the header, one row per agent, and one agent's output. The desktop
runs one script at a time, so there is at most one run; after it ends it stays readable until the
next one starts. The view is read-only — there is no start, stop or undo command.

`request_swarm`: `{ "agent_id": "scout", "output_token": "3:17" }`, both optional. `agent_id`
picks whose output to return; absent, or not in the run, ⇒ the agent selected on the desktop
(which follows the agent that started last until the user picks one). The phone's choice never
moves the desktop selection. `output_token` is the `output.token` of the previous reply.

The completed `command_result.result`:

```json
{ "run": { "run_id": 3, "script": "deep_explore", "phase": "running", "running": true,
           "tier_current": 1, "tier_total": 3, "cost_usd": 0.042, "message": "",
           "counts": { "running": 1, "queued": 1, "done": 0, "failed": 0 },
           "agents": [ { "id": "scout", "status": "running", "error": null,
                         "detail": "[Read src/main.rs]", "tier": "cheap",
                         "backend": "claude:haiku", "elapsed_ms": 12000,
                         "branch": null, "modified_files": [] } ] },
  "selected_id": "scout",
  "output": { "agent_id": "scout", "token": "3:17", "unchanged": false,
              "lines": [ { "kind": "status", "text": "Running: reading" },
                         { "kind": "text", "text": "Looking at the entry point…" },
                         { "kind": "tool_call", "text": "[Read src/main.rs]" } ],
              "truncated": false } }
```

No run since the desktop started ⇒ `{ "run": null, "selected_id": null, "output": null }`.

- `phase` is the desktop's display string (`starting`, a pipeline phase, `completed`,
  `completed with failures`, `failed`, `stopped`, `reverted`). `message` is the run-wide note the
  desktop shows under the header (preparation notes, the failure, gate results); may be empty.
- `status ∈ queued | running | completed | failed`; `error` is the reason when `failed`
  (`not run`, `stopped`, … for agents a run never finished). `tier ∈ cheap | expensive | null`;
  `backend` is the `provider:model` it was dispatched to, once known. `elapsed_ms` is the run time
  at reply time (frozen once the agent finished; null before it started) — clients may tick it
  locally for running agents between polls. `branch` and `modified_files` come from the agent's
  manifest when the run completes.
- `output.lines` are the agent's activity, oldest first: `text` (streamed answer, ANSI stripped;
  may contain newlines), `tool_call`, `status` (state changes), `file_change` (`[wrote path +a -d]`).
  At most the newest 64 KiB; `truncated: true` when older output was left out (the desktop itself
  keeps 500 lines / 256 KiB per agent).
- `output.token` changes whenever that agent's output changes (and with every new run). When the
  request's `output_token` equals it, `output` is `{ agent_id, token, unchanged: true }` with no
  `lines` — keep what you have. The header and agents are always sent in full.

The Flutter client polls it about once a second while its Swarm section is on screen. Older
servers receive no swarm requests.

## CLI runs (`cli_runs` capability, 1.11)

`gaviero-cli` runs a script through the same pipeline as the desktop SWARM panel, but has no
listener of its own. Each run publishes a record on its machine (`~/.gaviero/remote/cli-runs/`,
written at most once a second and at least every 30 s while it runs); every instance listener of
that machine serves those records over HTTPS, like `GET /v1/instances` — so the list works from the
instance picker without a WebSocket, and a CLI run is visible while at least one instance with
remote runs on the machine. Read-only: no start, stop or continue.

Both resources need `Authorization: Bearer` (`401` otherwise), answer `Cache-Control: no-store`,
and share the listener's 10 requests/s budget with `GET /v1/instances` (`429` above it). A server
without `cli_runs` answers `404`.

`GET /v1/cli-runs` — every kept record (the CLI keeps the newest 20), running ones first, then
newest first:

```json
{ "host": "desk.gaviero.example.com", "generated_at": "2026-11-17T10:00:05Z",
  "runs": [ { "id": "20261117-095800-123-4242", "script": "deep_explore", "folder": "gaviero",
              "state": "running", "phase": "running", "running": true,
              "started_at": "2026-11-17T09:58:00Z", "updated_at": "2026-11-17T10:00:04Z",
              "cost_usd": 0.042, "counts": { "running": 1, "queued": 2, "done": 0, "failed": 0 },
              "agents": 3 } ] }
```

- `state ∈ running | completed | completed_with_failures | failed | interrupted`. `interrupted` is a
  record still marked running whose last write is older than 90 s: the CLI process went away.
  `phase` is the pipeline's display string while running, `interrupted` when interrupted.
- `folder` is the name of the folder the run ran in — never a path. `script` is the script's file
  name without extension (`task` / `work units` for those modes), plus ` · <workflow>` when one was
  chosen.

`GET /v1/cli-runs/<id>?agent_id=<agent>&output_token=<token>` (both query parameters optional) —
one run, in exactly the `request_swarm` result shape (§Swarm activity), with four more `run` keys:
`id`, `folder`, `state`, `started_at`. `run.run_id` is a number (the start time in Unix ms) and
`output.token` is `<run_id>:<revision>`, with the same `unchanged` rule. Without `agent_id` the
output follows the agent that started last (unless the one followed is still running). In an
`interrupted` run, agents that never finished read `status: failed`, `error: "interrupted"`.
Unknown `<id>` ⇒ `404`.

The Flutter client lists CLI runs in a tab of its instance picker (polling the list about every
3 s while shown) and opens one in a screen like the Swarm section, polling the run about once a
second. Older servers answer `404`; the client says the computer needs a newer Gaviero.

## File browser (`file_browser` capability)

Servers advertising `hello.capabilities: ["file_browser", ...]` implement the read-only workspace
browser used by the phone's Explorer screen. There is **no** write, create, rename, delete, or save
command — view-only is enforced by the absence of commands.

**Roots.** `list_directory` with an absent or empty `path` returns the same labelled roots the desktop
explorer and `@` completion use, each `{ name, path, is_dir: true }` where `path` is the label. Every
path in a listing is the label plus `/` plus the relative path (one namespace for single- and
multi-root workspaces; the client never joins paths itself).

One exception: following a relative Markdown link (`../README.md`, `/docs/x.md`) needs the
document's own path, so the client resolves it — against the open file's folder, `..` never
climbing above that file's root label. Chat links have no document, so they are read from the
workspace root: a first segment naming a root label picks it, otherwise the first root. The result
is an ordinary `read_file` path and passes the same server-side path rules below; a wrong join can
only fail, never reach outside the workspace.

`list_directory` result:

```json
{ "path": "gaviero/src", "roots": [],
  "entries": [ { "name": "main.rs", "path": "gaviero/src/main.rs", "is_dir": false, "size": 1024 },
               { "name": "app", "path": "gaviero/src/app", "is_dir": true } ],
  "truncated": false }
```

For an absent/empty `path` the result is
`{ "path": "", "roots": [ { "name": "gaviero", "path": "gaviero", "is_dir": true } ],
"entries": [], "truncated": false }`.
`entries` is sorted directories-first, then case-insensitively by name. `.git` is not listed.
More than 1000 entries ⇒ the first 1000 and `truncated: true`.

`read_file` result:

```json
{ "path": "gaviero/src/main.rs", "viewable": true, "language": "rust",
  "bytes": 1500, "truncated": false, "content": "fn main() {}\n",
  "classes": ["keyword", "function"],
  "spans": [[0, 2, 0], [3, 7, 1]], "spans_truncated": false }
```

Unviewable: `{ "path": "logo.png", "viewable": false, "reason": "binary", "bytes": 4096 }`,
`reason ∈ binary | not_utf8 | not_a_file`.

- Content is capped at 48 KiB (head, cut at a UTF-8 boundary); `truncated: true` means spans are
  empty. `bytes` is always the full on-disk size.
- `spans` offsets are UTF-8 byte offsets into the returned `content`, exclusive end, sorted and
  non-overlapping; `classes` is the string table, `spans[i][2]` indexes it. At most 4000 spans;
  `spans_truncated` is true when the cap dropped the tail.
- A file is binary when a NUL byte appears in its first 8192 bytes, or more than 5% of those bytes
  are C0 control characters other than `\t`, `\n`, `\r`.
- The browser is read-only: there is no write, create, rename, delete, or save command.
- Path rules: only `<root-label>/<rel>` strings inside a workspace root are accepted; `..`,
  absolute paths, and symlinks resolving outside the root are `invalid_payload`.

## Turn grants (`permission_turn_grant` capability, 1.4)

Servers advertising `permission_turn_grant` let one answer allow a whole MCP server for the rest
of the current prompt.

- `permission_request.mcp_server` names the server (`flutter` for `mcp__flutter__hot_reload`). It
  is present **only** when the request can be granted this way: an `mcp__<server>__<tool>` call
  that is not an `AskUserQuestion` and not a shell/`acp` prompt. Clients show the option only
  when the field is present.
- `permission_decision { allow: true, grant: "mcp_server_turn" }` allows this request and, until
  the conversation's next prompt is dispatched (from either side), answers every later request
  for `mcp__<server>__*` on that conversation without parking it — no `permission_request`
  frame is sent for those.
- `grant` with `allow: false`, or on a request without `mcp_server`, is `invalid_payload` and
  leaves the request parked. `permission_closed.outcome` is `allowed` as for a plain allow.
- The grant never changes what executes: tool inputs are echoed unchanged, as for a plain allow.

## Permission grants (`permission_grants` capability, 1.6)

Servers advertising `permission_grants` accept every standing answer the desktop permission
overlay offers, and say which ones apply to each request.

- `permission_request.grants` lists the grants this request accepts, in the desktop's display
  order; absent means none. Clients with this capability offer **exactly** these, beside plain
  allow and deny, and never derive them from `tool_name` or `mcp_server`. Never present on an
  `ask` request.

  | grant | desktop key | allows without asking, on this conversation |
  |---|---|---|
  | `tool_session` | `a` | this `tool_name`, for the rest of the session |
  | `mcp_server_session` | `A` | every `mcp__<server>__*` tool, for the rest of the session |
  | `mcp_server_turn` | — (1.4) | every `mcp__<server>__*` tool, until the next prompt |
  | `turn_all` | `p` | every later request — shell (`Bash`) and `acp` prompts included — until the next prompt |

- Session grants are never offered on `Bash` or `acp` (a blanket yes); `turn_all` is never
  offered on an egress `Network` ask (network policy belongs to settings), and a `turn_all`
  grant still lets questions and `Network` asks through to the user. "Until the next prompt"
  ends when the conversation's next prompt is dispatched from either side; desktop
  `/permissions clear` revokes every grant.
- A `grant` the request does not list, or any `grant` with `allow: false`, is `invalid_payload`
  and leaves the request parked. `permission_closed.outcome` is `allowed` as for a plain allow;
  requests answered by a grant produce no `permission_request` frame.
- A grant never changes what executes: tool inputs are echoed unchanged.

Compatibility: a 1.4/1.5 client ignores `grants` and keeps offering `mcp_server_turn` from
`mcp_server`, which 1.6 servers still send.

## Typed answers (`typed_answers` capability, 1.13)

Servers advertising `typed_answers` accept the user's own answer to any `AskUserQuestion`,
as the desktop question overlay does with its "type your own answer" row after the options.

- Clients with this capability offer, after each question's options, a field for the user's
  own answer. On a single-choice question it replaces the options (choosing an option
  clears it, and the other way round); on a multi-choice question it joins the chosen
  options.
- `permission_decision.typed_answers` is a list with one string per question, beside
  `answers`; an empty or blank string means no typed answer for that question. A question is
  answered by its option indices plus a non-blank typed answer: exactly one of them on a
  single-choice question, at least one on a multi-choice question.
- The server filters control characters (line breaks and tabs become spaces), keeps at most
  2,000 characters, trims the text, and writes it as that question's answer after any chosen
  labels (`"unit, property tests"`) — the same value the desktop's typed row produces.
- `typed_answers` without `answers` is `invalid_payload`; so is, on an allow, a length other
  than the number of questions or a request without `ask`. Both leave the request parked. A
  deny ignores `answers` and `typed_answers`.

Compatibility: a client before 1.13 never sends the field. A 1.13 client talking to an older
server sees no `typed_answers` capability and offers the options only.

## Turn review folders (1.5)

A multi-folder workspace can change the same relative `path` in two folders, so 1.5 names each
file's workspace folder. There is no capability: the field's presence is the signal.

- `TurnReviewFile.folder` (optional) — the folder's display label, unique within the review (two
  folders sharing a name are labelled by their full paths). 1.5 servers always send it, even
  for a single-folder workspace. Clients list files grouped under a header per `folder`, in
  order of first appearance; files without one (older servers) are listed flat.
- `turn_review_action.folder` (optional, with `path`) — the file's `TurnReviewFile.folder`.
  `(folder, path)` names one file; a client sends `folder` exactly when the file carried one.
  Without it the server takes the first file with `path`; a `folder` matching no file is
  `invalid_payload`.

Compatibility: a 1.2–1.4 client ignores `folder` and acts on the first file with `path`. A 1.5
client talking to an older server never receives `folder`, so it never sends one.

## Fixtures

One example per frame type under `fixtures/client/` (19) and `fixtures/server/` (23),
named `<type>.json`, each a complete envelope, plus `fixtures/http/instances.json` for the
1.1 directory body. `fixtures/server/hello.json` shows the 1.1 shape (`machine`, capabilities);
the test suite also asserts the 1.0 shape (no `machine`) still decodes. `fixtures/server/message_complete.json`
deliberately contains non-ASCII content (accent + emoji) with hand-verified UTF-8 byte
offsets — the A1 test suite asserts those offsets land on UTF-8 boundaries and match the
declared fence positions. Regenerate the schema with the ignored update test documented
in the crate README; a normal `cargo test` never rewrites the working tree.
