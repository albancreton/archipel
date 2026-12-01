# The daemon finds the harnesses it knows

_2026-12-01. Asked by the user: archipel should advertise every harness it can talk to and find those installed on its machine, instead of each one being a config entry written by hand. Checked by `cargo test --workspace`, the React, Swift and GPUI kit tests, and by hand: a daemon with no config, started with `PATH=/usr/bin:/bin` as a service would be, found OpenCode and Antigravity where their installers put them, and `archipel agents` reported both `ready`._

## The answer

- **A catalog of the harnesses this library drives** (`crates/archipel-agents/src/catalog.rs`): Claude Code, Codex, OpenCode, Antigravity and Pi, each with its program, its arguments, how it is started (the Claude profile, the Pi profile, or a plain ACP adapter), how to install it and how to sign in. These are the five with a launcher, addons and recorded sessions here; adding a harness is adding a row next to its addons (`research/42`).
- **A `config.json` without `agents` offers all of them.** Those whose program is found are used. The default agent is the first whose program is there. The others are listed and never started.
- **A `config.json` with `agents` offers only those**, as before. `"discover": true` adds the known harnesses the list does not name; a listed agent with a known id takes that harness's place, which is how one is given `env` without writing out the other four.
- **Apps are told everything in `_archipel/agents/list`.** Four new fields of `AgentInfo`: `source` (`configured` or `discovered`), `program` (the path found), `install` and `login` (for a person to read). `not_installed` is now known before anything is tried.
- **`archipeld agents`** prints what the daemon would offer and where each program was found, without a running daemon and without starting anything.

## Where programs are looked for

On the `PATH` the adapter would get (its `env`'s, or the daemon's), then, for a bare command:

| Where | Why |
|---|---|
| `<daemon home>/adapters/node_modules/.bin` | Adapters installed for the daemon alone, with `npm install --prefix ~/.archipel/adapters …` |
| The `prefix` of `~/.npmrc`, then `bin` | Where `npm install -g` puts programs when the user moved it |
| `~/.local/bin`, `~/.npm-global/bin`, `~/.opencode/bin`, `~/.bun/bin`, `~/.volta/bin` | Antigravity's and OpenCode's installers, npm's common user prefix, Bun, Volta |
| `~/.nvm/versions/node/*/bin`, newest Node first | Every npm adapter installed under nvm |
| `/opt/homebrew/bin`, `/usr/local/bin` | Homebrew, and the default npm prefix on Intel Macs and most Linux |

A program found in one of these is started with its folder first on its `PATH`. An npm adapter is a script for `#!/usr/bin/env node`, and the `node` it needs is next to it (nvm, Volta, Homebrew); without that, finding the adapter would only move the failure. The same places apply to a configured agent with a bare command, so a config written for a shell's `PATH` also works as a service.

Finding a program only looks at the disk: a few dozen `stat`s. It is done again whenever apps list the agents and before an agent is started, so a harness installed or removed while the daemon runs is seen without a restart. The places themselves are worked out once, when the daemon starts.

## What changed in the daemon

- `Launcher::program()` says where an adapter's program is, or that it is missing, without starting it. `Process` answers it; the Claude, Pi and v1 launchers pass the question to their process; launchers that are not programs say nothing, and are treated as before.
- An agent whose program is missing is not started: the attempt fails at once with the reason, at `debug` and not as an error. Listing sessions asks every agent, so without this a machine with one harness would log four failures per list.
- The default agent of a request that names none is the first whose program is there. With the catalog's order that is Claude Code when it is installed, and whichever is when it is not.
- `Builder::discovered_agent` adds an agent with `source: discovered`. `AgentSpec` did not change, so no program that embeds the daemon had to.
- An agent marked missing by an earlier failed start reads `not_started` again once its program is found.

## What apps do with it

- A `discovered` agent that is `not_installed` is something the user could add, not a fault. The kits' agent status (React, SwiftUI, GPUI) says nothing about it; an app that wants to offer it shows its `install`.
- A configured agent that is `not_installed` is a fault, and the notice now ends with how to install it. `needs_login` says how to sign in when `login` is known.
- `archipel agents` prints the install or sign-in line under such an agent. It fails when a configured agent is not ready, or when no agent is; a discovered harness that is not installed does not fail it.

## Choices

- **Discovered harnesses are used without being asked for, unless a config lists agents.** Installing Codex makes it appear in the apps. That is what someone who installed it expects. A list in the config pins the set.
- **The catalog is in the daemon, not in the SDKs.** An app reaching a daemon over SSH learns what is on that machine, and a new harness needs a new daemon, not new apps.
- **No `"agents": "auto"`.** A key of its own (`discover`) keeps `agents` a list in every config, and says what it does.
- **Not the ACP agent registry.** It lists many adapters, but only these five have addons and recorded sessions here; any other one is still one entry in the config.
- **Nothing is run to find a program.** Asking `npm prefix -g` or a version manager would run code at every list. `.npmrc` and the usual folders cover the common installs; `archipeld agents` shows when they do not.

## Not done

- Writing a `config.json` from what was found (`research/21`, B1). With discovery the default, a config is only needed to pin or change agents; `archipeld agents` shows what one would hold.
- `fnm`, `asdf` and `mise` keep Node in folders of their own; adapters installed through them are found only on the `PATH`.
- Antigravity has no install command to give: its `install` line names the program.
