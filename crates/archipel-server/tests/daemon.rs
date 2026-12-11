//! Runs the daemon in-process against a fake adapter that replays recorded sessions.
//!
//! The test client sends what the recorded client sent, checks that everything the recorded
//! adapter sent arrives unchanged and in order, and compares what it ends up holding with the
//! renderings in `dev/testdata/vectors`.

mod common;

use archipel_agents::{AgentSpec, Fake, Launcher, Running};
use archipel_core::store::{MemoryStore, SessionRecord, Store, StoreError};
use archipel_core::{
    log::{LogEntry, Record},
    mirror::{Mirror, seq_of},
    render,
    state::Direction,
    transcript::{Frame, Transcript},
};
use archipel_schema::{ext, rules::RuleSet};
use archipel_server::{Handle, Scope, Server, SqliteStore};
use archipel_transport::Link;
use common::{agent, answer, ask, gone, launched, response, started, within};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::mpsc;

fn testdata() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../dev/testdata")
}

/// `set/name`, or just `name` for a Claude recording.
fn qualified(name: &str) -> String {
    if name.contains('/') {
        name.to_owned()
    } else {
        format!("claude-v2/{name}")
    }
}

fn transcript(name: &str) -> Transcript {
    let path = testdata().join(format!("transcripts/{}.ndjson", qualified(name)));
    Transcript::parse(&fs::read_to_string(path).expect("readable")).expect("parses")
}

/// Every recording there is, by set. A recording that is lost, renamed or added without
/// being named here fails every test that plays them all, so none goes unplayed unnoticed.
/// (The transcripts in `handwritten-v2` are not recordings and are not played here: they
/// begin without an `initialize`, which the fake adapter needs. `archipel-core` runs them.)
const RECORDINGS: &[(&str, &[&str])] = &[
    ("antigravity-v2", V1_ADAPTER),
    ("claude-v2", HARNESS_V2),
    ("codex-v2", HARNESS_V2),
    ("opencode-v2", V1_ADAPTER),
    (
        "pi-v2",
        &[
            "approval_write",
            "compact",
            "files",
            "interrupt",
            "question",
            "reload",
            "simple",
            "steer",
            "stream",
            "subagent",
            "todo",
            "web",
        ],
    ),
];

/// Claude's and Codex's recordings are of the same seventeen scenarios.
const HARNESS_V2: &[&str] = &[
    "approval_command",
    "approval_denied",
    "background",
    "command_output",
    "compact",
    "failing_command",
    "files",
    "interrupt",
    "multi_turn",
    "plan",
    "question",
    "simple",
    "steer",
    "subagent",
    "subagents_parallel",
    "thinking",
    "web_search",
];

/// Antigravity's and OpenCode's recordings, made with `dev/record/v1rec.mjs`, are of the same
/// fourteen scenarios.
const V1_ADAPTER: &[&str] = &[
    "approval_command",
    "approval_denied",
    "command_output",
    "failing_command",
    "files",
    "interrupt",
    "multi_turn",
    "plan",
    "question",
    "reload",
    "simple",
    "subagent",
    "thinking",
    "web_search",
];

/// The recordings these tests cannot play: they start by reloading a session the harness
/// already had, and the tests here create the session. `archipel-core`'s tests run them.
const RELOADS: &[&str] = &[
    "antigravity-v2/reload",
    "opencode-v2/reload",
    "pi-v2/reload",
];

/// The recordings in `dev/testdata/transcripts`, which must be exactly [`RECORDINGS`].
fn recorded() -> Vec<String> {
    let mut found = Vec::new();
    for (set, _) in RECORDINGS {
        for file in fs::read_dir(testdata().join("transcripts").join(set))
            .expect("transcripts exist")
            .flatten()
        {
            let path = file.path();
            if path.extension().is_some_and(|ext| ext == "ndjson") {
                found.push(format!(
                    "{set}/{}",
                    path.file_stem().unwrap().to_string_lossy()
                ));
            }
        }
    }
    found.sort();
    let expected: Vec<String> = RECORDINGS
        .iter()
        .flat_map(|(set, names)| names.iter().map(move |name| format!("{set}/{name}")))
        .collect();
    assert_eq!(
        found, expected,
        "dev/testdata/transcripts and RECORDINGS do not name the same recordings"
    );
    found
}

/// Every recording that creates its session: Claude's and Codex's, Pi's as the Pi profile
/// translates them, and Antigravity's as any v1 adapter is translated. All but [`RELOADS`].
fn all_transcripts() -> Vec<(String, Transcript)> {
    let mut reloads = Vec::new();
    let mut playable = Vec::new();
    for name in recorded() {
        let transcript = transcript(&name);
        let creates = transcript
            .frames
            .iter()
            .any(|frame| frame.m["method"] == "session/new");
        if creates {
            playable.push((name, transcript));
        } else {
            reloads.push(name);
        }
    }
    assert_eq!(
        reloads, RELOADS,
        "the recordings left out are the ones named, no more and no fewer"
    );
    playable
}

/// The rendering stored for a transcript, without its heading lines.
fn vector(name: &str) -> String {
    let text = fs::read_to_string(testdata().join(format!("vectors/{}.txt", qualified(name))))
        .expect("vector exists");
    let (_, body) = text.split_once("\n\n").expect("heading, blank line, body");
    body.to_owned()
}

fn fake(transcript: &Transcript) -> AgentSpec {
    AgentSpec {
        id: "claude".into(),
        name: "Fake Claude".into(),
        harness: Some("claude".into()),
        launcher: Arc::new(Fake {
            transcript: transcript.clone(),
            speed: 0.0,
        }),
    }
}

/// The session id the recorded adapter gave out.
fn session_of(transcript: &Transcript) -> String {
    transcript
        .frames
        .iter()
        .find_map(|frame| frame.m.pointer("/result/sessionId")?.as_str())
        .expect("a session/new response")
        .to_owned()
}

/// Whether `response` is the fake adapter's refusal of a `session/prompt` its recording
/// does not have. Only the adapter words it so, which makes it a sign that the prompt got
/// there. The code alone (-32603) is none: the daemon's own failures carry it too.
fn refused_by_the_fake(response: &Value) -> bool {
    response["error"]["message"]
        .as_str()
        .is_some_and(|said| said == "the recorded session has no `session/prompt` at this point")
}

/// The daemon wrote this message itself: an update it adds to the log, or a session summary.
fn from_daemon(message: &Value) -> bool {
    message.pointer("/params/update/_meta/archipel/origin") == Some(&json!("daemon"))
        || message["method"] == ext::NOTIFICATION_SESSIONS_UPDATED
}

fn without_meta(params: &Value) -> Value {
    let mut params = params.clone();
    if let Some(object) = params.as_object_mut() {
        object.remove("_meta");
    }
    params
}

/// An app connected to the daemon, with its copy of one session.
struct App {
    link: Link,
    next_id: u64,
    rules: RuleSet,
    mirror: Mirror,
    /// Everything sent and received, as transcript frames.
    log: Vec<Value>,
}

impl App {
    async fn connect(server: &Handle) -> Self {
        Self::connect_with(server, Mirror::default()).await
    }

    /// Connects an app that already holds part of a session, as after losing its connection.
    async fn connect_with(server: &Handle, mirror: Mirror) -> Self {
        Self::connect_as(server, mirror, Scope::Admin)
    }

    fn observer(server: &Handle) -> Self {
        Self::connect_as(server, Mirror::default(), Scope::Observe)
    }

