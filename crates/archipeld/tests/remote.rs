//! Starts the daemon program and checks what a remote client goes through: pairing with a
//! one-time code, a token with a scope, and revoking it.

use archipel_transport::ws;
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
};

const ARCHIPELD: &str = env!("CARGO_BIN_EXE_archipeld");

async fn start(home: &Path) -> (Child, String) {
    let recording = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../dev/testdata/transcripts/claude-v2/simple.ndjson");
    let mut daemon = Command::new(ARCHIPELD)
        .args([
            "--home",
            home.to_str().unwrap(),
            "--ws",
            "127.0.0.1:0",
            "--fake",
        ])
        .arg(recording)
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("the daemon starts");
    let mut lines = BufReader::new(daemon.stderr.take().unwrap()).lines();
    while let Some(line) = lines.next_line().await.unwrap() {
        if let Some(rest) = line.split("listening on ws://").nth(1) {
            let address = rest.split(' ').next().unwrap();
            return (daemon, format!("ws://{address}"));
        }
    }
    panic!("the daemon did not say where it listens");
}

/// Runs a `archipeld` subcommand on the same home and returns what it printed.
async fn archipeld(home: &Path, args: &[&str]) -> String {
    let output = Command::new(ARCHIPELD)
        .args(["--home", home.to_str().unwrap()])
        .args(args)
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

async fn call(link: &mut archipel_transport::Link, method: &str, params: Value) -> Value {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
    link.tx.send(request).await.unwrap();
    // The answer to this request, whatever else the daemon says meanwhile.
    loop {
        let message = tokio::time::timeout(std::time::Duration::from_secs(10), link.rx.recv())
            .await
            .expect("an answer within 10 seconds")
            .expect("the connection is open");
        if message.get("method").is_none() && message["id"] == json!(id) {
            return message;
        }
    }
}

fn home(name: &str) -> PathBuf {
    let home = std::env::temp_dir().join(format!("archipeld-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&home);
    home
}

#[tokio::test]
async fn an_app_pairs_with_a_one_time_code_and_gets_a_token_of_its_own() {
    let home = home("pair");
    let (_daemon, url) = start(&home).await;

    let code = archipeld(&home, &["pair", "--scope", "observe", "--name", "phone"]).await;
    assert_eq!(
        code.len(),
        11,
        "five characters, a dash, five characters: {code}"
    );

    // A wrong code gets nothing. The right one, typed in lower case without the dash, works.
    assert!(ws::connect(&url, "pair:AAAAA-AAAAA").await.is_err());
    let typed = code.replace('-', "").to_lowercase();
    let mut pairing = ws::connect(&url, &format!("pair:{typed}"))
        .await
        .expect("accepted");
    // The pairing connection can do one thing only.
    let refused = call(&mut pairing, "_archipel/sessions/list", json!({})).await;
    assert_eq!(refused["error"]["code"], json!(-32003));
    // The name it asks for is shown to the owner later: not any length, not any characters.
    for name in ["x".repeat(5000), "two\nlines".to_owned()] {
        let refused = call(&mut pairing, "_archipel/pair", json!({"name": name})).await;
        assert_eq!(refused["error"]["code"], json!(-32602), "{refused}");
    }
    let paired = call(&mut pairing, "_archipel/pair", json!({})).await;
    let token = paired["result"]["token"]
        .as_str()
        .expect("a token")
        .to_owned();
    assert_eq!(paired["result"]["scope"], json!("observe"));
    assert_eq!(paired["result"]["name"], json!("phone"));

    // The code is spent.
    assert!(ws::connect(&url, &format!("pair:{code}")).await.is_err());

    // The token works, with the scope the code was made for.
    let mut app = ws::connect(&url, &token)
        .await
        .expect("the token is accepted");
    let welcome = call(&mut app, "initialize", json!({"protocolVersion": 2})).await;
    assert_eq!(
        welcome["result"]["_meta"]["archipel"]["scope"],
        json!("observe")
    );
    let refused = call(
        &mut app,
        "session/new",
        json!({"cwd": "/", "mcpServers": []}),
    )
    .await;
    assert_eq!(refused["error"]["code"], json!(-32003));

    // The daemon keeps the token's hash, not the token.
    let stored = fs::read_to_string(home.join("tokens.json")).unwrap();
    assert!(
        !stored.contains(&token) && stored.contains("\"hash\""),
        "{stored}"
    );
    assert_eq!(
        archipeld(&home, &["token", "list"]).await,
        format!("{:<20} observe", "phone")
    );

    // Revoking it takes effect at once, without restarting the daemon.
    archipeld(&home, &["token", "remove", "phone"]).await;
    assert!(ws::connect(&url, &token).await.is_err());
    fs::remove_dir_all(&home).unwrap();
}

#[tokio::test]
async fn a_code_expires() {
    let home = home("expire");
    let (_daemon, url) = start(&home).await;
    let code = archipeld(&home, &["pair", "--minutes", "0"]).await;
    assert!(ws::connect(&url, &format!("pair:{code}")).await.is_err());
    fs::remove_dir_all(&home).unwrap();
}

/// The WebSocket is not encrypted: the daemon does not put it on the network. (That
/// `--ws-exposed` lifts this is checked next to the rule, without opening a port to the network.)
#[tokio::test]
async fn a_websocket_other_machines_can_reach_is_refused() {
    let dir = home("exposed");
    let refused = Command::new(ARCHIPELD)
        .args(["--home", dir.to_str().unwrap(), "--ws", "0.0.0.0:0"])
        .output()
        .await
        .unwrap();
    assert!(!refused.status.success());
    let said = String::from_utf8_lossy(&refused.stderr);
    assert!(
        said.contains("loopback") && said.contains("--ws-exposed"),
        "{said}"
    );
    assert!(
        !dir.join("daemon.sock").exists(),
        "it stopped before listening anywhere"
    );
    fs::remove_dir_all(&dir).ok();
}
