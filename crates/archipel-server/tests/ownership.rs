//! Whose a session is, and when its log can be taken for the whole of it.

mod common;

use archipel_core::{
    log::{LogEntry, Record},
    store::{Mark, MemoryStore, SessionRecord, Store, StoreError},
};
use archipel_schema::ext;
use archipel_server::Server;
use archipel_transport::Link;
use common::{agent, answer, ask, next, response, started, update};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

fn note(text: &str) -> Value {
    json!({"sessionUpdate": "agent_message_chunk", "messageId": text, "content": {"type": "text", "text": text}})
}

/// The daemon has handled everything this app sent before.
async fn settled(app: &mut Link, id: u64) {
    ask(app, id, ext::METHOD_AGENTS_LIST, json!({})).await;
    response(app, id).await;
}

async fn an_agent_cannot_take_or_write_into_another_agents_session() {
    let (first_launched, mut firsts) = mpsc::unbounded_channel();
    let (second_launched, mut seconds) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent("first", None, first_launched))
        .agent(agent("second", None, second_launched))
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    ask(&app, 1, "session/new", json!({"cwd": "/work"})).await;
    let mut first = started(&mut firsts).await;
    let new = next(&mut first).await;
    answer(&first, &new, json!({"sessionId": "s1"})).await;
    response(&mut app, 1).await;
    update(&first, "s1", note("theirs")).await;

    // The second agent gives a new session the same id. The daemon knows a session by its
    // id alone, so this one cannot be had: the app is told, and the first is untouched.
    let on_second = json!({"cwd": "/other", "_meta": {"archipel": {"agentId": "second"}}});
    ask(&app, 2, "session/new", on_second.clone()).await;
    let mut second = started(&mut seconds).await;
    let new = next(&mut second).await;
    answer(&second, &new, json!({"sessionId": "s1"})).await;
    let (refused, _) = response(&mut app, 2).await;
    let why = refused["error"]["message"].as_str().unwrap_or_default();
    assert!(why.contains("`first`"), "{refused}");
    // The same for a copy.
    ask(&app, 3, "session/new", on_second).await;
    let new = next(&mut second).await;
    answer(&second, &new, json!({"sessionId": "s2"})).await;
    response(&mut app, 3).await;
    ask(&app, 4, "session/fork", json!({"sessionId": "s2"})).await;
    let fork = next(&mut second).await;
    assert_eq!(fork["method"], "session/fork");
    answer(&second, &fork, json!({"sessionId": "s1"})).await;
    let (refused, _) = response(&mut app, 4).await;
    assert!(refused["error"]["message"].is_string(), "{refused}");

    // Nor can it add to that session, or ask its user something.
    update(&second, "s1", note("not theirs")).await;
    let approval = json!({"jsonrpc": "2.0", "id": 9, "method": "session/request_permission",
        "params": {"sessionId": "s1", "title": "rm", "options": []}});
    second.tx.send(approval).await.unwrap();
    let refused = next(&mut second).await;
    assert_eq!(refused["id"], 9);
    assert!(refused["error"].is_object(), "{refused}");

    // The session is still the first agent's, with what that agent said and nothing else.
    update(&first, "s1", note("theirs too")).await;
    let (mut reader, theirs) = Link::pair();
    server.connect(theirs);
    let attach = json!({"sessionId": "s1"});
    ask(&reader, 1, ext::METHOD_SESSION_ATTACH, attach).await;
    let mut said = Vec::new();
    while said.len() < 2 {
        let message = next(&mut reader).await;
        if let Some(text) = message["params"]["update"]["messageId"].as_str() {
            said.push(text.to_owned());
        }
    }
    assert_eq!(said, ["theirs", "theirs too"]);
    let logged = json!({"loggedOnly": true});
    ask(&app, 5, ext::METHOD_SESSIONS_LIST, logged).await;
    let (listed, _) = response(&mut app, 5).await;
    let owners: Vec<(&Value, &Value)> = listed["result"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|session| (&session["sessionId"], &session["agentId"]))
        .collect();
    assert!(
        owners.contains(&(&json!("s1"), &json!("first"))),
        "{listed}"
    );
    assert_eq!(owners.len(), 2, "{listed}");
    server.shutdown().await;
}

/// A store two daemons can use one after the other, as a file would be.
#[derive(Clone, Default)]
struct Kept(Arc<Mutex<MemoryStore>>);

