//! An adapter whose ACP version is not known: asked, then passed through (v2) or translated (v1).
//!
//! The v1 adapters here are `pi-acp`, replayed from its recordings without the Pi profile,
//! Antigravity's `agy acp` and OpenCode's `opencode acp`, so what is checked is the translation
//! every v1 adapter gets.
//!
//! The v2 conversations made from Antigravity's and OpenCode's are stored in
//! `dev/testdata/transcripts/antigravity-v2` and `opencode-v2`, where the core's tests treat them
//! like any other recording. Set `UPDATE_VECTORS=1` to rewrite them.

mod common;

use archipel_agents::{Fake, Launcher, Running, v1::Acp};
use archipel_core::{state::Direction, transcript::Transcript};
use archipel_transport::Link;
use common::{Daemon, play, recordings, testdata};
use serde_json::{Value, json};
use std::{
    fs, io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

fn acp(adapter: impl Launcher + 'static) -> Acp {
    let counter = AtomicUsize::new(0);
    Acp {
        adapter: Arc::new(adapter),
        protocol: None,
        ids: Arc::new(move || format!("m{}", counter.fetch_add(1, Ordering::SeqCst) + 1)),
    }
}

async fn next(link: &mut Link) -> Option<Value> {
    tokio::time::timeout(Duration::from_secs(10), link.rx.recv())
        .await
        .expect("something is said within 10 seconds")
}

/// An adapter written out by hand: the test holds its end of the link.
struct ByHand(Mutex<Option<Link>>);

fn by_hand() -> (ByHand, Link) {
    let (ours, theirs) = Link::pair();
    (ByHand(Mutex::new(Some(theirs))), ours)
}

impl Launcher for ByHand {
    fn launch(&self) -> io::Result<Running> {
        Ok(Running {
            link: self.0.lock().unwrap().take().expect("started once"),
            guard: None,
        })
    }
}

#[tokio::test]
async fn a_v1_adapter_is_translated_without_being_told_so() {
    let rewrite = std::env::var_os("UPDATE_VECTORS").is_some();
    let mut stale = Vec::new();
    // Pi's translations are not stored: the Pi profile makes its v2 sessions.
    let all = recordings("pi-v1", 12)
        .into_iter()
        .map(|recording| (None, recording))
        .chain(
            recordings("antigravity-v1", 14)
                .into_iter()
                .map(|recording| (Some("antigravity-v2"), recording)),
        )
        .chain(
            recordings("opencode-v1", 14)
                .into_iter()
                .map(|recording| (Some("opencode-v2"), recording)),
        );
    for (stored, (name, recording)) in all {
        let fake = Fake {
            transcript: recording.clone(),
            speed: 0.0,
        };
        let mut daemon = Daemon::new(acp(fake).launch().unwrap().link);
        // `play` greets in v2 and checks that the answer is in v2.
        play(&mut daemon, &recording, false).await;

        // Only ACP's own updates: an adapter's notifications of its own (OpenCode's
        // `opencode/session/child_update`) pass as they are.
        let updates: Vec<&Value> = daemon
            .received
            .iter()
            .filter(|message| message["method"] == "session/update")
            .map(|message| &message["params"]["update"])
            .filter(|update| update["sessionUpdate"].is_string())
            .collect();
        let kinds: Vec<&str> = updates
            .iter()
            .filter_map(|update| update["sessionUpdate"].as_str())
            .collect();
        for dropped in ["tool_call", "current_mode_update"] {
            assert!(
                !kinds.contains(&dropped),
                "{name}: a v1 `{dropped}` got through"
            );
        }
        let prompts = kinds.iter().filter(|kind| **kind == "user_message").count();
        assert_eq!(prompts, recording.header.prompts.len(), "{name}");
        let states: Vec<&str> = updates
            .iter()
            .filter(|update| update["sessionUpdate"] == "state_update")
            .filter_map(|update| update["state"].as_str())
            .collect();
        assert_eq!(states.last(), Some(&"idle"), "{name}: {states:?}");
        assert!(states.contains(&"running"), "{name}: {states:?}");
        for update in &updates {
            if update["sessionUpdate"]
                .as_str()
                .is_some_and(|kind| kind.ends_with("_chunk"))
                && update.get("terminalId").is_none()
            {
                assert!(
                    update["messageId"].is_string(),
                    "{name}: a chunk without an id: {update}"
                );
            }
            assert!(update.pointer("/_meta/terminal_output").is_none(), "{name}");
            for option in update["configOptions"].as_array().into_iter().flatten() {
                assert!(option["configId"].is_string(), "{name}: {option}");
            }
            for block in update["content"].as_array().into_iter().flatten() {
                if block["type"] == "diff" {
                    assert!(block["patch"]["text"].is_string(), "{name}: {block}");
                }
            }
        }
        // Whatever the adapter asked, an approval say, arrived in the v2 shape.
        for message in &daemon.received {
            if message["method"] == "session/request_permission" {
                let params = &message["params"];
                assert!(
                    params["subject"]["toolCall"].is_object(),
                    "{name}: {params}"
                );
                assert!(params.get("toolCall").is_none(), "{name}: {params}");
                // And its tool call is translated as one that comes as an update is.
                let asked = &params["subject"]["toolCall"];
                assert!(asked.get("sessionUpdate").is_none(), "{name}: {asked}");
                for block in asked["content"].as_array().into_iter().flatten() {
                    if block["type"] == "diff" {
                        assert!(block["patch"]["text"].is_string(), "{name}: {block}");
                    }
                }
            }
        }
        let Some(folder) = stored else {
            continue;
        };
        let path = testdata().join(format!("transcripts/{folder}/{name}.ndjson"));
        let produced = daemon.transcript(&recording, "archipel's v1 translation");
        if rewrite {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, &produced).unwrap();
        } else if fs::read_to_string(&path).ok().as_deref() != Some(produced.as_str()) {
            stale.push(format!("{folder}/{name}"));
        }
    }
    assert!(
        stale.is_empty(),
        "the translation of {stale:?} differs from what dev/testdata/transcripts holds; run with UPDATE_VECTORS=1 and review the diff"
    );
}

