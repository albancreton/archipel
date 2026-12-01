//! The daemon program with recorded sessions of Antigravity, Codex, OpenCode and Pi and the
//! addons it ships for them: what an app is sent when Antigravity keeps steps, starts a
//! subagent, runs a command and asks a question, that a turn of Codex waits while its
//! question is open, that an OpenCode subagent is a session of its own, and that what Pi says
//! about itself does not reach an app.

use archipel_transport::{Link, local};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
};

const ARCHIPELD: &str = env!("CARGO_BIN_EXE_archipeld");

/// `recording` is a set and a session, such as `antigravity-v2/plan`.
fn recording(recording: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(format!("../../dev/testdata/transcripts/{recording}.ndjson"))
}

/// Starts the daemon with the recorded agent and waits until it listens.
async fn start(home: &Path, scenario: &str) -> Child {
    let mut daemon = Command::new(ARCHIPELD)
        .args(["--home", home.to_str().unwrap(), "--fake-speed", "0"])
        .arg("--fake")
        .arg(recording(scenario))
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("the daemon starts");
    let mut lines = BufReader::new(daemon.stderr.take().unwrap()).lines();
    while let Some(line) = lines.next_line().await.unwrap() {
        if line.contains("listening on") {
            return daemon;
        }
    }
    panic!("the daemon did not say where it listens");
}

async fn next(link: &mut Link) -> Value {
    tokio::time::timeout(Duration::from_secs(10), link.rx.recv())
        .await
        .expect("a message within 10 seconds")
        .expect("the connection is open")
}

/// What an app saw of a recorded session played through the daemon.
struct Seen {
    session: String,
    /// Every message the app was sent, in order.
    messages: Vec<Value>,
}

impl Seen {
    /// The session updates, each with the session it is for.
    fn updates(&self) -> Vec<(&str, &Value)> {
        self.messages
            .iter()
            .filter(|message| message["params"]["update"].is_object())
            .map(|message| {
                let params = &message["params"];
                (params["sessionId"].as_str().unwrap(), &params["update"])
            })
            .collect()
    }

    fn of_kind(&self, kind: &str) -> Vec<(&str, &Value)> {
        let mut all = self.updates();
        all.retain(|(_, update)| update["sessionUpdate"] == kind);
        all
    }

    /// The states the session itself went through.
    fn states(&self) -> Vec<&str> {
        self.of_kind("state_update")
            .into_iter()
            .filter(|(session, _)| *session == self.session)
            .map(|(_, update)| update["state"].as_str().unwrap())
            .collect()
    }

    fn tool_calls_named(&self, name: &str) -> usize {
        let mut calls = self.of_kind("tool_call_update");
        calls.retain(|(_, update)| update["name"] == name);
        calls.len()
    }
}

/// Plays a recorded session as its app did: the same requests in the same order, and the
/// recorded answer to each approval. A question form is answered with `form`. The recorded
/// message that follows it is the answer: the addon sends it for an accepted form, and
/// nobody does for a declined one, so the app leaves it out.
async fn play(scenario: &str, form: Value) -> Seen {
    play_until(scenario, form, |_| true).await
}

