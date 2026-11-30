//! How the daemon program and its adapters end: the adapters get their time to end, a second
//! signal does not wait for them, a daemon whose own work has ended does not go on
//! listening, an adapter that does not answer when started is given up after the time the
//! config says, and one that ends as it starts tells the app why.

use archipel_server::{
    Addon,
    addon::{AppRequest, Cx, Info, Kind, Verdict},
};
use archipel_transport::{Link, local};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader, Lines},
    process::{Child, ChildStderr, Command},
};

const ARCHIPELD: &str = env!("CARGO_BIN_EXE_archipeld");

/// A test waits this long at most, so that a fault fails it instead of hanging it.
async fn soon<T>(wait: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(30), wait)
        .await
        .expect("within 30 seconds")
}

fn home(name: &str) -> PathBuf {
    let home = std::env::temp_dir().join(format!("archipeld-stop-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&home);
    fs::create_dir_all(&home).unwrap();
    home
}

/// Waits until `path` is there and has something in it, and returns that.
async fn written(path: &Path) -> String {
    soon(async {
        loop {
            match fs::read_to_string(path) {
                Ok(text) if text.ends_with('\n') => return text.trim().to_owned(),
                _ => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
    })
    .await
}

/// A daemon whose one agent is the shell script `script`, with `extra` in its config entry.
/// The script finds the folder to write into in `$OUT`.
struct Daemon {
    child: Child,
    said: Lines<BufReader<ChildStderr>>,
    home: PathBuf,
}

impl Daemon {
    async fn start(name: &str, script: &str, extra: Value, config: Value) -> Self {
        let home = home(name);
        let mut agent = json!({"id": "scripted", "command": "sh", "args": ["-c", script],
            "env": {"OUT": home.to_str().unwrap()}});
        for (key, value) in extra.as_object().into_iter().flatten() {
            agent[key] = value.clone();
        }
        let mut config = config;
        config["agents"] = json!([agent]);
        fs::write(home.join("config.json"), config.to_string()).unwrap();
        let mut child = Command::new(ARCHIPELD)
            .args(["--home", home.to_str().unwrap()])
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("the daemon starts");
        let said = BufReader::new(child.stderr.take().unwrap()).lines();
        let mut daemon = Self { child, said, home };
        daemon.until("listening on").await;
        daemon
    }

    /// Reads what the daemon says until a line has `wanted` in it.
    async fn until(&mut self, wanted: &str) {
        let mut heard = String::new();
        loop {
            let line = soon(self.said.next_line())
                .await
                .unwrap()
                .unwrap_or_else(|| panic!("the daemon ended before `{wanted}`: {heard}"));
            heard.push_str(&line);
            heard.push('\n');
            if line.contains(wanted) {
                return;
            }
        }
    }

    /// Everything the daemon still says, to its end.
    async fn rest(&mut self) -> String {
        let mut rest = String::new();
        let said = self.said.get_mut();
        soon(said.read_to_string(&mut rest)).await.unwrap();
        rest
    }

    /// Asks the daemon for something that needs its agent, which starts the adapter, and
    /// returns the connection the request waits on.
    async fn wake(&self) -> Link {
        let link = local::connect(&self.home.join("daemon.sock"))
            .await
            .unwrap();
        let hello = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": 2}});
        link.tx.send(hello).await.unwrap();
        link
    }

    async fn signal(&self, signal: &str) {
        let pid = self.child.id().unwrap().to_string();
        let sent = Command::new("kill").args([signal, &pid]).status();
        assert!(soon(sent).await.unwrap().success());
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home);
    }
}

/// Whether a process still runs.
fn runs(pid: &str) -> bool {
    std::process::Command::new("ps")
        .args(["-o", "pid=", "-p", pid])
        .output()
        .is_ok_and(|output| output.status.success())
}

/// An adapter that, asked to end, takes half a second to put things in order and says so.
/// It never answers anything: being started is all the tests need of it.
const TIDY: &str = r#"trap 'sleep 0.5; echo tidied > "$OUT/tidied"; exit 0' TERM
echo $$ > "$OUT/up"
while :; do sleep 0.1 & wait $!; done"#;

/// A daemon that is stopped gives its adapters the time they are allowed to end by
/// themselves, and exits when the last has: it does not exit under them, which would kill
/// them at once. The same when a translator stands between the daemon and the adapter.
#[tokio::test]
async fn a_stopped_daemon_lets_its_adapters_end_before_it_exits() {
    for (name, extra) in [
        ("direct", json!({"protocol": 2})),
        ("translated", json!({})),
    ] {
        let mut daemon = Daemon::start(&format!("tidy-{name}"), TIDY, extra, json!({})).await;
        let _waiting = daemon.wake().await;
        let adapter = written(&daemon.home.join("up")).await;

        daemon.signal("-TERM").await;
        let asked = Instant::now();
        let status = soon(daemon.child.wait()).await.unwrap();
        assert!(status.success(), "{name}: {status}");
        assert_eq!(
            written(&daemon.home.join("tidied")).await,
            "tidied",
            "{name}"
        );
        assert!(!runs(&adapter), "{name}: the adapter is gone");
        // It waited for the adapter, not for the whole of the time adapters are allowed.
        assert!(
            asked.elapsed() < Duration::from_millis(2500),
            "{name}: {:?}",
            asked.elapsed()
        );
    }
}

/// An adapter that will not end when asked.
const STUBBORN: &str = r#"trap '' TERM
echo $$ > "$OUT/up"
while :; do sleep 0.1; done"#;

/// A second signal stops the daemon at once, also while it waits for its adapters. What is
/// left of them is killed as the program exits.
#[tokio::test]
async fn a_second_signal_does_not_wait_for_the_adapters() {
    let extra = json!({"protocol": 2});
    let mut daemon = Daemon::start("stubborn", STUBBORN, extra, json!({})).await;
    let _waiting = daemon.wake().await;
    let adapter = written(&daemon.home.join("up")).await;

    daemon.signal("-TERM").await;
    daemon.until("stopping").await;
    // The daemon is waiting for the adapter now, which has two seconds and ignores them.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(daemon.child.try_wait().unwrap().is_none(), "it waits");
    daemon.signal("-TERM").await;
    let asked = Instant::now();
    let status = soon(daemon.child.wait()).await.unwrap();
    assert!(
        asked.elapsed() < Duration::from_secs(1),
        "{:?}",
        asked.elapsed()
    );
    assert!(!status.success(), "{status}");
    let said = daemon.rest().await;
    assert!(said.contains("second signal"), "{said}");
    soon(async {
        while runs(&adapter) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
}

/// Without a second signal the daemon waits out an adapter that will not end, for the time
/// adapters are allowed and no longer, and the adapter is killed.
#[tokio::test]
async fn an_adapter_that_will_not_end_is_killed_after_its_time() {
    let extra = json!({"protocol": 2});
    let mut daemon = Daemon::start("killed", STUBBORN, extra, json!({})).await;
    let _waiting = daemon.wake().await;
    let adapter = written(&daemon.home.join("up")).await;

    daemon.signal("-TERM").await;
    let asked = Instant::now();
    let status = soon(daemon.child.wait()).await.unwrap();
    assert!(status.success(), "{status}");
    assert!(
        asked.elapsed() >= Duration::from_secs(1),
        "it was given time"
    );
    assert!(
        asked.elapsed() < Duration::from_secs(8),
        "{:?}",
        asked.elapsed()
    );
    assert!(!runs(&adapter), "the adapter is gone");
}

/// `startTimeoutSeconds` in the config is how long an adapter may take to answer when it is
/// started. With the default of a minute this request would outlast the test's patience.
#[tokio::test]
async fn an_adapter_that_does_not_answer_is_given_up_after_the_time_in_the_config() {
    let config = json!({"startTimeoutSeconds": 1});
    let extra = json!({"protocol": 2});
    let daemon = Daemon::start("mute", STUBBORN, extra, config).await;
    let asked = Instant::now();
    let mut link = daemon.wake().await;
    // The app's own `initialize` is answered without the agent. A new session needs it.
    let hello = soon(link.rx.recv()).await.expect("an answer");
    assert!(hello["result"].is_object(), "{hello}");
    let new = json!({"jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {"cwd": "/"}});
    link.tx.send(new).await.unwrap();
    let answer = soon(link.rx.recv()).await.expect("an answer");
    assert!(
        answer["error"]["message"]
            .as_str()
            .is_some_and(|why| why.contains("did not answer `initialize` in time")),
        "{answer}"
    );
    assert!(
        asked.elapsed() < Duration::from_secs(20),
        "{:?}",
        asked.elapsed()
    );

    // No time at all is refused: no agent could meet it.
    fs::write(
        daemon.home.join("config.json"),
        r#"{"startTimeoutSeconds": 0}"#,
    )
    .unwrap();
    let home = daemon.home.to_str().unwrap();
    let refused = Command::new(ARCHIPELD)
        .args(["--home", home, "addons"])
        .output();
    let refused = soon(refused).await.unwrap();
    let said = String::from_utf8_lossy(&refused.stderr);
    assert!(
        !refused.status.success() && said.contains("startTimeoutSeconds"),
        "{said}"
    );
}

/// An adapter that cannot start, and says why the way programs do.
const BROKEN: &str = r#"echo "starting" >&2; echo "no such model: gpt-9" >&2; exit 3"#;

/// An adapter that ends as it starts leaves its reason on stderr. The app that needed it
/// gets that reason, and so does whoever asks how the agents are: not only "the agent
/// process stopped", with the reason in a terminal nobody may be reading.
#[tokio::test]
async fn an_adapter_that_ends_as_it_starts_tells_the_app_why() {
    for (name, extra) in [
        ("direct", json!({"protocol": 2})),
        ("translated", json!({})),
    ] {
        let daemon = Daemon::start(&format!("broken-{name}"), BROKEN, extra, json!({})).await;
        let mut link = daemon.wake().await;
        let hello = soon(link.rx.recv()).await.expect("an answer");
        assert!(hello["result"].is_object(), "{name}: {hello}");

        let new =
            json!({"jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {"cwd": "/"}});
        link.tx.send(new).await.unwrap();
        let refused = soon(link.rx.recv()).await.expect("an answer");
        let why = refused["error"]["message"].as_str().unwrap_or_default();
        assert!(why.contains("exit status: 3"), "{name}: {refused}");
        assert!(why.ends_with("no such model: gpt-9"), "{name}: {refused}");

        let agents =
            json!({"jsonrpc": "2.0", "id": 3, "method": "_archipel/agents/list", "params": {}});
        link.tx.send(agents).await.unwrap();
        let listed = soon(link.rx.recv()).await.expect("an answer");
        let agent = &listed["result"]["agents"][0];
        assert_eq!(agent["readiness"], "error", "{name}: {listed}");
        let detail = agent["detail"].as_str().unwrap_or_default();
        assert!(detail.contains("no such model: gpt-9"), "{name}: {listed}");
    }
}

/// Panics when an app calls `_x/test/fail`.
struct Faulty;

impl Addon for Faulty {
    fn info(&self) -> Info {
        Info {
            id: "test.faulty",
            kind: Kind::Fix,
            summary: "Fails when asked to.",
            because: "A test needs a daemon whose task ends.",
            until: "Never.",
            scenario: None,
        }
    }

    fn app_request(&mut self, _cx: &mut Cx<'_>, request: &mut AppRequest<'_>) -> Verdict {
        assert!(request.method != "_x/test/fail", "the addon met its fault");
        Verdict::Pass
    }
}

/// Addons run in the daemon's own task, so a panic in one ends the daemon. The program then
/// ends too, with a failure that says why: it does not go on taking connections that
/// nothing serves, looking healthy to whatever started it.
#[tokio::test]
async fn a_daemon_whose_work_has_ended_exits_with_the_reason() {
    let home = home("faulty");
    let recording = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../dev/testdata/transcripts/claude-v2/simple.ndjson");
    let args = [
        "--home",
        home.to_str().unwrap(),
        "--fake",
        recording.to_str().unwrap(),
    ];
    let args = args.map(str::to_owned).to_vec();
    let program = tokio::spawn(archipeld::run(args, vec![Box::new(Faulty)]));

    let socket = home.join("daemon.sock");
    let mut link = soon(async {
        loop {
            match local::connect(&socket).await {
                Ok(link) => return link,
                Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
    })
    .await;
    // It serves, until the addon fails.
    let agents =
        json!({"jsonrpc": "2.0", "id": 1, "method": "_archipel/agents/list", "params": {}});
    link.tx.send(agents).await.unwrap();
    let listed = soon(link.rx.recv()).await.expect("an answer");
    assert!(listed["result"]["agents"].is_array(), "{listed}");
    assert!(!program.is_finished());
    let fail = json!({"jsonrpc": "2.0", "id": 2, "method": "_x/test/fail", "params": {}});
    link.tx.send(fail).await.unwrap();

    let ended = soon(program)
        .await
        .expect("the program itself does not panic");
    let why = ended.expect_err("a failure").to_string();
    assert!(
        why.contains("panicked") && why.contains("the addon met its fault"),
        "{why}"
    );
    assert!(!socket.exists(), "the socket is removed");
    let _ = fs::remove_dir_all(&home);
}