#[tokio::test]
async fn a_v2_adapter_is_left_alone() {
    let path = testdata().join("transcripts/claude-v2/approval_command.ndjson");
    let recording = Transcript::parse(&fs::read_to_string(path).unwrap()).unwrap();
    let fake = Fake {
        transcript: recording.clone(),
        speed: 0.0,
    };
    let mut link = acp(fake).launch().unwrap().link;
    // Say what the recorded client said, and expect what the recorded adapter said, to the letter.
    for frame in &recording.frames {
        match frame.dir {
            Direction::Out => link.tx.send(frame.m.clone()).await.unwrap(),
            Direction::In => assert_eq!(next(&mut link).await.as_ref(), Some(&frame.m)),
        }
    }
}

#[tokio::test]
async fn an_adapter_that_refuses_the_v2_greeting_is_greeted_again_in_v1() {
    let (adapter, mut theirs) = by_hand();
    let mut daemon = acp(adapter).launch().unwrap().link;
    let hello = json!({"jsonrpc": "2.0", "id": "hi", "method": "initialize", "params": {"protocolVersion": 2, "info": {"name": "test"}}});
    daemon.tx.send(hello.clone()).await.unwrap();

    let mut either_way = hello.clone();
    either_way["params"]["clientCapabilities"] =
        json!({"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false});
    assert_eq!(
        next(&mut theirs).await,
        Some(either_way),
        "first as the daemon said it, readable in v1 too"
    );
    let refusal = json!({"jsonrpc": "2.0", "id": "hi", "error": {"code": -32602, "message": "clientCapabilities: required"}});
    theirs.tx.send(refusal).await.unwrap();
    let again = next(&mut theirs).await.unwrap();
    assert_eq!(again["params"]["protocolVersion"], json!(1));
    assert_eq!(
        again["params"]["clientCapabilities"]["terminal"],
        json!(false)
    );
    let welcome = json!({"protocolVersion": 1, "agentInfo": {"name": "old", "version": "3"}, "agentCapabilities": {"loadSession": true}});
    theirs
        .tx
        .send(json!({"jsonrpc": "2.0", "id": again["id"], "result": welcome}))
        .await
        .unwrap();

    let answer = next(&mut daemon).await.unwrap();
    assert_eq!(answer["id"], json!("hi"));
    assert_eq!(answer["result"]["protocolVersion"], json!(2));
    assert_eq!(answer["result"]["info"]["name"], json!("old"));

    // From here on it is translated: a prompt is answered at once.
    let prompt = json!({"sessionId": "s", "prompt": [{"type": "text", "text": "hello"}]});
    daemon
        .tx
        .send(json!({"jsonrpc": "2.0", "id": 2, "method": "session/prompt", "params": prompt}))
        .await
        .unwrap();
    assert_eq!(
        next(&mut daemon).await.unwrap()["result"]["messageId"],
        json!("m1")
    );
    let asked = next(&mut theirs).await.unwrap();
    assert_eq!(asked["method"], json!("session/prompt"));

    // A session that is not up is reopened with `session/load`, and its replay is not passed on.
    let resume = json!({"jsonrpc": "2.0", "id": 3, "method": "session/resume", "params": {"sessionId": "old-one", "cwd": "/work"}});
    daemon.tx.send(resume).await.unwrap();
    let load = next(&mut theirs).await.unwrap();
    assert_eq!(load["method"], json!("session/load"));
    let replayed = json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "old-one", "update": {
        "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "from before"},
    }}});
    theirs.tx.send(replayed).await.unwrap();
    theirs
        .tx
        .send(json!({"jsonrpc": "2.0", "id": load["id"], "result": {}}))
        .await
        .unwrap();
    // The first turn's user message and running state, then the resume: idle and its answer.
    let mut seen = Vec::new();
    loop {
        let message = next(&mut daemon).await.unwrap();
        if message["id"] == json!(3) {
            break;
        }
        seen.push(message["params"]["update"]["sessionUpdate"].clone());
        assert_ne!(
            message["params"]["update"]["content"]["text"],
            json!("from before")
        );
    }
    assert_eq!(
        seen,
        [
            json!("user_message"),
            json!("state_update"),
            json!("state_update")
        ]
    );
}

#[tokio::test]
async fn an_adapter_said_to_speak_v1_is_greeted_in_v1() {
    let (adapter, mut theirs) = by_hand();
    let mut acp = acp(adapter);
    acp.protocol = Some(1);
    let mut daemon = acp.launch().unwrap().link;
    let hello = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 2}});
    daemon.tx.send(hello).await.unwrap();
    let greeting = next(&mut theirs).await.unwrap();
    assert_eq!(greeting["params"]["protocolVersion"], json!(1));
    assert_eq!(greeting["params"]["clientInfo"]["name"], json!("archipel"));

    // An adapter that cannot be greeted either way: the daemon is told why.
    let refusal = json!({"jsonrpc": "2.0", "id": greeting["id"], "error": {"code": -32000, "message": "Authentication required"}});
    theirs.tx.send(refusal).await.unwrap();
    let answer = next(&mut daemon).await.unwrap();
    assert_eq!(answer["id"], json!(1));
    assert_eq!(answer["error"]["message"], json!("Authentication required"));
}