impl Store for Kept {
    fn put_session(&mut self, record: &SessionRecord) -> Result<(), StoreError> {
        self.0.lock().unwrap().put_session(record)
    }
    fn sessions(&self) -> Result<Vec<SessionRecord>, StoreError> {
        self.0.lock().unwrap().sessions()
    }
    fn session(&self, session_id: &str) -> Result<Option<SessionRecord>, StoreError> {
        self.0.lock().unwrap().session(session_id)
    }
    fn delete_session(&mut self, session_id: &str) -> Result<(), StoreError> {
        self.0.lock().unwrap().delete_session(session_id)
    }
    // A file keeps the marks too: that a session is being loaded is one.
    fn set_mark(&mut self, session_id: &str, mark: Mark, on: bool) -> Result<(), StoreError> {
        self.0.lock().unwrap().set_mark(session_id, mark, on)
    }
    fn marked(&self, mark: Mark) -> Result<Vec<String>, StoreError> {
        self.0.lock().unwrap().marked(mark)
    }
    fn append(
        &mut self,
        root: &str,
        session_id: &str,
        record: &Record,
        at: u64,
    ) -> Result<u64, StoreError> {
        self.0.lock().unwrap().append(root, session_id, record, at)
    }
    fn after(&self, root: &str, seq: u64) -> Result<Vec<LogEntry>, StoreError> {
        self.0.lock().unwrap().after(root, seq)
    }
}

/// Lists the harness's session `h1`, opens it, and returns the adapter with the request for
/// its history, which the adapter has started to answer with one entry.
async fn adopting(app: &mut Link, adapters: &mut mpsc::UnboundedReceiver<Link>) -> (Link, Value) {
    ask(app, 1, ext::METHOD_SESSIONS_LIST, json!({})).await;
    let mut adapter = started(adapters).await;
    let listing = next(&mut adapter).await;
    let sessions = json!({"sessions": [{"sessionId": "h1", "cwd": "/work"}]});
    answer(&adapter, &listing, sessions).await;
    let (listed, _) = response(app, 1).await;
    assert_eq!(listed["result"]["sessions"][0]["logged"], false);
    let attach = json!({"sessionId": "h1"});
    ask(app, 2, ext::METHOD_SESSION_ATTACH, attach).await;
    let resume = next(&mut adapter).await;
    assert_eq!(resume["method"], "session/resume");
    assert!(resume["params"]["replayFrom"].is_object());
    update(&adapter, "h1", note("one")).await;
    (adapter, resume)
}

async fn a_session_left_half_loaded_by_a_daemon_that_stopped_is_loaded_afresh() {
    let store = Kept::default();
    let logged = json!({"loggedOnly": true});

    // The daemon stops while the harness is replaying the session's history.
    let (launched, mut adapters) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent("claude", None, launched))
        .store(store.clone())
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    let (_adapter, _) = adopting(&mut app, &mut adapters).await;
    settled(&mut app, 3).await;
    server.shutdown().await;
    assert_eq!(store.after("h1", 0).unwrap().len(), 1, "a part was stored");

    // The next daemon does not take that part for the session: it is the harness's again,
    // and opening it loads all of it, once.
    let (launched, mut adapters) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent("claude", None, launched))
        .store(store.clone())
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    ask(&app, 9, ext::METHOD_SESSIONS_LIST, logged.clone()).await;
    let (listed, _) = response(&mut app, 9).await;
    assert_eq!(listed["result"]["sessions"], json!([]), "not in the log");
    let (adapter, resume) = adopting(&mut app, &mut adapters).await;
    update(&adapter, "h1", note("two")).await;
    answer(&adapter, &resume, json!({})).await;
    let (attached, _) = response(&mut app, 2).await;
    assert_eq!(attached["result"]["headSeq"], 2, "{attached}");
    server.shutdown().await;

    // Loaded to the end, it is the daemon's from then on.
    let (launched, _adapters) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent("claude", None, launched))
        .store(store)
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    ask(&app, 1, ext::METHOD_SESSIONS_LIST, logged).await;
    let (listed, _) = response(&mut app, 1).await;
    assert_eq!(listed["result"]["sessions"][0]["sessionId"], "h1");
    assert_eq!(listed["result"]["sessions"][0]["headSeq"], 2);
    server.shutdown().await;
}

common::on_both_runtimes!(
    an_agent_cannot_take_or_write_into_another_agents_session,
    a_session_left_half_loaded_by_a_daemon_that_stopped_is_loaded_afresh,
);
