//! What the daemon asks of its store beyond appending: an entry and the summary it changes
//! in one step, one update without reading the log, and the marks that let a daemon which
//! starts finish what the one before could not.
//!
//! The store is SQLite, as in `archipeld`, behind switches that make single operations fail.

mod common;

use archipel_core::{
    log::{LogEntry, Record},
    store::{Mark, SessionRecord, Store, StoreError, SummaryChange},
};
use archipel_schema::ext;
use archipel_server::{
    Addon, Handle, Server, SqliteStore,
    addon::{Cx, Info, Kind, Request, Verdict},
};
use archipel_transport::Link;
use common::{agent, answer, ask, next, response, started, update};
use serde_json::{Value, json};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use tokio::sync::mpsc;

/// A store several daemons use one after the other, as they would a file, and whose
/// operations the test can make fail one kind at a time.
#[derive(Clone)]
struct Switched {
    inner: Arc<Mutex<SqliteStore>>,
    /// `put_session` fails.
    no_put: Arc<AtomicBool>,
    /// `delete_session` fails.
    no_delete: Arc<AtomicBool>,
    /// `sessions` fails, as it does when one session's record cannot be read.
    no_list: Arc<AtomicBool>,
    /// How often the log was read.
    reads: Arc<AtomicUsize>,
}

impl Switched {
    fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(SqliteStore::in_memory().unwrap())),
            no_put: Arc::default(),
            no_delete: Arc::default(),
            no_list: Arc::default(),
            reads: Arc::default(),
        }
    }

    fn check(switch: &AtomicBool, what: &str) -> Result<(), StoreError> {
        if switch.load(Ordering::SeqCst) {
            return Err(StoreError(format!("{what} fails")));
        }
        Ok(())
    }
}

impl Store for Switched {
    fn put_session(&mut self, record: &SessionRecord) -> Result<(), StoreError> {
        Self::check(&self.no_put, "put_session")?;
        self.inner.lock().unwrap().put_session(record)
    }
    fn sessions(&self) -> Result<Vec<SessionRecord>, StoreError> {
        Self::check(&self.no_list, "sessions")?;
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
        self.inner.lock().unwrap().marked(mark)
    }
    fn append(
        &mut self,
        root: &str,
        session_id: &str,
        record: &Record,
        at: u64,
    ) -> Result<u64, StoreError> {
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
        let mut inner = self.inner.lock().unwrap();
        inner.append_with_summary(root, session_id, record, at, change)
    }
    fn after(&self, root: &str, seq: u64) -> Result<Vec<LogEntry>, StoreError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.lock().unwrap().after(root, seq)
    }
    fn last_update(
        &self,
        root: &str,
        session_id: &str,
        kind: &str,
    ) -> Result<Option<LogEntry>, StoreError> {
        let inner = self.inner.lock().unwrap();
        inner.last_update(root, session_id, kind)
    }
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

/// Makes the session `s1` and returns its adapter.
async fn session(app: &mut Link, adapters: &mut mpsc::UnboundedReceiver<Link>) -> Link {
    ask(app, 1, "session/new", json!({"cwd": "/work"})).await;
    let mut adapter = started(adapters).await;
    let new = next(&mut adapter).await;
    answer(&adapter, &new, json!({"sessionId": "s1"})).await;
    response(app, 1).await;
    adapter
}

/// The sessions in the daemon's log, as the list gives them.
async fn logged(app: &mut Link, id: u64) -> Value {
    let only = json!({"loggedOnly": true});
    ask(app, id, ext::METHOD_SESSIONS_LIST, only).await;
    let (listed, _) = response(app, id).await;
    listed["result"]["sessions"].clone()
}

fn running() -> Value {
    json!({"sessionUpdate": "state_update", "state": "running"})
}

/// Reads until the update whose turn state is `state`.
async fn until_state(app: &mut Link, state: &str) {
    while next(app).await["params"]["update"]["state"] != state {}
}

/// A turn's start is in the log and in the session's summary, or in neither: the summary is
/// not a second write that can fail on its own. A daemon that starts then finds the turn to
/// close, where it would have listed the session as it was before the turn.
async fn an_entry_and_the_summary_it_changes_are_stored_in_one_step() {
    let store = Switched::new();
    let (server, mut app, mut adapters) = daemon(&store);
    let adapter = session(&mut app, &mut adapters).await;
    // From here on a session's record cannot be rewritten on its own.
    store.no_put.store(true, Ordering::SeqCst);
    update(&adapter, "s1", running()).await;
    until_state(&mut app, "running").await;
    let stored = store.session("s1").unwrap().unwrap();
    assert_eq!(stored.state.as_deref(), Some("running"));
    assert_eq!(stored.head_seq, 1);
    server.shutdown().await;

    store.no_put.store(false, Ordering::SeqCst);
    let (server, mut app, _adapters) = daemon(&store);
    let sessions = logged(&mut app, 1).await;
    assert_eq!(sessions[0]["state"], "idle", "{sessions}");
    let entries = store.after("s1", 0).unwrap();
    let last = entries.last().and_then(LogEntry::update).unwrap();
    assert_eq!(last["stopReason"], "cancelled", "{last}");
    server.shutdown().await;
}