#[tokio::test]
async fn a_v1_adapter_is_offered_forms_and_asks_with_them() {
    let offered = json!({"elicitation": {"form": {}}, "_meta": {"x/flag": true}});
    for protocol in [None, Some(1)] {
        let (adapter, mut theirs) = by_hand();
        let mut acp = acp(adapter);
        acp.protocol = protocol;
        let mut daemon = acp.launch().unwrap().link;
        let hello = json!({"jsonrpc": "2.0", "id": 0, "method": "initialize",
                           "params": {"protocolVersion": 2, "capabilities": offered}});
        daemon.tx.send(hello).await.unwrap();
        let greeting = next(&mut theirs).await.unwrap();
        // Where a v1 adapter reads them, whichever version it is greeted in.
        let v1 = &greeting["params"]["clientCapabilities"];
        assert_eq!(v1["elicitation"], offered["elicitation"], "{protocol:?}");
        assert_eq!(v1["_meta"], offered["_meta"], "{protocol:?}");
        assert_eq!(v1["terminal"], json!(false), "{protocol:?}");
        if protocol.is_none() {
            assert_eq!(
                greeting["params"]["capabilities"], offered,
                "and as v2 has them"
            );
        }
        let welcome = json!({"protocolVersion": 1, "agentCapabilities": {}});
        theirs
            .tx
            .send(json!({"jsonrpc": "2.0", "id": greeting["id"], "result": welcome}))
            .await
            .unwrap();
        next(&mut daemon).await.unwrap();

        // The adapter asks with a form: it reaches the daemon, and the answer comes back.
        let form = json!({"mode": "form", "sessionId": "s", "message": "Questions",
                          "requestedSchema": {"type": "object", "properties": {}}});
        theirs
            .tx
            .send(
                json!({"jsonrpc": "2.0", "id": 0, "method": "elicitation/create", "params": form}),
            )
            .await
            .unwrap();
        let asked = next(&mut daemon).await.unwrap();
        assert_eq!(asked["method"], json!("elicitation/create"));
        assert_eq!(asked["params"], form);
        let accepted = json!({"action": "accept", "content": {"q0": "Red"}});
        daemon
            .tx
            .send(json!({"jsonrpc": "2.0", "id": asked["id"], "result": accepted}))
            .await
            .unwrap();
        let answered = next(&mut theirs).await.unwrap();
        assert_eq!(answered["id"], json!(0));
        assert_eq!(answered["result"], accepted);
    }
}

#[tokio::test]
async fn a_turn_waits_for_the_user_while_the_adapter_asks() {
    let (mut daemon, mut theirs, _) =
        greeted(json!({"protocolVersion": 1, "agentCapabilities": {}})).await;
    let prompt = json!({"sessionId": "s", "prompt": [{"type": "text", "text": "go"}]});
    let asked = ask(&mut daemon, &mut theirs, 1, "session/prompt", prompt).await;
    let state = |message: &Value| {
        message["params"]["update"]["state"]
            .as_str()
            .map(str::to_owned)
    };
    let mut states = Vec::new();
    // The answer to the prompt, the user's message, running.
    for _ in 0..3 {
        states.extend(state(&next(&mut daemon).await.unwrap()));
    }
    for (number, method) in [(7, "session/request_permission"), (8, "elicitation/create")] {
        let params = json!({"sessionId": "s", "options": [], "toolCall": {"toolCallId": "t"}});
        theirs
            .tx
            .send(json!({"jsonrpc": "2.0", "id": number, "method": method, "params": params}))
            .await
            .unwrap();
    }
    // Waiting is said once, before the first request reaches the daemon.
    let mut requests = Vec::new();
    while requests.len() < 2 {
        let message = next(&mut daemon).await.unwrap();
        if message["method"] == "session/update" {
            states.extend(state(&message));
        } else {
            assert_eq!(states.last().map(String::as_str), Some("requires_action"));
            requests.push(message);
        }
    }
    // Running again once both are answered, not before.
    for request in &requests {
        daemon
            .tx
            .send(json!({"jsonrpc": "2.0", "id": request["id"], "result": {}}))
            .await
            .unwrap();
        next(&mut theirs).await.unwrap();
    }
    states.extend(state(&next(&mut daemon).await.unwrap()));
    answer(&mut theirs, &asked, json!({"stopReason": "end_turn"})).await;
    states.extend(state(&next(&mut daemon).await.unwrap()));
    assert_eq!(states, ["running", "requires_action", "running", "idle"]);
}

#[tokio::test]
async fn when_the_adapter_goes_away_so_does_the_link() {
    for version in [1, 2] {
        let (adapter, mut theirs) = by_hand();
        let mut daemon = acp(adapter).launch().unwrap().link;
        let hello = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 2}});
        daemon.tx.send(hello).await.unwrap();
        let greeting = next(&mut theirs).await.unwrap();
        let welcome =
            json!({"jsonrpc": "2.0", "id": greeting["id"], "result": {"protocolVersion": version}});
        theirs.tx.send(welcome).await.unwrap();
        assert_eq!(
            next(&mut daemon).await.unwrap()["result"]["protocolVersion"],
            json!(2)
        );
        drop(theirs);
        assert_eq!(next(&mut daemon).await, None, "v{version}");
    }
}

