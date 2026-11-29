//! Runs the Pi profile against recorded `pi-acp` sessions (ACP v1) and checks what it tells the
//! daemon (ACP v2).
//!
//! The v2 conversations it produces are stored in `testdata/transcripts/pi-v2`, where the core's
//! tests treat them like any other recording. Set `UPDATE_VECTORS=1` to rewrite them.

mod common;

use archipel_agents::{Fake, Launcher, Running, pi::Pi};
use archipel_core::transcript::Transcript;
use common::{Daemon, play, recordings, testdata};
use serde_json::json;
use std::{
    fs,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

/// Counts how many `pi-acp` processes were started.
struct Counting {
    fake: Fake,
    started: Arc<AtomicUsize>,
}

impl Launcher for Counting {
    fn launch(&self) -> std::io::Result<Running> {
        self.started.fetch_add(1, Ordering::SeqCst);
        self.fake.launch()
    }
}

fn profile(recording: &Transcript, idle: Duration) -> (Pi, Arc<AtomicUsize>) {
    let started = Arc::new(AtomicUsize::new(0));
    let counter = AtomicUsize::new(0);
    let pi = Pi {
        adapter: Arc::new(Counting {
            fake: Fake {
                transcript: recording.clone(),
                speed: 0.0,
            },
            started: started.clone(),
        }),
        model: Some(recording.header.model.clone()),
        idle,
        // Predictable ids, so the stored conversations do not change from run to run.
        ids: Arc::new(move || format!("m{}", counter.fetch_add(1, Ordering::SeqCst) + 1)),
    };
    (pi, started)
}

#[tokio::test]
async fn recorded_pi_sessions_come_out_as_acp_v2() {
    let update = std::env::var_os("UPDATE_VECTORS").is_some();
    let mut stale = Vec::new();
    for (name, recording) in recordings("pi-v1", 12) {
        let (pi, _) = profile(&recording, Duration::from_secs(3600));
        let mut daemon = Daemon::new(pi.launch().unwrap().link);
        play(&mut daemon, &recording, true).await;

        let kinds: Vec<&str> = daemon
            .received
            .iter()
            .filter_map(|message| message["params"]["update"]["sessionUpdate"].as_str())
            .collect();
        for dropped in ["tool_call", "current_mode_update"] {
            assert!(
                !kinds.contains(&dropped),
                "{name}: a v1 `{dropped}` got through"
            );
        }
        for message in &daemon.received {
            let update = &message["params"]["update"];
            let text = update["content"]["text"].as_str().unwrap_or_default();
            assert!(
                !text.starts_with("pi v"),
                "{name}: the startup banner got through"
            );
            assert!(
                !text.starts_with("Queued message"),
                "{name}: a queue notice got through"
            );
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
            assert!(update.pointer("/_meta/piAcp").is_none(), "{name}");
        }

        let path = testdata().join(format!("transcripts/pi-v2/{name}.ndjson"));
        let produced = daemon.transcript(&recording, "the archipel Pi profile");
        if update {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, &produced).unwrap();
        } else if fs::read_to_string(&path).ok().as_deref() != Some(produced.as_str()) {
            stale.push(name);
        }
    }
    assert!(
        stale.is_empty(),
        "the translation of {stale:?} differs from testdata/transcripts/pi-v2; run with UPDATE_VECTORS=1 and review the diff"
    );
}

#[tokio::test]
async fn an_idle_session_loses_its_process_and_gets_one_back_when_used() {
    let recording = recordings("pi-v1", 12)
        .into_iter()
        .find(|(name, _)| name == "simple")
        .unwrap()
        .1;
    let (pi, started) = profile(&recording, Duration::from_millis(40));
    let mut daemon = Daemon::new(pi.launch().unwrap().link);
    play(&mut daemon, &recording, true).await;
    assert_eq!(
        started.load(Ordering::SeqCst),
        1,
        "one process for one session"
    );
    let session = daemon
        .received
        .iter()
        .find_map(|message| message["result"]["sessionId"].as_str())
        .unwrap()
        .to_owned();

    // Nothing happens for a while: the process is stopped. The daemon is not told anything.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let before = daemon.received.len();

    // The next prompt starts a process, reloads the session in it, and only then prompts.
    let params = json!({"sessionId": session, "prompt": [{"type": "text", "text": "again"}]});
    let id = daemon.request("session/prompt", params).await;
    let sent = daemon.response(id).await;
    assert!(sent["result"]["messageId"].is_string(), "{sent}");
    assert_eq!(
        started.load(Ordering::SeqCst),
        2,
        "a second process was started"
    );
    let wanted = daemon.idles + 1;
    while daemon.idles < wanted {
        daemon.next().await;
    }
    // The reload replays the session; none of that is passed on a second time.
    let later: Vec<&str> = daemon.received[before..]
        .iter()
        .filter_map(|message| message["params"]["update"]["sessionUpdate"].as_str())
        .collect();
    assert_eq!(later[..2], ["user_message", "state_update"], "{later:?}");
    assert!(!later.contains(&"agent_message_chunk"), "{later:?}");
    // The fake's recording has no second prompt, which shows as a failed prompt.
    assert!(later.contains(&"notice"), "{later:?}");
}