/// Asks the log for the last turn state of the session of every prompt it sees.
struct Asks(Arc<Mutex<Vec<Option<Value>>>>);

impl Addon for Asks {
    fn info(&self) -> Info {
        Info {
            id: "test.asks",
            kind: Kind::Feature,
            summary: "",
            because: "",
            until: "",
            scenario: None,
        }
    }

    fn request(&mut self, cx: &mut Cx<'_>, request: &mut Request<'_>) -> Verdict {
        if request.method == "session/prompt" {
            let session = request.params["sessionId"].as_str().unwrap_or_default();
            let last = cx.last_update(session, "state_update");
            self.0.lock().unwrap().push(last);
        }
        Verdict::Pass
    }
}

/// An addon's question about the last update of a kind is answered by the store, which
/// knows where that update is. The log is not read for it, however long it is.
async fn an_addon_reads_the_last_update_of_a_kind_without_the_log_being_read() {
    let store = Switched::new();
    let found = Arc::new(Mutex::new(Vec::new()));
    let (launched, mut adapters) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent("claude", None, launched))
        .store(store.clone())
        .addon(Asks(found.clone()))
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    let mut adapter = session(&mut app, &mut adapters).await;
    update(&adapter, "s1", running()).await;
    let idle = json!({"sessionUpdate": "state_update", "state": "idle", "stopReason": "end_turn"});
    update(&adapter, "s1", idle).await;
    until_state(&mut app, "idle").await;

    let before = store.reads.load(Ordering::SeqCst);
    let prompt = json!({"sessionId": "s1", "prompt": [{"type": "text", "text": "hi"}]});
    ask(&app, 2, "session/prompt", prompt).await;
    let passed_on = next(&mut adapter).await;
    assert_eq!(passed_on["method"], "session/prompt");
    let found = found.lock().unwrap().clone();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].as_ref().unwrap()["state"], "idle", "{found:?}");
    assert_eq!(
        store.reads.load(Ordering::SeqCst),
        before,
        "the log was read"
    );
    server.shutdown().await;
}

/// Deletes `s1` while the store cannot remove it: the harness agrees and the daemon cannot
/// follow. Returns once the app has been told so.
async fn deleted_at_the_harness_only(store: &Switched) {
    let (server, mut app, mut adapters) = daemon(store);
    let mut adapter = session(&mut app, &mut adapters).await;
    store.no_delete.store(true, Ordering::SeqCst);
    ask(&app, 2, "session/delete", json!({"sessionId": "s1"})).await;
    let asked = next(&mut adapter).await;
    assert_eq!(asked["method"], "session/delete");
    answer(&adapter, &asked, json!({})).await;
    let (refused, _) = response(&mut app, 2).await;
    assert_eq!(refused["error"]["code"], ext::ERROR_STORAGE, "{refused}");
    assert_eq!(store.marked(Mark::Deleted).unwrap(), ["s1"]);
    server.shutdown().await;
}

/// The harness has deleted a session and the daemon's copy stayed. The daemon that starts
/// next knows, from the store, and removes the copy itself: the harness, which no longer has
/// the session, is not asked.
async fn a_deletion_the_daemon_could_not_finish_is_finished_by_the_next_one() {
    let store = Switched::new();
    deleted_at_the_harness_only(&store).await;

    store.no_delete.store(false, Ordering::SeqCst);
    let (server, mut app, mut adapters) = daemon(&store);
    assert_eq!(logged(&mut app, 1).await, json!([]));
    assert_eq!(store.session("s1").unwrap(), None);
    assert!(store.marked(Mark::Deleted).unwrap().is_empty());
    assert!(adapters.try_recv().is_err(), "the harness was not asked");
    server.shutdown().await;
}

