# Any ACP v1 adapter, without a profile

_2026-11-27. Checked by `cargo test --workspace`, and by one live session with Antigravity's `agy acp` 1.5.18 (a free account) through a daemon whose `config.json` names only its command._

## Why

Google's Antigravity CLI has an ACP server of its own (`agy acp`), and it speaks ACP v1. Until now the only v1 adapter was `pi-acp`, and its translation to v2 lived inside the Pi profile. A second harness would have meant a second translator.

The daemon also never looked at the version an adapter answered `initialize` with: a v1 adapter configured without a profile was treated as v2 and went wrong without a word.

## What changed

**The translation is one module, `crates/archipel-agents/src/v1.rs`.** What every v1 adapter needs is there: the prompt answered at once, the user's message, `running` and `idle`, a `messageId` per run of chunks, `tool_call` as `tool_call_update`, diffs as patches, `configId`, the permission request's `subject`, `session/load` standing in for `session/resume`. Its table is at the top of the file.

**An adapter without a profile is asked which version it speaks** (`v1::Acp`). The daemon's `initialize` is passed on as it is. An answer of version 2 means every message passes unchanged from then on; an answer of version 1 means the translation. An adapter that refuses the v2 greeting is greeted once more in v1. `"protocol": 1` or `2` in `config.json` skips the question.

**The Pi profile keeps what is Pi's**: one process per session, the startup banner and queue notices, the tool's name taken from the title, the configured model. For the rest it uses the module. The conversations it produces (`testdata/transcripts/pi-v2`) did not change by a byte, which was the check for moving the code.

## Decisions

**Not a second protocol in the daemon.** The log, the state rules and the three SDKs are v2. A v1 channel beside it would mean v1 state rules in each of them, or a conversion at the adapter, which is this.

**In `archipel-agents`, below the addons.** Addons then see v2 only, as before, and the daemon's core is untouched.

**The daemon's own greeting first, v1 only if refused.** ACP says an adapter answers with the version it supports. `agy acp` does: sent the v2 greeting, it answered `protocolVersion: 1`. A v2 adapter sees exactly what it saw before.

**The Claude profile is not asked.** It is known to be v2 and keeps its direct link.

## The live run

`{"agents": [{"id": "antigravity", "command": "agy", "args": ["acp"]}]}`, nothing else.

- `archipel agents`: `ready`, version 1.5.18.
- A prompt answered with text; the session got its title.
- A prompt that reads a file and runs a command: a thought, a `read` tool call, an `execute` tool call that waited on an approval (`allow`, `deny`), the answer passed back, the command's output in the tool call, `idle · end_turn`.

## What Pi never needed

Added the same day, and tried with `agy acp` where it has the thing.

- **What the adapter can do** is said in v2 terms: images, audio and embedded context in a prompt, MCP servers, `delete`, `fork` and `additionalDirectories`. Listing and reopening sessions are not capabilities in v2, so an adapter without a list answers with an empty one. The Pi profile still says only what was tried with Pi.
- **Sign-in.** v1 has no word for the sign-in state; a request is refused with code -32000, or it is not. The translation says `auth/status_update` `unauthenticated` at such a refusal, which is what makes the daemon report `needs_login`, and `authenticated` at the first request that works after it. The sign-in methods are passed on in the v2 shape.
- **Modes** become a `mode` config option, set with `session/set_mode`, when the adapter has modes and no option for them. `agy acp` has both and its own option is used.
- **`session/resume`** is used when the adapter has it and no history is asked for; otherwise `session/load`, with its replay dropped.

Live: `archipel sessions` listed the earlier session; `mode`, `model` and `thought_level` were set and read back; after the daemon was stopped and started, the session was reopened with `session/resume` and answered a prompt.

## Settings sent with a session

`agy acp` reopens a session on its default model and thinking level, whatever was chosen in it: `gemini-3.8-flash` and `low` were set, and after a restart the session said `gemini-4-hydrogen` and `high`. Claude's adapter has the same fault, and `acp.restore-settings` repairs it by sending the logged settings as `configOptions` on `session/resume`. That addon applies to adapters that advertise `session.options`, and v1 has no such thing.

