//! Starts the daemon program and checks how it starts, what it refuses to start on, and that
//! it goes on listening and stops cleanly.

use archipel_transport::{Link, local, ws};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Output, Stdio},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader, Lines},
    net::{TcpStream, UnixStream},
    process::{Child, ChildStderr, Command},
};

const ARCHIPELD: &str = env!("CARGO_BIN_EXE_archipeld");

/// A test waits this long at most, so that a fault fails it instead of hanging it.
async fn soon<T>(wait: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(30), wait)
        .await
        .expect("within 30 seconds")
}

fn recording() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../dev/testdata/transcripts/claude-v2/simple.ndjson")
}

fn home(name: &str) -> PathBuf {
    let home = std::env::temp_dir().join(format!("archipeld-start-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&home);
    home
}

fn daemon(home: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(ARCHIPELD);
    command
        .args(["--home", home.to_str().unwrap(), "--fake-speed", "0"])
        .arg("--fake")
        .arg(recording())
        .args(args)
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

/// A running daemon and what it says.
struct Running {
    child: Child,
    said: Lines<BufReader<ChildStderr>>,
    /// Everything read so far.
    heard: String,
}

impl Running {
    /// Starts the daemon and waits until it listens on its socket.
    async fn start(home: &Path, args: &[&str]) -> Self {
        let mut child = daemon(home, args).spawn().expect("the daemon starts");
        let said = BufReader::new(child.stderr.take().unwrap()).lines();
        let mut running = Self {
            child,
            said,
            heard: String::new(),
        };
        running.until("listening on").await;
        running
    }

    /// Reads what the daemon says until a line has `wanted` in it, and returns that line.
    async fn until(&mut self, wanted: &str) -> String {
        loop {
            let line = soon(self.said.next_line())
                .await
                .unwrap()
                .unwrap_or_else(|| panic!("the daemon ended before `{wanted}`: {}", self.heard));
            self.heard.push_str(&line);
            self.heard.push('\n');
            if line.contains(wanted) {
                return line;
            }
        }
    }

    /// The WebSocket address, for a daemon started with `--ws`.
    async fn ws(&mut self) -> String {
        let line = self.until("listening on ws://").await;
        let rest = line.split("listening on ").nth(1).unwrap();
        rest.split(' ').next().unwrap().to_owned()
    }
}

/// Runs the program to its end and returns how it ended.
async fn ended(command: &mut Command) -> Output {
    soon(command.stdout(Stdio::piped()).output()).await.unwrap()
}

/// What a start that must fail said.
async fn refused(command: &mut Command) -> String {
    let output = ended(command).await;
    let said = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(!output.status.success(), "it started: {said}");
    said
}

/// Sends a request and returns its answer, whatever else arrives before.
async fn call(link: &mut Link, id: u64, method: &str, params: Value) -> Value {
    let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
    link.tx.send(request).await.unwrap();
    loop {
        let message = soon(link.rx.recv()).await.expect("the connection is open");
        if message.get("method").is_none() && message["id"] == json!(id) {
            return message;
        }
    }
}

/// Whether the daemon on this socket answers a request.
async fn answers(socket: &Path) -> bool {
    let Ok(mut link) = local::connect(socket).await else {
        return false;
    };
    let hello = json!({"protocolVersion": 2});
    call(&mut link, 1, "initialize", hello).await["result"].is_object()
}

#[tokio::test]
async fn an_owner_token_file_without_a_token_lets_nobody_in() {
    let home = home("empty-token");
    fs::create_dir_all(&home).unwrap();

    // Left empty, as by a write that a full disk cut short: the WebSocket does not start.
    for content in ["", "\n", "short"] {
        fs::write(home.join("ws-token"), content).unwrap();
        let said = refused(&mut daemon(&home, &["--ws", "127.0.0.1:0"])).await;
        assert!(said.contains("ws-token"), "{said}");
        assert_eq!(fs::read_to_string(home.join("ws-token")).unwrap(), content);
        assert!(
            !home.join("daemon.sock").exists(),
            "nothing is left listening"
        );
    }

    // Emptied while the daemon runs: no connection gets in with nothing to show.
    fs::remove_file(home.join("ws-token")).unwrap();
    let mut running = Running::start(&home, &["--ws", "127.0.0.1:0"]).await;
    let url = running.ws().await;
    let token = fs::read_to_string(home.join("ws-token")).unwrap();
    let mode = fs::metadata(home.join("ws-token"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!((token.len(), mode), (64, 0o600));
    let mut owner = ws::connect(&url, &token).await.expect("the owner gets in");
    let welcome = call(&mut owner, 1, "initialize", json!({"protocolVersion": 2})).await;
    assert_eq!(welcome["result"]["_meta"]["archipel"]["scope"], "admin");

    for content in ["", "\n", "  \n"] {
        fs::write(home.join("ws-token"), content).unwrap();
        for presented in ["", " ", content.trim()] {
            assert!(
                ws::connect(&url, presented).await.is_err(),
                "{content:?} let {presented:?} in"
            );
        }
        // A connection that sends no token header at all.
        let mut bare = TcpStream::connect(url.trim_start_matches("ws://"))
            .await
            .unwrap();
        tokio::io::AsyncWriteExt::write_all(
            &mut bare,
            b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
              Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
        )
        .await
        .unwrap();
        let mut answer = [0u8; 12];
        soon(bare.read_exact(&mut answer)).await.unwrap();
        assert_eq!(&answer, b"HTTP/1.1 401");
        assert!(ws::connect(&url, &token).await.is_err(), "the old token");
    }
    drop(running);
    let _ = fs::remove_dir_all(&home);
}

/// After a daemon was killed, several apps may each start one at the same moment.
#[tokio::test(flavor = "multi_thread")]
async fn of_daemons_started_together_on_one_home_one_runs() {
    let home = home("together");
    fs::create_dir_all(&home).unwrap();
    for round in 0..3 {
        // What a killed daemon leaves: a socket file nobody listens on.
        let _ = fs::remove_file(home.join("daemon.sock"));
        drop(std::os::unix::net::UnixListener::bind(home.join("daemon.sock")).unwrap());

        let mut started: Vec<Child> = (0..6)
            .map(|_| daemon(&home, &[]).spawn().unwrap())
            .collect();
        let mut listening = Vec::new();
        for (index, child) in started.iter_mut().enumerate() {
            let mut said = BufReader::new(child.stderr.take().unwrap()).lines();
            // Each either listens or ends saying why not.
            let mut heard = String::new();
            while let Some(line) = soon(said.next_line()).await.unwrap() {
                heard.push_str(&line);
                if line.starts_with("archipeld: listening on") {
                    listening.push(index);
                    break;
                }
            }
            if listening.last() != Some(&index) {
                assert!(heard.contains("already listening"), "{heard}");
                assert!(!soon(child.wait()).await.unwrap().success());
            }
        }
        assert_eq!(listening.len(), 1, "round {round}");
        assert!(answers(&home.join("daemon.sock")).await, "round {round}");

        // The ones that were refused took nothing with them when they ended.
        assert!(home.join("daemon.sock").exists());
        for mut child in started {
            child.kill().await.unwrap();
        }
    }
    let _ = fs::remove_dir_all(&home);
}

#[tokio::test]
async fn a_file_where_the_socket_goes_is_left_alone() {
    let home = home("not-a-socket");
    fs::create_dir_all(&home).unwrap();
    fs::write(home.join("daemon.sock"), "notes").unwrap();
    let said = refused(&mut daemon(&home, &[])).await;
    assert!(said.contains("not a socket"), "{said}");
    assert_eq!(
        fs::read_to_string(home.join("daemon.sock")).unwrap(),
        "notes"
    );
    let _ = fs::remove_dir_all(&home);
}

/// With few file descriptors to go round, connections that cannot be accepted are waited out.
/// The daemon neither ends nor stops listening.
#[tokio::test(flavor = "multi_thread")]
async fn running_out_of_file_descriptors_does_not_end_the_listening() {
    let home = home("descriptors");
    fs::create_dir_all(&home).unwrap();
    let script = format!(
        "ulimit -n 48 && exec {ARCHIPELD} --home {} --ws 127.0.0.1:0 --fake {}",
        home.display(),
        recording().display()
    );
    let mut child = Command::new("sh")
        .args(["-c", &script])
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let said = BufReader::new(child.stderr.take().unwrap()).lines();
    let mut running = Running {
        child,
        said,
        heard: String::new(),
    };
    running.until("listening on").await;
    let url = running.ws().await;
    let socket = home.join("daemon.sock");
    let token = fs::read_to_string(home.join("ws-token")).unwrap();

    // More connections than it has descriptors for, on both doors, and none of them leaves.
    let mut held_local = Vec::new();
    let mut held_ws = Vec::new();
    for _ in 0..60 {
        held_local.push(UnixStream::connect(&socket).await.unwrap());
        if let Ok(stream) = TcpStream::connect(url.trim_start_matches("ws://")).await {
            held_ws.push(stream);
        }
    }
    running.until("cannot accept a").await;
    assert!(
        running.child.try_wait().unwrap().is_none(),
        "the daemon ended: {}",
        running.heard
    );

    // They leave. Both doors open again.
    drop((held_local, held_ws));
    soon(async {
        while !answers(&socket).await {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        loop {
            if let Ok(mut owner) = ws::connect(&url, &token).await {
                let welcome =
                    call(&mut owner, 1, "initialize", json!({"protocolVersion": 2})).await;
                assert!(welcome["result"].is_object(), "{welcome}");
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(running.child.try_wait().unwrap().is_none());
    drop(running);
    let _ = fs::remove_dir_all(&home);
}

/// What the daemon says of its work goes to stderr from the level asked for, next to what
/// the program itself says, which no level silences.
#[tokio::test]
async fn how_much_the_daemon_says_is_set_by_an_option_or_the_environment() {
    let home = home("log");
    let quiet = |args: &[&str], level: Option<&str>| {
        let mut command = daemon(&home, args);
        match level {
            Some(level) => command.env("ARCHIPEL_LOG", level),
            None => command.env_remove("ARCHIPEL_LOG"),
        };
        command
    };
    let start = |mut command: Command| async move {
        let mut child = command.spawn().expect("the daemon starts");
        let said = BufReader::new(child.stderr.take().unwrap()).lines();
        let mut running = Running {
            child,
            said,
            heard: String::new(),
        };
        running.until("listening on").await;
        running
    };

    // Left alone: what an owner wants to know, and no more.
    // The next one starts on the same home, so each is seen to end.
    let mut running = start(quiet(&[], None)).await;
    let heard = &running.heard;
    assert!(
        heard.contains(" INFO archipeld: archipeld starts"),
        "{heard}"
    );
    assert!(!heard.contains("DEBUG"), "{heard}");
    assert!(answers(&home.join("daemon.sock")).await);
    let connected = running.until("an app connected").await;
    assert!(
        connected.contains(" INFO archipel_server") && connected.contains("scope=\"admin\""),
        "{connected}"
    );
    soon(running.child.kill()).await.unwrap();

    let mut running = start(quiet(&["--log", "debug"], None)).await;
    let heard = &running.heard;
    assert!(heard.contains("DEBUG archipel_store_sqlite:"), "{heard}");
    soon(running.child.kill()).await.unwrap();

    // Nothing of its work, and still where it listens: programs read that line.
    let mut running = start(quiet(&[], Some("off"))).await;
    let heard = &running.heard;
    assert!(!heard.contains("INFO"), "{heard}");
    assert!(heard.contains("archipeld: listening on"), "{heard}");
    soon(running.child.kill()).await.unwrap();

    // The option says more than the environment, and one part can have its own level.
    let only_the_store = "off,archipel_store_sqlite=debug";
    let mut running = start(quiet(&["--log", only_the_store], Some("trace"))).await;
    let heard = &running.heard;
    assert!(heard.contains("DEBUG archipel_store_sqlite:"), "{heard}");
    assert!(!heard.contains("INFO"), "{heard}");
    soon(running.child.kill()).await.unwrap();

    // A level nobody could mean stops the start, wherever it was given.
    let said = refused(&mut quiet(&["--log", "loud"], None)).await;
    assert!(
        said.contains("--log loud") && said.contains("debug"),
        "{said}"
    );
    let said = refused(&mut quiet(&[], Some("archipel_server"))).await;
    assert!(said.contains("ARCHIPEL_LOG"), "{said}");
    let _ = fs::remove_dir_all(&home);
}

/// A closed terminal stops the daemon the way Ctrl-C does: on purpose, and cleaned up.
#[tokio::test]
async fn a_hangup_stops_the_daemon_cleanly() {
    let home = home("hangup");
    let mut running = Running::start(&home, &[]).await;
    assert!(answers(&home.join("daemon.sock")).await);
    let pid = running.child.id().unwrap().to_string();
    let sent = Command::new("kill").args(["-HUP", &pid]).status();
    assert!(soon(sent).await.unwrap().success());
    running.until("stopping").await;
    let status = soon(running.child.wait()).await.unwrap();
    assert!(status.success(), "{status}");
    assert!(!home.join("daemon.sock").exists(), "the socket is removed");
    let _ = fs::remove_dir_all(&home);
}

#[tokio::test]
async fn the_home_is_closed_to_others_by_a_daemon_and_left_as_found_by_the_other_commands() {
    let home = home("permissions");
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;

    // Made by the program: owner-only from the start, whatever the command.
    let made = home.join("made");
    let listed =
        ended(Command::new(ARCHIPELD).args(["--home", made.to_str().unwrap(), "token", "list"]))
            .await;
    assert!(listed.status.success());
    assert_eq!(mode(&made), 0o700);

    // There already, and open to others: a command that only reads or writes a list leaves it.
    let shared = home.join("shared");
    fs::create_dir_all(&shared).unwrap();
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o755)).unwrap();
    let args = ["--home", shared.to_str().unwrap()];
    for command in [
        vec!["token", "list"],
        vec!["token", "add", "a"],
        vec!["pair"],
        vec!["addons"],
    ] {
        let output = ended(Command::new(ARCHIPELD).args(args).args(&command)).await;
        assert!(output.status.success(), "{command:?}");
        assert_eq!(mode(&shared), 0o755, "{command:?}");
    }
    // A daemon about to put its socket there closes it, and says so.
    let mut running = Running::start(&shared, &[]).await;
    assert!(
        running.heard.contains("was open to other users"),
        "{}",
        running.heard
    );
    assert_eq!(mode(&shared), 0o700);
    running.child.kill().await.unwrap();
    let again = Running::start(&shared, &[]).await;
    assert!(
        !again.heard.contains("was open to other users"),
        "said once"
    );
    drop(again);
    let _ = fs::remove_dir_all(&home);
}

#[tokio::test]
async fn a_command_line_or_config_that_cannot_be_meant_is_refused() {
    let home = home("refused");
    fs::create_dir_all(&home).unwrap();
    let at_home = || {
        let mut command = Command::new(ARCHIPELD);
        command.args(["--home", home.to_str().unwrap()]);
        command
    };
    let with_config = |config: &str| {
        fs::write(home.join("config.json"), config).unwrap();
        at_home()
    };

    // Options that would do nothing as given.
    for (args, why) in [
        (vec!["--ws-origin", "http://localhost:5173"], "--ws ADDR"),
        (vec!["--ws-exposed"], "--ws ADDR"),
        (vec!["--fake-speed", "0"], "--fake"),
        (vec!["--ws"], "needs a value"),
        (vec!["--fake"], "needs a value"),
        (vec!["pair", "--minutes"], "needs a value"),
        (vec!["pair", "--minutes", "soon"], "--minutes soon"),
        (vec!["pair", "--name", "two\nlines"], "name"),
        (
            vec!["token", "add", "phone", "--scope", "everything"],
            "unknown scope",
        ),
        (vec!["token", "add"], "usage: archipeld token"),
        (vec!["token", "remove", "nobody"], "no token named `nobody`"),
    ] {
        let said = refused(at_home().args(&args)).await;
        assert!(said.contains(why), "{args:?}: {said}");
    }
    assert!(
        ended(at_home().args(["token", "add", "phone"]))
            .await
            .status
            .success()
    );
    let taken = refused(at_home().args(["token", "add", "phone"])).await;
    assert!(taken.contains("a token named `phone` exists"), "{taken}");
    assert!(!home.join("daemon.sock").exists());

    // Nothing says where the home is.
    let nowhere = Command::new(ARCHIPELD)
        .env_remove("HOME")
        .env_remove("ARCHIPEL_HOME")
        .current_dir(&home)
        .args(["token", "list"])
        .output();
    let nowhere = soon(nowhere).await.unwrap();
    let said = String::from_utf8_lossy(&nowhere.stderr);
    assert!(!nowhere.status.success());
    assert!(said.contains("HOME is not set"), "{said}");
    assert!(
        !home.join(".archipel").exists(),
        "no home in the current directory"
    );

    // Two agents under one id: the second would take the place of the first.
    let twice = r#"{"agents": [{"id": "a", "command": "one"}, {"id": "a", "command": "two"}]}"#;
    let said = refused(with_config(twice).arg("addons")).await;
    assert!(said.contains("two agents have the id `a`"), "{said}");

    // Settings of another profile, which this agent would ignore.
    for (agent, setting) in [
        (r#"{"id": "a", "command": "x", "model": "m"}"#, "`model`"),
        (
            r#"{"id": "a", "command": "x", "idleSeconds": 5}"#,
            "`idleSeconds`",
        ),
        (
            r#"{"id": "a", "profile": "claude", "command": "x", "protocol": 2}"#,
            "`protocol`",
        ),
        (
            r#"{"id": "a", "profile": "pi", "command": "x", "protocol": 1}"#,
            "`protocol`",
        ),
    ] {
        let said = refused(with_config(&format!(r#"{{"agents": [{agent}]}}"#)).arg("addons")).await;
        assert!(
            said.contains(setting) && said.contains("agent `a`"),
            "{said}"
        );
    }
    let pi = r#"{"agents": [{"id": "p", "profile": "pi", "command": "x", "model": "m", "idleSeconds": 5},
        {"id": "o", "command": "x", "protocol": 2}]}"#;
    assert!(ended(with_config(pi).arg("addons")).await.status.success());
    let _ = fs::remove_dir_all(&home);
}

/// A config may say less than everything: without `agents` it has the usual one. And what it
/// says about addons holds for a fake agent too.
#[tokio::test]
async fn a_config_without_agents_is_read_for_what_it_says() {
    let home = home("config");
    fs::create_dir_all(&home).unwrap();
    let listed =
        ended(Command::new(ARCHIPELD).args(["--home", home.to_str().unwrap(), "addons"])).await;
    let listed = String::from_utf8_lossy(&listed.stdout).into_owned();
    // Any fix will do: they are on unless switched off.
    let fix = listed
        .lines()
        .find_map(|line| line.strip_suffix("  on  (fix)"))
        .expect("a fix that is on")
        .to_owned();

    fs::write(
        home.join("config.json"),
        format!(r#"{{"addons": {{"{fix}": false}}}}"#),
    )
    .unwrap();
    let listed =
        ended(Command::new(ARCHIPELD).args(["--home", home.to_str().unwrap(), "addons"])).await;
    assert!(
        listed.status.success(),
        "{}",
        String::from_utf8_lossy(&listed.stderr)
    );
    let listed = String::from_utf8_lossy(&listed.stdout).into_owned();
    assert!(listed.contains(&format!("{fix}  off  (fix)")), "{listed}");

    let running = Running::start(&home, &[]).await;
    assert!(
        running.heard.contains("agent `claude` (Fake"),
        "{}",
        running.heard
    );
    assert!(
        running.heard.contains("archipeld: addon `"),
        "{}",
        running.heard
    );
    assert!(
        !running.heard.contains(&format!("addon `{fix}`")),
        "{}",
        running.heard
    );
    drop(running);
    let _ = fs::remove_dir_all(&home);
}