/// A v1 adapter held by the test, already greeted. Returns the daemon's end, the adapter's
/// end, and the answer the daemon got.
async fn greeted(welcome: Value) -> (Link, Link, Value) {
    let (adapter, mut theirs) = by_hand();
    let mut daemon = acp(adapter).launch().unwrap().link;
    let hello = json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {"protocolVersion": 2}});
    daemon.tx.send(hello).await.unwrap();
    let greeting = next(&mut theirs).await.unwrap();
    theirs
        .tx
        .send(json!({"jsonrpc": "2.0", "id": greeting["id"], "result": welcome}))
        .await
        .unwrap();
    let answer = next(&mut daemon).await.unwrap();
    (daemon, theirs, answer["result"].clone())
}

/// Sends a request as the daemon and returns what the adapter is asked.
async fn ask(daemon: &mut Link, theirs: &mut Link, id: u64, method: &str, params: Value) -> Value {
    daemon
        .tx
        .send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
        .await
        .unwrap();
    next(theirs).await.unwrap()
}

async fn answer(theirs: &mut Link, asked: &Value, outcome: Value) {
    let mut message = json!({"jsonrpc": "2.0", "id": asked["id"]});
    let key = if outcome.get("code").is_some() {
        "error"
    } else {
        "result"
    };
    message[key] = outcome;
    theirs.tx.send(message).await.unwrap();
}

#[tokio::test]
async fn what_a_v1_adapter_can_do_is_said_in_v2_terms() {
    // What `agy acp` 1.5.18 answers, without what is said twice.
    let welcome = json!({
        "protocolVersion": 1,
        "agentInfo": {"name": "Antigravity ACP Server", "version": "1.5.18"},
        "agentCapabilities": {
            "loadSession": true,
            "promptCapabilities": {"image": true, "audio": false, "embeddedContext": true},
            "sessionCapabilities": {"resume": {}, "close": {}, "load": {}, "list": {}, "additionalDirectories": {}},
            "auth": {"logout": {}},
        },
        "authMethods": [
            {"id": "oauth-personal", "name": "Log in with Google", "description": "Log in with your Google account"},
            {"id": "login", "name": "In a terminal", "type": "terminal", "args": ["--login"]},
        ],
    });
    let (_daemon, _theirs, said) = greeted(welcome).await;
    assert_eq!(
        said,
        json!({
            "protocolVersion": 2,
            "info": {"name": "Antigravity ACP Server", "version": "1.5.18"},
            "capabilities": {
                "session": {
                    "prompt": {"image": {}, "embeddedContext": {}},
                    "mcp": {"stdio": {}},
                    "additionalDirectories": {},
                    "options": {},
                },
                "auth": {"status": {}},
            },
            "authMethods": [
                {"methodId": "oauth-personal", "name": "Log in with Google", "description": "Log in with your Google account", "type": "agent"},
                {"methodId": "login", "name": "In a terminal", "type": "terminal", "args": ["--login"]},
            ],
        })
    );
}

#[tokio::test]
async fn modes_are_a_setting_unless_the_adapter_has_one_for_them() {
    let modes = json!({"currentModeId": "ask", "availableModes": [
        {"id": "ask", "name": "Ask", "description": "Ask first"},
        {"id": "code", "name": "Code"},
    ]});
    let model = json!({"id": "model", "name": "Model", "type": "select", "currentValue": "a", "options": []});
    let model_v2 = json!({"name": "Model", "type": "select", "currentValue": "a", "options": [], "configId": "model"});
    let mode_v2 = |current: &str| {
        json!({"configId": "mode", "name": "Mode", "category": "mode", "type": "select", "currentValue": current, "options": [
            {"value": "ask", "name": "Ask", "description": "Ask first"},
            {"value": "code", "name": "Code"},
        ]})
    };

    // Modes only: they are offered as the `mode` option.
    let (mut daemon, mut theirs, _) = greeted(json!({"protocolVersion": 1})).await;
    let asked = ask(
        &mut daemon,
        &mut theirs,
        1,
        "session/new",
        json!({"cwd": "/work"}),
    )
    .await;
    answer(
        &mut theirs,
        &asked,
        json!({"sessionId": "s", "modes": modes, "configOptions": [model]}),
    )
    .await;
    let made = next(&mut daemon).await.unwrap();
    assert_eq!(
        made["result"]["configOptions"],
        json!([model_v2, mode_v2("ask")])
    );

    // Setting it is `session/set_mode`.
    let set = json!({"sessionId": "s", "configId": "mode", "type": "id", "value": "code"});
    let asked = ask(
        &mut daemon,
        &mut theirs,
        2,
        "session/set_config_option",
        set,
    )
    .await;
    assert_eq!(asked["method"], json!("session/set_mode"));
    assert_eq!(asked["params"], json!({"sessionId": "s", "modeId": "code"}));
    answer(&mut theirs, &asked, json!({})).await;
    let done = next(&mut daemon).await.unwrap();
    assert_eq!(
        done["result"]["configOptions"],
        json!([model_v2, mode_v2("code")])
    );

    // Another setting is set as itself.
    let set = json!({"sessionId": "s", "configId": "model", "type": "id", "value": "b"});
    let asked = ask(
        &mut daemon,
        &mut theirs,
        3,
        "session/set_config_option",
        set,
    )
    .await;
    assert_eq!(asked["method"], json!("session/set_config_option"));
    assert_eq!(
        asked["params"],
        json!({"sessionId": "s", "configId": "model", "value": "b"})
    );
    answer(&mut theirs, &asked, json!({"configOptions": [model]})).await;
    assert_eq!(
        next(&mut daemon).await.unwrap()["result"]["configOptions"],
        json!([model_v2, mode_v2("code")])
    );

    // The adapter changes the mode itself: the option changes.
    let changed = json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s", "update": {
        "sessionUpdate": "current_mode_update", "currentModeId": "ask",
    }}});
    theirs.tx.send(changed.clone()).await.unwrap();
    let update = next(&mut daemon).await.unwrap()["params"]["update"].clone();
    assert_eq!(update["sessionUpdate"], json!("config_option_update"));
    assert_eq!(update["configOptions"], json!([model_v2, mode_v2("ask")]));

    // An adapter with a mode option of its own, as `agy acp` has: nothing is added, the
    // option is set as any other, and what it says about modes besides is not said twice.
    let own = json!({"id": "mode", "name": "Mode", "category": "mode", "type": "select", "currentValue": "ask", "options": []});
    let (mut daemon, mut theirs, _) = greeted(json!({"protocolVersion": 1})).await;
    let asked = ask(
        &mut daemon,
        &mut theirs,
        1,
        "session/new",
        json!({"cwd": "/work"}),
    )
    .await;
    answer(
        &mut theirs,
        &asked,
        json!({"sessionId": "s", "modes": modes, "configOptions": [own]}),
    )
    .await;
    let made = next(&mut daemon).await.unwrap();
    assert_eq!(made["result"]["configOptions"].as_array().unwrap().len(), 1);
    let set = json!({"sessionId": "s", "configId": "mode", "type": "id", "value": "code"});
    let asked = ask(
        &mut daemon,
        &mut theirs,
        2,
        "session/set_config_option",
        set,
    )
    .await;
    assert_eq!(asked["method"], json!("session/set_config_option"));
    answer(&mut theirs, &asked, json!({"configOptions": [own]})).await;
    assert_eq!(next(&mut daemon).await.unwrap()["id"], json!(2));
    theirs.tx.send(changed).await.unwrap();
    let asked = ask(
        &mut daemon,
        &mut theirs,
        3,
        "session/close",
        json!({"sessionId": "s"}),
    )
    .await;
    // The next thing the daemon hears is not about modes.
    assert_eq!(asked["method"], json!("session/close"));
    answer(&mut theirs, &asked, json!({})).await;
    assert_eq!(next(&mut daemon).await.unwrap()["id"], json!(3));
}

