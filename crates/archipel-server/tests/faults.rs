//! The daemon when things around it fail: the adapter, the store, an app that stops reading.
//! Whatever fails, an app that asked something gets an answer, and the daemon carries on.

mod common;

use archipel_agents::{AgentSpec, Launcher, Running};
use archipel_core::{
    log::{LogEntry, Record},
    store::{MemoryStore, SessionRecord, Store, StoreError},
};
use archipel_schema::ext;
use archipel_server::{
    Addon, Server,
    addon::{AgentRequest, Cx, Info, Kind, Verdict},
};
use archipel_transport::Link;
use common::{agent, answer, ask, gone, next, response, started, update, within};
use serde_json::{Value, json};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use tokio::sync::mpsc;

/// A session `s1` on a started adapter.
async fn session(app: &mut Link, adapters: &mut mpsc::UnboundedReceiver<Link>) -> Link {
    ask(app, 1, "session/new", json!({"cwd": "/work"})).await;
    let mut adapter = started(adapters).await;
    let new = next(&mut adapter).await;
    answer(&adapter, &new, json!({"sessionId": "s1"})).await;
    response(app, 1).await;
    adapter
}

/// The step at which the adapter dies, and the request of the app that is waiting on it.
#[derive(Debug, Clone, Copy)]
enum Step {
    Initialize,
    New,
    Prompt,
    Resume,
    List,
    Delete,
    Options,
}

async fn an_adapter_that_dies_fails_what_waited_on_it_and_the_next_request_starts_another() {
    for step in [
        Step::Initialize,
        Step::New,
        Step::Prompt,
        Step::Resume,
        Step::List,
        Step::Delete,
        Step::Options,
    ] {
        let (launched, mut adapters) = mpsc::unbounded_channel();
        let server = Server::builder()
            .agent(agent("claude", None, launched))
            .start();
        let (mut app, theirs) = Link::pair();
        server.connect(theirs);

        // Bring the daemon to the step, with the app's request 50 waiting on the adapter.
        let prompt = json!({"sessionId": "s1", "prompt": []});
        let adapter = match step {
            Step::Initialize => {
                ask(&app, 50, "session/new", json!({"cwd": "/work"})).await;
                let mut adapter = common::launched(&mut adapters).await;
                assert_eq!(next(&mut adapter).await["method"], "initialize");
                adapter
            }
            Step::New => {
                ask(&app, 50, "session/new", json!({"cwd": "/work"})).await;
                let mut adapter = started(&mut adapters).await;
                assert_eq!(next(&mut adapter).await["method"], "session/new");
                adapter
            }
            Step::Resume => {
                // The session loses its process, so the next prompt has to wake it first.
                // The daemon must know of the loss by then, or it sends the prompt there.
                gone(session(&mut app, &mut adapters).await).await;
                ask(&app, 50, "session/prompt", prompt.clone()).await;
                let mut adapter = started(&mut adapters).await;
                assert_eq!(next(&mut adapter).await["method"], "session/resume");
                adapter
            }
            _ => {
                let mut adapter = session(&mut app, &mut adapters).await;
                let (method, params) = match step {
                    Step::Prompt => ("session/prompt", prompt.clone()),
                    Step::List => (ext::METHOD_SESSIONS_LIST, json!({})),
                    Step::Delete => ("session/delete", json!({"sessionId": "s1"})),
                    _ => ("session/options", json!({"cwd": "/work"})),
                };
                ask(&app, 50, method, params).await;
                let asked = next(&mut adapter).await;
                assert!(
                    asked["method"].is_string(),
                    "{step:?}: the adapter was asked"
                );
                adapter
            }
        };

        drop(adapter);
        let (answered, _) = response(&mut app, 50).await;
        match step {
            // The daemon's own sessions are still listed; the harness's are left out.
            Step::List => assert_eq!(
                answered["result"]["sessions"][0]["sessionId"], "s1",
                "{step:?}: {answered}"
            ),
            _ => assert!(
                answered["error"]["message"].is_string(),
                "{step:?}: {answered}"
            ),
        }

        // The daemon carries on: the next request starts a new adapter and gets through.
        let known = !matches!(step, Step::Initialize | Step::New);
        if known {
            ask(&app, 60, "session/prompt", prompt).await;
            let mut adapter = started(&mut adapters).await;
            let resume = next(&mut adapter).await;
            assert_eq!(resume["method"], "session/resume", "{step:?}");
            answer(&adapter, &resume, json!({})).await;
            let asked = next(&mut adapter).await;
            assert_eq!(asked["method"], "session/prompt", "{step:?}");
            answer(&adapter, &asked, json!({"messageId": "m1"})).await;
        } else {
            ask(&app, 60, "session/new", json!({"cwd": "/work"})).await;
            let mut adapter = started(&mut adapters).await;
            let asked = next(&mut adapter).await;
            answer(&adapter, &asked, json!({"sessionId": "s2"})).await;
        }
        let (answered, _) = response(&mut app, 60).await;
        assert!(answered["result"].is_object(), "{step:?}: {answered}");
        server.shutdown().await;
    }
}

