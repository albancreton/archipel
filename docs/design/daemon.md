# Daemon design

Draft 12, 2026-11-22: based on ACP v2; all seven milestones done (`docs/research/11` to `18`). What is still open is collected in `docs/research/19`. The daemon runs Claude and Pi side by side. The project was called archipel until 2026-11-24. It rests on the live runs in `docs/research/09`, `10` and `11`. Items marked **to verify** have not been tested.

## 1. What the daemon is for

An app wants to show and drive a coding agent's loop. The harness runs where the code is; the app may be on the same machine, a phone, or another computer. ACP gives a shared vocabulary between one client and one agent process over stdio. It does not give:

- a session that outlives the app's connection,
- catching up after a disconnect,
- two apps on the same session,
- a transport that leaves the machine,
- one consistent behaviour across adapters.

The daemon supplies those five things and nothing else. It is not an orchestrator: no projects, git, checkpoints, worktrees, scheduling or model routing.

Principles:

- **Servers live on hosts** and use the harnesses installed there (claude, pi, ...).
- **The data model is known and standardised**, defined as a schema, not in any one language.
- **No UI in the server.** UIs are fully detached and use only the server's API and data model.
- **Modules.** A developer can take only the parts they need, to use a server or to add one.
- **Extensible from day one.** Another product can add its own content (checkpoints, handoffs) without forking.

## 2. Shape

```
 Swift app ─┐                                   ┌─ claude-agent-acp ── claude
 RN app    ─┼─ archipel protocol ─ DAEMON  ── ACP v2 or v1 (stdio) ─┼─ pi-acp ─────────── pi
 Electron  ─┘  (ACP v2 + extensions)    │           └─ any other ACP agent
                                     └─ event log (one file)
```

The daemon is an ACP **client** towards adapters and an ACP-shaped **agent** towards apps. One daemon per user per machine.

Inside:

| Part | Job |
|---|---|
| Listener | Accepts app connections (local socket, WebSocket, stdio) and authenticates them |
| Agent supervisor | Starts, restarts and stops adapter processes; holds their ACP connections |
| Adapter profiles | Bring each adapter's output to the canonical v2 form (section 6) |
| Session log | Appends every canonical event with a sequence number; serves replay |
| Session state | Folds the log into a current snapshot: items, status, pending requests |
| Hub | Fans events out to attached apps; routes prompts, cancels and answers back |

## 3. The protocol apps speak

**Decision (2026-11-22): ACP v2, unmodified, plus a small set of extensions.** v2 shapes are also the daemon's canonical internal form.

Reasons:

- One vocabulary with a public spec, schema and SDKs, including an official Rust crate.
- v2 already has what a UI needs and v1 lacked: a prompt call that returns at once, turn state as an update, ids on messages, replay on resume, streamed command output, background work (tested on the Claude adapter, `docs/research/11`).
- If ACP later ships a remote transport or multi-client attach, the daemon gets thinner instead of obsolete.

The cost: v2 has been in preview since 2026-11-20 and will change. The daemon is where that churn is absorbed:

- The repository pins one revision of the v2 schema. Apps see that revision, whatever each adapter speaks.
- Moving to a newer revision is one deliberate change: schema, generated types, adapter profiles, recorded transcripts.
- Unknown update kinds and `_meta` keys pass through untouched.

### What v2 gives natively

| Need | v2 |
|---|---|
| Turn state | `state_update`: `running`, `requires_action`, `idle` (with stop reason and usage) |
| Background work | `state_update.background` |
| Start a turn without blocking | `session/prompt` returns a `messageId` |
| Message while busy | A second `session/prompt` is accepted (seen on Claude) |
| Ids | `messageId` on messages and thoughts, `toolCallId`, `terminalId`, `compactionId` |
| Command output | `terminal_update`, `terminal_output_chunk` |
| History | `session/resume` with `replayFrom`, ended by `replay_complete` |
| Approvals, questions | `session/request_permission` with a subject, `elicitation/create` |
| Model, mode, effort | Config options |

### Extensions the daemon adds

ACP reserves `_`-prefixed methods and `_meta` for this.

