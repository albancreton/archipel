//! A stand-in adapter that replays a recorded session.
//!
//! It walks the transcript in order. Where the recording has a message from the client, it waits
//! for the daemon to send one of the same kind; where it has a message from the agent, it sends
//! it. So the daemon sees what the real adapter sent, at no cost.
//!
//! Like a real harness, it also knows its session from before: `session/list` reports the
//! recorded session, and `session/resume` with `replayFrom` sends the recorded updates again.
//! Those are answered whenever they come, also between two of the agent's messages when the
//! replay keeps the recorded pace.

use archipel_core::{state::Direction, transcript::Transcript};
use archipel_transport::Link;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    time::Duration,
};

/// Replays `transcript` over `link` until the recording ends and the daemon goes away.
///
/// `speed` scales the recorded pauses between the agent's messages: 1.0 is the recorded pace,
/// 0.0 sends everything at once.
pub async fn replay(transcript: Transcript, speed: f64, link: Link) {
    let mut fake = Fake {
        transcript,
        link,
        early: VecDeque::new(),
        forks: 0,
    };
    // Recorded request id -> the id the daemon really used.
    let mut ids: HashMap<String, Value> = HashMap::new();
    let mut last_sent_at: Option<u64> = None;

    for at in 0..fake.transcript.frames.len() {
        let frame = fake.transcript.frames[at].clone();
        let method = frame.m.get("method").and_then(Value::as_str);
        let id = frame.m.get("id");
        match frame.dir {
            Direction::Out => {
                last_sent_at = None;
                let Some(received) = fake.wait_for(method, id.is_some()).await else {
                    return;
                };
                if let (Some(_), Some(recorded), Some(actual)) = (method, id, received.get("id")) {
                    ids.insert(recorded.to_string(), actual.clone());
                }
            }
            Direction::In => {
                if speed > 0.0
                    && let Some(previous) = last_sent_at
                {
                    let pause = frame.t.saturating_sub(previous) as f64 / speed;
                    let awaited = fake.next_from_client(at);
                    let pause = Duration::from_millis(pause as u64);
                    if fake.pause(pause, awaited.as_deref()).await.is_none() {
                        return;
                    }
                }
                last_sent_at = Some(frame.t);
                let mut message = frame.m.clone();
                if method.is_none()
                    && let Some(actual) = id.and_then(|recorded| ids.get(&recorded.to_string()))
                {
                    message["id"] = actual.clone();
                }
                if fake.link.tx.send(message).await.is_err() {
                    return;
                }
            }
        }
    }
    // The recording is over. Stay up so the session stays live, and refuse further work.
    while fake.wait_for(Some(""), true).await.is_some() {}
}

struct Fake {
    transcript: Transcript,
    link: Link,
    /// What the daemon sent during a pause and that waits for its place in the recording.
    early: VecDeque<Value>,
    /// How many copies of the recorded session were made.
    forks: usize,
}

