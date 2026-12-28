//! Adapters that are slow to start, or never do, and what reaches a session before it is ready.

mod common;

use archipel_schema::ext;
use archipel_server::{Scope, Server};
use archipel_transport::Link;
use common::{agent, answer, ask, closed, gone, launched, next, response, started, update};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::sync::mpsc;

/// The daemon has handled everything this app sent before.
async fn settled(app: &mut Link, id: u64) {
    ask(app, id, ext::METHOD_AGENTS_LIST, json!({})).await;
    response(app, id).await;
}

fn ids(listed: &Value) -> Vec<&str> {
    listed["result"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|session| session["sessionId"].as_str().unwrap())
        .collect()
}

async fn a_list_goes_on_without_an_agent_that_stops_before_it_has_answered() {
    let (good_launched, mut good) = mpsc::unbounded_channel();
    let (bad_launched, mut bad) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent("bad", None, bad_launched))
        .agent(agent("good", None, good_launched))
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);

    for id in [1, 2] {
        ask(&app, id, ext::METHOD_SESSIONS_LIST, json!({})).await;
        // Both are started at once: neither has answered anything yet.
        let mut broken = launched(&mut bad).await;
        let mut working = launched(&mut good).await;
        assert_eq!(next(&mut broken).await["method"], "initialize");
        let asked = next(&mut working).await;
        assert_eq!(asked["method"], "initialize");
        // One exits before answering. The other reports its sessions.
        drop(broken);
        answer(
            &working,
            &asked,
            json!({"protocolVersion": 2, "capabilities": {}}),
        )
        .await;
        let listing = next(&mut working).await;
        assert_eq!(listing["method"], "session/list");
        let sessions = json!({"sessions": [{"sessionId": "h1", "cwd": "/work"}]});
        answer(&working, &listing, sessions).await;
        let (listed, _) = response(&mut app, id).await;
        assert_eq!(ids(&listed), ["h1"], "{listed}");
        // The second time, the working one is asked again and the broken one tried again.
        drop(working);
        settled(&mut app, 10 + id).await;
    }
    server.shutdown().await;
}

async fn an_app_that_only_reads_starts_no_adapter() {
    let (launcher, mut adapters) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent("claude", None, launcher))
        .start();
    let (mut observer, theirs) = Link::pair();
    server.connect_as(theirs, Scope::Observe);

    ask(&observer, 1, "initialize", json!({"protocolVersion": 2})).await;
    let (welcome, _) = response(&mut observer, 1).await;
    assert_eq!(welcome["result"]["capabilities"], json!({}));
    ask(&observer, 2, ext::METHOD_SESSIONS_LIST, json!({})).await;
    let (listed, _) = response(&mut observer, 2).await;
    assert_eq!(listed["result"]["sessions"], json!([]));
    assert!(adapters.try_recv().is_err(), "nothing was started");

    // Once an app that may act has started the agent, the reader gets what it says too.
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    ask(&app, 1, "initialize", json!({"protocolVersion": 2})).await;
    let mut adapter = launched(&mut adapters).await;
    let asked = next(&mut adapter).await;
    // It is on its way up: the reader's `initialize` waits for it like the other.
    ask(&observer, 3, "initialize", json!({"protocolVersion": 2})).await;
    settled(&mut app, 2).await;
    let capabilities = json!({"session": {"fork": {}}});
    let result = json!({"protocolVersion": 2, "capabilities": capabilities});
    answer(&adapter, &asked, result).await;
    let (welcome, _) = response(&mut observer, 3).await;
    assert_eq!(welcome["result"]["capabilities"], capabilities);
    ask(&observer, 4, ext::METHOD_SESSIONS_LIST, json!({})).await;
    let listing = next(&mut adapter).await;
    assert_eq!(listing["method"], "session/list");
    let sessions = json!({"sessions": [{"sessionId": "h1", "cwd": "/work"}]});
    answer(&adapter, &listing, sessions).await;
    let (listed, _) = response(&mut observer, 4).await;
    assert_eq!(ids(&listed), ["h1"]);
    server.shutdown().await;
}

