# OpenCode, with a config entry and two addons

_2026-11-30. Asked by the user: add OpenCode to the harnesses archipel supports. Checked by `cargo test --workspace`, `pnpm -r test`, `swift test`, and live against OpenCode 2.4.3 (signed in to OpenCode Go, DeepSeek V4.1 Flash): 14 recorded sessions and all 28 conformance scenarios._

## The answer

OpenCode needs no launcher and no profile. One entry in `config.json` does it:

```json
{"agents": [{"id": "opencode", "command": "opencode", "args": ["acp"]}]}
```

- **`opencode acp` speaks ACP v1**, even when greeted in v2: it answers a v2 `initialize` with version 1. It gets the translation every v1 adapter gets (`crates/archipel-agents/src/v1.rs`).
- **Its installer puts it in `~/.opencode/bin`**, which a daemon started by a service manager does not have on its `PATH`: give the whole path. The npm package `opencode-ai` is an older line (1.19.6); 2.x is not on npm.
- **What arrives in ACP's own kinds**: approvals, questions as forms (`elicitation/create`), commands, edits, reads, web searches and fetches, reasoning, usage, a title, delete, fork, the session list. Settings: `model`, `effort` (per model) and `mode` (`build`, `plan`).
- **What needed something**: three gaps of this library's own, which OpenCode was the first harness to show (fixed in the core), and two things OpenCode does its own way (two addons).

## What was done

| What | Where |
|---|---|
| The v1 recorder records OpenCode: `AGENT=opencode` | `dev/record/v1rec.mjs` |
| 14 sessions, the same scenarios as Antigravity's | `dev/testdata/adapters/opencode-v1`, translated into `dev/testdata/transcripts/opencode-v2`, with their states and renderings |
| Three fixes of the library's own (below) | `crates/archipel-agents/src/v1.rs`, `crates/archipel-server/src/daemon/` |
| Two addons (below) | `crates/archipel-addons/src/opencode/` |
| Live checks, every scenario | `dev/conformance/` (`node run.ts opencode`), `baseline/opencode.json` |
| Watched for new versions | `dev/watch/sources.json`: `opencode`, as an installed program |

## Three gaps of the library's own

None of these is OpenCode's fault, so each is fixed in the core, with a test of its own.

| Gap | Seen as | Fixed |
|---|---|---|
| **A v1 adapter was never told that the daemon can ask the user with forms.** The daemon says it in v2's `capabilities.elicitation`; an adapter that answers a v2 greeting in v1 reads the greeting as v1, where the place is `clientCapabilities.elicitation`. The translation's own v1 greeting left it out too | OpenCode's question tool failed with "The question couldn't be shown to the user in this client", and the model asked in plain text | The greeting to an adapter of unknown version carries the same capabilities in v1's place as well (Claude's, Codex's and Pi's adapters were checked to take the extra key); the v1 greeting offers them too. `elicitation/create` already passed through. Test: `a_v1_adapter_is_offered_forms_and_asks_with_them` |
| **A v1 turn never said `requires_action`.** v1 has no turn state; the translation says `running` and `idle`, and nothing while an approval or a question is open | An approval of Antigravity or OpenCode read `running` throughout | While a request of the user (`session/request_permission`, `elicitation/create`) is open in a running turn, the translation says `requires_action`, then `running` once the last is answered. Antigravity's recorded approvals changed accordingly (their final states did not). Test: `a_turn_waits_for_the_user_while_the_adapter_asks` |
| **Settings changed with `session/set_config_option` were not logged when the adapter says them only in its answer.** ACP's answer holds every setting; an adapter need not also send `config_option_update`. Claude's and Antigravity's do, so nothing showed | A replayed OpenCode session showed the default model and no effort setting, a live one the chosen ones | The answer's settings are logged as a `config_option_update`, as the answer to `session/new` already was. The recorded daemon output of Claude's sessions gained that entry. Checked by `every_recorded_session_passes_through_unchanged_and_replays_the_same` with OpenCode's recordings |

## What OpenCode does its own way

Seen in the recordings, the conformance runs and OpenCode's bundled source. The first two have an addon each (next section); the rest is left as it is.