| Addition | Purpose |
|---|---|
| `_archipel/agents/list` | Which agents the daemon can start, with version and readiness: `not_started` (nothing known yet), `starting`, `ready`, `needs_login`, `not_installed` (its program was not found), `error`. The list never starts an agent; the first request that needs one does |
| `_archipel/sessions/list` | Sessions across all agents: the daemon's own, and those each harness reports (`logged: false`). Opening one of the latter adopts it (section 4). The agents that do not run are started for it, all at once; one that cannot start, or stops before it has answered, is left out. With `limit` it answers in pages, newest first by the time of the last update, whatever offset or precision a harness writes its times with: `nextCursor` of one answer is the `cursor` of the next request. Each page still asks every harness for its whole list, so pages make answers smaller, not cheaper; only whether another process has a session open is looked up for the returned sessions alone |
| `_archipel/sessions/updated` (notification) | A session appeared, or its title, turn state or liveness changed. Sent to every connected app |
| `_archipel/session/attach {sessionId, afterSeq?, withoutRaw?}` | Subscribe to a session another app may already be using. The response says whether a delta or a full replay follows, and `openElsewhere` when another process of the harness has the session open |
| `_archipel/session/detach` | Unsubscribe without closing the session |
| `_meta.archipel.seq` on every logged message | Position in the session log, for catching up |
| `_meta.archipel.at`, `_meta.archipel.until` on every logged message | When the daemon logged it, in milliseconds since the Unix epoch. `until` only in a replay, on a message that stands for several: when the last chunk merged into it was logged, or when the request it carries was answered. The SDKs keep them per item as its stamp (`research/48`) |
| `_meta.archipel.rootSessionId` | On a subagent's messages: the session whose log (and sequence numbers) they belong to |
| `_archipel/request/resolved` (notification) | A pending approval or question was answered, and by whom. In a replay, and for a request an app missed, it also carries the question |
| `_meta.archipel.agentId` on `session/new` | Which agent to create the session with |
| `_meta.archipel.origin = "daemon"` in an update | The daemon wrote this update itself (section 4) |

Extensions by other products use their own namespace (section 11).

A plain ACP v2 client also works: the daemon answers `session/resume` (with or without `replayFrom`) from its log, in ACP's order. It gets no sequence-based catch-up, only full replays.

Tested: 17 scenarios recorded on v2 through the Claude adapter, including subagents, questions, plans, compaction, steering, interrupt and background work (`dev/testdata/transcripts/claude-v2`). Notices have not been seen yet.

## 4. Session log and replay

Every canonical (v2) update, every request from the agent and every answer gets a sequence number and is appended to the log before it is sent to anyone. Numbers count per conversation: a subagent's entries are in its parent's log.