async fn an_adapter_that_never_answers_initialize_is_given_up_on() {
    let (launcher, mut adapters) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent("claude", None, launcher))
        .start_timeout(Duration::from_millis(50))
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);

    ask(&app, 1, "initialize", json!({"protocolVersion": 2})).await;
    ask(&app, 2, "session/new", json!({"cwd": "/work"})).await;
    // It starts, takes the request, and says nothing.
    let mut silent = launched(&mut adapters).await;
    assert_eq!(next(&mut silent).await["method"], "initialize");

    // The app is not left waiting: it can read sessions without the agent, and its request
    // for the agent fails with the reason.
    let (welcome, _) = response(&mut app, 1).await;
    assert_eq!(welcome["result"]["capabilities"], json!({}));
    let (failed, _) = response(&mut app, 2).await;
    let why = failed["error"]["message"].as_str().unwrap();
    assert!(why.contains("did not answer `initialize`"), "{why}");
    ask(&app, 3, ext::METHOD_AGENTS_LIST, json!({})).await;
    let (agents, _) = response(&mut app, 3).await;
    assert_eq!(agents["result"]["agents"][0]["readiness"], "error");
    assert!(closed(&mut silent).await, "the adapter was let go of");

    // The next request tries again, and an adapter that answers in time is kept.
    ask(&app, 4, "session/new", json!({"cwd": "/work"})).await;
    let mut adapter = started(&mut adapters).await;
    let new = next(&mut adapter).await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    answer(&adapter, &new, json!({"sessionId": "s1"})).await;
    let (made, _) = response(&mut app, 4).await;
    assert_eq!(made["result"]["sessionId"], "s1");
    server.shutdown().await;
}

async fn what_an_app_that_left_asked_of_a_starting_adapter_makes_room_for_others() {
    let (launcher, mut adapters) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent("claude", None, launcher))
        .start();
    let (mut first, theirs) = Link::pair();
    server.connect(theirs);

    // As many requests as may wait for one adapter to start, from an app that then leaves.
    for id in 0..1024 {
        ask(&first, id, "session/new", json!({"cwd": "/gone"})).await;
    }
    let mut adapter = launched(&mut adapters).await;
    let asked = next(&mut adapter).await;
    assert_eq!(asked["method"], "initialize");
    settled(&mut first, 5000).await;
    gone(first).await;

    // Another app's request is not refused for theirs, and is the only one the adapter
    // gets once it has started.
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    ask(&app, 1, "session/new", json!({"cwd": "/work"})).await;
    settled(&mut app, 2).await;
    let result = json!({"protocolVersion": 2, "capabilities": {}});
    answer(&adapter, &asked, result).await;
    let new = next(&mut adapter).await;
    assert_eq!(new["params"]["cwd"], "/work", "{new}");
    answer(&adapter, &new, json!({"sessionId": "s1"})).await;
    let (made, _) = response(&mut app, 1).await;
    assert_eq!(made["result"]["sessionId"], "s1", "{made}");
    server.shutdown().await;
}

/// A session `s1` that has lost its adapter.
async fn asleep(app: &mut Link, adapters: &mut mpsc::UnboundedReceiver<Link>) {
    ask(app, 1, "session/new", json!({"cwd": "/work"})).await;
    let mut adapter = started(adapters).await;
    let new = next(&mut adapter).await;
    answer(&adapter, &new, json!({"sessionId": "s1"})).await;
    response(app, 1).await;
    // The daemon has noticed when this returns, and the session is then no longer live.
    gone(adapter).await;
    ask(
        app,
        2,
        ext::METHOD_SESSIONS_LIST,
        json!({"loggedOnly": true}),
    )
    .await;
    let (listed, _) = response(app, 2).await;
    assert_eq!(listed["result"]["sessions"][0]["live"], false);
}

async fn cancel(app: &Link) {
    let cancel =
        json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": "s1"}});
    app.tx.send(cancel).await.unwrap();
}

