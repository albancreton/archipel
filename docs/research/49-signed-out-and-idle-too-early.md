# Signed out but ready, and idle just after a message

_2026-12-24. Reported by an agent building a client on 0.5.0: Codex shows as ready when nobody is signed in, and a session can still read `idle` right after a message is sent, so an app thinks the work is finished. Both reproduced, both fixed. Checked by `cargo test --workspace` (`starting.rs`, `lifecycle.rs`, `running_when_taken.rs`), and by hand: `codex-acp` 2.17.0 with an empty `CODEX_HOME` reads `needs_login` on the first `archipel agents`; the fake agent replaying Claude's `multi_turn` reads `running` after each `prompt()`._

## Signed out, but ready

- **The cause was ours.** The daemon learned the sign-in state only from the `auth/status_update` an adapter sends by itself. Codex's adapter sends it a few milliseconds after answering `initialize`, after the daemon had already listed the agent as ready.
- **The daemon now asks.** ACP v2 has `auth/status` for adapters that advertise `auth.status`. The daemon calls it after `initialize`, and the agent is `starting` until the answer. That is the daemon's own behaviour, not an addon: not asking was a gap in the daemon.
- **It waits ten seconds at most** (less if `startTimeoutSeconds` is less), then uses the adapter as before. Claude's answered in 68 ms and Codex's in 103 ms.
- **The v1 translation answers it itself**, since v1 has no such request: `unauthenticated` once a request was refused for it, else `unknown`. So OpenCode and Antigravity still read `ready` when signed out, until something is refused. So does Pi, which does not advertise the capability.

## Idle just after a message

- **ACP allows it.** The answer to `session/prompt` says the message was taken; `state_update` `running` may follow. In the recordings it follows within 2 ms with every adapter but Codex, which mostly says `running` first (not when it compacts). An app that waits for the answer and then for `idle` can find the `idle` of before.
- **`acp.running-when-taken` holds the answer** until the adapter has said what the session does, or two seconds for a message that starts no turn.
- **The answer has to follow that update, not the timer queue.** A first version released it with a timer of zero. A short turn was then over before the answer was sent, and an app that waits for `idle` after the answer would wait for ever; four tests of `archipeld` hung on it. The addon interface has `Cx::release_after` for this: the message goes on as soon as the daemon is done with the one at hand.
- **Not done: the daemon saying `running` itself** before passing the answer on. It would have put a state in the log that no adapter said, and a message that starts no turn would have left the session `running`.

## Seen on the way, not fixed

- `examples/swift-ssh`'s test fails on its comparison with the reference state: only the stamps differ, since that test runs a real daemon with the machine's clock and the reference was made with a given one (`research/48`). It fails without these changes too.