impl Fake {
    /// Waits for the daemon's next message of the expected kind and returns it.
    ///
    /// Requests of another kind are answered here: listing and resuming work as described in
    /// the module text, anything else fails. Returns `None` when the daemon is gone.
    async fn wait_for(&mut self, method: Option<&str>, has_id: bool) -> Option<Value> {
        loop {
            let message = match self.early.pop_front() {
                Some(message) => message,
                None => self.link.rx.recv().await?,
            };
            let got_method = message.get("method").and_then(Value::as_str);
            if got_method == method && message.get("id").is_some() == has_id {
                return Some(message);
            }
            let (Some(got), Some(id)) = (got_method, message.get("id")) else {
                tracing::debug!(
                    got = got_method,
                    awaited = method,
                    "the fake agent passed over a message its recording does not have here"
                );
                continue;
            };
            let reply = match self.aside(got, &message).await? {
                Some(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                None => {
                    tracing::debug!(
                        got,
                        awaited = method,
                        "the fake agent refused a request its recording does not have here"
                    );
                    json!({"jsonrpc": "2.0", "id": id, "error": {
                        "code": -32603,
                        "message": format!("the recorded session has no `{got}` at this point"),
                    }})
                }
            };
            self.link.tx.send(reply).await.ok()?;
        }
    }

    /// Waits as long as the recording did between two of the agent's messages. A request the
    /// fake answers at any time is answered now, as a real harness would in the middle of a
    /// turn. Anything else, and what the recording itself waits for next (`awaited`), is
    /// kept for its place in the recording. Returns `None` when the daemon is gone.
    async fn pause(&mut self, pause: Duration, awaited: Option<&str>) -> Option<()> {
        let over = tokio::time::sleep(pause);
        tokio::pin!(over);
        loop {
            let message = tokio::select! {
                () = &mut over => return Some(()),
                message = self.link.rx.recv() => message?,
            };
            let method = message.get("method").and_then(Value::as_str);
            let answer = match (method, message.get("id")) {
                (Some(got), Some(id)) if Some(got) != awaited => self
                    .aside(got, &message)
                    .await?
                    .map(|result| json!({"jsonrpc": "2.0", "id": id, "result": result})),
                _ => None,
            };
            match answer {
                Some(answer) => self.link.tx.send(answer).await.ok()?,
                None => self.early.push_back(message),
            }
        }
    }

    /// The method of the next message the recording has from the client, from frame `at` on.
    fn next_from_client(&self, at: usize) -> Option<String> {
        let next = self.transcript.frames[at..]
            .iter()
            .find(|frame| frame.dir == Direction::Out)?;
        Some(next.m.get("method")?.as_str()?.to_owned())
    }

    /// The result of a request that is answered whenever it comes: listing, copying and
    /// reopening the recorded session. The inner `None` is for any other request, and for
    /// one of these that the recording cannot answer; the outer one says the daemon is gone.
    async fn aside(&mut self, got: &str, message: &Value) -> Option<Option<Value>> {
        Some(match got {
            // A recording says nothing of the sign-in state, so neither does its replay.
            "auth/status" => Some(json!({"state": "unknown"})),
            "session/list" => Some(json!({"sessions": self.recorded_session()})),
            // A copy of the recorded session under a new id, and another id the next time.
            "session/fork" => self.setup().map(|mut setup| {
                self.forks += 1;
                let recorded = setup["sessionId"].as_str().unwrap_or_default();
                setup["sessionId"] = match self.forks {
                    1 => format!("{recorded}-fork"),
                    nth => format!("{recorded}-fork-{nth}"),
                }
                .into();
                setup
            }),
            // ACP v1's `session/load` always replays; v2's `session/resume` only when asked.
            "session/resume" | "session/load" => {
                if got == "session/load" || message["params"].get("replayFrom").is_some() {
                    let asked = message["params"]["sessionId"].clone();
                    let mut updates = self.recorded_updates(&asked);
                    if got == "session/load" {
                        updates.pop(); // v1 has no marker for the end of a replay
                    }
                    for update in updates {
                        self.link.tx.send(update).await.ok()?;
                    }
                }
                Some(self.setup().unwrap_or_else(|| json!({})))
            }
            _ => None,
        })
    }

    /// The result of the recorded `session/new`.
    fn setup(&self) -> Option<Value> {
        self.transcript.frames.iter().find_map(|frame| {
            let result = frame.m.get("result")?;
            result.get("sessionId").map(|_| result.clone())
        })
    }

    /// The recorded session as `session/list` reports it.
    fn recorded_session(&self) -> Vec<Value> {
        let cwd = self.transcript.frames.iter().find_map(|frame| {
            (frame.m.get("method")?.as_str()? == "session/new")
                .then(|| frame.m.pointer("/params/cwd").cloned())?
        });
        let title = self.transcript.updates().find_map(|(_, update)| {
            (update.get("sessionUpdate")?.as_str()? == "session_info_update")
                .then(|| update.get("title").cloned())?
        });
        match (self.setup(), cwd) {
            (Some(setup), Some(cwd)) => vec![json!({
                "sessionId": setup["sessionId"],
                "cwd": cwd,
                "title": title,
                "updatedAt": "2026-11-23T00:00:00.000Z",
            })],
            _ => Vec::new(),
        }
    }

    /// Every recorded update again, then the marker that ends a replay. `asked` is the session
    /// id to send them under: the recorded one, or that of a fork of it.
    fn recorded_updates(&self, asked: &Value) -> Vec<Value> {
        let recorded = self.setup().map(|setup| setup["sessionId"].clone());
        let session = Some(asked.clone());
        let mut updates: Vec<Value> = self
            .transcript
            .frames
            .iter()
            .filter(|frame| {
                frame.dir == Direction::In
                    && frame.m.get("method").and_then(Value::as_str) == Some("session/update")
            })
            .map(|frame| {
                let mut message = frame.m.clone();
                if Some(&message["params"]["sessionId"]) == recorded.as_ref() {
                    message["params"]["sessionId"] = asked.clone();
                }
                message
            })
            .collect();
        updates.push(
            json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": session,
                "update": {"sessionUpdate": "replay_complete"},
            }}),
        );
        updates
    }
}
