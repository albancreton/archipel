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
//!
//! What the daemon does is said as [`tracing`](https://docs.rs/tracing) events: apps coming
//! and going, adapters starting and stopping with the reason, sessions made and removed,
//! every failure of the store. This crate only emits them. A program that hosts the daemon
//! reads them by installing a `tracing` subscriber, as `archipeld` does; without one they
//! go nowhere and cost next to nothing.

mod daemon;
mod wire;

use archipel_agents::AgentSpec;
use archipel_core::store::{MemoryStore, Store};
use archipel_schema::ext::AgentSource;
use archipel_transport::Link;
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::{mpsc, watch};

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
            adapters: None,
            clock: None,
        }
    }
}

/// Collects what a daemon needs before it starts.
pub struct Builder {
    agents: Vec<(AgentSpec, AgentSource)>,
    store: Box<dyn Store>,
    retention: Option<Duration>,
    share: bool,
    start_timeout: Duration,
    addons: Vec<Box<dyn Addon>>,
    adapters: Option<daemon::Installer>,
    clock: Option<daemon::Clock>,
}

impl Builder {
    /// Adds an agent the daemon can start. The default agent, for an app that names none, is
    /// the first one added whose program is there (or that cannot tell).
    #[must_use]
    pub fn agent(mut self, spec: AgentSpec) -> Self {
        self.agents.push((spec, AgentSource::Configured));
        self
    }

    /// Adds an agent that was not asked for but found: one of the harnesses this library
    /// knows (`archipel_agents::catalog`). Apps are told so (`source: discovered`), so that
    /// one whose program is missing reads as something to install, not a fault.
    #[must_use]
    pub fn discovered_agent(mut self, spec: AgentSpec) -> Self {
        self.agents.push((spec, AgentSource::Discovered));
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
    ///
    /// What comes back is what the harness replays. What only the daemon's log held is lost
    /// for good: approvals and questions with who answered them, what extensions and addons
    /// added to the session, and whatever the harness leaves out of its replay (Pi's leaves
    /// out the reasoning). A session of a harness that cannot list or replay its sessions is
    /// lost entirely.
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

    /// Lets apps install a harness's adapter (`_archipel/agents/install`): with npm, into
    /// `dir`, finding `npm` and `node` on the `PATH` or in `places`. `dir` should be one whose
    /// `node_modules/.bin` the agents' programs are looked for in, as
    /// `archipel_agents::catalog::places` does for `<daemon home>/adapters`. Without this,
    /// the method is not offered.
    #[must_use]
    pub fn adapters(mut self, dir: std::path::PathBuf, places: Vec<std::path::PathBuf>) -> Self {
        self.adapters = Some(daemon::Installer { dir, places });
        self
    }

    /// Adds several addons, such as `archipel_addons::all()`.
    #[must_use]
    pub fn addons(mut self, addons: impl IntoIterator<Item = Box<dyn Addon>>) -> Self {
        self.addons.extend(addons);
        self
    }

    /// The time the daemon puts on what it logs and on its sessions, in milliseconds since
    /// the Unix epoch, in place of the machine's clock. For tests that compare what a daemon
    /// sends.
    #[must_use]
    pub fn clock(mut self, clock: impl Fn() -> u64 + Send + 'static) -> Self {
        self.clock = Some(Box::new(clock));
        self
    }

    /// Starts the daemon on the current tokio runtime.
    #[must_use]
    pub fn start(self) -> Handle {
        let (events, inbox) = mpsc::channel(archipel_transport::QUEUE);
        let retention = self.retention.map(|time| time.as_millis() as u64);
        tracing::info!(
            agents = self.agents.len(),
            addons = self.addons.len(),
            retention_days = self.retention.map(|time| time.as_secs() / 86_400),
            "the daemon starts"
        );
        let mut daemon = daemon::Daemon::new(
            self.agents,
            self.store,
            events.clone(),
            retention,
            self.share,
            self.start_timeout,
            self.addons,
        );
        daemon.installer = self.adapters;
        daemon.clock = self.clock;
        let task = tokio::spawn(daemon.run(inbox));
        // The task's end is watched, so that a daemon that is gone can be told from one
        // that runs. Its state, the store with it, is dropped before this hears of it.
        let (ended, watched) = watch::channel(None);
        tokio::spawn(async move {
            let how = match task.await {
                Err(error) if error.is_panic() => {
                    let panic = error.into_panic();
                    let said = panic
                        .downcast_ref::<String>()
                        .map(String::as_str)
                        .or_else(|| panic.downcast_ref::<&str>().copied());
                    Ended::Panicked(said.unwrap_or("no message").to_owned())
                }
                _ => Ended::Shutdown,
            };
            match &how {
                Ended::Panicked(said) => tracing::error!(
                    panic = %said,
                    "the daemon's task panicked: it serves nothing any more"
                ),
                Ended::Shutdown => tracing::info!("the daemon stopped"),
            }
            ended.send_replace(Some(how));
        });
        if retention.is_some() {
            // Once at start, then every hour, until the daemon has ended.
            let ticks = events.clone();
            tokio::spawn(async move {
                let mut hourly = tokio::time::interval(Duration::from_secs(3600));
                loop {
                    tokio::select! {
                        _ = hourly.tick() => {}
                        () = ticks.closed() => return,
                    }
                    if ticks.send(daemon::Event::Tick).await.is_err() {
                        return;
                    }
                }
            });
        }
        Handle {
            events,
            next_client: Arc::new(AtomicU64::new(1)),
            ended: watched,
        }
    }
}

/// How a daemon ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    /// [`Handle::shutdown`] was called, or the runtime it ran on was stopped.
    Shutdown,
    /// Its task panicked, with what the panic said. Addons run in that task, so a panic in
    /// an addon ends the daemon.
    Panicked(String),
}

