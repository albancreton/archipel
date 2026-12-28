//! Adapter supervision.
//!
//! This owns an agent and its running adapter ([`Agent`], [`Adapter`]): starting it and
//! waiting for its `initialize`, the requests the daemon makes of it and what each answer
//! sets off ([`Call`]), the messages it sends, and everything that fails or ends when it
//! stops.

use super::{
    Daemon, Event,
    addons::HeldWhat,
    pipeline::{Ask, Asker, OneWay, Sent, Source, What},
    sessions::{Session, resume_params, subagent_session},
    text,
};
use crate::wire;
use archipel_addon_api as addon;
use archipel_agents::{AgentSpec, Program, catalog, initialize_params};
use archipel_core::store::{Mark, SessionRecord};
use archipel_schema::ext;
use archipel_transport::Link;
use indexmap::IndexMap;
use serde_json::{Value, json};
use std::{
    any::Any,
    collections::{BTreeSet, HashMap},
    time::Duration,
};
use tokio::sync::mpsc;

/// How many updates for a session the daemon does not know yet are kept while `session/new` is
/// still being answered.
const MAX_EARLY_UPDATES: usize = 1000;

/// How many app requests may wait for one adapter to answer `initialize`.
const MAX_WAITING: usize = 1024;

/// How long the daemon waits, once an adapter's link has closed, for the launcher to say
/// why. A program's output closes a moment before the program is seen to have ended and
/// its last words are read.
const LAST_WORDS: Duration = Duration::from_secs(1);

/// How long an adapter that has answered `initialize` has to say whether the user is signed
/// in, before it counts as ready without having said.
const AUTH_WAIT: Duration = Duration::from_secs(10);

pub(super) struct Agent {
    pub(super) spec: AgentSpec,
    /// Asked for, or found (`archipel_agents::catalog`).
    pub(super) source: ext::AgentSource,
    pub(super) running: Option<Adapter>,
    pub(super) last_error: Option<String>,
    /// The last start failed because the program was not found.
    pub(super) missing: bool,
    /// While its adapter is being stopped: that adapter's `initialize` result, so that the
    /// addons which know an agent by its adapter are still told of the stop.
    pub(super) stopping: Option<Value>,
}

/// A started adapter process and the daemon's open business with it.
pub(super) struct Adapter {
    pub(super) tx: mpsc::Sender<Value>,
    _guard: Option<Box<dyn Any + Send>>,
    pub(super) generation: u64,
    /// The adapter's `initialize` result. `None` until it has answered.
    pub(super) initialized: Option<Value>,
    pub(super) next_id: u64,
    /// Requests the daemon sent and has no answer to yet, by JSON-RPC id.
    pub(super) calls: HashMap<u64, Sent>,
    /// App requests held back until the adapter has answered `initialize`.
    pub(super) waiting: Vec<(u64, Value)>,
    /// Session lists that will ask the adapter once it has answered `initialize`.
    pub(super) listing: Vec<u64>,
    /// Updates for a session id not known yet, kept while the adapter is making a session.
    /// See [`MAX_EARLY_UPDATES`].
    early: Vec<Value>,
    /// The login state the adapter last reported, such as `authenticated`.
    pub(super) auth: Option<String>,
    /// It was asked for that state after `initialize` and has not answered yet.
    checking_auth: bool,
}

impl Adapter {
    /// It can be used: it has answered `initialize`, and said whether it is signed in if it
    /// is one that says.
    pub(super) fn ready(&self) -> bool {
        self.initialized.is_some() && !self.checking_auth
    }
}

/// Why the daemon sent a request to an adapter, and what to do with the answer.
pub(super) enum Call {
    Initialize,
    /// The daemon asking an adapter whether the user is signed in, before it is used.
    AuthStatus,
    /// An app's `session/new`.
    New {
        client: u64,
        id: Value,
        agent: String,
        cwd: String,
        setup: Value,
    },
    /// An app's `session/fork`.
    Fork {
        client: u64,
        id: Value,
        agent: String,
        cwd: String,
        setup: Value,
    },
    /// The daemon asking a harness for its sessions, for a [`ListJob`](super::catalogue::ListJob).
    List {
        job: u64,
        agent: String,
    },
    /// The daemon waking a session that is not live, or adopting one.
    Resume {
        root: String,
    },
    /// An app's `session/delete`.
    Delete {
        client: u64,
        id: Value,
        session: String,
    },
    /// An app's `session/set_config_option`: the answer goes back unchanged, and the settings
    /// it holds are logged, since an adapter may say them nowhere else.
    Settings {
        client: u64,
        id: Value,
        root: String,
    },
    /// Any other app request: the answer goes back to the app unchanged.
    Forward {
        client: u64,
        id: Value,
    },
    /// A request an addon made itself: the answer goes to that addon.
    Addon {
        addon: usize,
        id: u64,
    },
}