/// A launcher that fails until told otherwise.
struct Flaky {
    broken: Arc<AtomicBool>,
    tried: Arc<AtomicUsize>,
    launched: mpsc::UnboundedSender<Link>,
}

impl Launcher for Flaky {
    fn launch(&self) -> std::io::Result<Running> {
        self.tried.fetch_add(1, Ordering::SeqCst);
        if self.broken.load(Ordering::SeqCst) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no such program",
            ));
        }
        let (ours, theirs) = Link::pair();
        self.launched.send(theirs).map_err(std::io::Error::other)?;
        Ok(Running {
            link: ours,
            guard: None,
        })
    }
}

async fn an_adapter_that_cannot_be_started_is_reported_and_tried_again_on_the_next_request() {
    let (launched, mut adapters) = mpsc::unbounded_channel();
    let broken = Arc::new(AtomicBool::new(true));
    let tried = Arc::new(AtomicUsize::new(0));
    let launcher = Flaky {
        broken: broken.clone(),
        tried: tried.clone(),
        launched,
    };
    let spec = AgentSpec {
        id: "claude".into(),
        name: "claude".into(),
        harness: None,
        launcher: Arc::new(launcher),
    };
    let server = Server::builder().agent(spec).start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);

    ask(&app, 1, "session/new", json!({"cwd": "/work"})).await;
    let (refused, _) = response(&mut app, 1).await;
    let why = refused["error"]["message"].as_str().unwrap();
    assert!(
        why.contains("no such program"),
        "the reason is given: {why}"
    );
    ask(&app, 2, ext::METHOD_AGENTS_LIST, json!({})).await;
    let (listed, _) = response(&mut app, 2).await;
    assert_eq!(
        listed["result"]["agents"][0]["readiness"], "not_installed",
        "a program that was not found is told apart from one that failed"
    );
    assert!(
        listed["result"]["agents"][0]["detail"]
            .as_str()
            .unwrap()
            .contains("no such program")
    );
    // Reading still works with no agent at all.
    ask(&app, 3, ext::METHOD_SESSIONS_LIST, json!({})).await;
    let (sessions, _) = response(&mut app, 3).await;
    assert_eq!(sessions["result"]["sessions"], json!([]));

    // The program is installed: the next request tries again and gets through.
    broken.store(false, Ordering::SeqCst);
    ask(&app, 4, "session/new", json!({"cwd": "/work"})).await;
    let mut adapter = started(&mut adapters).await;
    let asked = next(&mut adapter).await;
    answer(&adapter, &asked, json!({"sessionId": "s1"})).await;
    let (made, _) = response(&mut app, 4).await;
    assert_eq!(made["result"]["sessionId"], "s1");
    assert!(tried.load(Ordering::SeqCst) >= 2);
    ask(&app, 5, ext::METHOD_AGENTS_LIST, json!({})).await;
    let (listed, _) = response(&mut app, 5).await;
    assert_eq!(listed["result"]["agents"][0]["readiness"], "ready");
    server.shutdown().await;
}

async fn what_an_adapter_should_not_send_is_survived() {
    let (launched, mut adapters) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent("claude", None, launched))
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    let mut adapter = session(&mut app, &mut adapters).await;

    for odd in [
        json!("not an object"),
        json!({"jsonrpc": "2.0"}),
        // An answer to a question nobody asked.
        json!({"jsonrpc": "2.0", "id": 9999, "result": {}}),
        json!({"jsonrpc": "2.0", "id": "x", "error": {"code": 1, "message": "?"}}),
        // About a session that does not exist.
        json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "ghost",
            "update": {"sessionUpdate": "agent_message_chunk", "messageId": "m", "content": {"type": "text", "text": "boo"}}}}),
        // Without the fields an update has.
        json!({"jsonrpc": "2.0", "method": "session/update", "params": {}}),
        json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1"}}),
        json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1", "update": 7}}),
    ] {
        adapter.tx.send(odd).await.unwrap();
    }
    // A request about a session that does not exist is refused, so the adapter is not left waiting.
    let ghost = json!({"jsonrpc": "2.0", "id": 77, "method": "session/request_permission",
        "params": {"sessionId": "ghost", "title": "rm", "options": []}});
    adapter.tx.send(ghost).await.unwrap();
    let refused = next(&mut adapter).await;
    assert_eq!(refused["id"], 77);
    assert!(refused["error"].is_object(), "{refused}");

    // The session still works, and the app was sent nothing about the ghost.
    let chunk = json!({"sessionUpdate": "agent_message_chunk", "messageId": "m1", "content": {"type": "text", "text": "hello"}});
    update(&adapter, "s1", chunk).await;
    loop {
        let message = next(&mut app).await;
        assert_ne!(message["params"]["sessionId"], "ghost");
        if message["params"]["update"]["messageId"] == "m1" {
            break;
        }
    }
    server.shutdown().await;
}

