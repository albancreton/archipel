//! Runs the Pi profile against recorded `pi-acp` sessions (ACP v1) and checks what it tells the
//! daemon (ACP v2).
//!
//! The v2 conversations it produces are stored in `dev/testdata/transcripts/pi-v2`, where the core's
//! tests treat them like any other recording. Set `UPDATE_VECTORS=1` to rewrite them.

mod common;

use archipel_agents::{Fake, Launcher, Running, pi::Pi};
use archipel_core::transcript::Transcript;
use archipel_transport::Link;
use common::{Daemon, play, recordings, testdata};
use serde_json::{Value, json};
use std::{
    fs,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::mpsc;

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
            // Pi's banner, its queue notices and `_meta.piAcp` are still in here: taking them
            // out is the work of the addons in `crates/archipel-addons/src/pi`, tested there.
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
        "the translation of {stale:?} differs from dev/testdata/transcripts/pi-v2; run with UPDATE_VECTORS=1 and review the diff"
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

/// `pi-acp` processes written out by hand: the test holds the other end of each one started.
struct ByHand(mpsc::UnboundedSender<Link>);

impl Launcher for ByHand {
    fn launch(&self) -> std::io::Result<Running> {
        let (ours, theirs) = Link::pair();
        self.0.send(theirs).expect("the test is running");
        Ok(Running {
            link: ours,
            guard: None,
        })
    }
}

/// The profile over processes written out by hand: the daemon's side, and the processes as
/// they are started.
fn by_hand(model: Option<&str>, idle: Duration) -> (Daemon, mpsc::UnboundedReceiver<Link>) {
    let (started, processes) = mpsc::unbounded_channel();
    let counter = AtomicUsize::new(0);
    let pi = Pi {
        adapter: Arc::new(ByHand(started)),
        model: model.map(str::to_owned),
        idle,
        ids: Arc::new(move || format!("m{}", counter.fetch_add(1, Ordering::SeqCst) + 1)),
    };
    (Daemon::new(pi.launch().unwrap().link), processes)
}

/// What a process is told next. `None` when the profile has stopped it.
async fn heard(process: &mut Link) -> Option<Value> {
    tokio::time::timeout(Duration::from_secs(10), process.rx.recv())
        .await
        .expect("the process is told something, or stopped, within 10 seconds")
}

async fn reply(process: &mut Link, asked: &Value, outcome: Value) {
    let mut message = json!({"jsonrpc": "2.0", "id": asked["id"]});
    let key = if outcome.get("code").is_some() {
        "error"
    } else {
        "result"
    };
    message[key] = outcome;
    process.tx.send(message).await.unwrap();
}

/// The next process the profile starts, greeted.
async fn started(processes: &mut mpsc::UnboundedReceiver<Link>) -> Link {
    let mut process = tokio::time::timeout(Duration::from_secs(10), processes.recv())
        .await
        .expect("a process is started within 10 seconds")
        .unwrap();
    let hello = heard(&mut process).await.unwrap();
    assert_eq!(hello["method"], json!("initialize"));
    let welcome = json!({"protocolVersion": 1, "agentInfo": {"name": "pi-acp", "version": "0"}});
    reply(&mut process, &hello, welcome).await;
    process
}

fn model_option() -> Value {
    json!({"id": "model", "name": "Model", "type": "select", "currentValue": "a", "options": []})
}

/// Greets a profile that has no model configured and makes the session `s`. Returns its
/// process.
async fn session(
    daemon: &mut Daemon,
    processes: &mut mpsc::UnboundedReceiver<Link>,
    servers: Value,
) -> Link {
    let id = daemon
        .request("initialize", json!({"protocolVersion": 2}))
        .await;
    let mut process = started(processes).await;
    daemon.response(id).await;
    let params = json!({"cwd": "/work", "mcpServers": servers});
    let id = daemon.request("session/new", params.clone()).await;
    let asked = heard(&mut process).await.unwrap();
    assert_eq!(asked["method"], json!("session/new"));
    assert_eq!(asked["params"], params);
    let made = json!({"sessionId": "s", "configOptions": [model_option()]});
    reply(&mut process, &asked, made).await;
    let made = daemon.response(id).await;
    assert_eq!(made["result"]["sessionId"], json!("s"), "{made}");
    process
}

fn prompt(text: &str) -> Value {
    json!({"sessionId": "s", "prompt": [{"type": "text", "text": text}]})
}

fn chunk(text: &str) -> Value {
    json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s", "update": {
        "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text},
    }}})
}

