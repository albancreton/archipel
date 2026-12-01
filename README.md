# archipel

Build your own app around terminal coding agents.

Claude Code, Codex, OpenCode, Pi and the other coding harnesses each come with their own interface: a terminal UI, an IDE panel, a web page. archipel lets you make yours. It runs the harnesses for you and gives your app their agent loop as structured content: messages, reasoning, tool calls with their diffs and command output, approvals, questions, plans, todos and subagents. Your app draws them and answers them, on the same machine or from another one.

What [libghostty](https://ghostty.org) is to a terminal, archipel tries to be to coding-agent chat: the hard part done once, with thin apps on top, whether in Swift, React, Electron, React Native or Rust.

```
  your apps                          archipeld                      harnesses
 ┌────────────────┐                ┌───────────────────┐         ┌──────────────┐
 │ macOS / iOS    │──┐             │ runs the agents   │──ACP───▶│ Claude Code  │
 │ (SwiftUI kit)  │  │  local      │ logs every update │──ACP───▶│ Codex        │
 ├────────────────┤  ├─ socket ───▶│ keeps sessions    │──ACP───▶│ Pi           │
 │ Electron / web │  │  or SSH     │   alive           │──ACP───▶│ Antigravity  │
 │ (React kit)    │  │             │ fixes what each   │──ACP───▶│ OpenCode     │
 │                │  │             │                   │──ACP───▶│ any ACP      │
 ├────────────────┤  │             │   harness gets    │         │   adapter    │
 │ GPUI, CLI, …   │──┘             │   wrong (addons)  │         └──────────────┘
 └────────────────┘                └───────────────────┘
```

## What it gives you

- **One protocol for every harness.** Apps speak [ACP](https://agentclientprotocol.com) v2 with a few additions. Differences between harnesses, and their faults, are put right inside the daemon by small addons, so an app does not carry a branch per harness.
- **Sessions that outlive your app.** The daemon (`archipeld`) keeps agents running while apps come and go. An app that reconnects continues from the last update it had; an approval asked while no app was open waits for the next one.
- **Several apps on one session.** A phone and a laptop can follow the same session. Every app sees approvals and questions, the first answer counts and the others are told.
- **The harness's own history.** Sessions started in Claude Code's terminal, say, appear in the list and load when opened. One that is still open there can be forked and continued in your app.
- **State handled for you.** Client SDKs for TypeScript and Swift (and Rust) apply the updates and hold each session as an ordered list of items, identical across the three languages and tested against the same reference states.
- **Components, if you want them.** Kits for React, SwiftUI and GPUI draw a whole chat: timeline, Markdown, tool calls, diffs, terminal output, approval and question forms, settings bar, session list. Each is optional, and themable.
- **Remote access through SSH.** The daemon opens nothing on the network. An app on another machine runs `archipel connect --stdio` over SSH, which does the encryption and the authentication. A browser page on the same machine can use a token-scoped WebSocket instead.
- **Extensible without forking.** Separate programs, in any language, can add their own kinds of items and methods. Rust addons can change, stop or answer what passes between the harness and the apps.

## Harnesses

| Harness | How | Notes |
|---|---|---|
| Claude Code | `npm install -g @agentclientprotocol/claude-agent-acp` | Approvals, questions, plan mode, subagents, rename, delete |
| Codex | `npm install -g @agentclientprotocol/codex-acp` | Two addons make it behave like the others on interrupts and questions |
| Pi | `npm install -g @earendil-works/pi-coding-agent pi-acp` | One process per session, stopped when idle. No approvals or questions in Pi itself |
| Antigravity | Google's `agy` CLI | Addons turn its plain tool calls into plans, subagents, questions and terminals |
| OpenCode | OpenCode's installer | Approvals, questions as forms, subagents in sessions of their own and messages during a turn (two addons), delete. Asks before a command only where its `permission` config says so |
| Any other ACP adapter | One line of config | ACP v1 adapters are translated to v2 |

The first five need no configuration: the daemon looks for each one's program, uses those it finds and tells apps how to install the others (`archipeld agents` shows what it found where). Not every harness can do everything; `client.agents()` reports what each one can, so an app shows only the buttons that work.

## Try it

Download `archipeld` and `archipel` for macOS or Linux from the [releases](https://github.com/albancreton/archipel/releases), or build them with `cargo build --release`. Then, with Claude Code's adapter installed:

```sh
archipeld &                              # the daemon, at ~/.archipel
archipel agents                          # checks that each agent starts: ready, needs_login, not_installed, error
archipel new --mode default              # prints a session id; its first characters are enough
archipel prompt <id> "What does this repository do?" --watch
archipel answer <id> allow-once          # when it asks for an approval
```

Without spending anything: from a clone, the daemon can replay a recorded session in place of a real agent.

```sh
cargo build
target/debug/archipeld --home /tmp/try --fake dev/testdata/transcripts/claude-v2/approval_command.ndjson &
target/debug/archipel --home /tmp/try new --mode default
target/debug/archipel --home /tmp/try prompt <id> hello --watch      # stops at the approval
target/debug/archipel --home /tmp/try answer <id> allow-once
```

## In an app

TypeScript, for Node, Electron or React Native:

```ts
import { ArchipelClient, unixSocketTransport } from "@archipel/client";

const client = await ArchipelClient.connect({
  open: () => unixSocketTransport(`${process.env.HOME}/.archipel/daemon.sock`),
  name: "my-app",
});
const session = await client.newSession({ cwd: process.cwd() });
session.subscribe(() => render(session.items(), session.turnState, session.pendingRequests()));
await session.prompt("Run the tests and fix what fails");
```

Swift, for macOS and iOS:

```swift
let client = ArchipelClient(name: "MyApp") {
    try UnixSocketTransport(path: NSHomeDirectory() + "/.archipel/daemon.sock")
    // from another machine: CommandTransport(command: "ssh", arguments: ["myhost", "archipel", "connect", "--stdio"])
}
try await client.connect()
let session = try await client.session(try await client.refreshSessions()[0].id)
try await session.prompt("Run the tests")
```

With the React kit, a full chat is one component:

```tsx
const { conversation, actions } = useSession(session);
return <ChatView conversation={conversation} actions={actions} />;
```

The daemon can run as a service (launchd, systemd), be started by your app when none is running, or live inside a Rust program. [`examples/`](examples) has a small, tested program for each.

## Status

Version 0.4.0. It works end to end and is tested in three languages, against recorded sessions of five harnesses and live against the real ones, but it is young and its interfaces still change.

- macOS and Linux. Not Windows yet.
- The daemon and the command-line client are released as binaries. The SDKs and kits are not on npm or crates.io yet: use them from a clone, or the Swift package by its Git URL.
- ACP v2 is itself a preview, pinned to one revision.

## Documentation

| Read | For |
|---|---|
| [`AGENTS.md`](AGENTS.md) | Building with archipel, or directing a coding agent to: which example for which task, testing at no cost, and what the types do not tell you |
| [`clients/ts`](clients/ts), [`clients/swift`](clients/swift) | The client SDKs |
| [`ui/react`](ui/react), [`ui/swift`](ui/swift), [`ui/gpui`](ui/gpui), [`ui/COMPONENTS.md`](ui/COMPONENTS.md) | The component kits, and what a kit needs |
| [`docs/remote.md`](docs/remote.md) | Reaching a daemon from another machine or a browser |
| [`docs/design/`](docs/design) | How the daemon and addons work |
| [`docs/README.md`](docs/README.md) | How the project was built: decisions, research notes, what was tested |
| [`dev/`](dev) | Recorded sessions, live checks of the harnesses, release scripts: for changing the library, not using it |

`archipeld --help` and `archipel --help` document both programs.

## Licence

Licensed under either of Apache License, Version 2.0 ([`LICENSE-APACHE`](LICENSE-APACHE)) or MIT licence ([`LICENSE-MIT`](LICENSE-MIT)), at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this work, as defined in the Apache-2.0 licence, shall be dual licensed as above, without any additional terms or conditions.

Files derived from other projects keep their own notices. Scenario prompts in `docs/research/spikes/acp-probe/scenarios.json` are taken from or modelled on T3 Code's replay fixtures (MIT, Copyright (c) 2026 T3 Tools Inc.).