async fn an_app_that_stops_reading_is_disconnected_and_catches_up_when_it_returns() {
    let (launched, mut adapters) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent("claude", None, launched))
        .start();
    let (mut slow, theirs) = Link::pair();
    server.connect(theirs);
    let adapter = session(&mut slow, &mut adapters).await;
    let (mut other, theirs) = Link::pair();
    server.connect(theirs);
    ask(
        &other,
        1,
        ext::METHOD_SESSION_ATTACH,
        json!({"sessionId": "s1"}),
    )
    .await;
    let (attached, _) = response(&mut other, 1).await;
    let before = attached["result"]["headSeq"].as_u64().unwrap();

    // More updates than an app's queue holds, while `slow` reads nothing.
    let total = archipel_transport::QUEUE as u64 + 500;
    let reader = tokio::spawn(async move {
        let mut last = 0;
        while last < before + total {
            let message = next(&mut other).await;
            if let Some(seq) = message
                .pointer("/params/_meta/archipel/seq")
                .and_then(Value::as_u64)
            {
                last = seq;
            }
        }
        other
    });
    for number in 0..total {
        let chunk = json!({"sessionUpdate": "agent_message_chunk", "messageId": format!("m{number}"), "content": {"type": "text", "text": "x"}});
        update(&adapter, "s1", chunk).await;
    }
    // The app that reads got all of it.
    reader.await.unwrap();

    // The slow one was cut off: its connection ends after what was queued for it.
    let mut last = 0;
    within("the app that reads nothing to be cut off", async {
        while let Some(message) = slow.rx.recv().await {
            if let Some(seq) = message
                .pointer("/params/_meta/archipel/seq")
                .and_then(Value::as_u64)
            {
                last = seq;
            }
        }
    })
    .await;
    assert!(last < before + total, "it did not get everything");

    // It comes back and asks for what it missed: exactly the rest, in order.
    let (mut back, theirs) = Link::pair();
    server.connect(theirs);
    ask(
        &back,
        1,
        ext::METHOD_SESSION_ATTACH,
        json!({"sessionId": "s1", "afterSeq": last}),
    )
    .await;
    let mut expected = last + 1;
    while expected <= before + total {
        let message = next(&mut back).await;
        if let Some(seq) = message
            .pointer("/params/_meta/archipel/seq")
            .and_then(Value::as_u64)
        {
            assert_eq!(seq, expected);
            expected += 1;
        }
    }
    server.shutdown().await;
}

/// A store that fails every write while `broken` is set, and the write of an answer to a
/// request while `deaf` is. What it holds can be given to a second daemon, as a file would be.
#[derive(Clone, Default)]
struct Unreliable {
    inner: Arc<Mutex<MemoryStore>>,
    broken: Arc<AtomicBool>,
    deaf: Arc<AtomicBool>,
}

impl Unreliable {
    fn check(&self) -> Result<(), StoreError> {
        if self.broken.load(Ordering::SeqCst) {
            return Err(StoreError("the disk is full".into()));
        }
        Ok(())
    }

    fn inner(&self) -> std::sync::MutexGuard<'_, MemoryStore> {
        self.inner.lock().unwrap()
    }
}

