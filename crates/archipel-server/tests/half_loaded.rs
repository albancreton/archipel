//! A session whose history is loaded from its harness is the daemon's only once all of it is
//! stored. Until then, and whenever a part that was stored cannot be removed again, no app is
//! given the part for the whole.
//!
//! The store is SQLite, as in `archipeld`, behind switches that make single operations fail.

mod common;

use archipel_core::{
    log::{LogEntry, Record},
    store::{Mark, SessionRecord, Store, StoreError, SummaryChange},
};
use archipel_schema::ext;
use archipel_server::{Handle, Server, SqliteStore};
use archipel_transport::Link;
use common::{agent, answer, ask, next, response, started, update};
use serde_json::{Value, json};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::mpsc;

/// A store several daemons use one after the other, as they would a file, and whose
/// operations the test can make fail.
#[derive(Clone)]
struct Switched {
    inner: Arc<Mutex<SqliteStore>>,
    /// An entry that holds this text is not stored. The ones before and after it are.
    lost: Arc<Mutex<Option<&'static str>>>,
    /// `delete_session` fails.
    no_delete: Arc<AtomicBool>,
    /// `marked` fails.
    no_marks: Arc<AtomicBool>,
}

impl Switched {
    fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(SqliteStore::in_memory().unwrap())),
            lost: Arc::default(),
            no_delete: Arc::default(),
            no_marks: Arc::default(),
        }
    }

    fn check(switch: &AtomicBool, what: &str) -> Result<(), StoreError> {
        if switch.load(Ordering::SeqCst) {
            return Err(StoreError(format!("{what} fails")));
        }
        Ok(())
    }

    fn keeps(&self, record: &Record) -> Result<(), StoreError> {
        let lost = *self.lost.lock().unwrap();
        match lost {
            Some(lost) if json!(record).to_string().contains(lost) => {
                Err(StoreError("this entry is not stored".into()))
            }
            _ => Ok(()),
        }
    }

    fn lose(&self, text: Option<&'static str>) {
        *self.lost.lock().unwrap() = text;
    }

    /// The session `id` as a daemon leaves it that stops while it loads it from its
    /// harness: marked, stored, with the first entry of its history.
    fn half_loaded(&mut self, id: &str) {
        self.set_mark(id, Mark::Loading, true).unwrap();
        self.put_session(&record(id)).unwrap();
        let update = note("one");
        self.append(id, id, &Record::Update { update }, 1).unwrap();
    }

    /// The session `id` with all of its history, which is one entry.
    fn whole(&mut self, id: &str) {
        self.put_session(&record(id)).unwrap();
        let update = note("all of it");
        self.append(id, id, &Record::Update { update }, 1).unwrap();
    }
}

impl Store for Switched {
    fn put_session(&mut self, record: &SessionRecord) -> Result<(), StoreError> {
        self.inner.lock().unwrap().put_session(record)
    }
    fn sessions(&self) -> Result<Vec<SessionRecord>, StoreError> {
        self.inner.lock().unwrap().sessions()
    }
    fn session(&self, session_id: &str) -> Result<Option<SessionRecord>, StoreError> {
        self.inner.lock().unwrap().session(session_id)
    }
    fn delete_session(&mut self, session_id: &str) -> Result<(), StoreError> {
        Self::check(&self.no_delete, "delete_session")?;
        self.inner.lock().unwrap().delete_session(session_id)
    }
    fn set_mark(&mut self, session_id: &str, mark: Mark, on: bool) -> Result<(), StoreError> {
        self.inner.lock().unwrap().set_mark(session_id, mark, on)
    }
    fn marked(&self, mark: Mark) -> Result<Vec<String>, StoreError> {
        Self::check(&self.no_marks, "marked")?;
        self.inner.lock().unwrap().marked(mark)
    }
    fn append(
        &mut self,
        root: &str,
        session_id: &str,
        record: &Record,
        at: u64,
    ) -> Result<u64, StoreError> {
        self.keeps(record)?;
        let mut inner = self.inner.lock().unwrap();
        inner.append(root, session_id, record, at)
    }
    fn append_with_summary(
        &mut self,
        root: &str,
        session_id: &str,
        record: &Record,
        at: u64,
        change: &SummaryChange,
    ) -> Result<u64, StoreError> {
        self.keeps(record)?;
        let mut inner = self.inner.lock().unwrap();
        inner.append_with_summary(root, session_id, record, at, change)
    }
    fn after(&self, root: &str, seq: u64) -> Result<Vec<LogEntry>, StoreError> {
        self.inner.lock().unwrap().after(root, seq)
    }
}

