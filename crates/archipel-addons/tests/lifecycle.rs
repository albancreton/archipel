//! The shipped addons in a real daemon, through what ends a turn or a session without the
//! adapter saying so: the adapter stops, a session is deleted.
//!
//! An addon's own tests call its hooks. These check that the daemon calls them, with the
//! agent the addon knows: Codex has no launcher of its own, so its addons know it only by
//! the name its adapter gives when it starts.

use archipel_agents::{AgentSpec, Launcher, Running};
use archipel_server::{Handle, Server};
use archipel_transport::Link;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::sync::mpsc;

/// A launcher whose adapter side is handed to the test.
struct Scripted(mpsc::UnboundedSender<Link>);

impl Launcher for Scripted {
    fn launch(&self) -> std::io::Result<Running> {
        let (ours, theirs) = Link::pair();
        self.0.send(theirs).map_err(std::io::Error::other)?;
        Ok(Running {
            link: ours,
            guard: None,
        })
    }
}

/// The next message, which must come within ten seconds: a wait that would never end fails.
async fn next(link: &mut Link) -> Value {
    tokio::time::timeout(Duration::from_secs(10), link.rx.recv())
        .await
        .expect("a message within 10 seconds")
        .expect("the connection is open")
}

/// Reads until the response to request `id`. Returns it and what came before it.
async fn response(app: &mut Link, id: u64) -> (Value, Vec<Value>) {
    let mut before = Vec::new();
    loop {
        let message = next(app).await;
        if message.get("method").is_none() && message["id"] == json!(id) {
            return (message, before);
        }
        before.push(message);
    }
}

async fn ask(app: &Link, id: u64, method: &str, params: Value) {
    let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
    app.tx.send(message).await.unwrap();
}

async fn answer(adapter: &Link, request: &Value, result: Value) {
    let message = json!({"jsonrpc": "2.0", "id": request["id"], "result": result});
    adapter.tx.send(message).await.unwrap();
}

async fn update(adapter: &Link, session: &str, update: Value) {
    let message = json!({"jsonrpc": "2.0", "method": "session/update",
        "params": {"sessionId": session, "update": update}});
    adapter.tx.send(message).await.unwrap();
}

/// The next adapter the daemon starts, which says it is Codex's.
async fn started(adapters: &mut mpsc::UnboundedReceiver<Link>) -> Link {
    let mut adapter = tokio::time::timeout(Duration::from_secs(10), adapters.recv())
        .await
        .expect("an adapter is started within 10 seconds")
        .expect("the launcher is there");
    let asked = next(&mut adapter).await;
    assert_eq!(asked["method"], "initialize");
    let result = json!({"protocolVersion": 2, "capabilities": {},
        "info": {"name": "@agentclientprotocol/codex-acp", "version": "2.12.1"}});
    answer(&adapter, &asked, result).await;
    adapter
}

/// A daemon with every shipped addon and one agent, `codex`, configured as the documented
/// entry in `config.json` makes it: a plain ACP adapter of no named harness.
fn daemon() -> (Handle, Link, mpsc::UnboundedReceiver<Link>) {
    let (launched, adapters) = mpsc::unbounded_channel();
    let spec = AgentSpec {
        id: "codex".to_owned(),
        name: "Codex".to_owned(),
        harness: None,
        launcher: Arc::new(Scripted(launched)),
    };
    let server = Server::builder()
        .agent(spec)
        .addons(archipel_addons::all())
        .start();
    let (app, theirs) = Link::pair();
    server.connect(theirs);
    (server, app, adapters)
}

fn state(state: &str) -> Value {
    json!({"sessionUpdate": "state_update", "state": state, "background": []})
}

/// Reads until a turn state arrives, and returns it.
async fn next_state(app: &mut Link) -> Value {
    loop {
        let message = next(app).await;
        let update = &message["params"]["update"];
        if update["sessionUpdate"] == "state_update" {
            return update.clone();
        }
    }
}

/// Sends a message in `session` and plays the adapter's part until it has said the turn
/// runs. Returns the state the app is told.
async fn prompted(app: &mut Link, adapter: &mut Link, id: u64, session: &str) -> Value {
    let prompt = json!({"sessionId": session, "prompt": [{"type": "text", "text": "go"}]});
    ask(app, id, "session/prompt", prompt).await;
    let asked = loop {
        let message = next(adapter).await;
        if message["method"] == "session/prompt" {
            break message;
        }
        // Waking the session, for a new adapter.
        answer(adapter, &message, json!({})).await;
    };
    answer(adapter, &asked, json!({"messageId": "u"})).await;
    update(adapter, session, state("running")).await;
    next_state(app).await
}

/// Codex asks a question of the kind it does not stop for. Returns the request as the
/// app got it.
async fn questioned(app: &mut Link, adapter: &Link, session: &str) -> Value {
    let question = json!({"jsonrpc": "2.0", "id": 31, "method": "elicitation/create",
        "params": {"sessionId": session, "mode": "form", "message": "Which one?",
            "requestedSchema": {"type": "object", "properties": {}},
            "_meta": {"codex": {"delivery": "async"}}}});
    adapter.tx.send(question).await.unwrap();
    // The addon's part: the turn waits for the user while the form is open.
    assert_eq!(next_state(app).await["state"], "requires_action");
    loop {
        let message = next(app).await;
        if message["method"] == "elicitation/create" {
            return message;
        }
    }
}

