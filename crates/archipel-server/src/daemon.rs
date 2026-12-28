//! The daemon's single task: it owns all state and handles one event at a time.
//!
//! What it does with each kind of message:
//!
//! | From | Message | Action |
//! |---|---|---|
//! | adapter | `session/update` | number it, append it to the log, send it to every attached app |
//! | adapter | a request (approval, question) | number and log it, send it to every attached app, remember it as pending |
//! | app | an answer to a pending request | first answer wins: log it, which tells every app, then pass it to the adapter |
//! | app | `_archipel/session/attach` | send what the app missed (or a full replay), then live messages |
//! | app | `_archipel/sessions/list` | the daemon's sessions, plus those each harness reports |
//! | app | `session/new` | pass to the adapter, record the session, attach the app |
//! | app | `session/delete` | pass to the adapter; once it agrees, drop the session and its log and tell every app |
//! | app | `session/options` | pass to the agent it is about; no session is woken for it |
//! | app | any other request for a session | pass to the adapter, waking the session first if needed |
//!
//! A session is *live* while an adapter process holds it. A session that is not live can still be
//! attached to and replayed from the log; the first request for it restarts the adapter and
//! resumes the session there.
//!
//! A session the daemon has never seen (started in the harness's own UI) is *adopted* the first
//! time an app opens it: the adapter replays its history, which becomes the session's log.
//!
//! What an app may do depends on its scope: `observe` reads, `interact` also acts.
//!
//! An *addon* is code compiled into the daemon that sees every message to and from an adapter,
//! may change, stop, hold or answer it, and may send any of them itself (`archipel-addon-api`).
//! Addons are layers: the first added is nearest the apps. Four pairs of functions take the
//! messages through them:
//!
//! | Message | Through the layers | Then |
//! |---|---|---|
//! | a request to an adapter | [`Daemon::dispatch`] | [`Daemon::settle`] takes its outcome back |
//! | a request made of the user | [`Daemon::ask`] | [`Daemon::answered`] takes the answer back |
//! | a notification or an update, either way | [`Daemon::pass`] | |
//! | an app's call of a method under `_x/` | [`Daemon::serve`] | |
//! | anything between an app and the daemon | [`Daemon::edge`] | |
//!
//! The last one is the app side: [`Daemon::client_message`] and [`Daemon::send`] are the only
//! ways in from and out to an app, and both go through it. Since a send can run addon code,
//! nothing after a send may assume a session is still there.
//!
//! A message an addon holds waits in `held` until [`Daemon::release`] sends it on from the
//! layer that held it.
//!
//! An *extension* is a connection that registered a namespace. It adds updates of its own kinds
//! (`x.<namespace>.…`) to sessions and serves its own methods (`_x/<namespace>/…`). The daemon
//! stores and carries both without knowing what they mean.
//!
//! The state and the loop are in this file. The rest of what the daemon does is in the
//! modules below, as further `impl Daemon` blocks: none of them holds state of its own.
//!
//! | Module | What it owns |
//! |---|---|
//! | `apps` | App connections, their scopes, and where an app's messages go |
//! | `replay` | Attaching an app to a session and sending it what it missed |
//! | `catalogue` | The session list, and the summary apps are told when a session changes |
//! | `sessions` | Finding, loading and adopting sessions, whose they are, requests about one |
//! | `removal` | Deleting, pruning (retention) and forgetting sessions |
//! | `log` | Numbering, storing and sending each record; closing interrupted turns |
//! | `adapters` | Starting adapters, the daemon's requests to them, their messages, their end |
//! | `extensions` | Registered namespaces, their updates and their methods |
//! | `pipeline` | The ways a message takes through the addon layers |
//! | `addons` | Running a hook, carrying out what an addon asked for, held messages |

mod adapters;
mod addons;
mod apps;
mod catalogue;
mod extensions;
mod installs;
mod log;
mod pipeline;
mod removal;
mod replay;
mod sessions;

use adapters::Agent;
use addons::Held;
use apps::{Client, scope_name};
use archipel_addon_api as addon;
use archipel_agents::AgentSpec;
use archipel_core::store::Store;
use archipel_schema::{
    ext::{self, Scope},
    rules::RuleSet,
};
use catalogue::{HarnessSession, ListJob};
use indexmap::IndexMap;
pub(crate) use installs::Installer;
use replay::Replaying;
use serde_json::Value;
use sessions::Session;
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::mpsc;

