//! The Pi profile: Pi's adapter (`pi-acp`, ACP v1) presented to the daemon as an ACP v2 adapter.
//!
//! Two things differ from Claude's adapter, and both are hidden here so the daemon has one way
//! of working:
//!
//! **The protocol.** `pi-acp` speaks ACP v1. The translation is the one every v1 adapter gets
//! ([`crate::v1`]), with what is particular to Pi added here:
//!
//! | `pi-acp` | What the daemon sees |
//! |---|---|
//! | startup banner and "Queued message" as assistant text | dropped |
//! | the tool's name as the title of a tool call | the tool call's `name` |
//! | `_meta.piAcp` (queue depth, running flag) | dropped; the turn state comes from the prompts |
//! | no way to choose the model when a session is made | the configured model, selected right after |
//!
//! **Processes.** One `pi-acp` (and its `pi`) serves one session. This module starts one per
//! session, stops those that have been idle for a while, and starts them again with
//! `session/load` when the session is used. The daemon sees one adapter with many sessions that
//! are always there.

pub use crate::v1::Ids;
use crate::{
    AgentSpec, Launcher, Running,
    v1::{
        self, config_options as config_options_v2, failure, notice, random_id, relay, result, text,
    },
};
use archipel_transport::{Link, QUEUE};
use serde_json::{Value, json};
use std::{
    any::Any,
    collections::HashMap,
    io,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

/// The Pi profile. As a [`Launcher`] it starts the translator, which starts `pi-acp` as needed.
#[derive(Clone)]
pub struct Pi {
    /// Starts one `pi-acp` process.
    pub adapter: Arc<dyn Launcher>,
    /// The model to select in every new session. Without it Pi uses its own default.
    pub model: Option<String>,
    /// A session's process is stopped after this long without a turn.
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
        daemon: to_daemon,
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
    daemon: mpsc::Sender<Value>,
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
    held: Vec<(Call, &'static str, Value)>,
    next_id: u64,
    calls: HashMap<u64, Call>,
    session: Option<String>,
    used: Instant,
}

/// Why a request was sent to a process, and what to do with the answer.
enum Call {
    Initialize,
    New {
        id: Value,
        cwd: String,
    },
    /// Selecting the configured model right after `session/new`.
    NewModel {
        id: Value,
        session: String,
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
    /// The answer goes back to the daemon unchanged.
    Relay {
        id: Value,
    },
}

struct Session {
    /// The turns and the message being streamed, as every v1 adapter needs them kept.
    turns: v1::Session,
    process: Option<u64>,
    /// `session/load` is under way.
    loading: bool,
    /// The daemon asked for the history, so the reload's replay is passed on.
    replaying: bool,
    /// Daemon messages held back until the session's process is up again.
    waiting: Vec<Value>,
}

impl Translator {
    fn send(&self, message: Value) {
        let _ = self.daemon.try_send(message);
    }

    fn emit(&self, session: &str, update: Value) {
        self.send(
            json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": session, "update": update,
            }}),
        );
    }

    // ---- processes -------------------------------------------------------------------------

    fn start(&mut self) -> Result<u64, String> {
        let running = self
            .config
            .adapter
            .launch()
            .map_err(|error| format!("could not start pi-acp: {error}"))?;
        self.next += 1;
        let id = self.next;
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
        let hello =
            json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": v1::hello()});
        let _ = tx.try_send(hello);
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
        Ok(id)
    }

    /// Sends a request to a process, once it is ready.
    fn call(&mut self, process: u64, call: Call, method: &'static str, params: Value) {
        let Some(entry) = self.processes.get_mut(&process) else {
            return;
        };
        entry.used = Instant::now();
        if !entry.ready {
            entry.held.push((call, method, params));
            return;
        }
        let id = entry.next_id;
        entry.next_id += 1;
        entry.calls.insert(id, call);
        let _ = entry
            .tx
            .try_send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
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
                    return self.send(result(&id, self.welcome_v2()));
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
                    self.call(process, Call::New { id, cwd }, "session/new", params);
                }
                Err(why) => self.send(failure(&id, &why)),
            },
            (Some("session/list"), Some(id)) => {
                let process = match self.spare.or_else(|| self.processes.keys().next().copied()) {
                    Some(process) => Ok(process),
                    None => self.start().inspect(|process| self.spare = Some(*process)),
                };
                match process {
                    Ok(process) => self.call(process, Call::Relay { id }, "session/list", params),
                    Err(why) => self.send(failure(&id, &why)),
                }
            }
            (Some("session/resume"), Some(id)) => {
                let Some(session) = text(&params, "/sessionId").map(str::to_owned) else {
                    return self.send(failure(&id, "expected a sessionId"));
                };
                if self
                    .sessions
                    .get(&session)
                    .is_some_and(|known| known.process.is_some())
                {
                    return self.send(result(&id, json!({}))); // it is already up
                }
                let cwd = text(&params, "/cwd").unwrap_or_default().to_owned();
                let replay = params.get("replayFrom").is_some();
                self.load(&session, cwd, Some(id), replay);
            }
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
                if let Some((process, their_id)) = asked
                    && let Some(entry) = self.processes.get(&process)
                {
                    let _ = entry.tx.try_send(relay(&their_id, &message));
                }
            }
            (None, None) => {}
        }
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
        entry.waiting.push(message);
        if entry.process.is_none() {
            let cwd = entry.turns.cwd.clone();
            self.load(session, cwd, None, false);
        }
    }

    /// Starts a process for a session and reloads the session in it.
    fn load(&mut self, session: &str, cwd: String, id: Option<Value>, replay: bool) {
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
            process: None,
            loading: false,
            replaying: false,
            waiting: Vec::new(),
        });
        entry.process = Some(process);
        entry.loading = true;
        entry.replaying = replay;
        entry.turns.break_stream();
        if let Some(started) = self.processes.get_mut(&process) {
            started.session = Some(session.to_owned());
        }
        let params = json!({"sessionId": session, "cwd": cwd, "mcpServers": []});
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
            (Some(method), Some(id)) => {
                // Not a method this profile knows: pass it on and let `pi-acp` decide.
                let Some(started) = self.processes.get_mut(&process) else {
                    return;
                };
                let call_id = started.next_id;
                started.next_id += 1;
                started.calls.insert(call_id, Call::Relay { id });
                let _ = started.tx.try_send(
                    json!({"jsonrpc": "2.0", "id": call_id, "method": method, "params": params}),
                );
            }
            (Some(_), None) => {
                // A notification, such as `session/cancel`: the same in v1.
                if let Some(started) = self.processes.get(&process) {
                    let _ = started.tx.try_send(message.clone());
                }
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
                    self.answered(process, call, &message);
                }
            }
            (Some("session/update"), None) => {
                let (Some(session), Some(update)) =
                    (text(&params, "/sessionId"), params.get("update"))
                else {
                    return;
                };
                let Some(known) = self.sessions.get_mut(session) else {
                    return; // before `session/new` is answered: the startup banner and the like
                };
                if known.loading && !known.replaying {
                    return; // the replay of a reload nobody asked to see
                }
                for update in translate(known, update, &self.config.ids) {
                    self.emit(session, update);
                }
            }
            (Some(method), Some(id)) => {
                self.next += 1;
                let ask = format!("pi-ask-{}", self.next);
                self.asks.insert(ask.clone(), (process, id.clone()));
                let params = match method {
                    "session/request_permission" => v1::permission(params),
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
                for id in std::mem::take(&mut self.greeting) {
                    self.send(result(&id, self.welcome_v2()));
                }
                let held = match self.processes.get_mut(&process) {
                    Some(entry) => {
                        entry.ready = true;
                        std::mem::take(&mut entry.held)
                    }
                    None => Vec::new(),
                };
                for (call, method, params) in held {
                    self.call(process, call, method, params);
                }
            }
            Call::New { id, cwd } => {
                let Some(session) = answer.and_then(|answer| text(answer, "/sessionId")) else {
                    self.send(relay(&id, response));
                    self.processes.remove(&process);
                    return;
                };
                let session = session.to_owned();
                if let Some(entry) = self.processes.get_mut(&process) {
                    entry.session = Some(session.clone());
                }
                self.sessions.insert(
                    session.clone(),
                    Session {
                        turns: v1::Session::new(cwd),
                        process: Some(process),
                        loading: false,
                        replaying: false,
                        waiting: Vec::new(),
                    },
                );
                match self.config.model.clone() {
                    Some(model) => {
                        let params =
                            json!({"sessionId": session, "configId": "model", "value": model});
                        let call = Call::NewModel { id, session };
                        self.call(process, call, "session/set_config_option", params);
                    }
                    None => {
                        let options =
                            config_options_v2(answer.and_then(|a| a.get("configOptions")));
                        self.send(result(
                            &id,
                            json!({"sessionId": session, "configOptions": options}),
                        ));
                    }
                }
            }
            Call::NewModel { id, session } => {
                let options = config_options_v2(answer.and_then(|a| a.get("configOptions")));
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
            Call::Relay { id } => self.send(relay(&id, response)),
            Call::Load { session, id } => {
                let Some(entry) = self.sessions.get_mut(&session) else {
                    return;
                };
                entry.loading = false;
                let replayed = std::mem::take(&mut entry.replaying);
                entry.turns.break_stream();
                let Some(answer) = answer else {
                    entry.process = None;
                    self.processes.remove(&process);
                    if let Some(id) = &id {
                        self.send(relay(id, response));
                    }
                    return self.fail_waiting(&session, "the session could not be reloaded");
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
                for message in waiting {
                    self.act(&session, &message);
                }
            }
        }
    }

    /// A process ended, or is given up on. Whatever waited on it fails.
    fn process_gone(&mut self, process: u64, why: &str) {
        let Some(entry) = self.processes.remove(&process) else {
            return;
        };
        if self.spare == Some(process) {
            self.spare = None;
        }
        if self.welcome.is_none() && self.processes.is_empty() {
            self.greet_failed(why);
        }
        for (_, call) in entry
            .calls
            .into_iter()
            .chain(entry.held.into_iter().map(|(call, _, _)| (0, call)))
        {
            match call {
                Call::New { id, .. }
                | Call::NewModel { id, .. }
                | Call::Config { id }
                | Call::Relay { id } => {
                    self.send(failure(&id, why));
                }
                Call::Load { id: Some(id), .. } => self.send(failure(&id, why)),
                Call::Load { id: None, .. } | Call::Prompt { .. } | Call::Initialize => {}
            }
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

/// Turns one v1 update into the v2 updates that say the same, without what is Pi's own noise.
fn translate(session: &mut Session, update: &Value, ids: &Ids) -> Vec<Value> {
    let kind = text(update, "/sessionUpdate").unwrap_or_default();
    match kind {
        "agent_message_chunk" | "agent_thought_chunk" => {
            let piece = text(update, "/content/text").unwrap_or_default();
            // Outside a turn Pi only prints its startup banner. Inside one, "Queued message"
            // is its own announcement, not something the model said.
            let outside_a_turn = session.turns.outstanding == 0 && !session.loading;
            if outside_a_turn || is_queue_notice(piece) {
                // What follows a notice is a new message, not more of the one before it.
                session.turns.break_stream();
                return Vec::new();
            }
            session.turns.translate(update, ids)
        }
        "tool_call" => {
            session.turns.break_stream();
            // Pi puts the tool's name in the title, except for commands, where the title is
            // the command.
            let name = match text(update, "/kind") {
                Some("execute") => Some("bash".to_owned()),
                _ => text(update, "/title").map(str::to_owned),
            };
            v1::tool_call(&session.turns.cwd, update, name)
        }
        "session_info_update" => {
            // `_meta.piAcp` carries the queue depth and a running flag. The turn state is
            // reported from the prompts themselves, so only a title is worth passing on.
            let mut info = update.clone();
            if let Some(object) = info.as_object_mut() {
                object.remove("_meta");
            }
            if info.get("title").is_some() {
                vec![info]
            } else {
                Vec::new()
            }
        }
        // Pi's "thinking level" mode stays reachable as a config option.
        _ => session.turns.translate(update, ids),
    }
}

/// Pi announces its prompt queue as assistant text: "Queued message (position 1)." and
/// "Starting queued message. (0 remaining)".
fn is_queue_notice(text: &str) -> bool {
    text.starts_with("Queued message (position") || text.starts_with("Starting queued message")
}