/// `codex.question-needs-you` keeps, per session, the forms that are open, and says
/// `requires_action` for as long as one is. An adapter that stops takes its questions with
/// it. If the addon were not told (it knows the agent by its adapter's name, which the
/// daemon has to keep until the hooks have run), the next turn of the session would read
/// as waiting for an answer nobody was asked for.
#[tokio::test]
async fn a_codex_adapter_that_stops_with_a_question_open_leaves_the_next_turn_alone() {
    let (server, mut app, mut adapters) = daemon();
    ask(&app, 1, "session/new", json!({"cwd": "/work"})).await;
    let mut adapter = started(&mut adapters).await;
    let new = next(&mut adapter).await;
    answer(&adapter, &new, json!({"sessionId": "s1"})).await;
    response(&mut app, 1).await;

    assert_eq!(
        prompted(&mut app, &mut adapter, 2, "s1").await["state"],
        "running"
    );
    questioned(&mut app, &adapter, "s1").await;

    // The adapter stops in the middle of the turn. The daemon closes the turn itself.
    drop(adapter);
    let closed = next_state(&mut app).await;
    assert_eq!(
        (&closed["state"], &closed["stopReason"]),
        (&json!("idle"), &json!("cancelled"))
    );

    // The next message starts the adapter again, and its turn runs: no form is open.
    let prompt = json!({"sessionId": "s1", "prompt": [{"type": "text", "text": "again"}]});
    ask(&app, 3, "session/prompt", prompt).await;
    let mut adapter = started(&mut adapters).await;
    let resume = next(&mut adapter).await;
    assert_eq!(resume["method"], "session/resume");
    answer(&adapter, &resume, json!({})).await;
    let asked = next(&mut adapter).await;
    assert_eq!(asked["method"], "session/prompt");
    answer(&adapter, &asked, json!({"messageId": "u2"})).await;
    update(&adapter, "s1", state("running")).await;
    assert_eq!(next_state(&mut app).await["state"], "running");
    // And a question in it makes it wait, as in any turn.
    questioned(&mut app, &adapter, "s1").await;
    server.shutdown().await;
}

/// A session that is deleted with a question open takes the question with it. Harnesses
/// name their sessions, so the same id can come again: a session made under it starts with
/// nothing of the one before.
#[tokio::test]
async fn a_deleted_session_leaves_nothing_for_a_session_that_gets_its_id() {
    let (server, mut app, mut adapters) = daemon();
    ask(&app, 1, "session/new", json!({"cwd": "/work"})).await;
    let mut adapter = started(&mut adapters).await;
    let new = next(&mut adapter).await;
    answer(&adapter, &new, json!({"sessionId": "s1"})).await;
    response(&mut app, 1).await;
    assert_eq!(
        prompted(&mut app, &mut adapter, 2, "s1").await["state"],
        "running"
    );
    questioned(&mut app, &adapter, "s1").await;

    ask(&app, 3, "session/delete", json!({"sessionId": "s1"})).await;
    let delete = loop {
        let message = next(&mut adapter).await;
        if message["method"] == "session/delete" {
            break message;
        }
    };
    answer(&adapter, &delete, json!({})).await;
    let (deleted, _) = response(&mut app, 3).await;
    assert_eq!(deleted["result"], json!({}), "{deleted}");

    ask(&app, 4, "session/new", json!({"cwd": "/work"})).await;
    let new = loop {
        let message = next(&mut adapter).await;
        if message["method"] == "session/new" {
            break message;
        }
    };
    answer(&adapter, &new, json!({"sessionId": "s1"})).await;
    response(&mut app, 4).await;
    assert_eq!(
        prompted(&mut app, &mut adapter, 5, "s1").await["state"],
        "running"
    );
    server.shutdown().await;
}

/// What an app does that sends a message and then waits for `idle`: by the time it is
/// answered, the session has to read `running`. The adapter here answers first, as most do,
/// and a short turn is over before the daemon has looked at anything else.
#[tokio::test]
async fn a_prompt_is_answered_between_the_turns_start_and_its_end() {
    let (server, mut app, mut adapters) = daemon();
    ask(&app, 1, "session/new", json!({"cwd": "/work"})).await;
    let mut adapter = started(&mut adapters).await;
    let new = next(&mut adapter).await;
    answer(&adapter, &new, json!({"sessionId": "s1"})).await;
    response(&mut app, 1).await;

    for id in [2, 3] {
        let prompt = json!({"sessionId": "s1", "prompt": [{"type": "text", "text": "go"}]});
        ask(&app, id, "session/prompt", prompt).await;
        let asked = next(&mut adapter).await;
        answer(&adapter, &asked, json!({"messageId": "u"})).await;
        update(&adapter, "s1", state("running")).await;
        let idle = json!({"sessionUpdate": "state_update", "state": "idle",
            "stopReason": "end_turn", "background": []});
        update(&adapter, "s1", idle).await;

        let (_, before) = response(&mut app, id).await;
        let states: Vec<&Value> = before
            .iter()
            .map(|message| &message["params"]["update"]["state"])
            .filter(|state| !state.is_null())
            .collect();
        assert_eq!(states, ["running"], "what came before the answer");
        assert_eq!(next_state(&mut app).await["state"], "idle");
    }
    server.shutdown().await;
}
