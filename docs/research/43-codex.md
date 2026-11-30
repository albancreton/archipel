# Codex, with a config entry and two addons

_2026-11-28. Asked by the user: look into Codex next. Checked by `cargo test --workspace`, `pnpm -r test`, `swift test`, and live against `@agentclientprotocol/codex-acp` 2.12.1 with Codex 0.172.0 (a ChatGPT account, GPT-6.1 Terra): 17 recorded sessions and all 28 conformance scenarios._

## The answer

Codex needs no launcher and no profile. One entry in `config.json` does it:

```json
{"agents": [{"id": "codex", "command": "codex-acp"}]}
```

- **The adapter is `@agentclientprotocol/codex-acp`.** It is the one the ACP project maintains; `@zed-industries/codex-acp` stopped at 0.16.0. It brings `@openai/codex` as a dependency and drives it through the Codex app server.
- **It speaks ACP v2**, built on the same `@agentclientprotocol/sdk` 2.9 our schema is copied from. The daemon's question "which version?" is answered with 2 and everything passes unchanged.
- **What Antigravity needed four addons for arrives as what it is**: a `plan`, subagents as child sessions with what they do, a `terminal` whose output streams, a question as an `elicitation/create` form.
- **Rename, delete, fork and settings before a session** all work (`session.title`, `session.delete`, `session.options`).

## What was done

| What | Where |
|---|---|
| The adapter, pinned beside Claude's and Pi's | `dev/record/package.json` |
| The recorder records any v2 adapter: `AGENT=codex` | `dev/record/v2rec.mjs` |
| 17 sessions, the same scenarios as Claude's | `dev/testdata/transcripts/codex-v2`, with their states and renderings |
| Two addons, for what Codex does by design (below) | `crates/archipel-addons/src/codex/` |
| Live checks, every scenario | `dev/conformance/` (`node run.ts codex`), `baseline/codex.json` |
| Watched for new versions | `dev/watch/sources.json`: `codex-adapter`, `codex` |
| The scrubber finds a path that a message says in several pieces | `dev/scripts/scrub-recordings.py` |

The scrubber change was needed because Codex streams its answer a few characters at a time, and its last message often links a file by its full path. The path was cut across pieces (`/Users/`, the name, …), so no piece matched. Pieces of one message are now joined, scrubbed, and the change written back into the piece where it starts. No existing recording changed.

## What Codex does its own way

Seen in the recordings and the conformance run. The first two have an addon each (next section); the rest is left as it is.

- **Stopping a turn does not stop its command.** `session/cancel` ends the turn with `cancelled`, and the command that was running goes on as background work: listed in `background`, with `capabilities.cancel`, until it ends by itself (`interrupt`: the 30-second command printed `late` 27 seconds after the stop). Claude kills it. This is Codex's design, the same in its own terminal UI. No SDK or kit can stop a background terminal today (`terminal/cancel` is not offered), so the user can only wait.
- **A question does not make the turn wait.** The form's message is "Codex keeps working while you answer", and the state stays `running` for as long as the form is open (25 seconds were tried; the answer then arrived and the turn ended). Nothing in what the adapter sends says whether Codex is working or waiting. So an app shows "running", not "needs you", and the SDK's `needs_answer` never fires for a Codex question.
- **The question is also the agent's message**, as text with the options as a list, just before the form. The form has a third choice, "None of the above", and a note field per question.
- **Modes are approval and sandbox presets**: `read-only`, `workspace-write`, `agent` (the default: asks only for what it finds unsafe, and shows a "Guardian Review" tool call), `agent-full-access`. Plan is a second setting, `collaboration_mode`. `read-only` is the one that asks before a command writes.
- **The Luna models do not ask.** In `read-only`, GPT-6 Luna and GPT-5.6 Luna answer that writing is not permitted, without trying. GPT-6.1 Terra, GPT-6 Sol and GPT-6.2 Sol ask, most of the time: one of three recordings of `approval_denied` had no approval. The recordings and the conformance run are on Terra for that reason.
- **Refusing an approval ends the turn.** The refusing option is "No, and tell Codex what to do differently", and the turn stops with `cancelled`. Claude goes on and says the command was refused.
- **A subagent's task is not shown.** The child session has what the subagent did and said, and a title, but not the message that started it. The parent shows a `wait` tool call of kind `other`.
- **A reopened session forgets its model and effort**, as Claude's does. `acp.restore-settings` repairs it, since the adapter advertises `session.options` (`reopen.keeps_settings` keeps both, `.unaided` loses both).
- **`session/options` for an existing session says the defaults**, not what the user chose.
- **No reasoning arrived** for the prompts that ask for it, at `low` or `high`. A short thought did arrive in the question session ("Waiting for response").
- **The last state of a session can lack its stop reason.** When background work ends after the turn, the adapter says `idle` again with no `stopReason`, which ACP allows. The state is a snapshot, so the session then reads `idle` with no reason where it read `cancelled` or `end_turn` before. The kits do not draw the stop reason, so nothing shows.
- **Extras we do not use**: `_session/steering`, `_session/rewind`, `_session/goal`, `_codex/hooks/*`, and capabilities for JetBrains' client. A message sent during a turn works as a plain `session/prompt` (`steer`, `turn.message_while_busy`).