/// `agy acp` reopens a session on its default model, whatever was chosen in it. The daemon's
/// `acp.restore-settings` sends what was chosen with the `session/resume`; v1 has no place
/// for that, so the translation sets each one once the session is up.
#[tokio::test]
async fn settings_sent_with_a_session_are_set_once_it_is_up() {
    let option = |id: &str, current: &str| json!({"id": id, "name": id, "type": "select", "currentValue": current, "options": []});
    let (mut daemon, mut theirs, welcome) = greeted(json!({
        "protocolVersion": 1,
        "agentCapabilities": {"sessionCapabilities": {"resume": {}}},
    }))
    .await;
    assert_eq!(welcome["capabilities"]["session"]["options"], json!({}));

    // Nothing is known of the settings before the first session.
    let none =
        json!({"jsonrpc": "2.0", "id": 1, "method": "session/options", "params": {"cwd": "/work"}});
    daemon.tx.send(none).await.unwrap();
    assert_eq!(
        next(&mut daemon).await.unwrap()["error"]["code"],
        json!(-32603),
        "which is not the same as having no settings"
    );

    let sent = json!({"sessionId": "s", "cwd": "/work", "configOptions": [
        {"configId": "model", "type": "id", "value": "small"},
        {"configId": "effort", "type": "id", "value": "high"},
        {"configId": "gone", "type": "id", "value": "x"},
        {"configId": "speed", "type": "id", "value": "slow"},
    ]});
    let asked = ask(&mut daemon, &mut theirs, 2, "session/resume", sent).await;
    assert_eq!(asked["method"], json!("session/resume"));
    assert_eq!(
        asked["params"],
        json!({"sessionId": "s", "cwd": "/work", "mcpServers": []}),
        "v1 has no settings on a resume"
    );
    let defaults = json!([
        option("model", "big"),
        option("effort", "high"),
        option("speed", "fast")
    ]);
    answer(&mut theirs, &asked, json!({"configOptions": defaults})).await;

    // The model first, as sent. The effort is already as asked, and `gone` is no option.
    let model = next(&mut theirs).await.unwrap();
    assert_eq!(model["method"], json!("session/set_config_option"));
    assert_eq!(
        model["params"],
        json!({"sessionId": "s", "configId": "model", "value": "small"})
    );
    // What the adapter says of its settings meanwhile is not passed on: the answer has them.
    let chatter = json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s", "update": {
        "sessionUpdate": "config_option_update", "configOptions": defaults,
    }}});
    theirs.tx.send(chatter).await.unwrap();
    let small = json!([
        option("model", "small"),
        option("effort", "high"),
        option("speed", "fast")
    ]);
    answer(&mut theirs, &model, json!({"configOptions": small})).await;
    // One that the adapter refuses is skipped.
    let speed = next(&mut theirs).await.unwrap();
    assert_eq!(speed["params"]["configId"], json!("speed"));
    answer(
        &mut theirs,
        &speed,
        json!({"code": -32602, "message": "no"}),
    )
    .await;

    let state = next(&mut daemon).await.unwrap();
    assert_eq!(
        state["params"]["update"]["sessionUpdate"],
        json!("state_update")
    );
    let resumed = next(&mut daemon).await.unwrap();
    assert_eq!(resumed["id"], json!(2));
    let current: Vec<&Value> = resumed["result"]["configOptions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|option| &option["currentValue"])
        .collect();
    assert_eq!(current, ["small", "high", "fast"]);

    // An open session is asked about itself.
    let own = json!({"jsonrpc": "2.0", "id": 3, "method": "session/options", "params": {"cwd": "/work", "sessionId": "s"}});
    daemon.tx.send(own).await.unwrap();
    assert_eq!(
        next(&mut daemon).await.unwrap()["result"]["configOptions"][0]["currentValue"],
        json!("small")
    );

    // A new session takes settings too, and what it started with is the answer from then on.
    let sent = json!({"cwd": "/work", "configOptions": [{"configId": "model", "type": "id", "value": "small"}]});
    let asked = ask(&mut daemon, &mut theirs, 4, "session/new", sent).await;
    assert_eq!(asked["params"], json!({"cwd": "/work", "mcpServers": []}));
    answer(
        &mut theirs,
        &asked,
        json!({"sessionId": "t", "configOptions": defaults}),
    )
    .await;
    let model = next(&mut theirs).await.unwrap();
    assert_eq!(model["params"]["sessionId"], json!("t"));
    answer(&mut theirs, &model, json!({"configOptions": small})).await;
    let made = next(&mut daemon).await.unwrap();
    assert_eq!(made["result"]["sessionId"], json!("t"));
    assert_eq!(
        made["result"]["configOptions"][0]["currentValue"],
        json!("small")
    );
    let any =
        json!({"jsonrpc": "2.0", "id": 5, "method": "session/options", "params": {"cwd": "/work"}});
    daemon.tx.send(any).await.unwrap();
    assert_eq!(
        next(&mut daemon).await.unwrap()["result"]["configOptions"][0]["currentValue"],
        json!("big")
    );
}