fn record(id: &str) -> SessionRecord {
    SessionRecord {
        session_id: id.into(),
        agent_id: "claude".into(),
        cwd: "/work".into(),
        title: None,
        state: None,
        setup: json!({}),
        head_seq: 0,
        created_at: 1,
        updated_at: 1,
    }
}

fn note(text: &str) -> Value {
    json!({"sessionUpdate": "agent_message_chunk", "messageId": text, "content": {"type": "text", "text": text}})
}

fn daemon(store: &Switched) -> (Handle, Link, mpsc::UnboundedReceiver<Link>) {
    let (launched, adapters) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent("claude", None, launched))
        .store(store.clone())
        .start();
    let (app, theirs) = Link::pair();
    server.connect(theirs);
    (server, app, adapters)
}

/// Asks for the sessions. The adapter, when one is given, lists `h1` as its harness's.
async fn list(app: &mut Link, id: u64, adapter: Option<&mut Link>) -> Value {
    let params = json!({"loggedOnly": adapter.is_none()});
    ask(app, id, ext::METHOD_SESSIONS_LIST, params).await;
    if let Some(adapter) = adapter {
        let listing = next(adapter).await;
        assert_eq!(listing["method"], "session/list");
        let sessions = json!({"sessions": [{"sessionId": "h1", "cwd": "/work"}]});
        answer(adapter, &listing, sessions).await;
    }
    let (listed, _) = response(app, id).await;
    listed
}

/// What the list says of each session: its id and whether it is in the daemon's log.
fn listed(list: &Value) -> Vec<(&str, bool)> {
    fn one(session: &Value) -> Option<(&str, bool)> {
        Some((session["sessionId"].as_str()?, session["logged"].as_bool()?))
    }
    let sessions = list["result"]["sessions"].as_array();
    sessions.into_iter().flatten().filter_map(one).collect()
}

/// Asks to attach to `session` as request `id`. The answer is read by the caller.
async fn attach(app: &Link, id: u64, session: &str) {
    let params = json!({"sessionId": session});
    ask(app, id, ext::METHOD_SESSION_ATTACH, params).await;
}

/// The messages of a replay that follows the answer to an attach, up to its end.
async fn replayed(app: &mut Link) -> Vec<String> {
    let mut said = Vec::new();
    loop {
        let message = next(app).await;
        let update = &message["params"]["update"];
        if update["sessionUpdate"] == "replay_complete" {
            return said;
        }
        if let Some(text) = update["messageId"].as_str() {
            said.push(text.to_owned());
        }
    }
}

/// The adapter is asked for the history of `h1` and gives all three entries of it, then
/// answers `resumed`.
async fn loads(adapter: &mut Link, resumed: Value) {
    let resume = next(adapter).await;
    assert_eq!(resume["method"], "session/resume", "{resume}");
    assert!(resume["params"]["replayFrom"].is_object(), "{resume}");
    for text in ["one", "two", "three"] {
        update(adapter, "h1", note(text)).await;
    }
    answer(adapter, &resume, resumed).await;
}