    fn connect_as(server: &Handle, mirror: Mirror, scope: Scope) -> Self {
        let (ours, theirs) = Link::pair();
        server.connect_as(theirs, scope);
        Self {
            link: ours,
            next_id: 100,
            rules: RuleSet::pinned(),
            mirror,
            log: Vec::new(),
        }
    }

    async fn request(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.mirror.sent(&self.rules, &message).expect("applies");
        self.log.push(json!({"dir": "out", "m": message}));
        self.link.tx.send(message).await.expect("daemon is up");
        id
    }

    async fn notify(&mut self, method: &str, params: Value) {
        let message = json!({"jsonrpc": "2.0", "method": method, "params": params});
        self.log.push(json!({"dir": "out", "m": message}));
        self.link.tx.send(message).await.expect("daemon is up");
    }

    async fn answer(&mut self, id: &Value, result: Value) {
        let message = json!({"jsonrpc": "2.0", "id": id, "result": result});
        self.log.push(json!({"dir": "out", "m": message}));
        self.link.tx.send(message).await.expect("daemon is up");
    }

    /// Answers the request `id` as `recorded` did: with its result, or with its error.
    async fn answer_as(&mut self, id: &Value, recorded: &Value) {
        let mut message = json!({"jsonrpc": "2.0", "id": id});
        match outcome(recorded) {
            Err(error) => message["error"] = error.clone(),
            Ok(result) => message["result"] = result.clone(),
        }
        self.log.push(json!({"dir": "out", "m": message}));
        self.link.tx.send(message).await.expect("daemon is up");
    }

    /// The next message from the daemon, applied to the mirror.
    async fn next(&mut self) -> Value {
        let message = within("the daemon's next message", self.link.rx.recv())
            .await
            .expect("the daemon keeps the connection");
        self.mirror
            .received(&self.rules, &message)
            .expect("applies");
        self.log.push(json!({"dir": "in", "m": message}));
        message
    }

    /// The next message that came from the agent, skipping what the daemon added itself.
    async fn next_from_agent(&mut self) -> Value {
        loop {
            let message = self.next().await;
            if !from_daemon(&message) {
                return message;
            }
        }
    }

    /// Reads until `done` says so, and returns that message.
    async fn until(&mut self, done: impl Fn(&Value) -> bool) -> Value {
        loop {
            let message = self.next().await;
            if done(&message) {
                return message;
            }
        }
    }

    /// Sends a request and reads until its response.
    async fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.request(method, params).await;
        self.until(|message| message.get("method").is_none() && message["id"] == json!(id))
            .await
    }

    /// Attaches to a session, from the mirror's position if it has one, and reads until the
    /// app is up to date.
    async fn attach(&mut self, session_id: &str) {
        let after = (self.mirror.seq > 0).then_some(self.mirror.seq);
        let params = json!({"sessionId": session_id, "afterSeq": after});
        let response = self.call(ext::METHOD_SESSION_ATTACH, params).await;
        let result = &response["result"];
        let head = result["headSeq"].as_u64().expect("a head");
        if result["catchUp"] == json!("replay") {
            self.mirror.reset();
            self.until(|message| message["params"]["update"]["sessionUpdate"] == "replay_complete")
                .await;
        } else {
            assert!(after.is_some(), "a delta only when a position was given");
            while self.mirror.seq < head {
                self.next().await;
            }
        }
        assert_eq!(self.mirror.seq, head);
    }

    fn rendering(&self) -> String {
        render::conversation(&self.mirror.conversation)
    }

    /// What the app holds, as JSON.
    fn state(&self) -> Value {
        serde_json::to_value(&self.mirror.conversation).expect("serialises")
    }

    /// Everything sent and received, one frame per line.
    fn frames(&self) -> String {
        self.log
            .iter()
            // Session summaries carry the time of day, and a mirror has no use for them.
            .filter(|frame| frame["m"]["method"] != ext::NOTIFICATION_SESSIONS_UPDATED)
            .map(|frame| format!("{frame}\n"))
            .collect()
    }
}

/// What a response says: its result, or its error. A `null` error is none, and a response
/// with neither says `null`, as the daemon reads them.
fn outcome(response: &Value) -> Result<&Value, &Value> {
    match response.get("error").filter(|error| !error.is_null()) {
        Some(error) => Err(error),
        None => Ok(response.get("result").unwrap_or(&Value::Null)),
    }
}

/// Plays the client's part of a recorded session against the daemon.
#[derive(Default)]
struct Driver {
    /// Recorded request id to the id this client used.
    ids: HashMap<String, u64>,
    /// Requests from the agent that are waiting for the recorded answer.
    unanswered: VecDeque<Value>,
    last_seq: u64,
    /// Responses that arrived before updates the recording has ahead of them. The daemon
    /// holds a new session's updates back until the session exists, so that can happen.
    early: Vec<Value>,
}

impl Driver {
    async fn play(&mut self, app: &mut App, frames: &[Frame]) {
        for frame in frames {
            let method = frame.m.get("method").and_then(Value::as_str);
            let params = frame.m.get("params").cloned().unwrap_or(Value::Null);
            match (frame.dir, method, frame.m.get("id")) {
                (Direction::Out, Some(method), Some(id)) => {
                    let ours = app.request(method, params).await;
                    self.ids.insert(id.to_string(), ours);
                }
                (Direction::Out, Some(method), None) => app.notify(method, params).await,
                (Direction::Out, None, _) => {
                    let id = self.unanswered.pop_front().expect("a request to answer");
                    app.answer_as(&id, &frame.m).await;
                    let told = self.numbered(app.next_from_agent().await);
                    assert_eq!(told["method"], ext::NOTIFICATION_REQUEST_RESOLVED);
                    assert_eq!(told["params"]["requestId"], id);
                    // The log holds the result or the error, whichever the answer was.
                    let (Ok(logged) | Err(logged)) = outcome(&frame.m);
                    assert_eq!(&told["params"]["outcome"], logged);
                }
                (Direction::In, None, Some(id)) => {
                    let ours = json!(self.ids[&id.to_string()]);
                    let got = match self.early.iter().position(|early| early["id"] == ours) {
                        Some(at) => self.early.remove(at),
                        None => app.next_from_agent().await,
                    };
                    assert_eq!(got["id"], json!(self.ids[&id.to_string()]), "a response");
                    if method_of(frames, id) != Some("initialize") {
                        // A result as that result and an error as that error: comparing
                        // only `result` would take any error for any other.
                        assert_eq!(outcome(&got), outcome(&frame.m), "passed on unchanged");
                    }
                }
                (Direction::In, Some("session/update"), None) => {
                    let got = loop {
                        let got = app.next_from_agent().await;
                        if got.get("method").is_some() {
                            break got;
                        }
                        self.early.push(got);
                    };
                    let got = self.numbered(got);
                    assert_eq!(got["method"], "session/update");
                    assert_eq!(without_meta(&got["params"]), params, "passed on unchanged");
                }
                (Direction::In, Some(method), Some(_)) => {
                    let got = self.numbered(app.next_from_agent().await);
                    assert_eq!(got["method"], method);
                    assert_eq!(without_meta(&got["params"]), without_meta(&params));
                    self.unanswered.push_back(got["id"].clone());
                }
                // Other notifications from the adapter (account status) are not passed on.
                (Direction::In, _, None) => {}
            }
        }
    }

    /// Checks that a logged message carries the next sequence number.
    fn numbered(&mut self, message: Value) -> Value {
        let seq = seq_of(&message).expect("a sequence number");
        assert!(
            seq > self.last_seq,
            "sequence numbers grow: {seq} after {}",
            self.last_seq
        );
        self.last_seq = seq;
        message
    }
}

