//! The stand-in adapter, beyond replaying its recording: what it answers at any time.

use archipel_agents::{Fake, Launcher};
use archipel_core::{state::Direction, transcript::Transcript};
use archipel_transport::Link;
use serde_json::{Value, json};
use std::{fs, path::Path, time::Duration};

fn simple() -> Transcript {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../dev/testdata/transcripts/claude-v2/simple.ndjson");
    Transcript::parse(&fs::read_to_string(path).unwrap()).unwrap()
}

async fn next(link: &mut Link) -> Value {
    tokio::time::timeout(Duration::from_secs(60), link.rx.recv())
        .await
        .expect("the fake says something within a minute")
        .expect("the fake is running")
}

async fn request(link: &mut Link, id: &str, method: &str, params: Value) {
    let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
    link.tx.send(message).await.unwrap();
}

/// At the recorded pace a turn takes a while. A harness lists its sessions in the middle of
/// one, and so does the fake: an app that asks does not wait for the turn to end.
#[tokio::test(start_paused = true)]
async fn the_sessions_are_listed_in_the_middle_of_a_turn() {
    let recording = simple();
    let fake = Fake {
        transcript: recording.clone(),
        speed: 1.0,
    };
    let mut link = fake.launch().unwrap().link;
    // Up to the prompt: say what the recorded client said, hear what the adapter said.
    let prompt = recording
        .frames
        .iter()
        .rposition(|frame| frame.dir == Direction::Out)
        .unwrap();
    for frame in &recording.frames[..=prompt] {
        match frame.dir {
            Direction::Out => link.tx.send(frame.m.clone()).await.unwrap(),
            Direction::In => assert_eq!(next(&mut link).await, frame.m),
        }
    }
    request(&mut link, "list", "session/list", json!({})).await;

    let turn = &recording.frames[prompt + 1..];
    let mut heard = Vec::new();
    let mut listed_after = None;
    while heard.len() < turn.len() {
        let message = next(&mut link).await;
        if message["id"] == json!("list") {
            assert_eq!(message["result"]["sessions"].as_array().unwrap().len(), 1);
            listed_after = Some(heard.len());
        } else {
            heard.push(message);
        }
    }
    let listed_after = listed_after.expect("the list is answered before the turn is over");
    assert!(
        listed_after < turn.len() - 1,
        "after {listed_after} messages"
    );
    // And the turn is what was recorded, in order.
    for (heard, frame) in heard.iter().zip(turn) {
        assert_eq!(heard["method"], frame.m["method"]);
        assert_eq!(heard["params"], frame.m["params"]);
    }
}

#[tokio::test]
async fn two_copies_of_the_recorded_session_have_two_ids() {
    let fake = Fake {
        transcript: simple(),
        speed: 0.0,
    };
    let mut link = fake.launch().unwrap().link;
    let mut copies = Vec::new();
    for id in ["first", "second"] {
        request(&mut link, id, "session/fork", json!({"sessionId": "s"})).await;
        let copy = next(&mut link).await;
        assert_eq!(copy["id"], json!(id));
        copies.push(copy["result"]["sessionId"].as_str().unwrap().to_owned());
    }
    assert!(copies[0].ends_with("-fork"), "{copies:?}");
    assert!(copies[1].ends_with("-fork-2"), "{copies:?}");
}
