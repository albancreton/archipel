# The daemon installs the adapters its harnesses need

_2026-12-01. Asked by the user, from a brief written for Minitel: on a machine with Codex installed, discovery (`research/46`) listed Codex as not installed, because its ACP adapter `codex-acp` was not there and nothing installs it. Each app built on archipel kept its own list of adapters to install (Minitel's `miniteld` installed Claude's and Pi's and had forgotten Codex's; the M2 prototype had a copy). Checked by `cargo test --workspace` (npm and Node replaced by stand-ins), and by hand on a Mac where Codex is installed without its adapter: `archipeld agents` says so, `archipeld adapters install --dry-run` would install `@agentclientprotocol/codex-acp` and nothing else, and into a throwaway home the real npm installed it and a daemon with a service's `PATH` started it._

## The answer

- **The catalog says what to install, as data** (`crates/archipel-agents/src/catalog.rs`). Each harness now has its own program (`claude`, `codex`, `opencode`, `agy`, `pi`), how the harness itself is installed when that is not its adapter's doing (`Setup`: an npm package for Pi, an installer for OpenCode and Antigravity), and its adapter when it has one (`Adapter`: the npm package, the oldest Node it runs on, and whether it is worth installing without the harness). The `install` line apps show is made from this data, so the two cannot drift.
- **A harness that is there without its adapter is said to be.** `detail` reads "Codex is installed (/path/codex), but not its ACP adapter: …", and `install` names the adapter alone. `archipeld agents` prints the harness's path.
- **`archipeld adapters install [ID…] [--dry-run]`** installs, in one `npm install --prefix <home>/adapters`, the adapter of every harness that is on the machine and lacks one, or those of the harnesses named. It prints a line per harness: installing (and why), already there (where), not on this machine, or no adapter needed.
- **`_archipel/agents/install`** does the same for one agent, for an app (`installAgent` in both SDKs). `AgentInfo.installable` says when it applies: the agent is `not_installed`, its harness has an npm adapter, and the daemon was given a folder to install into.

## The data

| Harness | Its program | Adapter (npm) | Node | Installed without the harness |
|---|---|---|---|---|
| Claude Code | `claude` | `@agentclientprotocol/claude-agent-acp` | 22 | yes: it brings Claude Code's SDK; the CLI is only needed to sign in |
| Codex | `codex` | `@agentclientprotocol/codex-acp` | (none declared) | no |
| OpenCode | `opencode` | none: `opencode acp` | | |
| Antigravity | `agy` | none: `agy acp` | | |
| Pi | `pi` | `pi-acp` (Pi itself: `@earendil-works/pi-coding-agent`) | 20 | no |

The Node versions are the packages' `engines` on npm, read on this day. A test checks that every harness either speaks ACP itself (its command is its program, and it says how to get it) or has an adapter whose program is its command.

## Choices

- **Into `<home>/adapters`, never `-g`.** Its `node_modules/.bin` is the first place discovery looks, so an installed adapter is found at the next agent list without a `PATH` change, and nothing global is touched. A second daemon home has adapters of its own.
- **Only when asked.** Discovery stays a look at the disk. npm runs only for the command and the method, and `node --version` only before an install that needs a minimum.
- **Node is not installed.** npm and `node` are looked for like the agents' programs (the `PATH`, then the usual places). When missing or too old, the install fails and says why. The program that hosts the daemon decides where Node comes from; Minitel downloads one into `~/.minitel/node`, and finds it if that folder is on the daemon's `PATH`.
- **npm runs with `node`'s folder first on its `PATH`**, then npm's: npm and the packages' install scripts are Node scripts, and a service's `PATH` may have neither.
- **The method needs the admin scope.** It runs a program on the daemon's machine and puts code there, which is more than acting in a session.
- **One install at a time**, refused rather than queued: npm does not like two runs on one folder, and the app is told to try again.
- **Asked for by id, an adapter is installed even when the harness is not found**: the user may be about to install it, or keep it where the daemon does not look. Codex's adapter brings Codex with it anyway.
- **Errors end with what npm said**, its last 2000 characters, so an app can show the reason (a 404, a network failure, a version conflict) without a shell.
- **`archipeld adapters install` fails only when an install it tried failed.** A harness that is not on the machine is not a failure, nor is having nothing to do.

## A fault found on the way

The first adapter installed this way did not start under a service's `PATH` (`/usr/bin:/bin`): `codex-acp stopped (exit status: 127)`. An npm adapter is a `#!/usr/bin/env node` script, and `research/46` gave a program found outside the `PATH` only its own folder first on its `PATH`, reasoning that `node` sits next to it. That holds for nvm, Volta and Homebrew, not for `<home>/adapters/node_modules/.bin`, which has no `node`. Now every adapter's `PATH` also ends with the places programs are looked for, so `node` (and the harness's own program, which `codex-acp` and `pi-acp` start) is found wherever it was installed. After the fix, Codex's adapter installed by `archipeld adapters install codex` started and answered (`ready`, codex-acp 2.12.1) under that same `PATH`; `crates/archipel-agents/src/catalog.rs` has a test for it.

## What Minitel does with it

Its setup keeps making sure Node and npm exist, and its hard-coded list of adapters, Codex's stopgap line included, becomes one call to `adapters install` (it embeds `archipeld`, so `miniteld adapters install`). Its settings may offer `installAgent` on a harness that says `installable`.

## Not done

- The kits draw no install button. An app has `installable` and `installAgent` to make one; the kits' notices still show the `install` line.
- Updating adapters. Running `adapters install ID` again reinstalls the latest version of that one; nothing checks for new versions on its own.
- Pi's own minimum Node (22.19 for `@earendil-works/pi-coding-agent`) is not checked: only the adapter is installed here.