pub(crate) enum Event {
    ClientOpened {
        client: u64,
        scope: Scope,
        tx: mpsc::Sender<Value>,
    },
    FromClient {
        client: u64,
        message: Value,
    },
    ClientClosed {
        client: u64,
    },
    FromAgent {
        agent: String,
        generation: u64,
        message: Value,
    },
    AgentClosed {
        agent: String,
        generation: u64,
        /// Why, when the launcher can say: how the program ended and its last words.
        why: Option<String>,
    },
    /// An adapter has had its time to say whether the user is signed in.
    AuthOverdue {
        agent: String,
        generation: u64,
    },
    /// An adapter has had its time to answer `initialize`.
    StartOverdue {
        agent: String,
        generation: u64,
    },
    /// Time for housekeeping.
    Tick,
    /// The time an addon asked to be woken after has passed.
    Timer {
        addon: usize,
        agent: String,
        id: u64,
    },
    /// Something an addon asked for that was put off, to be carried out now. See
    /// [`Daemon::too_deep`].
    Deferred {
        addon: usize,
        agent: String,
        effect: addon::Effect,
    },
    /// An install an app asked for is over.
    Installed {
        client: u64,
        id: Value,
        result: Result<Vec<String>, String>,
    },
    Shutdown,
}

pub(crate) struct Daemon {
    rules: RuleSet,
    /// The kinds of update that can change a session's title or turn state, by the rules.
    summary_kinds: HashSet<String>,
    store: Box<dyn Store>,
    /// For the tasks that read from adapters.
    events: mpsc::Sender<Event>,
    agents: IndexMap<String, Agent>,
    /// Sessions the daemon has in memory, by root session id.
    sessions: HashMap<String, Session>,
    /// Every known session id, including subagents' child sessions, to its root session.
    roots: HashMap<String, String>,
    /// Pending request id to its root session.
    requests: HashMap<String, String>,
    clients: HashMap<u64, Client>,
    /// Counts adapter starts, to tell a restarted adapter's messages from its predecessor's.
    generations: u64,
    /// Sessions a harness reported that are not in the log, by session id.
    harness: HashMap<String, HarnessSession>,
    /// `_archipel/sessions/list` requests waiting for adapters to answer.
    lists: HashMap<u64, ListJob>,
    next_list: u64,
    /// Sessions untouched for longer than this many milliseconds are removed from the log.
    retention: Option<u64>,
    /// Act on sessions that another process of the harness has open, instead of refusing.
    share: bool,
    /// How long an adapter may take to answer `initialize`.
    start_timeout: Duration,
    /// Registered extensions: namespace to the connection that serves it.
    extensions: HashMap<String, u64>,
    /// Requests passed to an extension: our id to the extension, the asking app and its id.
    extension_calls: HashMap<String, (u64, u64, Value)>,
    next_extension_call: u64,
    /// Code between the daemon and the adapters, in the order it was added: the first is
    /// nearest the apps. A slot is empty while its addon's hook runs. See [`addon`].
    addons: Vec<Option<Box<dyn addon::Addon>>>,
    /// The last number given to a message or to something an addon started, for addons to
    /// tell them apart.
    ids: u64,
    /// Messages an addon holds, by the number the daemon gave them.
    held: HashMap<u64, Held>,
    /// App requests the daemon has not answered yet, by connection and JSON-RPC id: the
    /// number addons know each by, its method and its params. Only kept when there are addons.
    asked: HashMap<(u64, String), (u64, String, Value)>,
    /// Requests addons made of the daemon as an app would, by the connection number that
    /// stands for the addon and the id it was given: the agent the addon was looking at.
    app_calls: HashMap<(u64, u64), String>,
    /// The app a replay is being sent to right now, and what its session said meanwhile.
    replaying: Option<Replaying>,
    /// How deep the daemon is in what addons asked for. See [`Daemon::effect`].
    nesting: usize,
    /// Held messages an addon wants released once the message at hand is done with: the
    /// layer, the agent and the message's id.
    after: Vec<(usize, String, u64)>,
    /// Sessions the harness has deleted while the daemon's copy could not be removed. A
    /// second `session/delete` only has the copy left to remove.
    undeleted: BTreeSet<String>,
    /// Sessions whose copy in the store holds only a part of their history and could not be
    /// removed. The daemon does not have them: the copy is neither listed nor served, and is
    /// removed when the session is next opened. See [`Daemon::set_aside`].
    aside: BTreeSet<String>,
    /// Which sessions the last daemon left half loaded could not be read when this one
    /// started. Until it can, no session is read from the store: any could be one of them.
    marks_unread: bool,
    /// Where apps may have adapters installed, when the program that hosts the daemon says.
    pub(crate) installer: Option<Installer>,
    /// An install is running: one at a time.
    installing: bool,
    /// The time of day, when the program that hosts the daemon gives its own.
    pub(crate) clock: Option<Clock>,
}

