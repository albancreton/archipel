# A harness is a launcher and a folder of addons

_2026-11-28. Asked by the user: Antigravity cannot ship without questions, plans, subagents and command output, so should each harness not be an addon of its own, Pi and Claude included? Checked by `cargo test --workspace`, by the recorded sessions through the daemon program, and live against `agy` 1.5.20 (a free account) and Pi on a local model._

## The answer

Not one addon per harness, because a harness is two different things:

| Part | Can an addon do it? | Where it is |
|---|---|---|
| Putting right what the harness says in its own way | Yes. An addon sees every message and may change, drop, hold or add | `crates/archipel-addons/src/<harness>/`, one file per fault |
| Starting and stopping its processes | No. An addon only sees messages | A launcher in `crates/archipel-agents` |
| Speaking ACP v1 | It is not particular to a harness | `v1.rs`, for any adapter |

So a harness is a launcher and a folder of addons. Most harnesses need no launcher of their own: Antigravity uses the generic one. Pi has one because it runs a process per session, Claude because of an environment variable and a look at Claude Code's own list of running processes.

Giving addons the means to start processes was considered and left out. Only two harnesses need a launcher, and Antigravity shows a new one can do without.

## Antigravity: four addons

Each turns a plain tool call of Antigravity's adapter into the kind ACP has for it, the same kind Claude's adapter sends.

| Addon | From | To |
|---|---|---|
| `antigravity.steps-as-plan` | `update_steps` tool calls, each with the whole list | One `plan` with entries, replaced each time the steps change. The tool call is dropped |
| `antigravity.subagent-item` | An `invoke_subagent` tool call that completes at once | A subagent session with its role as title and its task as a message, in the parent's session and in its own. The tool call is dropped |
| `antigravity.command-terminal` | A command's result as text for the model: times, "Command exited with code 0.", a sandbox hint, then the output | A `terminal` with only what the command printed and the exit code. The tool call points at it |
| `antigravity.question-form` | An `ask_question` tool call left `pending`, the question as text, and the end of the turn | An `elicitation/create` form with the options, while the turn waits in `requires_action` |

How the question works, since it is the only one that does more than rewrite:

1. The addon notes the pending `ask_question` call. When the turn ends with `end_turn`, it holds that last update, says `requires_action`, and asks the form.
2. An accepted form is sent to the agent as the next message, by the daemon as if an app had sent it. Antigravity takes that message as the answer and completes the tool call itself; this was recorded (`question`, now with two prompts). Once the agent has the message, the held end of the turn is discarded, so the turn ends once.
3. A declined or cancelled form, or stopping the turn, lets the held end through and marks the call cancelled.
4. A message the user writes while the form is open is the answer: the form is taken back and the message goes on as it is.

What stays as it is:

- **A command's output arrives when the command ends.** The adapter sends nothing before. No addon can change that.
- **Nothing of what a subagent does is shown**, nor when it is done or what it answered. The item counts as running until the turn that started it ends.
- **The question is also in the agent's message**, as the text the adapter wrote ("- [1] Red"). Telling that text from an ordinary message is a guess, so it is left.
- **A form with several choices per question** is described as ACP says (`type: array`), which the React kit draws as a text field today.
- **A question that is open when the daemon restarts** ends with the turn, like any open request.

Two things were added to the addon system, because without them these could not be addons:

- **`cx.withdraw(id)`** takes back a question an addon asked and nobody answered. The log records it as cancelled by the addon. Only the asker can.
- **A subagent an addon announces is a session.** The daemon noted a child session only when the adapter's own update announced it, so an addon could announce a subagent but not add anything to it.

Both have a test in `crates/archipel-server/tests/addons.rs` and lines in `dev/scripts/addon-mutations.py` (15 of 15 broken rules are noticed).

## Pi: three fixes moved out of its profile

The Pi profile predates the addon system and did three things an addon can do. They are addons now, and the profile's translation of updates is the generic one.

| Addon | What it does |
|---|---|
| `pi.own-notices` | Drops Pi's startup banner (text outside a turn) and its queue notices ("Queued message (position 1)."), and gives what follows a notice a message id of its own |
| `pi.tool-names` | Gives a tool call's first update the tool's name: the title, or `bash` for a command |
| `pi.queue-data` | Takes `_meta.piAcp` out of `session_info_update` and drops one without a title |

What stayed in the profile, and why:

- **One process per session, stopped when idle.** Processes.
- **The banner before a session exists.** Pi prints it before `session/new` is answered, when there is no session to say it in.
- **The replay of a reload nobody asked for.** The profile reloads a session in a new process by itself; that replay never leaves it.
- **The configured model, selected after `session/new`.** It comes from `config.json`, which an addon does not read.

The behaviour did not change. Every one of the twelve stored Pi conversations, as the old profile produced it, was compared with what the new profile produces passed through the three addons: the same messages in the same order, apart from the ids of messages.

What `dev/testdata/transcripts/pi-v2` holds did change: it is what the profile passes on, so the banner, the notices and the queue data are in it now, as Antigravity's tool calls are in `antigravity-v2`. The states and renderings made from them (`dev/testdata/states`, `dev/testdata/vectors`) show them too. An app never sees them: the fake agent's recordings pass the same addons.

## How it is checked

- **Each addon's own tests**, with made-up messages and with the recorded sessions (`cargo test -p archipel-addons`, 36 tests).
- **Through the daemon program**: `crates/archipeld/tests/harness_addons.rs` plays recorded Antigravity and Pi sessions against `archipeld` and reads what an app is sent: the plan, the subagent, the terminal, the question answered and declined, and Pi without its banner.
- **Live**, in `dev/conformance/`, each with the addon on and off:

| Scenario | With the addon | Without |
|---|---|---|
| `todos.listed` (Antigravity) | One plan, entries `completed`, `pending`, `pending` | No plan |
| `subagent.shown` (new) | One subagent, `idle` after the turn, its task shown | None; a tool call "Run invoke_subagent" |
| `question.asked` (new) | A form with Red and Blue while the turn is `requires_action`; the agent got the answer; the call `completed` | No form; the call `pending` |
| `shell.output_streams` (Antigravity) | One terminal with the command's output only | No terminal |
| `shell.output_streams` (Pi) | Every tool call has a name | None has |
| `turn.message_while_busy` (Pi) | No queue notice in the agent's words, no queue data on the title | Both |

## Not done

- **Claude's baseline does not have the two new scenarios** (`subagent.shown`, `question.asked`) or the new facts. They will show as new on its next run.
- **Antigravity's recordings are of two versions.** `agy` updated itself to 1.5.20 between the two days; only `question` and `plan` were recorded again, `plan` in an empty folder outside any repository because the first one held this repository's `git status`. `dev/watch/sources.json` still names 1.5.18.
- **Claude has no addon folder.** Its profile holds no message fix to move.
