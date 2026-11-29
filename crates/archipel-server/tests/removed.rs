//! A session the daemon drops: whoever waited on it is told, and so is every addon.

mod common;

use archipel_core::{
    log::Record,
    store::{MemoryStore, SessionRecord, Store},
};
use archipel_schema::ext;
use archipel_server::{
    Addon, Server,
    addon::{Agent, Cx, Info, Keep, Kind, Outcome, RemovedSession, Request, Update, Verdict},
};
use archipel_transport::Link;
use common::{agent, answer, ask, next, response, started, update};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::mpsc;

type Trace = Arc<Mutex<Vec<String>>>;

/// Notes when it is told that a session is gone. It asks the user something when a prompt
/// says `ask`, and holds an update of the kind `held`.
struct Watcher(Trace);

impl Addon for Watcher {
    fn info(&self) -> Info {
        Info {
            id: "test.watcher",
            kind: Kind::Feature,
            summary: "",
            because: "",
            until: "",
            scenario: None,
        }
    }

    /// The hook under test is called whatever this says.
    fn applies(&self, agent: &Agent<'_>) -> bool {
        agent.id == "claude"
    }

    fn request(&mut self, cx: &mut Cx<'_>, request: &mut Request<'_>) -> Verdict {
        if request.method == "session/prompt" && request.params["prompt"][0]["text"] == "ask" {
            let session = request.params["sessionId"].clone();
            cx.ask("elicitation/create", json!({"sessionId": session}));
        }
        Verdict::Pass
    }

    fn update(&mut self, _cx: &mut Cx<'_>, update: &mut Update<'_>) -> Keep {
        if update.update["sessionUpdate"] == "held" {
            return Keep::Hold;
        }
        Keep::Yes
    }

    fn reply(&mut self, _cx: &mut Cx<'_>, _id: u64, outcome: &Outcome) {
        self.0.lock().unwrap().push(format!("reply {outcome:?}"));
    }

    fn session_removed(&mut self, cx: &mut Cx<'_>, session: &RemovedSession<'_>) {
        let known = cx.session(session.session_id).is_some();
        let (id, subagents) = (session.session_id, session.subagents);
        self.0.lock().unwrap().push(format!(
            "removed {id} {subagents:?} {:?} of {} known={known}",
            session.why, session.agent.id
        ));
    }
}