/// A running daemon. Cloning gives another handle to the same daemon.
///
/// The daemon does not stop when its last handle is dropped: it runs until
/// [`Handle::shutdown`] is called or its runtime stops.
#[derive(Clone)]
pub struct Handle {
    events: mpsc::Sender<daemon::Event>,
    next_client: Arc<AtomicU64>,
    ended: watch::Receiver<Option<Ended>>,
}

impl Handle {
    /// Serves one app connection, with every right, until it closes. For connections that
    /// are the user's own by construction, such as the local socket.
    pub fn connect(&self, link: Link) {
        self.connect_as(link, Scope::Admin);
    }

    /// Serves one app connection that may do what `scope` allows. If the daemon has ended,
    /// the connection is closed at once; [`Handle::ended`] is how a listener learns of that.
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
                tracing::debug!(
                    app = client,
                    "a connection was closed at once: the daemon has ended"
                );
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

    /// Stops the daemon. Returns once its task has ended and its store is closed, so the
    /// same log can be opened again right after. The adapters' processes have been asked to
    /// end by then and are killed a moment later if they have not; they are not waited for.
    /// A program that exits right after this takes that moment from them: it waits for
    /// `archipel_agents::processes_ended()` first, as `archipeld` does. On a daemon that has
    /// ended already this returns at once.
    pub async fn shutdown(&self) {
        let _ = self.events.send(daemon::Event::Shutdown).await;
        self.ended().await;
    }

    /// Waits until the daemon's task has ended, and says how. A program that serves
    /// connections waits for this next to its listeners: after a panic the daemon serves
    /// nothing, and [`Handle::connect`] only closes what it is given.
    pub async fn ended(&self) -> Ended {
        let mut watched = self.ended.clone();
        let how = watched.wait_for(Option::is_some).await;
        // No word from the task that watches: the runtime went away under the daemon.
        how.ok()
            .and_then(|how| how.clone())
            .unwrap_or(Ended::Shutdown)
    }

    /// How the daemon ended, or `None` while it runs.
    #[must_use]
    pub fn has_ended(&self) -> Option<Ended> {
        self.ended.borrow().clone()
    }
}