/// The method of the recorded request with the given id.
fn method_of<'a>(frames: &'a [Frame], id: &Value) -> Option<&'a str> {
    frames
        .iter()
        .find(|frame| frame.dir == Direction::Out && frame.m.get("id") == Some(id))
        .and_then(|frame| frame.m.get("method")?.as_str())
}

async fn every_recorded_session_passes_through_unchanged_and_replays_the_same() {
    let mut stale = Vec::new();
    for (name, transcript) in all_transcripts() {
        println!("playing {name}");
        // A clock that moves by a fixed step each time it is read, so that the times in
        // the fixtures are the same at every run.
        let ticks = std::sync::atomic::AtomicU64::new(1_800_000_000_000);
        let clock = move || ticks.fetch_add(250, std::sync::atomic::Ordering::Relaxed);
        let server = Server::builder()
            .agent(fake(&transcript))
            .clock(clock)
            .start();
        let session = session_of(&transcript);

        // Live: what the app holds at the end is what a direct client would hold.
        let mut live = App::connect(&server).await;
        Driver::default().play(&mut live, &transcript.frames).await;
        assert_eq!(live.rendering(), vector(&name), "{name}: live");

        // Another app arrives afterwards and gets the session from the log.
        let mut late = App::connect(&server).await;
        late.call("initialize", json!({"protocolVersion": 2})).await;
        late.attach(&session).await;
        assert_eq!(late.rendering(), vector(&name), "{name}: replay");
        assert_eq!(
            late.state(),
            live.state(),
            "{name}: a replay gives exactly the live state"
        );
        fixtures(&name, &live, &late, &mut stale);

        // A plain ACP v2 client, using only `session/resume`.
        let mut plain = App::connect(&server).await;
        let params = json!({"sessionId": session, "cwd": "/", "mcpServers": [], "replayFrom": {"type": "start"}});
        let response = plain.call("session/resume", params).await;
        assert!(response.get("result").is_some(), "{name}: {response}");
        assert_eq!(plain.rendering(), vector(&name), "{name}: session/resume");

        let listed = live.call(ext::METHOD_SESSIONS_LIST, json!({})).await;
        let listed = &listed["result"]["sessions"][0];
        assert_eq!(listed["sessionId"], json!(session), "{name}");
        assert_eq!(listed["live"], json!(true), "{name}");
        assert_eq!(listed["state"], json!("idle"), "{name}");
        assert_eq!(listed["headSeq"], json!(live.mirror.seq), "{name}");
        server.shutdown().await;
    }
    assert!(
        stale.is_empty(),
        "dev/testdata/daemon is out of date for {stale:?}; run with UPDATE_VECTORS=1 and review the diff"
    );
}

/// Recordings of what an app sees through the daemon, for the client SDKs in other languages:
/// the live conversation, a replay of it, and the state both must end in.
const FIXTURES: &[&str] = &[
    "claude-v2/approval_denied",
    "claude-v2/files",
    "claude-v2/plan",
    "claude-v2/question",
    "claude-v2/subagent",
    "pi-v2/files",
    "pi-v2/steer",
];

fn fixtures(name: &str, live: &App, late: &App, stale: &mut Vec<String>) {
    if !FIXTURES.contains(&name) {
        return;
    }
    let state = serde_json::to_string_pretty(&live.state()).unwrap() + "\n";
    for (suffix, text) in [
        ("live.ndjson", live.frames()),
        ("replay.ndjson", late.frames()),
        ("state.json", state),
    ] {
        let path = testdata().join(format!("daemon/{name}.{suffix}"));
        if std::env::var_os("UPDATE_VECTORS").is_some() {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, &text).unwrap();
        } else if fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
            stale.push(format!("{name}.{suffix}"));
        }
    }
}

/// Whether an update in `value` carries a tool call's raw input or output.
fn holds_raw(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            (map.contains_key("sessionUpdate")
                && (map.contains_key("rawInput") || map.contains_key("rawOutput")))
                || map.values().any(holds_raw)
        }
        Value::Array(items) => items.iter().any(holds_raw),
        _ => false,
    }
}

/// `value` without any `rawInput` or `rawOutput`.
fn without_raw(mut value: Value) -> Value {
    match &mut value {
        Value::Object(map) => {
            map.remove("rawInput");
            map.remove("rawOutput");
            for inner in map.values_mut() {
                *inner = without_raw(inner.take());
            }
        }
        Value::Array(items) => {
            for inner in items {
                *inner = without_raw(inner.take());
            }
        }
        _ => {}
    }
    value
}

/// A long session is mostly what its tools read and returned, which an app that draws a call's
/// content never reads: an app can ask for the catch-up without it.
async fn a_catch_up_without_raw_leaves_out_what_the_tools_were_given_and_returned() {
    let mut some_raw = false;
    for (name, transcript) in all_transcripts() {
        let server = Server::builder().agent(fake(&transcript)).start();
        let session = session_of(&transcript);
        let mut live = App::connect(&server).await;
        Driver::default().play(&mut live, &transcript.frames).await;
        some_raw |= live.log.iter().any(holds_raw);

        let mut lean = App::connect(&server).await;
        let params = json!({"sessionId": session, "withoutRaw": true});
        lean.call(ext::METHOD_SESSION_ATTACH, params).await;
        lean.until(|message| message["params"]["update"]["sessionUpdate"] == "replay_complete")
            .await;
        assert!(!lean.log.iter().any(holds_raw), "{name}: a raw field");
        assert_eq!(lean.rendering(), vector(&name), "{name}: drawn the same");
        assert_eq!(
            without_raw(lean.state()),
            without_raw(live.state()),
            "{name}: nothing else is left out"
        );
        server.shutdown().await;
    }
    assert!(some_raw, "no recorded session has a raw field");
}

async fn an_app_that_lost_its_connection_catches_up_from_where_it_was() {
    for (name, transcript) in all_transcripts() {
        let server = Server::builder().agent(fake(&transcript)).start();
        let session = session_of(&transcript);
        // Stop just before the client's last message. The fake adapter waits for it, so
        // everything after it is certain to happen while the watcher is away.
        let cut = transcript
            .frames
            .iter()
            .rposition(|frame| frame.dir == Direction::Out)
            .expect("the client says something");

        let mut driver = Driver::default();
        let mut live = App::connect(&server).await;
        driver.play(&mut live, &transcript.frames[..cut]).await;

        let mut watcher = App::connect(&server).await;
        watcher.attach(&session).await;
        let seen = watcher.mirror.seq;
        let App { mirror, link, .. } = watcher;
        drop(link); // the connection is lost; the session goes on

        driver.play(&mut live, &transcript.frames[cut..]).await;

        let mut back = App::connect_with(&server, mirror).await;
        back.attach(&session).await;
        assert!(
            back.mirror.seq > seen,
            "{name}: something happened meanwhile"
        );
        assert_eq!(back.rendering(), vector(&name), "{name}");
        server.shutdown().await;
    }
}