impl Store for Unreliable {
    fn put_session(&mut self, record: &SessionRecord) -> Result<(), StoreError> {
        self.check()?;
        self.inner().put_session(record)
    }
    fn sessions(&self) -> Result<Vec<SessionRecord>, StoreError> {
        self.inner().sessions()
    }
    fn session(&self, session_id: &str) -> Result<Option<SessionRecord>, StoreError> {
        self.inner().session(session_id)
    }
    fn delete_session(&mut self, session_id: &str) -> Result<(), StoreError> {
        self.check()?;
        self.inner().delete_session(session_id)
    }
    fn append(
        &mut self,
        root: &str,
        session_id: &str,
        record: &Record,
        at: u64,
    ) -> Result<u64, StoreError> {
        self.check()?;
        if self.deaf.load(Ordering::SeqCst) && matches!(record, Record::Resolved { .. }) {
            return Err(StoreError("the disk is full".into()));
        }
        self.inner().append(root, session_id, record, at)
    }
    fn after(&self, root: &str, seq: u64) -> Result<Vec<LogEntry>, StoreError> {
        self.inner().after(root, seq)
    }
}

async fn a_store_that_fails_is_reported_to_the_apps_and_the_daemon_carries_on() {
    let (launched, mut adapters) = mpsc::unbounded_channel();
    let store = Unreliable::default();
    let broken = store.broken.clone();
    let server = Server::builder()
        .agent(agent("claude", None, launched))
        .store(store)
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    let mut adapter = session(&mut app, &mut adapters).await;
    let chunk = |id: &str| json!({"sessionUpdate": "agent_message_chunk", "messageId": id, "content": {"type": "text", "text": id}});

    update(&adapter, "s1", chunk("before")).await;
    let seen = loop {
        let message = next(&mut app).await;
        if message["params"]["update"]["messageId"] == "before" {
            break message["params"]["_meta"]["archipel"]["seq"]
                .as_u64()
                .unwrap();
        }
    };

    // While the store fails, the attached app is told once, however many updates are lost,
    // and what could not be stored is not shown: no app ever holds more than the log.
    broken.store(true, Ordering::SeqCst);
    update(&adapter, "s1", chunk("lost")).await;
    update(&adapter, "s1", chunk("lost too")).await;
    let told = next(&mut app).await;
    assert_eq!(told["method"], ext::NOTIFICATION_SESSION_ERROR);
    assert_eq!(told["params"]["sessionId"], "s1");
    assert_eq!(told["params"]["code"], ext::ERROR_STORAGE);
    assert!(
        told["params"]["message"]
            .as_str()
            .unwrap()
            .contains("the disk is full")
    );

    // A request the agent makes of the user cannot be logged either, so no app would see
    // it. The agent is told why, and not that its session is unknown.
    let approval = json!({"jsonrpc": "2.0", "id": 88, "method": "session/request_permission",
        "params": {"sessionId": "s1", "title": "rm", "options": []}});
    adapter.tx.send(approval).await.unwrap();
    let refused = next(&mut adapter).await;
    assert_eq!(refused["id"], 88);
    assert_eq!(refused["error"]["code"], ext::ERROR_STORAGE, "{refused}");

    // A message of the user's is refused with the same code and never reaches the agent:
    // the turn it would start could not be kept.
    let prompt = json!({"sessionId": "s1", "prompt": []});
    ask(&app, 2, "session/prompt", prompt.clone()).await;
    let (refused, before) = response(&mut app, 2).await;
    assert_eq!(refused["error"]["code"], ext::ERROR_STORAGE);
    assert!(
        before.is_empty(),
        "one notice, and no lost update: {before:?}"
    );
    // Other requests are still passed on and answered.
    ask(
        &app,
        3,
        "session/set_title",
        json!({"sessionId": "s1", "title": "t"}),
    )
    .await;
    let asked = next(&mut adapter).await;
    assert_eq!(asked["method"], "session/set_title");
    answer(&adapter, &asked, json!({})).await;
    response(&mut app, 3).await;

    // The store works again: prompts pass, and numbering continues with no gap.
    broken.store(false, Ordering::SeqCst);
    ask(&app, 4, "session/prompt", prompt).await;
    let asked = next(&mut adapter).await;
    assert_eq!(asked["method"], "session/prompt");
    answer(&adapter, &asked, json!({"messageId": "m"})).await;
    let (answered, _) = response(&mut app, 4).await;
    assert_eq!(answered["result"]["messageId"], "m");
    update(&adapter, "s1", chunk("after")).await;
    let after = loop {
        let message = next(&mut app).await;
        if message["params"]["update"]["messageId"] == "after" {
            break message["params"]["_meta"]["archipel"]["seq"]
                .as_u64()
                .unwrap();
        }
    };
    assert!(after > seen);
    server.shutdown().await;
}

/// A launcher whose adapter has room for only `ROOM` messages from the daemon.
struct Narrow(mpsc::UnboundedSender<Link>);