#[tokio::test]
async fn a_refusal_for_want_of_a_sign_in_is_said_as_the_sign_in_state() {
    let (mut daemon, mut theirs, _) = greeted(json!({"protocolVersion": 1})).await;
    let asked = ask(
        &mut daemon,
        &mut theirs,
        1,
        "session/new",
        json!({"cwd": "/work"}),
    )
    .await;
    answer(
        &mut theirs,
        &asked,
        json!({"code": -32000, "message": "Authentication required"}),
    )
    .await;
    let state = next(&mut daemon).await.unwrap();
    assert_eq!(state["method"], json!("auth/status_update"));
    assert_eq!(state["params"], json!({"state": "unauthenticated"}));
    let refused = next(&mut daemon).await.unwrap();
    assert_eq!(refused["id"], json!(1));
    assert_eq!(
        refused["error"]["message"],
        json!("Authentication required")
    );

    // Refused again: nothing new to say. Then it works: the user has signed in.
    let asked = ask(
        &mut daemon,
        &mut theirs,
        2,
        "session/new",
        json!({"cwd": "/work"}),
    )
    .await;
    answer(
        &mut theirs,
        &asked,
        json!({"code": -32000, "message": "Authentication required"}),
    )
    .await;
    assert_eq!(next(&mut daemon).await.unwrap()["id"], json!(2));
    let asked = ask(
        &mut daemon,
        &mut theirs,
        3,
        "session/new",
        json!({"cwd": "/work"}),
    )
    .await;
    answer(&mut theirs, &asked, json!({"sessionId": "s"})).await;
    let state = next(&mut daemon).await.unwrap();
    assert_eq!(state["params"], json!({"state": "authenticated"}));
    assert_eq!(
        next(&mut daemon).await.unwrap()["result"]["sessionId"],
        json!("s")
    );
}

#[tokio::test]
async fn an_adapter_that_keeps_no_list_of_sessions_has_none() {
    let (mut daemon, _theirs, _) = greeted(json!({"protocolVersion": 1})).await;
    daemon
        .tx
        .send(json!({"jsonrpc": "2.0", "id": 1, "method": "session/list", "params": {}}))
        .await
        .unwrap();
    assert_eq!(
        next(&mut daemon).await.unwrap()["result"],
        json!({"sessions": []})
    );
}

#[test]
fn a_missing_program_is_reported_as_missing() {
    let process = archipel_agents::Process {
        command: "no-such-adapter-anywhere".to_owned(),
        ..Default::default()
    };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _inside = runtime.enter();
    let error = acp(process).launch().err().expect("it cannot start");
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
}

fn chunk(session: &str, text: &str) -> Value {
    json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": session, "update": {
        "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text},
    }}})
}