async fn an_unanswered_approval_waits_and_the_first_answer_wins() {
    let transcript = transcript("approval_denied");
    let session = session_of(&transcript);
    let asked = transcript
        .frames
        .iter()
        .position(|frame| frame.m["method"] == "session/request_permission")
        .expect("an approval request");
    let server = Server::builder().agent(fake(&transcript)).start();

    // The first app sees the request and goes away without answering.
    let mut first = App::connect(&server).await;
    Driver::default()
        .play(&mut first, &transcript.frames[..=asked])
        .await;
    drop(first);

    // Two apps arrive later. Both are asked.
    let mut second = App::connect(&server).await;
    second
        .call(
            "initialize",
            json!({"protocolVersion": 2, "info": {"name": "second app"}}),
        )
        .await;
    second.attach(&session).await;
    let mut third = App::connect(&server).await;
    third.attach(&session).await;
    let pending = |app: &App| -> Vec<String> {
        let (_, root) = app.mirror.conversation.root().expect("a session");
        root.pending_requests().map(|(id, _)| id.clone()).collect()
    };
    assert_eq!(pending(&second).len(), 1);
    assert_eq!(pending(&second), pending(&third));
    let request_id = json!(pending(&second)[0]);

    // The second app answers as recorded; the session runs to its recorded end.
    let mut driver = Driver {
        unanswered: VecDeque::from([request_id.clone()]),
        ..Driver::default()
    };
    driver
        .play(&mut second, &transcript.frames[asked + 1..])
        .await;
    assert_eq!(second.rendering(), vector("approval_denied"));

    // The third app answers too late: nothing changes, and it was told who answered.
    third
        .answer(
            &request_id,
            json!({"outcome": {"outcome": "selected", "optionId": "allow"}}),
        )
        .await;
    let told = third
        .until(|message| message["method"] == ext::NOTIFICATION_REQUEST_RESOLVED)
        .await;
    assert_eq!(told["params"]["resolvedBy"], json!("second app"));
    third.attach(&session).await;
    assert_eq!(third.rendering(), vector("approval_denied"));
    server.shutdown().await;
}

/// A database file of one test's own. It is removed when the test ends, however it ends:
/// a failed test leaves nothing behind for the next run to open.
struct TempDatabase(PathBuf);

impl TempDatabase {
    fn new() -> Self {
        // The same test runs more than once in this process, at the same time.
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let name = format!(
            "archipel-daemon-{}-{}.sqlite",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let database = Self(std::env::temp_dir().join(name));
        database.remove();
        database
    }

    fn remove(&self) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = fs::remove_file(format!("{}{suffix}", self.0.display()));
        }
    }
}

impl Drop for TempDatabase {
    fn drop(&mut self) {
        self.remove();
    }
}

async fn a_restarted_daemon_serves_sessions_from_its_log_and_wakes_them() {
    let database = TempDatabase::new();
    let path = &database.0;
    let finished = transcript("subagent");
    let interrupted = transcript("approval_command");

    // First daemon: one session runs to its end, another stops while an approval is open.
    let cut = interrupted
        .frames
        .iter()
        .position(|frame| frame.m["method"] == "session/request_permission")
        .expect("an approval request")
        + 1;
    for (transcript, upto) in [(&finished, finished.frames.len()), (&interrupted, cut)] {
        let server = Server::builder()
            .agent(fake(transcript))
            .store(SqliteStore::open(path).unwrap())
            .start();
        let mut app = App::connect(&server).await;
        Driver::default()
            .play(&mut app, &transcript.frames[..upto])
            .await;
        server.shutdown().await;
    }

    // Second daemon, same file.
    let server = Server::builder()
        .agent(fake(&finished))
        .store(SqliteStore::open(path).unwrap())
        .start();
    let mut app = App::connect(&server).await;
    let listed = app.call(ext::METHOD_SESSIONS_LIST, json!({})).await;
    let sessions = listed["result"]["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 2);
    assert!(
        sessions
            .iter()
            .all(|session| session["live"] == json!(false))
    );

    // The finished session reads exactly as before, subagent included, with no adapter running.
    app.attach(&session_of(&finished)).await;
    assert_eq!(app.rendering(), vector("subagent"));

    // The interrupted one is reported as stopped, not left "running" for ever.
    let mut other = App::connect(&server).await;
    other.attach(&session_of(&interrupted)).await;
    let (_, root) = other.mirror.conversation.root().unwrap();
    assert_eq!(root.values["state"]["state"], json!("idle"));
    assert_eq!(root.values["state"]["stopReason"], json!("cancelled"));
    assert_eq!(
        root.events.last().unwrap()["sessionUpdate"],
        json!("notice")
    );
    let (_, approval) = root
        .requests
        .first()
        .expect("the approval is in the history");
    assert_eq!(
        approval.outcome,
        Some(json!({"outcome": {"outcome": "cancelled"}}))
    );

    // A prompt wakes the finished session: the adapter is started and asked to resume it.
    // (The fake then refuses the prompt, because its recording starts with a new session.)
    let params =
        json!({"sessionId": session_of(&finished), "prompt": [{"type": "text", "text": "more"}]});
    let response = app.call("session/prompt", params).await;
    assert!(
        refused_by_the_fake(&response),
        "the adapter was reached: {response}"
    );
    let listed = app.call(ext::METHOD_SESSIONS_LIST, json!({})).await;
    let woken = listed["result"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["sessionId"] == json!(session_of(&finished)))
        .unwrap();
    assert_eq!(woken["live"], json!(true));

    server.shutdown().await;
}

/// A transcript written in the test, from its frames.
fn written(frames: &[Value]) -> Transcript {
    let header = json!({"transcript": 1, "scenario": "unknown", "agent": "x", "harness": "x", "adapter": "x",
        "protocol": 2, "model": "x", "prompts": [], "recordedAt": "2026-11-23"});
    let text: Vec<String> = std::iter::once(&header)
        .chain(frames.iter())
        .map(Value::to_string)
        .collect();
    Transcript::parse(&text.join("\n")).unwrap()
}

/// A session in which the agent refuses a request with `refusal`, and the user answers an
/// approval with an error. No recording has either.
fn with_errors(refusal: &Value) -> Transcript {
    written(&[
        json!({"dir": "out", "t": 0, "m": {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 2}}}),
        json!({"dir": "in", "t": 1, "m": {"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": 2, "capabilities": {}}}}),
        json!({"dir": "out", "t": 2, "m": {"jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {"cwd": "/work", "mcpServers": []}}}),
        json!({"dir": "in", "t": 3, "m": {"jsonrpc": "2.0", "id": 2, "result": {"sessionId": "s1"}}}),
        json!({"dir": "out", "t": 4, "m": {"jsonrpc": "2.0", "id": 3, "method": "_acme/checkpoint/create", "params": {"sessionId": "s1"}}}),
        json!({"dir": "in", "t": 5, "m": {"jsonrpc": "2.0", "id": 3, "error": refusal}}),
        json!({"dir": "in", "t": 6, "m": {"jsonrpc": "2.0", "id": 7, "method": "session/request_permission",
            "params": {"sessionId": "s1", "title": "rm", "options": []}}}),
        json!({"dir": "out", "t": 7, "m": {"jsonrpc": "2.0", "id": 7, "error": {"code": -32000, "message": "this app cannot ask"}}}),
        json!({"dir": "in", "t": 8, "m": {"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1", "update": {
            "sessionUpdate": "agent_message_chunk", "messageId": "m1", "content": {"type": "text", "text": "then not"}}}}}),
    ])
}

async fn an_error_passes_through_as_that_error_in_both_directions() {
    let refusal =
        json!({"code": -32050, "message": "no checkpoints here", "data": {"why": [1, 2]}});
    let transcript = with_errors(&refusal);
    let server = Server::builder().agent(fake(&transcript)).start();

    // The driver checks the agent's error as it reaches the app, and answers the approval
    // with the error the transcript has. The fake goes on only once it has that answer.
    let mut live = App::connect(&server).await;
    Driver::default().play(&mut live, &transcript.frames).await;
    let error = live
        .log
        .iter()
        .find(|frame| frame["dir"] == "in" && frame["m"].get("error").is_some())
        .expect("an error came in");
    assert_eq!(error["m"]["error"], refusal);

    // The log has the user's answer as the error it was.
    let mut late = App::connect(&server).await;
    late.attach("s1").await;
    for app in [&live, &late] {
        let (_, root) = app.mirror.conversation.root().unwrap();
        let (_, approval) = root.requests.first().expect("the approval");
        assert_eq!(
            approval.outcome,
            Some(json!({"code": -32000, "message": "this app cannot ask"}))
        );
    }
    server.shutdown().await;
}

/// The driver itself: it must not take one error for another, which it did while it
/// compared only `result`, absent from both.
#[tokio::test]
#[should_panic(expected = "passed on unchanged")]
async fn the_driver_tells_one_error_from_another() {
    let sent = with_errors(&json!({"code": -32050, "message": "no checkpoints here"}));
    let expected = with_errors(&json!({"code": -32603, "message": "something else"}));
    let server = Server::builder().agent(fake(&sent)).start();
    let mut app = App::connect(&server).await;
    Driver::default().play(&mut app, &expected.frames).await;
}

async fn content_the_daemon_does_not_know_passes_through() {
    let frames = [
        json!({"dir": "out", "t": 0, "m": {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 2}}}),
        json!({"dir": "in", "t": 1, "m": {"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": 2, "capabilities": {}}}}),
        json!({"dir": "out", "t": 2, "m": {"jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {"cwd": "/work", "mcpServers": []}}}),
        json!({"dir": "in", "t": 3, "m": {"jsonrpc": "2.0", "id": 2, "result": {"sessionId": "s1"}}}),
        json!({"dir": "out", "t": 4, "m": {"jsonrpc": "2.0", "id": 3, "method": "_acme/checkpoint/create", "params": {"sessionId": "s1", "label": "before"}}}),
        json!({"dir": "in", "t": 5, "m": {"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1", "update": {
            "sessionUpdate": "x.acme.checkpoint", "checkpointId": "c1", "ref": "refs/acme/1", "nested": {"anything": [1, 2, {"deep": true}]}}}}}),
        json!({"dir": "in", "t": 6, "m": {"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1", "update": {
            "sessionUpdate": "agent_message_chunk", "messageId": "m1", "content": {"type": "text", "text": "hi"}, "futureField": {"a": 1},
            "_meta": {"x.acme": {"cost": 3}}}}}}),
        json!({"dir": "in", "t": 7, "m": {"jsonrpc": "2.0", "id": 3, "result": {"checkpointId": "c1", "extra": [true]}}}),
    ];
    let transcript = written(&frames);
    let server = Server::builder().agent(fake(&transcript)).start();

    // The driver checks that the unknown method's answer and both updates arrive unchanged.
    let mut live = App::connect(&server).await;
    Driver::default().play(&mut live, &transcript.frames).await;

    let mut late = App::connect(&server).await;
    late.attach("s1").await;
    for app in [&live, &late] {
        let (_, root) = app.mirror.conversation.root().unwrap();
        assert_eq!(root.unknown.len(), 1);
        assert_eq!(
            root.unknown[0]["nested"]["anything"][2]["deep"],
            json!(true)
        );
        assert_eq!(
            root.collections["agentMessage"]["m1"]["messageId"],
            json!("m1")
        );
    }
    server.shutdown().await;
}

