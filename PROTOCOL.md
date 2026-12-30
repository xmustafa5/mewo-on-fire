# Mewo on Fire protocol (v1)

Two parts:
- `pc/` — Rust binary `mewo` (daemon + CLI + Claude Code hook) for Linux and macOS.
- `mobile/` — Flutter app (Android, iOS) that pairs with one or more PCs and shows notifications.

All traffic is LAN only. The phone connects to the PC.

## PC files

| Path | Content |
|---|---|
| `~/.config/mewo-on-fire/config.json` | `{"pc_id": "<16 hex>", "name": "<hostname>", "port": 47821}` |
| `~/.config/mewo-on-fire/cert.der`, `key.der` | self-signed cert + PKCS#8 key (DER), generated on first run |
| `~/.config/mewo-on-fire/devices.json` | `[{"id": "<8 hex>", "name": "Pixel 8", "token": "<64 hex>", "created": <ms>}]` (mode 600) |
| `~/.local/state/mewo-on-fire/events.json` | `{"next_id": N, "events": [Event, ...]}` — last 500 events |
| `~/.local/state/mewo-on-fire/outbox.json` | the messages to send (v4.3; mode 600) |
| `$XDG_RUNTIME_DIR/mewo-on-fire.sock` | local control socket on Linux (fallback `/tmp/mewo-on-fire-$USER.sock`) |
| `~/.local/state/mewo-on-fire/mewo-on-fire.sock` | local control socket on macOS (fallback `/tmp/mewo-on-fire-$USER.sock` if the path is longer than 103 bytes). It does not depend on the environment: the daemon (launchd), the CLI (terminal) and the hooks (terminal or the Claude desktop app) run with different ones. |

`name` defaults to the hostname; on macOS to the computer name (`scutil --get ComputerName`).

Fingerprint `fp` = lowercase hex SHA-256 of the cert DER bytes.

## Event

```json
{"id": 42, "ts": 1790000000000, "kind": "stop", "project": "business-os",
 "cwd": "/home/mus/Documents/project/business-os", "session": "44155e15",
 "message": "Fixed the payroll rounding bug and…", "detail": ""}
```

- `kind`: `stop` (Claude finished a reply) · `needs_input` (Notification hook) · `session_end` (SessionEnd hook)
- `project` = basename of `cwd`; `session` = first 8 chars of `session_id`
- `message`: first 200 chars (whitespace collapsed) of `last_assistant_message` (Stop) or `message` (Notification); empty for session_end
- `detail`: `notification_type` for needs_input, `reason` for session_end, empty for stop
- `id` is assigned by the daemon (monotonic, starts at 1); `ts` = unix ms

## Claude Code hook → daemon

`~/.claude/settings.json` gets (appended to existing arrays, never replacing them):

```json
"Stop":         [{"hooks": [{"type": "command", "command": "<bin> hook", "async": true}]}],
"Notification": [{"matcher": "permission_prompt|idle_prompt|agent_needs_input|elicitation_dialog",
                  "hooks": [{"type": "command", "command": "<bin> hook", "async": true}]}],
"SessionEnd":   [{"hooks": [{"type": "command", "command": "<bin> hook", "async": true}]}]
```

Hook stdin fields used: `hook_event_name`, `session_id`, `cwd`, `last_assistant_message`, `message`, `notification_type`, `reason`.
`mewo hook` always exits 0 and never blocks > 1 s (daemon down = silently drop).

## Local control socket (Unix, newline-delimited JSON, one request per connection)

| Request | Response |
|---|---|
| `{"cmd":"emit","event":{...Event without id/ts...}}` | `{"ok":true}` |
| `{"cmd":"pair"}` | `{"ok":true,"qr":"<QR payload string>","code":"<code>","expires_in":300}` |
| `{"cmd":"devices"}` | `{"ok":true,"devices":[{"id","name","created"}]}` |
| `{"cmd":"revoke","id":"<device id>"}` | `{"ok":true}` / `{"ok":false,"error":"not_found"}` |
| `{"cmd":"status"}` | `{"ok":true,"pc_id","name","port","fp","hosts":[...],"devices":N,"last_id":N,"connected":N}` |

## QR payload (JSON string)

```json
{"v":1,"id":"<pc_id>","name":"<hostname>","hosts":["192.168.68.133"],"port":47821,"fp":"<sha256 hex>","code":"<pairing code>"}
```

- `hosts`: IPv4 of up, non-loopback interfaces, excluding names starting with `docker`, `br-`, `veth`, `virbr`, `lxc`, `tun`, `tailscale`, `wg`. On macOS also `utun`, `awdl`, `llw`, `anpi`, `vmnet`; addresses of `bridge*` interfaces (VM networks, Internet Sharing) are listed last.
- `code`: 16 random hex chars, single use, valid 5 minutes.

## Phone ↔ PC transport

`wss://<host>:<port>/` — TLS with the self-signed cert. The phone accepts the cert **only** if SHA-256(cert DER) == `fp` (pinning). All frames are JSON text. First frame is sent by the phone:

**Pairing** (one-shot connection):
```
→ {"type":"pair","code":"<code>","device_name":"Pixel 8"}
← {"type":"paired","device_id":"<8 hex>","token":"<64 hex>","pc_id":"...","name":"...","last_id":N}
← {"type":"error","error":"invalid_code"}          (then close)
```

**Subscribe** (long-lived connection):
```
→ {"type":"auth","token":"<token>","since":<last event id the phone has, 0 if none>}
← {"type":"hello","pc_id":"...","name":"...","last_id":N}
← {"type":"event","event":{Event}}     (replay of stored events with id > since, then live)
← {"type":"error","error":"unauthorized"}          (then close)
```

- If the phone's `since` > `last_id` in `hello` (PC state was reset), the phone sets `since = last_id` locally and ignores nothing further.
- Phone ignores events with `id <= since` (dedupe) and only shows a system notification for replayed events whose `ts` is < 30 min old; older ones go to history silently.
- Server sends a WebSocket ping every 30 s; the phone sets `pingInterval = 25 s`. Server drops a client when a send fails.
- Revoked device → next auth gets `unauthorized`; the phone shows the PC as "unpaired".

## Discovery

The daemon advertises mDNS `_ccnotify._tcp.local.` on `port`, instance name = hostname, TXT `id=<pc_id>`.
Phone: tries the stored `hosts` in order; if all fail 3 times in a row, it browses `_ccnotify._tcp` for ~5 s, and on a service whose TXT `id` matches, replaces the stored hosts with the resolved address.

## Reconnect

Exponential backoff 1 s → 60 s with ±20 % jitter, reset on successful `hello`. Reconnect immediately on network change / app resume.

---

# v1.1 — answering prompts from the phone

Claude Code runs a `PermissionRequest` hook right before it shows a permission prompt, an
`AskUserQuestion` question, or an `ExitPlanMode` plan approval (verified: it fires for all three).
In VS Code / Desktop sessions the on-screen prompt and the hook race — whichever answers first
wins. If the PC answers first, Claude Code does **not** kill the hook: it keeps running (stdout open)
until its timeout. So `mewo ask` watches the transcript itself, and the daemon has a safety net.

## Hook

Added by `mewo install` (not async, long timeout):

```json
"PermissionRequest": [{"matcher": "*", "hooks": [{"type": "command", "command": "<bin> ask", "timeout": 86400}]}]
```

`mewo ask`:
1. Reads the hook JSON (`tool_name`, `tool_input`, `permission_suggestions`, `session_id`, `cwd`, `transcript_path`, `agent_id` — set when the prompt comes from a subagent).
2. Starts the transcript watcher (below), sends `{"cmd":"ask","request":{Request without id/ts},"agent_id":"<agent_id or empty>"}` on the control socket and **blocks** reading the reply line (no read timeout). `agent_id` is private (never forwarded to phones).
3. Reply `{"ok":false,"error":"no_devices"}` (sent immediately when no phone is connected and the ask has no `wait: true`, see v3.4 and v3.6), `cancelled`, `timeout`, or any error / daemon down → print nothing, exit 0 (normal prompt flow). Since v4.2 a console on screen also keeps the request (see v4.2).
4. Reply `{"ok":true,"answer":{Answer}}` → print the hook output below, exit 0.
5. Answered on the PC → the watcher exits the process (code 0, no output); the socket closes, the daemon notices EOF and resolves the request (`by: "pc"`).

### Transcript watcher (thread in `mewo ask`)

