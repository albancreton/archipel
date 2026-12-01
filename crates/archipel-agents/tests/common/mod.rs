//! What the tests of the v1 translation share: the recorded sessions of v1 adapters
//! (`dev/testdata/adapters`), and the daemon's side of a conversation that plays one of them.
#![allow(dead_code)]

use archipel_core::{state::Direction, transcript::Transcript};
use archipel_transport::Link;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

pub fn testdata() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../dev/testdata")
}

/// The recordings of one adapter, such as `pi-v1`, of which there are `at_least` so many.
pub fn recordings(set: &str, at_least: usize) -> Vec<(String, Transcript)> {
    let mut found: Vec<(String, Transcript)> = fs::read_dir(testdata().join("adapters").join(set))
        .expect("recordings exist")
        .flatten()
        .filter(|file| file.path().extension().is_some_and(|ext| ext == "ndjson"))
        .map(|file| {
            let name = file
                .path()
                .file_stem()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let text = fs::read_to_string(file.path()).unwrap();
            (name, Transcript::parse(&text).expect("parses"))
        })
        .collect();
    found.sort_by(|a, b| a.0.cmp(&b.0));
    assert!(found.len() >= at_least);
    found
}

/// What identifies an update on both sides of the translation, to know how far a turn has got.
fn mark(update: &Value) -> Option<String> {
    let kind = update["sessionUpdate"].as_str()?;
    match kind {
        "agent_message_chunk" | "agent_thought_chunk" => {
            let text = update["content"]["text"].as_str()?;
            let notice = text.starts_with("Queued message") || text.starts_with("Starting queued");
            (!notice).then(|| format!("{kind}:{text}"))
        }
        "tool_call" | "tool_call_update" => Some(format!(
            "tool:{}:{}",
            update["toolCallId"], update["status"]
        )),
        "usage_update" => Some(format!("usage:{}", update["used"])),
        _ => None,
    }
}

/// The daemon's side of a conversation with the profile.
pub struct Daemon {
    link: Link,
    next_id: u64,
    /// Everything received, in order.
    pub received: Vec<Value>,
    /// Messages sent, each with how many had been received by then.
    sent: Vec<(usize, Value)>,
    seen: HashMap<String, usize>,
    pub idles: usize,
    /// The ids of the adapter's requests that are not answered yet.
    asked: VecDeque<Value>,
}

impl Daemon {
    pub fn new(link: Link) -> Self {
        Self {
            link,
            next_id: 1,
            received: Vec::new(),
            sent: Vec::new(),
            seen: HashMap::new(),
            idles: 0,
            asked: VecDeque::new(),
        }
    }

    pub async fn request(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.send(message).await;
        id
    }

    pub async fn send(&mut self, message: Value) {
        self.sent.push((self.received.len(), message.clone()));
        self.link.tx.send(message).await.unwrap();
    }

    pub async fn next(&mut self) -> Value {
        let message = tokio::time::timeout(Duration::from_secs(10), self.link.rx.recv())
            .await
            .expect("the profile says something within 10 seconds")
            .expect("the profile is running");
        let update = &message["params"]["update"];
        if let Some(mark) = mark(update) {
            *self.seen.entry(mark).or_default() += 1;
        }
        if update["sessionUpdate"] == "state_update" && update["state"] == "idle" {
            self.idles += 1;
        }
        if message.get("method").is_some()
            && let Some(id) = message.get("id")
        {
            self.asked.push_back(id.clone());
        }
        self.received.push(message.clone());
        message
    }

    pub async fn response(&mut self, id: u64) -> Value {
        loop {
            let message = self.next().await;
            if message.get("method").is_none() && message["id"] == json!(id) {
                return message;
            }
        }
    }

    /// The conversation as a transcript: every message where it was sent or received.
    /// `through` names what translated it.
    pub fn transcript(&self, recording: &Transcript, through: &str) -> String {
        let mut header = recording.header.clone();
        header.protocol = 2;
        header.adapter = format!("{} through {through}", header.adapter);
        let mut lines = vec![serde_json::to_string(&header).unwrap()];
        let mut sent = self.sent.iter().peekable();
        for at in 0..=self.received.len() {
            while let Some((_, message)) = sent.next_if(|(before, _)| *before == at) {
                lines.push(json!({"dir": "out", "t": at, "m": message}).to_string());
            }
            if let Some(message) = self.received.get(at) {
                lines.push(json!({"dir": "in", "t": at, "m": message}).to_string());
            }
        }
        lines.join("\n") + "\n"
    }
}