pub(super) enum Ready {
    Yes,
    /// The request was put aside and comes back when the adapter has started.
    Later,
    No(String),
}

/// How far an agent's adapter is.
pub(super) enum Started {
    /// It has answered `initialize`.
    Ready,
    /// It runs and has not answered yet.
    Starting,
    No(String),
}

impl Daemon {
    // ---- adapters --------------------------------------------------------------------------

    /// Makes sure an agent's adapter is started and has answered `initialize`. If it has not
    /// yet, the app's request is put aside and handled again once it has.
    pub(super) fn ensure_ready(&mut self, agent_id: &str, client: u64, message: &Value) -> Ready {
        match self.start(agent_id) {
            Started::Ready => Ready::Yes,
            Started::No(why) => Ready::No(why),
            Started::Starting => {
                let waiting = self
                    .agents
                    .get_mut(agent_id)
                    .and_then(|agent| agent.running.as_mut())
                    .map(|adapter| &mut adapter.waiting);
                match waiting {
                    Some(waiting) if waiting.len() < MAX_WAITING => {
                        waiting.push((client, message.clone()));
                        Ready::Later
                    }
                    _ => {
                        tracing::warn!(
                            agent = %agent_id,
                            app = client,
                            waiting = MAX_WAITING,
                            "an app's request was refused: too many wait for the agent to start"
                        );
                        Ready::No(
                            "the agent is still starting, and too many requests wait for it"
                                .to_owned(),
                        )
                    }
                }
            }
        }
    }

    /// Starts an agent's adapter unless it runs, and says how far it is.
    pub(super) fn start(&mut self, agent_id: &str) -> Started {
        if !self.agents.contains_key(agent_id) {
            return Started::No(format!("agent `{agent_id}` is not configured"));
        }
        if self.agents[agent_id].running.is_none()
            && let Err(why) = self.launch(agent_id)
        {
            return Started::No(why);
        }
        match &self.agents[agent_id].running {
            Some(adapter) if adapter.ready() => Started::Ready,
            Some(_) => Started::Starting,
            None => Started::No("the agent did not start".to_owned()),
        }
    }

    pub(super) fn is_running(&self, agent_id: &str) -> bool {
        self.agents
            .get(agent_id)
            .is_some_and(|agent| agent.running.is_some())
    }

    fn launch(&mut self, agent_id: &str) -> Result<(), String> {
        let agent = self
            .agents
            .get_mut(agent_id)
            .ok_or_else(|| "unknown agent".to_owned())?;
        // A program that is not there is not tried. Listing sessions asks every agent, and
        // a harness that was offered but is not installed is no fault worth a line each time.
        if let Some(Program::Missing(command)) = agent.spec.launcher.program() {
            tracing::debug!(agent = %agent_id, command = %command, "an agent's program is not installed");
            let why = format!("could not start the agent: {}", not_found(&command));
            agent.last_error = Some(why.clone());
            agent.missing = true;
            return Err(why);
        }
        let running = agent.spec.launcher.launch().map_err(|error| {
            tracing::error!(
                agent = %agent_id,
                error = %error,
                "an agent's adapter could not be started"
            );
            let why = format!("could not start the agent: {error}");
            agent.last_error = Some(why.clone());
            agent.missing = error.kind() == std::io::ErrorKind::NotFound;
            why
        })?;
        self.generations += 1;
        let generation = self.generations;
        tracing::info!(
            agent = %agent_id,
            generation,
            "an agent's adapter was started"
        );
        let Link { tx, mut rx } = running.link;
        let (events, name) = (self.events.clone(), agent_id.to_owned());
        // An adapter that is a program can say why it stopped, which is what a user needs
        // to read when it stops as it starts: a missing login, a model it does not know.
        let last_words = running
            .guard
            .as_ref()
            .and_then(|guard| guard.downcast_ref::<archipel_agents::Lifeline>())
            .map(archipel_agents::Lifeline::ended);
        tokio::spawn(async move {
            while let Some(message) = rx.recv().await {
                let event = Event::FromAgent {
                    agent: name.clone(),
                    generation,
                    message,
                };
                if events.send(event).await.is_err() {
                    return;
                }
            }
            tracing::debug!(agent = %name, generation, "an adapter's link closed");
            let why = match last_words {
                Some(said) => tokio::time::timeout(LAST_WORDS, said).await.ok().flatten(),
                None => None,
            };
            let closed = Event::AgentClosed {
                agent: name,
                generation,
                why,
            };
            let _ = events.send(closed).await;
        });
        // An adapter that starts and then says nothing would keep everything that needs it
        // waiting. It gets this long to answer `initialize`. A daemon that has ended is not
        // waited for: the limit can be long, and this would keep its channel until then.
        let (events, name, limit) = (self.events.clone(), agent_id.to_owned(), self.start_timeout);
        tokio::spawn(async move {
            tokio::select! {
                () = tokio::time::sleep(limit) => {}
                () = events.closed() => return,
            }
            let overdue = Event::StartOverdue {
                agent: name,
                generation,
            };
            let _ = events.send(overdue).await;
        });
        agent.last_error = None;
        agent.missing = false;
        agent.running = Some(Adapter {
            tx,
            _guard: running.guard,
            generation,
            initialized: None,
            next_id: 0,
            calls: HashMap::new(),
            waiting: Vec::new(),
            listing: Vec::new(),
            early: Vec::new(),
            auth: None,
            checking_auth: false,
        });
        // Like every request, `initialize` passes the addons.
        self.call(
            agent_id,
            Call::Initialize,
            "initialize",
            initialize_params(),
        );
        Ok(())
    }

