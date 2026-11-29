//! Attaching again from a position: wherever an app left, it ends where the log ends and
//! with what an app that never left has. The log is kept by SQLite, as in `archipeld`.
//!
//! The log under test is a message, an approval, an update that has nothing to do with the
//! approval, and the answer:
//!
//! | Number | Entry |
//! |---|---|
//! | 1 | a chunk of a message |
//! | 2 | the request for an approval |
//! | 3 | another chunk |
//! | 4 | the answer, by the app `first app` |
//! | 5 | a last chunk, in the tests that say so |

mod common;

use archipel_core::mirror::{Mirror, seq_of};
use archipel_schema::{ext, rules::RuleSet};
use archipel_server::{Handle, Server, SqliteStore};
use archipel_transport::Link;
use common::{agent, answer, ask, next, response, started, update};
use serde_json::{Value, json};
use tokio::sync::mpsc;

fn chunk(text: &str) -> Value {
    json!({"sessionUpdate": "agent_message_chunk", "messageId": "m1",
        "content": {"type": "text", "text": text}})
}

/// A session with the log above up to the request, which waits for an answer. Returns the
/// daemon, the app that saw it happen, the adapter, and what that app was sent.
async fn asked() -> (Handle, Link, Link, Vec<Value>) {
    let (launched, mut adapters) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent("claude", None, launched))
        .store(SqliteStore::in_memory().unwrap())
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    ask(
        &app,
        1,
        "initialize",
        json!({"info": {"name": "first app"}}),
    )
    .await;
    let mut adapter = started(&mut adapters).await;
    response(&mut app, 1).await;
    ask(&app, 2, "session/new", json!({"cwd": "/work"})).await;
    let new = next(&mut adapter).await;
    answer(&adapter, &new, json!({"sessionId": "s1"})).await;
    response(&mut app, 2).await;

    update(&adapter, "s1", chunk("Hel")).await;
    let request = json!({"jsonrpc": "2.0", "id": 9, "method": "session/request_permission",
        "params": {"sessionId": "s1",
            "toolCall": {"toolCallId": "t1", "title": "rm -rf build", "kind": "execute", "status": "pending"},
            "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"}]}});
    adapter.tx.send(request).await.unwrap();
    update(&adapter, "s1", chunk("lo")).await;
    let mut seen = Vec::new();
    for _ in 0..3 {
        seen.push(logged(&mut app).await);
    }
    (server, app, adapter, seen)
}

/// The next message that carries a position in the log. Every app is also told when a
/// session appears or changes, which is not part of any log.
async fn logged(app: &mut Link) -> Value {
    loop {
        let message = next(app).await;
        if seq_of(&message).is_some() {
            return message;
        }
    }
}

/// Answers the approval as the first app, and reads what that app is sent for it. With
/// `more`, the session says one more thing afterwards.
async fn answered(app: &mut Link, adapter: &mut Link, seen: &mut Vec<Value>, more: bool) {
    let request = seen
        .iter()
        .find(|message| message["method"] == "session/request_permission")
        .expect("the app was asked");
    let allow = json!({"outcome": {"outcome": "selected", "optionId": "allow"}});
    answer(app, request, allow).await;
    let passed_on = next(adapter).await;
    assert_eq!(passed_on["id"], 9, "{passed_on}");
    seen.push(logged(app).await);
    if more {
        update(adapter, "s1", chunk("!")).await;
        seen.push(logged(app).await);
    }
}

/// What an app holds that was sent `messages`.
fn mirror_of(messages: &[Value]) -> Mirror {
    let rules = RuleSet::pinned();
    let mut mirror = Mirror::default();
    for message in messages {
        mirror.received(&rules, message).expect("applies");
    }
    mirror
}

/// Attaches a new app that holds the first `after` entries, and reads until it has what the
/// daemon said the log ends with. Returns what it holds then, and what it was sent.
async fn caught_up(server: &Handle, seen: &[Value], after: u64) -> (Mirror, Vec<Value>) {
    let rules = RuleSet::pinned();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    let mut mirror = mirror_of(&seen[..after as usize]);
    assert_eq!(mirror.seq, after);
    let attach = json!({"sessionId": "s1", "afterSeq": after});
    ask(&app, 1, ext::METHOD_SESSION_ATTACH, attach).await;
    let (attached, before) = response(&mut app, 1).await;
    assert!(before.is_empty(), "{before:?}");
    assert_eq!(attached["result"]["catchUp"], "delta", "from {after}");
    let head = attached["result"]["headSeq"].as_u64().expect("a head");
    assert_eq!(head, seen.len() as u64, "from {after}");
    let mut sent = Vec::new();
    // This is the wait of every client: `archipel`, the TypeScript SDK and the Swift SDK.
    // `next` gives up after ten seconds, so a head that is never reached fails the test.
    while mirror.seq < head {
        let message = logged(&mut app).await;
        let seq = seq_of(&message).expect("a position");
        assert!(seq > after, "from {after}: {message}");
        mirror.received(&rules, &message).expect("applies");
        sent.push(message);
    }
    assert_eq!(mirror.seq, head, "from {after}");
    (mirror, sent)
}

