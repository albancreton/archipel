# archipel, for coding agents

Read this first if you were asked to build something with this library, or to change it.

## What it is

A library for apps that show and drive the agent loop of terminal coding harnesses (Claude Code, Codex, OpenCode, Pi, Antigravity): messages, reasoning, tool calls, approvals, questions, plans, subagents.

- A **daemon** (`archipeld`, Rust) runs the harnesses, logs everything they say, and keeps sessions alive while apps come and go.
- **Apps** connect to it with a client SDK (TypeScript or Swift) and may draw sessions with a component kit (React, SwiftUI or GPUI).
- The messages are **ACP v2** plus a few additions under `_archipel/`.

## Start from an example

Each of these is small. Copy the one that matches the task. The last column says how far the repository's own tests check it.

| To do this | Start from | Checked by |
|---|---|---|
| Follow and drive a session from Node, Electron or React Native | `examples/node/chat.ts` | A test runs it against the fake agent |
| Start the daemon from the app when none is running | `examples/node/daemon.ts` | A test starts a daemon with it, then finds that one |
| The same from a macOS app in Swift | `examples/swift/Daemon.swift` | A test starts a daemon with it, then finds that one |
| Reach a daemon on another machine from an iOS app, or any app with its own SSH library | `examples/swift-ssh` (a package of its own) | Its own test, on macOS: a session through a real SSH server on loopback and the fake agent. Not run on a phone |
| Add an item kind or a method from a separate program, in any language | `examples/node/extension.ts` | A test runs it and reads its item in an app |
| Host the daemon inside a Rust program | `examples/embedded-daemon` | Its own test, in-process and through the socket |
| Change, stop or answer what the harness and the apps say to each other; fix a harness fault | `examples/own-daemon` (an addon) | Its own test |
| Draw a session in a browser with React | `ui/react/demo/live.tsx` | Tests click through it in a real browser against the fake agent |
| Draw a session in a macOS or iOS app with SwiftUI | `ui/swift/Demo/ArchipelChatDemo.swift` | Compiled only. Tests press the views it uses |
| Draw a session in a GPUI app (Rust) | `ui/gpui/live/examples/chat.rs` | Compiled, and started once by hand against the fake agent. A test drives the chat it uses through a whole turn against the fake agent |
| Run the daemon as a service (launchd, systemd) | `examples/service/` | The launchd file is linted, and was loaded and exercised by hand once. The systemd file was never loaded |

How to run each is at the top of the file, or in the README next to it.

The three ways to run the daemon, and when each fits:

| Way | Sessions live as long as | Choose it when |
|---|---|---|
| A service | The machine is on | Sessions must outlive every app, or the machine is reached remotely |
| Started by the app | The app runs (or longer, if asked) | The app should work without an install step |
| Inside a Rust program | That program runs | You want one binary and are writing Rust |

## Check your work without spending money

A **fake agent** replays a recorded session, so an integration can be run end to end with no model and no account:

```sh
cargo build
target/debug/archipeld --home /tmp/try --fake dev/testdata/transcripts/claude-v2/approval_command.ndjson --fake-speed 0 &
node examples/node/chat.ts --home /tmp/try --mode default --approve allow-once "anything"
```

- The recordings are in `dev/testdata/transcripts/claude-v2/` (17 of them: `simple`, `approval_command`, `question`, `plan`, `subagent`, `interrupt`, …). `codex-v2/`, `pi-v2/`, `antigravity-v2/` and `opencode-v2/` next to it hold Codex's, Pi's, Antigravity's and OpenCode's.
- The fake agent follows its recording: it waits for the kinds of messages the recording has, in that order, and answers with what was recorded. What you send does not matter; the order of the steps does. `approval_command` is: new session, set the mode, one prompt, one approval. If your program hangs against the fake, it sent a step the recording does not have or skipped one.
- Use a real harness only when the task depends on its behaviour, and then its cheapest model. `dev/conformance/` holds the live checks.

## Build and test

| Language | Check | Test |
|---|---|---|
| Rust | `cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings` | `cargo test --workspace` |
| TypeScript | `pnpm -r check` | `pnpm -r test` (run `cargo build` first: several tests start `target/debug/archipeld`) |
| React in a browser | | `pnpm test:browser` in `ui/react` (after `cargo build`, and once `npx playwright install chromium-headless-shell`) |
| Swift | | `swift test` (also after `cargo build`) |
| The SSH example (a package of its own, in `examples/swift-ssh`) | | `swift test` there (also after `cargo build`; downloads an SSH library the first time) |
| GPUI kit (a workspace of its own, in `ui/gpui`) | `cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings` there | `cargo test --workspace` there (also after `cargo build` at the root) |

