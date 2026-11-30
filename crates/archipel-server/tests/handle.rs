//! The handle on a running daemon: stopping it, and learning that it has ended.

mod common;

use archipel_core::{
    log::{LogEntry, Record},
    store::{MemoryStore, SessionRecord, Store, StoreError},
};
use archipel_schema::ext;
use archipel_server::{
    Addon, Ended, Scope, Server,
    addon::{Cx, Info, Kind, MethodCall, Verdict},
};
use archipel_transport::Link;
use common::{agent, ask, closed, response, within};
use serde_json::json;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::mpsc;

/// Panics when an app calls `_x/test/panic`.
struct Faulty;

impl Addon for Faulty {
    fn info(&self) -> Info {
        Info {
            id: "test.faulty",
            kind: Kind::Feature,
            summary: "",
            because: "",
            until: "",
            scenario: None,
        }
    }

    fn method(&mut self, _cx: &mut Cx<'_>, call: &MethodCall<'_>) -> Verdict {
        assert!(call.method != "_x/test/panic", "the addon is broken");
        Verdict::Pass
    }
}

async fn a_daemon_whose_task_panicked_can_be_told_from_one_that_runs() {
    let (launched, _adapters) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent("claude", None, launched))
        .addon(Faulty)
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    ask(&app, 1, ext::METHOD_AGENTS_LIST, json!({})).await;
    response(&mut app, 1).await;
    assert_eq!(server.has_ended(), None);

    ask(&app, 2, "_x/test/panic", json!({})).await;
    let ended = within("the daemon's end to be noticed", server.ended()).await;
    let Ended::Panicked(said) = ended else {
        panic!("it did not shut down");
    };
    assert!(said.contains("the addon is broken"), "{said}");
    assert!(matches!(server.has_ended(), Some(Ended::Panicked(_))));
    // The app that was connected is let go of, with no answer to what it asked last.
    assert!(closed(&mut app).await, "its connection ends");

    // What is left behaves: stopping returns, and a new connection is closed, not kept.
    within("stopping a daemon that is gone", server.shutdown()).await;
    let (mut late, theirs) = Link::pair();
    server.connect(theirs);
    assert!(closed(&mut late).await, "the connection ends");
    // And it still says how it ended: stopping it did not turn the panic into a shutdown.
    assert!(matches!(server.has_ended(), Some(Ended::Panicked(_))));
}

/// A store that says when it has been closed.
struct Watched {
    inner: MemoryStore,
    closed: Arc<AtomicBool>,
}

impl Drop for Watched {
    fn drop(&mut self) {
        // Closing takes a moment, as a database's does.
        std::thread::sleep(Duration::from_millis(50));
        self.closed.store(true, Ordering::SeqCst);
    }
}

impl Store for Watched {
    fn put_session(&mut self, record: &SessionRecord) -> Result<(), StoreError> {
        self.inner.put_session(record)
    }
    fn sessions(&self) -> Result<Vec<SessionRecord>, StoreError> {
        self.inner.sessions()
    }
    fn session(&self, session_id: &str) -> Result<Option<SessionRecord>, StoreError> {
        self.inner.session(session_id)
    }
    fn delete_session(&mut self, session_id: &str) -> Result<(), StoreError> {
        self.inner.delete_session(session_id)
    }
    fn append(
        &mut self,
        root: &str,
        session_id: &str,
        record: &Record,
        at: u64,
    ) -> Result<u64, StoreError> {
        self.inner.append(root, session_id, record, at)
    }
    fn after(&self, root: &str, seq: u64) -> Result<Vec<LogEntry>, StoreError> {
        self.inner.after(root, seq)
    }
}

async fn shutdown_returns_when_the_store_is_closed_and_not_before() {
    let (launched, _adapters) = mpsc::unbounded_channel();
    let stored = Arc::new(AtomicBool::new(false));
    let store = Watched {
        inner: MemoryStore::default(),
        closed: stored.clone(),
    };
    let server = Server::builder()
        .agent(agent("claude", None, launched))
        .store(store)
        // With retention a second task holds on to the daemon. It must not keep it open.
        .retention(Duration::from_secs(3600))
        .start();
    let other = server.clone();
    let waiting = tokio::spawn(async move { other.ended().await });
    // An app is connected when the daemon is stopped.
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    ask(&app, 1, ext::METHOD_AGENTS_LIST, json!({})).await;
    response(&mut app, 1).await;

    within("the daemon to stop", server.shutdown()).await;
    assert!(stored.load(Ordering::SeqCst), "the store is closed by now");
    let how = within("the other handle to hear of it", waiting).await;
    assert_eq!(how.unwrap(), Ended::Shutdown);
    assert_eq!(server.has_ended(), Some(Ended::Shutdown));
    assert!(closed(&mut app).await, "the app is let go of");

    // The handle of a daemon that was stopped: a second stop changes nothing and returns,
    // by either handle; asking how it ended answers at once; and a connection made now is
    // closed, not left waiting for a daemon that will never read it.
    within("a second stop", server.shutdown()).await;
    within("a stop by the other handle", server.clone().shutdown()).await;
    let how = within("asking again how it ended", server.ended()).await;
    assert_eq!(how, Ended::Shutdown);
    for scope in [Scope::Admin, Scope::Observe] {
        let (mut late, theirs) = Link::pair();
        server.connect_as(theirs, scope);
        // What it sends goes nowhere and breaks nothing.
        let hello = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"});
        let _ = late.tx.send(hello).await;
        assert!(closed(&mut late).await, "a late connection ends");
    }
}

/// Asks to be woken in an hour when an app calls `_x/test/wake`.
struct Sleeper;

impl Addon for Sleeper {
    fn info(&self) -> Info {
        Info {
            id: "test.sleeper",
            kind: Kind::Feature,
            summary: "",
            because: "",
            until: "",
            scenario: None,
        }
    }

    fn method(&mut self, cx: &mut Cx<'_>, call: &MethodCall<'_>) -> Verdict {
        if call.method == "_x/test/wake" {
            cx.wake(Duration::from_secs(3600));
            return Verdict::Answer(json!({}));
        }
        Verdict::Pass
    }
}

async fn a_stopped_daemon_leaves_no_task_waiting_for_a_time_to_pass() {
    let tasks = || {
        tokio::runtime::Handle::current()
            .metrics()
            .num_alive_tasks()
    };
    let before = tasks();
    let (launched, mut adapters) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent("claude", None, launched))
        .start_timeout(Duration::from_secs(3600))
        .addon(Sleeper)
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    // Two waits of an hour: one for an adapter that is started and has not answered, one
    // an addon asked for.
    ask(&app, 1, "session/new", json!({"cwd": "/work"})).await;
    let adapter = common::launched(&mut adapters).await;
    ask(&app, 2, "_x/test/wake", json!({})).await;
    response(&mut app, 2).await;
    assert!(tasks() > before, "the daemon runs");

    // A program that stops its daemon and goes on is not left with them.
    within("the daemon to stop", server.shutdown()).await;
    drop((app, adapter, adapters, server));
    within("every task of the daemon to end", async {
        while tasks() > before {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
}

common::on_both_runtimes!(
    a_daemon_whose_task_panicked_can_be_told_from_one_that_runs,
    shutdown_returns_when_the_store_is_closed_and_not_before,
    a_stopped_daemon_leaves_no_task_waiting_for_a_time_to_pass,
);