## Two addons

Asked by the user after reading the list above: do for these two what was done for Antigravity. Neither repairs a fault of the adapter, which says truthfully what Codex does. Both change what an app shows to what a user of another harness expects, and both are fixes that are on by default and can be switched off.

| Addon | What Codex does | With the addon |
|---|---|---|
| `codex.stop-ends-commands` | Ends a stopped turn and leaves its command running in the background | When the turn ends as `cancelled`, each terminal it left in the background is cancelled with `terminal/cancel`. A terminal that was in the background before the stop is kept: the agent put it there |
| `codex.question-needs-you` | Leaves the turn `running` while a question is open | Says `requires_action` before the form is shown, turns what the adapter says of the state meanwhile into the same, and says `running` again when the last open form is answered. A turn that ends with its form open is over |

The cost of the second: nothing the adapter sends says whether Codex still works while it asks, so a turn that does work with a question open reads as waiting too. In every session seen it only waited.

How they are checked:

- **Their own tests**, with made-up messages and with the recorded `interrupt` and `question` sessions (`cargo test -p archipel-addons`, 12 of the 48).
- **Through the daemon program**: `a_turn_of_codex_waits_for_the_user_while_its_question_is_open` plays the recorded question against `archipeld` and reads the states an app is sent. The stop addon has no such test: what it does is a request to the adapter, which an app does not see and the fake agent refuses.
- **Live**, each with the addon on and off:

| Scenario | With the addon | Without |
|---|---|---|
| `turn.interrupt_command` (new) | The command stopped: the file it would have written 12 seconds later was not there after 16 | The file was there |
| `question.asked` | `requires_action` while the form is open; the agent got the answer | `running` |

## Compared with Claude's baseline

Of the facts both have, these differ: the refused approval's stop reason (`cancelled`), no approval before a harmless command in the default mode, no reasoning items, and no todo list outside plan mode (the model said it has no task tool). A command left running by the model with `&` in the shell was not listed as background work; one that Codex itself detached was (`background`).

## Not done

- **A way to stop background work from an app** is missing for every harness. With it, `codex.stop-ends-commands` could go.
- **`turn.interrupt_command` was run for Codex only.** It will show as new on Claude's and Antigravity's next run.
- **`codex-acp` from `PATH`** was only started (`archipel agents` says `ready`); the sessions used `node` with the path of the adapter in `dev/record`.
- **An API key instead of a ChatGPT sign-in** was not tried.
- **The first conformance run was stopped by hand** in `approval.two_apps`, where it waited for an approval the Luna model never asked for, past the scenario's own two-minute limit.