On Linux the build needs the OpenSSL headers and `pkg-config` (`apt install libssl-dev pkg-config` on Debian and Ubuntu); the Rust client uses the system's TLS for `wss://` addresses. macOS needs nothing extra.

**Releases.** The version is `version` under `[workspace.package]` in `Cargo.toml`; `archipeld --version` and `archipel --version` print it. `dev/scripts/release.sh`, run on an Apple-silicon Mac from a pushed `main`, tags `v<version>`, builds `archipeld` and `archipel` for Linux (x86-64 and ARM, static) and macOS (Apple silicon and Intel) and publishes them with a `SHA256SUMS` file. It is run by hand: the same builds took over twenty minutes on a GitHub runner. The version is also in the recorded daemon output (`dev/testdata/daemon`), so after changing it run `UPDATE_VECTORS=1 cargo test -p archipel-server --test daemon` and check that nothing else moved.

Node 22.18 or later runs the TypeScript sources directly; there is no build step. `just` lists the same commands if it is installed.

## What the types do not tell you

**Sessions and items**
- A session's content is a list of **items** in order (`session.items()`), each with a kind (`userMessage`, `agentMessage`, `agentThought`, `toolCall`, `terminal`, `plan`, `subagent`, …) and an id. Items change while they stream. Draw from the current state after each change; do not append per update.
- **Every item has a stamp**: when it was said (`at`), when it last changed (`until`, for a request when it was answered), both in milliseconds since the Unix epoch, and the session's `model` setting when it first appeared (`session.items()[i].stamp` in TypeScript, `state.stamp(of:)` in Swift, `SessionState::stamp_of` in Rust). A replay gives the same stamps as the live session. A turn's duration is the `until` of its last item minus the `at` of its user message. `model` is the value of the setting (`haiku`), whose name is in the session's `configOptions`; a subagent's items have none. A session loaded from a harness's own history has the time it was loaded, not the time it was said (`docs/research/48`).
- Draw a kind you do not know as a generic item, do not drop it. Extensions and addons add kinds named `x.<namespace>.<name>`.
- `prompt` resolves when the agent has taken the message, not when the turn is over. The turn is over when `turnState` is `idle`. By the time `prompt` resolves the turn has started: the state reads `running` (or `requires_action`), or `idle` with a stop reason if the turn was that short, so "send, then wait for `idle`" waits for that turn. A message that starts no turn resolves after two seconds (the addon `acp.running-when-taken`, `docs/research/49`).
- Text is the agent's Markdown source. The kits draw it as Markdown without ever building HTML from it; an app that draws text itself must not insert it as HTML either.

**Approvals and questions**
- They arrive as requests (`session.pendingRequests()`), and the turn waits in `requires_action`. Every attached app gets them; the first answer counts and the others are told.
- A request stays open while no app is attached. An app that attaches later gets it.

**Connections**
- The local socket (`~/.archipel/daemon.sock`) gives full control and is readable only by its owner. A WebSocket connection is as limited as its token: `observe` reads, `interact` also acts, `extend` also acts as an extension, `admin` also deletes sessions. An `observe` connection starts no agent: it sees the sessions in the daemon's log, and a harness's own sessions only while that agent runs.
- From another machine, the way in is SSH: the app runs `archipel connect --stdio` on the daemon's machine and speaks to the local socket through it (`commandTransport` in TypeScript, `CommandTransport` and `StreamTransport` in Swift, `Endpoint::Command` in Rust). The WebSocket is not encrypted and only listens on loopback; it is for a browser page on the same machine (`docs/remote.md`).
- A session can be deleted by another app at any time. The SDKs then set `removed` on it, end any `until` wait, and stop following it (`onSessionRemoved` in TypeScript; in Swift it also leaves `client.sessions`). What it held stays readable; acting on it fails.
- After a disconnect the SDKs reconnect and continue from the last item they had. An app does not replay by hand.
- A browser page needs the daemon started with `--ws-origin` for its origin, and sends its token as a subprotocol (`docs/remote.md`).