async fn when_the_adapter_dies_its_sessions_are_closed_cleanly_and_the_next_request_restarts_it() {
    let (starts, mut adapters) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent("claude", None, starts))
        .start();
    let mut app = App::connect(&server).await;

    // The adapter starts on the app's first request and answers the daemon's `initialize`.
    let initialize = app
        .request(
            "initialize",
            json!({"protocolVersion": 2, "info": {"name": "test"}}),
        )
        .await;
    let mut adapter = launched(&mut adapters).await;
    let asked = common::next(&mut adapter).await;
    assert_eq!(asked["method"], "initialize");
    assert_eq!(asked["params"]["protocolVersion"], json!(2));
    let answer = json!({"jsonrpc": "2.0", "id": asked["id"], "result": {"protocolVersion": 2, "capabilities": {"session": {"fork": {}}}}});
    adapter.tx.send(answer).await.unwrap();
    let ready = app
        .until(|message| message["id"] == json!(initialize))
        .await;
    assert_eq!(
        ready["result"]["capabilities"]["session"]["fork"],
        json!({})
    );
    assert_eq!(ready["result"]["info"]["name"], json!("archipel"));

    // A session with a running turn and an open approval.
    let servers = json!([{"name": "docs", "command": "docs-mcp", "args": [], "env": []}]);
    let new = app
        .request(
            "session/new",
            json!({"cwd": "/work", "mcpServers": servers}),
        )
        .await;
    let asked = common::next(&mut adapter).await;
    assert_eq!(asked["method"], "session/new");
    // An update that overtakes the response is kept, not lost.
    for message in [
        json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1", "update": {"sessionUpdate": "state_update", "state": "running", "background": []}}}),
        json!({"jsonrpc": "2.0", "id": asked["id"], "result": {"sessionId": "s1"}}),
        json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1", "update": {"sessionUpdate": "tool_call_update", "toolCallId": "t1", "title": "rm -rf", "status": "pending"}}}),
        json!({"jsonrpc": "2.0", "id": 9, "method": "session/request_permission", "params": {"sessionId": "s1", "title": "rm -rf",
            "subject": {"type": "tool_call", "toolCall": {"toolCallId": "t1", "title": "rm -rf"}}, "options": []}}),
    ] {
        adapter.tx.send(message).await.unwrap();
    }
    app.until(|message| message["id"] == json!(new)).await;
    app.until(|message| message["method"] == "session/request_permission")
        .await;
    let (_, root) = app.mirror.conversation.root().unwrap();
    assert_eq!(root.values["state"]["state"], json!("running"));

    // The adapter dies. The app is told when the daemon has noticed.
    drop(adapter);
    let stopped = app
        .until(|message| message["params"]["update"]["stopReason"] == "cancelled")
        .await;
    assert!(from_daemon(&stopped));
    let (_, root) = app.mirror.conversation.root().unwrap();
    assert_eq!(
        root.pending_requests().count(),
        0,
        "the approval was cancelled"
    );
    assert_eq!(
        root.collections["toolCall"]["t1"]["status"],
        json!("cancelled"),
        "a tool call that was waiting does not stay pending for ever"
    );
    assert_eq!(
        root.events.last().unwrap()["sessionUpdate"],
        json!("notice")
    );
    let agents = app.call(ext::METHOD_AGENTS_LIST, json!({})).await;
    assert_eq!(agents["result"]["agents"][0]["readiness"], json!("error"));

    // The next prompt starts a new adapter, resumes the session there, then delivers the prompt.
    let prompt = app
        .request("session/prompt", json!({"sessionId": "s1", "prompt": []}))
        .await;
    let mut adapter = launched(&mut adapters).await;
    for (method, result) in [
        ("initialize", json!({"protocolVersion": 2})),
        ("session/resume", json!({})),
        ("session/prompt", json!({"messageId": "m1"})),
    ] {
        let asked = common::next(&mut adapter).await;
        assert_eq!(asked["method"], method);
        if method == "session/resume" {
            assert_eq!(
                asked["params"],
                json!({"sessionId": "s1", "cwd": "/work", "mcpServers": servers}),
                "the session is resumed with the servers it was created with"
            );
        }
        let answer = json!({"jsonrpc": "2.0", "id": asked["id"], "result": result});
        adapter.tx.send(answer).await.unwrap();
    }
    let answered = app.until(|message| message["id"] == json!(prompt)).await;
    assert_eq!(answered["result"]["messageId"], json!("m1"));
    server.shutdown().await;
}

