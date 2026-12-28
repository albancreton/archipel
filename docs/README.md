# How archipel was built

The project's [README](../README.md) says what archipel is and how to use it. This page is for whoever wants to know how it came to be what it is: the decisions, the research behind them, and what was tested. Decisions and their reasons are written down in `research/NN-*.md`, in order; start with [`research/19`](research/19-where-things-stand.md), then [`design/daemon.md`](design/daemon.md).

## Decisions so far

- **Greenfield.** T3 Code is a source of specs, recorded transcripts and edge cases. Its code is not adapted or vendored.
- **Scope is the chat loop only.** Not T3's surroundings (projects, git checkpoints, worktrees, scheduling, source control).
- **A daemon, not an in-process library.** Harnesses are processes that live next to the code; apps may be remote. The daemon sits next to the harness and apps talk to it.
- **ACP v2 is the vocabulary.** Apps speak ACP v2 plus a few extensions; v2 shapes are the daemon's canonical form. Adapters speaking v1 are translated up. The daemon adds what ACP lacks: several apps per session, catching up after a disconnect, a remote transport (tested live, see `research/09` to `11`).
- **The server is written in Rust.** One static binary per host, embeddable; the data model is a schema that server and client types are generated from. UIs are separate packages and optional.
- **Extensible from the start.** Other products add namespaced content and extension processes without forking.
- **Fixes for others' faults are addons.** What a harness, an adapter or ACP gets wrong is put right by an addon, one file each, never in the daemon's core (`research/24`, `research/42`).
- **SSH is the way in.** The daemon opens nothing on the network; remote apps reach it through SSH (`research/40`).
- **Maintained third parties first.** Official adapters and SDKs on the harness side; platform TLS/WebSocket and SSH for transport. No home-made crypto.

## Research notes

| Note | What |
|---|---|
| `research/01` to `03` | T3 Code provider report, activity analysis, Claude changes over 30 days |
| `research/04` | First recommendation on the library shape (partly superseded) |
| `research/05`, `06` | T3's Pi and Claude adapters run outside the app (historical) |
| `research/07` | The content types to render; protocol and prior-art summary |
| `research/08` | Raw web research on protocols, prior art, transport (with an unverified list) |
| `research/09`, `10` | Claude and Pi driven live through their ACP adapters |
| `research/11` | Milestone 0: the unknowns closed, ACP v2 tried, the Rust crate checked |
| `research/12` | Milestone 1: schema and core, and how the v2 schema drives the reducer |
| `research/13` | Milestone 2: the first running daemon, what was tested, what is missing |
| `research/14` | Milestone 3: scopes, listing and adopting the harness's own sessions |
| `research/15` | Milestone 4: the Pi translator, one process per session |
| `research/16` | Milestone 5: extensions, and items that carry their own state rule |
| `research/17` | Milestone 6: the TypeScript and Swift SDKs, the React and SwiftUI kits, and how they are kept identical |
| `research/18` | Milestone 7: remote access |
| `research/19` | Where things stood after the first plan: what exists, what was checked, what was open |
| `research/20` | One session open in two processes: what Claude Code does, the block, the fork, the fork button |
| `research/21` | The second plan: components to add, running the daemon, watching upstream, what is tested and what is not |
| `research/22` | What Claude Code offers in its terminal and what comes through the adapter |
| `research/23` | The live conformance tests: the first run and what it found |
| `research/24` | Addons: the mechanism, the first two, and which fixes went into the core instead |
| `research/25` | Who reads the docs: examples and `AGENTS.md` for coding agents, and running as a service |
| `research/26` | First run on Linux, and the systemd unit |
| `research/27` | Settings before a session, rename and delete, through the daemon and the SDKs |
| `research/28` | The two SDK gaps: a deleted session, and starting the daemon from Swift |
| `research/29` | The daemon when things around it fail |
| `research/30` | Paging, an error for a log that cannot be written, and adapters after a kill |
| `research/31` to `35` | Components: settings bar and session list, Markdown and long timelines, the composer, diffs and terminal output, status and attention |
| `research/36` | UI tests that click |
| `research/37` | More live scenarios |
| `research/38` | Watching upstream; its reports go to `updates/` |
| `research/39` | The name, and getting ready to be public |
| `research/40` | SSH is the way in: the security of the path between apps and the daemon |
| `research/41` | Any ACP v1 adapter, without a profile |
| `research/42` | A harness is a launcher and a folder of addons |
| `research/43` | Codex, with a config entry and two addons |
| `research/44` | Browser tests that stalled while the display slept, and the check that now says so |
| `research/45` | OpenCode: a config entry, two addons, and three gaps of the v1 translation and the daemon it showed |
| `research/48` | Every item says when it was said and with which model: the time the log already had, sent with each message, and kept per item by the three SDKs |
| `research/49` | Codex read as ready while signed out, and a session as idle just after a message: the daemon now asks adapters `auth/status`, and an addon answers a prompt once the turn runs |
| `research/47` | The daemon installs the adapters: what the catalog says as data, `archipeld adapters install`, and `_archipel/agents/install` for apps |
| `research/46` | The daemon finds the harnesses it knows: a catalog, where programs are looked for, `not_installed` before any start, and what apps are told |
| `research/spikes/` | The scripts behind 05, 06, 09, 10. See its README |

## Tools around the library

| Path | What |
|---|---|
| `dev/conformance/` | Live checks of the real harnesses against a recorded baseline |
| `dev/watch/` | Looks for new upstream versions and writes down what changed, into `docs/updates/` |
| `dev/record/` | Records sessions of the real adapters into `dev/testdata/` |
| `dev/scripts/addon-coverage.sh`, `dev/scripts/addon-mutations.py` | Whether the addon system's tests are enough |
| `dev/scripts/release.sh` | Tags and publishes a release (see `AGENTS.md`) |

## The first live comparison

Live runs on 2026-11-22, before Codex and Antigravity were added (`research/43` and `dev/conformance/` have the later ones). Claude: `claude` 2.1.330, Haiku, adapter `@agentclientprotocol/claude-agent-acp` 0.109.1. Pi: 1.6.0, a local Qwen model, adapter `pi-acp` 0.0.35.

| Content | Claude over ACP | Pi over ACP |
|---|---|---|
| Assistant text, streamed | yes | yes |
| Reasoning, streamed | not seen (adapter has code for it) | yes |
| Shell command | yes | yes |
| Command output while running | no, only at the end | yes, under a `terminal_output` meta key |
| Read, search, edit with diff | yes | yes |
| Approval request | yes | none by default in Pi |
| Question to the user | yes, as a form elicitation | no such tool |
| Plan mode | yes | no |
| Todo list | not reproduced (adapter maps it to plan entries) | no such tool |
| Subagent | yes, as a child session | one opaque tool call |
| Background work | wake-up reply arrives after the turn; no task item | not tested |
| Interrupt | yes | yes |
| Message while busy | yes (steering, advertised under `_meta`) | yes (queued; announced as assistant text) |
| Compaction | yes | not shown (session too small) |
| Usage, model, mode, commands | yes | yes |

## Reference projects

Paseo (daemon + WebSocket API + client SDK), acpx (headless ACP client), Rivet Sandbox Agent (one HTTP API over several harnesses), Happy (relay + native apps), T3 Code (adapters and recorded transcripts). herdr is a terminal workspace manager and does not carry structured content. Details and links in `research/08`.