async fn a_cancel_sent_while_a_session_is_being_woken_follows_the_prompt() {
    let prompt = json!({"sessionId": "s1", "prompt": []});
    // The cancel arrives while the adapter starts, or while it resumes the session.
    for during in ["initialize", "session/resume"] {
        let (launcher, mut adapters) = mpsc::unbounded_channel();
        let server = Server::builder()
            .agent(agent("claude", None, launcher))
            .start();
        let (mut app, theirs) = Link::pair();
        server.connect(theirs);
        asleep(&mut app, &mut adapters).await;

        // A cancel with nothing under way is not kept for a later turn.
        cancel(&app).await;
        ask(&app, 3, "session/prompt", prompt.clone()).await;
        let mut adapter = launched(&mut adapters).await;
        let mut asked = next(&mut adapter).await;
        assert_eq!(asked["method"], "initialize");
        if during == "session/resume" {
            answer(&adapter, &asked, json!({"protocolVersion": 2})).await;
            asked = next(&mut adapter).await;
            assert_eq!(asked["method"], "session/resume");
        }
        // The user presses stop straight away.
        cancel(&app).await;
        settled(&mut app, 4).await;
        if during == "initialize" {
            answer(&adapter, &asked, json!({"protocolVersion": 2})).await;
            asked = next(&mut adapter).await;
            assert_eq!(asked["method"], "session/resume");
        }
        answer(&adapter, &asked, json!({})).await;

        // The adapter gets the prompt and then the cancel, once.
        let prompted = next(&mut adapter).await;
        assert_eq!(prompted["method"], "session/prompt", "{during}");
        let cancelled = next(&mut adapter).await;
        assert_eq!(cancelled["method"], "session/cancel", "{during}");
        assert_eq!(cancelled["params"]["sessionId"], "s1");
        answer(&adapter, &prompted, json!({"messageId": "m1"})).await;
        response(&mut app, 3).await;
        settled(&mut app, 5).await;
        assert!(adapter.rx.try_recv().is_err(), "{during}: nothing more");
        server.shutdown().await;
    }
}

async fn what_an_adapter_says_of_a_copy_before_it_answers_is_taken_in_with_the_answer() {
    let (launcher, mut adapters) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent("claude", None, launcher))
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    ask(&app, 1, "session/new", json!({"cwd": "/work"})).await;
    let mut adapter = started(&mut adapters).await;
    let new = next(&mut adapter).await;
    answer(&adapter, &new, json!({"sessionId": "s1"})).await;
    response(&mut app, 1).await;
    let note = |text: &str| json!({"sessionUpdate": "agent_message_chunk", "messageId": text, "content": {"type": "text", "text": text}});

    // About a session nobody is making: dropped, and not kept for whichever session comes
    // to have that id.
    update(&adapter, "f1", note("stale")).await;
    settled(&mut app, 2).await;

    ask(&app, 3, "session/fork", json!({"sessionId": "s1"})).await;
    let fork = next(&mut adapter).await;
    assert_eq!(fork["method"], "session/fork");
    update(&adapter, "f1", note("early")).await;
    update(&adapter, "elsewhere", note("lost")).await;
    answer(&adapter, &fork, json!({"sessionId": "f1"})).await;
    let (forked, _) = response(&mut app, 3).await;
    assert_eq!(forked["result"]["sessionId"], "f1");
    // The app that asked is attached to the copy: it gets the early update now, not when
    // some other session happens to be made.
    let first = next(&mut app).await;
    assert_eq!(first["params"]["sessionId"], "f1", "{first}");
    assert_eq!(first["params"]["update"]["messageId"], "early");
    assert_eq!(first["params"]["_meta"]["archipel"]["seq"], 1);
    let resume = next(&mut adapter).await;
    assert_eq!(resume["method"], "session/resume");
    answer(&adapter, &resume, json!({})).await;

    // What was said of a session that never came to be was dropped with the answer.
    ask(&app, 4, "session/new", json!({"cwd": "/work"})).await;
    let new = next(&mut adapter).await;
    answer(&adapter, &new, json!({"sessionId": "elsewhere"})).await;
    response(&mut app, 4).await;
    let attach = json!({"sessionId": "elsewhere"});
    ask(&app, 5, ext::METHOD_SESSION_ATTACH, attach).await;
    let (attached, _) = response(&mut app, 5).await;
    assert_eq!(attached["result"]["headSeq"], 0, "{attached}");
    server.shutdown().await;
}