async fn an_observer_reads_everything_and_changes_nothing() {
    let transcript = transcript("approval_denied");
    let session = session_of(&transcript);
    let asked = transcript
        .frames
        .iter()
        .position(|frame| frame.m["method"] == "session/request_permission")
        .expect("an approval request");
    let server = Server::builder().agent(fake(&transcript)).start();
    let mut owner = App::connect(&server).await;
    let mut driver = Driver::default();
    driver.play(&mut owner, &transcript.frames[..=asked]).await;

    let mut observer = App::observer(&server);
    let welcome = observer
        .call("initialize", json!({"protocolVersion": 2}))
        .await;
    assert_eq!(
        welcome["result"]["_meta"]["archipel"]["scope"],
        json!("observe")
    );
    observer.attach(&session).await;
    let (_, root) = observer.mirror.conversation.root().unwrap();
    let (request_id, _) = root
        .pending_requests()
        .next()
        .expect("it sees the approval");
    let request_id = json!(request_id);

    // It may not act: prompting, creating and changing settings are refused.
    for (method, params) in [
        (
            "session/prompt",
            json!({"sessionId": session, "prompt": []}),
        ),
        ("session/new", json!({"cwd": "/", "mcpServers": []})),
        (
            "session/set_config_option",
            json!({"sessionId": session, "configId": "mode", "type": "id", "value": "bypassPermissions"}),
        ),
    ] {
        let refused = observer.call(method, params).await;
        assert_eq!(
            refused["error"]["code"],
            json!(-32003),
            "{method}: {refused}"
        );
    }
    // Its answer to the approval and its cancel are ignored: the owner's answer is the one
    // that counts, and the session runs to its recorded end.
    observer
        .answer(
            &request_id,
            json!({"outcome": {"outcome": "selected", "optionId": "allow-once"}}),
        )
        .await;
    observer
        .notify("session/cancel", json!({"sessionId": session}))
        .await;
    observer.call(ext::METHOD_AGENTS_LIST, json!({})).await; // both were read by now
    driver
        .play(&mut owner, &transcript.frames[asked + 1..])
        .await;
    assert_eq!(owner.rendering(), vector("approval_denied"));

    observer.attach(&session).await;
    assert_eq!(
        observer.rendering(),
        vector("approval_denied"),
        "and it saw all of it"
    );
    server.shutdown().await;
}

async fn sessions_only_the_harness_knows_are_listed_and_adopted_when_opened() {
    for (name, transcript) in all_transcripts() {
        // A replay from the harness has the updates but not the approvals and questions, so
        // only sessions without any can be compared with the stored rendering.
        let has_requests = transcript.frames.iter().any(|frame| {
            frame.dir == Direction::In
                && frame.m.get("method").is_some()
                && frame.m.get("id").is_some()
        });
        let session = session_of(&transcript);
        // A new daemon with an empty log. The harness has one session from earlier.
        let server = Server::builder().agent(fake(&transcript)).start();
        let mut app = App::connect(&server).await;

        let listed = app.call(ext::METHOD_SESSIONS_LIST, json!({})).await;
        let sessions = listed["result"]["sessions"].as_array().unwrap();
        assert_eq!(sessions.len(), 1, "{name}");
        assert_eq!(sessions[0]["sessionId"], json!(session), "{name}");
        assert_eq!(sessions[0]["logged"], json!(false), "{name}");
        let logged = app
            .call(ext::METHOD_SESSIONS_LIST, json!({"loggedOnly": true}))
            .await;
        assert_eq!(logged["result"]["sessions"], json!([]), "{name}");

        // An observer cannot make the daemon load it.
        let mut observer = App::observer(&server);
        observer.call(ext::METHOD_SESSIONS_LIST, json!({})).await;
        let params = json!({"sessionId": session});
        let refused = observer.call(ext::METHOD_SESSION_ATTACH, params).await;
        assert_eq!(refused["error"]["code"], json!(-32003), "{name}");

        // Opening it loads its history from the harness into the log.
        app.attach(&session).await;
        if !has_requests {
            assert_eq!(app.rendering(), vector(&name), "{name}");
        }
        let listed = app.call(ext::METHOD_SESSIONS_LIST, json!({})).await;
        let sessions = listed["result"]["sessions"].as_array().unwrap();
        assert_eq!(sessions.len(), 1, "{name}: listed once, not twice");
        assert_eq!(sessions[0]["logged"], json!(true), "{name}");
        assert_eq!(sessions[0]["live"], json!(true), "{name}");
        assert_eq!(sessions[0]["headSeq"], json!(app.mirror.seq), "{name}");

        // From now on it is an ordinary session: the observer can read it too.
        observer.attach(&session).await;
        assert_eq!(observer.rendering(), app.rendering(), "{name}");
        server.shutdown().await;
    }
}

async fn every_app_is_told_when_a_session_appears_or_its_summary_changes() {
    let transcript = transcript("simple");
    let session = session_of(&transcript);
    let server = Server::builder().agent(fake(&transcript)).start();
    // An app that is connected but attached to nothing, such as one showing a session list.
    let mut sidebar = App::observer(&server);
    sidebar
        .call("initialize", json!({"protocolVersion": 2}))
        .await;

    let mut live = App::connect(&server).await;
    Driver::default().play(&mut live, &transcript.frames).await;

    let mut states = Vec::new();
    loop {
        let told = sidebar.next().await;
        assert_eq!(
            told["method"],
            ext::NOTIFICATION_SESSIONS_UPDATED,
            "nothing else: {told}"
        );
        let summary = &told["params"]["session"];
        assert_eq!(summary["sessionId"], json!(session));
        states.push(summary["state"].clone());
        if summary["state"] == json!("idle") {
            assert!(summary["title"].is_string(), "the title arrived on the way");
            break;
        }
    }
    assert!(states.contains(&json!("running")), "{states:?}");
    server.shutdown().await;
}