/// The harness gives all of a session's history and one entry cannot be stored, while the
/// ones before and after it can. The adapter is done and content, and so is the store by
/// then: only the daemon knows that the log has a hole. It does not hand that log to the
/// app that waits, and does not keep it: the session is loaded again, whole, when it is
/// opened once more.
async fn a_history_that_was_not_all_stored_is_not_taken_for_the_session() {
    let setup = json!({"configOptions": [{"id": "model", "name": "Model"}]});
    // An entry in the middle, and the last one: the setup values the adapter answers with.
    for (lost, resumed, whole) in [
        ("two", json!({}), 3),
        ("config_option_update", setup.clone(), 4),
    ] {
        let store = Switched::new();
        let (server, mut app, mut adapters) = daemon(&store);
        ask(&app, 1, ext::METHOD_SESSIONS_LIST, json!({})).await;
        let mut adapter = started(&mut adapters).await;
        let listing = next(&mut adapter).await;
        let sessions = json!({"sessions": [{"sessionId": "h1", "cwd": "/work"}]});
        answer(&adapter, &listing, sessions).await;
        response(&mut app, 1).await;

        store.lose(Some(lost));
        attach(&app, 2, "h1").await;
        loads(&mut adapter, resumed.clone()).await;
        let (refused, _) = response(&mut app, 2).await;
        assert_eq!(
            refused["error"]["code"],
            ext::ERROR_STORAGE,
            "{lost}: {refused}"
        );
        // Nothing of it is left, so nothing can be taken for it later.
        assert_eq!(store.session("h1").unwrap(), None, "{lost}");
        assert!(store.marked(Mark::Loading).unwrap().is_empty(), "{lost}");
        assert_eq!(listed(&list(&mut app, 3, None).await), [], "{lost}");

        // It is still the harness's. Opening it again loads it again, from the start.
        store.lose(None);
        attach(&app, 4, "h1").await;
        loads(&mut adapter, resumed).await;
        let (attached, _) = response(&mut app, 4).await;
        assert_eq!(attached["result"]["headSeq"], whole, "{lost}: {attached}");
        assert_eq!(replayed(&mut app).await, ["one", "two", "three"], "{lost}");
        assert!(store.marked(Mark::Loading).unwrap().is_empty(), "{lost}");
        assert_eq!(listed(&list(&mut app, 5, None).await), [("h1", true)]);
        server.shutdown().await;
    }
}

/// A daemon starts, finds a session the last one left half loaded, and cannot remove it.
/// The mark that says so is still in the store, and the daemon goes by it: the session is
/// not listed as the daemon's, not attached to and not prompted, while the other sessions
/// are served as ever. Once the copy can be removed, opening the session loads it afresh.
async fn a_half_loaded_session_that_cannot_be_removed_at_start_is_not_served() {
    let mut store = Switched::new();
    store.half_loaded("h1");
    store.whole("ok");
    store.no_delete.store(true, Ordering::SeqCst);

    let (server, mut app, mut adapters) = daemon(&store);
    assert_eq!(listed(&list(&mut app, 1, None).await), [("ok", true)]);
    attach(&app, 2, "ok").await;
    let (attached, _) = response(&mut app, 2).await;
    assert_eq!(attached["result"]["headSeq"], 1, "{attached}");
    assert_eq!(replayed(&mut app).await, ["all of it"]);

    attach(&app, 3, "h1").await;
    let (refused, _) = response(&mut app, 3).await;
    assert_eq!(refused["error"]["code"], ext::ERROR_STORAGE, "{refused}");
    let prompt = json!({"sessionId": "h1", "prompt": []});
    ask(&app, 4, "session/prompt", prompt).await;
    let (refused, _) = response(&mut app, 4).await;
    assert_eq!(refused["error"]["code"], ext::ERROR_STORAGE, "{refused}");
    assert!(adapters.try_recv().is_err(), "no agent was started for it");

    // Its harness still has it, and lists it as its own.
    ask(&app, 5, ext::METHOD_SESSIONS_LIST, json!({})).await;
    let mut adapter = started(&mut adapters).await;
    let listing = next(&mut adapter).await;
    let sessions = json!({"sessions": [{"sessionId": "h1", "cwd": "/work"}]});
    answer(&adapter, &listing, sessions).await;
    let (all, _) = response(&mut app, 5).await;
    let mut all = listed(&all);
    all.sort_unstable();
    assert_eq!(all, [("h1", false), ("ok", true)]);
    attach(&app, 6, "h1").await;
    let (refused, _) = response(&mut app, 6).await;
    assert_eq!(refused["error"]["code"], ext::ERROR_STORAGE, "{refused}");

    // The copy can be removed again: the session is loaded from its harness, all of it.
    store.no_delete.store(false, Ordering::SeqCst);
    attach(&app, 7, "h1").await;
    loads(&mut adapter, json!({})).await;
    let (attached, _) = response(&mut app, 7).await;
    assert_eq!(attached["result"]["headSeq"], 3, "{attached}");
    assert_eq!(replayed(&mut app).await, ["one", "two", "three"]);
    assert!(store.marked(Mark::Loading).unwrap().is_empty());
    server.shutdown().await;
}