- Subagent prompt (`agent_id` set): watch `agent_transcript_path` if the input has one different from `transcript_path`, else `agent-<agent_id>.jsonl` found under `<transcript_path without .jsonl>/subagents` (a workflow's agents are in `workflows/<run>/` below it; all its lines count, sidechain or not; the file may appear after the hook starts, so it is looked for every second, and a text line does not count as "moved on" until the target is known, since the file starts with the subagent's task). No watcher if the input names `transcript_path` itself.
- Start: read the last 2 MB of `transcript_path` (drop the first partial line). Target = the most recent main-chain (`isSidechain` not true) `assistant` `tool_use` block with `name == tool_name` and no `tool_result` in the tail, preferring one whose `input` equals `tool_input`. Remember the file length as the offset.
- Every 1 s read only the appended bytes (a partial last line is carried over; file shrank → offset 0). Exit 0 silently when a main-chain line shows:
  - a `user` `tool_result` with the target's `tool_use_id` (answered on the PC);
  - a new non-meta `user` text prompt (session moved on; `<task-notification>` texts don't count);
- No target at start → the target is adopted from the appended `assistant` lines (same rule): Claude Code can start the hook before it flushes the `tool_use` line (seen: same millisecond). New `assistant` lines never end the watch by themselves.
- The `tool_result` is written right when the PC answers — for an approved long-running command only when it finishes (accepted; the safety net covers the end of the turn).
- Race: an atomic flag is set once by whoever ends the process — the main thread right before it prints a phone answer (or exits), or the watcher; the other one then neither exits nor prints.

### Safety net (daemon)

`emit` of kind `stop` or `session_end`, or `session_state` `working` (UserPromptSubmit) for session S → every pending request with `session` == S and no `agent_id` is resolved: its `ask` gets `{"ok":false,"error":"cancelled"}` (exits 0 silently) and phones get `resolved` with `by: "pc"`.

## Request (daemon → phone)

```json
{"id": "<8 hex>", "ts": 1790000000000, "kind": "permission", "project": "business-os",
 "session": "44155e15", "tool": "Bash", "title": "Run a command",
 "summary": "npm test", "detail": "npm test\n\nRun test suite", "can_allow_always": true,
 "questions": []}
```

- `kind`: `question` if `tool_name == "AskUserQuestion"`, `plan` if `ExitPlanMode`, else `permission`.
- `title` / `summary` (≤ 200 chars) / `detail` (≤ 4000 chars) by tool:
  - `Bash`: "Run a command" / `command` / `command` + "\n\n" + `description`
  - `Edit`, `Write`, `MultiEdit`, `NotebookEdit`: "Edit a file" / `file_path` / `file_path` + (`old_string` → `new_string`, or first 1500 chars of `content`)
  - `WebFetch`: "Fetch a URL" / `url`; `WebSearch`: "Search the web" / `query`
  - `ExitPlanMode`: "Approve the plan" / first line of `plan` / `plan`
  - `AskUserQuestion`: "Claude has a question" / first `question` / all question texts
  - anything else (incl. `mcp__*`): "Use <tool>" / compact JSON of `tool_input`
- `can_allow_always`: `permission_suggestions` is a non-empty array (permission kind only).
- `questions`: `tool_input.questions` as-is (`question`, `header`, `options[{label, description}]`, `multiSelect`) for kind `question`, else `[]`.
- The original `tool_input` and `permission_suggestions` stay in the hook process (never sent to the daemon's phones); the hook builds its own output from them.

## Answer (phone → daemon → hook)

| kind | Answer | Hook stdout |
|---|---|---|
| permission | `{"action":"allow"}` | `{"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{"behavior":"allow"}}}` |
| permission | `{"action":"allow_always"}` | same + `"updatedPermissions": <permission_suggestions>` |
| permission | `{"action":"deny","message":"..."}` | `decision: {"behavior":"deny","message": message or "Denied from phone (Mewo on Fire)"}` |
| question | `{"answers":{"<question text>":"<label>"}}` | `decision: {"behavior":"allow","updatedInput": {...tool_input, "answers": answers}}` |
| plan | `{"action":"approve"}` | `decision: {"behavior":"allow","updatedInput": tool_input}` |
| plan | `{"action":"reject","message":"..."}` | `decision: {"behavior":"deny","message": message or "Plan rejected from phone (Mewo on Fire)"}` |

Multi-select answers join labels with ", ". A typed custom answer is sent as the value text.

## Wire frames (after a successful `auth`, in addition to v1)

```
← {"type":"request","request":{Request}}     — sent live, and on (re)connect for every still-pending request
← {"type":"resolved","request_id":"<id>","by":"phone|pc|timeout"}   — answered elsewhere / cancelled
→ {"type":"answer","request_id":"<id>","answer":{Answer}}
```

- The first valid answer wins; the daemon then sends `resolved` (by `phone`) to all phones. An answer for an unknown/finished request gets a `resolved` reply to that phone only.
- When the hook connection closes before an answer, or the safety net fires: `resolved` with `by: "pc"`.
- Pending requests older than 24 h are dropped (`by: "timeout"`).
- Duplicate suppression: while a request is pending for session S, an `emit` of kind `needs_input` with the same `session` and `detail` `permission_prompt` or `elicitation_dialog` is dropped (not stored, not sent).

## Control socket additions

| Request | Response |
|---|---|
| `{"cmd":"ask","request":{...},"agent_id":"..."}` | blocks → `{"ok":true,"answer":{...}}` / `{"ok":false,"error":"no_devices\|cancelled\|timeout"}` |
| `{"cmd":"status"}` | adds `"pending": N` |

## Phone behaviour

- Notification channel `requests` (max importance, heads-up), one notification per request, id derived from pc_id + request id, `ongoing` until resolved.
- Action buttons (no UI opened, handled in the background):
  - permission: **Allow**, **Deny**, and **Always** if `can_allow_always`
  - question with exactly 1 question, `multiSelect` false and ≤ 3 options: one button per option label
  - plan: **Approve**, **Reject**
- Tapping the notification body opens the app on the answer screen for that request (full detail, option list with multi-select, "Other…" free text, deny/reject with an optional message).
- The app shows pending requests at the top of the PCs tab ("Waiting for you").
- On `resolved`: cancel the notification and drop the request from the pending list.
- iOS: the buttons of a notification come from its category (a fixed set registered at start): `ccn_permission` (Allow, Deny), `ccn_permission_always` (Allow, Always allow, Deny), `ccn_plan` (Approve, Reject). Allow / Always allow / Approve need the phone unlocked. A question has no buttons: its option labels differ per request, so it is answered in the app. Notifications cannot be `ongoing`; they stay in Notification Center until resolved.

---

# v1.2 — session chat on the phone, continue from the phone

## New hooks (added by `mewo install`)

```json
"Stop":             [..., {"hooks": [{"type": "command", "command": "<bin> listen", "async": true, "asyncRewake": true, "timeout": 86400}]}],
"UserPromptSubmit": [{"hooks": [{"type": "command", "command": "<bin> hook", "async": true}]}]
```

`asyncRewake`: the hook runs in the background; when it exits with code 2, Claude Code wakes the
session immediately (even if idle) and shows the hook's stderr to Claude as a system reminder.

## `mewo hook` changes

`emit` now also sends private fields (never forwarded to phones): `session_id` (full), `transcript_path`,
`effort` (`effort.level` from the hook input, may be empty). `UserPromptSubmit` → `{"cmd":"session_state","session_id","cwd","transcript_path","effort","state":"working"}` (no event, no notification).

Events sent to phones gain one field: `"session_id": "<full session id>"` (used to open the chat).

## `mewo listen` (Stop hook, asyncRewake)

1. Read stdin (`session_id`, `cwd`, `transcript_path`).
2. Send `{"cmd":"listen","session_id","cwd","transcript_path"}` on the control socket; block with no read timeout.
3. Reply `{"ok":true,"text":"..."}` → write to **stderr**:
   `The user sent this message from their phone (via Mewo on Fire). Treat it exactly as if they had typed it in this session:\n\n<text>`
   and exit **2** (wakes Claude).
4. Any other reply (`superseded`, `cancelled`, error, daemon down) → exit 0 silently.

Daemon side:
- If messages are queued for the session → reply immediately with them joined by `"\n\n"` and clear the queue.
- Else register as the session's listener, replacing any previous listener (which gets `{"ok":false,"error":"superseded"}`).
- `UserPromptSubmit` or `SessionEnd` for the session → current listener gets `{"ok":false,"error":"cancelled"}`.
- EOF on the listener socket → unregister.

## Session registry (daemon)

Kept in memory and persisted to `~/.local/state/mewo-on-fire/sessions.json` (last 50 by activity; ended sessions older than 7 days dropped).

```json
{"id": "<full session_id>", "short": "44155e15", "project": "business-os", "cwd": "...",
 "title": "Fix payroll rounding", "state": "working", "listening": false, "read_only": false,
 "effort": "xhigh", "last_ts": 1790000000000, "last_text": "first 200 chars of Claude's last reply", "queued": 0}
```

- `state`: `working` (UserPromptSubmit, or a phone message was delivered) · `idle` (Stop) · `waiting` (needs_input event or a pending v1.1 request for the session) · `ended` (SessionEnd).
- `title`: last `custom-title` entry's `customTitle` in the transcript (a renamed session; the Claude desktop app titles its sessions this way), else the last `ai-title` entry's `aiTitle`, else the project name.
- `listening`: a `listen` hook is currently registered.
- `read_only`: `state == "working"` AND `effort` is `xhigh` or `max` AND agents are running (see below).
- Any change → push `{"type":"session","session":{Session}}` to phones.

## Transcript → chat items

The daemon reads the last 4 MB of `transcript_path` (JSONL; drop the first partial line) on demand.

- Skip lines with `isSidechain: true` or `isMeta: true`, and every `type` other than `user` / `assistant` / `ai-title` / `custom-title`.
- `user`, content string or `text` blocks → strip `<system-reminder>…</system-reminder>`, `<ide_selection>…</ide_selection>`, `<ide_opened_file>…</ide_opened_file>` and `<command-…>…</command-…>` wrappers; non-empty remainder → item role `user`. `image` blocks → "[image]". `tool_result` blocks → skipped.
- `assistant`: `text` blocks → role `assistant`; `thinking` → skipped; `tool_use` → role `tool` with a one-liner:
  Bash → first line of `command` · Edit/Write/MultiEdit/NotebookEdit/Read → file path · Grep/Glob → `pattern` ·
  WebFetch → `url` · WebSearch → `query` · Agent/Task → `description` · Workflow → `description` or `name` ·
  AskUserQuestion → first question · TodoWrite → "update todos" · anything else → tool name.
- Text per item ≤ 200000 chars. Return the last `limit` (default 100) items.
- Messages sent from the phone are also recorded by the daemon (per session, last 100) and merged by `ts` as role `phone`
  (the rewake text does not appear as a normal user message in the transcript).
- **Agents running**: after the last role-`user` item, some `tool_use` named `Agent`, `Task` or `Workflow` has no matching `tool_result` (`tool_use_id`).

ChatItem: `{"id": "<line uuid or generated>", "ts": <ms>, "role": "user|assistant|tool|phone", "text": "...", "tool": "Bash"}` (`tool` only for role `tool`).

## Wire frames (after `auth`)

```
→ {"type":"sessions"}                                              ← {"type":"sessions","sessions":[Session...]}   (newest first)
← {"type":"session","session":{Session}}                            (live update)
→ {"type":"get_chat","session_id":"...","limit":100}               ← {"type":"chat","session_id":"...","title":"...","items":[ChatItem...]}
→ {"type":"send","session_id":"...","text":"...","client_id":"<id>"}
← {"type":"send_result","client_id":"...","status":"delivered|queued|rejected","reason":"..."}
```

`send` rules:
- unknown or `ended` session → `rejected` ("Session is closed").
- `read_only` → `rejected` ("Claude is running agents at high effort — read-only until it finishes").
- a listener is registered → deliver now → `delivered`; state becomes `working`.
- no listener and state `working` or `waiting` → queue → `queued` (delivered by the next `listen`).
- no listener and state `idle` → `rejected` ("This session is not listening — run `mewo install` on the PC and send a message from the PC once").
- After `delivered`, the phone refreshes the chat when the next `stop` event for the session arrives.

## Phone

- New **Sessions** tab (between PCs and History): all sessions from all PCs, newest first — title, project · PC, state chip (Working / Finished / Needs you / Closed), `last_text`, relative time; queued count badge.
- **Chat screen**: items as bubbles — `user` and `phone` right-aligned (phone ones marked "📱 from phone"), `assistant` left with Markdown, `tool` as compact grey one-liners (grouped consecutive ones collapsible). Pull to refresh; auto-refresh on `session` updates and `stop` events for this session. Bottom input: disabled with the reason when `read_only` or `ended`; otherwise send → show the `send_result` status on the bubble (Delivered / Queued / Rejected + reason).
- Tapping a `stop` / `needs_input` / `session_end` notification (or a history item with `session_id`) opens that session's chat.
- `stop` notifications get a **Reply** action with inline text input (RemoteInput) → handled in the background like v1.1 answers → `send`; the notification is updated to "Sent: <text>" / "Queued" / the rejection reason.
- iOS: Reply is the text-input action of category `ccn_reply` (needs the phone unlocked). iOS removes the notification when the reply is sent, so the result is posted as a new notification: quietly for "Sent" / "Queued", with an alert for a rejection.

## iOS: connection lifetime

iOS has no foreground service. The connections live in the app process: always while the app is open, for about 25 s after it goes to the background (and again when a notification button wakes it), and for as long as the app stays in the background when the user turns on **Stay connected in the background** (silent audio with the `audio` background mode). On resume the app pings every connected PC and reconnects the ones that do not answer; events missed in between are replayed through `since` as on Android.

---

# v1.3 — images in the chat

## Sending images from the phone

`send` takes up to 4 images:

```
→ {"type":"send","session_id":"...","text":"...","client_id":"<id>",
   "images":[{"mime":"image/jpeg","data":"<base64>"}]}
```

- `text` may be empty when there are images.
- An image is at most 2.5 MB (decoded) and must be a JPEG, PNG, GIF or WebP; the daemon tells the type by the content, not by `mime`. Otherwise the message is `rejected` ("Too many images (4 at most)", "An image is too large", "Only JPEG, PNG, GIF and WebP images can be sent").
- The daemon saves them as `~/.local/state/mewo-on-fire/uploads/<session short>/<client_id>-<n>.<ext>` (mode 600, directory 700) and deletes them again when the message is rejected. Uploads older than 7 days are removed.
- What Claude Code gets (through `listen`) is the text followed by the files, which it looks at with its Read tool:

  ```
  <text>

  The user attached images from their phone. Look at them with the Read tool:
  /home/u/.local/state/mewo-on-fire/uploads/44155e15/9f2c…-1.jpg
  /home/u/.local/state/mewo-on-fire/uploads/44155e15/9f2c…-2.jpg
  ```

## ChatItem

ChatItem gains `"images": [{"id": "<image id>"}]` (left out when there are none):

- a `phone` item: the images sent with it, `up/<session short>/<file>`; its `text` is the message without the file list;
- a `user` item: the image blocks of that transcript line, `tr/<line uuid>/<content block index>`. The text still has one "[image]" per image for phones that do not show images; a phone that does leaves those lines out.

## Fetching an image

```
→ {"type":"get_image","session_id":"...","image_id":"..."}
← {"type":"image","session_id":"...","image_id":"...","mime":"image/png","data":"<base64>"}
← {"type":"image","session_id":"...","image_id":"...","error":"not_found"}
```

An `up/…` id is only served for its own session. For a `tr/…` id the daemon finds the line by its uuid in the session's transcript (the whole file, not only the last 4 MB).

## Phone

- The input bar has an attach button: photo library (up to 4) or camera. Pictures are scaled to 1600 px and re-encoded before sending. They are not queued while the service is stopped: the message is rejected locally instead.
- Bubbles show their pictures (fetched once, kept in memory); a tap opens one in full.
- Every bubble is Markdown; what the user typed keeps its line breaks.
- A long press on a bubble opens its options: **Reply**, **Copy**, **Select text**; a rejected message of this phone has **Send again** and **Remove**.
- **Reply** quotes the start of the message (its prose up to the first code block or table, at most 240 characters) as a Markdown quote above the reply, so no protocol change is needed:

  ```
  > <start of the quoted message>

  <the reply>
  ```

# v1.4 — reaching the PC from outside the LAN

The transport does not change: the phone connects to one of the PC's
addresses with the pinned certificate. What changes is which addresses there
are and how the phone picks one.

## Addresses

`hosts` (QR payload, `status`, `hello`) lists, in this order:

1. the LAN addresses (as before);
2. the PC's Tailscale addresses: IPv4 in `100.64.0.0/10` on any interface;
3. `extra_hosts` of `config.json` (`["mac.example.ts.net", "10.8.0.2"]`):
   other VPN addresses, or DNS names;
4. the relay of `config.json` (`relay`, set with `mewo relay <url>` or in the
   console, v4.10; not while `relay_off` is true), as its URL: `wss://relay.example`. See "Relay" below.

mDNS still advertises LAN addresses only.

## hello

```json
{"type":"hello","pc_id":"...","name":"...","last_id":N,"hosts":["192.168.0.64","100.101.102.103"]}
```

`hosts` is optional (absent from older daemons). A phone that gets it stores
the list in place of the one from pairing, so a paired phone learns a new
remote address the next time it connects at home.

## Phone

- A host that starts with `wss://` (or `ws://`) is a relay: the phone
  connects to `<relay>/pc/<pc_id>/connect` and runs the usual connection
  (TLS with the pinned certificate, `auth`, …) through it.
- A host is *LAN* when it is an address in `10/8`, `172.16/12`, `192.168/16`,
  `169.254/16` (or IPv6 link-local / `fc00::/7`), and *remote* otherwise
  (VPN addresses, names).
- Each round tries the stored hosts with the one that last got a `hello`
  first, then the others in stored order. With more than one host, a LAN host
  gets 4 s to connect (10 s otherwise): away from home it cannot answer.
- After mDNS discovery, the stored hosts become the discovered addresses
  followed by the remote hosts known before.

## Relay

For a PC that the internet cannot reach (provider NAT). The daemon and the
phone both connect out to the relay with WebSockets; it passes bytes between
them and understands none of them. `relay/` is one for Cloudflare Workers,
`mewo relay-server [port]` one for a machine of your own.

- Daemon: `GET <relay>/pc/<pc_id>/listen?key=<relay_key>`. The first daemon
  for a `pc_id` sets the key (48 hex characters, `relay_key` in
  `config.json`); another key is refused afterwards. A new connection of the
  daemon replaces the old one and closes its phones.
- Phone: `GET <relay>/pc/<pc_id>/connect`; refused (HTTP 503, or closed) when
  the daemon is not connected.
- Relay → daemon, text: `{"open": N}` when a phone connected (N: unsigned 32
  bit), `{"close": N}` when it left. Daemon → relay, text: `{"close": N}`.
- Daemon ↔ relay, binary: 4 bytes N (big endian), then the bytes of that
  phone's connection. Phone ↔ relay, binary: the bytes.
- The daemon opens a TCP connection to its own port on `127.0.0.1` for every
  `open` and pipes it; it pings the relay every 30 s and reconnects (1 s … 60 s
  backoff) when it hears nothing for 75 s.
- The phone opens a listening socket on `127.0.0.1`, pipes it to the relay,
  and connects to it as to any other address of the PC.

# v1.5 — suggested next messages

Claude Code's own prompt suggestion exists only inside the app that shows it
(it is not in the transcript, and no hook gets it). So the phone's comes from
Claude itself:

- `suggestions: true` in `config.json` (`mewo suggestions on|off`; read by
  the hooks on every prompt, no restart).
- With it on, `mewo context` (v4.3; before that `mewo hook`) answers
  `UserPromptSubmit` with
  `hookSpecificOutput.additionalContext`: a request to end the final reply
  with one more line, after an empty line:

  ```text
  [next]: # "first suggestion | second suggestion"
  ```

  One to three short messages the user would plausibly send next. It is a
  Markdown link reference definition, which no renderer displays. `listen`
  appends the same request to a message from the phone (no
  `UserPromptSubmit` runs for those).
- The daemon takes the last line that starts with `[next]: #` out of an
  assistant text (transcript items, and the `stop` event's message), splits
  what is between the quotes (or parentheses) at `|`, and keeps up to three
  entries of up to 120 characters as the ChatItem's `suggestions`:

  ```json
  {"id":"…","ts":1790000000000,"role":"assistant","text":"All tests pass.","suggestions":["commit it","push"]}
  ```

- Phone: offers the `suggestions` of the last chat item while it is Claude's,
  the session is not `working` or `ended`, and nothing was sent after it. A
  tap puts the text in the message box (the watch asks, then sends).

# v1.6 — pull requests

The open pull requests of a session's repository, as Claude Desktop pins
them above its input. The PC reads them with the GitHub CLI (`gh`, logged in
by the user) in the session's folder; the phone asks while a chat is open.

## Wire frames (after `auth`)

- Phone → PC: `{"type":"get_prs","session_id":"…"}`.
- PC → phone: `{"type":"prs","session_id":"…","repo":"owner/name","branch":"<checked out>",
  "prs":[…],"error":""}`. `error` is a sentence for the user when nothing
  could be read ("GitHub CLI (gh) is not installed on the PC", "Not a git
  repository", …); `prs` is empty then.
- One pull request: `{"number":65,"title":"…","branch":"feature/…","url":"https://…",
  "additions":87,"deletions":0,"draft":false,"review":"approved|changes|required|",
  "ci":"pass|fail|pending|none","checks":[{"name":"build","state":"pass|fail|pending"}],
  "author":"login","updated":"<ISO 8601>","current":true}`. `current`: its
  branch is the one checked out in the session's folder; those come first.

## Daemon

- `gh repo view --json nameWithOwner`, then `gh pr list --state open --limit 20
  --json number,title,headRefName,additions,deletions,url,isDraft,reviewDecision,
  statusCheckRollup,updatedAt,author`, run in the session's `cwd`; `gh` is looked
  for in the usual places because launchd/systemd give the daemon a short PATH.
- `ci` rolls `statusCheckRollup` up: any failed check → `fail`, else any
  running → `pending`, else `pass`; no checks → `none`.
- Answers are kept 45 s per folder; a `gh` call is given 25 s.

## Phone

- Asks on opening a chat, every 2 minutes while it is open, and 3 s after a
  `stop` event of that session (Claude may have pushed or opened one).
- Shows up to two above the input ("Show N more" for the rest): number,
  repository, branch, `+adds −dels`, a CI pill. Tapping one lists the checks
  and offers the GitHub link and, when CI fails, a message to Claude asking
  it to fix the failures. The × hides one until the chat is opened again.



## Session `desktop` (optional)

A session that runs inside Claude Desktop carries `"desktop": "local_…"`,
the app's own id of it, taken by the hooks from
`CLAUDE_CODE_HOST_SESSION_ID` in their environment. Absent for sessions in
a terminal. `claude://claude.ai/epitaxy/<desktop>` opens the session in the
app; the operations console does that on a click. On macOS the console also
reads the app's own records (`~/Library/Application Support/Claude/
claude-code-sessions`) for sessions the hooks did not tag.
\n

## Session `artifacts` (optional)

What the session made with Claude's Artifact tool, read from the transcript
(a tool_use named `Artifact`; the url from its input, or from the
tool_result of a create): `"artifacts": [{"url": "https://claude.ai/artifact/…",
"title": "Onboarding", "kind": "design|document|page|artifact", "ts": <unix ms>}]`,
oldest first, at most 20. `kind` comes from the files the call sent
(`.dc.html`/`canvas.json` → design, `.md` → document, `.html` → page). The
phone shows them above the chat input and opens them; the console lists them
on a session's card.

## New session (v1.6)

- Phone → PC: `{"type":"new_session","client_id":"…","cwd":"<folder or empty>","prompt":"<first message>"}`.
- PC → phone: `{"type":"new_session_result","client_id":"…","ok":true|false,"error":"…"}`.
- Control socket: `{"cmd":"new_session","cwd","prompt"}` → `{"ok", "error"}`.

The daemon opens the session in a Mewo Session window (`runner::open_window`)
in `cwd` (the home folder when empty), with the prompt as its first message;
on macOS a terminal app in the console's colours. Mewo never hands a session
to Claude Desktop. The session then reaches the phone through the hooks like
any other, a few seconds later, and its window shows under Windows.

## Artifact files (v1.6)

A session's `artifacts` entries carry, when the daemon kept a copy of the
published files, `id` (the last segment of the url), `local: true` and
`entry`: what to open in the copy (`…/canvas.json` for a design, the page,
or the `.md` of a document). The copy lives under
`~/.local/state/mewo-on-fire/artifacts/<id>/`; a design's boards have their
`{{prop}}` placeholders filled with the props' defaults so they render on
their own, and a document has a `<name>.md.html` page beside it.

- Phone → PC: `{"type":"get_artifact","client_id":"…","session_id":"…","url":"…"}`.
- PC → phone: one `{"type":"artifact_file","client_id","path","part","parts","encoding":"text"|"base64","data"}`
  per chunk (under 600 KB each), then
  `{"type":"artifact_end","client_id","ok":true,"id","kind","entry","title"}`,
  or `{"type":"artifact_end","client_id","ok":false,"error":"…"}` when the
  files are gone.
- `mewo dashboard` serves the copies at `/artifact/<id>/<path>`; the Mac
  console reads them through its `mewo-artifact://a/<id>/<path>` scheme.

## The TORCH flow (v1.7)

Support for the TORCH Agentic Development Policy: a *workspace* is a folder
with `app-notebooks/` and `context/templates/SESSION_PLAN.md`; the daemon
remembers every workspace a session ran in (`workspaces.json` in its
state folder) and reads each feature's records from
`app-notebooks/{app}/features/{slug}/`.

### Session additions

`branch` (from the hook, `git branch --show-current` in `cwd`), `model`
and `tier` (1 strongest, 3 lightest, from the transcript), `feature`
(`app/slug`, from a `feature/{app}-{slug}` or `fix/{app}-{slug}` branch),
`plan_session` (the plan's session whose prompt the first message
matches), `checks` (the owner's self-check, Checklist F).

### Frames (phone ↔ PC)

- `get_features` → `features {ok, features: [...], workspaces, self_check,
  review_check, warning}`. A feature carries `key, app, slug, branch,
  light, workspace, dir, step (1..12), step_label, released, gates,
  plan, handoff_files, handoff_id, open_questions, repos, prd,
  prd_signed, warnings, sessions_merged, sessions_total`. A gate: `id`
  (`handoff1`, `handoff2`, `intake`, `plan`, `staging`, `uat`,
  `production`, `light`), `checklist` (D, E, I, J, K, L), `title`,
  `step`, `file`, `items [{text, checked}]`, `roles`, `signatures
  [{role, name}]`, `date`, `signed`, `present`. A plan session: the
  template's fields plus `effective` (`merged`, `review`, `progress`,
  `blocked`, `waiting`, `ready`), `note`, `running`, `attempts`, `live`,
  `pr_state`, `pr_url`, `pr_number`, `warnings`.
- `sign {client_id, feature, workspace, gate, role, name, checks:[bool]}`
  → `sign_result {ok, file, committed, signed, note, error}`. Ticks the
  confirmed items and writes the name and date into the record's
  signature table; commits when the workspace is on the feature branch.
- `plan_status {feature, n, status, pr}` → `plan_status_result`.
- `start_session {feature, n}` → `start_session_result`: the plan's
  session starts the way "Build with me" starts one: its repository on the
  feature branch, its own worktree, a Mewo Session window you watch (never
  Claude Desktop); the plan's table says "In progress" and the run is
  remembered with its pid. The flow's own "Start session N" step does the
  same.
- `request_sign {feature, gate, role, name}` → `request_sign_result`,
  and a `signoff` event to every phone.
- `get_scan {session_id}` → `scan_result {ok, base, files, additions,
  deletions, findings [{rule, file, line, text}], counts}`: the session's
  changes against the feature branch (or main) checked for leftover
  TODOs, debug output, commented-out code, placeholder text, new
  dependencies, hardcoded colours, swallowed errors, large files and
  weakened tests (Checklists F and H).
- `set_check {session_id, index, checked}` → `set_check_result`; the
  session push carries `checks`.
- `get_artifact` also takes `id` (+ `entry`, `title`) for a folder the
  daemon exposed itself: a feature's handoff (`handoff_id`).

### Events

`warning` (a guard rail: a commit or push to main of a code repository
refused by the PreToolUse hook, or a session on main / an off-pattern
branch at SessionStart) and `signoff` (a signature asked for; `detail`
is `feature|gate|role`).

### Hooks

`mewo install` adds `SessionStart` (async) and `PreToolUse` with matcher
`Bash` (blocking, 10 s): the latter answers
`{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":…}}`
for a `git commit`, `merge`, `cherry-pick`, `revert` on main, a switch to
main followed by one, or a push to main, inside a workspace's code
repository.

### Control socket

`features`, `sign`, `plan_status`, `start_session`, `request_sign`,
`scan {session_id | dir, base}`, `set_check`, with the same fields.
`mewo dashboard` forwards them from `POST /api/daemon`; the Mac console
through its `daemon` message. On macOS the daemon needs Files and
Folders access to the workspace; while macOS holds it out, `features`
answers with the last known records and `warning` says so.

## The flow runner (v1.8)

The daemon drives a feature through the policy's twelve steps: Claude's
work runs as Mewo Session windows it starts with the right prompt and
skill (prd-writer, the design, handoff-intake, session-plan, the
planned build sessions), people's decisions come back as signatures.
Per feature, `flow.json` in the state folder keeps `autopilot`, the
runs (`step`, `started`), what was asked of whom and when, the
estimates and a short log.

A feature now carries `flow: {autopilot, estimates, estimates_done, log,
released_at, closed_at, action}`. `action` is what the flow does next:
`kind` (`run`, `ask`, `estimates`, `export`, `start`, `release`,
`close`, `wait`, `done`), `step`, `title`, `detail`, `gate`, `roles`,
`session`, `auto` (autopilot may do it by itself). The PRD's signature
is a gate of its own (`id: prd`, roles `[CEO]`): `sign` with gate `prd`
writes the newest draft as `…_PRD_V1.0.md` (status Signed, changelog
row) and the Register's §2 row. Step 2 (estimates) shows while the
three estimates are missing or not yet in the PRD.

`features` also returns `workspaces`, `roles` (workspace →
`[{role, name, phone}]`, from `context/roles.md`), `apps` (workspace →
notebooks) and `role_names`. A `signoff` event for a role whose row
names a phone carries `to: <device name>` and reaches that phone only.

Frames and control commands, all answered as `<name>_result`:

- `flow_next {feature, workspace, name}`: does the next action now.
- `flow_set {feature, autopilot}`: autopilot on or off. With it on, the
  daemon does every `auto` action every half minute, asking each role
  at most once a day.
- `estimate {feature, role, name, days, assumptions}` (design, FE or BE
  lead) and `estimates_done {feature}` (the estimates are in the PRD).
- `export_handoff {feature}`: the feature's design artifacts (the
  daemon's rendered copies) become `handoff/<board>.html` and the README.
- `uat_user {feature, user, role, unaided, notes}`: a row of RELEASE.md's
  UAT table and the pass-bar line; answers `{total, unaided, percent,
  pass}`.
- `release {feature, name}`: PRD status Released, changelog row, the
  Register's "Released on".
- `close_branches {feature}`: merges the feature branch into main in
  torch-main and every fetched code repository on it, pushes, deletes it.
- `new_feature {workspace, app, slug, light}`: `new-feature.sh`, or the
  same work done by the daemon when the Mac's bash is too old for it.
- `set_role {workspace, role, name, phone}`: a row of `context/roles.md`;
  from a phone, an empty `phone` means that phone.

## Rollback (v1.9)

Every write the flow makes lands in the feature's journal, `flow.history`
(newest first): `{id, ts, kind, title, files, commit, undoable, undone}`.
`kind` is `sign`, `prd`, `release`, `export`, `uat`, `estimate`,
`estimates_done`, `plan_status`, `run`, `start`, `new_feature` or
`close`; `commit` is the hash when the write was committed.

`rollback {feature, workspace, id}` → `rollback_result {ok, notes,
error}`: a committed entry is reverted with `git revert` on the feature
branch (a conflict is reported, nothing is forced); an uncommitted one
has its files restored from their last commit, or removed when they were
new; a `run` or `start` is forgotten so the flow offers the step again;
an `estimate` is dropped; `estimates_done` and `release` are unset; a
`new_feature` whose branch holds nothing but its start commit is
deleted with its folder. `close` (merged branches) is not undoable.

## The network (v2.0)

A daemon can pair with other PCs' daemons the way a phone does and stay
connected to them: it is then the hub of its network, and the console
that talks to it shows every PC. Peers live in `peers.json` (mode 600)
in the config folder: `pc_id, name, hosts, port, fp, token, device_id`.
The hub connects over the LAN with the certificate pinned by `fp`, sends
`auth {token, since}`, and keeps the peer's `sessions`, `session`
pushes, `event`s, `request`s and its `features` (asked every 30 s).

- The mDNS advertisement's TXT now carries `fp` next to `id`, so a hub
  can pair with the 8-character code from `mewo pair` alone.
- `hello` and `status` carry `account`: the Claude account's display
  name on that PC.

Control commands: `peers` → `{pc_id, name, account, peers: [{pc_id,
name, hosts, port, connected, error, host, last_seen, latency_ms,
account, sessions, working, waiting, events, requests, features}]}`;
`peer_scan {seconds}` → `{found: [{id, name, hosts, port, fp}]}`;
`peer_pair {payload}` (the line `mewo pair` prints, or `{id, name,
hosts, port, fp, code}`); `peer_remove {pc_id}`.

Any control command or phone frame that carries another PC's `pc_id` is
forwarded to that peer by the hub and answered with the peer's reply
(`client_id` and `pc_id` restored). `features` returns the peers'
features too, each with `pc_id` and `pc_name`, and the `peers` summary.
A feature carries `sync {remote, ahead, behind, local}` for its branch
in torch-main and `branches`, the fetched code repositories that have
the branch. Records are pulled (`--rebase --autostash`) before a write
and pushed after a commit; the hub fetches every workspace every 90 s.

`context/roles.md` has a fourth column, `PC`. When a plan session's
owner maps to a role whose PC is a connected peer that has the feature
with its branch ready, the flow starts that session there.

## Plane (v2.1)

The daemon mirrors the flow onto a Plane project: one work item per
feature (the parent), and under it one per sign-off (`Sign-off: …
(Checklist X)`), the PRD signature, the estimates, and each plan
session (`S2: …`). States move forward with the flow (backlog, todo
when the step is reached, in progress when asked or running, done when
signed or merged) and never back; a state someone sets in Plane stays.
Assignees come from `context/roles.md` (its new fifth column, the Plane
user id) and from the people who signed in; an assignee changed in
Plane wins, and a signature request then goes to that person's phone.
Every journal entry becomes a comment on the item. The sync runs every
minute and stays under Plane's 60 requests a minute. The markdown
records stay the truth: Done in Plane does not sign.

`plane.json` in the config folder (mode 600): `base_url, app_url,
workspace, project_id, project_name, token, items_path (work-items or
issues), states {group: id}, people [{plane_id, display, email, phone,
since}]`. `plane-map.json` in the state folder: which item is which.

Control commands (also phone frames where noted): `plane_test
{base_url, workspace, token}` → `{me, projects, members}`;
`plane_config {base_url, app_url, workspace, project_id, project_name,
token}` (an empty token keeps the saved one); `plane_status` →
`{config (no token), last_sync, last_error, items, members}`;
`plane_members`; `plane_sync`; `plane_disconnect`; `plane_signin
{token}` (phone frame: the PC fills `phone` in) → `{me}`; `plane_mine`
(phone frame) → the items assigned to that phone's person;
`plane_tasks {feature, n}` → the tasks under the session's item;
`plane_task_add {feature, n, name}` (assigned to the phone's person);
`plane_task_done {id, done}`. `features` carries `plane` (the
connection, no token) and each feature `plane: {parent, parent_url,
items: {key: {id, url, group, assignees, sequence_id}}}`.

# v2.2 — which PRD a feature follows

A feature's PRD is found by name: the file the session plan names, else
the newest `{App}_{Feature}_PRD_V…`, else the app's own
`{App}_App_PRD_V…`. When the PRD is named differently (a module PRD
such as `Contact_Center_Conversation_PRD_V1.0.md` for a feature called
`contacts-ui`), the feature can be pointed at a PRD *family*: the part
of the file name before `_PRD_V`. The newest version of that family
counts, so the pick survives the rename to V1.0 at signature.

Control commands (also phone frames): `prds {feature, workspace}` →
`{prd (file in use), source, prds: [{stem, display, file, folder,
version, signed, app, current}]}`, the app's own families first;
`set_prd {feature, workspace, prd}` with a stem or a file name (cut at
`_PRD_V`), empty to go back to the name match. The pick lives in the
flow state, is journaled as `prd_pick` (rolls back to the previous
pick) and shows in `features` as `prd_source: "picked"`.

# v2.3 — the design system a feature follows

The policy's default is Glare. A feature can follow another system (a
template such as `TORCH-Corp/tauri-templete`): the record is
`DESIGN_SYSTEM.md` in the feature folder, a `| Field | Value |` table
with System, Repository, Checkout (under the workspace, like
`code/tauri-templete`) and Reference (what to read first), committed on
the feature branch so every session and every PC reads the same. The
design prompt (step 4) draws on that system's shell, components and
tokens instead of Glare, the intake prompt (step 7) maps values to its
tokens, the session-plan prompt (step 8) names it, and the self-check
accepts its name and checkout folder in a line with a colour as it
accepts "glare".

Control command (also a phone frame): `set_design {feature, workspace,
name, repo, dir, reference}`; an empty name or "Glare" removes the
record. A missing checkout is cloned from `repo` when the daemon can;
otherwise the reply's `notes` say what to run. Journaled as `design`
(rolls back by reverting the commit). `features` carries each
feature's `design: {name, repo, dir, reference, present, checked_out,
glare}` and a warning when the checkout is missing.

# v2.4 — a step's session again

`flow_redo {feature, workspace, step, name, dry}` (also a phone frame)
starts a new Claude session with the step's prompt as it stands now
(steps 1, 2, 4, 7, 8), whatever the flow offers at the moment: a changed
PRD or design system reaches it this way. With `dry: true` the reply
only carries the `action` (its `prompt` included). For step 4 the flow
remembers `design_since`: boards made before it no longer count, so the
export takes the new ones; journaled as `redo`, which rolls back.

`session_forget {session_id}` (control socket; a prefix of the id
works) drops a session from the daemon for good with its feed events,
after its transcript under `~/.claude/projects/` was deleted; the
phones learn on their next list.

# v2.5 — review notes on a design

Notes pinned on a design's boards, the way a product team reviews with
a designer, kept per artifact under `<state>/notes/<artifact>.json`:
`{id, board, board_title, x, y (fractions of the board), text, status
open|sent|done, by, ts, sent_ts}`. Control commands: `notes {artifact}`;
`note_add {artifact, board, board_title, x, y, text, by}`; `note_set
{artifact, id, text?, status?}`; `note_remove {artifact, id}`;
`notes_send {artifact, ids?, title?, url?, dry?}` sends the open notes
as one review message to the session that made the design (the
phone's send path: `how` is `delivered` or `queued`), or opens a new
session with them when that session is gone (`how: new_session`), and
marks them `sent`; `dry: true` only returns the `message`. The console
draws the pins over the boards (NOTES, or N) with a rail of the notes
and the designer's latest word.

# v2.6 — the build autopilot

One button: every session of the plan runs by itself. `build_set
{feature, workspace, on, parallel?, review?}` (also a phone frame) turns
it on or off; on, it turns the flow's autopilot on too. Every 30 s the
daemon then, for the feature: writes Merged and In review into the plan
as GitHub says; starts a reviewer session for each open pull request
(Checklists G and H, lint, types, tests, the done-when items; it merges
with `gh pr merge --squash` into the feature branch, or fixes, or says
BLOCKED), at most two reviews per pull request, then a warning to the
phones; reminds a session that finished without a pull request through
the session's own chat, runs it again when it is gone or the reminder
went unanswered for 30 minutes (attempt 3 one tier up), and marks it
Blocked after three attempts with a warning; starts ready sessions,
`parallel` at a time across the network, one every tick. When every
session is merged it turns itself off and sends "Build done". `features`
carries `flow.build: {on, parallel, review}`; journal kinds `build`
(rolls back), `review`, `review_stuck`, `blocked`, `build_done`.

The build autopilot runs its sessions headless with the Claude Code
command (`claude -p … --dangerously-skip-permissions`, the Mewo guard
hook still refusing pushes to main; Tier 2 on Opus, Tier 3 on Haiku,
Tier 1 on the account's default), their output under `<state>/runs/`.
Claude Desktop's deep link only types a prompt in and waits for Enter,
so it serves the manual Start only. `build_set on` refuses, and the loop
stops with a warning, when the command is missing or not signed in
(the login keychain item "Claude Code-credentials").

`github_user {user}` pins the GitHub account (a `gh auth login` user)
the daemon, its git and gh commands and its headless sessions act as:
its token from gh's store goes into their environment as `GH_TOKEN`,
so another session switching gh's active account on the computer
changes nothing for the build. `github_status` → `{user, signed_in}`.
Kept in config.json as `github_user`; empty means the active account.

`session_detail {feature, workspace, n}` (also a phone frame) → one plan
session in full: `session` (goal, repo, tier, dependencies, status,
pull request, attempts, done-when), `run` (the headless run: pid,
alive, exit, elapsed, the log's tail), `review` (the reviewer session),
`live` (its Claude sessions with their last steps), `timing`
(started, in review, merged, elapsed, `typical_s` for the tier from
the sessions finished so far or a default, `eta_s` while it runs, and a
rough `build_remaining_s`). `session_stop {feature, workspace, n}`
ends its headless run and review with SIGTERM.

`session_merge {feature, workspace, n}` (the console's Merge button; also
a phone frame) → merges nothing yet: `{ask: true, doubts, head, base, pr,
number}`, `doubts` being sentences that speak against the merge (the plan
or the session says blocked, a draft, a dependency not merged, no passing
review, still at work, failed checks). The same with `seen: doubts`,
`head` and `base` merges it (squash, a draft made ready first) →
`{merged: true}`, and the plan's Status becomes Merged; when a doubt was
added, a commit pushed or the base changed since, it asks again. Never into
`main` while that is locked, and never with conflicts. Journaled as
`merge` with `by_hand` and `despite`.

# v2.7 — pausing the build, and work hours

`build_set {on: false, resume_next_work: true}` pauses: what runs
finishes, nothing new starts, and the loop turns the build back on by
itself at the next work hours (`flow.build.resume_at`); with
`stop_running: true` the running sessions and reviews are ended too
(SIGTERM) and run again from their branches on resume; `resume_at` (ms)
sets the time directly; `on: true` resumes now. `work_hours {hours:
"09:00-18:00", days: [1..7]}` (local time, 1 = Monday; empty = always,
every day) is kept in config.json; outside them the build autopilot
starts nothing and reviews nothing, and the flow notes the change.
`features` carries `work: {hours, days, within, next_start}` and each
feature's `flow.build.within_hours`.

# v2.8 — every session in its own worktree

A build session runs in a git worktree of its repository,
`code/.worktrees/<repo>-S<n>` on `feature/<app>-<slug>-s<n>` made from
the feature branch (origin's copy when it has one); a review runs in
`code/.worktrees/<repo>-S<n>-review` on the pull request's branch. So
sessions of one repository run side by side, and the only limit is the
autopilot's "at a time". The worktrees are removed when the session is
merged; `code/.worktrees/` is in torch-main's local exclude. The
prompt tells the session where it is and where the workspace root is.
`session_detail.run.folder` says which folder a run used.

# v2.9 — merge on pass

`build_set {merge_on_pass: true}` (per feature, off by default, a
setting of the owner): when a pull request's review session ended with
the word PASS, the daemon merges it (squash) itself, but never while the
session is blocked: not when the review's first line is not "Session N
review PASS: …" or "Session N review PASS, ready to merge: …", not a draft,
not when the plan's Status is Blocked, and not when the session said
BLOCKED, or the plan did during its run, and it has not said UNBLOCKED
since. That is journaled (`merge_held`) and warned once, and looked at
again; GitHub records no approval, the reviewer's comment is
the record. A failed merge is journaled (`merge_failed`) and warned
once. The reviewer's brief asks for a closing PASS or BLOCKED line.
`flow.build.merge_on_pass` carries the setting.

`build_set {close_done: true}` (per feature, off by default, macOS only,
sent on its own: it changes nothing else about the build): the Terminal
window of a session closes once its pull request is merged and Claude Code
has been idle in it for 10 minutes. The window stays open, merged or not,
while the session is blocked: it said BLOCKED, or its Status in the plan
was Blocked, and no reply since starts with UNBLOCKED or is the closing
report of a merged session. It also stays open when its last reply asks
something, when its report left the user something (v4.17), when its last turn did not finish, and when another conversation
was opened in it. The feature's notes say so once.
`flow.build.close_done` carries the setting, null where it does not apply.

`build_set {model: "opus" | "fable" | "sonnet" | "haiku" | ""}` (per
feature, sent on its own: it changes nothing else about the build): the
model of the plan's sessions that start from then on, by the autopilot,
the console's START or the phone, whatever their tier; empty, the
default, leaves it to the tier. A third attempt stays on the picked model
too. A running session keeps its model, and a review runs on the
account's default. Each PC keeps its own choice: a session started on
another PC of the network follows that PC's. `flow.build.model` carries the
setting; a daemon without it does not know the command and would turn
the build on, so a page sends it only when it is there.

While any build autopilot is on, the daemon keeps the Mac from idle
sleep (`caffeinate -i` tied to its pid); a closed lid still sleeps a
MacBook. A headless session's brief says it runs unattended: where the
plan says to ask or to run grill-me, it takes the most reasonable
reading, records the choice in OPEN_QUESTIONS.md, and continues.

# v3.0 — build with me

`build_set {attended: true}` (with `on: true`; the console's BUILD WITH
ME button) runs the same build autopilot, but each session opens in a
window of its own on the PC, running Claude Code interactively in its
worktree with the session's prompt as its first message, on the picked
model or the tier's, permissions skipped as for a headless run. On Linux it is the
Mewo Session window (`pc/console/linux/mewo-session`, GTK 3 and VTE for
Python; built into the binary and written to `<state>/mewo-session`),
started in a systemd scope of its own so a restart of the service leaves
it open: its header shows the session's number, goal, worktree branch
and model, its state (working, needs you, finished, closed, from the
daemon's `sessions`) and its plan status and pull request (from
`session_detail`); it asks before closing a running session. Elsewhere
(macOS, or Linux without VTE for Python) it is a terminal in the
console's colours: Terminal on macOS; on Linux the desktop's default
terminal through `xdg-terminal-exec`, else the first known one. Its brief says someone is watching:
where the plan says to ask or to run grill-me, it asks and waits, and
the hooks bring the question to the phones too. A small script under
`<state>/runs/` records the pid and then becomes Claude Code, so the run
is tracked like a headless one: while its window is open nothing reminds
or restarts it, Stop now ends it, and a window closed without a pull
request is run again. Once its pull request is open, an open window no
longer counts against "at a time". Reviews stay headless.
Under systemd every session, review and window the daemon starts runs in
a scope of its own (`systemd-run --user --scope`, which becomes the
program, so the pid is the program's): stopping a service ends every
process in its cgroup, whatever its process group, and `mewo install`
restarts the service. Under launchd the run's own process group is
enough. So an update of the daemon leaves the build's runs going.
`attended: false` (BUILD EVERYTHING) goes back to headless sessions;
leaving it out (resume, pause, merge on pass) keeps the setting.
`flow.build.attended` carries it.

# v3.1 — the session chat

A "Build with me" session now opens as a chat in the Mewo Session
window, drawn the way the Claude Code extension draws a conversation:
your messages, Claude's text as it is written, each tool call with its
input and output (a command with IN and OUT, an edit as a diff, todos as
a list, an agent with its own steps under it), and a composer with the
model, the permission mode, "@" for a file and "/" for a command. The
page is `pc/console/linux/mewo-session-chat.html`, built into the binary
beside the window and written to `<state>/mewo-session-chat.html`.

Under it Claude Code runs in its stream mode: the run script's `chat`
argument is `claude -p --input-format stream-json --output-format
stream-json --verbose --include-partial-messages --permission-prompt-tool
stdio --dangerously-skip-permissions [--model …]`, JSON lines on stdin
and stdout. The window sends the session's prompt as the first user
message (`prompt_file` in its info file) and every later one, images
included; a message sent while Claude works is queued. It asks Claude
Code for its commands and models at the start (`initialize`), stops a
turn with `interrupt`, and changes the model and the permission mode
with `set_model` and `set_permission_mode`. The pid in the pid file is
Claude Code's own, as before, so the build tracks the run the same way.

A question (`AskUserQuestion`), a plan to approve and, outside bypass
mode, a permission prompt reach the window as a `can_use_tool` request
and show as a card with the options as buttons; the answer goes back as
its `control_response`. So that the phones keep their part, the window
also hands each request to `mewo ask` (a PermissionRequest payload on
its stdin): the phones get it as they get a terminal session's prompt,
the first answer wins, and answering in the window ends that `mewo ask`,
which takes the request off the phones. Claude Code's own Notification
hook still says "needs you" after a few seconds, and its Stop hook still
reports each reply.

The window's info file gains `mode` (`chat`, or `terminal` when
config.json has `"session_terminal": true`), `prompt_file` and `model`.
Without WebKitGTK for Python (`gir1.2-webkit2-4.1`) the window opens
its terminal body (VTE) instead; without that too, a terminal app.

A session in a build worktree is on `<feature branch>-s<n>`: it is
matched to its feature and to plan session `n` by that branch (before
v3.1 it matched nothing, so a plan session's attempts stayed at zero and
its dead runs were never noticed); a review, in `…-S<n>-review`, gets
the feature and no plan session. A plan session with an open pull
request no longer draws the "failed twice" hint. On its first start
after the computer restarted (the boot id kept in `<state>/boot`), the
daemon closes the sessions it still holds as working or waiting: the
restart ended them and none of them said so. A session of an earlier
attempt is checked against that attempt's process, not the latest one.

# v3.2 — show the session

A Mewo Session window keeps `<state>/windows/<pid>.json` (`pid`,
`folder`, `session_id` once Claude Code gave it, `n`, `feature`) while it
is open and comes forward on SIGUSR1. `mewo dashboard` sets `window`
(that pid) on the sessions that have one (by the session id; for a
terminal window, on the live session in its folder), and the console
shows SHOW THE SESSION on such a session: on its card in the network,
on its row in the plan and in its detail. In the Linux console app the
click goes to the app as `mewo-session:show?pid=…`: the shell only lets
a program raise another's window on proof a person asked, so the app
makes an activation token from the click, leaves it in
`<state>/windows/<pid>.token` and sends the signal; the window activates
itself with the token. In a browser, `POST /api/show_session {pid}`
sends the signal without a token, and the shell may only mark the window
as wanting attention. Only a pid with an entry that is a Mewo Session
window is ever signalled. A window told to quit closes as on its close
button, and Claude Code ends with its window whatever ends it
(`setpriv --pdeathsig`), so the build sees the run end and starts it
again.

# v3.3 — one window, a tab per session

On Linux every "Build with me" chat now opens as a tab of one Mewo
Session window, the way the Claude Code extension shows its
conversations, and the session no longer belongs to the window. The
daemon starts a host for it (`pc/console/linux/mewo-session-host`, built
into the binary and written to `<state>/mewo-session-host`) with the
session's info file, in a scope of its own as before. The host runs the
run script's `chat` (Claude Code in its stream mode, `setpriv
--pdeathsig` tying it to the host), sends the first prompt, asks for the
commands and models (`initialize`), answers the host requests nothing
supports, hands each `can_use_tool` request to `mewo ask` for the phones,
and keeps what a window draws in `<base>.events.jsonl` beside the info
file (not the streamed text, which the finished message repeats). It
serves the session on `$XDG_RUNTIME_DIR/mewo-sessions/<pid>.sock`: a
window that connects gets `{"type": "mewo", "kind": "host", "info": …}`,
the session so far, `{"kind": "live"}`, then each event as it comes; it
sends `{"t": "send", "text", "images"}`, `respond`, `interrupt`,
`set_model`, `set_mode`, `cancel_retry` and `stop`. What reaches Claude
is echoed as `{"kind": "said", "text", "images", "quiet"}` before the
reply, so every window, and one that connects later, draws it in its
place; an answer is `{"kind": "resolved", "by": "window" | "phone"}`.
A turn that failed because another Claude Code was renewing the sign-in
("Failed to refresh OAuth token: another Claude Code process is
refreshing it") is tried again by the host after 30, 60, 120 and 240
seconds (`{"kind": "retrying", "in"}` comes just before the failed
result, so the session does not show as finished; `retry_cancelled` when
Esc stops it; a message you send takes its place).

The host keeps `<state>/windows/<pid>.json` (with `socket`), so SHOW THE
SESSION signals the host, which brings its tab forward with the click's
token (`{"kind": "show", "token"}`) or opens the window again when none
is open. The window (`mewo-session --attach [<host socket>]`) listens on
`$XDG_RUNTIME_DIR/mewo-session-window.sock`: a host hands it the session
(`{"attach": <host socket>, "token"}`) or, when nothing answers, starts
it, with its output in `<state>/mewo-session-window.log`. A window that
opens takes every live host in `<state>/windows/` as a tab, so a window
that froze, was force quit or was closed with "Keep them running" leaves
the sessions working, and the next one shows them again with their whole
conversation. Closing a tab, or the window with "Stop them", ends the
session (`stop`): the build sees the run end as before. A new session
takes a tab without taking the one in front; a tab's dot follows its
session (working, needs you, finished, closed) and the header shows the
tab in front. A tab whose plan session is merged (`effective` in
`session_detail`) closes by itself a minute after Claude has finished,
ending its session, unless Claude works again or something is written in
its message box in that minute; a tab kept open that way stays open.
Every tab's page runs in one WebKit web process, and
WebKit draws without the GPU (`WEBKIT_DISABLE_DMABUF_RENDERER`,
`WEBKIT_DISABLE_COMPOSITING_MODE`): with a few sessions open, WebKitGTK
drawing through an NVIDIA GPU under Wayland hung the windows. A
terminal session (`session_terminal`, or no WebKitGTK) still opens a
window of its own, with Claude Code ending with it.

`build_set` also takes a run's own instructions, each kept until changed:
`note` (text every session the build starts gets after its plan prompt,
re-runs included; empty clears it), `hold` (session numbers the build
never starts), `order` (the order sessions start in when more are ready
than "at a time" allows, the rest following the plan's order) and `fresh`
(sessions resumed on purpose: their attempts count again from the next
tick, so earlier attempts neither block them nor move them a tier up).
The answer carries them as `run`. A plan status that starts with
"Blocked:" counts as blocked, as "Blocked" did.

`console_get` and `console_set {prefs}` (control socket, this daemon
only, also through the console's allowlist) keep the operations
console's own settings in `<state>/console.json` (mode 600): `{v: 1,
hidden: {<session id>: <ms>}, feed_cleared_at, filters: {status,
projects, pcs, range}}`. `console_get` answers `{ok, prefs}`, the
defaults when the file is missing or unreadable; `console_set` replaces
the whole document with any JSON object up to 256 KB, else `{ok: false,
error}`. Hiding a session there touches neither the daemon's sessions
and events nor Claude Code.

The plan's Status cell is read by its status word, the text before the
first ":" ("Merged: <link>" is merged, "In review: <link>" in review,
"Blocked: <reason>" blocked). The daemon corrects a status only when that
word disagrees with GitHub, and writes "Merged: <link>" or "In review:
<link>", leaving a "**Pull request:**" line that already holds a link as
it is. Every status the daemon writes (a correction, In progress when a
session starts, Blocked after three attempts, a change from the console, a
rollback) is a commit pushed to the feature branch, made from origin's
copy of the plan with git's plumbing (`records(<app>): Session N …`): the
workspace's working copy, index and branch are never written. Until the
working copy is pulled, the daemon shows what it committed.

# v3.4 — the windows on the phone

The phone's Sessions page gains a third segment, **Windows**: the tabs
of the Mewo Session window on every paired PC, the way the window shows
them — each tab's plan session number, title or goal, feature, branch
and model, its state (working, needs you, finished, ended; a question
waiting counts as needs you), Claude's last words, and, once Claude Code
ended in it, that it ended and how, while its tab is still open. A tap
opens the session's chat (where its questions wait, as for any session);
"⋯" offers **Show on <PC>**, which brings the tab forward there, and
**Stop the session**, which closes the tab on the PC as its close button
does. The list is asked for every 8 seconds while it is looked at.

Three policy frames (phone → PC, answered `<frame>_result` with
`client_id`, forwarded to a peer by `pc_id` like the others): `get_windows`
→ `windows_result {ok, windows: [{pid, folder, session_id, n, feature,
workspace, title, goal, branch, model_label, mode, started, ended,
exit_code, session}]}`, plan session order then the time each opened,
`session` the daemon's session (as in `sessions`) matched by id or, for a
terminal window, the live session in its folder, else null; `show_session
{pid}` → `{ok, error}` (SIGUSR1 to the host or window, without a click's
token, so the shell may only mark the window as wanting attention);
`window_stop {pid}` → `{ok, error}` (`{"t": "stop"}` on the host's socket;
a terminal window has no host and is closed on the PC). The control
socket takes the same as `windows`, `show_session` and `window_stop`.

For that, a host's entry in `<state>/windows/<pid>.json` carries what its
tab's header shows (`workspace`, `title`, `goal`, `branch`, `model_label`,
`mode: "chat"`, `started` in ms) and now stays after Claude Code ended,
with `ended: true` and `exit_code`, until the host goes (the tab closed,
or its window gone): so an ended tab still open on the PC is still listed,
as ended. `n` may be a number or a string (older hosts).

A Mewo Session tab's prompt is only in its window, so the host's `mewo
ask` input carries `mewo_wait_for_phone: true` and `mewo ask` sends `ask`
with `wait: true`: with no phone connected the daemon keeps the request
instead of answering `no_devices`, and a phone that connects later gets
it with the pending requests. A hook from a terminal session sends
`wait: false` and returns at once as before, so its PC prompt shows.

Claude Code in its stream mode still runs the PermissionRequest hook of
`~/.claude/settings.json` beside the `can_use_tool` request, so each
prompt reached the phones twice (the hook's `mewo ask` and the host's).
The host now starts Claude Code with `MEWO_SESSION_HOST=1`, and `mewo
ask` run as a hook in that environment (without `mewo_wait_for_phone`)
prints nothing and asks nobody: the host's request is the only one.

On the phone, a question's card in the chat and the answer screen have a
copy button: every question with its header ("Question 2 of 3 · Auth"),
"(Choose one)" or "(Choose any)", and its numbered options with their
descriptions; a permission or a plan as its title, summary and detail.

**Show on the PC from a phone.** GNOME on Wayland lets a window come
forward only with an activation token from a click, which a phone's
`show_session` cannot give, so a minimized window stayed minimized. On a
Wayland desktop with XWayland and `wmctrl` or `xdotool`, the Mewo Session
window now runs through XWayland (`GDK_BACKEND=x11` for itself only) and
comes forward by a pager's activation of its own window (`wmctrl -i -a`,
else `xdotool windowactivate`): restored, raised and focused, with or
without a token, its session's tab in front. `MEWO_SESSION_WAYLAND=1`
keeps it on Wayland, where it stays sharp at a fractional scale and only
a click's token brings it forward.

A host's `mewo ask` that ends without an answer (the daemon restarted for
an update, or was down) is started again 5 seconds later while the prompt
is still open in the session, so the phones get it back; it stops once
the prompt is answered in a window, cancelled by Claude Code, or the
session ends.

# v3.5 — a waived gate, and a sign-off that is not one yet

A release record may waive a gate instead of signing it ("**Waived by the
CEO on 2026-10-21 …**" at the top of the UAT section, or a signature cell
that says "Not signed: UAT waived by …"). A gate section with a line that
starts with "Waived", or a signature cell that says waived, carries
`waived: true` and `waived_note` (the line, without its bold markers);
the flow passes a waived gate as it passes a signed one, so the feature
moves on and nobody is asked to sign it. The console shows WAIVED with
the note instead of SIGN and ASK; the phone shows it in green with the
note and no Sign button.

A signature cell that only says when or whether someone will sign
("After the post-staging check", "Pending", "Not signed", "TBD", a
`{placeholder}`) is no longer a signature, and a sign-off of staging, UAT
or production (Checklists I, J and K) counts as signed only with its Date
filled. Before, "After the post-staging check" in the CEO's cell read as
the CEO's name and marked a release signed.

# v3.6 — a VS Code prompt waits for the phone

A VS Code session's question or permission prompt now waits for a phone that
connects later, as a Mewo Session tab's prompt does (v3.4). Before, `mewo
ask` got `no_devices` in a few milliseconds whenever no phone was connected
at that moment, and the prompt never reached the app.

`mewo ask` sends `wait: true` when `CLAUDE_CODE_ENTRYPOINT` is
`claude-vscode`. This is safe because that session shows its prompt without
waiting for the hook (checked on extension 2.1.318: the `can_use_tool`
request goes out as the hook starts, and the session goes on after an answer
on the PC with the hook still running). The first answer wins, on either
side. A prompt answered on the PC leaves the phones through the transcript
watcher, as before.

Subagent prompts need their own watcher here, because the hook input has
`agent_id` but no `agent_transcript_path` and the daemon's session safety net
leaves them alone. Without it, a subagent prompt answered on the PC would stay
pending for up to 24 hours and keep its session "waiting". See the watcher
rules in v1.1.

Other sessions still get `no_devices`. A terminal session (`cli`) is unchanged
so nothing can hold up its prompt; `claude-desktop` was not checked; and an
`sdk-cli` session may have no one on screen to answer, so its hook must return.
Since v4.2 a console on screen keeps their prompts too, except those of a
headless session, whose entrypoint starts with `sdk-`. A terminal prompt
is not held up by that on Claude Code 2.1.358, which shows it beside the
running hook (see v4.2).

## The questions in Arabic on the phone (v3.7)

The phone's question card in the chat and the answer screen have a
translate button beside Copy, the same feature as the Mewo Session
window's: a panel with every question in plain Arabic, what it really
asks, each option's label and description in Arabic (with its English
label), the option to pick ("الأفضل") and why ("الاقتراح"). An option
tapped there is picked in the answer screen (toggled for a multiSelect
question; for one-pick questions it replaces an "Other" answer); nothing
is sent from the panel. "تم" closes it, under a count of the questions
answered. The chat card's button opens the answer screen with the panel
over it. The panel closes with the screen when the request is resolved.

phone → PC:

```json
{"type": "translate", "client_id": "…",
 "questions": [{"header": "Auth", "question": "…", "multiSelect": false,
                "options": [{"label": "…", "description": "…"}]}]}
```

PC → phone, once the translation is done (the connection keeps serving
other frames meanwhile):

```json
{"type": "translate_result", "client_id": "…", "ok": true,
 "questions": [{"question": "…", "explain": "…",
                "options": [{"label": "…", "description": "…"}],
                "best": [0], "why": "…"}]}
```

or `"ok": false` with `error`. The daemon runs the window's one-shot
Claude Code (Haiku, no settings, hooks, tools or saved session) with the
same instructions, for at most 120 seconds. The phone keeps one
translation per request and asks again only after a failure ("حاول مرة
أخرى"). A PC on an older daemon does not answer; the phone gives up after
130 seconds.

# v3.8 — the flow follows policy V1.5

The flow, its signers, its checklists and the prompts of its sessions follow
the TORCH Agentic Development Policy V1.5 (torch-product/Policy/). What
changed against v1.7–v2.4:

## The steps

Step 0 (the App Brief, once for each app), step 1, step 1b (the part
spec, up to its decided version), then steps 2 to 12. A feature carries,
besides `step` (the policy's number, 0..12) and `step_label`:

- `step_code`: `"0"`, `"1"`, `"1b"`, `"2"` … `"12"`; `step_index`: its
  place in that list of 14.
- `app_owner` (the PRD header's App owner), `brief`, `brief_signed`,
  `spec`, `spec_signed`, `spec_decided`, `spec_none` (`""`, `"no page"`
  when the part adds or changes no page, `"before V1.5"` when the PRD was
  signed with no spec, or the plan's Spec row says none), `estimates_done`,
  `aligned`, `design_track`.

A feature whose PRD was signed before V1.5 keeps its flow: no Brief gate,
no spec. A feature with a session plan is at the build whatever came
before.

## Signers

| Gate | Checklist | Signs |
|---|---|---|
| `brief` | M | Product lead |
| `prd` (PRD V1.0 with spec V1.0) | N | App owner |
| `handoff1` (design proven) | D part 1 | Builder, Reviewer |
| `handoff2` (handoff session) | D part 2 | Builder, Reviewer |
| `intake` | E | FE lead, BE lead |
| `staging` | I | Reviewer |
| `uat` | J | Reviewer |
| `production` | K | App owner |
| `light` | L | App owner, Tech lead |

There is no `plan` gate: a committed `SESSION_PLAN.md` ends step 8. The
CEO signs nothing in the flow. A record whose signature table still names
the old signers counts as signed once any of its tables is complete; a
signature from Mewo goes into the V1.5 roles (a blank old table is
rewritten, a partly signed one gets a V1.5 table beside it).

`role_names` is `CEO, Product lead, App owner, Builder, Reviewer, Design
lead, Tech lead, FE lead, BE lead`. A signature asked of the App owner
reaches the `context/roles.md` row "App owner", else the row whose name is
the PRD's app owner.

## Signing

- `sign {gate: "prd" | "spec"}`: after `handoff1` is signed (or for a part
  with no page, at the alignment review), the newest PRD draft becomes
  `…_PRD_V1.0.md` and the newest spec `…_SPEC_V1.0.md`, in one commit,
  each with status Signed and a changelog row naming the app owner. The
  Portfolio Decision Register is not written (it holds decisions only).
  Journal kind `prd`.
- `sign {gate: "brief"}`: the newest `{App}_Brief_V….md` becomes V1.0 (the
  product lead); the answer's `note` says to edit the Apps Catalog in the
  same session. Journal kind `brief`.
- `unsign {gate: "prd" | "brief"}` reverts Mewo's signing commit; a PRD
  V1.0 signed by hand is removed in one commit.
- `release {name}` writes the app owner into the changelog row; the
  Register gets no "Released on".
  When the PRD, or a newer version of it, already says "Released" in its
  header, no file changes (`already: true`). Autopilot, or a `name` left
  empty, never signs: the row carries the name, role and date of Checklist K
  in RELEASE.md. Autopilot holds the step (`auto` false, the reason in
  `detail`) when RELEASE.md names nobody, no PRD is found, torch-main is on
  another branch, or a person rolled the release back.

## Marks

An action of kind `mark` is a fact a person records; `gate` names it:
`spec_decided` (step 1b) or `aligned` (step 3). Nothing is signed.

`flow_set {feature, workspace, mark, on, track}` (phone frame and control
command) → `{ok, spec_decided, no_page, aligned_at, design_track}`. `mark`
is `spec_decided`, `no_page` (the part has no spec) or `aligned` (with the
design track the design lead picked); `on: false` clears it. Journal kind
`mark`; a rollback puts back what was there. `flow_set` without `mark` is
the autopilot switch as before.

## A step's session again

`flow_redo {code}`: `"0"` the Brief (app-brief skill), `"1"` the PRD
draft, `"1b"` the spec (spec-writer skill), `"2"`, `"4"`, `"7"`, `"8"`.
`step` alone is still read for an older client. An action carries `code`
beside `step`.

## The flow autopilot does not build

The flow autopilot (`flow_set {autopilot}`) does the flow's own steps (its
sessions before the build, asking for signatures, the export, the release
record) but never starts a planned build session: a `start` action has
`auto: false`. Sessions start from the build autopilot ("Build everything"
/ "Build with me", `build_set`) or from START.

## The build's check

The policy has no second reader since V1.2: the builder reads the whole
diff, runs Checklist F and the pull request template's "Before merging"
list, and merges. The build autopilot's review session does that check
for the builder (PASS or BLOCKED as before). `self_check` gained the line
"I merge this pull request myself; nobody else reads it".

# v3.9 — one translator, quicker and clearer

The frames do not change: `translate` → `translate_result`, each question
with `question`, `explain`, `options` (`label`, `description`), `best`, `why`.

- One translator for the phone and the Mewo Session window: the window runs
  `mewo translate` (the questions as a JSON list on stdin; `{"questions": [...]}`
  or `{"error": "..."}` on stdout).
- Each question goes to its own one-shot Claude Code (Opus), all at once, so
  several questions take as long as one.
- The daemon translates a question when it arrives and keeps the answer, so
  the phone's `translate` is answered at once; the window asks when the
  question card appears.
- The Arabic is simple, with Iraqi expressions; identifiers stay in English.
  `explain` gives the decision behind the question; an option's `description`
  says what picking it does; an option the original marks Recommended keeps
  that in its label. `best` is the translator's own choice and may be `[]`
  when there is not enough to recommend; `why` then says so.

# v4.0 — projects, and sessions in VS Code from the phone

## Projects

The phone's Sessions page has a Projects segment: the folders Claude Code
has sessions in on each PC, from its history (`~/.claude/projects/*/*.jsonl`,
or under `$CLAUDE_CONFIG_DIR`), newest first. A session belongs to the
folder it started in. Folders under `/tmp/`, the worktrees of "Build with
me" (`/.worktrees/`, shown under Windows and Features) and folders that no
longer exist are left out.

phone → PC: `{"type": "get_projects", "client_id": "…"}`

PC → phone:

```json
{"type": "projects_result", "client_id": "…", "ok": true,
 "projects": [{"cwd": "/home/me/torch-main", "name": "torch-main",
               "sessions": 14, "last_ts": 1765700000000,
               "trusted": true, "live": 1}]}
```

`trusted`: Claude Code trusts the folder (`~/.claude.json`,
`projects[<folder or a parent>].hasTrustDialogAccepted`), so a session can
start there without anyone at the PC. `live`: its sessions the daemon has
not seen end.

phone → PC: `{"type": "get_project_sessions", "client_id": "…", "cwd": "<folder>"}`

PC → phone:

```json
{"type": "project_sessions_result", "client_id": "…", "ok": true,
 "cwd": "…", "trusted": true,
 "sessions": [{"id": "<uuid>", "title": "…", "first_prompt": "…",
               "last_ts": 1765700000000, "state": "idle"}]}
```

At most 200, newest first. `title`: the daemon's title for a session it
keeps, else Claude Code's (`custom-title`, then `ai-title`), else the first
message (a phone message without Mewo's wrapping; at most 300 characters).
`state` is '' for a session the daemon does not keep. The daemon reads the
first 4 MB and the last 512 KB of each transcript and keeps what it read
until the file changes.

`get_chat` of a session the daemon does not keep is answered from its
transcript, with the session `ended`.

## Open a session in VS Code

phone → PC: `{"type": "open_on_pc", "client_id": "…", "session_id": "<uuid>"}`

PC → phone: `{"type": "open_on_pc_result", "client_id": "…", "ok": true|false, "error": "…"}`

The daemon opens the session's folder in VS Code (`code <folder>`, which
starts VS Code when it is closed, in its own systemd scope so a daemon
restart does not close it), waits for that folder's window in
`code --status` (up to 60 seconds), then hands VS Code the link
`vscode://anthropic.claude-code/open?session=<uuid>&windowId=<n>`, which the
Claude Code extension opens as a tab of that window. A Claude Desktop
session answers `ok: false`. It needs VS Code and its Claude Code extension
on the PC. The phone shows "Open in VS Code" in the chat of a closed session
and of an old one from the history; the session comes back to life there
when Claude Code has it open (SessionStart `resume`).

## New session (phone) in VS Code

`new_session` from the phone now opens the session in VS Code, not in a
Mewo Session window, and answers once the session has the first message
(up to 150 seconds; the phone waits 3 minutes):

```json
{"type": "new_session_result", "client_id": "…", "ok": true, "session_id": "<uuid>", "error": ""}
```

`cwd` empty means the home folder. The folder must exist and Claude Code
must trust it (else `ok: false` at once, with what to do). The daemon keeps
the message for the folder, opens VS Code there as above and hands it
`vscode://anthropic.claude-code/open?windowId=<n>`, a new Claude Code tab.
Its SessionStart hook (`mewo listen`, `startup`, run by
`CLAUDE_CODE_ENTRYPOINT=claude-vscode`) takes the oldest message kept for
its folder and gives it to Claude like any phone message; the session is in
the registry from then on, `working`, with the phone message in its chat.
The phone opens that chat. "Build with me", the console's New session and
the control socket's `new_session` still open Mewo Session windows.

## Hooks

`mewo install` adds `mewo listen` (async, `asyncRewake`) to SessionStart as
well as Stop. On SessionStart it does nothing unless the source is
`startup` or `clear` (a phone start, above) or `resume` (the session
listens for phone messages at once; an ended session becomes idle).

## The phone message in the editor

Claude Code shows a message from the phone as a "Stop hook feedback" line
in VS Code, without its text. The message now asks Claude to begin its
reply with the line `> 📱 From your phone: <the message, at most 200
characters, on one line>`, so it shows in the editor. The daemon takes
that line off Claude's reply in the phone's chat and its notification.

## Control socket

- `{"cmd": "vscode_session", "cwd": "…", "prompt": "…"}` → `{"ok", "session_id" | "error"}`: a new session in VS Code, as the phone's.
- `{"cmd": "vscode_open", "session_id": "…"}` → `{"ok", "error"}`.

# v4.1 — blank sessions are not sent

## Blank sessions are not sent

A session with no prompt and no reply yet that is not working (a blank
Claude tab, such as the one VS Code opens with a folder's window) is left
out of `sessions`, of the `session` pushes and of a project's running
count. It is sent once it has a prompt. A session started from the phone
counts as having one.

## A stopped or failed turn

Claude Code runs no Stop hook when the user stops a turn or the turn ends
on an API error (the connection dropped, a limit). When the transcript's
last line is such an end (`[Request interrupted by user…]`, or a reply
with `isApiErrorMessage`) and it is newer than the session's last hook,
a working or waiting session becomes idle; an API error becomes its
`last_text`. It is not listening (the listen hook starts on Stop): a
phone message to it is refused until the next turn in the editor.

# v4.2 — answering prompts in the console

The console answers the prompts it lists under "Needs you": a permission
prompt, an `AskUserQuestion` question, an `ExitPlanMode` plan approval.
Before, those cards were read-only and the answer was given in the session
or on a phone. The first answer wins, as between two phones (v1.1). A
console answer resolves the request with `by: "pc"`, which the phones
already show as "Answered on the PC": the phone app does not change.

## The `answer` command

Control socket, from the page through its `daemon(req)` bridge:

```json
{"cmd": "answer", "request_id": "<id>", "answer": {Answer}}
```

`{Answer}` is one of v1.1's. With `"pc_id": "<a paired PC's pc_id>"` the
request is that PC's (see "A paired PC's prompt" below); with this PC's
own `pc_id` or none it is this PC's. Replies:

- `{"ok": true}`: the request is resolved and its `mewo ask` has the
  answer.
- `{"ok": false, "error": "gone", "by": "phone" | "pc" | "timeout"}`: the
  request is not pending. `by` says who resolved it first, and is `pc`
  for a request the daemon does not know.
- `{"ok": false, "error": "bad_answer", "detail": "<sentence>"}`: the
  answer does not fit the request. The request stays pending.

A daemon from before v4.2 replies `unknown_cmd` to an `answer` for one of
this PC's own requests. An older daemon on a hub does not refuse an
`answer` with a paired PC's `pc_id`: its v2.0 catch-all forwards the
command to that PC as a phone's `answer` frame, without `from`. The peer
applies the answer unchecked, resolves with `by: "phone"` and sends no
reply. The page gets a timeout there, not `unknown_cmd`, and the answer
has been applied all the same.

Both allow-lists of the page's commands carry `answer`: the Mac app's and
`mewo dashboard`'s (`POST /api/daemon`). An older one of either replies
`not a console command`.

## The check

A console answer is checked against the request before anything is
resolved, and what `mewo ask` gets is built again from it, so a field the
check does not know is dropped:

- permission: `{"action": "allow"}`; `{"action": "allow_always"}` only
  when the request has `can_allow_always`; `{"action": "deny"}` with an
  optional `message`, trimmed. A missing or blank message becomes "Denied
  in the Mewo console".
- plan: `{"action": "approve"}`; `{"action": "reject"}` with an optional
  `message`, trimmed. A missing or blank message becomes "Plan rejected in
  the Mewo console".
- question: `{"answers": {...}}` with one key per question of the request,
  its full question text, and no other key. Each value is a string that is
  not blank; it is delivered trimmed. An `action` is refused, and so is
  any answer to a request that has no question with a text.

Any other kind or action is refused. A refused answer is `bad_answer`
and resolves nothing. The two messages are set here because `mewo ask`
would otherwise say "Denied from phone (Mewo on Fire)". A phone's
`answer` frame is not checked and behaves as before.

## A console on screen

`{"cmd": "requests", "console": true}` is `requests`, and it also tells
the daemon that a console is on screen now. The daemon takes that as true
for 20 seconds after the last one.

- The Mac app sends `console: true` only while its window can be seen: not
  minimised, hidden, on another Space or covered by other windows (the
  window's occlusion state). Its poll sends it every 2 seconds, and plain
  `requests` otherwise. A timer of its own sends it every 5 seconds as
  well, in the common run-loop modes and on a queue of its own. The poll's
  timer stands still while a `confirm()` or `alert()` of the page is up,
  and its queue waits behind a slow command of the page, so the poll alone
  would let the 20 seconds pass with the window in front of you.
- `mewo dashboard` sends it only for a state the page asked for as `GET
  /api/state?seen=1`, which the page does only while
  `document.visibilityState` is `visible`. `seen=1` counts only from the
  dashboard's own page: `Host` names `127.0.0.1`, `localhost` or `[::1]`,
  `Sec-Fetch-Site` is absent, `same-origin` or `none`, and `Origin` is
  absent or this page's own (`http://` and that `Host`, port included).
  Any other request gets the state, and the daemon is not told that a
  console is on screen.

"On screen" is not the same everywhere. The Mac app notices a window that
other windows cover. The Linux console (GTK 3, WebKitGTK) reports only a
closed or minimised window, so there a console that is covered still
counts as on screen. In a browser it is what the browser reports: a hidden
tab always, a covered window only in a browser that looks for it.

`mewo ask` adds `"entrypoint": "<CLAUDE_CODE_ENTRYPOINT, or empty>"` to
its `ask`. The daemon keeps a request when one of these holds, and
answers `no_devices` at once when none does:

- a phone is connected;
- the ask has `wait: true` (v3.4, v3.6);
- a console is on screen and `entrypoint` does not start with `sdk-`.

Before, only the first two counted, so with no phone connected a terminal
session's prompt never reached the console. A headless session stays out
for the reason in v3.6, its hook must return: `sdk-cli` is `claude -p`,
`sdk-ts` and `sdk-py` are the Agent SDKs.

### Giving a prompt back

On Claude Code 2.1.358 a terminal session shows its own prompt beside the
running hook, so keeping a prompt for the console does not hold up the
terminal there. The daemon log shows it: the session's `needs_input`
notification arrives while the request is pending, and an answer in the
terminal ends the hook (`resolved by pc (hook exited)`).

A Claude Code that shows its prompt only once the hook returns would wait
for a console that has gone. So a request kept for the console alone (no
phone connected and no `wait` when it arrived) is given back. Every 5
seconds the daemon looks at such a request: when no phone is connected
and no console is on screen, it resolves the request (`by: "pc"`) and its
`mewo ask` gets `{"ok": false, "error": "no_devices"}` and prints nothing.
That is within about 25 seconds of the console going off screen: a Mac
window that is closed, minimised, hidden or covered, a Linux console or a
browser page that is closed, minimised or in a hidden tab (or covered, in
a browser that reports it).

What follows depends on whether the prompt is up in the session already.
While a request is pending, the session's own `needs_input` is dropped
(v1.1). When one was dropped for this request, Claude Code has shown its
prompt beside the hook: the daemon stores and sends that `needs_input`
event as it gives the request back, and the session stays `waiting`, so
nothing is lost. When none was, the session leaves `waiting` as before,
Claude Code shows its prompt once the hook has returned, and its
notification follows.

## A paired PC's prompt

A hub's console lists its peers' prompts too (the `requests` of each
entry of `peers`). An `answer` with a peer's `pc_id` is checked on the hub
against its copy of that request (`gone` when it has none, with the `by`
of that peer's `resolved` when the hub saw one, else `pc`; `bad_answer` as
above), then goes over the hub's link to that peer as a phone's `answer`
frame with two more fields:

```json
{"type": "answer", "request_id": "<id>", "answer": {Answer},
 "from": "console", "client_id": "hub-…"}
```

A peer that reads `from: "console"` checks the answer itself and resolves
with `by: "pc"`. When the frame has a `client_id` it replies on that
connection:

```json
{"type": "answer_result", "client_id": "hub-…", "ok": true}
```

or `"ok": false` with `"error": "gone", "by": "<who>"`, or with `"error":
"bad_answer", "detail": "<sentence>"`. That is the hub's reply to the
page.

A peer on an older daemon takes the frame as a phone's: it applies the
answer, sends no `answer_result`, and its phones read "Answered from a
phone". So the hub also takes the request leaving that peer's list (the
peer's `resolved` broadcast) as `{"ok": true}`, and looks about every
200 ms. A `resolved` that says `pc` or `timeout` was not this answer: the
reply is `gone` with that `by`. A peer that has neither acknowledged nor
resolved within 6 seconds gives `{"ok": false, "error": "<name> has not
confirmed the answer yet. It may still apply."}`: the frame went out, so
the request may still be resolved by it. A peer whose link is
down gives `{"ok": false, "error": "<name> is not connected"}` at once,
and a `pc_id` that is neither this PC's nor a paired PC's gives `{"ok":
false, "error": "That PC is not paired with this one"}`.

## What the page shows

Every card under "Needs you" in Activity, and the same card in its
session's view, has its controls:

- permission: the tool and the detail (else the summary); **Allow**,
  **Always allow** when `can_allow_always`, **Deny**; an optional "Reason
  for Claude", which Deny sends as `message`.
- plan: the plan as `detail` carries it, cut at 4000 characters (v1.1),
  with a note on the card when it was cut; **Approve plan**, **Reject**;
  an optional "Feedback for Claude", which Reject sends as `message`.
- question: every question with its header, "Pick one" or "Select all
  that apply", its options (label and description) and a "Something
  else…" field. Each question gets one value. Single-select: the picked
  label or the typed text (picking clears the text, typing clears the
  pick). Multi-select: the picked labels in option order, then the typed
  text, joined with ", ". A request with exactly one single-select
  question is sent when an option is clicked; any other has **Send**,
  enabled once every question has a value. A question request without
  questions reads "Answer this one in the session."

`message` is left out when blank. On `ok` the card leaves at once
("Answer sent"). On `gone` it leaves too: "Already answered on a phone",
"The request expired" for `timeout`, else "Already answered on the PC".
On any other error it stays and shows the error: the `detail` of
`bad_answer`, "This needs a newer daemon. Run mewo install." for
`unknown_cmd`, "This needs a newer Mewo Console. Install it again." for
`not a console command`. A half-filled answer is kept while its request
is pending, whatever the page redraws.

A click on an answering control is ignored for 500 ms after the cards
changed place, so a card that moves under the pointer is not answered by
mistake.

A button on the toolbar counts the pending prompts ("N need you") and
opens Activity, where their cards are.

The Mac app's Dock icon carries the number of pending prompts, this PC's
and its peers', as its badge. When that number rises while another app is
in front, the icon asks for attention once.

`mewo test-ask [question|plan]` sends a test permission prompt, or a test
question or plan approval, through the same path as the hook, to try the
cards. `mewo help` lists it.

# v4.3 — messages to send

A session often ends with "tell Ahmed that …". Those messages are now one
list across sessions, by the person they are for ("To send" on the phone and
in the console).

## The marker

`mewo context` (below) asks Claude to write each message the user has to
send to another person in a fenced code block of its own, under one line:

````text
[send]: # "Ahmed Ali | WhatsApp"

```
Hi Ahmed, the PRD is ready for your review.
```
````

The part after `|` is the channel and may be missing. Like `[next]: #`
(v1.5) it is a Markdown link reference definition, which no renderer
displays. The daemon takes the line out of every assistant text (transcript
items and the `stop` event's message) and leaves the message in it. Read as
the message, in this order: the block a marker stands right under, when no
other marker took it and no block follows the marker; the fenced block after
the marker, also with one line ending in `:` between them; the block quote;
the paragraph. A marker inside a code fence is ordinary text. At most 20
messages a reply; the name is cut at 80 characters, the channel at 40, the
text at 8000.

It is on unless `config.json` has `"outbox_off": true` (`mewo outbox off|on`;
the hooks read it on every prompt, no restart). The setting only stops the
request to Claude: a marker in a reply is listed either way.

## `mewo context`

A second `UserPromptSubmit` hook, not async, timeout 10 s:

```json
"UserPromptSubmit": [
  {"hooks": [{"type": "command", "command": "<bin> hook", "async": true}]},
  {"hooks": [{"type": "command", "command": "<bin> context", "timeout": 10}]}
]
```

It prints `hookSpecificOutput.additionalContext` with the requests that are
on, this one and the suggestions of v1.5, or nothing. It never contacts the
daemon and always exits 0. It is a hook of its own because Claude Code does
not hand the output of an async hook to the prompt that ran it. `mewo hook`
prints nothing for `UserPromptSubmit` any more. A PC gets the hook from
`mewo install`. `listen` adds the same requests to a message from the phone.

## OutboxItem

```json
{"id": "9f2c0a41d7e85b36", "session_id": "…", "session_title": "Checkout fix",
 "project": "shop", "to": "Ahmed Ali", "via": "WhatsApp", "text": "Hi Ahmed, …",
 "ts": 1790000000000, "sent_at": 1790000500000}
```

`session_title`, `project`, `via` and `sent_at` are left out when empty;
without `sent_at` it is still to send. `ts` is when Claude wrote it. `id` is
the first 16 hex characters of SHA-256 over session id, NUL, the name in
lower case with single spaces, NUL, text: the same message read again from
its transcript is the same item, also once it is sent or removed. Clients
group by that form of the name.

The list is `~/.local/state/mewo-on-fire/outbox.json` (mode 600), at most
1000 items. A removed item stays in the file as a tombstone (`"removed":
true`), so that the next reading of the transcript does not bring it back.
Sent and removed items go 90 days after Claude last wrote them or they were
marked sent, whichever is later; items still to send do not age.

## Frames

| Phone → PC | Reply |
|---|---|
| `{"type":"get_outbox","client_id"}` | `{"type":"outbox_result","client_id","ok":true,"items":[OutboxItem]}` |
| `{"type":"outbox_set","client_id","id","sent":true}` | `{"type":"outbox_set_result","client_id","ok":true,"item":{OutboxItem}}` |
| `{"type":"outbox_remove","client_id","id"}` | `{"type":"outbox_remove_result","client_id","ok":true}` |

`items` is newest first and holds at most 400,000 bytes; when there is more,
sent items are left out before unsent ones, and older before newer. Errors:
`not_found` (no such item, or it was removed) and `bad_request` (`sent` is
not a boolean).

Every change goes to all connected phones as `{"type":"outbox_item",
"item":{OutboxItem}}`; a removal has `"removed": true` in the item. A phone
that fell behind the live stream gets the unsent items again, newest 100.
A PC on an older daemon does not answer `get_outbox`.

## Console and paired PCs

The control socket has `outbox` (`{"ok":true,"items":[…]}`), `outbox_set`
and `outbox_remove`, with the fields and errors above; `mewo outbox` prints
the unsent ones. The console's state carries `outbox`, and each entry of its
`peers` one too: the hub asks a peer with `get_outbox` (`client_id`
`hub-outbox`) when the link comes up and follows its `outbox_item`s. With a
peer's `pc_id` the two commands go over the link to that PC; the reply is the
peer's frame, so it also has `type` and `client_id`.

# v4.4 — how a session came to rest

A session at rest was "Finished" or "Closed", whatever had happened. It
now says which.

## `outcome`

A session (`sessions`, `session`, `project_sessions_result`, `live` of a
plan session) may carry `outcome`, beside its unchanged `state`. It is
left out when the session came to rest in order, and always while
`working` or `waiting`:

| `outcome` | with `idle` | with `ended` | shown as |
| --- | --- | --- | --- |
| `failed` | the turn ended on an error (`last_text`) | and the session ended | Failed |
| `stopped` | Esc or Ctrl+C while Claude worked | left with Ctrl+C, Ctrl+D or /exit | Stopped |
| `gone` | | the process went without a word while at work: a crash, a kill | Closed, with a line that says so |
| `restart` | | the computer restarted while it was at work | Closed, with a line that says so |
| `tidied` (v4.17) | | Mewo closed its window ("Close finished windows") | Closed, with a line that says so |

A window that was closed is `ended` with no `outcome`. Claude Code gives
Ctrl+C, Ctrl+D and /exit one reason (`prompt_input_exit`), so they are not
told apart. The next prompt clears `outcome`. An app or a console from
before v4.4 ignores the field and shows Finished or Closed as it did.

## Events

- An error: `needs_input` with `detail: "error"` and `message: "Stopped on
  an error: …"`, when it is less than ten minutes old, at most every two
  minutes a session. The `idle_prompt` that Claude Code sends a minute
  later is dropped, and the session goes on showing that it failed.
- A crash at work: `session_end` with `detail: "gone"`.
- `session_end` from the hook carries its reason in words as `message`.

The transcripts are read every 15 seconds also with no phone connected, so
these are not missed.

## Sessions beside their processes

Claude Code keeps `~/.claude/sessions/<pid>.json` (`sessionId`, `status`,
`statusUpdatedAt`, `procStart`) while it runs, removes it when it ends in order and leaves it
when it is killed. Every 15 seconds the daemon compares:

- A session that a running process once held and none holds for 10 seconds
  is `ended`: `gone` when it was at work, else as it was. One that no
  process was ever seen for is left alone.
- A session `ended` for more than a minute that a running process holds is
  open again, in the state Claude Code gives.
- A session `working` whose process has been `idle` for 10 seconds, since
  after its last hook, is `idle`: `stopped` when nothing of Claude's
  follows the last prompt in the transcript (Ctrl+C before the first word
  leaves no line there), else in order (its Stop hook was lost).

The restart of the computer is told by `kern.bootsessionuuid` on macOS.
`kern.boottime`, used before, moves whenever macOS sets the clock, so a
restart of the daemon alone closed running sessions. A build session that
was waiting for you when its process went is run again like one that was
working.

## Control socket

`send` to a session that failed or was stopped is refused with that as its
`reason` (it listens again after its next turn on the PC).

# v4.5 — how each build session ended

The console's Reports tab shows the closing report of every session that
Build Autopilot started, also after its window is closed.

## Control socket

`{"cmd": "reports"}` answers (also `mewo reports`, on the console's list of
allowed commands, on this PC only):

```json
{"ok": true, "reports": [{"id": "/…/torch-main|contact-center/contacts-and-setup|7|1798560000000",
  "kind": "session", "workspace": "/…/torch-main",
  "feature": "contact-center/contacts-and-setup", "n": 7,
  "started": 1798560000000, "status": "idle",
  "report": {"text": "Session 7 merged: …", "ts": 1798563600000},
  "before": [], "after": [], "error": "", "last_ts": 1798563600000}]}
```

- One item per run of a plan session (`kind: "session"`) and one per check
  of its pull request (`kind: "review"`). `status` is `busy`, `waiting`,
  `idle` or `ended`; `report` is `null` until there is one.
- `before` and `after` are the other long replies around the report; `error`
  is what broke the session off.
- The text is what Claude wrote. It can quote anything: a client escapes it.
- What was read is kept in `~/.local/state/mewo-on-fire/reports.json`, so a
  report stays when Claude Code removes the transcript.

The console sorts the parts of the reports by what their headings mean (not
verified, open questions, differs from the design or plan, still to do or
pass on, for release day, worth knowing) and lists each kind across all
sessions. That is done in the page; the answer carries the whole text.

# v4.6 — carrying on after the internet dropped

Claude Code tries a request again for a few minutes. When the connection is
away for longer, the turn ends on an API error and the session waits for a
message. With `auto_continue` in `config.json` (off unless ticked: **Carry on
after internet drops** in the console, or `mewo auto-continue on`), Mewo
waits for the internet and tells the session to carry on. Off, nothing is
done by itself; the session can still be woken by hand (v4.8).

## Which errors

A lost connection: `apiError: "connection_failed"` in the transcript, or a
text such as "Connection lost", "Connection refused", "Request timed out".
Not a limit, the sign-in, a certificate, a network that wants a sign-in, or
a turn the user stopped.

## A session with a window

`mewo install` adds `mewo listen` (async, `asyncRewake`) to `StopFailure`,
which Claude Code runs in place of `Stop` when a turn ends on an error. It
sends `listen` with `"failed": true`, taken also with the option off since
v4.8 (before, it was refused with `"error": "off"`). Queued phone messages stay queued. Every 5
seconds, while such a session waits, the daemon opens a connection to
Claude's server (nothing is sent). After two in a row it answers the
`listen` with `{"ok": true, "carry_on": true}`, and the hook wakes Claude
with a message that says it is automatic and answers no open question.

Claude Code's documentation says that the exit code of a StopFailure hook is
ignored; with `asyncRewake` it does wake the session (seen with 2.1.358). If
a later version stops doing so, the session goes on showing Failed and the
phones are told after a minute.

The first try comes 10 seconds after the error at the earliest, the next
ones after 60 and 180. A try counts when no tool ran to its end since; after
three in a row, or ten in all, the phones are told (`needs_input`, `detail:
"error"`) and nothing more is tried. A prompt of the user's, a phone message or a finished
turn starts the count over.

A phone message to a session that waits like this, or that was given up, is
delivered: it wakes the session.

Only an error that was seen to happen is taken up, not one found in an old
transcript; the count is kept in `sessions.json`, so a restart of the daemon
does not start it over. A session that ends while it waits is told about after
20 seconds, unless you ended it yourself. The hook does nothing in a
`claude -p` or Agent SDK session (`CLAUDE_CODE_ENTRYPOINT` `sdk-…`), except
Mewo Session's chat, which sets `MEWO_CHAT`.

Claude Code before 2.1.78 does not know `StopFailure` and would ignore the
whole settings file: `mewo install` leaves the hook out there and says so.

## A headless run

`claude -p` ends with the error. With the option on when the run starts, it
is started through `mewo headless <session id> <claude> <prompt> …`, which
waits in the same way and then runs `claude -p --resume <session id>`. The
pid of the run is that process from start to end, so the build autopilot
counts one attempt, and stopping the run stops Claude Code. It tells the
daemon with `{"cmd": "reconnect", "session_id", "phase": "waiting" |
"gave_up" | "off" | "failed" | "stopped"}`, `waiting` again every 30 seconds.
One that is silent for three minutes counts as killed, and the phones are told.
While a run waits, the build autopilot starts no second run or reviewer for
its session.

## On the wire

- A session may carry `retrying: true`, only beside `outcome: "failed"`:
  Mewo tells it to carry on. The phones hear of the error only when that is
  given up. An app from before ignores the field and shows Failed.
- `status` carries `auto_continue`. Control command `{"cmd":
  "auto_continue", "on"?: bool}` → `{"ok", "on"}`; without `on` it only asks.

# v4.7 — a waiting prompt survives a restart of the daemon

The daemon keeps waiting requests in memory only, and `mewo ask` took a closed
connection for "no answer". So a restart (`mewo install`, a crash) dropped
every waiting prompt from the phones and the console, while it was still open
in its session.

When the daemon goes away while it has the prompt (the connection closes
without a reply), `mewo ask` now asks again, every second for up to 60
seconds, with `"again": true` in its `ask`. In that time `no_devices` is not
the last word either: just after a restart the phones and the console are not
back yet. A daemon that held the prompt for 5 seconds or more starts the 60
seconds over. After three connections in a row that were dropped sooner,
`mewo ask` stops: a daemon that falls over the prompt must not send it again
and again.

- The request has a new `id` and `ts`, and phones announce it as a new one. An
  answer to the old `id` gets `resolved`.
- A daemon that was not running when the prompt came is not waited for, as before.
- A prompt answered on the PC meanwhile ends `mewo ask` through the transcript
  watcher, so it is not asked again.
- A request with `again: true` that is given back (v4.2) leaves its session
  `waiting`: the prompt is open on the PC, and the `needs_input` that told of it
  went to the daemon before.
- A `mewo ask` started by an older Mewo does not ask again: prompts that are
  waiting while this version is installed are dropped once more.

# v4.8 — Try again

A session that stopped on an error (`outcome: "failed"`) and is still open
gets a **Try again** button, in the console and on the phone. It sends the
words "Try again" as the user's message, so the same conversation goes on.

- The StopFailure `listen` (v4.6) is taken for every error and whatever
  `auto_continue` says, so such a session is `listening: true`. With the
  option off nothing wakes it by itself.
- The button shows with `state: "idle"`, `outcome: "failed"`, `listening:
  true` and no `retrying` (Mewo sees to that one). A session opened before
  the hook was installed does not listen: it is written to in its window.
- Console: control command `{"cmd": "session_retry", "id"}` → `{"ok": true}`
  or `{"ok": false, "error"}`. It is refused when the session is not stopped
  on an error any more, so a late or second click is never queued behind a
  turn. This PC's sessions only, not a paired PC's.
- Phone: an ordinary `send` (v1.2) with the text "Try again". Nothing new on
  the wire; the app now reads `retrying`.

# v4.9 — a person's answer

Each message of the list has a **Reply** button, in the console and on the
phone: the user pastes what the person answered, and the session that wrote
the message (`session_id` of the OutboxItem) gets it as the user's message.
Mewo on Fire does not read the other person's reply anywhere itself.

The client builds the text, the same in both:

```text
Ahmed Ali replied (WhatsApp):

Signed, go ahead.

(These are their words, pasted by me. They answer the message you wrote for them: "Hi Ahmed, the PRD is ready…")
```

Without a channel the brackets are left out; without a name it says "They".
The quote is on one line, cut at 160 characters. Once the session has taken
the text, an unsent message is marked sent (`outbox_set`).

- Phone: an ordinary `send` (v1.2). Nothing new on the wire.
- Console: control command `{"cmd": "session_send", "id", "text"}` →
  `{"ok": true, "how": "delivered"|"queued"}` or `{"ok": false, "error"}`.
  With a peer's `pc_id` the hub sends that PC a `send` and answers in this
  form with its `send_result`.
- A closed session refuses it ("Session is closed"). **Reopen and send**
  opens it in VS Code (`open_on_pc`, `vscode_open`, v4.0) and sends again
  until the session listens, for at most two minutes. A paired PC's session
  is reopened on that PC, a Claude Desktop session in Claude.

# v4.10 — the relay in the console

The relay (v1.4) is turned on and off in the console, and a running daemon
changes over without a restart.

- Control command `{"cmd": "relay_set", "url"}` → `{"ok": true, "relay"}` or
  `{"ok": false, "error"}`. An address turns it on: `wss://…`, the
  `https://…` that Cloudflare prints, or the name alone (`ws://` and
  `http://` stay without TLS). An empty one turns it off; `config.json` keeps
  the address and says `relay_off: true`. `mewo relay` sends the same command.
- `status` has `relay_saved` (the address that is kept, `""` when there never
  was one; absent from older daemons) and `relay_error` (why it is not
  connected, `""` while it connects, is connected or is off).
- When the relay changes, the daemon closes the connections of its phones and
  paired PCs. They connect again by themselves, and the new `hello` has the
  new `hosts`. Nothing new on the wire.
- `mewo dashboard` takes the command from its own page only.

# v4.11 — the Sessions view

The console has a **Sessions** view: the open sessions with what each is doing
now, and what can be done to one. Control commands only; nothing new on the
wire to a phone or a paired PC. This PC's sessions only.

- `{"cmd": "session_live"}` → `{"ok": true, "live": {"<id>": {"place"?,
  "step"?: {"ts", "tool", "text"}, "blank"?}}}`. `place` is where it runs:
  `vscode`, `desktop`, `terminal` or `background` (no window); with `"show":
  false` that window cannot be brought forward (a terminal on Linux). `step` is the
  last thing it did in this turn. `blank`: opened, nothing asked yet. The page
  asks every three seconds while the view is open.
- `{"cmd": "session_open", "id"}` → `{"ok": true, "place"}`: brings its window
  forward (the VS Code tab, or the terminal window). Refused for one without a
  window and for one that has ended.
- `{"cmd": "session_cancel", "id", "seen"?}` ends it, as closing its window
  does (SIGTERM). Without `seen`, or when a doubt is new since, nothing is done
  and the answer is `{"ok": true, "ask": true, "doubts": [text]}`: the page
  shows them and sends them back as `seen`. Then `{"ok": true, "cancelled":
  true}`; the session is `ended` with the outcome `stopped`. A session of a
  plan is put in `build_hold`: the autopilot does not start it again, and (new)
  neither checks nor merges the pull request of a held session; a check that
  runs is ended with it. Starting it by hand takes it out, and so does
  `{"cmd": "build_set", …, "unhold": n}` (**Give back to autopilot**), which
  changes nothing else about the build. The held ones are in a feature's
  `flow.build.hold`. It stays held when it did not end within ten seconds.
- `{"cmd": "session_resume", "id", "retry"?}`: a session that has ended goes on
  in a new terminal window (`claude --resume`), in the same conversation and
  with Claude Code's ordinary permissions. With `retry` it is told "Try again".
  Refused while it is open, or while Mewo or the autopilot restarts it itself.
  A plan session's run goes on under the new pid.
- `chat` (v1.2) is now also open to the page.
- The page's server answers a POST only to its own page (403 to others): until
  now another website open in the same browser could send commands to it.
  What a session published (`/artifact/`) is served with a sandbox policy, and
  the Mac app listens to its main frame only, so its scripts cannot either.

# v4.12 — a question explained by a new session

- Control command `{"cmd": "session_explain", "id", "text"}` → `{"ok": true}`
  or `{"ok": false, "error"}`. A new Claude Code session opens in a terminal
  window, in the folder of session `id`, checks the latest changes there and
  explains `text`: what the session asks with its options, or its last reply
  (cut at 12000 characters). Mewo writes the first message around it.
- It has no tools to edit files (`--disallowedTools`) and Claude Code's
  ordinary permissions. The session that asks is not told or answered.
- Mewo knows it by the start of its first message and counts it to the
  feature, never to a plan session: the autopilot leaves it alone.
- This PC's sessions only. Console only; nothing new on the wire (the phone: v4.16).

# v4.13 — a session that waits for its agents is at work

- Claude can start agents in the background, end its reply and go on when they
  report. The Stop hook lists what still runs (`background_tasks`). While a
  subagent or a workflow is among it, the session stays `working` and carries
  `agents`: how many it waits for (left out when 0). Background shell commands
  do not count: a dev server never ends.
- Such a reply makes no `stop` event, and the "waiting for your input" note
  that may follow makes no `needs_input` event. The reply that ends with no
  agents running does, as before.
- Agents that have written nothing for 30 minutes are not waited for any more:
  the session is `idle`, with a `stop` event. They were stopped by hand, or
  died.
- An app from before ignores `agents` and shows Working. A Claude Code that
  does not send `background_tasks` works as before.

# v4.14 — less for the phone to fetch

- `get_features` from a phone may carry `have`: the `rev` of the list it has.
  `features` carries `rev`, a mark of its content (without `work` and `peers`,
  which change by themselves). When they are equal the PC answers
  `features {ok: true, same: true, rev, work}` and the phone keeps its list.
- For a phone, a plan session comes without `load_first`, and its `prompt` is
  cut to the first character: empty still means "no prompt". A PC that asks as
  a hub (`client_id` starting with `hub-`) gets everything, and no `rev`.
- `get_prs` is answered when GitHub has answered; other frames are served
  meanwhile, so `prs` may come after replies to later frames.
- An app from before sends no `have` and gets the list each time. A daemon
  from before sends no `rev`, so the app sends no `have`.
- The app asks for features, windows, projects and pull requests again only
  while the screen that shows them is in front.

# v4.15 — writing to a session from the Sessions view

Console only, this PC's sessions only; nothing new on the wire to a phone or
a paired PC.

- `{"cmd": "session_commands", "id"}` → `{"ok": true, "commands": [{"name",
  "about", "hint"?, "aliases"?, "window"?}]}`: what can be typed after "/" in
  the session. Claude Code itself is asked, started in the session's folder
  with hooks off (`initialize`; no message, nothing saved), and the answer is
  kept for ten minutes. A message wakes Claude as a hook's note, so Claude runs
  a command with its Skill tool. `window`: one of Claude Code's own that only
  works where it is typed (`/compact`, `/model`…); the page does not send it.
- A message, from the console or a phone, that is a command with
  `disable-model-invocation` goes to Claude with a note: the user typed it, and
  which file to follow. As every note it starts with `\n\n(Mewo on Fire`, and
  neither the chat nor the echo line shows it.
- `{"cmd": "session_aside", "id", "text", "after"?}` → `{"ok": true, "n"}`: a
  side question. A copy of the conversation answers (`claude -p --resume
  --fork-session --no-session-persistence`): the session is not told and its
  transcript is not touched. The copy has Read, Grep and Glob only, no MCP
  servers and no hooks, so it is never listed as a session. `after` goes on
  from side question `n`. At most three at once, five minutes each.
- `{"cmd": "session_asides", "id"}` → `{"ok": true, "asides": [{"n", "ts",
  "turns": [{"q", "a", "state", "error"}]}]}`, `state` being `working` (`a`
  grows), `done`, `failed` or `stopped`. Kept in memory: a restart of the
  daemon forgets them.
- `{"cmd": "session_aside_stop", "n", "remove"?}` stops an answer; with
  `remove` it leaves the list too.
- Quoting (as from the phone, v1.3) and the text size are the page's own.

# v4.16 — a question explained by a new session, from the phone

- Phone → PC: `{"type": "explain", "client_id", "session_id", "text"}`. The
  same as `session_explain` (v4.12): the window opens on the PC.
- PC → phone: `{"type": "explain_result", "client_id", "ok", "session_id",
  "error"?}`. `session_id` is the new session, whose chat the phone opens. The
  PC answers when it knows that session, up to 20 seconds after the window
  opened; `""` when it had not reported by then. Other frames are served
  meanwhile.
- `session_explain` answers with `session_id` too: Mewo chooses the id
  (`claude --session-id`).
- A daemon from before says nothing: the app gives up after 60 seconds and
  says that the PC may need an update.

# v4.17 — a window that waits for you stays open

"Close finished windows" closed merged sessions whose report still had points
under "Waiting for you", and the Reports tab listed them as finished.

- A build session waits for the user when its last reply with a part "Waiting
  for you" says anything there but "Nothing". A reply without that part changes
  nothing. Its window stays open until the session gives its report again with
  "Nothing" there, or the user settles it.
- `reports`: each item also has `session_id`, `waits` (as above, and not
  settled) and `settled`. The page lists one that waits under "Not finished".
- `{"cmd": "report_settled", "id", "on"?}` → `{"ok": true}`: the user has dealt
  with it (`on: false`: not after all). `id` as in `reports`. A later report
  that leaves something waits again.
- `outcome: "tidied"` with `ended`, and `session_end` with `detail: "tidied"`:
  Mewo closed the window, not the user.
- The worktree of a merged session is removed only when no session is open in
  it. `session_resume` makes it again when it is gone.

# v4.18 — Mewo says what it waits for

After an update macOS asks again whether mewo may use Documents or Downloads.
Until the user answered, every thread that looked into a project hung, and the
daemon soon answered nobody and restarted over and over.

- One thread goes into those folders first. Until it is through, nothing else
  of the daemon does, and the watchdog does not restart it.
- `status`: `needs`, what the user has to do on this computer before Mewo can
  work ("Click Allow on your Mac. …"), or `""`. The console shows it over every
  view, `mewo status` prints it, and the phones get it as a `warning` with
  `detail: "folder_access"`.
- `features` meanwhile answers `{"ok": false, "error"}` with the same words.
- A session of a plan that could start but has no prompt is named: a `warning`
  once while the build is on (again when it is turned on again), and in the
  console's build panel and session list.
- A Status cell such as `**Blocked** (question 4)` counts as blocked: only
  "Blocked" without the asterisks did.
- `vscode_open` and `open_on_pc` make the worktree of a merged session again
  when it is gone, as `session_resume` does (v4.17).

# v4.19 — The right VS Code window

`code --status` leaves out the number of each window whose pid is lower than
VS Code's own: every new window, once the pids of a Mac have started again
from the bottom. "Reopen and send" then waited a minute, and the link without a
`windowId` opened its tab in whatever window was used last.

- The number of a folder's window comes from VS Code's logs
  (`logs/<start>/window<n>`), by the folder's whole path; then from
  `code --status`. Whether the window is open: from the titles there, which are
  complete.
- Without a number the folder's window comes forward again right before the link.

# v4.20 — A second release beside the first

- A Status cell that begins with "On hold" (`**On hold** (question 103)`)
  counts as blocked: `effective: "blocked"`, `note: "On hold in the plan"`.
  Nothing starts it, `start_session` neither (`{"ok": false, "error"}`), and
  nothing merges it by itself. The console says ON HOLD.
- `plan.made_from`: the plan's header row `| Made from | feature/x |`, the
  branch that the plan's branch starts from in a code repository that does not
  have it yet. Without the row it is main (policy 7.2), but a branch `…-2` in a
  repository that has `…` is not made until the row says which.
- A workspace that is a second folder of torch-main (`git worktree add`) has
  empty code folders. The first session of a repository fills its folder with a
  worktree of the one in the first folder, on no branch, and makes and pushes
  the feature branch. The first folder's files and branch are not touched. The
  sessions' own worktrees are in the second folder's `code/.worktrees/`.
- `merge_on_pass` off now means that nobody merges but the user: the session
  and its review were told to merge whatever it said. A review that passed is
  journaled (`merge_yours`), told once as a `warning`, and not repeated. It
  counts for sessions and reviews that start after it is changed.
- Until GitHub's pull requests were read (Mewo just started, no internet), the
  build does not start a session again that ran before.