async fn sessions_unused_for_longer_than_the_retention_time_are_removed() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let record = |id: &str, at: u64| SessionRecord {
        session_id: id.into(),
        agent_id: "claude".into(),
        cwd: "/work".into(),
        title: None,
        state: None,
        setup: json!({}),
        head_seq: 0,
        created_at: at,
        updated_at: at,
    };
    let mut store = MemoryStore::default();
    store
        .put_session(&record("old", now - 3 * 86_400_000))
        .unwrap();
    store
        .put_session(&record("recent", now - 3_600_000))
        .unwrap();
    let server = Server::builder()
        .store(store)
        .retention(Duration::from_secs(86_400))
        .start();
    let mut app = App::connect(&server).await;
    // The first clean-up runs at start, on its own task: give it a moment.
    for _ in 0..50 {
        let listed = app.call(ext::METHOD_SESSIONS_LIST, json!({})).await;
        let ids: Vec<&str> = listed["result"]["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|session| session["sessionId"].as_str())
            .collect();
        if ids == ["recent"] {
            server.shutdown().await;
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the old session was not removed");
}

/// A store in which every session reads as last used three days ago once `aged` is set.
struct Aging {
    inner: MemoryStore,
    aged: Arc<AtomicBool>,
}

impl Store for Aging {
    fn put_session(&mut self, record: &SessionRecord) -> Result<(), StoreError> {
        self.inner.put_session(record)
    }
    fn sessions(&self) -> Result<Vec<SessionRecord>, StoreError> {
        let mut sessions = self.inner.sessions()?;
        if self.aged.load(Ordering::SeqCst) {
            for session in &mut sessions {
                session.updated_at = session.updated_at.saturating_sub(3 * 86_400_000);
            }
        }
        Ok(sessions)
    }
    fn session(&self, session_id: &str) -> Result<Option<SessionRecord>, StoreError> {
        self.inner.session(session_id)
    }
    fn delete_session(&mut self, session_id: &str) -> Result<(), StoreError> {
        self.inner.delete_session(session_id)
    }
    fn append(
        &mut self,
        root: &str,
        session_id: &str,
        record: &Record,
        at: u64,
    ) -> Result<u64, StoreError> {
        self.inner.append(root, session_id, record, at)
    }
    fn after(&self, root: &str, seq: u64) -> Result<Vec<LogEntry>, StoreError> {
        self.inner.after(root, seq)
    }
}

/// The clean-up runs at start and then every hour, so this test moves the clock: it runs on
/// one thread only, where tokio's clock can be paused.
#[tokio::test(start_paused = true)]
async fn a_session_in_use_is_not_removed_however_long_ago_it_was_last_written() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let mut inner = MemoryStore::default();
    for id in ["unused", "left", "watched", "live", "waking"] {
        let record = SessionRecord {
            session_id: id.into(),
            agent_id: "claude".into(),
            cwd: "/work".into(),
            title: None,
            state: Some("idle".into()),
            setup: json!({}),
            head_seq: 0,
            created_at: now,
            updated_at: now,
        };
        inner.put_session(&record).unwrap();
    }
    let aged = Arc::new(AtomicBool::new(false));
    let store = Aging {
        inner,
        aged: aged.clone(),
    };
    let (starts, mut adapters) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent("claude", None, starts))
        .store(store)
        .retention(Duration::from_secs(86_400))
        .start();
    let attached = async |id: &str| {
        let (mut app, theirs) = Link::pair();
        server.connect(theirs);
        let attach = json!({"sessionId": id});
        ask(&app, 1, ext::METHOD_SESSION_ATTACH, attach).await;
        let (answered, _) = response(&mut app, 1).await;
        assert!(answered["result"].is_object(), "{id}: {answered}");
        app
    };

    // One session has an app attached, and one had: that app left.
    let _watcher = attached("watched").await;
    gone(attached("left").await).await;
    // One is live: its adapter has it open, though no app is attached.
    let (mut user, theirs) = Link::pair();
    server.connect(theirs);
    let title = json!({"sessionId": "live", "title": "kept"});
    ask(&user, 2, "session/set_title", title).await;
    let mut adapter = started(&mut adapters).await;
    for method in ["session/resume", "session/set_title"] {
        let asked = common::next(&mut adapter).await;
        assert_eq!(asked["method"], method);
        answer(&adapter, &asked, json!({})).await;
    }
    response(&mut user, 2).await;
    // One is being woken for a prompt: the adapter has not answered the resume yet.
    let prompt = json!({"sessionId": "waking", "prompt": []});
    ask(&user, 3, "session/prompt", prompt).await;
    let resume = common::next(&mut adapter).await;
    assert_eq!(resume["method"], "session/resume");
    assert_eq!(resume["params"]["sessionId"], "waking");

    // The clean-up at start is over when nothing is left to do, which is when the clock
    // moves. Then all five become old, and an hour later the next clean-up finds them so.
    tokio::time::sleep(Duration::from_secs(1)).await;
    aged.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_secs(3600)).await;

    ask(
        &user,
        4,
        ext::METHOD_SESSIONS_LIST,
        json!({"loggedOnly": true}),
    )
    .await;
    let (listed, _) = response(&mut user, 4).await;
    let mut kept: Vec<&str> = listed["result"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|session| session["sessionId"].as_str())
        .collect();
    kept.sort_unstable();
    assert_eq!(
        kept,
        ["live", "waking", "watched"],
        "the two nobody uses are removed, and only those"
    );

    // What was under way goes on: the session that was being woken gets its prompt.
    answer(&adapter, &resume, json!({})).await;
    let prompted = common::next(&mut adapter).await;
    assert_eq!(prompted["method"], "session/prompt");
    assert_eq!(prompted["params"]["sessionId"], "waking");
    server.shutdown().await;
}

async fn an_extension_adds_its_own_items_and_serves_its_own_methods() {
    let transcript = transcript("simple");
    let session = session_of(&transcript);
    let server = Server::builder().agent(fake(&transcript)).start();
    let mut app = App::connect(&server).await;
    Driver::default().play(&mut app, &transcript.frames).await;

    // An extension is a connection with the `extend` scope that names its namespace.
    let mut extension = App::connect_as(&server, Mirror::default(), Scope::Extend);
    let registered = extension
        .call(ext::METHOD_EXTENSION_REGISTER, json!({"namespace": "acme"}))
        .await;
    assert!(registered.get("result").is_some(), "{registered}");

    // It adds an item of its own kind, saying how clients should hold it.
    let rule = json!({"action": "upsert", "id": "checkpointId"});
    let added = extension
        .call(
            ext::METHOD_SESSION_APPEND,
            json!({"sessionId": session, "state": rule, "update": {
                "sessionUpdate": "x.acme.checkpoint", "checkpointId": "c1", "ref": "refs/acme/1"}}),
        )
        .await;
    let seq = added["result"]["seq"].as_u64().expect("a sequence number");

    // The attached app gets it like any update, and holds it as an item in the timeline.
    let got = app.until(|message| seq_of(message) == Some(seq)).await;
    assert_eq!(got["params"]["update"]["ref"], json!("refs/acme/1"));
    assert_eq!(
        got["params"]["update"]["_meta"]["archipel"]["origin"],
        json!("extension")
    );
    let held = |app: &App| {
        let (_, root) = app.mirror.conversation.root().unwrap();
        let last = root.timeline.last().unwrap().clone();
        (
            last.target,
            root.collections["x.acme.checkpoint"]["c1"].clone(),
        )
    };
    assert_eq!(
        held(&app).0,
        "x.acme.checkpoint",
        "it comes after the turn's items"
    );
    assert!(
        app.rendering().contains("[x.acme.checkpoint] "),
        "{}",
        app.rendering()
    );

    // A later update with the same id changes the item instead of adding another.
    let changed = extension
        .call(
            ext::METHOD_SESSION_APPEND,
            json!({"sessionId": session, "state": rule, "update": {
                "sessionUpdate": "x.acme.checkpoint", "checkpointId": "c1", "restored": true}}),
        )
        .await;
    let seq = changed["result"]["seq"].as_u64().unwrap();
    app.until(|message| seq_of(message) == Some(seq)).await;
    let (_, item) = held(&app);
    assert_eq!(
        (&item["ref"], &item["restored"]),
        (&json!("refs/acme/1"), &json!(true))
    );
    let (_, root) = app.mirror.conversation.root().unwrap();
    assert_eq!(root.collections["x.acme.checkpoint"].len(), 1);

    // An app that arrives later gets the same from the log.
    let mut late = App::connect(&server).await;
    late.attach(&session).await;
    assert_eq!(late.rendering(), app.rendering());

    // The app calls a method of the extension; the daemon carries it there and back.
    let call = app
        .request("_x/acme/checkpoint/restore", json!({"checkpointId": "c1"}))
        .await;
    let asked = extension
        .until(|message| message["method"] == "_x/acme/checkpoint/restore")
        .await;
    assert_eq!(asked["params"], json!({"checkpointId": "c1"}));
    extension
        .answer(&asked["id"], json!({"restored": "c1"}))
        .await;
    let answered = app.until(|message| message["id"] == json!(call)).await;
    assert_eq!(answered["result"], json!({"restored": "c1"}));

    // What an extension may not do, and what others may not do in its place.
    let foreign = extension
        .call(
            ext::METHOD_SESSION_APPEND,
            json!({"sessionId": session, "update": {"sessionUpdate": "x.acmeother.thing"}}),
        )
        .await;
    assert_eq!(
        foreign["error"]["code"],
        json!(-32602),
        "only its own namespace"
    );
    let acp = extension
        .call(
            ext::METHOD_SESSION_APPEND,
            json!({"sessionId": session, "update": {"sessionUpdate": "agent_message_chunk"}}),
        )
        .await;
    assert_eq!(acp["error"]["code"], json!(-32602), "never an ACP kind");
    let mut plain = App::connect_as(&server, Mirror::default(), Scope::Interact);
    let refused = plain
        .call(
            ext::METHOD_EXTENSION_REGISTER,
            json!({"namespace": "other"}),
        )
        .await;
    assert_eq!(
        refused["error"]["code"],
        json!(-32003),
        "registering needs the extend scope"
    );
    let taken = app
        .call(ext::METHOD_EXTENSION_REGISTER, json!({"namespace": "acme"}))
        .await;
    assert_eq!(
        taken["error"]["code"],
        json!(-32602),
        "one connection per namespace"
    );
    let nobody = app.call("_x/nobody/anything", json!({})).await;
    assert_eq!(nobody["error"]["code"], json!(-32601));

    // When the extension goes away, a call that waits on it fails, and the daemon carries on.
    let call = app.request("_x/acme/slow", json!({})).await;
    extension
        .until(|message| message["method"] == "_x/acme/slow")
        .await;
    drop(extension);
    let failed = app.until(|message| message["id"] == json!(call)).await;
    assert!(
        failed["error"]["message"]
            .as_str()
            .unwrap()
            .contains("went away")
    );
    let gone = app.call("_x/acme/slow", json!({})).await;
    assert_eq!(gone["error"]["code"], json!(-32601));
    server.shutdown().await;
}

