//! `_archipel/sessions/list` in pages: `limit` and `cursor`.

mod common;

use archipel_agents::{AgentSpec, Elsewhere, Launcher, Running};
use archipel_schema::ext;
use archipel_server::Server;
use archipel_transport::Link;
use common::{Scripted, agent, answer, ask, next, response, started};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio::sync::mpsc;

/// Asks for a list, lets the adapter report its sessions, and returns the response.
async fn list(app: &mut Link, adapter: &mut Link, id: u64, params: Value) -> Value {
    ask(app, id, ext::METHOD_SESSIONS_LIST, params).await;
    let listing = next(adapter).await;
    assert_eq!(listing["method"], "session/list");
    let at = |day: &str| format!("2026-01-{day}T00:00:00Z");
    let sessions = json!([
        {"sessionId": "h4", "cwd": "/work", "updatedAt": at("01")},
        {"sessionId": "h5", "cwd": "/work"},
        {"sessionId": "h2", "cwd": "/work", "updatedAt": at("02")},
        {"sessionId": "h3", "cwd": "/work", "updatedAt": at("01")},
        {"sessionId": "h1", "cwd": "/work", "updatedAt": at("03")},
    ]);
    answer(adapter, &listing, json!({"sessions": sessions})).await;
    response(app, id).await.0
}

fn ids(listed: &Value) -> Vec<&str> {
    listed["result"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|session| session["sessionId"].as_str().unwrap())
        .collect()
}

async fn the_session_list_comes_in_pages_when_asked_with_a_limit() {
    let (launched, mut adapters) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent("claude", None, launched))
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    // One session in the daemon's log, updated now: the newest of all.
    ask(&app, 1, "session/new", json!({"cwd": "/work"})).await;
    let mut adapter = started(&mut adapters).await;
    let new = next(&mut adapter).await;
    answer(&adapter, &new, json!({"sessionId": "s1"})).await;
    response(&mut app, 1).await;

    // Without a limit: everything, as before, and no cursor.
    let all = list(&mut app, &mut adapter, 2, json!({})).await;
    assert_eq!(ids(&all), ["s1", "h1", "h2", "h3", "h4", "h5"]);
    assert!(all["result"].get("nextCursor").is_none());

    // In pages of two. Logged and harness sessions are merged before they are cut, sessions
    // of the same time keep one order, and one without a time comes last.
    let first = list(&mut app, &mut adapter, 3, json!({"limit": 2})).await;
    assert_eq!(ids(&first), ["s1", "h1"]);
    let cursor = first["result"]["nextCursor"].clone();
    let second = list(
        &mut app,
        &mut adapter,
        4,
        json!({"limit": 2, "cursor": cursor}),
    )
    .await;
    assert_eq!(ids(&second), ["h2", "h3"]);
    let cursor = second["result"]["nextCursor"].clone();
    let third = list(
        &mut app,
        &mut adapter,
        5,
        json!({"limit": 2, "cursor": cursor}),
    )
    .await;
    assert_eq!(ids(&third), ["h4", "h5"]);
    assert!(
        third["result"].get("nextCursor").is_none(),
        "the last page has no cursor"
    );

    // A cursor works with the daemon's own sessions alone, which starts no agent.
    let logged = json!({"loggedOnly": true, "limit": 1});
    ask(&app, 6, ext::METHOD_SESSIONS_LIST, logged).await;
    let (only, _) = response(&mut app, 6).await;
    assert_eq!(ids(&only), ["s1"]);
    assert!(only["result"].get("nextCursor").is_none());

    // What cannot be a page is refused before any agent is asked.
    for (id, params) in [
        (7, json!({"limit": 0})),
        (8, json!({"limit": 2, "cursor": "nonsense"})),
    ] {
        ask(&app, id, ext::METHOD_SESSIONS_LIST, params).await;
        let (refused, _) = response(&mut app, id).await;
        assert_eq!(refused["error"]["code"], -32602);
    }
    server.shutdown().await;
}