- **Subagents work in the background.** The `subagent` tool returns at once ("The subagent is working in the background"), the turn usually ends, and when the subagent is done OpenCode wakes the parent and says the result **without a prompt**: an `agent_message_chunk` after the turn's end, with no turn around it. The adapter says nothing of the subagent beyond the tool call, unless the client sets `_meta["opencode/child-session-updates"]` in `initialize`: it then sends `opencode/session/child_update` notifications with the subagent's status (`created`, `running`, `completed`, `interrupted`, `failed`) and every update of its session, in v1's shape. Without the flag, the subagent's tool calls are folded into the parent's updates, and only while the parent's turn runs.
- **A message sent while a turn runs is refused** ("Session already has an active ACP prompt"). OpenCode takes it with `_session/steering` instead, which it advertises (`_meta.steering.supported`), and the message is handed to the running turn.
- **Its `build` mode asks nothing by default.** It asks before a command or an edit only where its `permission` config says `ask`. The recordings of approvals and the conformance agent use `OPENCODE_CONFIG_CONTENT={"permission":{"bash":"ask","edit":"ask"}}` (and `webfetch` for the recordings). `plan` is the other mode; neither is "ask first".
- **Refusing an approval ends the turn**, with `cancelled`, as Codex's does.
- **No todo list.** `todowrite` is experimental and off by default (`OPENCODE_FLAGS=todo`), so no `plan` item arrives. In plan mode the model looked for a todo tool and said there was none.
- **A command's output arrives when it ends**, as the tool call's text content; there is no terminal. Stopping a turn stops its command (`turn.interrupt_command`), unlike Codex.
- **OpenCode 2 reaches some tools through code**: an `execute` tool call whose input is JavaScript that calls `tools.search(...)`, `tools.shell(...)`. An MCP tool was used that way (`session.mcp_server`: the answer had the tool's text; no tool call of the MCP tool itself).
- **Web search asks once with a form of its own**: which provider to allow ("Allow search via Exa, …", "Choose another provider", "Disable web search").
- **Its command list includes the user's own skills**, found in the skill folders of the machine's other agents. The scrubber drops them by name (`SCRUB_COMMANDS`).
- **Rename is not offered** (`session.title`); delete, fork and the list are.
- **DeepSeek V4.1 Flash did not see a picture** it was sent (`prompt.attachments`); files linked or embedded were read.

## Two addons

| Addon | What OpenCode does | With the addon |
|---|---|---|
| `opencode.subagent-sessions` | Says a subagent as a `subagent` tool call; its work only in notifications of its own, and only when asked | Asks for the notifications in the greeting, announces each subagent with a `subagent_update` (title, kind of agent, state), adds the task as a message from the parent, puts the subagent's updates in its own session in v2's shape (diffs as patches, tool titles without the subagent's name before them), and says when it is done, also after the turn that started it. The `subagent` tool call is dropped once it names the session it started; one that fails is shown |
| `opencode.steer-while-busy` | Refuses a prompt while a turn runs; the translation has already told the app it was taken, so the message is lost | While the session's turn runs, holds the prompt and sends it with `_session/steering`. Injected, the prompt is answered here and the user's message added to the session. When OpenCode says no turn runs any more, the prompt goes on as sent |

The flag the first addon sets has to be in the greeting, while no adapter has said its name: the addon applies to an agent that has not named itself yet, and to OpenCode. The key is under `_meta` with OpenCode's prefix, which any other adapter ignores. The test that keeps each harness's addons to their harness names it as the one exception (`GREETERS`).

How they are checked:

- **Their own tests**, with made-up messages and with the recorded `subagent` session.
- **Through the daemon program**: `an_opencode_subagent_is_a_session_of_its_own_until_it_is_done` plays the recorded session against `archipeld` and reads what an app is sent, past the end of the turn. The steering addon has no such test: the fake agent replays a recording, and none has a message sent during a turn.
- **Live**, each with the addon on and off:

| Scenario | With the addon | Without |
|---|---|---|
| `subagent.shown` | One subagent with its title and task, `running` after the turn | No subagent; tool calls titled `subagent` and "Read package.json name: read" |
| `turn.message_while_busy` | The second message was answered | It was not |

## Compared with the other harnesses' baselines

Of the facts all have: the refused approval ends the turn (`cancelled`, as Codex); no todo list; no background work listed; no terminal items, and a command's output only at the end (as Antigravity without its addon); a stopped turn stops its command (as Claude). `approval.two_apps` once found the second app's answer winning, then the first in three runs: which of two apps' simultaneous answers comes first depends on which connection the daemon reads first, not on the harness, and everything the scenario requires held every time.

## Not done

- **The woken parent's turn has no state.** When a subagent ends, OpenCode says the parent's answer with no prompt; the translation says neither `running` nor `idle` around it, so an app shows the message arrive in an idle session. Nothing in what OpenCode sends says when such a turn ends.
- **A running subagent is not listed as background work** in the parent's `idle` state. The subagent item says it runs.
- **The steering addon is checked live and by its own tests only**, not through the daemon program with a recording.
- **An approval asked by a subagent** was not seen; it would come in the parent's session.
- **`opencode` from `PATH`** was not tried here (it is not on this shell's `PATH`); the daemon started it by its whole path and `archipel agents` said `ready`.