**Harnesses**
- **The daemon finds the harnesses it knows by itself.** With no `agents` in `config.json`, it offers Claude Code, Codex, OpenCode, Antigravity and Pi (`crates/archipel-agents/src/catalog.rs`): those whose program it finds are used, the first of them is the default agent, and the others are listed by `client.agents()` as `not_installed` with `source: "discovered"` and an `install` line, and never started. Programs are looked for on `PATH`, then where npm, nvm, Volta, Bun, Homebrew and the harnesses' installers put them, and in `<home>/adapters/node_modules/.bin`; again each time apps list the agents, so one installed later needs no restart. Each entry also has `program` (the path found) and `login` (how to sign in). A `config.json` with `agents` offers only those, unless it also says `"discover": true`. `archipeld agents` prints what the daemon would offer and where it found each program, without starting anything (`docs/research/46`).
- **The daemon installs the adapters itself; an app does not keep its own list.** Claude Code, Codex and Pi are driven through an npm adapter (`claude-agent-acp`, `codex-acp`, `pi-acp`) that their own installers do not bring. When the harness is there without its adapter, `detail` says so and `install` names the adapter alone. `archipeld adapters install` installs, in one npm call into `<home>/adapters`, the adapter of every harness that is on the machine (Claude Code's always); with ids, those (`--dry-run` says what and why). An app does the same for one agent with `client.installAgent(id)` (`_archipel/agents/install`, admin scope) when the agent says `installable`. npm and Node are found like the agents' programs and never installed: the app that hosts the daemon makes sure they exist (`docs/research/47`).
- Claude Code is driven through an adapter that is an npm package and needs Node 22 or later: `npm install -g @agentclientprotocol/claude-agent-acp`. After that one command a real session works. `archipeld --help` documents `config.json`.
- Any other ACP adapter is one entry in `config.json` with its `command` and no `profile`. It may speak ACP v2 or v1: the daemon asks when it starts it and translates v1 (`docs/research/41`).
- OpenAI's Codex is driven that way, with no launcher of its own: `npm install -g @agentclientprotocol/codex-acp` (it brings Codex with it), signed in with `codex login`; in a config that lists agents, `{"id": "codex", "command": "codex-acp"}`. Its adapter speaks ACP v2. Seventeen recorded sessions of it are tested (`dev/testdata/transcripts/codex-v2`), and `dev/conformance/` has its live checks. Its adapter says everything in ACP's own kinds; two addons (`codex.*`) change what Codex does by design: a stopped turn's command is cancelled instead of left running in the background, and a turn reads `requires_action` while a question is open, where Codex says `running`. Two things stay different from Claude: `read-only` is the mode that asks before a command writes, and the Luna models do not ask at all; and refusing an approval ends the turn (`docs/research/43`).
- Google's Antigravity is driven that way, with no launcher of its own: `agy acp` (`{"id": "antigravity", "command": "agy", "args": ["acp"]}` in a config that lists agents), with `agy` installed and signed in. Fourteen recorded sessions of it are tested (`dev/testdata/adapters/antigravity-v1`), and `dev/conformance/` has its live checks. Its adapter says steps, subagents, questions and command output as plain tool calls; four addons (`antigravity.*`) turn them into a `plan` item, a `subagent` item, a question form and a `terminal` item. Two limits stay: a command's output arrives when the command ends, and nothing of what a subagent does is shown.
- OpenCode is driven that way, with no launcher of its own: `opencode acp` (`{"id": "opencode", "command": "opencode", "args": ["acp"]}` in a config that lists agents), with OpenCode installed (its installer puts it in `~/.opencode/bin`, where the daemon looks) and signed in (`opencode auth login`). Its adapter speaks ACP v1. Fourteen recorded sessions of it are tested (`dev/testdata/adapters/opencode-v1`), and `dev/conformance/` has its live checks. Approvals, questions (forms), commands, edits and web searches arrive in ACP's own kinds; two addons (`opencode.*`) show each subagent in a session of its own, from notifications OpenCode only sends when asked, and send a message typed during a turn as steering, since OpenCode refuses a second prompt. Three things differ from Claude: its `build` mode runs every command without asking unless its `permission` config says `ask` (`OPENCODE_CONFIG_CONTENT` in the entry's `env` will do); its subagents work on after the turn that started them, and the agent says their result later without a prompt; and refusing an approval ends the turn (`docs/research/45`).
- **`archipel agents` is the first thing to run against a real daemon.** It starts every agent and prints `ready`, `needs_login`, `not_installed` or `error` with the reason, and how to install or sign in. It fails unless every agent is ready, leaving out a discovered harness that is not installed, and one at least is. The daemon only learns whether an agent can start when it first needs it, so without this a missing adapter shows up as a failed first message. The reason of an adapter that stopped by itself is how its program ended and the last it printed on stderr; the request that needed the agent fails with the same text.
- An adapter has 60 seconds to answer when it is started (`startTimeoutSeconds` in `config.json`). One that takes longer is stopped, and what waited for it fails.
- `archipeld` does not start on a `config.json` it cannot mean: a key it does not know, two agents with one id, a key the agent's profile would not use. `agents` may be left out; the file's other keys then apply to the harnesses the daemon finds, and to `--fake`.
- **Not every harness can do everything.** `client.agents()` gives each agent's `capabilities` once it has started: `session.title` (rename, `client.setTitle`), `session.delete` (`client.deleteSession`), `session.options` (settings before a session exists, `client.sessionOptions`). Claude Code and Codex have all three; OpenCode can delete but not rename; Pi can neither rename nor delete, and neither can Antigravity. Antigravity's and OpenCode's settings are known once they have started a session. A call the harness lacks fails with code -32601, so check before showing the button.
- A new session uses the account's default model, which may be an expensive one. Set the model before the first message when cost matters: `session.setConfigOption("model", "haiku")`.
- A daemon started by a service manager does not have your shell's `PATH`. The daemon looks for programs where installers usually put them as well, and starts one found there with its folder first on its `PATH`; a harness that needs a program kept elsewhere still needs the service's `PATH` (`examples/service/README.md`). `archipeld agents`, run with the service's environment, shows what is found.
- **When an agent does not start or a session misbehaves, read what the daemon says.** `archipeld` writes one line per event to stderr: an agent started, ready, or stopped with the reason; an app connected, left, or dropped for not reading; a session made or removed; a store failure; a token refused. `--log debug` (or `ARCHIPEL_LOG=debug` in its environment) adds what is dropped, skipped or held by an addon, and what the fake agent refused because its recording has something else at that point; `trace` adds a line per message with its kind. No level shows a token or what a message holds. `archipeld --help` has the levels.
- A session that another process of the harness has open (its own terminal UI, say) is refused with error `-32004`. Offer a fork (`session.fork()`); the kits already do.
- When the daemon cannot write its log (a full disk), a prompt is refused with error `-32005` (`error.storage` in the SDKs) and the agent never gets it. If that starts in the middle of a turn, `session.error` is set until updates arrive again; the kits' chat views show both. An answer to an approval or a question given meanwhile is not taken either: the agent does not get it, the request stays open, and `session.error` says so, so the user answers again once the log works. The same code answers an attach or a `session/resume` whose log cannot be read (nothing is replayed then), and a `session/delete` when the harness has deleted the session and the daemon's copy could not be removed: the session stays listed, and deleting it again removes the copy.
- A harness's session is loaded whole or not at all. If one entry of its history could not be stored while it was loaded, the attach that waited fails with `-32005` and the session stays the harness's (`logged: false`): attach again and it is loaded from the start. The same code answers every request about a session whose partial copy the daemon could not remove, until it can, and, when a daemon starts with a store that cannot say which sessions were left half loaded, every attach and `_archipel/sessions/list` until it can.
- A session id means one session. When two agents list a session of the same id, the list shows it for the agent that listed it first and leaves the other out; a `session/new` whose agent returns an id another agent's session has is refused. A `session/new` or `session/fork` also fails with `-32005` when the store cannot say whether the id is taken.
- `client.agents()` reports each agent as `not_started`, `starting`, `ready`, `needs_login`, `not_installed` or `error`. `not_started` is not a fault: the daemon starts an agent on the first request that needs it. An adapter that can be asked whether the user is signed in (ACP `auth/status`: Claude Code and Codex) is `starting` until it has answered, so it never reads `ready` while signed out. OpenCode, Antigravity and Pi cannot be asked: signed out, they read `ready` until a request is refused with -32000 (`docs/research/49`).
- For a long session list, `sessionsPage({ limit, cursor })` returns a page and a `nextCursor`. `listSessions()` still returns everything.
- A session started in the harness's own UI shows up in the session list and is loaded the first time it is opened.
- Pi runs one process per session and is stopped when idle.
- When the daemon or an adapter stops, running turns end as interrupted. Sessions and their history stay, and the next message starts the adapter again. An adapter runs in a process group of its own: when it is stopped, it and everything it started are asked to end, and killed two seconds later.

