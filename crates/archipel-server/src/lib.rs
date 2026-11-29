//! The daemon as a library: sessions that outlive the apps showing them.
//!
//! ```text
//! apps ── Link ──┐                       ┌── Link ── adapter (claude-agent-acp, ...)
//! apps ── Link ──┼── one task, one state ┤
//!                └── Store (the log)     └── Link ── adapter
//! ```
//!
//! Everything runs on one task that owns all state and handles one event at a time (a message
//! from an app, a message from an adapter, a connection closing). Nothing is shared or locked,
//! so the order of events is the only thing to reason about. See [`daemon`].
//!
//! ```no_run
//! # async fn example(link: archipel_transport::Link, spec: archipel_agents::AgentSpec) {
//! let server = archipel_server::Server::builder().agent(spec).start();
//! server.connect(link); // one call per app connection, from any transport
//! # }
//! ```

mod daemon;
mod wire;

use archipel_agents::AgentSpec;
use archipel_core::store::{MemoryStore, Store};
use archipel_transport::Link;
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::{mpsc, oneshot};

pub use archipel_addon_api as addon;
pub use archipel_addon_api::Addon;
pub use archipel_schema::ext::Scope;
pub use archipel_store_sqlite::SqliteStore;

/// Entry point: `Server::builder()`.
pub struct Server;

impl Server {
    #[must_use]
    pub fn builder() -> Builder {
        Builder {
            agents: Vec::new(),
            store: Box::new(MemoryStore::default()),
            retention: None,
            share: false,
            start_timeout: Duration::from_secs(60),
            addons: Vec::new(),
        }
    }
}

/// Collects what a daemon needs before it starts.
pub struct Builder {
    agents: Vec<AgentSpec>,
    store: Box<dyn Store>,
    retention: Option<Duration>,
    share: bool,
    start_timeout: Duration,
    addons: Vec<Box<dyn Addon>>,
}

impl Builder {
    /// Adds an agent the daemon can start. The first one added is the default.
    #[must_use]
    pub fn agent(mut self, spec: AgentSpec) -> Self {
        self.agents.push(spec);
        self
    }

    /// Where sessions and logs are kept. Without this they are kept in memory.
    #[must_use]
    pub fn store(mut self, store: impl Store + 'static) -> Self {
        self.store = Box::new(store);
        self
    }

    /// Removes sessions from the log once nobody has touched them for this long. Without this
    /// nothing is removed. The harness keeps its own copy, so a removed session stays listed
    /// and is loaded again when an app opens it.
    #[must_use]
    pub fn retention(mut self, unused_for: Duration) -> Self {
        self.retention = Some(unused_for);
        self
    }

    /// Lets the daemon act on a session that another process of the harness has open, such as
    /// the harness's own terminal UI. By default it refuses, because the two would not see
    /// each other's turns; the app can fork the session instead.
    #[must_use]
    pub fn act_on_sessions_open_elsewhere(mut self, allow: bool) -> Self {
        self.share = allow;
        self
    }

    /// How long an adapter may take to answer `initialize` after it was started. One that
    /// takes longer is stopped, and what waited for it fails as when it exits. Without this
    /// it is a minute.
    #[must_use]
    pub fn start_timeout(mut self, limit: Duration) -> Self {
        self.start_timeout = limit;
        self
    }

    /// Adds an addon: code that sees the messages between the daemon and the adapters and may
    /// change them. Addons see a message in the order they were added. See [`addon`].
    #[must_use]
    pub fn addon(mut self, addon: impl Addon) -> Self {
        self.addons.push(Box::new(addon));
        self
    }

    /// Adds several addons, such as `archipel_addons::recommended()`.
    #[must_use]
    pub fn addons(mut self, addons: impl IntoIterator<Item = Box<dyn Addon>>) -> Self {
        self.addons.extend(addons);
        self
    }

    /// Starts the daemon on the current tokio runtime.
    #[must_use]
    pub fn start(self) -> Handle {
        let (events, inbox) = mpsc::channel(archipel_transport::QUEUE);
        let retention = self.retention.map(|time| time.as_millis() as u64);
        let daemon = daemon::Daemon::new(
            self.agents,
            self.store,
            events.clone(),
            retention,
            self.share,
            self.start_timeout,
            self.addons,
        );
        tokio::spawn(daemon.run(inbox));
        if retention.is_some() {
            // Once at start, then every hour.
            let ticks = events.clone();
            tokio::spawn(async move {
                let mut hourly = tokio::time::interval(Duration::from_secs(3600));
                loop {
                    hourly.tick().await;
                    if ticks.send(daemon::Event::Tick).await.is_err() {
                        return;
                    }
                }
            });
        }
        Handle {
            events,
            next_client: Arc::new(AtomicU64::new(1)),
        }
    }
}

/// A running daemon. Cloning gives another handle to the same daemon.
#[derive(Clone)]
pub struct Handle {
    events: mpsc::Sender<daemon::Event>,
    next_client: Arc<AtomicU64>,
}

impl Handle {
    /// Serves one app connection, with every right, until it closes. For connections that
    /// are the user's own by construction, such as the local socket.
    pub fn connect(&self, link: Link) {
        self.connect_as(link, Scope::Admin);
    }

    /// Serves one app connection that may do what `scope` allows.
    pub fn connect_as(&self, link: Link, scope: Scope) {
        let client = self.next_client.fetch_add(1, Ordering::Relaxed);
        let events = self.events.clone();
        let Link { tx, mut rx } = link;
        tokio::spawn(async move {
            if events
                .send(daemon::Event::ClientOpened { client, scope, tx })
                .await
                .is_err()
            {
                return;
            }
            while let Some(message) = rx.recv().await {
                if events
                    .send(daemon::Event::FromClient { client, message })
                    .await
                    .is_err()
                {
                    return;
                }
            }
            let _ = events.send(daemon::Event::ClientClosed { client }).await;
        });
    }

    /// Stops the daemon and its adapters. Returns once it has stopped.
    pub async fn shutdown(&self) {
        let (done, stopped) = oneshot::channel();
        if self
            .events
            .send(daemon::Event::Shutdown(done))
            .await
            .is_ok()
        {
            let _ = stopped.await;
        }
    }
}