/// Says the time, in milliseconds since the Unix epoch.
pub(crate) type Clock = Box<dyn Fn() -> u64 + Send>;

fn text<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value.pointer(pointer).and_then(Value::as_str)
}

impl Daemon {
    /// The time, in milliseconds since the Unix epoch.
    fn now(&self) -> u64 {
        match &self.clock {
            Some(clock) => clock(),
            None => SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| since.as_millis() as u64),
        }
    }

    pub(crate) fn new(
        agents: Vec<(AgentSpec, ext::AgentSource)>,
        store: Box<dyn Store>,
        events: mpsc::Sender<Event>,
        retention: Option<u64>,
        share: bool,
        start_timeout: Duration,
        addons: Vec<Box<dyn addon::Addon>>,
    ) -> Self {
        let rules = RuleSet::pinned();
        let summary_kinds = rules
            .updates
            .iter()
            .filter(|(_, rules)| {
                let targets = |rule: &archipel_schema::rules::StateRule| {
                    rule.target == "sessionInfo" || rule.target == "state"
                };
                rules.session.iter().any(targets)
            })
            .map(|(kind, _)| kind.clone())
            .collect();
        Self {
            rules,
            summary_kinds,
            store,
            events,
            agents: agents
                .into_iter()
                .map(|(spec, source)| {
                    let agent = Agent {
                        spec,
                        source,
                        running: None,
                        last_error: None,
                        missing: false,
                        stopping: None,
                    };
                    (agent.spec.id.clone(), agent)
                })
                .collect(),
            sessions: HashMap::new(),
            roots: HashMap::new(),
            requests: HashMap::new(),
            clients: HashMap::new(),
            generations: 0,
            harness: HashMap::new(),
            lists: HashMap::new(),
            next_list: 0,
            retention,
            share,
            start_timeout,
            extensions: HashMap::new(),
            extension_calls: HashMap::new(),
            next_extension_call: 0,
            addons: addons.into_iter().map(Some).collect(),
            ids: 0,
            held: HashMap::new(),
            asked: HashMap::new(),
            app_calls: HashMap::new(),
            replaying: None,
            nesting: 0,
            after: Vec::new(),
            undeleted: BTreeSet::new(),
            aside: BTreeSet::new(),
            marks_unread: false,
            installer: None,
            installing: false,
            clock: None,
        }
    }

    pub(crate) async fn run(mut self, mut inbox: mpsc::Receiver<Event>) {
        self.close_interrupted();
        while let Some(event) = inbox.recv().await {
            match event {
                Event::ClientOpened { client, scope, tx } => {
                    tracing::info!(app = client, scope = scope_name(scope), "an app connected");
                    let entry = Client {
                        scope,
                        tx,
                        name: None,
                        feed: None,
                    };
                    self.clients.insert(client, entry);
                }
                Event::Tick => self.prune(),
                Event::AuthOverdue { agent, generation } => {
                    let checking = self
                        .agents
                        .get(&agent)
                        .and_then(|agent| agent.running.as_ref())
                        .is_some_and(|adapter| {
                            adapter.generation == generation && !adapter.ready()
                        });
                    if checking {
                        tracing::warn!(
                            agent = %agent,
                            "an agent's adapter did not say whether it is signed in"
                        );
                        self.adapter_ready(&agent);
                    }
                }
                Event::StartOverdue { agent, generation } => {
                    let starting = self
                        .agents
                        .get(&agent)
                        .and_then(|agent| agent.running.as_ref())
                        .is_some_and(|adapter| adapter.initialized.is_none());
                    if starting {
                        let why = "the agent did not answer `initialize` in time";
                        self.agent_stopped(&agent, generation, why);
                    }
                }
                Event::Timer { addon, agent, id } => {
                    self.hook(addon, &agent, false, |addon, cx, _| addon.timer(cx, id));
                }
                Event::Deferred {
                    addon,
                    agent,
                    effect,
                } => self.effect(addon, &agent, effect),
                Event::FromClient { client, message } => self.client_message(client, message),
                Event::ClientClosed { client } => self.drop_client(client),
                Event::FromAgent {
                    agent,
                    generation,
                    message,
                } => self.agent_message(&agent, generation, message),
                Event::AgentClosed {
                    agent,
                    generation,
                    why,
                } => {
                    let why = why.as_deref().unwrap_or("the agent process stopped");
                    self.agent_stopped(&agent, generation, why);
                }
                // Whoever asked waits for this task to end, which is when the store is closed.
                Event::Installed { client, id, result } => self.installed(client, &id, result),
                Event::Shutdown => return,
            }
            self.release_the_waiting();
        }
    }
}
