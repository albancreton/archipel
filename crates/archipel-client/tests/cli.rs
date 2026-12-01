//! Runs the `archipel` program against a daemon on a local socket, with a fake adapter.

use archipel_agents::{AgentSpec, Fake, Launcher, Process, Running};
use archipel_core::transcript::Transcript;
use archipel_server::{Handle, Server, SqliteStore};
use archipel_transport::{Link, local::LocalServer, ws};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::{ffi::OsStrExt as _, fs::PermissionsExt},
    path::{Path, PathBuf},
    process::{Output, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, Command},
    task::JoinHandle,
};

const ARCHIPEL: &str = env!("CARGO_BIN_EXE_archipel");

/// A test waits this long at most, so that a fault fails it instead of hanging it.
async fn soon<T>(wait: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(30), wait)
        .await
        .expect("within 30 seconds")
}

fn testdata() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../dev/testdata")
}

fn recorded(scenario: &str) -> Transcript {
    let path = testdata().join(format!("transcripts/claude-v2/{scenario}.ndjson"));
    Transcript::parse(&fs::read_to_string(path).unwrap()).unwrap()
}

/// An agent that replays a recorded session, without its pauses.
fn fake(id: &str, scenario: &str) -> AgentSpec {
    AgentSpec {
        id: id.into(),
        name: "Fake".into(),
        harness: None,
        launcher: Arc::new(Fake {
            transcript: recorded(scenario),
            speed: 0.0,
        }),
    }
}