/// A fake agent whose session can be marked as open in another process, as Claude's registry
/// would report it.
struct Shared {
    fake: Fake,
    elsewhere: Arc<std::sync::Mutex<Option<String>>>,
}

impl Launcher for Shared {
    fn launch(&self) -> std::io::Result<Running> {
        self.fake.launch()
    }

    fn elsewhere(&self, session_id: &str) -> Option<archipel_agents::Elsewhere> {
        (self.elsewhere.lock().unwrap().as_deref() == Some(session_id)).then(|| {
            archipel_agents::Elsewhere {
                pid: 4242,
                status: Some("idle".into()),
                client: Some("cli".into()),
            }
        })
    }
}

async fn a_session_open_in_another_process_is_not_acted_on_but_can_be_forked() {
    let transcript = transcript("simple");
    let session = session_of(&transcript);
    let elsewhere = Arc::new(std::sync::Mutex::new(None));
    let spec = |elsewhere: &Arc<std::sync::Mutex<Option<String>>>| AgentSpec {
        id: "claude".into(),
        name: "Fake".into(),
        harness: None,
        launcher: Arc::new(Shared {
            fake: Fake {
                transcript: transcript.clone(),
                speed: 0.0,
            },
            elsewhere: elsewhere.clone(),
        }),
    };
    let server = Server::builder().agent(spec(&elsewhere)).start();
    let mut app = App::connect(&server).await;
    Driver::default().play(&mut app, &transcript.frames).await;

    // The user resumes the session in the harness's own terminal.
    *elsewhere.lock().unwrap() = Some(session.clone());
    let prompt = json!({"sessionId": session, "prompt": [{"type": "text", "text": "more"}]});
    let refused = app.call("session/prompt", prompt.clone()).await;
    assert_eq!(
        refused["error"]["code"],
        json!(ext::ERROR_OPEN_ELSEWHERE),
        "{refused}"
    );
    assert_eq!(refused["error"]["data"]["pid"], json!(4242));
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("fork")
    );
    let listed = app.call(ext::METHOD_SESSIONS_LIST, json!({})).await;
    assert_eq!(
        listed["result"]["sessions"][0]["openElsewhere"],
        json!(true)
    );
    // Reading it is still fine, and the reader is told who has it.
    let mut reader = App::observer(&server);
    let attached = reader
        .call(ext::METHOD_SESSION_ATTACH, json!({"sessionId": session}))
        .await;
    assert_eq!(attached["result"]["openElsewhere"]["pid"], json!(4242));
    let mut reader = App::observer(&server);
    reader.attach(&session).await;
    assert_eq!(reader.rendering(), vector("simple"));

    // The way on: a copy with the same history, which only the daemon has open.
    let forked = app
        .call("session/fork", json!({"sessionId": session}))
        .await;
    let copy = forked["result"]["sessionId"]
        .as_str()
        .expect("a new session")
        .to_owned();
    assert_ne!(copy, session);
    let mut on_copy = App::connect(&server).await;
    on_copy.attach(&copy).await;
    assert_eq!(
        on_copy.rendering(),
        vector("simple"),
        "the copy has the history"
    );
    let listed = app
        .call(ext::METHOD_SESSIONS_LIST, json!({"loggedOnly": true}))
        .await;
    let about = |id: &str| {
        listed["result"]["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|summary| summary["sessionId"] == json!(id))
            .cloned()
            .unwrap()
    };
    assert_eq!(about(&copy)["openElsewhere"], json!(false));
    assert_eq!(about(&copy)["live"], json!(true));
    // A prompt for the copy reaches the agent: the answer is the fake's own, which has
    // nothing recorded for it, and not a refusal of the daemon's.
    let prompt_copy = json!({"sessionId": copy, "prompt": [{"type": "text", "text": "more"}]});
    let reached = app.call("session/prompt", prompt_copy).await;
    assert!(refused_by_the_fake(&reached), "{reached}");

    // Once the other process is gone, the original can be used again.
    *elsewhere.lock().unwrap() = None;
    let reached = app.call("session/prompt", prompt.clone()).await;
    assert!(refused_by_the_fake(&reached), "{reached}");
    server.shutdown().await;

    // A daemon told to act anyway does not refuse.
    let elsewhere = Arc::new(std::sync::Mutex::new(Some(session.clone())));
    let server = Server::builder()
        .agent(spec(&elsewhere))
        .act_on_sessions_open_elsewhere(true)
        .start();
    let mut app = App::connect(&server).await;
    Driver::default().play(&mut app, &transcript.frames).await;
    let reached = app.call("session/prompt", prompt).await;
    assert!(refused_by_the_fake(&reached), "{reached}");
    server.shutdown().await;
}

common::on_both_runtimes!(
    an_error_passes_through_as_that_error_in_both_directions,
    every_recorded_session_passes_through_unchanged_and_replays_the_same,
    a_catch_up_without_raw_leaves_out_what_the_tools_were_given_and_returned,
    an_app_that_lost_its_connection_catches_up_from_where_it_was,
    an_unanswered_approval_waits_and_the_first_answer_wins,
    a_restarted_daemon_serves_sessions_from_its_log_and_wakes_them,
    content_the_daemon_does_not_know_passes_through,
    when_the_adapter_dies_its_sessions_are_closed_cleanly_and_the_next_request_restarts_it,
    an_observer_reads_everything_and_changes_nothing,
    sessions_only_the_harness_knows_are_listed_and_adopted_when_opened,
    every_app_is_told_when_a_session_appears_or_its_summary_changes,
    sessions_unused_for_longer_than_the_retention_time_are_removed,
    an_extension_adds_its_own_items_and_serves_its_own_methods,
    a_session_open_in_another_process_is_not_acted_on_but_can_be_forked,
);
