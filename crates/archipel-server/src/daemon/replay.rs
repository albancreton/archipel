//! Catching an app up on a session.
//!
//! This owns the two requests that open a session for an app (`_archipel/session/attach` and
//! ACP's `session/resume`), what is replayed from the log for each, and the [`Feed`] that
//! carries a replay to an app at the pace the app reads.

use super::{Daemon, Event, addons::HeldWhat, text};
use crate::wire;
use archipel_core::{
    log::{LogEntry, Record, condense, condense_delta},
    store::StoreError,
};
use archipel_schema::ext;
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::mpsc;

/// How long an app may take to make room for the next message of a replay before the daemon
/// gives up on it.
const REPLAY_STALL: Duration = Duration::from_secs(60);

/// A replay on its way to an app. What the session says while it is being sent goes to
/// that app after it, so the app gets everything in the log's order.
pub(super) struct Replaying {
    pub(super) client: u64,
    pub(super) later: Vec<Value>,
}

/// Carries a replay to one app at the pace the app reads. A replay can be longer than the
/// app's queue, so it cannot be pushed there in one go: a task of its own waits for room.
/// Until that task has caught up, everything else for the app goes through it too, which
/// keeps the order.
pub(super) struct Feed {
    tx: mpsc::UnboundedSender<Value>,
    /// How many messages the task has put in the app's queue.
    delivered: Arc<AtomicU64>,
    /// How many it was given.
    given: u64,
    /// `given` when the last message of a replay was added. What came after is live.
    replay_end: u64,
    task: tokio::task::JoinHandle<()>,
}

impl Feed {
    pub(super) fn start(client: u64, tx: mpsc::Sender<Value>, events: mpsc::Sender<Event>) -> Self {
        let (feed, mut waiting) = mpsc::unbounded_channel::<Value>();
        let delivered = Arc::new(AtomicU64::new(0));
        let count = delivered.clone();
        let task = tokio::spawn(async move {
            while let Some(message) = waiting.recv().await {
                match tokio::time::timeout(REPLAY_STALL, tx.send(message)).await {
                    Ok(Ok(())) => {
                        count.fetch_add(1, Ordering::Release);
                    }
                    // The app is gone, or reads nothing: the daemon lets go of it.
                    stalled => {
                        if stalled.is_err() {
                            tracing::warn!(
                                app = client,
                                seconds = REPLAY_STALL.as_secs(),
                                "an app took nothing of a replay for too long and is dropped"
                            );
                        }
                        let _ = events.send(Event::ClientClosed { client }).await;
                        return;
                    }
                }
            }
        });
        Self {
            tx: feed,
            delivered,
            given: 0,
            replay_end: 0,
            task,
        }
    }

    /// Everything given so far is in the app's queue.
    pub(super) fn caught_up(&self) -> bool {
        self.delivered.load(Ordering::Acquire) == self.given
    }

