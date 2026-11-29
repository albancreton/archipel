//! A daemon whose adapter is scripted by the test, and an app that is a bare connection.
#![allow(dead_code)]

use archipel_agents::{AgentSpec, Launcher, Running};
use archipel_transport::Link;
use serde_json::{Value, json};
use std::{future::Future, sync::Arc, time::Duration};
use tokio::sync::mpsc;

/// How long anything a test waits for may take. A regression then fails the test with what
/// was being waited for, where a wait without a limit would hang the whole run.
pub const LIMIT: Duration = Duration::from_secs(10);

/// How long a whole test may take.
const WHOLE: Duration = Duration::from_secs(120);

/// Waits for `what`, and panics naming it if it has not come within [`LIMIT`].
pub async fn within<T>(what: &str, wait: impl Future<Output = T>) -> T {
    match tokio::time::timeout(LIMIT, wait).await {
        Ok(got) => got,
        Err(_) => panic!("waited {LIMIT:?} for {what}"),
    }
}

/// Runs a test on one thread, where tasks take turns in a fixed order, or on four, as the
/// daemon program does. A test that passes on one and fails on the other relied on that order.
pub fn run(several_threads: bool, test: impl Future<Output = ()>) {
    let mut runtime = if several_threads {
        let mut runtime = tokio::runtime::Builder::new_multi_thread();
        runtime.worker_threads(4);
        runtime
    } else {
        tokio::runtime::Builder::new_current_thread()
    };
    // Each wait in a test has a limit that names it. This one is for whatever has none, a
    // send into a full queue or a daemon that does not stop, so that no test hangs the run.
    let limited = async {
        let ended = tokio::time::timeout(WHOLE, test).await;
        assert!(ended.is_ok(), "the test did not end within {WHOLE:?}");
    };
    runtime.enable_all().build().unwrap().block_on(limited);
}

/// Makes each of the named `async fn`s of the file a test that runs twice, as
/// `<name>::on_one_thread` and `<name>::on_several_threads`. See [`run`].
macro_rules! on_both_runtimes {
    ($($test:ident),* $(,)?) => {$(
        mod $test {
            #[test]
            fn on_one_thread() {
                super::common::run(false, super::$test());
            }

            #[test]
            fn on_several_threads() {
                super::common::run(true, super::$test());
            }
        }
    )*};
}
pub(crate) use on_both_runtimes;

/// A launcher whose adapter side is handed to the test.
pub struct Scripted(pub mpsc::UnboundedSender<Link>);

impl Launcher for Scripted {
    fn launch(&self) -> std::io::Result<Running> {
        let (ours, theirs) = Link::pair();
        self.0.send(theirs).map_err(std::io::Error::other)?;
        Ok(Running {
            link: ours,
            guard: None,
        })
    }
}

pub async fn next(link: &mut Link) -> Value {
    within("a message", link.rx.recv())
        .await
        .expect("the connection is open")
}

/// Reads until the response to request `id`. Returns it and the notifications before it.
pub async fn response(app: &mut Link, id: u64) -> (Value, Vec<Value>) {
    let mut before = Vec::new();
    loop {
        let message = next(app).await;
        if message.get("method").is_none() && message["id"] == json!(id) {
            return (message, before);
        }
        before.push(message);
    }
}

pub async fn ask(app: &Link, id: u64, method: &str, params: Value) {
    let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
    app.tx.send(message).await.unwrap();
}

pub async fn answer(adapter: &Link, request: &Value, result: Value) {
    let message = json!({"jsonrpc": "2.0", "id": request["id"], "result": result});
    adapter.tx.send(message).await.unwrap();
}

pub async fn update(adapter: &Link, session: &str, update: Value) {
    let message = json!({"jsonrpc": "2.0", "method": "session/update",
        "params": {"sessionId": session, "update": update}});
    adapter.tx.send(message).await.unwrap();
}

/// The next adapter the daemon starts. The launcher keeps the channel open for as long as
/// the daemon lives, so without a limit a wait for one that never comes would not end.
pub async fn launched(adapters: &mut mpsc::UnboundedReceiver<Link>) -> Link {
    within("the daemon to start an adapter", adapters.recv())
        .await
        .expect("the launcher is there")
}

/// Whether the connection ends within 10 seconds, with nothing more said on it.
pub async fn closed(link: &mut Link) -> bool {
    let ended = tokio::time::timeout(LIMIT, link.rx.recv()).await;
    matches!(ended, Ok(None))
}

/// An app or an adapter goes away, and the daemon has noticed when this returns.
///
/// Dropping a link only starts that: the daemon learns of it from another task, at a moment
/// of its own. It lets go of its half of the connection when it does, which is what this
/// waits for. Whatever the test asks of the daemon afterwards is handled after the departure.
pub async fn gone(link: Link) {
    let Link { tx, mut rx } = link;
    drop(tx);
    within("the daemon to let go of a peer that left", async {
        while rx.recv().await.is_some() {}
    })
    .await;
}

/// Answers the daemon's `initialize` as the adapter `demo-acp` 1.2.3.
pub async fn started(adapters: &mut mpsc::UnboundedReceiver<Link>) -> Link {
    let mut adapter = launched(adapters).await;
    let asked = next(&mut adapter).await;
    assert_eq!(asked["method"], "initialize");
    let result = json!({"protocolVersion": 2, "capabilities": {}, "info": {"name": "demo-acp", "version": "1.2.3"}});
    answer(&adapter, &asked, result).await;
    adapter
}

pub fn agent(id: &str, harness: Option<&str>, launched: mpsc::UnboundedSender<Link>) -> AgentSpec {
    AgentSpec {
        id: id.to_owned(),
        name: id.to_owned(),
        harness: harness.map(str::to_owned),
        launcher: Arc::new(Scripted(launched)),
    }
}
