# testdata

Recorded sessions and what the core makes of them. Shared by the Rust core and, later, every client SDK.

## transcripts/

One file per recorded session: every JSON-RPC message between a client and an ACP adapter.

- Line 1 is a header: `{"transcript":1,"scenario":…,"agent":…,"harness":…,"adapter":…,"protocol":2,"model":…,"prompts":[…],"recordedAt":…}`.
- Every other line is a frame: `{"dir":"in"|"out","t":<ms since start>,"m":<the JSON-RPC message>}`. `in` is from the agent.
- Email addresses are replaced with `user@example.com`, and account status messages are left out.
- Before a recording is committed, `dev/scripts/scrub-recordings.py` takes out what is personal: the home folder and project paths (now `/work/…`), the account's plan, and commands that come from plugins. Then `just vectors` remakes what is derived from it.

| Set | Recorded from | With |
|---|---|---|
| `claude-v2/` | Claude Code 2.1.330 through `@agentclientprotocol/claude-agent-acp` 0.109.1, ACP v2, Haiku | `dev/record/v2rec.mjs` |
| `codex-v2/` | Codex 0.172.0 through `@agentclientprotocol/codex-acp` 2.12.1, ACP v2, GPT-6.1 Terra. The same seventeen scenarios as Claude's | `AGENT=codex node dev/record/v2rec.mjs` |
| `pi-v2/` | The Pi recordings in `adapters/pi-v1`, as the Pi profile translates them to ACP v2. Pi's banner, queue notices and queue data are still in them: the `pi.*` addons take those out, in the daemon | the test `recorded_pi_sessions_come_out_as_acp_v2` |
| `antigravity-v2/` | The Antigravity recordings in `adapters/antigravity-v1`, as any ACP v1 adapter is translated to ACP v2. Steps, subagents and questions are still tool calls in them: the `antigravity.*` addons change that, in the daemon | the test `a_v1_adapter_is_translated_without_being_told_so` |
| `opencode-v2/` | The OpenCode recordings in `adapters/opencode-v1`, translated the same way. OpenCode's notifications about its subagents (`opencode/session/child_update`) are still in them: the `opencode.subagent-sessions` addon turns them into subagent sessions, in the daemon | the same test |
| `handwritten-v2/` | Nothing: these two are written by hand, in the same format. They hold what ACP and the daemon allow and no harness has sent in a recording, so that the core and both SDKs are held to one answer for it | a text editor |

The hand-written transcripts:

- `permission_subjects`: permission requests about a tool call, about a command (with and without a tool call id), about nothing (`subject` absent, and `null`), and about a kind of subject nobody knows (`_custom`); one of them is left unanswered. Every one must be recorded as a request, and only the first makes a tool call.
- `unusual_updates`: terminal output where a chunk is not base64 (it is taken as the text itself, and the chunks around it stay readable); an extension's item built by the rules its updates carry (an upsert, an upsert of one field, an append, a replacement, and a rule whose optional value is absent); and updates that carry a rule and must not be applied, because their kind does not start with `x.` or the rule cannot be read.

The daemon's tests and the kits' tests name the sets they run, and do not run this one: it has no `initialize` and cannot stand in for an adapter.

The scenario names and several prompts are taken from or modelled on T3 Code's replay fixtures (MIT, Copyright (c) 2026 T3 Tools Inc.).

To add a scenario, add it to `v2rec.mjs`, run `node v2rec.mjs <name>` (a live, paid call), then `just vectors` and read the new file in `vectors/`.

A transcript can also stand in for an adapter: `archipeld --fake <transcript>` replays it, and the daemon's tests do the same in-process (`archipel-agents`, `fake`).

## adapters/

Recordings of adapters that do not speak ACP v2, in the same file format.

- `pi-v1/` holds twelve sessions of Pi 1.6.0 through `pi-acp` 0.0.35 (ACP v1). They are the input of the Pi profile's tests; its output is `transcripts/pi-v2/`.
- `antigravity-v1/` holds fourteen sessions of Google's Antigravity CLI (`agy acp`, ACP v1) on Gemini 3.8 Flash, made with `dev/record/v1rec.mjs`: twelve with 1.5.18, and two recorded again with 1.5.20: `question`, with the answer as a second message, and `plan`, in an empty folder outside any repository (the first one held this repository's `git status`). They are the input of the tests of the v1 translation (`crates/archipel-agents/tests/v1.rs`), which has no code for Antigravity; its output is `transcripts/antigravity-v2/`.
- `opencode-v1/` holds fourteen sessions of OpenCode 2.4.3 (`opencode acp`, ACP v1) on DeepSeek V4.1 Flash through OpenCode Go, made with `AGENT=opencode node dev/record/v1rec.mjs` in an empty folder outside any repository. The recorder greets it as the daemon does: forms offered, and its subagents' updates asked for. The approval scenarios ran with a config that asks before commands and edits (OpenCode's `build` agent asks nothing by default). Their output is `transcripts/opencode-v2/`.

## vectors/

For each transcript, a plain-text rendering of the state the core ends with: the items in order, tool output, approvals and their answers, subagent sessions indented, and the final session state. These files are the expected results of the test `rendering_matches_the_vectors`.

They are meant to be read. To check the core, open a vector next to what the harness showed for the same prompt.

After a deliberate change to the core or to the rendering, run `just vectors` and review the diff before committing.

## states/

For each transcript, the exact state the core ends with, as JSON. The client SDKs in other languages apply the same transcript and must get exactly this.

## daemon/

For seven sessions, what an app sees through the daemon: `live.ndjson` (the session as it happened), `replay.ndjson` (the same session read back by an app that attached later), and `state.json` (what both must end in). Written by the daemon's tests.
