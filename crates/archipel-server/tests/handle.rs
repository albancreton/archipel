//! The handle on a running daemon: stopping it, and learning that it has ended.

mod common;

use archipel_core::{
    log::{LogEntry, Record},
    store::{MemoryStore, SessionRecord, Store, StoreError},
};
use archipel_schema::ext;
use archipel_server::{
    Addon, Ended, Server,
    addon::{Cx, Info, Kind, MethodCall, Verdict},
};
use archipel_transport::Link;
use common::{agent, ask, response};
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

#[tokio::test]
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
    let ended = tokio::time::timeout(Duration::from_secs(10), server.ended());
    let Ended::Panicked(said) = ended.await.expect("the end is noticed") else {
        panic!("it did not shut down");
    };
    assert!(said.contains("the addon is broken"), "{said}");
    assert!(matches!(server.has_ended(), Some(Ended::Panicked(_))));

    // What is left behaves: stopping returns, and a new connection is closed, not kept.
    tokio::time::timeout(Duration::from_secs(10), server.shutdown())
        .await
        .expect("stopping a daemon that is gone returns");
    let (mut late, theirs) = Link::pair();
    server.connect(theirs);
    let closed = tokio::time::timeout(Duration::from_secs(10), late.rx.recv());
    assert_eq!(closed.await.expect("the connection ends"), None);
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_returns_when_the_store_is_closed_and_not_before() {
    let (launched, _adapters) = mpsc::unbounded_channel();
    let closed = Arc::new(AtomicBool::new(false));
    let store = Watched {
        inner: MemoryStore::default(),
        closed: closed.clone(),
    };
    let server = Server::builder()
        .agent(agent("claude", None, launched))
        .store(store)
        // With retention a second task holds on to the daemon. It must not keep it open.
        .retention(Duration::from_secs(3600))
        .start();
    let other = server.clone();
    let waiting = tokio::spawn(async move { other.ended().await });

    tokio::time::timeout(Duration::from_secs(10), server.shutdown())
        .await
        .expect("it stops");
    assert!(closed.load(Ordering::SeqCst), "the store is closed by now");
    assert_eq!(waiting.await.unwrap(), Ended::Shutdown);
    assert_eq!(server.has_ended(), Some(Ended::Shutdown));
    // A second time changes nothing and returns.
    server.shutdown().await;
}