/// Sends a prompt and returns what the process is asked.
async fn prompted(daemon: &mut Daemon, process: &mut Link, text: &str) -> Value {
    let id = daemon.request("session/prompt", prompt(text)).await;
    let asked = heard(process).await.expect("the process is up");
    assert_eq!(asked["method"], json!("session/prompt"), "{asked}");
    let sent = daemon.response(id).await;
    assert!(sent["result"]["messageId"].is_string(), "{sent}");
    asked
}

/// Ends the turn of a prompt and waits for the daemon to hear of it.
async fn turn_over(daemon: &mut Daemon, process: &mut Link, asked: &Value) {
    let wanted = daemon.idles + 1;
    reply(process, asked, json!({"stopReason": "end_turn"})).await;
    while daemon.idles < wanted {
        daemon.next().await;
    }
}

/// More than the daemon's queue holds, said while the daemon does not read: all of it
/// arrives, in order, and so does the end of the turn that comes after it.
#[tokio::test]
async fn nothing_is_lost_when_the_daemon_is_slow_to_read() {
    const UPDATES: usize = 6000;
    let (mut daemon, mut processes) = by_hand(None, Duration::from_secs(3600));
    let mut process = session(&mut daemon, &mut processes, json!([])).await;
    let asked = prompted(&mut daemon, &mut process, "go").await;
    let before = daemon.received.len();
    let speaking = tokio::spawn(async move {
        for at in 0..UPDATES {
            process.tx.send(chunk(&at.to_string())).await.unwrap();
        }
        reply(&mut process, &asked, json!({"stopReason": "end_turn"})).await;
        process
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    while daemon.idles < 1 {
        daemon.next().await;
    }
    let said: Vec<&Value> = daemon.received[before..]
        .iter()
        .map(|message| &message["params"]["update"])
        .filter(|update| update["sessionUpdate"] == "agent_message_chunk")
        .map(|update| &update["content"]["text"])
        .collect();
    assert_eq!(said.len(), UPDATES);
    for (at, text) in said.into_iter().enumerate() {
        assert_eq!(*text, json!(at.to_string()));
    }
    let _process = speaking.await.unwrap();
}

/// The profile cannot wait for a process that does not read. It gives the process up, and
/// says so: the turn ends, and the session gets another process when it is next used.
#[tokio::test]
async fn a_process_that_takes_nothing_more_is_given_up_and_its_turn_ends() {
    let (mut daemon, mut processes) = by_hand(None, Duration::from_secs(3600));
    let mut process = session(&mut daemon, &mut processes, json!([])).await;
    prompted(&mut daemon, &mut process, "go").await;
    let before = daemon.received.len();
    for _ in 0..archipel_transport::QUEUE + 10 {
        let cancel =
            json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": "s"}});
        daemon.send(cancel).await;
    }
    while daemon.idles < 1 {
        daemon.next().await;
    }
    let said: Vec<&Value> = daemon.received[before..]
        .iter()
        .map(|message| &message["params"]["update"])
        .collect();
    let notice = said
        .iter()
        .find(|update| update["sessionUpdate"] == "notice");
    assert_eq!(
        notice.unwrap()["description"],
        json!("pi-acp takes nothing more of what it is sent")
    );
    assert_eq!(said.last().unwrap()["stopReason"], json!("cancelled"));

    daemon.request("session/prompt", prompt("again")).await;
    let mut second = started(&mut processes).await;
    assert_eq!(
        heard(&mut second).await.unwrap()["method"],
        json!("session/load")
    );
}

/// A process is idle when nothing was asked of it and it said nothing for a while. A turn
/// longer than that does not make it so, and neither does it count that an app lists the
/// sessions through it.
#[tokio::test(start_paused = true)]
async fn a_process_is_stopped_after_its_last_activity_not_its_last_prompt() {
    let pause = |millis| tokio::time::sleep(Duration::from_millis(millis));
    let (mut daemon, mut processes) = by_hand(None, Duration::from_millis(200));
    let servers = json!([{"name": "files", "command": "mcp-files", "args": [], "env": []}]);
    let mut process = session(&mut daemon, &mut processes, servers.clone()).await;

    // A turn three times as long as `idle`, the process speaking throughout.
    let asked = prompted(&mut daemon, &mut process, "a long one").await;
    for at in 0..12 {
        pause(50).await;
        process.tx.send(chunk(&at.to_string())).await.unwrap();
    }
    turn_over(&mut daemon, &mut process, &asked).await;

    // Soon after, the process is still there for the next prompt.
    pause(150).await;
    let asked = prompted(&mut daemon, &mut process, "another").await;
    turn_over(&mut daemon, &mut process, &asked).await;
    assert!(
        processes.try_recv().is_err(),
        "no other process was started"
    );

    // An app that keeps listing the sessions does not keep the process.
    let mut stopped = false;
    for _ in 0..40 {
        pause(50).await;
        daemon.request("session/list", json!({})).await;
        match heard(&mut process).await {
            Some(asked) => reply(&mut process, &asked, json!({"sessions": []})).await,
            None => {
                stopped = true;
                break;
            }
        }
    }
    assert!(
        stopped,
        "the process was stopped while the sessions were listed"
    );
    // (That last list had no process to go to, and started one.)
    let mut second = started(&mut processes).await;
    let asked = heard(&mut second).await.unwrap();
    assert_eq!(asked["method"], json!("session/list"));
    reply(&mut second, &asked, json!({"sessions": []})).await;

    // A stop for a session whose process was stopped is about nothing: no process is started.
    let cancel =
        json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": "s"}});
    daemon.send(cancel).await;
    daemon.request("session/list", json!({})).await;
    let asked = heard(&mut second).await.unwrap();
    assert_eq!(asked["method"], json!("session/list"), "and no reload");
    reply(&mut second, &asked, json!({"sessions": []})).await;

    // The next prompt reloads the session, with the MCP servers it was made with.
    daemon.request("session/prompt", prompt("back")).await;
    let load = heard(&mut second).await.unwrap();
    assert_eq!(load["method"], json!("session/load"));
    assert_eq!(
        load["params"],
        json!({"sessionId": "s", "cwd": "/work", "mcpServers": servers})
    );
    reply(&mut second, &load, json!({})).await;
    assert_eq!(
        heard(&mut second).await.unwrap()["method"],
        json!("session/prompt")
    );
}

/// The servers the daemon gives with a resume are the session's from then on.
#[tokio::test(start_paused = true)]
async fn a_resume_gives_the_session_its_mcp_servers() {
    let (mut daemon, mut processes) = by_hand(None, Duration::from_millis(200));
    let mut process = session(&mut daemon, &mut processes, json!([])).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(heard(&mut process).await, None, "stopped when idle");

    let servers = json!([{"name": "files", "command": "mcp-files", "args": [], "env": []}]);
    let resume = json!({"sessionId": "s", "cwd": "/work", "mcpServers": servers});
    let id = daemon.request("session/resume", resume).await;
    let mut second = started(&mut processes).await;
    let load = heard(&mut second).await.unwrap();
    assert_eq!(load["params"]["mcpServers"], servers);
    reply(&mut second, &load, json!({})).await;
    daemon.response(id).await;

    // And again when it is reloaded without the daemon asking.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(heard(&mut second).await, None, "stopped when idle");
    daemon.request("session/prompt", prompt("back")).await;
    let mut third = started(&mut processes).await;
    let load = heard(&mut third).await.unwrap();
    assert_eq!(load["params"]["mcpServers"], servers);
}

#[tokio::test]
async fn a_configured_model_that_is_refused_leaves_the_session_its_settings() {
    let (mut daemon, mut processes) = by_hand(Some("no-such-model"), Duration::from_secs(3600));
    let id = daemon
        .request("initialize", json!({"protocolVersion": 2}))
        .await;
    let mut process = started(&mut processes).await;
    daemon.response(id).await;
    let id = daemon.request("session/new", json!({"cwd": "/work"})).await;
    let asked = heard(&mut process).await.unwrap();
    let made = json!({"sessionId": "s", "configOptions": [model_option()]});
    reply(&mut process, &asked, made).await;
    let model = heard(&mut process).await.unwrap();
    assert_eq!(model["params"]["value"], json!("no-such-model"));
    let refusal = json!({"code": -32602, "message": "unknown model"});
    reply(&mut process, &model, refusal).await;

    let made = daemon.response(id).await;
    assert_eq!(
        made["result"]["configOptions"],
        json!([{"configId": "model", "name": "Model", "type": "select", "currentValue": "a", "options": []}])
    );
    let notice = daemon.next().await;
    assert_eq!(notice["params"]["update"]["severity"], json!("warning"));
    assert_eq!(
        notice["params"]["update"]["description"],
        json!("unknown model")
    );
}

/// `pi-acp` replays a session when it loads it, and a process loads one once. So a session
/// that is up gets a new process when the daemon asks for its history.
#[tokio::test]
async fn the_history_of_a_session_that_is_up_is_replayed_in_a_new_process() {
    let (mut daemon, mut processes) = by_hand(None, Duration::from_secs(3600));
    let mut process = session(&mut daemon, &mut processes, json!([])).await;
    let replay = json!({"sessionId": "s", "cwd": "/work", "replayFrom": {"type": "start"}});

    // Not in the middle of a turn, which stopping the process would end.
    let asked = prompted(&mut daemon, &mut process, "go").await;
    let id = daemon.request("session/resume", replay.clone()).await;
    let refused = daemon.response(id).await;
    assert!(
        refused["error"]["message"]
            .as_str()
            .is_some_and(|why| why.starts_with("the session is in use")),
        "{refused}"
    );
    turn_over(&mut daemon, &mut process, &asked).await;

    let id = daemon.request("session/resume", replay).await;
    assert_eq!(
        heard(&mut process).await,
        None,
        "the first process is stopped"
    );
    let mut second = started(&mut processes).await;
    let load = heard(&mut second).await.unwrap();
    assert_eq!(load["method"], json!("session/load"));
    second.tx.send(chunk("from before")).await.unwrap();
    let before = daemon.received.len();
    reply(&mut second, &load, json!({})).await;
    daemon.response(id).await;
    let said: Vec<&str> = daemon.received[before..]
        .iter()
        .filter_map(|message| message["params"]["update"]["sessionUpdate"].as_str())
        .collect();
    assert_eq!(
        said,
        ["agent_message_chunk", "replay_complete", "state_update"]
    );
}

/// A process that is given up fails everything that waited on it, not only the request
/// that made the profile give it up.
#[tokio::test]
async fn a_process_given_up_after_a_failed_session_fails_what_else_waited_on_it() {
    let (mut daemon, mut processes) = by_hand(None, Duration::from_secs(3600));
    let id = daemon
        .request("initialize", json!({"protocolVersion": 2}))
        .await;
    let mut process = started(&mut processes).await;
    daemon.response(id).await;
    let new = daemon.request("session/new", json!({"cwd": "/work"})).await;
    let asked = heard(&mut process).await.unwrap();
    let list = daemon.request("session/list", json!({})).await;
    assert_eq!(
        heard(&mut process).await.unwrap()["method"],
        json!("session/list")
    );
    let refusal = json!({"code": -32000, "message": "Authentication required"});
    reply(&mut process, &asked, refusal.clone()).await;
    assert_eq!(daemon.response(new).await["error"], refusal);
    let listed = daemon.response(list).await;
    assert_eq!(
        listed["error"]["message"],
        json!("pi-acp could not start a session")
    );
}

#[tokio::test]
async fn a_deleted_session_is_forgotten_and_its_process_stopped() {
    let (mut daemon, mut processes) = by_hand(None, Duration::from_secs(3600));
    let mut process = session(&mut daemon, &mut processes, json!([])).await;
    let id = daemon
        .request("session/delete", json!({"sessionId": "s"}))
        .await;
    let asked = heard(&mut process).await.unwrap();
    assert_eq!(asked["method"], json!("session/delete"));
    reply(&mut process, &asked, json!({})).await;
    assert_eq!(daemon.response(id).await["result"], json!({}));
    assert_eq!(heard(&mut process).await, None, "its process is stopped");
    let id = daemon.request("session/prompt", prompt("anyone?")).await;
    assert_eq!(
        daemon.response(id).await["error"]["message"],
        json!("unknown session")
    );
}
