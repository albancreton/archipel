//! The Pi profile: Pi's adapter (`pi-acp`, ACP v1) presented to the daemon as an ACP v2 adapter.
//!
//! Two things differ from Claude's adapter, and both are hidden here so the daemon has one way
//! of working:
//!
//! **The protocol.** `pi-acp` speaks ACP v1. The translation is the one every v1 adapter gets
//! ([`crate::v1`]). One thing Pi lacks is added here: there is no way to choose the model
//! when a session is made, so the configured model is selected right after.
//!
//! What `pi-acp` says in its own way (its banner and queue notices as assistant text, the
//! tool's name as a tool call's title, its queue's state on the session's title) is not
//! touched here. Those are addons: `crates/archipel-addons/src/pi`.
//!
//! **Processes.** One `pi-acp` (and its `pi`) serves one session. This module starts one per
//! session, stops those that have been idle for a while, and starts them again with
//! `session/load` when the session is used. The daemon sees one adapter with many sessions that
//! are always there.

pub use crate::v1::Ids;
use crate::{
    AgentSpec, Launcher, Running,
    v1::{
        self, Outbox, config_options as config_options_v2, failure, notice, offer, random_id,
        relay, result, text,
    },
};
use archipel_transport::{Link, QUEUE};
use serde_json::{Value, json};
use std::{any::Any, collections::HashMap, io, sync::Arc, time::Duration};
use tokio::{sync::mpsc, time::Instant};

/// The Pi profile. As a [`Launcher`] it starts the translator, which starts `pi-acp` as needed.
#[derive(Clone)]
pub struct Pi {
    /// Starts one `pi-acp` process.
    pub adapter: Arc<dyn Launcher>,
    /// The model to select in every new session. Without it Pi uses its own default.
    pub model: Option<String>,
    /// A session's process is stopped once nothing was asked of it and it said nothing for
    /// this long.
    pub idle: Duration,
    pub ids: Ids,
}

impl Pi {
    #[must_use]
    pub fn new(adapter: Arc<dyn Launcher>) -> Self {
        Self {
            adapter,
            model: None,
            idle: Duration::from_secs(600),
            ids: Arc::new(random_id),
        }
    }

    /// The agent `pi` built on this profile.
    #[must_use]
    pub fn spec(self) -> AgentSpec {
        AgentSpec {
            id: "pi".to_owned(),
            name: "Pi".to_owned(),
            harness: Some("pi".to_owned()),
            launcher: Arc::new(self),
        }
    }
}

impl Launcher for Pi {
    fn launch(&self) -> io::Result<Running> {
        let (ours, theirs) = Link::pair();
        tokio::spawn(run(self.clone(), theirs));
        Ok(Running {
            link: ours,
            guard: None,
        })
    }

    fn program(&self) -> Option<crate::Program> {
        self.adapter.program()
    }
}

async fn run(config: Pi, daemon: Link) {
    let (events, mut inbox) = mpsc::channel(QUEUE);
    let Link {
        tx: to_daemon,
        rx: mut from_daemon,
    } = daemon;
    let mut tick = tokio::time::interval((config.idle / 2).max(Duration::from_millis(10)));
    let mut translator = Translator {
        config,
        out: Outbox::default(),
        events,
        processes: HashMap::new(),
        sessions: HashMap::new(),
        spare: None,
        welcome: None,
        greeting: Vec::new(),
        asks: HashMap::new(),
        next: 0,
    };
    loop {
        // Everything said so far reaches the daemon before anything more is read.
        if !translator.out.flush(&to_daemon).await {
            return;
        }
        tokio::select! {
            message = from_daemon.recv() => match message {
                Some(message) => translator.daemon_message(message),
                None => return,
            },
            Some((process, message)) = inbox.recv() => match message {
                Some(message) => translator.adapter_message(process, message),
                None => translator.process_gone(process, "the Pi process stopped"),
            },
            _ = tick.tick() => translator.stop_idle(),
        }
    }
}