/// Waits until the addon has noted `lines` things, and returns them.
async fn noted(trace: &Trace, lines: usize) -> Vec<String> {
    for _ in 0..1000 {
        let now = trace.lock().unwrap().clone();
        if now.len() >= lines {
            return now;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("the addon was not told: {:?}", trace.lock().unwrap());
}

/// A daemon with the agents `claude` and `other`, a session `s1` on `agent`, and the addon.
async fn daemon(
    agent_id: &str,
    store: MemoryStore,
) -> (archipel_server::Handle, Link, Link, Trace) {
    let (launched, mut adapters) = mpsc::unbounded_channel();
    let trace = Trace::default();
    let server = Server::builder()
        .agent(agent("claude", None, launched.clone()))
        .agent(agent("other", None, launched))
        .store(store)
        .addon(Watcher(trace.clone()))
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    let new = json!({"cwd": "/work", "_meta": {"archipel": {"agentId": agent_id}}});
    ask(&app, 1, "session/new", new).await;
    let mut adapter = started(&mut adapters).await;
    let new = next(&mut adapter).await;
    answer(&adapter, &new, json!({"sessionId": "s1"})).await;
    response(&mut app, 1).await;
    (server, app, adapter, trace)
}

async fn a_deleted_session_ends_what_waited_on_it_and_every_addon_is_told() {
    // On an agent the addon does not apply to: it is told all the same.
    for agent_id in ["claude", "other"] {
        let (server, mut app, mut adapter, trace) = daemon(agent_id, MemoryStore::default()).await;
        let child =
            json!({"sessionUpdate": "subagent_update", "sessionId": "c1", "title": "helper"});
        update(&adapter, "s1", child).await;
        let mut lines = 1;
        if agent_id == "claude" {
            // The addon holds an update of the session and has a question open in it.
            update(&adapter, "s1", json!({"sessionUpdate": "held"})).await;
            let prompt = json!({"sessionId": "s1", "prompt": [{"type": "text", "text": "ask"}]});
            ask(&app, 2, "session/prompt", prompt).await;
            let asked = next(&mut adapter).await;
            answer(&adapter, &asked, json!({"messageId": "m1"})).await;
            response(&mut app, 2).await;
            lines = 2;
        }

        ask(&app, 3, "session/delete", json!({"sessionId": "s1"})).await;
        let asked = next(&mut adapter).await;
        assert_eq!(asked["method"], "session/delete");
        answer(&adapter, &asked, json!({})).await;
        let (deleted, _) = response(&mut app, 3).await;
        assert_eq!(deleted["result"], json!({}));

        let told = noted(&trace, lines).await;
        let removed = format!(r#"removed s1 ["c1"] Deleted of {agent_id} known=false"#);
        if agent_id == "claude" {
            // Its question first, answered as cancelled: nobody can answer it any more.
            let cancelled = Outcome::Result(json!({"action": "cancel"}));
            assert_eq!(told, [format!("reply {cancelled:?}"), removed]);
        } else {
            assert_eq!(told, [removed]);
        }
        // The daemon is none the worse: a new session works.
        ask(&app, 4, "session/new", json!({"cwd": "/work"})).await;
        server.shutdown().await;
    }
}

async fn a_pruned_session_is_made_known_to_the_addons() {
    let mut store = MemoryStore::default();
    let record = SessionRecord {
        session_id: "old".into(),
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
    let update = json!({"sessionUpdate": "agent_message_chunk", "messageId": "m", "content": {"type": "text", "text": "x"}});
    store
        .append("old", "old", &Record::Update { update }, 1)
        .unwrap();
    let (launched, _adapters) = mpsc::unbounded_channel();
    let trace = Trace::default();
    let server = Server::builder()
        .agent(agent("claude", None, launched))
        .store(store)
        .retention(Duration::from_secs(60))
        .addon(Watcher(trace.clone()))
        .start();
    let told = noted(&trace, 1).await;
    assert_eq!(told, ["removed old [] Pruned of claude known=false"]);
    server.shutdown().await;
}

/// The adapter's answer to the next request, which must be `method`: an error.
async fn refuse(adapter: &mut Link, method: &str) -> Value {
    let asked = next(adapter).await;
    assert_eq!(asked["method"], method);
    let refusal =
        json!({"jsonrpc": "2.0", "id": asked["id"], "error": {"code": -32000, "message": "no"}});
    adapter.tx.send(refusal).await.unwrap();
    asked
}

async fn a_session_that_could_not_be_loaded_from_its_harness_is_dropped_for_all_to_know() {
    let (server, mut app, mut adapter, trace) = daemon("claude", MemoryStore::default()).await;
    let (mut other, theirs) = Link::pair();
    server.connect(theirs);

    // A session of the harness's own, whose history the adapter then fails to give.
    ask(&app, 2, ext::METHOD_SESSIONS_LIST, json!({})).await;
    let listing = next(&mut adapter).await;
    let sessions = json!({"sessions": [{"sessionId": "h1", "cwd": "/work", "title": "theirs"}]});
    answer(&adapter, &listing, sessions).await;
    response(&mut app, 2).await;
    for id in [3, 4] {
        // The second time shows that the session can still be opened: it is the harness's.
        let attach = json!({"sessionId": "h1"});
        ask(&app, id, ext::METHOD_SESSION_ATTACH, attach).await;
        let resume = refuse(&mut adapter, "session/resume").await;
        assert_eq!(resume["params"]["sessionId"], "h1");
        let (failed, _) = response(&mut app, id).await;
        assert_eq!(failed["error"]["message"], "no");
    }
    let told = noted(&trace, 2).await;
    assert_eq!(told[0], "removed h1 [] Forgotten of claude known=false");
    assert_eq!(told[1], told[0]);

    // A copy the harness made and then cannot replay. The app that asked was given its id,
    // so every app is told that it is gone again.
    while other.rx.try_recv().is_ok() {}
    ask(&app, 5, "session/fork", json!({"sessionId": "s1"})).await;
    let fork = next(&mut adapter).await;
    assert_eq!(fork["method"], "session/fork");
    answer(&adapter, &fork, json!({"sessionId": "f1"})).await;
    let (forked, _) = response(&mut app, 5).await;
    assert_eq!(forked["result"]["sessionId"], "f1");
    refuse(&mut adapter, "session/resume").await;
    for app in [&mut app, &mut other] {
        let gone = loop {
            let message = next(app).await;
            if message["method"] == ext::NOTIFICATION_SESSIONS_REMOVED {
                break message;
            }
        };
        assert_eq!(gone["params"], json!({"sessionId": "f1"}));
    }
    let told = noted(&trace, 3).await;
    assert_eq!(told[2], "removed f1 [] Forgotten of claude known=false");
    server.shutdown().await;
}

common::on_both_runtimes!(
    a_deleted_session_ends_what_waited_on_it_and_every_addon_is_told,
    a_pruned_session_is_made_known_to_the_addons,
    a_session_that_could_not_be_loaded_from_its_harness_is_dropped_for_all_to_know,
);