const ROOM: usize = 2;

impl Launcher for Narrow {
    fn launch(&self) -> std::io::Result<Running> {
        let (to_adapter, from_daemon) = mpsc::channel(ROOM);
        let (to_daemon, from_adapter) = mpsc::channel(archipel_transport::QUEUE);
        let theirs = Link {
            tx: to_daemon,
            rx: from_daemon,
        };
        self.0.send(theirs).map_err(std::io::Error::other)?;
        Ok(Running {
            link: Link {
                tx: to_adapter,
                rx: from_adapter,
            },
            guard: None,
        })
    }
}

/// A session `s1` whose adapter has asked for an approval and then stopped reading, with
/// its queue full of the app's requests 10 and 11. Returns the approval's id for the app.
async fn stuck_on_an_approval(
    server: &archipel_server::Handle,
    adapters: &mut mpsc::UnboundedReceiver<Link>,
) -> (Link, Link, Value) {
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    ask(&app, 0, "initialize", json!({"info": {"name": "phone"}})).await;
    let adapter = session(&mut app, adapters).await;
    let approval = json!({"jsonrpc": "2.0", "id": 7, "method": "session/request_permission",
        "params": {"sessionId": "s1", "title": "rm", "options": []}});
    adapter.tx.send(approval).await.unwrap();
    let asked = loop {
        let message = next(&mut app).await;
        if message["method"] == "session/request_permission" {
            break message["id"].clone();
        }
    };
    for id in [10, 11] {
        let title = json!({"sessionId": "s1", "title": "t"});
        ask(&app, id, "session/set_title", title).await;
    }
    (app, adapter, asked)
}

/// Reads until the app has been told how the approval ended and that both of its requests
/// failed. Returns the approval's resolution.
async fn given_up(app: &mut Link) -> Value {
    let (mut resolved, mut refused) = (None, 0);
    while resolved.is_none() || refused < 2 {
        let message = next(app).await;
        if message["method"] == ext::NOTIFICATION_REQUEST_RESOLVED {
            resolved = Some(message);
        } else if message["id"] == 10 || message["id"] == 11 {
            let why = message["error"]["message"].as_str().unwrap_or_default();
            assert!(why.contains("stopped responding"), "{message}");
            refused += 1;
        }
    }
    resolved.unwrap()
}

async fn an_answer_the_adapter_cannot_take_is_not_recorded_as_given() {
    let (launched, mut adapters) = mpsc::unbounded_channel();
    let spec = AgentSpec {
        id: "claude".into(),
        name: "claude".into(),
        harness: None,
        launcher: Arc::new(Narrow(launched)),
    };
    let server = Server::builder().agent(spec).start();
    let (mut app, mut adapter, asked) = stuck_on_an_approval(&server, &mut adapters).await;

    // The app allows it, but the adapter has no room for the answer. The log must not say
    // the user allowed something the agent never heard of: the daemon gives up on the
    // adapter, as it does when a request does not fit, and the approval ends as cancelled.
    let allow = json!({"outcome": {"outcome": "selected", "optionId": "allow"}});
    let message = json!({"jsonrpc": "2.0", "id": asked, "result": allow});
    app.tx.send(message).await.unwrap();
    let resolved = given_up(&mut app).await;
    assert_eq!(
        resolved["params"]["outcome"],
        json!({"outcome": {"outcome": "cancelled"}}),
        "{resolved}"
    );
    assert_eq!(resolved["params"]["resolvedBy"], "daemon");
    // The adapter was sent the two requests and nothing else.
    for _ in 0..ROOM {
        assert_eq!(next(&mut adapter).await["method"], "session/set_title");
    }
    assert!(common::closed(&mut adapter).await, "and was then let go of");

    // A replay says the same.
    let (mut other, theirs) = Link::pair();
    server.connect(theirs);
    let attach = json!({"sessionId": "s1"});
    ask(&other, 1, ext::METHOD_SESSION_ATTACH, attach).await;
    let replayed = loop {
        let message = next(&mut other).await;
        if message["method"] == ext::NOTIFICATION_REQUEST_RESOLVED {
            break message;
        }
    };
    assert_eq!(
        replayed["params"]["outcome"],
        json!({"outcome": {"outcome": "cancelled"}})
    );
    server.shutdown().await;
}