/// [`play`], then reads on until a message is `wanted`: what the agent says after its last
/// turn, such as an OpenCode subagent that ends later.
async fn play_until(scenario: &str, form: Value, wanted: impl Fn(&Value) -> bool) -> Seen {
    // A short name: the socket's path inside it has a length limit.
    static HOMES: AtomicUsize = AtomicUsize::new(0);
    let number = HOMES.fetch_add(1, Ordering::SeqCst);
    let home = std::env::temp_dir().join(format!("ar-ha-{}-{number}", std::process::id()));
    let _ = fs::remove_dir_all(&home);
    let _daemon = start(&home, scenario).await;
    let mut app = local::connect(&home.join("daemon.sock")).await.unwrap();

    let frames: Vec<Value> = fs::read_to_string(recording(scenario))
        .unwrap()
        .lines()
        .skip(1)
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|frame| frame["dir"] == "out")
        .map(|frame| frame["m"].clone())
        .collect();
    let (requests, answers): (Vec<Value>, Vec<Value>) = frames
        .into_iter()
        .partition(|message| message["method"].is_string());
    let mut answers: VecDeque<Value> = answers.into();
    let mut seen = Seen {
        session: String::new(),
        messages: Vec::new(),
    };
    let mut prompts_sent_for_me = 0;

    for mut request in requests {
        let method = request["method"].as_str().unwrap().to_owned();
        if method == "session/prompt" && prompts_sent_for_me > 0 {
            prompts_sent_for_me -= 1;
            continue;
        }
        if request["params"].get("sessionId").is_some() {
            request["params"]["sessionId"] = json!(seen.session);
        }
        let id = request["id"].clone();
        app.tx.send(request).await.unwrap();
        let mut answered = false;
        loop {
            let message = next(&mut app).await;
            seen.messages.push(message.clone());
            let update = &message["params"]["update"];
            if message["method"].is_null() && message["id"] == id {
                assert!(message["error"].is_null(), "{method}: {message}");
                if method == "session/new" {
                    seen.session = message["result"]["sessionId"].as_str().unwrap().to_owned();
                }
                answered = true;
            } else if message["method"] == "session/request_permission" {
                let result = answers.pop_front().expect("a recorded answer")["result"].clone();
                let reply = json!({"jsonrpc": "2.0", "id": message["id"], "result": result});
                app.tx.send(reply).await.unwrap();
            } else if message["method"] == "elicitation/create" {
                let reply = json!({"jsonrpc": "2.0", "id": message["id"], "result": form});
                app.tx.send(reply).await.unwrap();
                prompts_sent_for_me += 1;
            }
            let turn_over = message["params"]["sessionId"] == json!(seen.session)
                && update["sessionUpdate"] == "state_update"
                && update["state"] == "idle";
            if answered && (method != "session/prompt" || turn_over) {
                break;
            }
        }
    }
    while !seen.messages.iter().any(&wanted) {
        seen.messages.push(next(&mut app).await);
    }
    let _ = fs::remove_dir_all(&home);
    seen
}

fn accept() -> Value {
    json!({"action": "accept", "content": {"question_0": "Red"}})
}