struct Translator {
    config: Pi,
    /// What the daemon is told next.
    out: Outbox,
    /// For the tasks that read from `pi-acp` processes.
    events: mpsc::Sender<(u64, Option<Value>)>,
    processes: HashMap<u64, Process>,
    sessions: HashMap<String, Session>,
    /// A started process that has no session yet.
    spare: Option<u64>,
    /// `pi-acp`'s `initialize` result, once one process has answered.
    welcome: Option<Value>,
    /// Ids of the daemon's `initialize` requests that wait for `welcome`.
    greeting: Vec<Value>,
    /// Requests passed from a process to the daemon: our id to the process and its id.
    asks: HashMap<String, (u64, Value)>,
    next: u64,
}

struct Process {
    tx: mpsc::Sender<Value>,
    _guard: Option<Box<dyn Any + Send>>,
    /// False until the process has answered `initialize`.
    ready: bool,
    /// Calls held back until it is ready.
    held: Vec<(Call, String, Value)>,
    next_id: u64,
    calls: HashMap<u64, Call>,
    session: Option<String>,
    /// When something was last asked of it for its session, or it last said something.
    used: Instant,
}

/// Why a request was sent to a process, and what to do with the answer.
enum Call {
    Initialize,
    New {
        id: Value,
        cwd: String,
        servers: Value,
    },
    /// Selecting the configured model right after `session/new`. `options` are the settings
    /// the new session said it has, which stand if the model is refused.
    NewModel {
        id: Value,
        session: String,
        options: Value,
    },
    Prompt {
        session: String,
    },
    Config {
        id: Value,
    },
    Load {
        session: String,
        id: Option<Value>,
    },
    /// `session/list`. It is about no session, so it does not count as a use of the process
    /// it is sent to: an app that keeps listing would keep that process for ever.
    List {
        id: Value,
    },
    /// `session/delete`: once it worked, the session and its process are gone.
    Deleted {
        id: Value,
        session: String,
    },
    /// The answer goes back to the daemon unchanged.
    Relay {
        id: Value,
    },
}

struct Session {
    /// The turns and the message being streamed, as every v1 adapter needs them kept.
    turns: v1::Session,
    /// The MCP servers the session was last given. A reload gives them again.
    servers: Value,
    process: Option<u64>,
    /// `session/load` is under way.
    loading: bool,
    /// The daemon asked for the history, so the reload's replay is passed on.
    replaying: bool,
    /// Daemon messages held back until the session's process is up again.
    waiting: Vec<Value>,
}

impl Translator {
    /// Tells the daemon.
    fn send(&mut self, message: Value) {
        self.out.push(message);
    }

    /// Tells a process. One that does not take the message is given up, which fails what
    /// waited on it and ends its session's turn.
    fn tell(&mut self, process: u64, message: Value) {
        let taken = self
            .processes
            .get(&process)
            .is_some_and(|entry| offer(&entry.tx, message));
        if !taken {
            self.process_gone(process, "pi-acp takes nothing more of what it is sent");
        }
    }