- **Three kinds of entry:** update, request, answer. Requests have to be there because the state rules let a permission request create its tool call; a replay without them could show different items.
- **Attach with `afterSeq`:** the daemon sends the entries after it, then live ones. Nothing marks the end of those entries: the last one has the `headSeq` of the attach response, and an app has caught up when it holds that number.
- **Attach without it, or with a position beyond the log's end:** the daemon replays the session from its log in v2's own replay form, ending with `replay_complete`. There is no separate snapshot format: a snapshot is a condensed replay. A condensed update holds at most 8 MiB of text; chunks beyond that start another update, so that a replay's message never exceeds the 64 MiB a connection reads.
- **Attach with `withoutRaw`:** the tool calls of the catch-up, replay or delta, come without `rawInput` and `rawOutput`. A call's `content` is what a kit draws; the raw fields hold what the harness's tools were given and returned (a file, a picture), and were most of the bytes of long sessions. Live updates and requests still carry them, so an app must not count on their absence either.
- **Requests in a replay:** one that can still be answered is sent as a real request. One that was answered cannot be asked again; it is sent as a single `_archipel/request/resolved` with the question, the answer and who gave it, at the request's place. After a position (`afterSeq`) the answer's own entry follows as well, at its number: without it the entries would end below the head when the log ends with an answer, and giving the request the answer's number would let an app that lost its connection in between skip what lies between the two. Applying the answer twice changes nothing.
- **Setup values:** `configOptions` and `availableCommands` arrive in the response to `session/new`, not as updates. The daemon writes them into the log as updates marked `origin = "daemon"`, so the log alone rebuilds a session.
- **Condensing:** chunk runs for the same id are merged when replaying, so a replay grows with content, not with token count. Stored entries are not merged yet (to do with retention).
- **Storage:** one SQLite file, one row per entry, keyed by session and sequence. Write-ahead log with `synchronous = NORMAL`. A session's title and turn state, which the session list shows, are written in the same transaction as the entry that changes them, so the list and the log say the same whenever the daemon stops. The store also keeps two marks per session, for the daemon that starts next: being loaded, and deleted at its harness with the copy still there.
- **When the log cannot be read:** an attach or a `session/resume` is refused with error `-32005`, and nothing is replayed. An app is never told of a position it was not sent the entries up to.
- **When the log cannot be written** (a full disk): a `session/prompt` is refused with error `-32005` and does not reach the agent, since the daemon tries a write first. Updates that arrive meanwhile are dropped and sent to no app, so no app ever holds more than the log; the attached apps get one `_archipel/session/error` with the same code when the first write fails. An answer to an approval or a question is not handed to the agent either, and its request stays open (section 7). Nothing else is stopped: the turn goes on in the harness, and numbering continues without a gap when writes work again.
- **The log is a cache.** The harness owns the transcript of record. A lost log is rebuilt from the adapter: Claude replays everything including subagent child sessions; Pi replays messages and tools but not reasoning (tested).
- **Adoption:** a session the daemon has never seen (started in the harness's own UI) is listed with `logged: false`. The first app that opens it makes the daemon call `session/resume` with a replay; the replayed updates become its log. A harness replay has no approvals or questions, so an adopted session shows less than one watched live (`docs/research/14`). Until the replay has ended the session is marked as being loaded, in the store too, and the mark is written before the session is: a daemon that starts and finds such a session drops its partial log, and the session is the harness's again. The same holds for the copy `session/fork` makes.
- **A load is all or nothing.** That the adapter has finished its replay says nothing of the store. If any entry of the history could not be written, the setup values at its end included, the load has failed even when the entries after it were stored: the app that waits gets error `-32005`, what was stored is dropped, and the session is the harness's again, to be loaded from the start when it is next opened. The adapter is not told and keeps the session resumed; it is asked to resume it once more then.
- **A partial log that cannot be removed is set aside.** That happens when a load fails and the store then refuses the removal too, or when a daemon starts, finds a session marked as being loaded and cannot remove it. The copy stays in the store with its mark, and the daemon behaves as if it had none: the session is not listed as the daemon's (its harness may list it, with `logged: false`), and whatever opens it (an attach, a prompt, a fork, a delete) first tries the removal again. If that works the session is loaded afresh; if not the request gets error `-32005`. Other sessions are not affected. If the store cannot even say which sessions are marked when the daemon starts, no session is read from it and `_archipel/sessions/list` is refused with `-32005` until it can: any of them could be a half-loaded one. Two limits: a store that keeps no marks (one that only has the methods a store must have) cannot do any of this after a restart, and a daemon that is killed between a failed write and the removal relies on the mark like any other stop in the middle of a load.
- **Whose a session is:** a harness names its sessions, and the daemon knows a session by that name alone, so an id has one holder. Every way an id comes to the daemon asks the same question first (`Daemon::holder`): a session that is made or copied, one a harness lists, a subagent's session an adapter or an addon announces, and one read from the log after a restart.
  - A new session or a copy whose id another agent's session has, in the log or only listed by its harness, is refused. So is one whose id a subagent's session has. If the store cannot say whether it has the id, the answer is error `-32005`, not "free".
  - An adapter's updates and requests for a session of another agent are dropped and refused.
  - A session two agents list under one id is the agent's that listed it first, until the daemon stops or the session is opened, which stores it for good. The other agent's is left out of the list, since opening it would open the first: an app always gets the session of the agent it was shown. Refusing both was not chosen, because two agents set up for the same harness list the very same sessions.
  - A subagent's session never takes the id of a session of its own (in memory, in the store, or listed by another agent's harness) nor one another agent has. The announcement stays in the log as what was said and maps nothing, live and when the log is read again. Among the sessions of one agent, a subagent's session belongs to the session that announced it last: a copy of a session comes with the subagents of the original.
  - The stores of this library refuse to store a session under another agent than it has.
  - What stays open: the daemon knows a session's subagents only once it has read that session's log. After a restart, an id that is a subagent's session in a log nobody has opened yet can be listed or made as a session of its own; from then on it is one, and the subagent's entries stay in their log without the id leading to them. And which of two agents listing the same id comes first can differ from one run of the daemon to the next, until the session has been opened once. Both would take ids of the daemon's own to close.
