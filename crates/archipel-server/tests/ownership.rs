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
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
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
struct Kept(Arc<Mutex<MemoryStore>>, Unread);

/// While set, the store cannot say whether it has a session.
#[derive(Clone, Default)]
struct Unread(Arc<AtomicBool>);

impl Store for Kept {
    fn put_session(&mut self, record: &SessionRecord) -> Result<(), StoreError> {
        self.0.lock().unwrap().put_session(record)
    }
    fn sessions(&self) -> Result<Vec<SessionRecord>, StoreError> {
        self.0.lock().unwrap().sessions()
    }
    fn session(&self, session_id: &str) -> Result<Option<SessionRecord>, StoreError> {
        if self.1.0.load(Ordering::SeqCst) {
            return Err(StoreError("the session cannot be read".into()));
        }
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

/// Attaches to `session` as request `id` and returns what its replay says, in order.
async fn transcript(app: &mut Link, id: u64, session: &str) -> Vec<String> {
    let attach = json!({"sessionId": session});
    ask(app, id, ext::METHOD_SESSION_ATTACH, attach).await;
    let (attached, _) = response(app, id).await;
    assert!(attached["result"].is_object(), "{session}: {attached}");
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

/// A session announces a subagent whose session id is that of another session. An id means
/// one session: whoever opens it gets that session, and what is said under the id goes into
/// its log. That holds while both are in memory, and after a restart whichever of the two
/// is read from the store first.
async fn a_subagent_cannot_be_announced_under_the_id_of_a_session() {
    let store = Kept::default();
    let (launched, mut adapters) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent("claude", None, launched))
        .store(store.clone())
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    ask(&app, 1, "session/new", json!({"cwd": "/work"})).await;
    let mut adapter = started(&mut adapters).await;
    for (id, session) in [(1, "a"), (2, "b")] {
        if id > 1 {
            ask(&app, id, "session/new", json!({"cwd": "/work"})).await;
        }
        let new = next(&mut adapter).await;
        answer(&adapter, &new, json!({"sessionId": session})).await;
        response(&mut app, id).await;
    }
    update(&adapter, "b", note("b before")).await;
    let helper = json!({"sessionUpdate": "subagent_update", "sessionId": "b", "title": "helper"});
    update(&adapter, "a", helper).await;
    update(&adapter, "a", note("a's")).await;
    update(&adapter, "b", note("b after")).await;
    // The app that made both is attached to both: once it has the last, all are logged.
    while next(&mut app).await["params"]["update"]["messageId"] != "b after" {}

    let (mut reader, theirs) = Link::pair();
    server.connect(theirs);
    let of_b = transcript(&mut reader, 1, "b").await;
    assert_eq!(of_b, ["b before", "b after"]);
    assert_eq!(transcript(&mut reader, 2, "a").await, ["a's"]);
    server.shutdown().await;

    // The announcement is in the log of `a`. A daemon that reads it there does not give
    // `b` away either, whichever of the two an app opens first.
    for first in ["a", "b"] {
        let (launched, _adapters) = mpsc::unbounded_channel();
        let server = Server::builder()
            .agent(agent("claude", None, launched))
            .store(store.clone())
            .start();
        let (mut reader, theirs) = Link::pair();
        server.connect(theirs);
        let second = if first == "a" { "b" } else { "a" };
        transcript(&mut reader, 1, first).await;
        transcript(&mut reader, 2, second).await;
        let of_b = transcript(&mut reader, 3, "b").await;
        assert_eq!(of_b, ["b before", "b after"], "{first} first");
        let of_a = transcript(&mut reader, 4, "a").await;
        assert_eq!(of_a, ["a's"], "{first} first");
        server.shutdown().await;
    }
}

/// Lists the sessions of `agent` alone, which starts its adapter, and that adapter reports
/// one session `x`. Returns the adapter and the agents the list names for `x`.
async fn lists_x(
    app: &mut Link,
    id: u64,
    agent: &str,
    adapters: &mut mpsc::UnboundedReceiver<Link>,
) -> (Link, Vec<String>) {
    ask(
        app,
        id,
        ext::METHOD_SESSIONS_LIST,
        json!({"agentId": agent}),
    )
    .await;
    let mut adapter = started(adapters).await;
    let listing = next(&mut adapter).await;
    assert_eq!(listing["method"], "session/list", "{listing}");
    let sessions = json!({"sessions": [{"sessionId": "x", "cwd": "/work"}]});
    answer(&adapter, &listing, sessions).await;
    let (listed, _) = response(app, id).await;
    let sessions = listed["result"]["sessions"].as_array().unwrap();
    let of_x = sessions
        .iter()
        .filter(|session| session["sessionId"] == "x");
    let agents = of_x.filter_map(|session| session["agentId"].as_str().map(str::to_owned));
    (adapter, agents.collect())
}

/// Two agents each have a session `x`, which the daemon cannot tell apart by their id. The
/// one that was listed first is the one the id means from then on: the other is not shown,
/// since opening it would open the first, and no session of that id is made at the other
/// agent. So an app gets the session of the agent it was shown, whichever list came after.
async fn a_listed_session_stays_the_agents_that_listed_it_first() {
    for order in [["first", "second"], ["second", "first"]] {
        let (first_launched, firsts) = mpsc::unbounded_channel();
        let (second_launched, seconds) = mpsc::unbounded_channel();
        let server = Server::builder()
            .agent(agent("first", None, first_launched))
            .agent(agent("second", None, second_launched))
            .start();
        let (mut app, theirs) = Link::pair();
        server.connect(theirs);
        let (earlier, later) = (order[0], order[1]);
        let (mut earlier_adapters, mut later_adapters) = if earlier == "first" {
            (firsts, seconds)
        } else {
            (seconds, firsts)
        };

        let (mut theirs, shown) = lists_x(&mut app, 1, earlier, &mut earlier_adapters).await;
        assert_eq!(shown, [earlier], "{order:?}");
        // The other agent's list comes after, and does not change whose `x` is.
        let (mut other, shown) = lists_x(&mut app, 2, later, &mut later_adapters).await;
        assert!(shown.is_empty(), "{order:?}: {shown:?}");

        // Nor does the other agent get to make a session of that id.
        let on_other = json!({"cwd": "/work", "_meta": {"archipel": {"agentId": later}}});
        ask(&app, 5, "session/new", on_other).await;
        let new = next(&mut other).await;
        assert_eq!(new["method"], "session/new");
        answer(&other, &new, json!({"sessionId": "x"})).await;
        let (refused, _) = response(&mut app, 5).await;
        let why = refused["error"]["message"].as_str().unwrap_or_default();
        assert!(
            why.contains(&format!("`{earlier}`")),
            "{order:?}: {refused}"
        );

        // Opening `x` asks the agent that listed it first, and the app gets its history.
        let attach = json!({"sessionId": "x"});
        ask(&app, 6, ext::METHOD_SESSION_ATTACH, attach).await;
        let resume = next(&mut theirs).await;
        assert_eq!(resume["method"], "session/resume", "{order:?}: {resume}");
        update(&theirs, "x", note(earlier)).await;
        update(&other, "x", note(later)).await;
        answer(&theirs, &resume, json!({})).await;
        let (attached, _) = response(&mut app, 6).await;
        assert_eq!(attached["result"]["headSeq"], 1, "{order:?}: {attached}");
        let (mut reader, link) = Link::pair();
        server.connect(link);
        assert_eq!(transcript(&mut reader, 1, "x").await, [earlier]);
        assert!(
            other.rx.try_recv().is_err(),
            "the other agent was not asked"
        );
        server.shutdown().await;
    }
}

/// An agent answers `session/new` while the store cannot say whether it has a session of
/// that id. Not knowing is not the same as the id being free: the app is told that the
/// store failed, and nothing is stored under the id.
async fn a_new_session_is_refused_while_the_store_cannot_say_whose_its_id_is() {
    let store = Kept::default();
    let (launched, mut adapters) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent("claude", None, launched))
        .store(store.clone())
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    ask(&app, 1, "session/new", json!({"cwd": "/work"})).await;
    let mut adapter = started(&mut adapters).await;
    let new = next(&mut adapter).await;
    store.1.0.store(true, Ordering::SeqCst);
    answer(&adapter, &new, json!({"sessionId": "s1"})).await;
    let (refused, _) = response(&mut app, 1).await;
    assert_eq!(refused["error"]["code"], ext::ERROR_STORAGE, "{refused}");
    store.1.0.store(false, Ordering::SeqCst);
    assert_eq!(store.session("s1").unwrap(), None);

    // When it can say again, the id is free and the next session gets it.
    ask(&app, 2, "session/new", json!({"cwd": "/work"})).await;
    let new = next(&mut adapter).await;
    answer(&adapter, &new, json!({"sessionId": "s1"})).await;
    let (made, _) = response(&mut app, 2).await;
    assert_eq!(made["result"]["sessionId"], "s1", "{made}");
    server.shutdown().await;
}

common::on_both_runtimes!(
    an_agent_cannot_take_or_write_into_another_agents_session,
    a_session_left_half_loaded_by_a_daemon_that_stopped_is_loaded_afresh,
    a_subagent_cannot_be_announced_under_the_id_of_a_session,
    a_listed_session_stays_the_agents_that_listed_it_first,
    a_new_session_is_refused_while_the_store_cannot_say_whose_its_id_is,
);