/// Starts the daemon's agent `demo` with an adapter that can be asked whether the user is
/// signed in. Returns the adapter and that question, with a `session/new` of the app (id 1)
/// waiting behind it.
async fn asked_whether_signed_in(
    app: &mut Link,
    adapters: &mut mpsc::UnboundedReceiver<Link>,
) -> (Link, Value) {
    ask(app, 1, "session/new", json!({"cwd": "/work"})).await;
    let mut adapter = launched(adapters).await;
    let asked = next(&mut adapter).await;
    let result = json!({"protocolVersion": 2, "capabilities": {"auth": {"status": {}}}});
    answer(&adapter, &asked, result).await;
    let status = next(&mut adapter).await;
    assert_eq!(status["method"], "auth/status");
    (adapter, status)
}

async fn readiness(app: &mut Link, id: u64) -> Value {
    ask(app, id, ext::METHOD_AGENTS_LIST, json!({})).await;
    let (listed, _) = response(app, id).await;
    listed["result"]["agents"][0]["readiness"].clone()
}

async fn an_adapter_is_not_ready_before_it_has_said_whether_the_user_is_signed_in() {
    for (said, ready) in [
        (
            json!({"result": {"state": "unauthenticated"}}),
            "needs_login",
        ),
        (json!({"result": {"state": "authenticated"}}), "ready"),
        (json!({"result": {"state": "unknown"}}), "ready"),
        (
            json!({"error": {"code": -32601, "message": "no such method"}}),
            "ready",
        ),
    ] {
        let (launcher, mut adapters) = mpsc::unbounded_channel();
        let server = Server::builder()
            .agent(agent("demo", None, launcher))
            .start();
        let (mut app, theirs) = Link::pair();
        server.connect(theirs);
        let (mut adapter, status) = asked_whether_signed_in(&mut app, &mut adapters).await;
        assert_eq!(readiness(&mut app, 2).await, "starting");

        let mut reply = said.clone();
        reply["jsonrpc"] = json!("2.0");
        reply["id"] = status["id"].clone();
        adapter.tx.send(reply).await.unwrap();
        // What waited goes on, whatever the answer: the adapter refuses it if it must.
        assert_eq!(next(&mut adapter).await["method"], "session/new");
        assert_eq!(readiness(&mut app, 3).await, ready, "{said}");
        server.shutdown().await;
    }
}

async fn an_adapter_that_does_not_say_whether_the_user_is_signed_in_is_used_anyway() {
    let (launcher, mut adapters) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent("demo", None, launcher))
        .start_timeout(Duration::from_millis(100))
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    let (mut adapter, _) = asked_whether_signed_in(&mut app, &mut adapters).await;
    assert_eq!(next(&mut adapter).await["method"], "session/new");
    assert_eq!(readiness(&mut app, 2).await, "ready");
    server.shutdown().await;
}

common::on_both_runtimes!(
    a_list_goes_on_without_an_agent_that_stops_before_it_has_answered,
    an_app_that_only_reads_starts_no_adapter,
    an_adapter_that_never_answers_initialize_is_given_up_on,
    what_an_app_that_left_asked_of_a_starting_adapter_makes_room_for_others,
    a_cancel_sent_while_a_session_is_being_woken_follows_the_prompt,
    what_an_adapter_says_of_a_copy_before_it_answers_is_taken_in_with_the_answer,
    an_adapter_is_not_ready_before_it_has_said_whether_the_user_is_signed_in,
    an_adapter_that_does_not_say_whether_the_user_is_signed_in_is_used_anyway,
);