- **Retention:** by age (`retentionDays`); pruned sessions stay listed because the harness still has them, and are adopted again when opened. A session that is live, attached to, or being woken is not pruned. What a prune destroys is what only the log held: approvals and questions with who answered them, what extensions and addons added, and whatever the harness does not replay (Pi's reasoning). A session of a harness that cannot list or replay would be lost entirely. By size: not implemented.

SQLite revises the earlier "no database" note. That note was about not owning a domain model like T3's orchestrator; a replay log needs ordered reads, an index and crash safety. Append-only files per session are the fallback if a dependency-free daemon matters more.

## 5. Items: what makes clients thin

The ACP v2 schema says, for each message, how it changes client state (`x-state` annotations). For example: `agent_message_chunk` appends `content` to the `agentMessage` with id `messageId`; `tool_call_update` upserts the `toolCall` with id `toolCallId`; `state_update` replaces `state`.

`just gen` extracts these into `schema/state-rules.json`, and the reducer in `archipel-core` interprets them. There is no per-message code:

- Four actions: append, upsert, replace, remove.
- A target is a collection keyed by an id (messages, thoughts, tool calls, terminals, plans, subagents, compactions) or a single value (state, usage, config options, session info).
- An item is identified by target and id together; a thought and a reply can share a `messageId`.

| Item | v2 updates | Id |
|---|---|---|
| User message | `user_message`, `user_message_chunk` | `messageId` |
| Assistant message | `agent_message`, `agent_message_chunk` | `messageId` |
| Reasoning | `agent_thought`, `agent_thought_chunk` | `messageId` |
| Tool call (command, read, edit with diff, search, fetch, other) | `tool_call_update` | `toolCallId` |
| Command output | `terminal_update`, `terminal_output_chunk` | `terminalId`, linked from the tool call |
| Plan / todo list | `plan_update`, `plan_removed` | plan id |
| Subagent | `subagent_update`; content is a child session with its own items | child session id |
| Compaction | `compaction_update`, `compaction_summary_chunk` | `compactionId` |
| Approval request | `session/request_permission` (a request, not an update) | request id; its subject names the tool call |
| Question | `elicitation/create` (a request) | request id |
| Notice / error | `notice` carries no state rule; kept as an event | **to verify**, none recorded yet |

What the rules leave out and the core adds: the order of items (a timeline of first appearance), requests as pending until answered, one state per session id for subagents, and joining base64 terminal output.

A client SDK needs the same small interpreter plus the rules file. A new message kind in a later v2 revision needs a regenerated rules file, not new code. Kinds the rules do not know, including vendor extensions, are kept and passed on.

Each recorded transcript has a readable rendering of the resulting items in `dev/testdata/vectors`, which every implementation must reproduce.

## 6. Adapter profiles

One profile per adapter: whatever it takes for the adapter to look, to the daemon, like an ACP v2 adapter that hosts many sessions. The daemon itself has no code for any particular harness (done, `docs/research/15`).

An adapter with no profile is asked, when it starts, which ACP version it speaks. A v2 adapter is passed through; a v1 adapter gets the translation every v1 adapter needs (`crates/archipel-agents/src/v1.rs`, `docs/research/41`). A profile is then only what is particular to one harness.

### Claude (`claude-agent-acp`, v2)

Driven over v2, so little translation is needed.

- Set `CLAUDE_CODE_THINKING_DISPLAY=summarized`; without it no reasoning is sent (tested).
- One adapter process hosts many sessions (tested).
- Strip account details from `auth/status_update` before logging; expose readiness through `_archipel/agents/list`.
- The session starts in the user's own permission mode (`auto` on the test machine). Report it; the app chooses.
- Todo lists: the adapter maps them to plan entries, but this could not be tested because the installed Claude Code has no todo tool.

### Pi (`pi-acp`, v1)

Translated up to v2 by a translator that sits between the daemon and `pi-acp` (`crates/archipel-agents/src/pi.rs`). It also runs one `pi-acp` per session behind one connection (section 8). Tested on twelve recordings and live.

| v1 behaviour | Canonical form |
|---|---|
| `session/prompt` blocks until the turn ends | Return a `messageId` at once; emit `state_update` from the turn's start and end and from `_meta.piAcp` (`running`, `queueDepth`) |
| Chunks carry no id | Assign a `messageId` per run of chunks |
| No echo of the user message | Emit `user_message` for each prompt |
| Command output under a `terminal_output` meta key | `terminal_update` and `terminal_output_chunk` |
| Queueing announced as assistant text ("Queued message (position 1).") | Dropped; queue depth goes into state |
| Startup banner as an assistant message | Dropped, or `quietStartup` set in Pi's settings |
| Subagent as one tool call with details in `rawOutput` | Kept as a tool call at first; a child session later if the raw shape is stable |
| MCP tools as kind `other`, title is the tool name | Tool call with server and tool name |
| No approvals, questions, plans | Nothing to translate |
| Reasoning not replayed on reload | Accepted; the daemon's own log keeps it |

A second option for Pi is to drop `pi-acp` and have the daemon speak Pi's own RPC protocol (section 8).

## 7. Several apps on one session

- Every attached app receives every event. Done.
- Any app with the `interact` scope may prompt, cancel, or answer. An observer's requests to act are refused (`-32003`); its answers and cancels are ignored. Done.
- A pending approval or question is shown to all, and `state_update` reports `requires_action`; the first answer wins and every app receives `_archipel/request/resolved`. Done.
- A pending request survives all apps disconnecting, and is sent again to every app that attaches, since an app can only answer on its current connection. Done. Tested on Claude: still valid after 150 seconds, no timeout seen.
- Prompts are handed to the adapter in the order the daemon receives them; the adapter queues or steers.
- A session that another process of the harness has open (its own terminal UI, an editor extension) is not acted on: the two would not see each other's turns. Requests are refused with `-32004`; the app can read the session, or fork it (`session/fork`) and continue on the copy. Detection is per agent profile; Claude's reads Claude Code's registry of running processes (`docs/research/20`). One look at the registry and the process table answers for every session and is kept for a second, so the daemon asks per session and per request: measured, about a microsecond each after the first look of about 20 ms.
- Errors are JSON-RPC errors: `code`, `message`, and `data` where the code defines it. The daemon's own codes are `-32003` (the connection's scope does not allow it), `-32004` (the session is open in another process; `data` says which) and `-32005` (the session log cannot be read or written). An agent's errors are passed on unchanged. An error that belongs to no request is sent as `_archipel/session/error` with the same `code` and `message`.
- `session/delete` is answered as done only when the daemon's own copy is gone too. If the harness has deleted the session and the store then fails, the answer is error `-32005`, no app is told the session is gone, and it stays listed; a second `session/delete` removes the copy without asking the harness. The store keeps a mark on such a session, so a daemon that starts later removes the copy itself, and if it still cannot, a `session/delete` removes it without asking the harness. If the mark could not be written either, it is remembered until the daemon stops, and after a restart the harness is asked again and will say it has no such session.
- An answer or a `session/cancel` that the adapter's queue cannot take is not dropped: the daemon gives up on that adapter as it does when a request does not fit, and an approval whose answer did not get through is recorded as cancelled by the daemon.
- An answer is written to the log before the adapter gets it, so the log never says less than the adapter was told: an approval is never replayed as cancelled after the agent was allowed to act on it. The order is: take a place in the adapter's queue, write the answer, hand it over. If the write fails, the adapter gets nothing, the request stays open for any attached app to answer again, and the attached apps get an `_archipel/session/error` with code `-32005` that says so; an answer is handed over once, however often it had to be given. An addon's answer in the user's place has nobody to give it again: whoever asked gets error `-32005`, and a replay shows the request as cancelled. If the daemon stops between the write and the adapter reading the answer, the log holds the answer, and the next daemon adds that the turn was interrupted and cancels the tool calls it left open. The log does not say whether the adapter got as far as reading it.
- An app that reads too slowly (4096 messages behind) is disconnected instead of buffered without limit. It catches up when it attaches again. A replay is not counted: it can be longer than that, so the daemon hands it over at the pace the app reads, and what the session says meanwhile follows it in order. An app that takes nothing of its replay for a minute, or falls 4096 live messages behind it, is disconnected too.