    /// What waited for an adapter to be usable goes on. Does nothing for one that already
    /// was, or whose answer to `initialize` is still to come.
    pub(super) fn adapter_ready(&mut self, agent_id: &str) {
        let Some(adapter) = self
            .agents
            .get_mut(agent_id)
            .and_then(|agent| agent.running.as_mut())
            .filter(|adapter| adapter.initialized.is_some())
        else {
            return;
        };
        adapter.checking_auth = false;
        let listing = std::mem::take(&mut adapter.listing);
        let waiting = std::mem::take(&mut adapter.waiting);
        for job in listing {
            self.ask_for_sessions(job, agent_id, None);
        }
        for (client, message) in waiting {
            self.handle(client, message);
        }
    }

    /// Sends a request to an adapter and remembers what to do with the answer.
    pub(super) fn call(&mut self, agent_id: &str, call: Call, method: &str, params: Value) {
        self.ids += 1;
        let sent = Sent {
            call,
            method: method.to_owned(),
            params,
            request: self.ids,
        };
        self.dispatch(agent_id, 0, sent);
    }

    /// A request cannot be answered by its adapter: tell whoever waits.
    pub(super) fn fail(&mut self, agent_id: &str, call: Call, why: &str) {
        match call {
            Call::New { client, id, .. }
            | Call::Fork { client, id, .. }
            | Call::Delete { client, id, .. }
            | Call::Settings { client, id, .. }
            | Call::Forward { client, id } => {
                self.refuse(client, &id, wire::INTERNAL_ERROR, why);
            }
            Call::Resume { root } => {
                if let Some(session) = self.sessions.get_mut(&root) {
                    session.resuming = false;
                    let adopting = std::mem::take(&mut session.adopting);
                    let queued = std::mem::take(&mut session.queued);
                    if adopting {
                        self.load_failed(&root);
                    }
                    for (client, message) in queued {
                        if let Some(id) = message.get("id") {
                            self.refuse(client, id, wire::INTERNAL_ERROR, why);
                        }
                    }
                }
            }
            Call::List { job, agent } => self.sessions_listed(job, &agent, &Value::Null),
            Call::Initialize => {}
            // Not knowing is no reason to hold everything back.
            Call::AuthStatus => self.adapter_ready(agent_id),
            Call::Addon { addon, id } => {
                let outcome = addon::Outcome::Error {
                    code: wire::INTERNAL_ERROR,
                    message: why.to_owned(),
                    data: None,
                };
                self.hook(addon, agent_id, false, |addon, cx, _| {
                    addon.reply(cx, id, &outcome);
                });
            }
        }
    }