    fn emit(&mut self, session: &str, update: Value) {
        self.send(
            json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": session, "update": update,
            }}),
        );
    }

    // ---- processes -------------------------------------------------------------------------

    fn start(&mut self) -> Result<u64, String> {
        let running = self.config.adapter.launch().map_err(|error| {
            tracing::error!(error = %error, "pi-acp could not be started");
            format!("could not start pi-acp: {error}")
        })?;
        self.next += 1;
        let id = self.next;
        tracing::debug!(process = id, "a pi-acp process was started");
        let Link { tx, mut rx } = running.link;
        let events = self.events.clone();
        tokio::spawn(async move {
            while let Some(message) = rx.recv().await {
                if events.send((id, Some(message))).await.is_err() {
                    return;
                }
            }
            let _ = events.send((id, None)).await;
        });
        self.processes.insert(
            id,
            Process {
                tx,
                _guard: running.guard,
                ready: false,
                held: Vec::new(),
                next_id: 1,
                calls: HashMap::from([(0, Call::Initialize)]),
                session: None,
                used: Instant::now(),
            },
        );
        let hello =
            json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": v1::hello()});
        self.tell(id, hello);
        Ok(id)
    }

    /// Sends a request to a process, once it is ready.
    fn call(&mut self, process: u64, call: Call, method: &str, params: Value) {
        let Some(entry) = self.processes.get_mut(&process) else {
            return self.fail(call, "the Pi process stopped");
        };
        if !matches!(call, Call::List { .. }) {
            entry.used = Instant::now();
        }
        if !entry.ready {
            entry.held.push((call, method.to_owned(), params));
            return;
        }
        let id = entry.next_id;
        entry.next_id += 1;
        entry.calls.insert(id, call);
        self.tell(
            process,
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
        );
    }

    /// Answers the daemon's request behind a call that will get no answer.
    fn fail(&mut self, call: Call, why: &str) {
        match call {
            Call::New { id, .. }
            | Call::NewModel { id, .. }
            | Call::Config { id }
            | Call::List { id }
            | Call::Deleted { id, .. }
            | Call::Relay { id }
            | Call::Load { id: Some(id), .. } => self.send(failure(&id, why)),
            Call::Load { id: None, .. } | Call::Prompt { .. } | Call::Initialize => {}
        }
    }

    /// A process without a session: the spare one, or a new one.
    fn free_process(&mut self) -> Result<u64, String> {
        match self.spare.take() {
            Some(spare) => Ok(spare),
            None => self.start(),
        }
    }

    // ---- from the daemon -------------------------------------------------------------------

    fn daemon_message(&mut self, message: Value) {
        let method = text(&message, "/method").map(str::to_owned);
        let id = message.get("id").cloned();
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        match (method.as_deref(), id) {
            (Some("initialize"), Some(id)) => {
                if self.welcome.is_some() {
                    let welcome = self.welcome_v2();
                    return self.send(result(&id, welcome));
                }
                self.greeting.push(id);
                if self.processes.is_empty() {
                    match self.start() {
                        Ok(process) => self.spare = Some(process),
                        Err(why) => self.greet_failed(&why),
                    }
                }
            }
            (Some("session/new"), Some(id)) => match self.free_process() {
                Ok(process) => {
                    let servers = params
                        .get("mcpServers")
                        .cloned()
                        .unwrap_or_else(|| json!([]));
                    let cwd = text(&params, "/cwd").unwrap_or_default().to_owned();
                    let params = json!({"cwd": cwd, "mcpServers": servers});
                    let call = Call::New { id, cwd, servers };
                    self.call(process, call, "session/new", params);
                }
                Err(why) => self.send(failure(&id, &why)),
            },
            (Some("session/list"), Some(id)) => {
                let process = match self.spare.or_else(|| self.processes.keys().next().copied()) {
                    Some(process) => Ok(process),
                    None => self.start().inspect(|process| self.spare = Some(*process)),
                };
                match process {
                    Ok(process) => self.call(process, Call::List { id }, "session/list", params),
                    Err(why) => self.send(failure(&id, &why)),
                }
            }
            (Some("session/resume"), Some(id)) => self.resume(id, &params, message),
            (Some(_), _) => match text(&params, "/sessionId").map(str::to_owned) {
                Some(session) => self.for_session(&session, message),
                None => {
                    if let Some(id) = message.get("id") {
                        self.send(failure(id, "not supported by the Pi profile"));
                    }
                }
            },
            // The daemon answers a request that a process made.
            (None, Some(id)) => {
                let asked = id.as_str().and_then(|id| self.asks.remove(id));
                if let Some((process, their_id)) = asked {
                    self.used(process);
                    self.tell(process, relay(&their_id, &message));
                }
            }
            (None, None) => {}
        }
    }

    /// The process was used just now.
    fn used(&mut self, process: u64) {
        if let Some(entry) = self.processes.get_mut(&process) {
            entry.used = Instant::now();
        }
    }

    /// `session/resume`: makes sure the session has a process, and has its history sent
    /// again if the daemon asks for it.
    fn resume(&mut self, id: Value, params: &Value, message: Value) {
        let Some(session) = text(params, "/sessionId").map(str::to_owned) else {
            return self.send(failure(&id, "expected a sessionId"));
        };
        let cwd = text(params, "/cwd").unwrap_or_default().to_owned();
        let replay = params.get("replayFrom").is_some();
        let servers = params.get("mcpServers").cloned();
        let up = self.sessions.get_mut(&session).and_then(|known| {
            if let Some(servers) = &servers {
                known.servers = servers.clone();
            }
            Some((known.process?, known.loading, known.turns.outstanding > 0))
        });
        let Some((process, loading, in_a_turn)) = up else {
            return self.load(&session, cwd, Some(id), replay, servers);
        };
        if !replay {
            // It is up, or will be: what the daemon sends next waits for that.
            return self.send(result(&id, json!({})));
        }
        if loading {
            // Looked at again once that reload is over.
            if let Some(known) = self.sessions.get_mut(&session) {
                known.waiting.push(message);
            }
            return;
        }
        // The daemon asks for the history of a session that is up. `pi-acp` replays when it
        // loads a session, and a process loads one once: so the session gets a new process.
        let busy = in_a_turn
            || self.asks.values().any(|(asker, _)| *asker == process)
            || self
                .processes
                .get(&process)
                .is_some_and(|entry| !entry.calls.is_empty() || !entry.held.is_empty());
        if busy {
            let why = "the session is in use; its history can be sent again once it is not";
            return self.send(failure(&id, why));
        }
        self.processes.remove(&process);
        if let Some(known) = self.sessions.get_mut(&session) {
            known.process = None;
        }
        self.load(&session, cwd, Some(id), true, servers);
    }

    /// Handles a daemon message about a session, starting the session's process first if it
    /// was stopped.
    fn for_session(&mut self, session: &str, message: Value) {
        let Some(entry) = self.sessions.get_mut(session) else {
            if let Some(id) = message.get("id") {
                self.send(failure(id, "unknown session"));
            }
            return;
        };
        if entry.process.is_some() && !entry.loading {
            return self.act(session, &message);
        }
        if entry.process.is_none() && message.get("id").is_none() {
            // A notification, such as `session/cancel`, for a session whose process was
            // stopped: nothing runs there that it could be about.
            return;
        }
        entry.waiting.push(message);
        if entry.process.is_none() {
            let cwd = entry.turns.cwd.clone();
            self.load(session, cwd, None, false, None);
        }
    }

    /// Starts a process for a session and reloads the session in it. `servers` are the MCP
    /// servers the daemon gives with this reload, if it gives any.
    fn load(
        &mut self,
        session: &str,
        cwd: String,
        id: Option<Value>,
        replay: bool,
        servers: Option<Value>,
    ) {
        let process = match self.free_process() {
            Ok(process) => process,
            Err(why) => {
                if let Some(id) = id {
                    self.send(failure(&id, &why));
                }
                return self.fail_waiting(session, &why);
            }
        };
        let entry = self.sessions.entry(session.to_owned()).or_insert(Session {
            turns: v1::Session::new(cwd.clone()),
            servers: json!([]),
            process: None,
            loading: false,
            replaying: false,
            waiting: Vec::new(),
        });
        if let Some(servers) = servers {
            entry.servers = servers;
        }
        let servers = entry.servers.clone();
        entry.process = Some(process);
        entry.loading = true;
        entry.replaying = replay;
        entry.turns.break_stream();
        if let Some(started) = self.processes.get_mut(&process) {
            started.session = Some(session.to_owned());
        }
        let params = json!({"sessionId": session, "cwd": cwd, "mcpServers": servers});
        let call = Call::Load {
            session: session.to_owned(),
            id,
        };
        self.call(process, call, "session/load", params);
    }

    fn fail_waiting(&mut self, session: &str, why: &str) {
        let waiting = self
            .sessions
            .get_mut(session)
            .map(|entry| std::mem::take(&mut entry.waiting))
            .unwrap_or_default();
        for message in waiting {
            if let Some(id) = message.get("id") {
                self.send(failure(id, why));
            }
        }
    }

    /// Carries out a daemon message for a session whose process is up.
    fn act(&mut self, session: &str, message: &Value) {
        let Some(entry) = self.sessions.get_mut(session) else {
            return;
        };
        let Some(process) = entry.process else {
            return;
        };
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        match (text(message, "/method"), message.get("id").cloned()) {
            (Some("session/prompt"), Some(id)) => {
                let (answer, updates) = entry.turns.prompted(&params["prompt"], &self.config.ids);
                self.send(result(&id, answer));
                for update in updates {
                    self.emit(session, update);
                }
                let call = Call::Prompt {
                    session: session.to_owned(),
                };
                let params = json!({"sessionId": session, "prompt": params["prompt"]});
                self.call(process, call, "session/prompt", params);
            }
            (Some("session/set_config_option"), Some(id)) => {
                let params = json!({
                    "sessionId": session,
                    "configId": params["configId"],
                    "value": params["value"],
                });
                self.call(
                    process,
                    Call::Config { id },
                    "session/set_config_option",
                    params,
                );
            }
            (Some("session/delete"), Some(id)) => {
                let call = Call::Deleted {
                    id,
                    session: session.to_owned(),
                };
                self.call(process, call, "session/delete", params);
            }
            // Not a method this profile knows: pass it on and let `pi-acp` decide.
            (Some(method), Some(id)) => self.call(process, Call::Relay { id }, method, params),
            (Some(_), None) => {
                // A notification, such as `session/cancel`: the same in v1.
                self.used(process);
                self.tell(process, message.clone());
            }
            (None, _) => {}
        }
    }

    // ---- from pi-acp -----------------------------------------------------------------------

    fn adapter_message(&mut self, process: u64, message: Value) {
        let Some(entry) = self.processes.get_mut(&process) else {
            return; // from a process that was already stopped
        };
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        match (text(&message, "/method"), message.get("id")) {
            (None, Some(id)) => {
                if let Some(call) = id.as_u64().and_then(|id| entry.calls.remove(&id)) {
                    if !matches!(call, Call::List { .. }) {
                        entry.used = Instant::now();
                    }
                    self.answered(process, call, &message);
                }
            }
            (Some("session/update"), None) => {
                let (Some(session), Some(update)) =
                    (text(&params, "/sessionId"), params.get("update"))
                else {
                    return;
                };
                // A process that speaks is not idle, however long its turn has run.
                entry.used = Instant::now();
                let Some(known) = self.sessions.get_mut(session) else {
                    return; // before `session/new` is answered: the startup banner and the like
                };
                if known.loading && !known.replaying {
                    return; // the replay of a reload nobody asked to see
                }
                for update in known.turns.translate(update, &self.config.ids) {
                    self.emit(session, update);
                }
            }
            (Some(method), Some(id)) => {
                entry.used = Instant::now();
                self.next += 1;
                let ask = format!("pi-ask-{}", self.next);
                self.asks.insert(ask.clone(), (process, id.clone()));
                let params = match method {
                    "session/request_permission" => {
                        let session = text(&params, "/sessionId").unwrap_or_default().to_owned();
                        let cwd = self.sessions.get(&session).map(|s| s.turns.cwd.clone());
                        let (params, before) = v1::permission_in(&cwd.unwrap_or_default(), params);
                        for update in before {
                            self.emit(&session, update);
                        }
                        params
                    }
                    _ => params,
                };
                self.send(json!({"jsonrpc": "2.0", "id": ask, "method": method, "params": params}));
            }
            _ => {}
        }
    }

    fn answered(&mut self, process: u64, call: Call, response: &Value) {
        let answer = response.get("result");
        match call {
            Call::Initialize => {
                let Some(answer) = answer else {
                    return self.process_gone(process, "pi-acp refused `initialize`");
                };
                if self.welcome.is_none() {
                    self.welcome = Some(answer.clone());
                }
                let welcome = self.welcome_v2();
                for id in std::mem::take(&mut self.greeting) {
                    self.send(result(&id, welcome.clone()));
                }
                let held = match self.processes.get_mut(&process) {
                    Some(entry) => {
                        entry.ready = true;
                        std::mem::take(&mut entry.held)
                    }
                    None => Vec::new(),
                };
                for (call, method, params) in held {
                    self.call(process, call, &method, params);
                }
            }
            Call::New { id, cwd, servers } => {
                let Some(session) = answer.and_then(|answer| text(answer, "/sessionId")) else {
                    self.send(relay(&id, response));
                    // The process is given up. Whatever else waited on it is told.
                    return self.process_gone(process, "pi-acp could not start a session");
                };
                let session = session.to_owned();
                if let Some(entry) = self.processes.get_mut(&process) {
                    entry.session = Some(session.clone());
                }
                self.sessions.insert(
                    session.clone(),
                    Session {
                        turns: v1::Session::new(cwd),
                        servers,
                        process: Some(process),
                        loading: false,
                        replaying: false,
                        waiting: Vec::new(),
                    },
                );
                let options = config_options_v2(answer.and_then(|a| a.get("configOptions")));
                match self.config.model.clone() {
                    Some(model) => {
                        let params =
                            json!({"sessionId": session, "configId": "model", "value": model});
                        let call = Call::NewModel {
                            id,
                            session,
                            options,
                        };
                        self.call(process, call, "session/set_config_option", params);
                    }
                    None => {
                        self.send(result(
                            &id,
                            json!({"sessionId": session, "configOptions": options}),
                        ));
                    }
                }
            }
            Call::NewModel {
                id,
                session,
                options,
            } => {
                // A model that is refused leaves the session as it was made.
                let options = match answer {
                    Some(answer) => config_options_v2(answer.get("configOptions")),
                    None => options,
                };
                self.send(result(
                    &id,
                    json!({"sessionId": session, "configOptions": options}),
                ));
                if answer.is_none() {
                    self.emit(
                        &session,
                        notice(
                            "warning",
                            "The configured model could not be selected",
                            response,
                        ),
                    );
                }
            }
            Call::Prompt { session } => {
                let Some(entry) = self.sessions.get_mut(&session) else {
                    return;
                };
                for update in entry.turns.turn_ended(response) {
                    self.emit(&session, update);
                }
            }
            Call::Config { id } => match answer {
                Some(answer) => {
                    let options = config_options_v2(answer.get("configOptions"));
                    self.send(result(&id, json!({ "configOptions": options })));
                }
                None => self.send(relay(&id, response)),
            },
            Call::Relay { id } | Call::List { id } => self.send(relay(&id, response)),
            Call::Deleted { id, session } => {
                self.send(relay(&id, response));
                if answer.is_some() {
                    self.sessions.remove(&session);
                    self.process_gone(process, "the session was deleted");
                }
            }
            Call::Load { session, id } => {
                let Some(entry) = self.sessions.get_mut(&session) else {
                    return;
                };
                entry.loading = false;
                let replayed = std::mem::take(&mut entry.replaying);
                entry.turns.break_stream();
                let Some(answer) = answer else {
                    if let Some(id) = &id {
                        self.send(relay(id, response));
                    }
                    // The process is given up. Whatever waited on it or on the session is told.
                    return self.process_gone(process, "the session could not be reloaded");
                };
                let waiting = std::mem::take(&mut entry.waiting);
                if let Some(id) = id {
                    // What ACP asks of a resume: the replay if any, the current state, the answer.
                    if replayed {
                        self.emit(&session, json!({"sessionUpdate": "replay_complete"}));
                    }
                    self.emit(
                        &session,
                        json!({"sessionUpdate": "state_update", "state": "idle", "background": []}),
                    );
                    let options = config_options_v2(answer.get("configOptions"));
                    self.send(result(&id, json!({ "configOptions": options })));
                }
                // As if they came now: one may be a resume that asks for the history.
                for message in waiting {
                    self.daemon_message(message);
                }
            }
        }
    }

    /// A process ended, or is given up on. Whatever waited on it fails.
    fn process_gone(&mut self, process: u64, why: &str) {
        let Some(entry) = self.processes.remove(&process) else {
            return;
        };
        tracing::info!(
            process,
            session = entry.session.as_deref(),
            reason = why,
            "a pi-acp process is gone"
        );
        if self.spare == Some(process) {
            self.spare = None;
        }
        if self.welcome.is_none() && self.processes.is_empty() {
            self.greet_failed(why);
        }
        let held = entry.held.into_iter().map(|(call, _, _)| call);
        for call in entry.calls.into_values().chain(held) {
            self.fail(call, why);
        }
        self.asks.retain(|_, (asker, _)| *asker != process);
        let Some(session) = entry.session else {
            return;
        };
        let Some(known) = self.sessions.get_mut(&session) else {
            return;
        };
        known.process = None;
        known.loading = false;
        for update in known.turns.interrupted(why) {
            self.emit(&session, update);
        }
        self.fail_waiting(&session, why);
    }

    fn greet_failed(&mut self, why: &str) {
        for id in std::mem::take(&mut self.greeting) {
            self.send(failure(&id, why));
        }
    }

    /// Stops the processes of sessions that have done nothing for a while. The session stays
    /// known; its next use starts a process again.
    fn stop_idle(&mut self) {
        let idle = self.config.idle;
        let quiet: Vec<u64> = self
            .processes
            .iter()
            .filter(|(id, process)| {
                let busy = match &process.session {
                    Some(session) => self.sessions.get(session).is_none_or(|session| {
                        session.turns.outstanding > 0
                            || session.loading
                            || !session.waiting.is_empty()
                    }),
                    None => false,
                };
                !busy
                    && process.ready
                    && process.calls.is_empty()
                    && process.used.elapsed() >= idle
                    && !self.asks.values().any(|(asker, _)| asker == *id)
            })
            .map(|(id, _)| *id)
            .collect();
        for id in quiet {
            tracing::info!(
                process = id,
                idle_seconds = idle.as_secs(),
                "an idle pi-acp process is stopped; its session starts one again when used"
            );
            if let Some(process) = self.processes.remove(&id)
                && let Some(session) = process
                    .session
                    .as_ref()
                    .and_then(|s| self.sessions.get_mut(s))
            {
                session.process = None;
            }
            if self.spare == Some(id) {
                self.spare = None;
            }
        }
    }

    /// `pi-acp`'s `initialize` result in the v2 shape.
    fn welcome_v2(&self) -> Value {
        let mut welcome = v1::welcome(self.welcome.as_ref().unwrap_or(&Value::Null), "pi-acp");
        // Only what was tried with Pi is said: `pi-acp` names more than this profile passes on.
        let image = welcome["capabilities"]["session"]["prompt"].get("image");
        let prompt = image.map_or_else(|| json!({}), |image| json!({ "image": image }));
        welcome["capabilities"] = json!({"session": {"prompt": prompt}});
        welcome["authMethods"] = json!([]);
        welcome
    }
}