async fn a_cancel_the_adapter_cannot_take_ends_the_turn_instead_of_being_lost() {
    let (launched, mut adapters) = mpsc::unbounded_channel();
    let spec = AgentSpec {
        id: "claude".into(),
        name: "claude".into(),
        harness: None,
        launcher: Arc::new(Narrow(launched)),
    };
    let server = Server::builder().agent(spec).start();
    let (mut app, _adapter, _) = stuck_on_an_approval(&server, &mut adapters).await;

    let cancel =
        json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": "s1"}});
    app.tx.send(cancel).await.unwrap();
    let resolved = given_up(&mut app).await;
    assert_eq!(resolved["params"]["resolvedBy"], "daemon");
    server.shutdown().await;
}

async fn a_session_whose_copy_cannot_be_removed_is_not_reported_as_deleted() {
    let (launched, mut adapters) = mpsc::unbounded_channel();
    let store = Unreliable::default();
    let broken = store.broken.clone();
    let server = Server::builder()
        .agent(agent("claude", None, launched))
        .store(store)
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    let mut adapter = session(&mut app, &mut adapters).await;
    let logged = json!({"loggedOnly": true});

    // The harness deletes the session, and the daemon then cannot remove its own copy.
    broken.store(true, Ordering::SeqCst);
    ask(&app, 2, "session/delete", json!({"sessionId": "s1"})).await;
    let asked = next(&mut adapter).await;
    assert_eq!(asked["method"], "session/delete");
    answer(&adapter, &asked, json!({})).await;
    let (failed, before) = response(&mut app, 2).await;
    assert_eq!(failed["error"]["code"], ext::ERROR_STORAGE, "{failed}");
    assert!(
        before
            .iter()
            .all(|message| message["method"] != ext::NOTIFICATION_SESSIONS_REMOVED),
        "no app is told it is gone: {before:?}"
    );
    // The session is still listed, which is what the app was told.
    ask(&app, 3, ext::METHOD_SESSIONS_LIST, logged.clone()).await;
    let (listed, _) = response(&mut app, 3).await;
    assert_eq!(listed["result"]["sessions"][0]["sessionId"], "s1");

    // Deleting it again removes the copy. The harness, which no longer has the session and
    // would refuse, is not asked.
    broken.store(false, Ordering::SeqCst);
    ask(&app, 4, "session/delete", json!({"sessionId": "s1"})).await;
    let (deleted, before) = response(&mut app, 4).await;
    assert_eq!(deleted["result"], json!({}), "{deleted}");
    assert!(
        before
            .iter()
            .any(|message| message["method"] == ext::NOTIFICATION_SESSIONS_REMOVED)
    );
    assert!(adapter.rx.try_recv().is_err(), "the harness was not asked");
    ask(&app, 5, ext::METHOD_SESSIONS_LIST, logged).await;
    let (listed, _) = response(&mut app, 5).await;
    assert_eq!(listed["result"]["sessions"], json!([]));
    server.shutdown().await;
}

const ALLOW: &str = "allow";

fn allow() -> Value {
    json!({"outcome": {"outcome": "selected", "optionId": ALLOW}})
}

/// The adapter asks to run a command in `s1`, as its request 7. Returns the id the app
/// answers it by.
async fn asked_to_allow(app: &mut Link, adapter: &Link) -> Value {
    let approval = json!({"jsonrpc": "2.0", "id": 7, "method": "session/request_permission",
        "params": {"sessionId": "s1",
            "subject": {"type": "tool_call", "toolCall": {"toolCallId": "t1", "title": "rm -rf build"}},
            "options": [{"optionId": ALLOW, "name": "Allow", "kind": "allow_once"}]}});
    adapter.tx.send(approval).await.unwrap();
    loop {
        let message = next(app).await;
        if message["method"] == "session/request_permission" {
            return message["id"].clone();
        }
    }
}

/// What the adapter is sent next must be the app's next request: it was sent nothing before.
async fn nothing_more_for_the_adapter(app: &mut Link, adapter: &mut Link, id: u64) {
    let title = json!({"sessionId": "s1", "title": "t"});
    ask(app, id, "session/set_title", title).await;
    let asked = next(adapter).await;
    assert_eq!(asked["method"], "session/set_title", "{asked}");
    answer(adapter, &asked, json!({})).await;
    response(app, id).await;
}

/// Opens `s1` on a new connection. Returns that connection and what it was replayed that is
/// about the request `asked`.
async fn replayed(server: &archipel_server::Handle, asked: &Value) -> (Link, Vec<Value>) {
    let (mut other, theirs) = Link::pair();
    server.connect(theirs);
    let attach = json!({"sessionId": "s1"});
    ask(&other, 1, ext::METHOD_SESSION_ATTACH, attach).await;
    let mut about = Vec::new();
    loop {
        let message = next(&mut other).await;
        if message["params"]["update"]["sessionUpdate"] == "replay_complete" {
            return (other, about);
        }
        if message["id"] == *asked || message["params"]["requestId"] == *asked {
            about.push(message);
        }
    }
}