    pub(super) fn agent_message(&mut self, agent_id: &str, generation: u64, message: Value) {
        let Some(adapter) = self
            .agents
            .get_mut(agent_id)
            .and_then(|agent| agent.running.as_mut())
            .filter(|adapter| adapter.generation == generation)
        else {
            return;
        };
        tracing::trace!(
            agent = %agent_id,
            method = text(&message, "/method"),
            "a message from an adapter"
        );
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        match (text(&message, "/method"), message.get("id")) {
            (None, Some(id)) => {
                if let Some(sent) = id.as_u64().and_then(|id| adapter.calls.remove(&id)) {
                    let layers = self.addons.len();
                    self.settle(agent_id, layers, sent, addon::Outcome::of(&message));
                } else {
                    tracing::debug!(
                        agent = %agent_id,
                        "an adapter answered a request the daemon does not wait for"
                    );
                }
            }
            (Some("session/update"), None) => self.agent_update(agent_id, params),
            (Some(method), Some(id)) => {
                let session = text(&params, "/sessionId");
                if session.is_some_and(|session| {
                    self.roots.contains_key(session) && !self.owns(agent_id, session)
                }) {
                    let why = "the request names a session of another agent";
                    tracing::warn!(
                        agent = %agent_id,
                        session,
                        method,
                        "an adapter's request was refused: it names a session of another agent"
                    );
                    let refusal = wire::error(id, wire::INVALID_PARAMS, why);
                    self.tell_adapter(agent_id, refusal);
                    return;
                }
                self.ids += 1;
                let ask = Ask {
                    asker: Asker::Adapter(id.clone()),
                    method: method.to_owned(),
                    params,
                    request: self.ids,
                };
                let layers = self.addons.len();
                self.ask(agent_id, layers, ask);
            }
            (Some(method), None) => {
                self.ids += 1;
                let notification = OneWay {
                    id: self.ids,
                    source: Source::Adapter,
                    what: What::AgentNotification(method.to_owned()),
                    body: params,
                };
                let layers = self.addons.len();
                self.pass(agent_id, layers, notification);
            }
            _ => {}
        }
    }

