//! Catching up: a replay of any length reaches an app that reads, in order and with what
//! happens meanwhile after it, and a log that cannot be read is said to be so.

mod common;

use archipel_core::{
    log::{LogEntry, Record},
    store::{MemoryStore, SessionRecord, Store, StoreError},
};
use archipel_schema::ext;
use archipel_server::{
    Addon, Server,
    addon::{Cx, Info, Keep, Kind, ToApp},
};
use archipel_transport::{Link, QUEUE};
use common::{agent, answer, ask, next, response, started, update};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::mpsc;

/// Well above what an app's queue holds.
const LONG: u64 = 3 * QUEUE as u64 + 17;

fn chunk(number: u64) -> Value {
    // Each has an id of its own, so a replay cannot merge them.
    json!({"sessionUpdate": "agent_message_chunk", "messageId": format!("m{number}"),
        "content": {"type": "text", "text": "x"}})
}

/// A store that holds the session `s1` of the agent `claude` with `entries` updates.
fn logged(entries: u64) -> MemoryStore {
    let mut store = MemoryStore::default();
    let record = SessionRecord {
        session_id: "s1".into(),
        agent_id: "claude".into(),
        cwd: "/work".into(),
        title: None,
        state: Some("idle".into()),
        setup: json!({}),
        head_seq: 0,
        created_at: 1,
        updated_at: 1,
    };
    store.put_session(&record).unwrap();
    for number in 1..=entries {
        let update = chunk(number);
        store
            .append("s1", "s1", &Record::Update { update }, 1)
            .unwrap();
    }
    store
}

fn seq(message: &Value) -> Option<u64> {
    message
        .pointer("/params/_meta/archipel/seq")
        .and_then(Value::as_u64)
}

/// Reads updates `from..=to` and checks that they come in order with nothing between.
async fn in_order(app: &mut Link, from: u64, to: u64) {
    for expected in from..=to {
        let message = next(app).await;
        assert_eq!(message["method"], "session/update", "{message}");
        assert_eq!(seq(&message), Some(expected), "{message}");
    }
}

/// Makes the session live, so that the adapter can say more in it.
async fn woken(app: &mut Link, adapters: &mut mpsc::UnboundedReceiver<Link>) -> Link {
    ask(app, 90, "session/set_title", json!({"sessionId": "s1"})).await;
    let mut adapter = started(adapters).await;
    let resume = next(&mut adapter).await;
    assert_eq!(resume["method"], "session/resume");
    answer(&adapter, &resume, json!({})).await;
    let asked = next(&mut adapter).await;
    answer(&adapter, &asked, json!({})).await;
    response(app, 90).await;
    adapter
}

async fn a_long_replay_arrives_whole() {
    let (launched, mut adapters) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent("claude", None, launched))
        .store(logged(LONG))
        .start();

    // The whole session, for an app that attaches with no position.
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    let attach = json!({"sessionId": "s1"});
    ask(&app, 1, ext::METHOD_SESSION_ATTACH, attach).await;
    let (attached, before) = response(&mut app, 1).await;
    assert!(before.is_empty());
    assert_eq!(attached["result"]["catchUp"], "replay");
    assert_eq!(attached["result"]["headSeq"], LONG);
    in_order(&mut app, 1, LONG).await;
    let end = next(&mut app).await;
    assert_eq!(end["params"]["update"]["sessionUpdate"], "replay_complete");
    assert_eq!(seq(&end), Some(LONG));

    // What the session says afterwards arrives after the replay, by the usual way.
    let adapter = woken(&mut app, &mut adapters).await;
    update(&adapter, "s1", chunk(LONG + 1)).await;
    in_order(&mut app, LONG + 1, LONG + 1).await;

    // The rest, for an app that has the beginning.
    let (mut back, theirs) = Link::pair();
    server.connect(theirs);
    let attach = json!({"sessionId": "s1", "afterSeq": 5});
    ask(&back, 1, ext::METHOD_SESSION_ATTACH, attach).await;
    let (attached, _) = response(&mut back, 1).await;
    assert_eq!(attached["result"]["catchUp"], "delta");
    in_order(&mut back, 6, LONG + 1).await;

    // ACP's own way to ask for the history: the replay, then the response.
    let (mut plain, theirs) = Link::pair();
    server.connect(theirs);
    let resume = json!({"sessionId": "s1", "cwd": "/work", "replayFrom": {"type": "start"}});
    ask(&plain, 1, "session/resume", resume).await;
    in_order(&mut plain, 1, LONG + 1).await;
    let end = next(&mut plain).await;
    assert_eq!(end["params"]["update"]["sessionUpdate"], "replay_complete");
    let resumed = next(&mut plain).await;
    assert_eq!(resumed["id"], 1);
    assert!(resumed["result"].is_object(), "{resumed}");

    // All three are attached and none was dropped: a live update reaches each.
    update(&adapter, "s1", chunk(LONG + 2)).await;
    for app in [&mut app, &mut back, &mut plain] {
        in_order(app, LONG + 2, LONG + 2).await;
    }
    server.shutdown().await;
}