## 8. Adapter processes

- Whether sessions share an adapter process is a profile setting. Claude's adapter hosts several concurrent sessions (tested).
- **Pi: one process per session.** Pi's RPC mode holds one conversation per `pi` process, and `pi-acp` starts one `pi` per session anyway. `pi-acp` additionally closes every other session when a new one is created, so today each session needs its own `pi-acp` plus its own `pi`. Measured on the test machine: one idle `pi --mode rpc` is about 680 MB across four processes, most of it the user's own extensions and MCP servers. Ways to reduce this, in order of effort:
  1. **Chosen for the first version (2026-11-22):** accept it, and stop idle Pi processes after a timeout. `session/load` brings a session back: tested, about 1.7 seconds, context intact (it is what Pi's `/resume` does). What the app shows comes from the daemon's log, which also keeps the reasoning that Pi's own replay drops. A session is stopped only when truly idle: no turn running, no pending request, no queued message, no background work.
  2. Remove the one-line `closeAllExcept` call in `pi-acp` (ideally upstream) so one `pi-acp` serves all sessions. This saves the adapter process, not the `pi` process.
  3. Write a Pi bridge in the daemon that speaks Pi's RPC protocol directly. No `pi-acp` at all, and it emits v2 natively, which removes the translation table in section 6. Still one `pi` per session. T3's Pi adapter and its recorded transcripts are the specification.
  4. Host several sessions in one Node process through Pi's SDK (`createAgentSession`). The only way to truly share a process, but it means maintaining a Node program that embeds Pi and loses the isolation between sessions. Not recommended.
- Adapters are pinned by version in the daemon's manifest and updated deliberately; the ACP registry is the catalogue for accessory agents.
- An adapter has a minute to answer `initialize` (`Builder::start_timeout`, `startTimeoutSeconds` in `config.json`). One that starts and then says nothing is stopped, and what waited for it fails as when it exits. At most 1024 requests wait for one adapter to start; more are refused.
- A notification for a session that is being woken, such as the `session/cancel` of a user who presses stop right after sending, is passed on after the requests that wait for the session.
- An adapter process runs in a process group of its own. Stopping it asks the group to end and kills what is left two seconds later, so the harness and the commands it started go with it. `archipeld` waits for that before it exits, for a little longer than the two seconds at most; a second signal ends it at once.
- An adapter that stops by itself is reported with how its program ended and the last it printed on stderr, or with what was wrong with its link (a message beyond the size limit). That text is the error of the requests that waited for it and the `detail` of the agent in `_archipel/agents/list`. The daemon waits up to a second after the link has closed for it, since a program's output closes before the program is seen to have ended.
- If the daemon's own task ends (a panic in an addon), `archipeld` exits with a failure and what the panic said. It does not go on accepting connections.
- If an adapter dies: its sessions stop being live. Open approvals are cancelled, and a turn that was running gets a `notice` and a `state_update` to `idle` with stop reason `cancelled`, all written to the log by the daemon. The next request for such a session restarts the adapter and resumes the session with `session/resume`. Done, tested live.
- If the daemon restarts: sessions are listed and replayed from the log with no adapter running; the adapter is started on the first request that needs it. Done, tested live.
- If the daemon is killed (`SIGKILL`): its adapters are not signalled, but their stdin closes and they exit, and the harness and the tools it was running go with them. Measured on macOS on 2026-11-24 with a `sleep 300` running in a Claude and in a Pi turn: nothing was left a few seconds later. The daemon has no second mechanism, so an adapter that ignored its closed stdin would stay; under systemd the service's control group stops it anyway.
- The daemon never passes app-supplied commands or environment to a spawn. Agents come from its own manifest.
- **What the daemon says of its work** is `tracing` events, for whoever runs it: an app connecting, leaving or dropped for not reading; an adapter started, ready, stopped and why; a session made, loaded from its harness, removed and why; every failure of the store; what an addon refuses, holds, or asks for too deep; a token or a pairing code used or refused. An event names what it is about by id (`app`, `agent`, `session`, `addon`) and never carries a token, a pairing code, or what a message holds. One event per message is `trace`; what is dropped or skipped is `debug`. The library crates only emit events (`archipel-server`, `archipel-agents`, `archipel-transport`, `archipel-store-sqlite`; the schema, the core and the addon interface emit none), so a program that hosts the daemon hears nothing unless it installs a subscriber. `archipeld` installs one that writes a line per event to stderr from `info` up, or from the level `--log` or `ARCHIPEL_LOG` says. What the program itself says (where it listens, why it does not start) is printed as before, whatever the level: apps and tests read those lines.

## 9. Transport and security

The daemon can run commands as the user. Anything that can talk to it has that power, so the defaults are closed.

| Path | Transport | Authentication |
|---|---|---|
| Same machine | Unix socket (named pipe on Windows) | File permissions, owner only |
| Remote, over SSH | `archipel connect --stdio` run through SSH, same frames (done; `docs/remote.md`) | SSH |
| Same machine, for a browser page | WebSocket, off unless asked for, on loopback only (`--ws-exposed` lifts that behind a proxy that encrypts) | Bearer token |

All three carry the same JSON-RPC messages (one per line, or one per WebSocket text frame), so the daemon and clients have one codec.

Implemented in milestone 2: the Unix socket (owner-only file in an owner-only directory) and the WebSocket. The WebSocket requires `Authorization: Bearer <token>`, with the token in a file only the owner can read, and refuses any request that has an `Origin` header: any web page may try to open a WebSocket to a local port, so binding to loopback is not a protection by itself. Browser clients therefore cannot connect yet.

- **Pairing:** `archipeld pair` prints a one-time code; the app exchanges it for a long-lived token of its own, to keep in the platform keychain. Tokens are listed and revocable while the daemon runs, and only their hashes are stored. `archipeld token add` makes one by hand. Done.
- **Scopes:** `observe` (list and read), `interact` (also create, prompt, answer, cancel, adopt), `admin` (also delete a session, which cannot be undone; later pair and configure). An `observe` connection starts no adapter: its `initialize` is answered with the capabilities of the default agent if that runs and with none otherwise, and its session list holds the harness sessions of the agents that run. A wall display gets `observe`. The local socket always has every right: whoever can open it is the user. Done.
- **Browser clients:** origin allow-list on the WebSocket (`--ws-origin`); the token travels as a WebSocket subprotocol because a page cannot set headers; no cookies. Done.
- **Logs:** account details and environment values are stripped before storage.
- **Not built:** an own relay, TLS in the daemon or end-to-end encryption. SSH covers remote access with maintained code, and the daemon opens nothing on the network (`docs/research/40`). Revisit only if a hosted relay becomes a goal.

Harness credentials never pass through the daemon's protocol. Each harness keeps its own login.

## 10. Data model as a schema

The contract lives in `schema/`:

| File | Role |
|---|---|
| `acp-v2.schema.json` | The pinned ACP v2 schema, vendored unmodified |
| `state-rules.json` | How each message changes client state, extracted from the pinned schema |
| `archipel.schema.json` | The daemon's extensions (section 3) |

- **ACP:** the pinned file is the reference. Rust types come from the official `agent-client-protocol-schema` crate, which is the schema's upstream source. A test parses every recorded update with those types, so the file and the crate cannot drift apart unnoticed.
- **Extensions:** the Rust types in `archipel-schema` are the source, and the schema file is generated from them. This is how ACP itself is produced.
- **Clients:** the TypeScript and Swift SDKs carry a copy of `state-rules.json` and interpret it. TypeScript types for the extensions are generated from `archipel.schema.json`. ACP's own types are not generated (the generator cannot read that schema, and the reducer does not need them).

`just gen` regenerates the two derived files, and CI fails if they are stale. Capability negotiation at `initialize` tells each side what the other supports, as in ACP.

## 11. Extensions

The requirement: a product such as T3 Code can add checkpoints or handoffs without changing the server.

Two mechanisms, both independent of the server's language. Done; see `docs/research/16`.

**Namespaced content.** Update kinds `x.<namespace>.<name>` and methods `_x/<namespace>/<name>`. The server stores, sequences, replays and fans them out without understanding the payload. An extension's update carries its own state rule (`_meta.archipel.state`, in the form of ACP's rules), so every client's reducer places and updates the item correctly without knowing the extension. Only a kind that starts with `x.` may carry its own rule: on any other kind the reducers ignore it, so no update can use one to change ACP's own items. A UI that has no component for a kind skips it or shows a generic fallback.