    pub(super) fn agent_answered(
        &mut self,
        agent_id: &str,
        generation: u64,
        call: Call,
        response: &Value,
    ) {
        match call {
            Call::Initialize => {
                let Some(result) = response.get("result") else {
                    return self.agent_stopped(
                        agent_id,
                        generation,
                        "the agent refused `initialize`",
                    );
                };
                let Some(adapter) = self.agents[agent_id].running.as_mut() else {
                    return;
                };
                adapter.initialized = Some(result.clone());
                // ACP: an adapter with this capability is asked with `auth/status`. It may
                // also say by itself, but only some time after this, and until then it
                // would look ready to somebody who is not signed in.
                adapter.checking_auth = result
                    .pointer("/capabilities/auth/status")
                    .is_some_and(Value::is_object);
                let asks = adapter.checking_auth;
                tracing::info!(
                    agent = %agent_id,
                    generation,
                    adapter = text(result, "/info/name"),
                    version = text(result, "/info/version"),
                    "an agent's adapter answered `initialize` and is ready"
                );
                if !asks {
                    return self.adapter_ready(agent_id);
                }
                let (events, agent) = (self.events.clone(), agent_id.to_owned());
                let limit = self.start_timeout.min(AUTH_WAIT);
                tokio::spawn(async move {
                    tokio::select! {
                        () = tokio::time::sleep(limit) => {}
                        () = events.closed() => return,
                    }
                    let _ = events.send(Event::AuthOverdue { agent, generation }).await;
                });
                self.call(agent_id, Call::AuthStatus, "auth/status", json!({}));
            }
            Call::AuthStatus => {
                let said = text(response, "/result/state").map(str::to_owned);
                if let Some(adapter) = self
                    .agents
                    .get_mut(agent_id)
                    .and_then(|agent| agent.running.as_mut())
                    // `unknown` says nothing against what the adapter has said by itself.
                    && let Some(state) = said.filter(|state| state != "unknown")
                {
                    adapter.auth = Some(state);
                }
                self.adapter_ready(agent_id);
            }
            Call::List { job, agent } => self.sessions_listed(job, &agent, response),
            Call::Fork {
                client,
                id,
                agent,
                cwd,
                setup,
            } => {
                let Some(session_id) = text(response, "/result/sessionId").map(str::to_owned)
                else {
                    return self.send(client, wire::relay(&id, response));
                };
                if self.refused_as_taken(client, &id, &session_id, &agent) {
                    return;
                }
                let at = self.now();
                let record = SessionRecord {
                    session_id: session_id.clone(),
                    agent_id: agent.clone(),
                    cwd,
                    title: None,
                    state: None,
                    setup,
                    head_seq: 0,
                    created_at: at,
                    updated_at: at,
                };
                if let Err(error) = self.store_loading(&record) {
                    return self.refuse_unstored(client, &id, &error);
                }
                // The copy comes with its history, which the adapter has not sent. Ask for it
                // the way an adopted session is loaded; until then apps that open it wait.
                let params = resume_params(&record, true);
                self.roots.insert(session_id.clone(), session_id.clone());
                self.sessions.insert(
                    session_id.clone(),
                    Session {
                        record,
                        live: false,
                        resuming: true,
                        adopting: true,
                        forked: true,
                        queued: Vec::new(),
                        subscribers: BTreeSet::from([client]),
                        pending: IndexMap::new(),
                        unstored: false,
                        lost: None,
                    },
                );
                tracing::info!(
                    session = %session_id,
                    agent = %agent_id,
                    "a session was copied at its harness: its history is asked for"
                );
                self.send(client, wire::relay(&id, response));
                self.early_updates(agent_id, &session_id);
                let call = Call::Resume { root: session_id };
                self.call(&agent, call, "session/resume", params);
            }
            Call::New {
                client,
                id,
                agent,
                cwd,
                setup,
            } => {
                let session_id = text(response, "/result/sessionId").map(str::to_owned);
                let Some(session_id) = session_id else {
                    return self.send(client, wire::relay(&id, response));
                };
                if self.refused_as_taken(client, &id, &session_id, &agent) {
                    return;
                }
                let at = self.now();
                let record = SessionRecord {
                    session_id: session_id.clone(),
                    agent_id: agent,
                    cwd,
                    title: None,
                    state: None,
                    setup,
                    head_seq: 0,
                    created_at: at,
                    updated_at: at,
                };
                if let Err(error) = self.store.put_session(&record) {
                    return self.refuse_unstored(client, &id, &error);
                }
                self.harness.remove(&session_id);
                self.roots.insert(session_id.clone(), session_id.clone());
                self.sessions.insert(
                    session_id.clone(),
                    Session {
                        record,
                        live: true,
                        resuming: false,
                        adopting: false,
                        forked: false,
                        queued: Vec::new(),
                        subscribers: BTreeSet::from([client]),
                        pending: IndexMap::new(),
                        unstored: false,
                        lost: None,
                    },
                );
                tracing::info!(session = %session_id, agent = %agent_id, "a session was created");
                self.send(client, wire::relay(&id, response));
                self.announce(&session_id);
                self.log_setup(&session_id, &response["result"]);
                self.early_updates(agent_id, &session_id);
            }
            Call::Resume { root } => self.resumed(agent_id, &root, response),
            Call::Delete {
                client,
                id,
                session,
            } => {
                if response.get("error").is_none()
                    && let Err(error) = self.removed(&session)
                {
                    // The harness has deleted it and the daemon's copy is still there. Saying
                    // "deleted" would be untrue: the session is in the next list. The app is
                    // told, and deleting it again removes the copy. The store is asked to
                    // remember that, so that a daemon started later finishes the removal.
                    tracing::error!(
                        session = %session,
                        agent = %agent_id,
                        error = %error,
                        "a session was deleted at its agent, but the daemon's copy could not be removed; deleting it again removes the copy"
                    );
                    if let Err(error) = self.store.set_mark(&session, Mark::Deleted, true) {
                        tracing::error!(
                            session = %session,
                            error = %error,
                            "that a session is deleted at its agent is remembered only until the daemon stops"
                        );
                    }
                    self.undeleted.insert(session.clone());
                    if let Some(kept) = self.sessions.get_mut(&session) {
                        kept.live = false;
                    }
                    let why = format!(
                        "the agent deleted the session, but the daemon's copy of it could not be removed; delete it again to remove the copy: {error}"
                    );
                    return self.refuse(client, &id, ext::ERROR_STORAGE, &why);
                }
                self.send(client, wire::relay(&id, response));
            }
            Call::Settings { client, id, root } => {
                self.send(client, wire::relay(&id, response));
                // ACP's answer has every setting as it now is; an adapter need not also say
                // them in an update. Without this a replay would show them as they were.
                if let Some(result) = response.get("result") {
                    self.log_setup(&root, result);
                }
            }
            Call::Forward { client, id } => self.send(client, wire::relay(&id, response)),
            Call::Addon { addon, id } => {
                let outcome = addon::Outcome::of(response);
                self.hook(addon, agent_id, false, |addon, cx, _| {
                    addon.reply(cx, id, &outcome);
                });
            }
        }
    }