/// A daemon starts and its store cannot say which sessions were left half loaded. Any
/// session could be one, so none is read from the store or listed until the store can say:
/// the first request after that drops the half-loaded one and serves the others.
async fn no_session_is_read_while_the_half_loaded_ones_are_not_known() {
    let mut store = Switched::new();
    store.half_loaded("h1");
    store.whole("ok");
    store.no_marks.store(true, Ordering::SeqCst);

    let (server, mut app, _adapters) = daemon(&store);
    for (id, session) in [(1, "h1"), (2, "ok")] {
        attach(&app, id, session).await;
        let (refused, _) = response(&mut app, id).await;
        assert_eq!(
            refused["error"]["code"],
            ext::ERROR_STORAGE,
            "{session}: {refused}"
        );
    }
    let refused = list(&mut app, 3, None).await;
    assert_eq!(refused["error"]["code"], ext::ERROR_STORAGE, "{refused}");

    store.no_marks.store(false, Ordering::SeqCst);
    attach(&app, 4, "ok").await;
    let (attached, _) = response(&mut app, 4).await;
    assert_eq!(attached["result"]["headSeq"], 1, "{attached}");
    assert_eq!(replayed(&mut app).await, ["all of it"]);
    assert_eq!(store.session("h1").unwrap(), None, "the part was dropped");
    assert_eq!(listed(&list(&mut app, 5, None).await), [("ok", true)]);
    attach(&app, 6, "h1").await;
    let (unknown, _) = response(&mut app, 6).await;
    assert_eq!(unknown["error"]["code"], -32602, "{unknown}");
    server.shutdown().await;
}

/// The harness cannot give a session's history after all, and the part the daemon stored
/// cannot be removed either. The part stays in the store, where the daemon does not read
/// it: the session is not listed as the daemon's and is refused to whoever opens it, until
/// the part can be removed and the session is loaded again.
async fn a_load_that_failed_and_cannot_be_removed_is_not_served_by_the_same_daemon() {
    let store = Switched::new();
    let (server, mut app, mut adapters) = daemon(&store);
    ask(&app, 1, ext::METHOD_SESSIONS_LIST, json!({})).await;
    let mut adapter = started(&mut adapters).await;
    let listing = next(&mut adapter).await;
    let sessions = json!({"sessions": [{"sessionId": "h1", "cwd": "/work"}]});
    answer(&adapter, &listing, sessions).await;
    response(&mut app, 1).await;

    attach(&app, 2, "h1").await;
    let resume = next(&mut adapter).await;
    assert_eq!(resume["method"], "session/resume");
    update(&adapter, "h1", note("one")).await;
    store.no_delete.store(true, Ordering::SeqCst);
    let failed = json!({"jsonrpc": "2.0", "id": resume["id"],
        "error": {"code": -32603, "message": "the transcript cannot be read"}});
    adapter.tx.send(failed).await.unwrap();
    let (refused, _) = response(&mut app, 2).await;
    assert_eq!(refused["error"]["code"], -32603, "{refused}");
    assert_eq!(store.after("h1", 0).unwrap().len(), 1, "the part is there");

    assert_eq!(listed(&list(&mut app, 3, None).await), []);
    attach(&app, 4, "h1").await;
    let (refused, _) = response(&mut app, 4).await;
    assert_eq!(refused["error"]["code"], ext::ERROR_STORAGE, "{refused}");
    let all = list(&mut app, 5, Some(&mut adapter)).await;
    assert_eq!(listed(&all), [("h1", false)]);

    store.no_delete.store(false, Ordering::SeqCst);
    attach(&app, 6, "h1").await;
    loads(&mut adapter, json!({})).await;
    let (attached, _) = response(&mut app, 6).await;
    assert_eq!(attached["result"]["headSeq"], 3, "{attached}");
    assert_eq!(replayed(&mut app).await, ["one", "two", "three"]);
    assert_eq!(listed(&list(&mut app, 7, None).await), [("h1", true)]);
    server.shutdown().await;
}

common::on_both_runtimes!(
    a_history_that_was_not_all_stored_is_not_taken_for_the_session,
    a_half_loaded_session_that_cannot_be_removed_at_start_is_not_served,
    no_session_is_read_while_the_half_loaded_ones_are_not_known,
    a_load_that_failed_and_cannot_be_removed_is_not_served_by_the_same_daemon,
);