## If you change the library itself

- **A look that one app wants is a view in that app, never a setting in a kit.** The SwiftUI kit lets an app replace any row (`TimelineViews`) and gives it the models and parsers to draw its own (`ArchipelChatCore`). `ArchipelTheme` holds only what every view shares; do not add a field or an environment flag to it for one app.
- **A fix for something a harness, an adapter or ACP gets wrong is an addon, never a change to the daemon's core.** So is an optional feature. Only bugs of this library are fixed in the core. `docs/design/addons.md` has the interface; `crates/archipel-addons` has the shipped ones, one file each.
- **A harness is a launcher and a folder of addons.** The launcher starts its processes (`crates/archipel-agents`; the generic one does for most, Pi and Claude have their own). Everything the harness says in a way of its own is put right by addons in `crates/archipel-addons/src/<harness>/`, not in the launcher (`docs/research/42`).
- The Rust core, the TypeScript SDK and the Swift SDK hold the same state for the same messages. `dev/testdata/states` is the reference all three are tested against. After changing the schema run `just gen` (or the two commands under `gen` in the `justfile`).
- **The libraries never print.** What the daemon does is said as `tracing` events (`tracing::info!` and the like), with the ids as fields (`app`, `agent`, `session`, `addon`, `error`) and never a token, a pairing code or what a message holds. One event per message is `trace`. Only `archipeld` installs a subscriber; `archipel-schema`, `archipel-core` and `archipel-addon-api` do not depend on `tracing`. `crates/archipel-server/tests/events.rs` checks the events an operator relies on.
- An example that no test runs goes stale without anyone noticing. Add the test with the example, and say in the table above how far it is checked.
- Decisions and their reasons are written down in `docs/research/NN-*.md`, and commits say why. Start with `docs/research/19-where-things-stand.md`, then `docs/design/daemon.md`.
- Two scripts say whether the addon system's tests are enough: `dev/scripts/addon-coverage.sh` and `dev/scripts/addon-mutations.py`.