    /// An adapter answered the daemon's `session/resume`: the session is live there, or
    /// could not be resumed. For a session whose history was asked for with it, this is
    /// where the load ends, one way or the other.
    fn resumed(&mut self, agent_id: &str, root: &str, response: &Value) {
        let Some(session) = self.sessions.get_mut(root) else {
            return;
        };
        session.resuming = false;
        let adopting = session.adopting;
        let Some(result) = response.get("result") else {
            session.adopting = false;
            let queued = std::mem::take(&mut session.queued);
            tracing::warn!(
                session = %root,
                agent = %agent_id,
                code = response.pointer("/error/code").and_then(serde_json::Value::as_i64),
                "a session could not be resumed at its agent"
            );
            if adopting {
                // Nothing usable was loaded: do not keep a half-empty log.
                self.load_failed(root);
            }
            for (client, message) in queued {
                if let Some(id) = message.get("id") {
                    self.send(client, wire::relay(id, response));
                }
            }
            return;
        };
        if adopting {
            // The setup values are the last of what is loaded. That the adapter is done says
            // nothing of the store: every write since the load began has to have worked
            // before the log is taken for the session.
            self.log_setup(root, result);
            let Some(session) = self.sessions.get_mut(root) else {
                return;
            };
            session.adopting = false;
            if let Some(error) = session.lost.take() {
                let queued = std::mem::take(&mut session.queued);
                tracing::error!(
                    session = %root,
                    agent = %agent_id,
                    error = %error,
                    "a session's history was loaded from its harness but not all of it could be stored; what was stored is dropped, and the session is loaded again when it is next opened"
                );
                self.load_failed(root);
                for (client, message) in queued {
                    if let Some(id) = message.get("id") {
                        self.refuse_unstored(client, id, &error);
                    }
                }
                return;
            }
            // The history is all there: the log can be taken for the session. If that
            // cannot be written down, the next daemon loads it once more.
            if let Err(error) = self.store.set_mark(root, Mark::Loading, false) {
                tracing::error!(
                    session = %root,
                    error = %error,
                    "a loaded session stays marked as being loaded, so the next daemon loads it again"
                );
            }
        }
        let Some(session) = self.sessions.get_mut(root) else {
            return;
        };
        session.live = true;
        let queued = std::mem::take(&mut session.queued);
        tracing::info!(
            session = %root,
            agent = %agent_id,
            loaded = adopting,
            "a session is live at its agent"
        );
        if !adopting {
            self.log_setup(root, result);
        }
        self.announce(root);
        for (client, message) in queued {
            self.handle(client, message);
        }
    }

    /// Whether the adapter has been asked for a new session and the daemon does not know
    /// its id yet. Until it does, the adapter's updates for it are kept.
    fn makes_a_session(&self, agent_id: &str) -> bool {
        let makes = |call: &Call| matches!(call, Call::New { .. } | Call::Fork { .. });
        let asked = self
            .agents
            .get(agent_id)
            .and_then(|agent| agent.running.as_ref())
            .is_some_and(|adapter| adapter.calls.values().any(|sent| makes(&sent.call)));
        // Or it has answered, and an addon holds the answer.
        asked
            || self.held.values().any(|held| {
                held.agent == agent_id
                    && matches!(&held.what, HeldWhat::Response(sent, _) if makes(&sent.call))
            })
    }

    /// Takes in the updates that arrived for a session before the daemon knew of it.
    fn early_updates(&mut self, agent_id: &str, session_id: &str) {
        let Some(adapter) = self
            .agents
            .get_mut(agent_id)
            .and_then(|agent| agent.running.as_mut())
        else {
            return;
        };
        let (early, rest): (Vec<Value>, Vec<Value>) = std::mem::take(&mut adapter.early)
            .into_iter()
            .partition(|params| text(params, "/sessionId") == Some(session_id));
        adapter.early = rest;
        for params in early {
            self.agent_update(agent_id, params);
        }
    }

    /// Drops the early updates nobody will claim: no session is being made any more.
    pub(super) fn drop_early_updates(&mut self, agent_id: &str) {
        if !self.makes_a_session(agent_id)
            && let Some(adapter) = self
                .agents
                .get_mut(agent_id)
                .and_then(|agent| agent.running.as_mut())
        {
            adapter.early.clear();
        }
    }

    fn agent_update(&mut self, agent_id: &str, params: Value) {
        let (Some(session_id), Some(update)) = (text(&params, "/sessionId"), params.get("update"))
        else {
            return;
        };
        let Some(root) = self.roots.get(session_id).cloned() else {
            // The session's `session/new` or `session/fork` has not been answered yet. An
            // update for an unknown session while no session is being made is not kept: it
            // would end up, much later, in whatever session came to have that id.
            if self.makes_a_session(agent_id)
                && let Some(adapter) = self.agents[agent_id].running.as_mut()
                && adapter.early.len() < MAX_EARLY_UPDATES
            {
                adapter.early.push(params);
                if adapter.early.len() == MAX_EARLY_UPDATES {
                    tracing::warn!(
                        agent = %agent_id,
                        kept = MAX_EARLY_UPDATES,
                        "an adapter sends updates for a session it has not named yet; further ones are dropped"
                    );
                }
            } else {
                tracing::debug!(
                    agent = %agent_id,
                    "an update for a session the daemon does not know was dropped"
                );
            }
            return;
        };
        if !self.owns(agent_id, session_id) {
            tracing::debug!(
                agent = %agent_id,
                session = %session_id,
                "an adapter's update was dropped: the session is another agent's"
            );
            return; // Another agent's session: not this adapter's to add to.
        }
        if let Some(child) = subagent_session(update) {
            // Before the addons see it: what the subagent says next must find its session,
            // also while an addon holds this.
            self.claim_subagent(&root, child);
        }
        if text(update, "/sessionUpdate") == Some("replay_complete") {
            return; // The end of the harness's own replay, while adopting. Not content.
        }
        self.ids += 1;
        let update = OneWay {
            id: self.ids,
            source: Source::Adapter,
            what: What::Update(session_id.to_owned()),
            body: update.clone(),
        };
        let layers = self.addons.len();
        self.pass(agent_id, layers, update);
    }

