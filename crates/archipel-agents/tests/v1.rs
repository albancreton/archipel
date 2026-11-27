//! An adapter whose ACP version is not known: asked, then passed through (v2) or translated (v1).
//!
//! The v1 adapter here is `pi-acp`, replayed from its recordings without the Pi profile, so
//! what is checked is the translation every v1 adapter gets.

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
    for (name, recording) in recordings() {
        let fake = Fake {
            transcript: recording.clone(),
            speed: 0.0,
        };
        let mut daemon = Daemon::new(acp(fake).launch().unwrap().link);
        // `play` greets in v2 and checks that the answer is in v2.
        play(&mut daemon, &recording, false).await;

        let updates: Vec<&Value> = daemon
            .received
            .iter()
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
    }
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

    assert_eq!(
        next(&mut theirs).await,
        Some(hello),
        "first as the daemon said it"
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