    /// Adds a message. A replay is taken whole. Live messages are refused once as many wait
    /// behind the replay as an app's queue holds: the app does not keep up.
    pub(super) fn give(&mut self, message: Value, replay: bool) -> bool {
        let delivered = self.delivered.load(Ordering::Acquire);
        let behind = self.given - delivered.max(self.replay_end);
        if (!replay && behind >= archipel_transport::QUEUE as u64) || self.tx.send(message).is_err()
        {
            return false;
        }
        self.given += 1;
        if replay {
            self.replay_end = self.given;
        }
        true
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Daemon {
    /// Sends an app the answer to its request to open a session and the replay it asked for,
    /// in the order given, then what the session said while those were on their way.
    fn send_replay(&mut self, client: u64, answer_first: bool, answer: Value, replay: Vec<Value>) {
        let outer = self.replaying.replace(Replaying {
            client,
            later: Vec::new(),
        });
        if answer_first {
            self.send(client, answer.clone());
        }
        for message in replay {
            self.send(client, message);
        }
        if !answer_first {
            self.send(client, answer);
        }
        // Sending these can make the session say more, which belongs after them.
        loop {
            let later = self
                .replaying
                .as_mut()
                .map(|replaying| std::mem::take(&mut replaying.later))
                .unwrap_or_default();
            if later.is_empty() {
                break;
            }
            for message in later {
                self.send(client, message);
            }
        }
        self.replaying = outer;
    }

    pub(super) fn attach(&mut self, client: u64, id: &Value, message: &Value) {
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        let Ok(request) = serde_json::from_value::<ext::AttachSessionRequest>(params) else {
            return self.refuse(client, id, wire::INVALID_PARAMS, "expected a sessionId");
        };
        let Some(root) = self.open(client, id, &request.session_id, message) else {
            return;
        };
        // A hook may have run since: the session can be gone.
        let Some(session) = self.sessions.get(&root) else {
            return;
        };
        let head = session.record.head_seq;
        let agent = session.record.agent_id.clone();
        // A position beyond the log's end is from another log: start over.
        let after = request.after_seq.filter(|&seq| seq <= head);
        let catch_up = if after.is_some() {
            ext::CatchUp::Delta
        } else {
            ext::CatchUp::Replay
        };
        // The history is read before anything is promised: an app told of a head it was not
        // sent the entries up to would skip them for good.
        let replay = match self.replay(&root, after, request.without_raw) {
            Ok(replay) => replay,
            Err(error) => return self.refuse_unstored(client, id, &error),
        };
        let answer = wire::result(
            id,
            json!(ext::AttachSessionResponse {
                catch_up,
                head_seq: head,
                open_elsewhere: self.held_elsewhere(&agent, &root),
            }),
        );
        // Attached from here on: what the session says while the replay is sent, such as an
        // addon's update, reaches this app too, after the replay.
        if let Some(session) = self.sessions.get_mut(&root) {
            session.subscribers.insert(client);
        }
        tracing::debug!(
            app = client,
            session = %root,
            after = after,
            head,
            "an app attached to a session"
        );
        self.send_replay(client, true, answer, replay);
    }

    /// What an app has not seen: the entries after `after`, or with `None` the whole
    /// session ending in `replay_complete`. Pending requests are always sent (again), because
    /// an app can only answer a request it received on its current connection.
    ///
    /// The entries after a position end with the number of the log's last entry, which is
    /// the head the app is told and waits for: nothing else marks their end.
    ///
    /// # Errors
    /// When the log cannot be read. Nothing is sent then.
    fn replay(
        &self,
        root: &str,
        after: Option<u64>,
        without_raw: bool,
    ) -> Result<Vec<Value>, StoreError> {
        let entries = self.store.after(root, after.unwrap_or(0))?;
        Ok(self.replay_of(root, &entries, after, without_raw))
    }

    /// Whether an addon holds the answer to this request. How the request ends is then not
    /// known yet: the answer may still be handed over as it is.
    fn answer_is_held(&self, request_id: &str) -> bool {
        self.held.values().any(|held| {
            let HeldWhat::Answer(answered) = &held.what else {
                return false;
            };
            let record = answered.entry.as_ref().map(|entry| &entry.record);
            matches!(record, Some(Record::Request { request_id: held, .. }) if held == request_id)
        })
    }

    /// See [`Daemon::replay`]. `entries` are the log's entries after `after`. With
    /// `without_raw`, tool calls are sent without their `rawInput` and `rawOutput`.
    fn replay_of(
        &self,
        root: &str,
        entries: &[LogEntry],
        after: Option<u64>,
        without_raw: bool,
    ) -> Vec<Value> {
        let from = after.unwrap_or(0);
        let Some(session) = self.sessions.get(root) else {
            return Vec::new();
        };
        let condensed = match after {
            Some(_) => condense_delta(&self.rules, entries),
            None => condense(&self.rules, entries),
        };
        let mut messages = Vec::new();
        for mut entry in condensed {
            if without_raw
                && let Record::Update { update } = &mut entry.record
                && matches!(
                    text(update, "/sessionUpdate"),
                    Some("tool_call" | "tool_call_update")
                )
                && let Some(call) = update.as_object_mut()
            {
                call.remove("rawInput");
                call.remove("rawOutput");
            }
            if let Record::Request {
                request_id,
                method,
                outcome: outcome @ None,
                ..
            } = &mut entry.record
                && !session.pending.contains_key(request_id.as_str())
                && !self.answer_is_held(request_id)
            {
                // Unanswered, and nobody can answer it any more: its adapter is gone, or
                // how it ended could not be written. Whoever asked was not given an answer
                // then (`conclude` in `pipeline`), so this is what happened.
                *outcome = Some(wire::cancelled_as_logged(method));
            }
            messages.push(wire::entry(root, &entry));
        }
        if after.is_none() {
            messages.push(wire::notification(
                "session/update",
                json!({
                    "sessionId": root,
                    "update": {"sessionUpdate": "replay_complete"},
                    "_meta": {ext::META_KEY: {"seq": session.record.head_seq}},
                }),
            ));
        }
        messages.extend(
            session
                .pending
                .values()
                .filter(|pending| pending.entry.seq <= from)
                .map(|pending| wire::entry(root, &pending.entry)),
        );
        messages
    }

    /// ACP's own way to open an existing session, so a plain ACP v2 client can use the daemon.
    /// As ACP asks: any replay first, then the current state, then the response.
    pub(super) fn resume_for_client(&mut self, client: u64, id: &Value, message: &Value) {
        let params = &message["params"];
        let session_id = text(params, "/sessionId").unwrap_or_default().to_owned();
        let Some(root) = self.open(client, id, &session_id, message) else {
            return;
        };
        let entries = match self.store.after(&root, 0) {
            Ok(entries) => entries,
            Err(error) => return self.refuse_unstored(client, id, &error),
        };
        let mut result = json!({});
        let mut state = None;
        for entry in entries.iter().filter(|entry| entry.session_id == root) {
            let Some(update) = entry.update() else {
                continue;
            };
            match text(update, "/sessionUpdate") {
                Some("config_option_update") => {
                    result["configOptions"] = update["configOptions"].clone()
                }
                Some("available_commands_update") => {
                    result["availableCommands"] = update["availableCommands"].clone();
                }
                Some("state_update") => state = Some(entry),
                _ => {}
            }
        }
        let replay = if params.get("replayFrom").is_some() {
            self.replay_of(&root, &entries, None, false)
        } else {
            let head = self
                .sessions
                .get(&root)
                .map(|session| session.record.head_seq);
            let mut current: Vec<Value> = state
                .map(|entry| wire::entry(&root, entry))
                .into_iter()
                .collect();
            current.extend(self.replay_of(&root, &[], head, false));
            current
        };
        if let Some(session) = self.sessions.get_mut(&root) {
            session.subscribers.insert(client);
        }
        self.send_replay(client, false, wire::result(id, result), replay);
    }
}