## Where things are

| Path | What |
|---|---|
| `crates/` | The Rust workspace. `archipeld` is the daemon program, `archipel` a command-line client (both have `--help`), `archipel-server` the daemon as a library |
| `clients/ts`, `clients/swift` | The client SDKs. Their READMEs have a ten-line example and a file table |
| `ui/swift/Sources/ArchipelChatCore` | What a SwiftUI chat needs besides its looks, with no view in it (composer model, settings, timeline rows, parsers). `ArchipelUI` is built on it; an app with its own views uses it alone |
| `ui/react`, `ui/swift`, `ui/gpui` | The component kits. `ui/gpui` is a Cargo workspace of its own, so the daemon's build does not carry GPUI; its `live` crate follows a daemon from a GPUI app. `ui/COMPONENTS.md` describes every component a set needs, for anyone making or redesigning one |
| `ui/themes` | Looks for the kits, one folder per theme with its DESIGN.md and a version per kit (`slate/react`, a stylesheet; `slate/swift`, the `ArchipelSlate` library; `slate/gpui`, the `archipel-gpui-slate` crate) |
| `schema/` | The data model: the pinned ACP v2 schema, the state rules and archipel's additions, that the types of all three languages are generated from |
| `examples/` | What the table above points to |
| `dev/` | What exists to test and maintain the library, not to use it (`dev/README.md`) |
| `dev/testdata/` | Recorded sessions, and the state each must produce |
| `dev/conformance/` | Live checks of the real harnesses (Claude Code, Codex, Pi, Antigravity) against a recorded baseline |
| `dev/record/` | Records sessions of the real adapters into `dev/testdata/` |
| `dev/watch/` | Looks for new versions of the adapters, harnesses and ACP, and writes down what changed |
| `dev/scripts/` | Releases, scrubbing recordings, and the two checks of the addon tests |
| `docs/design/` | The daemon's design, and the addon interface |
| `docs/research/` | How each decision was reached, in order. `docs/README.md` indexes them |