/// The same, with a store that still cannot remove the copy when the next daemon starts: the
/// session stays listed, and deleting it again removes the copy without asking the harness,
/// as before the restart.
async fn a_deletion_that_still_cannot_be_finished_at_start_is_finished_when_asked_again() {
    let store = Switched::new();
    deleted_at_the_harness_only(&store).await;

    let (server, mut app, mut adapters) = daemon(&store);
    let sessions = logged(&mut app, 1).await;
    assert_eq!(sessions[0]["sessionId"], "s1", "{sessions}");
    store.no_delete.store(false, Ordering::SeqCst);
    ask(&app, 2, "session/delete", json!({"sessionId": "s1"})).await;
    let (deleted, told) = response(&mut app, 2).await;
    assert_eq!(deleted["result"], json!({}), "{deleted}");
    assert!(
        told.iter()
            .any(|message| message["method"] == ext::NOTIFICATION_SESSIONS_REMOVED),
        "{told:?}"
    );
    assert!(adapters.try_recv().is_err(), "the harness was not asked");
    assert_eq!(logged(&mut app, 3).await, json!([]));
    assert!(store.marked(Mark::Deleted).unwrap().is_empty());
    server.shutdown().await;
}

/// That a session is being loaded is a mark of its own, set before the session is stored and
/// taken off when its history is all there. It is not written into what the session was
/// created with, which a copy of the session would inherit.
async fn a_session_being_loaded_is_marked_and_its_setup_is_left_alone() {
    let store = Switched::new();
    let (server, mut app, mut adapters) = daemon(&store);
    ask(&app, 1, ext::METHOD_SESSIONS_LIST, json!({})).await;
    let mut adapter = started(&mut adapters).await;
    let listing = next(&mut adapter).await;
    let sessions = json!({"sessions": [{"sessionId": "h1", "cwd": "/work"}]});
    answer(&adapter, &listing, sessions).await;
    response(&mut app, 1).await;

    ask(
        &app,
        2,
        ext::METHOD_SESSION_ATTACH,
        json!({"sessionId": "h1"}),
    )
    .await;
    let resume = next(&mut adapter).await;
    assert_eq!(resume["method"], "session/resume");
    assert_eq!(store.marked(Mark::Loading).unwrap(), ["h1"]);
    assert_eq!(store.session("h1").unwrap().unwrap().setup, json!({}));
    answer(&adapter, &resume, json!({})).await;
    response(&mut app, 2).await;
    assert!(store.marked(Mark::Loading).unwrap().is_empty());
    assert_eq!(store.session("h1").unwrap().unwrap().setup, json!({}));
    server.shutdown().await;
}

/// A daemon that starts with a store whose sessions cannot be listed (one record that
/// cannot be read is enough) still starts, and still does what needs no list: a half-loaded
/// session is dropped, a mark left without its session is cleared, and a turn that was
/// under way is closed when its session is opened.
async fn a_daemon_starts_and_tidies_up_although_its_sessions_cannot_be_listed() {
    let store = Switched::new();
    {
        let mut store = store.clone();
        let record = |id: &str, state: Option<&str>| SessionRecord {
            session_id: id.into(),
            agent_id: "claude".into(),
            cwd: "/work".into(),
            title: None,
            state: state.map(str::to_owned),
            setup: json!({}),
            head_seq: 0,
            created_at: 1,
            updated_at: 1,
        };
        store.put_session(&record("busy", Some("running"))).unwrap();
        let update = running();
        store
            .append("busy", "busy", &Record::Update { update }, 1)
            .unwrap();
        store.set_mark("half", Mark::Loading, true).unwrap();
        store.put_session(&record("half", None)).unwrap();
        // The daemon before stopped between marking a session and storing it.
        store.set_mark("never", Mark::Loading, true).unwrap();
    }
    store.no_list.store(true, Ordering::SeqCst);

    let (server, mut app, _adapters) = daemon(&store);
    ask(
        &app,
        1,
        ext::METHOD_SESSION_ATTACH,
        json!({"sessionId": "busy"}),
    )
    .await;
    let (attached, _) = response(&mut app, 1).await;
    assert_eq!(attached["result"]["catchUp"], "replay", "{attached}");
    until_state(&mut app, "idle").await;
    assert_eq!(store.session("half").unwrap(), None);
    assert!(store.marked(Mark::Loading).unwrap().is_empty());
    let stored = store.session("busy").unwrap().unwrap();
    assert_eq!(stored.state.as_deref(), Some("idle"));
    server.shutdown().await;
}

common::on_both_runtimes!(
    an_entry_and_the_summary_it_changes_are_stored_in_one_step,
    an_addon_reads_the_last_update_of_a_kind_without_the_log_being_read,
    a_deletion_the_daemon_could_not_finish_is_finished_by_the_next_one,
    a_deletion_that_still_cannot_be_finished_at_start_is_finished_when_asked_again,
    a_session_being_loaded_is_marked_and_its_setup_is_left_alone,
    a_daemon_starts_and_tidies_up_although_its_sessions_cannot_be_listed,
);