async fn an_answer_the_log_cannot_take_is_not_handed_over_and_the_request_stays_open() {
    let (launched, mut adapters) = mpsc::unbounded_channel();
    let store = Unreliable::default();
    let broken = store.broken.clone();
    let server = Server::builder()
        .agent(agent("claude", None, launched))
        .store(store)
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    ask(&app, 0, "initialize", json!({"info": {"name": "phone"}})).await;
    let mut adapter = session(&mut app, &mut adapters).await;
    let asked = asked_to_allow(&mut app, &adapter).await;

    // The log stops taking writes, and the user allows the command. What the adapter is
    // told and what the log says must not differ, so the adapter is told nothing, and the
    // app is told that its answer was not taken.
    broken.store(true, Ordering::SeqCst);
    answer(&app, &json!({"id": asked}), allow()).await;
    let told = loop {
        let message = next(&mut app).await;
        assert_ne!(message["method"], ext::NOTIFICATION_REQUEST_RESOLVED);
        let about = message["params"]["message"].as_str().unwrap_or_default();
        if message["method"] == ext::NOTIFICATION_SESSION_ERROR && about.contains("still open") {
            break message;
        }
    };
    assert_eq!(told["params"]["code"], ext::ERROR_STORAGE);
    assert_eq!(told["params"]["sessionId"], "s1");
    nothing_more_for_the_adapter(&mut app, &mut adapter, 2).await;

    // An app that opens the session now is asked too. It is not told of a cancellation:
    // nothing was cancelled.
    let (mut other, about) = replayed(&server, &asked).await;
    assert_eq!(about.len(), 1, "{about:?}");
    assert_eq!(about[0]["method"], "session/request_permission");

    // A second answer while the log still fails is refused the same way, and told again.
    answer(&app, &json!({"id": asked}), allow()).await;
    loop {
        let message = next(&mut app).await;
        assert_ne!(message["method"], ext::NOTIFICATION_REQUEST_RESOLVED);
        if message["method"] == ext::NOTIFICATION_SESSION_ERROR {
            break;
        }
    }
    nothing_more_for_the_adapter(&mut app, &mut adapter, 3).await;

    // The log works again and the user answers again. The adapter gets the answer, once,
    // and every app is told who gave it.
    broken.store(false, Ordering::SeqCst);
    answer(&app, &json!({"id": asked}), allow()).await;
    let handed = next(&mut adapter).await;
    assert_eq!(handed["id"], 7, "{handed}");
    assert_eq!(handed["result"], allow());
    for link in [&mut app, &mut other] {
        let resolved = loop {
            let message = next(link).await;
            if message["method"] == ext::NOTIFICATION_REQUEST_RESOLVED {
                break message;
            }
        };
        assert_eq!(resolved["params"]["requestId"], asked);
        assert_eq!(resolved["params"]["outcome"], allow());
        assert_eq!(resolved["params"]["resolvedBy"], "phone");
    }
    nothing_more_for_the_adapter(&mut app, &mut adapter, 4).await;

    // A replay says what the adapter was told.
    let (_, about) = replayed(&server, &asked).await;
    assert_eq!(about.len(), 1, "{about:?}");
    assert_eq!(about[0]["method"], ext::NOTIFICATION_REQUEST_RESOLVED);
    assert_eq!(about[0]["params"]["outcome"], allow());
    server.shutdown().await;
}

/// Allows every command in the user's place.
struct Allows;

impl Addon for Allows {
    fn info(&self) -> Info {
        Info {
            id: "test.allows",
            kind: Kind::Feature,
            summary: "",
            because: "",
            until: "",
            scenario: None,
        }
    }

    fn agent_request(&mut self, _cx: &mut Cx<'_>, _request: &mut AgentRequest<'_>) -> Verdict {
        Verdict::Answer(allow())
    }
}