/// Plays the client's part of a v1 recording in v2 terms. `pi` says that the Pi profile is
/// played to: it selects the model itself. Otherwise the model is selected as recorded.
pub async fn play(daemon: &mut Daemon, recording: &Transcript, pi: bool) {
    let mut expected: HashMap<String, usize> = HashMap::new();
    let mut reached: Option<String> = None;
    // `idle_at`: how many `idle` states must have arrived for the running turn to be over.
    let (mut prompts, mut turns_over, mut idle_at) = (0usize, 0usize, 0usize);
    let mut prompt_ids = Vec::new();
    for frame in &recording.frames {
        let method = frame.m["method"].as_str();
        let params = &frame.m["params"];
        if frame.dir == Direction::In {
            if let Some(mark) = mark(&params["update"]) {
                *expected.entry(mark.clone()).or_default() += 1;
                reached = Some(mark);
            }
            if method.is_none() && prompt_ids.contains(&frame.m["id"]) {
                turns_over += 1;
            }
            continue;
        }
        // Before saying anything, let the profile get as far as the recording was.
        if prompts > 0 && turns_over == prompts {
            while daemon.idles < idle_at {
                daemon.next().await;
            }
            prompts = 0;
            turns_over = 0;
        }
        if prompts > 0
            && let Some(mark) = &reached
        {
            while daemon.seen.get(mark).copied().unwrap_or_default() < expected[mark] {
                daemon.next().await;
            }
        }
        match method {
            Some("initialize") => {
                let id = daemon
                    .request("initialize", json!({"protocolVersion": 2}))
                    .await;
                let welcome = daemon.response(id).await;
                assert_eq!(welcome["result"]["protocolVersion"], json!(2));
                let adapter = recording.header.adapter.split('@').next();
                assert_eq!(welcome["result"]["info"]["name"].as_str(), adapter);
            }
            Some("session/new") => {
                let id = daemon.request("session/new", params.clone()).await;
                let created = daemon.response(id).await;
                assert!(created["result"]["sessionId"].is_string(), "{created}");
                let model = &created["result"]["configOptions"][0];
                assert_eq!(
                    model["configId"],
                    json!("model"),
                    "v2 names the key configId"
                );
                if pi {
                    assert_eq!(model["currentValue"], json!(recording.header.model));
                }
            }
            // The Pi profile selects the configured model itself.
            Some("session/set_config_option") if pi => {}
            Some("session/set_config_option") => {
                let id = daemon
                    .request("session/set_config_option", params.clone())
                    .await;
                let set = daemon.response(id).await;
                let model = &set["result"]["configOptions"][0];
                assert_eq!(model["configId"], json!("model"), "{set}");
                assert_eq!(model["currentValue"], json!(recording.header.model));
            }
            Some("session/load") => {
                let mut params = params.clone();
                params["replayFrom"] = json!({"type": "start"});
                let id = daemon.request("session/resume", params).await;
                let resumed = daemon.response(id).await;
                assert!(resumed.get("result").is_some(), "{resumed}");
            }
            Some("session/prompt") => {
                prompt_ids.push(frame.m["id"].clone());
                if prompts == 0 {
                    idle_at = daemon.idles + 1;
                }
                prompts += 1;
                reached = None;
                let id = daemon.request("session/prompt", params.clone()).await;
                let sent = daemon.response(id).await;
                assert!(
                    sent["result"]["messageId"].is_string(),
                    "answers at once: {sent}"
                );
            }
            Some(method) => {
                let message = json!({"jsonrpc": "2.0", "method": method, "params": params});
                daemon.send(message).await;
            }
            // The recorded answer to something the adapter asked, such as an approval.
            None => {
                while daemon.asked.is_empty() {
                    daemon.next().await;
                }
                let id = daemon.asked.pop_front().unwrap();
                let mut answer = json!({"jsonrpc": "2.0", "id": id});
                for key in ["result", "error"] {
                    if let Some(outcome) = frame.m.get(key) {
                        answer[key] = outcome.clone();
                    }
                }
                daemon.send(answer).await;
            }
        }
    }
    while prompts > 0 && daemon.idles < idle_at {
        daemon.next().await;
    }
    // And what the adapter said after the last turn, such as a subagent that went on.
    if let Some(mark) = &reached {
        while daemon.seen.get(mark).copied().unwrap_or_default() < expected[mark] {
            daemon.next().await;
        }
    }
}