**Extension peers.** An extension is a separate process that connects to the server like an app, with the `extend` scope, and registers its namespace (`_archipel/extension/register`). It can:

- observe session events,
- append and update items in its namespace (`_archipel/session/append`),
- serve methods in its namespace; the server routes app calls to it and returns the answer.

Example: a checkpoint extension observes a turn ending, captures a git ref, and appends an `x.t3.checkpoint` item. The app calls `_x/t3/checkpoint/restore`; the server routes it to the extension. The server knows nothing about git.

An extension crashing does not take the server down, and extensions can be written in any language.

Not in the first version: extensions that block or rewrite the flow (for example, approve a prompt before it is sent). That needs ordering and timeout rules; the namespaces leave room for it.

A product written in Rust has a third option: build its own server from the crates (section 12) and add code in-process. Since 2026-11-23 that option has a defined form, the **addon**, which is also where the library keeps its own fixes for upstream faults. An addon may change, stop, hold or answer every message between an app and an adapter and send any of them itself, which is the blocking and rewriting left out above, done in-process where no ordering or timeout rules are needed. See `addons.md`.

## 12. Implementation

**Decision: Rust**, chosen for extensibility, maintainability and performance over iteration speed.

- One static binary per platform, no runtime to install on the host.
- The core can later be linked into a native app as a library, the libghostty model.
- The compiler checks that every message variant is handled, which matters on a protocol that is still moving (ACP v2 is in preview).
- A smaller dependency tree for a program that can run commands as the user.