#[tokio::test]
async fn a_replay_longer_than_an_apps_queue_arrives_whole() {
    a_long_replay_arrives_whole().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replay_longer_than_an_apps_queue_arrives_whole_on_several_threads() {
    a_long_replay_arrives_whole().await;
}

async fn an_app_that_reads_nothing_is_dropped() {
    let (launched, mut adapters) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent("claude", None, launched))
        .store(logged(LONG))
        .start();
    let (mut reader, theirs) = Link::pair();
    server.connect(theirs);
    let adapter = woken(&mut reader, &mut adapters).await;
    let rest = json!({"sessionId": "s1", "afterSeq": LONG});
    ask(&reader, 2, ext::METHOD_SESSION_ATTACH, rest).await;
    response(&mut reader, 2).await;

    let (mut stuck, theirs) = Link::pair();
    server.connect(theirs);
    let attach = json!({"sessionId": "s1"});
    ask(&stuck, 1, ext::METHOD_SESSION_ATTACH, attach).await;
    // The replay waits for it. Meanwhile the session says more than a queue holds, which
    // the daemon has handled once the app that reads has all of it.
    let more = QUEUE as u64 + 5;
    let reading = tokio::spawn(async move {
        in_order(&mut reader, LONG + 1, LONG + more).await;
        reader
    });
    for number in 1..=more {
        update(&adapter, "s1", chunk(LONG + number)).await;
    }
    let _reader = reading.await.unwrap();

    // The connection ends after what was already queued, well short of the whole replay.
    let mut got = 0;
    let ended = tokio::time::timeout(Duration::from_secs(10), async {
        while stuck.rx.recv().await.is_some() {
            got += 1;
        }
    });
    ended.await.expect("the app was let go of");
    assert!(got <= QUEUE + 1, "{got} messages");
    server.shutdown().await;
}