    /// An adapter is gone (it exited, or the daemon gives up on it). Everything waiting on it
    /// fails, and its sessions stop being live. The next request for one of them starts it again.
    pub(super) fn agent_stopped(&mut self, agent_id: &str, generation: u64, why: &str) {
        let Some(agent) = self.agents.get_mut(agent_id) else {
            return;
        };
        if agent.running.as_ref().map(|adapter| adapter.generation) != Some(generation) {
            return;
        }
        let Some(adapter) = agent.running.take() else {
            return;
        };
        tracing::warn!(
            agent = %agent_id,
            generation,
            reason = why,
            ready = adapter.initialized.is_some(),
            unanswered = adapter.calls.len(),
            waiting = adapter.waiting.len(),
            "an agent's adapter stopped"
        );
        agent.last_error = Some(why.to_owned());
        agent.missing = false;
        agent.stopping.clone_from(&adapter.initialized);
        // What addons held for this adapter ends with it. A call of an addon's own method
        // belongs to no adapter and stays.
        let held: Vec<u64> = self
            .held
            .iter()
            .filter(|(_, held)| {
                held.agent == agent_id
                    && !matches!(held.what, HeldWhat::Method(_) | HeldWhat::Edge(_))
            })
            .map(|(id, _)| *id)
            .collect();
        let mut unanswered: Vec<Sent> = adapter.calls.into_values().collect();
        for id in held {
            match self.held.remove(&id).map(|held| held.what) {
                Some(HeldWhat::Request(sent) | HeldWhat::Response(sent, _)) => {
                    unanswered.push(*sent);
                }
                Some(HeldWhat::Ask(ask)) => {
                    self.deliver(agent_id, &ask.asker, &wire::cancelled(&ask.method));
                }
                Some(HeldWhat::Answer(answered)) => {
                    let method = &answered.ask.method;
                    if let Some(entry) = &answered.entry
                        && let Some(root) = self.roots.get(&entry.session_id).cloned()
                    {
                        let by = Some("daemon".to_owned());
                        self.resolve(&root, entry, wire::cancelled_as_logged(method), by);
                    }
                    self.deliver(agent_id, &answered.ask.asker, &wire::cancelled(method));
                }
                _ => {}
            }
        }
        for sent in unanswered {
            self.fail(agent_id, sent.call, why);
        }
        // A list that waited for this agent goes on without it.
        for job in adapter.listing {
            self.sessions_listed(job, agent_id, &Value::Null);
        }
        for (client, message) in adapter.waiting {
            let Some(id) = message.get("id") else {
                continue;
            };
            if text(&message, "/method") == Some("initialize") {
                let result = self.initialize_result(client);
                self.reply(client, id, result);
            } else {
                self.refuse(client, id, wire::INTERNAL_ERROR, why);
            }
        }
        let stopped: Vec<String> = self
            .sessions
            .iter()
            .filter(|(_, session)| session.live && session.record.agent_id == agent_id)
            .map(|(root, _)| root.clone())
            .collect();
        for root in stopped {
            if let Some(session) = self.sessions.get_mut(&root) {
                session.live = false;
            }
            self.end_turn(&root, why);
            self.announce(&root);
        }
        for index in (0..self.addons.len()).rev() {
            self.hook(index, agent_id, true, |addon, cx, agent| {
                addon.stopped(cx, &agent, why);
            });
        }
        if let Some(agent) = self.agents.get_mut(agent_id) {
            agent.stopping = None;
        }
    }

    /// The agent of a request that names none: the first whose program is there, or that
    /// cannot tell; else the first.
    pub(super) fn default_agent(&self) -> Option<String> {
        self.agents
            .iter()
            .find(|(_, agent)| {
                agent.running.is_some()
                    || !matches!(agent.spec.launcher.program(), Some(Program::Missing(_)))
            })
            .or_else(|| self.agents.first())
            .map(|(id, _)| id.clone())
    }