/// More than the daemon's queue holds, said while the daemon does not read: all of it
/// arrives, in order, and so does the answer that comes after it.
#[tokio::test]
async fn nothing_is_lost_when_the_daemon_is_slow_to_read() {
    const UPDATES: usize = 6000;
    let (mut daemon, mut theirs, _) = greeted(json!({"protocolVersion": 1})).await;
    let asked = ask(
        &mut daemon,
        &mut theirs,
        1,
        "session/new",
        json!({"cwd": "/work"}),
    )
    .await;
    let adapter = tokio::spawn(async move {
        for at in 0..UPDATES {
            theirs.tx.send(chunk("s", &at.to_string())).await.unwrap();
        }
        answer(&mut theirs, &asked, json!({"sessionId": "s"})).await;
        theirs
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    for at in 0..UPDATES {
        let update = next(&mut daemon).await.unwrap();
        assert_eq!(
            update["params"]["update"]["content"]["text"],
            json!(at.to_string())
        );
    }
    assert_eq!(
        next(&mut daemon).await.unwrap()["result"]["sessionId"],
        json!("s")
    );
    let _theirs = adapter.await.unwrap();
}

/// The translator cannot wait for an adapter that does not read. It does not go on as if
/// the messages had arrived either: the link closes, which the daemon reports.
#[tokio::test]
async fn an_adapter_that_takes_nothing_more_is_given_up() {
    let (mut daemon, _theirs, _) = greeted(json!({"protocolVersion": 1})).await;
    for _ in 0..archipel_transport::QUEUE + 10 {
        let cancel =
            json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": "s"}});
        if daemon.tx.send(cancel).await.is_err() {
            break;
        }
    }
    assert_eq!(next(&mut daemon).await, None);
}

#[tokio::test]
async fn a_session_is_up_only_once_the_adapter_has_said_so() {
    let (mut daemon, mut theirs, _) =
        greeted(json!({"protocolVersion": 1, "agentCapabilities": {"loadSession": true}})).await;
    let resume = json!({"sessionId": "s", "cwd": "/work"});
    let refusal = json!({"code": -32000, "message": "Authentication required"});

    // The adapter says something about a session nobody opened. That does not open it.
    theirs.tx.send(chunk("s", "stray")).await.unwrap();
    assert_eq!(
        next(&mut daemon).await.unwrap()["method"],
        json!("session/update")
    );

    // A resume that fails: the session is not up, and the next resume asks the adapter again.
    let asked = ask(
        &mut daemon,
        &mut theirs,
        1,
        "session/resume",
        resume.clone(),
    )
    .await;
    assert_eq!(asked["method"], json!("session/load"));
    answer(&mut theirs, &asked, refusal.clone()).await;
    assert_eq!(
        next(&mut daemon).await.unwrap()["method"],
        json!("auth/status_update")
    );
    assert_eq!(next(&mut daemon).await.unwrap()["error"], refusal);

    // A second resume while one is under way waits for it, and tries itself when that fails.
    let first = ask(
        &mut daemon,
        &mut theirs,
        2,
        "session/resume",
        resume.clone(),
    )
    .await;
    assert_eq!(first["method"], json!("session/load"));
    let again = json!({"jsonrpc": "2.0", "id": 3, "method": "session/resume", "params": resume});
    daemon.tx.send(again).await.unwrap();
    answer(&mut theirs, &first, refusal.clone()).await;
    assert_eq!(next(&mut daemon).await.unwrap()["id"], json!(2));
    let second = next(&mut theirs).await.unwrap();
    assert_eq!(second["method"], json!("session/load"));
    answer(&mut theirs, &second, json!({})).await;
    let mut said = Vec::new();
    loop {
        let message = next(&mut daemon).await.unwrap();
        if message["id"] == json!(3) {
            assert_eq!(message["result"], json!({"configOptions": []}));
            break;
        }
        said.push(message);
    }
    assert_eq!(said[0]["params"], json!({"state": "authenticated"}));
    assert_eq!(said[1]["params"]["update"]["state"], json!("idle"));

    // Now it is up: a resume has nothing to do, and the adapter is not asked.
    let asked = ask(&mut daemon, &mut theirs, 4, "session/close", resume.clone()).await;
    assert_eq!(asked["method"], json!("session/close"));
    daemon
        .tx
        .send(json!({"jsonrpc": "2.0", "id": 5, "method": "session/resume", "params": resume}))
        .await
        .unwrap();
    assert_eq!(
        next(&mut daemon).await.unwrap(),
        json!({"jsonrpc": "2.0", "id": 5, "result": {}})
    );
    answer(&mut theirs, &asked, json!({})).await;
    assert_eq!(next(&mut daemon).await.unwrap()["id"], json!(4));

    // Closed, it is up no more.
    let asked = ask(&mut daemon, &mut theirs, 6, "session/resume", resume).await;
    assert_eq!(asked["method"], json!("session/load"));
}

/// The replay of a reload the daemon did not ask to see is not passed on, but what it says
/// of the settings is not lost: an adapter may say them nowhere else.
#[tokio::test]
async fn settings_said_during_a_hidden_reload_are_taken_in() {
    let (mut daemon, mut theirs, _) =
        greeted(json!({"protocolVersion": 1, "agentCapabilities": {"loadSession": true}})).await;
    let resume = json!({"sessionId": "s", "cwd": "/work"});
    let asked = ask(&mut daemon, &mut theirs, 1, "session/resume", resume).await;
    theirs.tx.send(chunk("s", "from before")).await.unwrap();
    let model = json!({"id": "model", "name": "Model", "type": "select", "currentValue": "b", "options": []});
    let settings = json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s", "update": {
        "sessionUpdate": "config_option_update", "configOptions": [model],
    }}});
    theirs.tx.send(settings).await.unwrap();
    answer(&mut theirs, &asked, json!({})).await;
    let state = next(&mut daemon).await.unwrap();
    assert_eq!(state["params"]["update"]["state"], json!("idle"), "{state}");
    let resumed = next(&mut daemon).await.unwrap();
    assert_eq!(
        resumed["result"]["configOptions"][0]["currentValue"],
        json!("b")
    );
}