async fn sessions_are_ordered_by_when_they_were_updated_however_the_time_is_written() {
    let (launched, mut adapters) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent("claude", None, launched))
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    ask(&app, 1, ext::METHOD_SESSIONS_LIST, json!({})).await;
    let mut adapter = started(&mut adapters).await;
    // A harness may write times with an offset, or with more or fewer digits than the
    // daemon. As text these would come out in another order.
    let reported = json!([
        {"sessionId": "second", "cwd": "/work", "updatedAt": "2026-01-02T01:00:00+02:00"},
        {"sessionId": "third", "cwd": "/work", "updatedAt": "2026-01-01T22:59:59.999999Z"},
        {"sessionId": "first", "cwd": "/work", "updatedAt": "2026-01-01T23:30:00Z"},
        {"sessionId": "fourth", "cwd": "/work", "updatedAt": "2026-01-01T17:00:00-05:00"},
        {"sessionId": "last", "cwd": "/work", "updatedAt": "some time ago"},
    ]);
    let order = ["first", "second", "third", "fourth", "last"];
    let listing = next(&mut adapter).await;
    answer(&adapter, &listing, json!({"sessions": reported})).await;
    let (all, _) = response(&mut app, 1).await;
    assert_eq!(ids(&all), order);

    // A cursor names the same place in that order.
    let mut cursor = Value::Null;
    for (page, expected) in order.chunks(2).enumerate() {
        let params = json!({"limit": 2, "cursor": cursor});
        ask(&app, 2 + page as u64, ext::METHOD_SESSIONS_LIST, params).await;
        let listing = next(&mut adapter).await;
        answer(&adapter, &listing, json!({"sessions": reported})).await;
        let (listed, _) = response(&mut app, 2 + page as u64).await;
        assert_eq!(ids(&listed), expected);
        cursor = listed["result"]["nextCursor"].clone();
    }
    assert!(cursor.is_null(), "the last page has no cursor");
    server.shutdown().await;
}

/// Counts how often the daemon asks whether a session is open in another process.
struct Counting {
    inner: Scripted,
    asked: Arc<AtomicUsize>,
}

impl Launcher for Counting {
    fn launch(&self) -> std::io::Result<Running> {
        self.inner.launch()
    }

    fn elsewhere(&self, session_id: &str) -> Option<Elsewhere> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        (session_id == "h1").then_some(Elsewhere {
            pid: 1,
            status: None,
            client: None,
        })
    }
}

async fn a_page_looks_for_other_processes_only_for_the_sessions_it_returns() {
    let (launched, mut adapters) = mpsc::unbounded_channel();
    let asked = Arc::new(AtomicUsize::new(0));
    let spec = AgentSpec {
        id: "claude".into(),
        name: "claude".into(),
        harness: None,
        launcher: Arc::new(Counting {
            inner: Scripted(launched),
            asked: asked.clone(),
        }),
    };
    let server = Server::builder().agent(spec).start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    ask(&app, 1, "initialize", json!({})).await;
    let mut adapter = started(&mut adapters).await;
    response(&mut app, 1).await;

    // Looking is not free (Claude's reads a folder and may run `ps`), so five sessions of
    // which two are returned cost two looks.
    asked.store(0, Ordering::SeqCst);
    let page = list(&mut app, &mut adapter, 2, json!({"limit": 2})).await;
    assert_eq!(ids(&page), ["h1", "h2"]);
    assert_eq!(asked.load(Ordering::SeqCst), 2);
    let open: Vec<&Value> = page["result"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|session| &session["openElsewhere"])
        .collect();
    assert_eq!(open, [&json!(true), &json!(false)]);
    server.shutdown().await;
}

common::on_both_runtimes!(
    the_session_list_comes_in_pages_when_asked_with_a_limit,
    sessions_are_ordered_by_when_they_were_updated_however_the_time_is_written,
    a_page_looks_for_other_processes_only_for_the_sessions_it_returns,
);