async fn every_boundary(more: bool) {
    let (server, mut app, mut adapter, mut seen) = asked().await;

    // While the approval is open: it comes as a request the app can answer.
    let open = mirror_of(&seen);
    for after in 0..=3 {
        let (mirror, sent) = caught_up(&server, &seen, after).await;
        assert_eq!(mirror, open, "from {after}, with the approval open");
        let requests = sent.iter().filter(|message| message.get("id").is_some());
        assert_eq!(requests.count(), usize::from(after < 2), "from {after}");
    }

    answered(&mut app, &mut adapter, &mut seen, more).await;
    let whole = mirror_of(&seen);
    let head = seen.len() as u64;
    for after in 0..=head {
        let (mirror, sent) = caught_up(&server, &seen, after).await;
        assert_eq!(mirror, whole, "from {after}");
        // Nothing is offered for an answer any more, and the answer says who gave it.
        assert!(
            sent.iter().all(|message| message.get("id").is_none()),
            "from {after}: {sent:?}"
        );
        let answers: Vec<&Value> = sent
            .iter()
            .filter(|message| message["method"] == ext::NOTIFICATION_REQUEST_RESOLVED)
            .collect();
        assert_eq!(answers.is_empty(), after >= 4, "from {after}: {sent:?}");
        for answer in answers {
            assert_eq!(answer["params"]["resolvedBy"], "first app", "{answer}");
        }
        let positions: Vec<u64> = sent.iter().filter_map(seq_of).collect();
        assert!(positions.is_sorted(), "from {after}: {positions:?}");
    }
    server.shutdown().await;
}

async fn an_app_catches_up_from_every_boundary_of_a_log_that_ends_with_an_answer() {
    every_boundary(false).await;
}

async fn an_app_catches_up_from_every_boundary_of_a_log_that_goes_on_after_an_answer() {
    every_boundary(true).await;
}

/// A replay from the start gives the request and its answer as one message. It says who
/// answered, as the live notification did, and its end marker carries the log's last number.
async fn a_replay_says_who_answered_and_ends_at_the_head() {
    let (server, mut app, mut adapter, mut seen) = asked().await;
    answered(&mut app, &mut adapter, &mut seen, false).await;
    let whole = mirror_of(&seen);

    let rules = RuleSet::pinned();
    let (mut later, theirs) = Link::pair();
    server.connect(theirs);
    ask(
        &later,
        1,
        ext::METHOD_SESSION_ATTACH,
        json!({"sessionId": "s1"}),
    )
    .await;
    let (attached, _) = response(&mut later, 1).await;
    assert_eq!(attached["result"]["catchUp"], "replay");
    assert_eq!(attached["result"]["headSeq"], 4);
    let mut mirror = Mirror::default();
    let mut sent = Vec::new();
    loop {
        let message = logged(&mut later).await;
        mirror.received(&rules, &message).expect("applies");
        if message["params"]["update"]["sessionUpdate"] == "replay_complete" {
            break;
        }
        sent.push(message);
    }
    assert_eq!(mirror.seq, 4);
    assert_eq!(mirror, whole);
    let answers: Vec<&Value> = sent
        .iter()
        .filter(|message| message["method"] == ext::NOTIFICATION_REQUEST_RESOLVED)
        .collect();
    assert_eq!(answers.len(), 1, "{sent:?}");
    assert_eq!(seq_of(answers[0]), Some(2));
    assert_eq!(answers[0]["params"]["resolvedBy"], "first app");
    assert!(answers[0]["params"]["params"].is_object(), "the question");
    server.shutdown().await;
}

common::on_both_runtimes!(
    an_app_catches_up_from_every_boundary_of_a_log_that_ends_with_an_answer,
    an_app_catches_up_from_every_boundary_of_a_log_that_goes_on_after_an_answer,
    a_replay_says_who_answered_and_ends_at_the_head,
);