async fn an_addons_answer_the_log_cannot_take_is_not_handed_over_either() {
    let (launched, mut adapters) = mpsc::unbounded_channel();
    let store = Unreliable::default();
    // The request is logged, and the answer to it is not.
    store.deaf.store(true, Ordering::SeqCst);
    let server = Server::builder()
        .agent(agent("claude", None, launched))
        .store(store)
        .addon(Allows)
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    let mut adapter = session(&mut app, &mut adapters).await;
    let asked = asked_to_allow(&mut app, &adapter).await;

    // There is nobody to ask again, so the adapter is told why it has no answer. It is not
    // told that the command is allowed: a replay could not say so.
    let refused = next(&mut adapter).await;
    assert_eq!(refused["id"], 7, "{refused}");
    assert_eq!(refused["error"]["code"], ext::ERROR_STORAGE, "{refused}");
    nothing_more_for_the_adapter(&mut app, &mut adapter, 2).await;
    let (_, about) = replayed(&server, &asked).await;
    assert_eq!(about.len(), 1, "{about:?}");
    assert_eq!(about[0]["method"], ext::NOTIFICATION_REQUEST_RESOLVED);
    assert_eq!(
        about[0]["params"]["outcome"],
        json!({"outcome": {"outcome": "cancelled"}})
    );
    server.shutdown().await;
}

async fn an_answer_a_stopped_daemon_had_logged_is_replayed_with_the_turn_it_interrupted() {
    let (launched, mut adapters) = mpsc::unbounded_channel();
    let store = Unreliable::default();
    let server = Server::builder()
        .agent(agent("claude", None, launched))
        .store(store.clone())
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    ask(&app, 0, "initialize", json!({"info": {"name": "phone"}})).await;
    let adapter = session(&mut app, &mut adapters).await;
    let running = json!({"sessionUpdate": "state_update", "state": "running"});
    update(&adapter, "s1", running).await;
    let call = json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "title": "rm -rf build", "status": "pending"});
    update(&adapter, "s1", call).await;
    let asked = asked_to_allow(&mut app, &adapter).await;

    // The user allows the command, and the daemon stops once the answer is in the log. The
    // adapter here never reads it: whether a real one did is not known to anybody.
    answer(&app, &json!({"id": asked}), allow()).await;
    loop {
        let message = next(&mut app).await;
        if message["method"] == ext::NOTIFICATION_REQUEST_RESOLVED {
            break;
        }
    }
    server.shutdown().await;
    drop(adapter);

    // The next daemon says what was decided, and that the turn ended there: the command is
    // shown as allowed and not finished, never as refused.
    let (launched, _adapters) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent("claude", None, launched))
        .store(store)
        .start();
    let (mut other, theirs) = Link::pair();
    server.connect(theirs);
    let attach = json!({"sessionId": "s1"});
    ask(&other, 1, ext::METHOD_SESSION_ATTACH, attach).await;
    let mut replay = Vec::new();
    loop {
        let message = next(&mut other).await;
        if message["params"]["update"]["sessionUpdate"] == "replay_complete" {
            break;
        }
        replay.push(message);
    }
    let place = |wanted: &dyn Fn(&Value) -> bool| replay.iter().position(wanted);
    let resolved = place(&|message| message["params"]["requestId"] == asked)
        .unwrap_or_else(|| panic!("the answer is replayed: {replay:?}"));
    assert_eq!(replay[resolved]["params"]["outcome"], allow());
    assert_eq!(replay[resolved]["params"]["resolvedBy"], "phone");
    let ended = place(&|message| message["params"]["update"]["stopReason"] == "cancelled")
        .unwrap_or_else(|| panic!("the turn is closed: {replay:?}"));
    assert!(resolved < ended, "{replay:?}");
    let call = place(&|message| {
        let update = &message["params"]["update"];
        update["toolCallId"] == "t1" && update["status"] == "cancelled"
    });
    assert!(call.is_some(), "the command did not finish: {replay:?}");
    server.shutdown().await;
}

common::on_both_runtimes!(
    an_adapter_that_dies_fails_what_waited_on_it_and_the_next_request_starts_another,
    an_adapter_that_cannot_be_started_is_reported_and_tried_again_on_the_next_request,
    what_an_adapter_should_not_send_is_survived,
    an_app_that_stops_reading_is_disconnected_and_catches_up_when_it_returns,
    a_store_that_fails_is_reported_to_the_apps_and_the_daemon_carries_on,
    an_answer_the_adapter_cannot_take_is_not_recorded_as_given,
    a_cancel_the_adapter_cannot_take_ends_the_turn_instead_of_being_lost,
    a_session_whose_copy_cannot_be_removed_is_not_reported_as_deleted,
    an_answer_the_log_cannot_take_is_not_handed_over_and_the_request_stays_open,
    an_addons_answer_the_log_cannot_take_is_not_handed_over_either,
    an_answer_a_stopped_daemon_had_logged_is_replayed_with_the_turn_it_interrupted,
);
