# Every item says when it was said, and with which model

_2026-12-04. Asked by the user: apps should be able to show, for each message, its date, its time and the model, and how long a turn took. Checked by `cargo test --workspace`, `pnpm -r test` and `swift test`: every recorded session is played through a daemon and read back by a second app, and the two must hold the same stamps; the TypeScript and Swift SDKs must get the same from the same messages (`dev/testdata/daemon`), and against a real `archipeld` with the machine's clock._

## The answer

- **The time was already stored.** The store has put a time on every log entry since it exists (`entries.at`). It never left the store. A log entry now carries it (`LogEntry::at`), and the daemon sends it with the entry's position: `_meta.archipel.at`, in milliseconds since the Unix epoch. This covers the user's messages too: they are entries like any other.
- **A replay keeps both ends.** A replay merges the chunks of a message into one update, and an answered request into one message. Such a message says when its first part was logged (`at`) and its last (`until`). So an app that attaches later learns how long a message took to stream and how long an approval waited, exactly as an app that was there.
- **The SDKs keep a stamp per item.** `SessionState.stamps`, by target and id: `at` (the first message that made the item), `until` (the last that changed it; for a request, its answer) and `model`. The three SDKs follow one rule and are held to one answer by `dev/testdata/daemon`.
- **The model is read, not recorded again.** Every harness says its model as a config option of category `model`, and the daemon already logs each change of the settings in order. So the model in force when an item first appeared can be told from the log alone: the SDKs stamp a new item with the session's current `model` setting. Nothing is added to the log, no addon is needed, and sessions recorded before this change have their models too.

## Choices

- **Not an addon that writes the model into each message.** That was the first plan. It would have made every log bigger, worked only for messages said after the change, and needed the same reading of the settings anyway.
- **The value of the setting, not a name.** The stamp holds `haiku`, not "Haiku 5.5": the name is in the session's `configOptions`, and a harness may rename a model. Claude Code also says the exact model id (`_meta["_claude/model"]` on its usage updates); nothing reads it yet.
- **Stamps are a part of the state, left out when empty.** A state built without a daemon (`dev/testdata/states`) has none and is written as before.
- **A clock can be given to the daemon** (`Builder::clock`), so that the recorded fixtures hold the same times at every run.

## Limits

- A session loaded from a harness's own history has the time it was loaded: the harness does not say when each message was said in a way ACP carries.
- A subagent's items have no model: its session has no settings of its own, and it may run on another model than its parent.
- A store of an embedding program's own that keeps no time gives no `at`, and then no stamps.
- The kits do not draw the stamps yet.