Accepted costs: slower early progress, and a TypeScript product cannot import the server as a package (it uses an extension peer, or a binding later).

A correction to draft 1: it is not true that every setup already needs Node. Pi and `pi-acp` do. Claude Code is a native binary, and `claude-agent-acp` ships standalone executables. A Claude-only host can run this stack with no Node at all.

### Crates (temporary names)

| Crate | Contents | Depends on IO |
|---|---|---|
| `archipel-schema` | Schema files and generated types | no |
| `archipel-core` | Reducer, log records and condensing, the store trait, the client mirror, transcripts | no |
| `archipel-store-sqlite` | The session log on SQLite | yes |
| `archipel-agents` | Starting adapters, profiles (Claude so far), the fake adapter | yes |
| `archipel-transport` | The message codec over lines, a Unix socket and a WebSocket | yes |
| `archipel-server` | The daemon as a library, behind a builder | yes |
| `archipel-addon-api` | What an addon is: the trait and the types its hooks receive | no |
| `archipel-addons` | The addons the library ships | no |
| `archipeld` | The daemon program, as a library with a five-line binary: config, listeners | yes |
| `archipel-client` | A client's connection, and the `archipel` command-line tool | yes |
| `archipel-ffi` | C interface for embedding in native apps | later |

`archipel-core` holds no IO so it can be tested with recorded transcripts alone, and so the reducer can later be shipped to clients (FFI or WebAssembly) if hand-written reducers drift.

Adding a harness means: an ACP adapter (any language, its own process) and a profile in `archipel-agents`. A profile is mostly data (how to start the adapter, which capabilities to declare) plus the normalising rules for that adapter.

In use: `agent-client-protocol-schema` for the ACP types, serde, schemars, tokio, rusqlite (SQLite compiled in), tokio-tungstenite, tracing (and tracing-subscriber in `archipeld` alone).

Two choices made in milestone 2:

- **The connection layer is ours.** The daemon forwards messages it must not interpret, and the `agent-client-protocol` crate's typed connection would drop kinds and fields its types do not know. Reading and writing JSON values line by line is about 60 lines. The official types check shapes in tests.
- **One task owns all state.** Messages from apps, messages from adapters and closed connections are events on one queue, handled one at a time. No locks; the order of events is the only thing to reason about. `crates/archipel-server/src/daemon.rs` opens with a table of what each message causes. That file has the state and the loop; what the daemon does with it is in the modules of `crates/archipel-server/src/daemon/`, one per concern (app connections, replay, the session list, sessions, their removal, the log, adapters, extensions, the ways through the addon layers, running addons), all as `impl Daemon` blocks with no state of their own.

### Client side

Separate packages, none of them in the server:

| Package | Contents |
|---|---|
| Client SDK, TypeScript | Generated types, transports, reducer. For web, Electron, React Native |
| Client SDK, Swift | The same for Apple platforms |
| UI kit, SwiftUI | One component per item kind, and a simple chat view assembled from them |
| UI kit, React | The same for web |

UI kits are optional. An app can use the SDK alone and draw everything itself. Each component takes an item and callbacks, nothing else, so components for extension kinds plug in the same way.

## 13. Repository

One repository, because a schema change touches the server and every client at once, and the test data is shared. Each language uses its own workspace tool, with `just` on top:

| Tool | For |
|---|---|
| Cargo workspace | The Rust crates |
| pnpm workspace | The TypeScript SDK and React kit |
| Swift Package Manager | The Swift SDK and SwiftUI kit; `Package.swift` goes at the repository root when Swift code lands |
| `just` | The cross-language commands: `gen`, `check`, `test`, `ci` |

No Turbo, Nx or Bazel. Turbo can be added on top of pnpm later if the TypeScript side grows.

```
Cargo.toml  justfile  pnpm-workspace.yaml
schema/       the data model (source of truth)
crates/       the Rust workspace
clients/ts    clients/swift
ui/react      ui/swift
dev/testdata/     transcripts and reducer vectors
docs/  tools/  data/
```

Two rules:

- **Generated code is checked in, and CI fails if it is stale.** `just ci` regenerates from `schema/` and fails on any diff.
- **One version number for the whole repository,** tied to the schema version. Swift packages are versioned by git tag, so per-package versions would not work, and one number tells users which server and client match.

## 14. Testing

- **Recorded transcripts:** the first probe's logs were already the format: timestamped inbound and outbound frames. A fake adapter replays them, as T3 does with its fixtures.
- **Scenario catalogue:** T3's scenario names and prompts (simple, approval, interrupt mid-tool, subagent, background wake, steering, compaction, resume after restart and so on) are the checklist. T3's fix history for Claude is a backlog of edge cases.
- **Conformance matrix:** scenario by agent, generated from the runs, so a new adapter version shows what changed.
- **Reducer vectors:** `dev/testdata/vectors` holds a readable rendering of the state each transcript ends in, and `dev/testdata/states` the exact state as JSON. The Rust core writes both; the TypeScript and Swift SDKs must reproduce the JSON exactly. `dev/testdata/daemon` does the same for what an app sees through the daemon.
- **Invariants on every transcript:** a condensed replay gives the same state as the full log; a client that catches up from the middle reaches the same state; every update parses with the official ACP types.

## 15. Milestones

0. **Close the unknowns.** Done; see `docs/research/11`.
1. **Schema and core.** Done; see `docs/research/12`.
2. **Single-session daemon.** Done; see `docs/research/13`. Fan-out to several apps and "first answer wins" came with it.
3. **Several apps.** Done except Windows; see `docs/research/14`. Scopes, harness sessions listed and adopted, session-list notifications, remembered setup, retention.
4. **Adapter profiles for Claude and Pi.** Done; see `docs/research/15`.
5. **Extensions.** Done; see `docs/research/16`.
6. **Client SDKs and UI kits.** Done; see `docs/research/17`.
7. **Remote.** Done; see `docs/research/18` and `docs/remote.md`.

## 16. Open decisions

1. **Windows local transport:** a named pipe only the owner can open needs the Windows API directly. Allow one audited `unsafe` block, or a small dependency, and test on a Windows machine.
2. **Pi integration, later:** whether to replace `pi-acp` with a direct Pi RPC bridge (section 8, option 3). The first version keeps `pi-acp`, one process per session, with idle sessions stopped and reloaded.
3. **How far to go for Pi subagents and Claude command output** in the first version, or accept the adapters' current behaviour.
4. **Name.** "archipel" is temporary; the copyright line in `LICENSE-MIT` follows it.

Decided (2026-11-22): the daemon lists and adopts the harness's own sessions. SQLite for the log, behind a trait. ACP v2 as the canonical form and the protocol apps speak. Rust for the server. Dual licence, MIT OR Apache-2.0: the Rust convention, compatible with every dependency (ACP and its adapters are Apache-2.0; Pi, pi-acp and T3 Code are MIT), and it gives adopters a patent grant or MIT's simplicity as they prefer. Copyleft was ruled out because it would deter embedding the server in commercial apps.