#[tokio::test]
async fn the_agents_steps_arrive_as_a_plan() {
    let seen = play("antigravity-v2/plan", accept()).await;
    let plans = seen.of_kind("plan_update");
    let statuses = |plan: &Value| -> Vec<String> {
        let entries = plan["plan"]["entries"].as_array().unwrap();
        entries
            .iter()
            .map(|entry| entry["status"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(plans.len(), 3, "one for each time the steps changed");
    assert_eq!(statuses(plans[0].1), ["in_progress", "pending", "pending"]);
    assert_eq!(
        statuses(plans[1].1),
        ["completed", "in_progress", "pending"]
    );
    assert_eq!(
        statuses(plans[2].1),
        ["completed", "completed", "completed"]
    );
    assert_eq!(plans[0].1["plan"]["planId"], plans[1].1["plan"]["planId"]);
    assert_eq!(
        plans[0].1["_meta"]["archipel"],
        json!({"origin": "addon", "addon": "antigravity.steps-as-plan"})
    );
    assert_eq!(seen.tool_calls_named("update_steps"), 0);
    assert!(
        seen.tool_calls_named("run_command") > 0,
        "other tool calls are as they were"
    );
}

#[tokio::test]
async fn a_subagent_the_agent_starts_arrives_as_a_subagent_with_its_task() {
    let seen = play("antigravity-v2/subagent", accept()).await;
    let subagents = seen.of_kind("subagent_update");
    assert_eq!(subagents.len(), 2);
    let child = subagents[0].1["sessionId"].as_str().unwrap();
    assert_eq!(subagents[0].0, seen.session);
    assert_eq!(subagents[0].1["title"], "Package Inspector");
    assert_eq!(subagents[0].1["state"]["state"], "running");
    assert_eq!(
        subagents[1].1["state"]["state"], "idle",
        "when the turn that started it ends"
    );
    // The task, in the parent's session and in the subagent's own.
    let tasks = seen.of_kind("session_message");
    let sessions: Vec<&str> = tasks.iter().map(|(session, _)| *session).collect();
    assert_eq!(sessions, [seen.session.as_str(), child]);
    assert!(
        tasks[1].1["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("package.json")
    );
    assert_eq!(seen.tool_calls_named("invoke_subagent"), 0);
    assert_eq!(seen.states(), ["running", "idle"]);
}

#[tokio::test]
async fn what_a_command_printed_arrives_as_a_terminal() {
    let seen = play("antigravity-v2/command_output", accept()).await;
    let terminals = seen.of_kind("terminal_update");
    assert_eq!(terminals.len(), 1);
    let terminal = terminals[0].1;
    assert!(
        terminal["command"]
            .as_str()
            .unwrap()
            .starts_with("for i in 1 2 3 4")
    );
    assert_eq!(
        terminal["output"]["data"],
        "c3RyZWFtIGxpbmUgMQ0Kc3RyZWFtIGxpbmUgMg0Kc3RyZWFtIGxpbmUgMw0Kc3RyZWFtIGxpbmUgNA0K",
        "the four lines the command printed and nothing else"
    );
    assert_eq!(terminal["exitStatus"]["exitCode"], 0);
    let calls = seen.of_kind("tool_call_update");
    let done = calls
        .iter()
        .find(|(_, call)| call["status"] == "completed")
        .unwrap()
        .1;
    assert_eq!(
        done["content"],
        json!([{"type": "terminal", "terminalId": terminal["terminalId"]}])
    );
}

#[tokio::test]
async fn the_agents_question_arrives_as_a_form_and_its_answer_goes_back_as_a_message() {
    let seen = play("antigravity-v2/question", accept()).await;
    let form = seen
        .messages
        .iter()
        .find(|message| message["method"] == "elicitation/create")
        .expect("the question is asked");
    assert_eq!(form["params"]["message"], "Which colour do you prefer?");
    assert_eq!(
        form["params"]["requestedSchema"]["properties"]["question_0"]["oneOf"],
        json!([{"const": "Red", "title": "Red"}, {"const": "Blue", "title": "Blue"}])
    );
    // The turn waits for the answer where the adapter had ended it, and ends once.
    assert_eq!(
        seen.states(),
        ["running", "requires_action", "running", "idle"]
    );
    let said: Vec<&Value> = seen
        .of_kind("user_message")
        .into_iter()
        .map(|(_, message)| &message["content"][0]["text"])
        .collect();
    assert_eq!(said.len(), 2);
    assert_eq!(
        said[1], "Red",
        "the answer, as the message the agent waits for"
    );
    let calls = seen.of_kind("tool_call_update");
    let last = calls.last().unwrap().1;
    assert_eq!(last["name"], "ask_question");
    assert_eq!(last["status"], "completed");
    assert_eq!(last["title"], "Which colour do you prefer?");
    assert!(
        calls.iter().any(|(_, call)| call["rawOutput"] == "Red"),
        "the call shows the answer"
    );
}

#[tokio::test]
async fn a_declined_question_ends_the_turn() {
    let seen = play("antigravity-v2/question", json!({"action": "decline"})).await;
    assert_eq!(seen.states(), ["running", "requires_action", "idle"]);
    assert_eq!(
        seen.of_kind("user_message").len(),
        1,
        "nothing is sent in the user's name"
    );
    let calls = seen.of_kind("tool_call_update");
    assert_eq!(calls.last().unwrap().1["status"], "cancelled");
}

#[tokio::test]
async fn a_turn_of_codex_waits_for_the_user_while_its_question_is_open() {
    let seen = play("codex-v2/question", accept()).await;
    let asked = |message: &Value| message["method"] == "elicitation/create";
    let form = seen.messages.iter().position(asked).expect("the question");
    assert_eq!(
        seen.messages[form]["params"]["_meta"]["codex"]["delivery"], "async",
        "the form is the adapter's own"
    );
    // The adapter says `running` and `idle`; the wait in between is the addon's.
    assert_eq!(
        seen.states(),
        ["running", "requires_action", "running", "idle"]
    );
    let waits = seen
        .messages
        .iter()
        .position(|message| message["params"]["update"]["state"] == "requires_action")
        .unwrap();
    assert!(waits < form, "the turn waits before the form is shown");
    assert_eq!(
        seen.messages[waits]["params"]["update"]["_meta"]["archipel"],
        json!({"origin": "addon", "addon": "codex.question-needs-you"})
    );
}

#[tokio::test]
async fn an_opencode_subagent_is_a_session_of_its_own_until_it_is_done() {
    let ended = |message: &Value| {
        let update = &message["params"]["update"];
        update["sessionUpdate"] == "subagent_update" && update["state"]["state"] == "idle"
    };
    let seen = play_until("opencode-v2/subagent", accept(), ended).await;
    let subagents = seen.of_kind("subagent_update");
    assert_eq!(subagents[0].0, seen.session);
    assert_eq!(subagents[0].1["title"], "Read package.json name field");
    assert_eq!(subagents[0].1["description"], "general");
    assert_eq!(subagents[0].1["state"]["state"], "running");
    assert_eq!(
        subagents[0].1["_meta"]["archipel"],
        json!({"origin": "addon", "addon": "opencode.subagent-sessions"})
    );
    let child = subagents[0].1["sessionId"].as_str().unwrap();
    // It is done after the turn that started it, as OpenCode's subagents work on.
    let last = subagents.last().unwrap().1;
    assert_eq!(last["state"]["stopReason"], "end_turn");
    let turn_over = seen
        .messages
        .iter()
        .position(|message| message["params"]["update"]["state"] == "idle")
        .unwrap();
    let done = seen.messages.iter().position(ended).unwrap();
    assert!(turn_over < done);
    // What it did and said is in its own session, and the tool call is gone.
    let own: Vec<&Value> = seen
        .updates()
        .into_iter()
        .filter(|(session, _)| *session == child)
        .map(|(_, update)| update)
        .collect();
    assert!(
        own.iter()
            .any(|update| update["sessionUpdate"] == "session_message")
    );
    assert!(
        own.iter()
            .any(|update| update["sessionUpdate"] == "tool_call_update")
    );
    assert!(
        own.iter()
            .any(|update| update["content"]["text"] == "acp-probe")
    );
    assert_eq!(seen.tool_calls_named("subagent"), 0);
    assert!(
        !seen
            .messages
            .iter()
            .any(|message| message["method"] == "opencode/session/child_update"),
        "OpenCode's own notifications do not reach an app"
    );
}

#[tokio::test]
async fn an_opencode_question_is_a_form_the_turn_waits_on() {
    let seen = play(
        "opencode-v2/question",
        json!({"action": "accept", "content": {"q0": "Red"}}),
    )
    .await;
    let asked = |message: &Value| message["method"] == "elicitation/create";
    let form = seen
        .messages
        .iter()
        .find(|message| asked(message))
        .expect("the question");
    // The adapter's own form, with its choices.
    assert_eq!(
        form["params"]["requestedSchema"]["properties"]["q0"]["oneOf"][0]["const"],
        "Red"
    );
    assert!(
        form["params"]["_meta"]["archipel"].get("origin").is_none(),
        "not an addon's: {form}"
    );
    assert_eq!(
        seen.states(),
        ["running", "requires_action", "running", "idle"]
    );
    let answer: Vec<&Value> = seen
        .of_kind("agent_message_chunk")
        .into_iter()
        .map(|(_, update)| &update["content"]["text"])
        .collect();
    assert_eq!(answer, [&json!("Red")]);
}

#[tokio::test]
async fn what_pi_says_about_itself_does_not_reach_an_app() {
    let seen = play("pi-v2/files", accept()).await;
    let mut calls = std::collections::HashSet::new();
    for (_, update) in seen.updates() {
        let text = update["content"]["text"].as_str().unwrap_or_default();
        assert!(!text.starts_with("pi v"), "the startup banner: {update}");
        assert!(update.pointer("/_meta/piAcp").is_none(), "{update}");
        if update["sessionUpdate"] == "tool_call_update"
            && calls.insert(update["toolCallId"].to_string())
        {
            assert!(
                update["name"].is_string(),
                "a tool call without a name: {update}"
            );
        }
    }
    assert!(calls.len() >= 3, "it read, searched and edited: {calls:?}");
    // The recording itself has all three, so the addons had something to do.
    let recorded = fs::read_to_string(recording("pi-v2/files")).unwrap();
    assert!(
        recorded.contains("\"text\":\"pi v"),
        "no banner in the recording"
    );
    assert!(recorded.contains("piAcp"));
}