fn dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("archipel-cli-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// A daemon in this process, listening on a socket.
struct Daemon {
    server: Handle,
    accepting: JoinHandle<()>,
}

impl Daemon {
    fn start(socket: &Path, server: Handle) -> Self {
        let listener = LocalServer::bind(socket).unwrap();
        let connecting = server.clone();
        let accepting = tokio::spawn(async move {
            while let Ok(link) = listener.accept().await {
                connecting.connect(link);
            }
        });
        Self { server, accepting }
    }

    /// Stops it and gives the socket up, as a daemon that ends does.
    async fn stop(self) {
        self.server.shutdown().await;
        self.accepting.abort();
        let _ = self.accepting.await;
    }
}

async fn run(socket: &Path, args: &[&str]) -> Output {
    let running = Command::new(ARCHIPEL)
        .arg("--socket")
        .arg(socket)
        .args(args)
        .kill_on_drop(true)
        .output();
    soon(running).await.expect("archipel runs")
}

async fn archipel(socket: &Path, args: &[&str]) -> String {
    let output = run(socket, args).await;
    assert!(
        output.status.success(),
        "archipel {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("text")
}

/// What a command that must fail said on stderr.
async fn refused(socket: &Path, args: &[&str]) -> String {
    let output = run(socket, args).await;
    assert!(!output.status.success(), "archipel {args:?} went through");
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Reads what a running program prints until `wanted` is in it. Returns all of it so far.
async fn printed_until(child: &mut Child, so_far: &mut String, wanted: &str) {
    let stdout = child.stdout.as_mut().expect("piped");
    let mut buffer = [0u8; 1024];
    while !so_far.contains(wanted) {
        let count = soon(stdout.read(&mut buffer)).await.unwrap();
        assert!(count > 0, "it ended before printing `{wanted}`: {so_far}");
        so_far.push_str(&String::from_utf8_lossy(&buffer[..count]));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_command_line_client_creates_prompts_watches_and_shows_a_session() {
    let prompt = recorded("simple").header.prompts[0].clone();
    let dir = dir("main");
    let socket = dir.join("daemon.sock");
    let daemon = Daemon::start(
        &socket,
        Server::builder().agent(fake("claude", "simple")).start(),
    );

    // The demo extension, as its own process.
    let mut extension = Command::new(env!("CARGO_BIN_EXE_archipel-demo-checkpoints"))
        .arg("--socket")
        .arg(&socket)
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("the extension starts");
    let mut ready = String::new();
    let mut said = BufReader::new(extension.stderr.take().unwrap());
    soon(said.read_line(&mut ready)).await.unwrap();
    assert!(ready.contains("registered"), "{ready}");

    assert!(archipel(&socket, &["agents"]).await.starts_with("claude"));
    let session = archipel(&socket, &["new", "--cwd", "/"]).await;
    let session = session.trim();
    // The first characters of the id are enough.
    assert!(
        archipel(&socket, &["prompt", &session[..8], &prompt])
            .await
            .starts_with("sent ")
    );

    let watched = archipel(&socket, &["watch", session, "--until-idle"]).await;
    assert!(watched.contains("[agent_message] "), "{watched}");
    assert!(watched.trim_end().ends_with("-- idle"), "{watched}");

    // The session as recorded, plus the checkpoint the extension added when the turn ended.
    let checkpoint = format!("{}-1", &session[..8]);
    let listed = soon(async {
        loop {
            let params = format!(r#"{{"sessionId":"{session}"}}"#);
            let listed = archipel(&socket, &["call", "_x/demo/checkpoints/list", &params]).await;
            if listed.contains(&checkpoint) {
                break listed;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(listed.contains("after turn 1"), "{listed}");
    let shown = archipel(&socket, &["show", session]).await;
    let vector = fs::read_to_string(testdata().join("vectors/claude-v2/simple.txt")).unwrap();
    let recorded: Vec<&str> = vector.split_once("\n\n").unwrap().1.lines().collect();
    let shown_lines: Vec<&str> = shown.lines().collect();
    let extra: Vec<&&str> = shown_lines
        .iter()
        .filter(|line| !recorded.contains(line))
        .collect();
    assert_eq!(extra.len(), 1, "{shown}");
    assert!(extra[0].starts_with("[x.demo.checkpoint] ") && extra[0].contains(&checkpoint));

    // Restoring changes that item; it does not add another.
    let params = format!(r#"{{"sessionId":"{session}","checkpointId":"{checkpoint}"}}"#);
    let restored = archipel(&socket, &["call", "_x/demo/checkpoint/restore", &params]).await;
    assert!(restored.contains(&checkpoint), "{restored}");
    let shown = archipel(&socket, &["show", session]).await;
    assert_eq!(shown.matches("[x.demo.checkpoint]").count(), 1, "{shown}");
    assert!(shown.contains(r#""restored":true"#), "{shown}");

    let listed = archipel(&socket, &["sessions"]).await;
    assert!(
        listed.contains(session) && listed.contains("idle"),
        "{listed}"
    );

    // A copy to continue with gets an id of its own.
    let fork = archipel(&socket, &["fork", &session[..8]]).await;
    assert_eq!(fork.trim(), format!("{session}-fork"));

    // The same through a command that carries the connection, as SSH would:
    // `archipel --via "ssh host archipel connect --stdio" …`. Here the "remote" side is local.
    let carrier = format!("{ARCHIPEL} --socket {} connect --stdio", socket.display());
    let carried = Command::new(ARCHIPEL)
        .args(["--via", &carrier, "show", session])
        .output();
    let output = soon(carried).await.expect("archipel runs");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), shown);

    // A command that cannot carry anything is what failed, and is named as that.
    let broken = Command::new(ARCHIPEL)
        .args(["--via", "exit 7", "show", session])
        .output();
    let output = soon(broken).await.expect("archipel runs");
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(
        said.contains("the command that carries the connection ended"),
        "{said}"
    );
    daemon.stop().await;
    fs::remove_dir_all(&dir).unwrap();
}

/// What somebody runs first: is every agent usable, and if not, why not?
#[tokio::test(flavor = "multi_thread")]
async fn agents_starts_each_agent_and_fails_with_the_reason_when_one_cannot_start() {
    let dir = dir("agents");
    let socket = dir.join("daemon.sock");
    // Not the first agent, so nothing but this command would have started it.
    let missing = AgentSpec {
        id: "missing".into(),
        name: "Not installed".into(),
        harness: None,
        launcher: Arc::new(Process {
            command: "/no/such/adapter".into(),
            ..Process::default()
        }),
    };
    // Found by the daemon, not asked for: being absent is no fault.
    let mut offered = archipel_agents::catalog::harness("codex")
        .unwrap()
        .spec(Process {
            command: "/no/such/codex-acp".into(),
            ..Process::default()
        });
    offered.id = "offered".into();
    let server = Server::builder()
        .agent(fake("works", "simple"))
        .agent(missing)
        .discovered_agent(offered)
        .start();
    let daemon = Daemon::start(&socket, server);

    let output = run(&socket, &["agents"]).await;
    let (printed, said) = (
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let lines: Vec<&str> = printed.lines().collect();
    assert!(
        lines[0].starts_with("works") && lines[0].contains(" ready "),
        "{printed}"
    );
    assert!(
        lines[1].starts_with("missing")
            && lines[1].contains(" not_installed ")
            && lines[1].contains("`/no/such/adapter` is not there"),
        "{printed}"
    );
    assert!(
        lines[2].starts_with("offered") && lines[2].contains(" not_installed "),
        "{printed}"
    );
    assert!(
        lines[3].trim() == "install: npm install -g @agentclientprotocol/codex-acp",
        "{printed}"
    );
    assert!(!output.status.success());
    assert!(said.contains("1 agent(s) cannot be used"), "{said}");
    daemon.stop().await;
    fs::remove_dir_all(&dir).unwrap();
}

/// An adapter written by the test. It answers whatever the daemon asks, says back what it is
/// prompted with, and keeps the methods it was sent.
#[derive(Default)]
struct Scripted {
    launched: Arc<AtomicUsize>,
    heard: Arc<Mutex<Vec<String>>>,
}

impl Launcher for Scripted {
    fn launch(&self) -> std::io::Result<Running> {
        self.launched.fetch_add(1, Ordering::SeqCst);
        let (ours, mut theirs) = Link::pair();
        let heard = self.heard.clone();
        tokio::spawn(async move {
            let mut turn = 0;
            while let Some(message) = theirs.rx.recv().await {
                let method = message["method"].as_str().unwrap_or_default().to_owned();
                heard.lock().unwrap().push(method.clone());
                let Some(id) = message.get("id") else {
                    continue;
                };
                let session = message["params"]["sessionId"].clone();
                let result = match method.as_str() {
                    "initialize" => json!({
                        "protocolVersion": 2,
                        "capabilities": {"session": {"delete": {}}},
                        "info": {"name": "scripted-acp", "version": "1.0.0"},
                    }),
                    "session/new" => json!({"sessionId": "scripted-session"}),
                    "session/list" => json!({"sessions": []}),
                    "session/prompt" => {
                        turn += 1;
                        let text = format!(
                            "you said: {}",
                            message["params"]["prompt"][0]["text"]
                                .as_str()
                                .unwrap_or_default()
                        );
                        let update = json!({"sessionUpdate": "agent_message_chunk",
                            "messageId": format!("m{turn}"), "content": {"type": "text", "text": text}});
                        let said = json!({"jsonrpc": "2.0", "method": "session/update",
                            "params": {"sessionId": session, "update": update}});
                        if theirs.tx.send(said).await.is_err() {
                            return;
                        }
                        json!({})
                    }
                    _ => json!({}),
                };
                let answer = json!({"jsonrpc": "2.0", "id": id, "result": result});
                if theirs.tx.send(answer).await.is_err() {
                    return;
                }
            }
        });
        Ok(Running {
            link: ours,
            guard: None,
        })
    }
}

fn scripted(id: &str) -> (AgentSpec, Arc<AtomicUsize>, Arc<Mutex<Vec<String>>>) {
    let adapter = Scripted::default();
    let (launched, heard) = (adapter.launched.clone(), adapter.heard.clone());
    let spec = AgentSpec {
        id: id.into(),
        name: "Scripted".into(),
        harness: None,
        launcher: Arc::new(adapter),
    };
    (spec, launched, heard)
}

/// Naming a session, and stopping its turn, concern one agent. The others are left asleep.
#[tokio::test(flavor = "multi_thread")]
async fn naming_a_logged_session_and_cancelling_start_no_other_agent() {
    let dir = dir("asleep");
    let socket = dir.join("daemon.sock");
    let (first, _, heard) = scripted("first");
    let (other, other_launched, _) = scripted("other");
    let daemon = Daemon::start(&socket, Server::builder().agent(first).agent(other).start());

    let session = archipel(&socket, &["new", "--cwd", "/"]).await;
    assert_eq!(session.trim(), "scripted-session");
    archipel(&socket, &["prompt", "scripted", "hello"]).await;
    let shown = archipel(&socket, &["show", "scripted"]).await;
    assert!(shown.contains("you said: hello"), "{shown}");
    archipel(&socket, &["set", "scripted", "mode", "plan"]).await;
    archipel(&socket, &["cancel", "scripted"]).await;
    let heard = heard.lock().unwrap().clone();
    assert!(
        heard.contains(&"session/set_config_option".to_owned())
            && heard.last().map(String::as_str) == Some("session/cancel"),
        "{heard:?}"
    );
    assert_eq!(
        other_launched.load(Ordering::SeqCst),
        0,
        "the agent that has nothing to do with the session was started"
    );

    // A session that is in no log is looked for among the harnesses' own, which starts them.
    let none = refused(&socket, &["show", "nowhere"]).await;
    assert!(none.contains("no session starts with `nowhere`"), "{none}");
    assert_eq!(other_launched.load(Ordering::SeqCst), 1);
    daemon.stop().await;
    fs::remove_dir_all(&dir).unwrap();
}

/// Everything after the session is the message, even words that look like options.
#[tokio::test(flavor = "multi_thread")]
async fn the_words_of_a_prompt_are_not_read_as_options() {
    let dir = dir("words");
    let socket = dir.join("daemon.sock");
    let (agent, _, _) = scripted("only");
    let daemon = Daemon::start(&socket, Server::builder().agent(agent).start());
    archipel(&socket, &["new", "--cwd", "/"]).await;

    let sent = archipel(
        &socket,
        &[
            "prompt",
            "scripted",
            "what",
            "does",
            "-h",
            "do,",
            "and",
            "--home",
            "or",
            "--version",
        ],
    )
    .await;
    assert!(sent.starts_with("sent "), "{sent}");
    let shown = archipel(&socket, &["show", "scripted"]).await;
    assert!(
        shown.contains("what does -h do, and --home or --version"),
        "{shown}"
    );

    // `--watch` at the end is still the option, and after `--` it is a word like any other.
    let mut watched = Command::new(ARCHIPEL)
        .arg("--socket")
        .arg(&socket)
        .args(["prompt", "scripted", "again", "--watch"])
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut printed = String::new();
    printed_until(&mut watched, &mut printed, "you said: again").await;
    watched.kill().await.unwrap();
    drop(watched);
    archipel(&socket, &["prompt", "scripted", "--", "say", "--watch"]).await;
    let shown = archipel(&socket, &["show", "scripted"]).await;
    assert!(shown.contains("say --watch"), "{shown}");
    assert!(!shown.contains("again --watch"), "{shown}");

    // No message is not a message, and asking for help is not one either.
    let empty = refused(&socket, &["prompt", "scripted"]).await;
    assert!(empty.contains("what should the message say"), "{empty}");
    let help = archipel(&socket, &["prompt", "scripted", "--help"]).await;
    assert!(help.starts_with("archipel: talk to the archipel daemon"));
    let shown = archipel(&socket, &["show", "scripted"]).await;
    assert!(!shown.contains("--help"), "{shown}");
    daemon.stop().await;
    fs::remove_dir_all(&dir).unwrap();
}

/// A subagent ends its own work with `idle`. The turn it is part of goes on after that.
#[tokio::test(flavor = "multi_thread")]
async fn prompt_watch_follows_the_turn_past_the_end_of_a_subagent() {
    let dir = dir("subagent");
    let socket = dir.join("daemon.sock");
    let daemon = Daemon::start(
        &socket,
        Server::builder().agent(fake("claude", "subagent")).start(),
    );
    // The recorded steps: a new session, its mode, one prompt.
    let session = archipel(&socket, &["new", "--cwd", "/", "--mode", "default"]).await;
    let watched = archipel(&socket, &["prompt", session.trim(), "go", "--watch"]).await;

    let lines: Vec<&str> = watched.lines().collect();
    let child_idle = lines
        .iter()
        .position(|line| line.contains("(subagent) [state_update] idle"))
        .unwrap_or_else(|| panic!("the subagent's end is printed: {watched}"));
    let own_idle = lines
        .iter()
        .rposition(|line| line.contains("[state_update] idle") && !line.contains("(subagent)"))
        .unwrap_or_else(|| panic!("the turn's own end is printed: {watched}"));
    assert!(child_idle < own_idle, "{watched}");
    assert!(
        lines[child_idle + 1..own_idle]
            .iter()
            .any(|line| line.contains("[agent_message]") && !line.contains("(subagent)")),
        "what the agent said after its subagent is printed: {watched}"
    );
    assert_eq!(lines.last(), Some(&"-- idle"), "{watched}");
    assert_eq!(watched.matches("-- idle").count(), 1, "{watched}");
    daemon.stop().await;
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn answer_takes_one_of_the_options_of_the_open_request() {
    let dir = dir("answer");
    let socket = dir.join("daemon.sock");
    let daemon = Daemon::start(
        &socket,
        Server::builder()
            .agent(fake("claude", "approval_command"))
            .start(),
    );
    let session = archipel(&socket, &["new", "--cwd", "/", "--mode", "default"]).await;
    let session = session.trim();
    let nothing = refused(&socket, &["answer", session, "allow-once"]).await;
    assert!(
        nothing.contains("nothing is waiting for an answer"),
        "{nothing}"
    );

    let asked = archipel(&socket, &["prompt", session, "go", "--watch"]).await;
    assert!(asked.contains("option `allow-once`"), "{asked}");
    assert!(
        asked.trim_end().ends_with("-- waiting for an answer"),
        "{asked}"
    );

    // Something that is not among the options is not sent as an answer.
    let wrong = refused(&socket, &["answer", session, "no-such-option"]).await;
    assert!(
        wrong.contains("`no-such-option` is not one of the options")
            && wrong.contains("allow-once"),
        "{wrong}"
    );
    let still = refused(&socket, &["answer", session]).await;
    assert!(still.contains("which option"), "{still}");

    let answered = archipel(&socket, &["answer", session, "allow-once"]).await;
    assert!(
        answered.starts_with("answered ") && answered.contains("allow-once"),
        "{answered}"
    );
    let watched = archipel(&socket, &["watch", session, "--until-idle"]).await;
    assert!(watched.contains("[answered]"), "{watched}");
    let nothing = refused(&socket, &["answer", session, "allow-once"]).await;
    assert!(
        nothing.contains("nothing is waiting for an answer"),
        "{nothing}"
    );
    daemon.stop().await;
    fs::remove_dir_all(&dir).unwrap();
}

/// `watch` goes on over a daemon that restarts, and ends when going on cannot help.
#[tokio::test(flavor = "multi_thread")]
async fn watch_continues_after_a_restart_and_ends_when_the_session_is_gone() {
    let prompt = recorded("simple").header.prompts[0].clone();
    let dir = dir("watch");
    let socket = dir.join("daemon.sock");
    let log = dir.join("log.sqlite");
    let logging = || {
        Server::builder()
            .store(SqliteStore::open(&log).unwrap())
            .agent(fake("claude", "simple"))
            .start()
    };
    let daemon = Daemon::start(&socket, logging());
    let session = archipel(&socket, &["new", "--cwd", "/"]).await;
    let session = session.trim();
    archipel(&socket, &["prompt", session, &prompt]).await;

    let mut watching = Command::new(ARCHIPEL)
        .arg("--socket")
        .arg(&socket)
        .args(["watch", session])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut printed = String::new();
    printed_until(&mut watching, &mut printed, "[state_update] idle").await;

    // The daemon goes away and comes back with the same log.
    daemon.stop().await;
    printed_until(&mut watching, &mut printed, "connection lost at").await;
    let daemon = Daemon::start(&socket, logging());
    printed_until(&mut watching, &mut printed, "-- reconnected: delta").await;

    // It comes back once more, without its log: the session no longer exists. Trying again
    // would get the same answer for ever.
    daemon.stop().await;
    printed_until(&mut watching, &mut printed, "connection lost at").await;
    let daemon = Daemon::start(
        &socket,
        Server::builder().agent(fake("claude", "simple")).start(),
    );
    let ended = soon(watching.wait_with_output()).await.unwrap();
    assert!(
        !ended.status.success(),
        "it does not end as if all were well"
    );
    let said = String::from_utf8_lossy(&ended.stderr);
    assert!(said.starts_with("archipel: "), "{said}");
    daemon.stop().await;
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn watch_ends_when_its_session_is_deleted() {
    let dir = dir("deleted");
    let socket = dir.join("daemon.sock");
    let (agent, _, _) = scripted("only");
    let daemon = Daemon::start(&socket, Server::builder().agent(agent).start());
    archipel(&socket, &["new", "--cwd", "/"]).await;
    archipel(&socket, &["prompt", "scripted", "hello"]).await;
    let mut watching = Command::new(ARCHIPEL)
        .arg("--socket")
        .arg(&socket)
        .args(["watch", "scripted"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut printed = String::new();
    printed_until(&mut watching, &mut printed, "you said: hello").await;

    let params = r#"{"sessionId":"scripted-session"}"#;
    archipel(&socket, &["call", "session/delete", params]).await;
    let ended = soon(watching.wait_with_output()).await.unwrap();
    assert!(!ended.status.success());
    let said = String::from_utf8_lossy(&ended.stderr);
    assert!(said.contains("the session was deleted"), "{said}");
    daemon.stop().await;
    fs::remove_dir_all(&dir).unwrap();
}

/// `connect --stdio` between a socket that says one thing and closes, and a pipe.
#[tokio::test(flavor = "multi_thread")]
async fn connect_carries_the_last_message_of_either_side_before_it_ends() {
    let dir = dir("carry");
    let socket = dir.join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    for round in 0..20 {
        // The far side answers once and closes at once. The near side keeps its end open.
        let mut carrying = Command::new(ARCHIPEL)
            .arg("--socket")
            .arg(&socket)
            .args(["connect", "--stdio"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut stdin = carrying.stdin.take().unwrap();
        stdin.write_all(b"{\"id\":1}\n").await.unwrap();
        let (stream, _) = soon(listener.accept()).await.unwrap();
        let (reader, mut writer) = stream.into_split();
        let mut asked = String::new();
        soon(BufReader::new(reader).read_line(&mut asked))
            .await
            .unwrap();
        assert_eq!(asked, "{\"id\":1}\n");
        writer
            .write_all(b"{\"id\":1,\"result\":{}}\n")
            .await
            .unwrap();
        drop(writer);
        let ended = soon(carrying.wait_with_output()).await.unwrap();
        assert_eq!(
            String::from_utf8_lossy(&ended.stdout),
            "{\"id\":1,\"result\":{}}\n",
            "round {round}"
        );
        assert!(ended.status.success());
        drop(stdin);

        // The near side says one thing and closes at once.
        let mut carrying = Command::new(ARCHIPEL)
            .arg("--socket")
            .arg(&socket)
            .args(["connect", "--stdio"])
            .stdin(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut stdin = carrying.stdin.take().unwrap();
        stdin.write_all(b"{\"method\":\"last\"}\n").await.unwrap();
        drop(stdin);
        let (stream, _) = soon(listener.accept()).await.unwrap();
        let mut received = String::new();
        soon(BufReader::new(stream).read_to_string(&mut received))
            .await
            .unwrap();
        assert_eq!(received, "{\"method\":\"last\"}\n", "round {round}");
        assert!(soon(carrying.wait()).await.unwrap().success());
    }

    // It carries stdin and stdout and nothing else: say so, or it is not what was meant.
    let bare = refused(&socket, &["connect"]).await;
    assert!(bare.contains("usage: archipel connect --stdio"), "{bare}");
    fs::remove_dir_all(&dir).unwrap();
}

/// `archipel pair` against a WebSocket that knows one code.
#[tokio::test(flavor = "multi_thread")]
async fn pair_saves_the_token_for_its_owner_and_says_what_went_wrong_otherwise() {
    let dir = dir("pair");
    let authorize: ws::Authorize<()> =
        Arc::new(|presented| (presented == "pair:GOOD1").then_some(()));
    let server = ws::WsServer::bind("127.0.0.1:0".parse().unwrap(), authorize)
        .await
        .unwrap();
    let url = format!("ws://{}", server.local_addr().unwrap());
    let (links, mut accepted) = tokio::sync::mpsc::channel(4);
    tokio::spawn(server.run(links));
    tokio::spawn(async move {
        while let Some((mut link, ())) = accepted.recv().await {
            let Some(asked) = link.rx.recv().await else {
                continue;
            };
            let result =
                json!({"token": "t0ken", "scope": "observe", "name": asked["params"]["name"]});
            let answer: Value = json!({"jsonrpc": "2.0", "id": asked["id"], "result": result});
            let _ = link.tx.send(answer).await;
        }
    });
    let pair = |args: Vec<String>| async move {
        soon(Command::new(ARCHIPEL).arg("pair").args(args).output())
            .await
            .unwrap()
    };

    // An existing file that others could read is replaced by one they cannot.
    let saved = dir.join("token");
    fs::write(&saved, "old").unwrap();
    fs::set_permissions(&saved, fs::Permissions::from_mode(0o644)).unwrap();
    let save = saved.to_str().unwrap().to_owned();
    let args = [&url, "GOOD1", "--name", "phone", "--save", &save].map(str::to_owned);
    let paired = pair(args.to_vec()).await;
    assert!(
        paired.status.success(),
        "{}",
        String::from_utf8_lossy(&paired.stderr)
    );
    let printed = String::from_utf8_lossy(&paired.stdout);
    assert!(printed.contains("paired as `phone` (observe)"), "{printed}");
    assert_eq!(fs::read_to_string(&saved).unwrap(), "t0ken");
    let mode = fs::metadata(&saved).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    let wrong = pair(vec![url.clone(), "WRONG".to_owned()]).await;
    let said = String::from_utf8_lossy(&wrong.stderr);
    assert!(!wrong.status.success());
    assert!(said.contains("the daemon refused the code"), "{said}");

    // Nothing listens there. That is not the code's fault.
    let nobody = pair(vec!["ws://127.0.0.1:1".to_owned(), "GOOD1".to_owned()]).await;
    let said = String::from_utf8_lossy(&nobody.stderr);
    assert!(!nobody.status.success());
    assert!(
        said.contains("cannot reach a daemon at ws://127.0.0.1:1")
            && !said.contains("refused the code"),
        "{said}"
    );
    fs::remove_dir_all(&dir).unwrap();
}

/// What is wrong with a command line is said, and nothing else is done in its place.
#[tokio::test(flavor = "multi_thread")]
async fn a_command_line_that_cannot_be_meant_is_refused() {
    let dir = dir("refused");
    let socket = dir.join("daemon.sock");
    let (agent, _, _) = scripted("only");
    let daemon = Daemon::start(&socket, Server::builder().agent(agent).start());

    // An option given last has no value: it is not quietly left out.
    for args in [
        vec!["sessions", "--ws"],
        vec!["sessions", "--home"],
        vec!["new", "--cwd"],
        vec!["sessions", "--timeout"],
    ] {
        let said = refused(&socket, &args).await;
        assert!(said.contains("needs a value after it"), "{args:?}: {said}");
    }
    let said = refused(&socket, &["sessions", "--timeout", "soon"]).await;
    assert!(said.contains("not a number of seconds"), "{said}");
    archipel(&socket, &["sessions", "--timeout", "20"]).await;

    // With no home to look in and nothing that says where the daemon is.
    let nowhere = Command::new(ARCHIPEL)
        .arg("sessions")
        .env_remove("HOME")
        .env_remove("ARCHIPEL_HOME")
        .current_dir(&dir)
        .output();
    let nowhere = soon(nowhere).await.unwrap();
    let said = String::from_utf8_lossy(&nowhere.stderr);
    assert!(!nowhere.status.success());
    assert!(
        said.contains("HOME is not set") && said.contains("--home"),
        "{said}"
    );
    assert!(!dir.join(".archipel").exists());

    // A directory whose name is not text cannot be told to the agent. Not every file system
    // can hold such a name.
    let odd = dir.join(std::ffi::OsStr::from_bytes(b"caf\xe9"));
    if fs::create_dir(&odd).is_ok() {
        let output = soon(
            Command::new(ARCHIPEL)
                .arg("--socket")
                .arg(&socket)
                .args(["new", "--cwd"])
                .arg(&odd)
                .output(),
        )
        .await
        .unwrap();
        let said = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{said}");
        assert!(said.contains("not UTF-8"), "{said}");
    }
    daemon.stop().await;
    fs::remove_dir_all(&dir).unwrap();
}
