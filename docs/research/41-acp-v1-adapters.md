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

## Not done

- **Whatever Pi never sent.** `authMethods` are not passed on (the answer says none), modes are dropped, and of the adapter's capabilities only images are reported. Antigravity has sign-in methods, and session `resume`, `close` and `list`.
- **Recordings of Antigravity**, and so any test of it. The live run above is the only evidence.
- **What Antigravity sends that is its own**: the path in a `read` call's title is relative to somewhere else (`../../../../private/tmp/…`), and command output arrives as text in the tool call, not as a terminal. Plans, subagents and questions were not tried.
- **A v1 adapter that asks the client to read files or run commands** (`fs/*`, `terminal/*`). The greeting says the daemon does neither.