#[tokio::test]
async fn the_tool_call_of_a_permission_request_is_translated_like_any_other() {
    let (mut daemon, mut theirs, _) = greeted(json!({"protocolVersion": 1})).await;
    let asked = ask(
        &mut daemon,
        &mut theirs,
        1,
        "session/new",
        json!({"cwd": "/work"}),
    )
    .await;
    answer(&mut theirs, &asked, json!({"sessionId": "s"})).await;
    assert_eq!(next(&mut daemon).await.unwrap()["id"], json!(1));

    let request = json!({"jsonrpc": "2.0", "id": 7, "method": "session/request_permission", "params": {
        "sessionId": "s",
        "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"}],
        "toolCall": {
            "sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Edit a.txt", "kind": "edit",
            "status": "pending",
            "content": [{"type": "diff", "path": "a.txt", "oldText": "one\n", "newText": "two\n"}],
            "_meta": {"terminal_info": {"terminal_id": "term", "cwd": "/work"}},
        },
    }});
    theirs.tx.send(request).await.unwrap();
    // The terminal the tool call names is an item of its own in v2, and comes first.
    let terminal = next(&mut daemon).await.unwrap();
    assert_eq!(
        terminal["params"]["update"],
        json!({"sessionUpdate": "terminal_update", "terminalId": "term", "command": "Edit a.txt", "cwd": "/work"})
    );
    let request = next(&mut daemon).await.unwrap();
    assert_eq!(request["method"], json!("session/request_permission"));
    assert_eq!(request["params"]["title"], json!("Edit a.txt"));
    assert_eq!(
        request["params"]["subject"],
        json!({"type": "tool_call", "toolCall": {
            "toolCallId": "t1", "title": "Edit a.txt", "kind": "edit", "status": "pending",
            "content": [{
                "type": "diff",
                "changes": [{"operation": "modify", "path": "/work/a.txt", "fileType": "text"}],
                "patch": {"format": "git_patch", "text": "diff --git /work/a.txt /work/a.txt\n--- /work/a.txt\n+++ /work/a.txt\n@@ -1 +1 @@\n-one\n+two\n"},
            }],
        }})
    );

    // The answer goes back under the adapter's own id.
    let allowed = json!({"outcome": {"outcome": "selected", "optionId": "allow"}});
    daemon
        .tx
        .send(json!({"jsonrpc": "2.0", "id": request["id"], "result": allowed}))
        .await
        .unwrap();
    assert_eq!(
        next(&mut theirs).await.unwrap(),
        json!({"jsonrpc": "2.0", "id": 7, "result": allowed})
    );
}

#[test]
fn a_new_file_is_said_the_way_git_says_it() {
    let block = json!({"type": "diff", "path": "notes.md", "newText": "hello\n"});
    let diff = archipel_agents::v1::diff(&block, "/work/");
    assert_eq!(diff["changes"][0]["operation"], json!("add"));
    assert_eq!(
        diff["patch"]["text"],
        json!(
            "diff --git /work/notes.md /work/notes.md\nnew file mode 100644\n--- /dev/null\n+++ /work/notes.md\n@@ -0,0 +1 @@\n+hello\n"
        )
    );
}

/// A copy is a session like a new one: its settings come in the v2 shape, and it is up.
#[tokio::test]
async fn a_fork_is_answered_like_a_new_session() {
    let (mut daemon, mut theirs, welcome) = greeted(json!({
        "protocolVersion": 1,
        "agentCapabilities": {"loadSession": true, "sessionCapabilities": {"fork": {}}},
    }))
    .await;
    assert_eq!(welcome["capabilities"]["session"]["fork"], json!({}));
    let fork = json!({"sessionId": "s", "cwd": "/work", "mcpServers": []});
    let asked = ask(&mut daemon, &mut theirs, 1, "session/fork", fork.clone()).await;
    assert_eq!(asked["method"], json!("session/fork"));
    assert_eq!(asked["params"], fork);
    let modes = json!({"currentModeId": "ask", "availableModes": [{"id": "ask", "name": "Ask"}]});
    let model = json!({"id": "model", "name": "Model", "type": "select", "currentValue": "a", "options": []});
    answer(
        &mut theirs,
        &asked,
        json!({"sessionId": "copy", "modes": modes, "configOptions": [model]}),
    )
    .await;
    let forked = next(&mut daemon).await.unwrap();
    assert_eq!(
        forked["result"],
        json!({"sessionId": "copy", "configOptions": [
            {"configId": "model", "name": "Model", "type": "select", "currentValue": "a", "options": []},
            {"configId": "mode", "name": "Mode", "category": "mode", "type": "select", "currentValue": "ask",
             "options": [{"value": "ask", "name": "Ask"}]},
        ]})
    );
    // It is up: a resume that asks for no history has nothing to do.
    let resume = json!({"jsonrpc": "2.0", "id": 2, "method": "session/resume", "params": {"sessionId": "copy", "cwd": "/work"}});
    daemon.tx.send(resume).await.unwrap();
    assert_eq!(next(&mut daemon).await.unwrap()["result"], json!({}));
    // The daemon asks for the copy's history, as it does after every fork: that is a reload.
    let replay = json!({"sessionId": "copy", "cwd": "/work", "replayFrom": {"type": "start"}});
    let asked = ask(&mut daemon, &mut theirs, 3, "session/resume", replay).await;
    assert_eq!(asked["method"], json!("session/load"));
}

/// An adapter that refuses both greetings: what it said to the first is not lost, since
/// what it says to the second may only be that it does not know v1.
#[tokio::test]
async fn an_adapter_that_refuses_both_greetings_is_quoted_on_both() {
    let (adapter, mut theirs) = by_hand();
    let mut daemon = acp(adapter).launch().unwrap().link;
    let hello = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 2}});
    daemon.tx.send(hello).await.unwrap();
    let greeting = next(&mut theirs).await.unwrap();
    let refusal = |message: &str| json!({"jsonrpc": "2.0", "id": greeting["id"], "error": {"code": -32603, "message": message}});
    theirs
        .tx
        .send(refusal("the licence has expired"))
        .await
        .unwrap();
    assert_eq!(
        next(&mut theirs).await.unwrap()["params"]["protocolVersion"],
        json!(1)
    );
    theirs
        .tx
        .send(refusal("unsupported protocol version 1"))
        .await
        .unwrap();
    let answer = next(&mut daemon).await.unwrap();
    assert_eq!(answer["error"]["code"], json!(-32603));
    assert_eq!(
        answer["error"]["message"],
        json!(
            "unsupported protocol version 1 (greeted in ACP v2 before that, it said: the licence has expired)"
        )
    );
}