#[tokio::test]
async fn an_app_that_reads_nothing_of_its_replay_is_dropped() {
    an_app_that_reads_nothing_is_dropped().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_app_that_reads_nothing_of_its_replay_is_dropped_on_several_threads() {
    an_app_that_reads_nothing_is_dropped().await;
}

/// A store whose log cannot be read while `broken` is set.
struct Unreadable {
    inner: MemoryStore,
    broken: Arc<AtomicBool>,
}

impl Store for Unreadable {
    fn put_session(&mut self, record: &SessionRecord) -> Result<(), StoreError> {
        self.inner.put_session(record)
    }
    fn sessions(&self) -> Result<Vec<SessionRecord>, StoreError> {
        self.inner.sessions()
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
        if self.broken.load(Ordering::SeqCst) {
            return Err(StoreError("a record cannot be read".into()));
        }
        self.inner.after(root, seq)
    }
}

#[tokio::test]
async fn a_log_that_cannot_be_read_is_an_error_and_not_an_empty_replay() {
    let (launched, _adapters) = mpsc::unbounded_channel();
    let broken = Arc::new(AtomicBool::new(true));
    let store = Unreadable {
        inner: logged(2),
        broken: broken.clone(),
    };
    let server = Server::builder()
        .agent(agent("claude", None, launched))
        .store(store)
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);

    // The session is not in memory yet, so this is the first read of its log. Neither that
    // nor a later read may pass for "nothing there".
    let whole = json!({"sessionId": "s1"});
    let rest = json!({"sessionId": "s1", "afterSeq": 1});
    let resume = json!({"sessionId": "s1", "cwd": "/work", "replayFrom": {"type": "start"}});
    for round in 0..2 {
        for (id, method, params) in [
            (1, ext::METHOD_SESSION_ATTACH, &whole),
            (2, ext::METHOD_SESSION_ATTACH, &rest),
            (3, "session/resume", &resume),
        ] {
            ask(&app, id, method, params.clone()).await;
            let (refused, before) = response(&mut app, id).await;
            assert_eq!(
                refused["error"]["code"],
                ext::ERROR_STORAGE,
                "{method}: {refused}"
            );
            assert!(before.is_empty(), "nothing is sent: {before:?}");
        }
        if round == 0 {
            // Have the session loaded for the second round: readable for one attach.
            broken.store(false, Ordering::SeqCst);
            let (mut other, theirs) = Link::pair();
            server.connect(theirs);
            ask(&other, 1, ext::METHOD_SESSION_ATTACH, whole.clone()).await;
            response(&mut other, 1).await;
            broken.store(true, Ordering::SeqCst);
        }
    }

    // Once the log can be read, the app gets all of it: its position did not move.
    broken.store(false, Ordering::SeqCst);
    ask(&app, 4, ext::METHOD_SESSION_ATTACH, whole).await;
    let (attached, _) = response(&mut app, 4).await;
    assert_eq!(attached["result"]["headSeq"], 2);
    in_order(&mut app, 1, 2).await;
    server.shutdown().await;
}

/// Adds a note to the session when an app is sent the first entry of a replay.
struct NoteAfterReplay;

impl Addon for NoteAfterReplay {
    fn info(&self) -> Info {
        Info {
            id: "test.note-after-replay",
            kind: Kind::Feature,
            summary: "",
            because: "",
            until: "",
            scenario: None,
        }
    }

    fn to_app(&mut self, cx: &mut Cx<'_>, message: &mut ToApp<'_>) -> Keep {
        if message.params["update"]["sessionUpdate"] == "agent_message_chunk"
            && message.params["update"]["messageId"] == "m1"
        {
            cx.append("s1", json!({"sessionUpdate": "x.test.note"}));
        }
        Keep::Yes
    }
}

#[tokio::test]
async fn what_an_addon_adds_during_a_replay_reaches_the_app_that_attaches() {
    let (launched, _adapters) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent("claude", None, launched))
        .store(logged(3))
        .addon(NoteAfterReplay)
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    let attach = json!({"sessionId": "s1"});
    ask(&app, 1, ext::METHOD_SESSION_ATTACH, attach).await;
    let (attached, _) = response(&mut app, 1).await;
    assert_eq!(attached["result"]["headSeq"], 3);
    // The replay as it was when the app asked, then the note that was added while the
    // first entry was on its way: after the replay, at its place in the log.
    in_order(&mut app, 1, 3).await;
    let end = next(&mut app).await;
    assert_eq!(end["params"]["update"]["sessionUpdate"], "replay_complete");
    assert_eq!(seq(&end), Some(3));
    let note = next(&mut app).await;
    assert_eq!(note["params"]["update"]["sessionUpdate"], "x.test.note");
    assert_eq!(seq(&note), Some(4));
    server.shutdown().await;
}