    pub(super) fn agent_infos(&self) -> Vec<ext::AgentInfo> {
        self.agents
            .values()
            .map(|agent| {
                let info = agent
                    .running
                    .as_ref()
                    .and_then(|adapter| adapter.initialized.as_ref());
                // Looked for again at every list, so that a harness installed or removed
                // since is seen without a restart.
                let program = match agent.running {
                    None => agent.spec.launcher.program(),
                    Some(_) => None,
                };
                let harness = agent.spec.harness.as_deref().and_then(catalog::harness);
                // The harness may be there with only its adapter missing: then say so, and
                // ask for the adapter alone.
                let present = match (&program, harness) {
                    (Some(Program::Missing(_)), Some(harness)) if harness.adapter.is_some() => {
                        let places = self
                            .installer
                            .as_ref()
                            .map_or(catalog::usual_places(), |installer| &installer.places);
                        harness.present(places)
                    }
                    _ => None,
                };
                let absent = match (&program, &present, harness) {
                    (Some(Program::Missing(command)), Some(found), Some(harness)) => Some(format!(
                        "{} is installed ({}), but not its ACP adapter: {}",
                        harness.name,
                        found.display(),
                        not_found(command)
                    )),
                    (Some(Program::Missing(command)), _, _) => Some(not_found(command)),
                    _ => None,
                };
                // An earlier start that found nothing says nothing once the program is there.
                let missing = agent.missing && !matches!(program, Some(Program::Found(_)));
                let failed = agent.running.is_none()
                    && agent.last_error.is_some()
                    && (missing || !agent.missing);
                let installable = absent.is_some()
                    && self.installer.is_some()
                    && harness.is_some_and(|harness| harness.adapter.is_some());
                ext::AgentInfo {
                    agent_id: agent.spec.id.clone(),
                    name: agent.spec.name.clone(),
                    version: info
                        .and_then(|result| text(result, "/info/version"))
                        .map(str::to_owned),
                    readiness: match &agent.running {
                        None if absent.is_some() => ext::AgentReadiness::NotInstalled,
                        None if failed && missing => ext::AgentReadiness::NotInstalled,
                        None if failed => ext::AgentReadiness::Error,
                        None => ext::AgentReadiness::NotStarted,
                        Some(adapter) if !adapter.ready() => ext::AgentReadiness::Starting,
                        Some(adapter) if adapter.auth.as_deref() == Some("unauthenticated") => {
                            ext::AgentReadiness::NeedsLogin
                        }
                        Some(_) => ext::AgentReadiness::Ready,
                    },
                    detail: absent.or_else(|| agent.last_error.clone().filter(|_| failed)),
                    capabilities: info.and_then(|result| result.get("capabilities")).cloned(),
                    source: Some(agent.source),
                    program: match program {
                        Some(Program::Found(path)) => Some(path.display().to_string()),
                        _ => None,
                    },
                    install: harness.map(|harness| harness.install(present.is_some())),
                    login: harness.map(|harness| harness.login.to_owned()),
                    installable,
                }
            })
            .collect()
    }

    /// Hands an adapter a message it does not answer: a notification, or the answer to a
    /// request of its own. Says whether the adapter's queue took it.
    pub(super) fn offer(&self, agent_id: &str, message: Value) -> bool {
        self.agents
            .get(agent_id)
            .and_then(|agent| agent.running.as_ref())
            .is_some_and(|adapter| adapter.tx.try_send(message).is_ok())
    }

    /// Takes a place in an adapter's queue for a message to come, which is then sure to be
    /// taken. `None` when the queue is full or the adapter is gone.
    pub(super) fn room(&self, agent_id: &str) -> Option<mpsc::OwnedPermit<Value>> {
        let adapter = self.agents.get(agent_id)?.running.as_ref()?;
        adapter.tx.clone().try_reserve_owned().ok()
    }

    /// Gives up on an adapter that does not take what it is sent, as [`Daemon::dispatch`]
    /// does for a request: whatever waits on it fails, and its turns end as interrupted.
    pub(super) fn give_up(&mut self, agent_id: &str) {
        let running = self
            .agents
            .get(agent_id)
            .and_then(|agent| agent.running.as_ref());
        if let Some(generation) = running.map(|adapter| adapter.generation) {
            self.agent_stopped(agent_id, generation, "the agent stopped responding");
        }
    }

    /// [`Daemon::offer`], giving up on an adapter that does not take the message. A message
    /// that is dropped without a word would leave a turn waiting for good.
    pub(super) fn tell_adapter(&mut self, agent_id: &str, message: Value) -> bool {
        let taken = self.offer(agent_id, message);
        if !taken {
            self.give_up(agent_id);
        }
        taken
    }
}

/// What a user reads about a program that is not there.
fn not_found(command: &str) -> String {
    if command.contains('/') {
        format!("`{command}` is not there, or cannot be run")
    } else {
        format!("`{command}` was not found on the PATH or where programs are usually installed")
    }
}