So the translation takes it on: it advertises `session.options`, and settings sent with `session/new` or `session/resume` are set one after the other with `session/set_config_option` (or `session/set_mode`) once the adapter has answered, before the daemon gets its answer.

- They are set in the order sent and each waits for the one before, because the model decides which thinking levels exist.
- One that the session does not have, already has at that value, or that the adapter refuses is skipped, as ACP asks.
- What the adapter says about its settings meanwhile is taken in but not passed on: the answer carries the result.
- `session/options` is answered from memory: an open session's own settings, else those the last new session started with. Before the first session nothing is known and the request fails with a reason. An empty list would have read as "this harness has no settings".

The fix for the harness is still the addon; the translation only gives v1 the place the addon needs. Conformance shows both: `reopen.keeps_settings` keeps the model and the thinking level, and `reopen.keeps_settings.unaided` (the addon off) loses them, the untouched session included.

## Recordings and live checks of Antigravity

- `tools/record/v1rec.mjs` records a v1 adapter as it speaks. Fourteen sessions of `agy acp` 1.5.18 on Gemini 3.8 Flash are in `testdata/adapters/antigravity-v1`.
- The test `a_v1_adapter_is_translated_without_being_told_so` plays them, and Pi's without the Pi profile, through the translation. What comes out for Antigravity is stored in `testdata/transcripts/antigravity-v2`, where the core, the daemon and the SDKs test it like any other recording.
- The player now gives the recorded answer to what the adapter asks. Pi's recordings have no approval, so nothing had needed it.
- `scripts/scrub-recordings.py` also replaces the account's plan, which Antigravity names in every `session/new` answer.
- `conformance/` runs for `antigravity`: every scenario that ran for both Claude and Pi, and the two approval ones. All 22 ran and none failed; what they saw is `conformance/baseline/antigravity.json`. Beyond the settings: an approval refused and allowed, two apps answering one approval, three sessions at once, an MCP server given to the session, a picture and files in a prompt, a message sent while a turn runs, an interrupt, and the project's `AGENTS.md` all behave as with Claude. It cannot rename, delete or fork a session. A command left running is not listed, `/compact` leaves no item, and a command's output arrives when the command ends.
- `tools/watch` has a third kind of source for it. `agy` is in no registry and updates itself, so the watcher asks the installed program for its version and compares what it says at `initialize` with the recording.

No profile was written. Nothing Antigravity does needed code of its own to work.

## What Antigravity does its own way

Seen in the recordings. None of it is repaired; each would be an addon.

- **A question is not a request.** Asked to use its question tool, it sends an `ask_question` tool call, writes the question and its choices as text, and ends the turn. The answer is the next prompt. The tool call stays `pending` for good. Offering `elicitation` in the greeting was tried once and changed nothing that could be seen.
- **Steps are a tool call.** In plan mode it keeps its list with `update_steps` (`steps` with `title` and `status`) and writes the plan as a Markdown file in its own folder. v1 has a `plan` update; it does not use it. So no `plan` item appears.
- **A subagent is a tool call** (`invoke_subagent`). Nothing of what the subagent does is sent.
- **Tool calls carry `name` and `args`** beside the standard fields. v2 has `name`, so the tool's name arrives without any guessing.
- **Command output** is text in `rawOutput`, with lines of its own before it (`Created At`, `Completed At`, `Command exited with code`). There is no terminal.
- **The title of a file tool call** is `File` and a path relative to somewhere else for a file outside the project (`File ../../../../../.gemini/…`).
- **It sends `current_mode_update` and has a `mode` option.** The first is dropped, the option says the same.
- **An interrupted command** is reported `failed`, and the turn ends `cancelled`.
- **`session/load` answers after its replay**, and the session's title comes after that.

## Not done

- **A logged-out adapter is `ready` until something is refused.** There is nothing to ask a v1 adapter before that.
- **Questions, plans and subagents from Antigravity as what they are**, see above. The first would need the answer sent as a prompt; the second is a small addon that reads `update_steps`.
- **Settings before the first session.** `session/options` cannot be answered until a session was started in that run of the adapter.
- **A v1 adapter that asks the client to read files or run commands** (`fs/*`, `terminal/*`). The greeting says the daemon does neither.
- **Antigravity through anything but a free account**, and on any machine but this Mac.
