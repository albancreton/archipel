//! ACP v1 adapters, presented to the daemon as ACP v2 adapters.
//!
//! The daemon speaks v2 only. [`Acp`] is a [`Launcher`] for an adapter whose version is not
//! known: it passes the daemon's `initialize` on and reads the answer. An adapter that answers
//! with version 2 is then left alone, and every message passes unchanged. One that answers
//! with version 1 is translated:
//!
//! | The adapter (v1) | What the daemon sees (v2) |
//! |---|---|
//! | `session/prompt` answers when the turn ends | answers at once with a `messageId`; `state_update` `running`, then `idle` with the stop reason |
//! | no echo of the user's message | `user_message` for each prompt |
//! | message and thought chunks without ids | a `messageId` per run of chunks |
//! | `tool_call`, `tool_call_update` | `tool_call_update` |
//! | command output under `_meta.terminal_*` | `terminal_update`, `terminal_output_chunk` |
//! | diff as old and new text | diff as a patch |
//! | config options keyed by `id` | keyed by `configId` |
//! | `current_mode_update` | dropped; v2 has no modes |
//! | `session/load`, which always replays | `session/resume`, replaying only when asked |
//! | a permission request with `toolCall` | the same with the tool call under `subject` |
//!
//! The parts of the translation are public, so that a profile for one harness (see
//! [`crate::pi`]) can add what is particular to it and reuse the rest.

use crate::{Elsewhere, Launcher, Running};
use archipel_transport::Link;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde_json::{Map, Value, json};
use std::{collections::HashMap, io, sync::Arc};

/// Makes ids for messages. The default is random; tests use a counter.
pub type Ids = Arc<dyn Fn() -> String + Send + Sync>;

/// A random message id.
#[must_use]
pub fn random_id() -> String {
    let mut bytes = [0u8; 12];
    let _ = getrandom::fill(&mut bytes);
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn text<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value.pointer(pointer).and_then(Value::as_str)
}

pub(crate) fn result(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

pub(crate) fn failure(id: &Value, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603, "message": message}})
}

/// A response with the same outcome under another id.
pub(crate) fn relay(id: &Value, response: &Value) -> Value {
    match response.get("error") {
        Some(error) => json!({"jsonrpc": "2.0", "id": id, "error": error}),
        None => result(id, response.get("result").cloned().unwrap_or(Value::Null)),
    }
}

pub(crate) fn update(session: &str, update: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": "session/update", "params": {
        "sessionId": session, "update": update,
    }})
}

/// The `initialize` params for a v1 adapter. The daemon reads no file and runs no command for
/// an adapter, so it offers neither.
#[must_use]
pub fn hello() -> Value {
    json!({
        "protocolVersion": 1,
        "clientInfo": {"name": "archipel", "version": env!("CARGO_PKG_VERSION")},
        "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false},
    })
}

/// A v1 `initialize` result in the v2 shape. `name` is used when the adapter does not say
/// what it is.
#[must_use]
pub fn welcome(v1: &Value, name: &str) -> Value {
    let mut prompt = Map::new();
    if v1.pointer("/agentCapabilities/promptCapabilities/image") == Some(&json!(true)) {
        prompt.insert("image".to_owned(), json!({}));
    }
    json!({
        "protocolVersion": 2,
        "info": v1.get("agentInfo").cloned().unwrap_or_else(|| json!({"name": name, "version": "0"})),
        "capabilities": {"session": {"prompt": prompt}},
        "authMethods": [],
    })
}

/// A `notice` update made from a failed response.
#[must_use]
pub fn notice(severity: &str, title: &str, response: &Value) -> Value {
    json!({
        "sessionUpdate": "notice",
        "severity": severity,
        "title": title,
        "description": text(response, "/error/message"),
    })
}

/// v1 config options name their key `id`; v2 names it `configId`.
#[must_use]
pub fn config_options(options: Option<&Value>) -> Value {
    let Some(options) = options.and_then(Value::as_array) else {
        return json!([]);
    };
    options
        .iter()
        .map(|option| {
            let mut option = option.clone();
            if let Some(object) = option.as_object_mut()
                && let Some(id) = object.remove("id")
            {
                object.insert("configId".to_owned(), id);
            }
            option
        })
        .collect()
}

/// A v1 permission request in the v2 shape: the tool call moves under `subject`.
#[must_use]
pub fn permission(mut params: Value) -> Value {
    if let Some(object) = params.as_object_mut()
        && let Some(tool_call) = object.remove("toolCall")
    {
        object.insert(
            "title".to_owned(),
            tool_call.get("title").cloned().unwrap_or(Value::Null),
        );
        object.insert(
            "subject".to_owned(),
            json!({"type": "tool_call", "toolCall": tool_call}),
        );
    }
    params
}

/// A v1 `tool_call` or `tool_call_update` as v2 updates. `name` is the tool's name, when the
/// caller knows it: v1 has no field for it.
#[must_use]
pub fn tool_call(cwd: &str, update: &Value, name: Option<String>) -> Vec<Value> {
    let mut updates = Vec::new();
    let mut call = update.clone();
    call["sessionUpdate"] = "tool_call_update".into();
    let title = text(update, "/title").map(str::to_owned);
    let Some(object) = call.as_object_mut() else {
        return updates;
    };
    // Command output travels under `_meta`. In v2 it is a terminal of its own.
    if let Some(Value::Object(mut meta)) = object.remove("_meta") {
        if let Some(info) = meta.remove("terminal_info") {
            updates.push(json!({
                "sessionUpdate": "terminal_update",
                "terminalId": info["terminal_id"],
                "command": title,
                "cwd": info["cwd"],
            }));
        }
        if let Some(output) = meta.remove("terminal_output") {
            updates.push(json!({
                "sessionUpdate": "terminal_output_chunk",
                "terminalId": output["terminal_id"],
                "data": BASE64.encode(output["data"].as_str().unwrap_or_default()),
            }));
        }
        if let Some(exit) = meta.remove("terminal_exit") {
            updates.push(json!({
                "sessionUpdate": "terminal_update",
                "terminalId": exit["terminal_id"],
                "exitStatus": {"exitCode": exit["exit_code"], "signal": exit["signal"]},
            }));
        }
        if !meta.is_empty() {
            object.insert("_meta".to_owned(), Value::Object(meta));
        }
    }
    if let Some(name) = name {
        object.insert("name".to_owned(), name.into());
    }
    if let Some(Value::Array(content)) = object.get_mut("content") {
        for block in content.iter_mut() {
            if block["type"] == "diff" && block.get("changes").is_none() {
                *block = diff(block, cwd);
            }
        }
    }
    // The terminal exists before the tool call that points at it.
    updates.insert(
        updates
            .iter()
            .position(|update| {
                update["sessionUpdate"] != "terminal_update" || update.get("command").is_none()
            })
            .unwrap_or(updates.len()),
        call,
    );
    updates
}

/// A v1 diff (old and new text) as a v2 diff (which files changed, and a patch).
#[must_use]
pub fn diff(block: &Value, cwd: &str) -> Value {
    let path = text(block, "/path").unwrap_or_default();
    let path = if path.starts_with('/') || cwd.is_empty() {
        path.to_owned()
    } else {
        format!("{}/{path}", cwd.trim_end_matches('/'))
    };
    let old = block.get("oldText").and_then(Value::as_str);
    let new = text(block, "/newText").unwrap_or_default();
    let patch = similar::TextDiff::from_lines(old.unwrap_or_default(), new)
        .unified_diff()
        .header(&path, &path)
        .to_string();
    json!({
        "type": "diff",
        "changes": [{
            "operation": if old.is_some() { "modify" } else { "add" },
            "path": path,
            "fileType": "text",
        }],
        "patch": {"format": "git_patch", "text": format!("diff --git {path} {path}\n{patch}")},
    })
}

/// What the translation remembers about one session: its turns and the message being streamed.
#[derive(Debug, Default)]
pub struct Session {
    /// The session's directory. Paths in diffs are relative to it.
    pub cwd: String,
    /// Prompts sent whose turn has not ended.
    pub outstanding: usize,
    /// The run of chunks being streamed: its kind and the `messageId` given to it.
    stream: Option<(String, String)>,
}

impl Session {
    #[must_use]
    pub fn new(cwd: String) -> Self {
        Self {
            cwd,
            ..Self::default()
        }
    }

    /// What comes next is a new message, not more of the one being streamed.
    pub fn break_stream(&mut self) {
        self.stream = None;
    }

    /// Takes a prompt. Returns the v2 answer to it, which v1 only gives when the turn ends,
    /// and the updates that say what v1 leaves unsaid: the user's message, and that the
    /// session runs.
    pub fn prompted(&mut self, prompt: &Value, ids: &Ids) -> (Value, Vec<Value>) {
        let message_id = ids();
        let first = self.outstanding == 0;
        self.outstanding += 1;
        self.stream = None;
        let mut updates = vec![
            json!({"sessionUpdate": "user_message", "messageId": message_id, "content": prompt}),
        ];
        if first {
            updates.push(
                json!({"sessionUpdate": "state_update", "state": "running", "background": []}),
            );
        }
        (json!({"messageId": message_id}), updates)
    }

    /// The adapter answered a prompt, which in v1 means its turn is over. With several
    /// prompts queued, the session is idle once the last one has ended.
    pub fn turn_ended(&mut self, response: &Value) -> Vec<Value> {
        let answer = response.get("result");
        self.outstanding = self.outstanding.saturating_sub(1);
        let mut updates = Vec::new();
        if answer.is_none() {
            updates.push(notice("error", "The prompt failed", response));
        }
        if self.outstanding == 0 {
            self.stream = None;
            let mut state =
                json!({"sessionUpdate": "state_update", "state": "idle", "background": []});
            if let Some(reason) = answer.and_then(|answer| answer.get("stopReason")) {
                state["stopReason"] = reason.clone();
            }
            updates.push(state);
        }
        updates
    }

    /// The adapter went away. Says so if a turn was running.
    pub fn interrupted(&mut self, why: &str) -> Vec<Value> {
        self.stream = None;
        if std::mem::take(&mut self.outstanding) == 0 {
            return Vec::new();
        }
        vec![
            json!({"sessionUpdate": "notice", "severity": "error", "title": "The turn was interrupted", "description": why}),
            json!({"sessionUpdate": "state_update", "state": "idle", "stopReason": "cancelled", "background": []}),
        ]
    }

    /// Turns one v1 update into the v2 updates that say the same.
    pub fn translate(&mut self, update: &Value, ids: &Ids) -> Vec<Value> {
        let kind = text(update, "/sessionUpdate").unwrap_or_default();
        match kind {
            "agent_message_chunk" | "agent_thought_chunk" | "user_message_chunk" => {
                let message_id = match &self.stream {
                    Some((current, id)) if current == kind => id.clone(),
                    _ => {
                        let id = ids();
                        self.stream = Some((kind.to_owned(), id.clone()));
                        id
                    }
                };
                let mut chunk = update.clone();
                chunk["messageId"] = message_id.into();
                vec![chunk]
            }
            "tool_call" | "tool_call_update" => {
                self.stream = None;
                tool_call(&self.cwd, update, None)
            }
            "config_option_update" => {
                let mut changed = update.clone();
                changed["configOptions"] = config_options(update.get("configOptions"));
                vec![changed]
            }
            // v2 has no modes.
            "current_mode_update" => Vec::new(),
            _ => vec![update.clone()],
        }
    }
}

/// An adapter that speaks ACP v1 or v2. Which one is found out when it answers `initialize`.
#[derive(Clone)]
pub struct Acp {
    /// Starts the adapter.
    pub adapter: Arc<dyn Launcher>,
    /// `Some(1)` for an adapter known to speak v1: it is then greeted in v1 from the start.
    /// `None` asks the adapter.
    pub protocol: Option<u8>,
    pub ids: Ids,
}

impl Acp {
    #[must_use]
    pub fn new(adapter: Arc<dyn Launcher>) -> Self {
        Self {
            adapter,
            protocol: None,
            ids: Arc::new(random_id),
        }
    }
}

impl Launcher for Acp {
    fn launch(&self) -> io::Result<Running> {
        // Started here, not in the task, so that a missing program is reported as that.
        let running = self.adapter.launch()?;
        let (ours, theirs) = Link::pair();
        tokio::spawn(run(
            theirs,
            running.link,
            self.protocol == Some(1),
            self.ids.clone(),
        ));
        Ok(Running {
            link: ours,
            guard: running.guard,
        })
    }

    fn elsewhere(&self, session_id: &str) -> Option<Elsewhere> {
        self.adapter.elsewhere(session_id)
    }
}

/// Greets the adapter, then either passes every message on (v2) or translates (v1). Ends, and
/// with it the daemon's link, when either side goes away.
async fn run(mut daemon: Link, mut adapter: Link, known_v1: bool, ids: Ids) {
    // The daemon's first message is `initialize`.
    let Some(first) = daemon.rx.recv().await else {
        return;
    };
    let Some(id) = first.get("id").cloned() else {
        return;
    };
    let mut greeted_in_v1 = known_v1;
    let greeting = if known_v1 {
        json!({"jsonrpc": "2.0", "id": id, "method": "initialize", "params": hello()})
    } else {
        first
    };
    if adapter.tx.send(greeting).await.is_err() {
        return;
    }
    // Whatever either side says before the adapter has answered waits for the answer.
    let (mut early_daemon, mut early_adapter) = (Vec::new(), Vec::new());
    let welcome = loop {
        tokio::select! {
            message = adapter.rx.recv() => {
                let Some(message) = message else { return };
                if message.get("method").is_some() || message.get("id") != Some(&id) {
                    early_adapter.push(message);
                } else if message.get("error").is_some() && !greeted_in_v1 {
                    // It would not be greeted in v2. An adapter that only knows v1 may
                    // refuse the version or the shape of the request, so ask once more.
                    greeted_in_v1 = true;
                    let again = json!({"jsonrpc": "2.0", "id": id, "method": "initialize", "params": hello()});
                    if adapter.tx.send(again).await.is_err() {
                        return;
                    }
                } else {
                    break message;
                }
            }
            message = daemon.rx.recv() => {
                let Some(message) = message else { return };
                early_daemon.push(message);
            }
        }
    };
    let version = welcome
        .pointer("/result/protocolVersion")
        .and_then(Value::as_u64);
    if welcome.get("error").is_some() || version.is_some_and(|version| version >= 2) {
        // A v2 adapter, or one that cannot be greeted at all, which the daemon is told.
        if daemon.tx.send(welcome).await.is_err() {
            return;
        }
        for message in early_adapter {
            if daemon.tx.send(message).await.is_err() {
                return;
            }
        }
        for message in early_daemon {
            if adapter.tx.send(message).await.is_err() {
                return;
            }
        }
        return pass(daemon, adapter).await;
    }
    let mut translator = Translator {
        daemon: daemon.tx,
        adapter: adapter.tx,
        welcome: welcome.get("result").cloned().unwrap_or(Value::Null),
        ids,
        sessions: HashMap::new(),
        calls: HashMap::new(),
        asks: HashMap::new(),
        next: 0,
    };
    translator.send(result(&id, translator.welcome()));
    for message in early_adapter {
        translator.adapter_message(message);
    }
    for message in early_daemon {
        translator.daemon_message(message);
    }
    loop {
        tokio::select! {
            message = daemon.rx.recv() => match message {
                Some(message) => translator.daemon_message(message),
                None => return,
            },
            message = adapter.rx.recv() => match message {
                Some(message) => translator.adapter_message(message),
                // Dropping the daemon's link tells it that the adapter is gone; it ends the
                // running turns itself.
                None => return,
            },
        }
    }
}

async fn pass(mut daemon: Link, mut adapter: Link) {
    loop {
        let sent = tokio::select! {
            message = daemon.rx.recv() => match message {
                Some(message) => adapter.tx.send(message).await.is_ok(),
                None => false,
            },
            message = adapter.rx.recv() => match message {
                Some(message) => daemon.tx.send(message).await.is_ok(),
                None => false,
            },
        };
        if !sent {
            return;
        }
    }
}

/// Why a request was sent to the adapter, and what to do with the answer.
enum Call {
    New {
        id: Value,
        cwd: String,
    },
    Prompt {
        session: String,
    },
    Config {
        id: Value,
    },
    /// `session/resume`, or `session/load` standing in for it. `replayed` says whether the
    /// daemon asked for the history; a `session/load` sends it either way.
    Load {
        id: Value,
        session: String,
        replayed: bool,
    },
    /// The answer goes back to the daemon unchanged.
    Relay {
        id: Value,
    },
}

/// One v1 adapter with all its sessions.
struct Translator {
    daemon: tokio::sync::mpsc::Sender<Value>,
    adapter: tokio::sync::mpsc::Sender<Value>,
    /// The adapter's `initialize` result.
    welcome: Value,
    ids: Ids,
    sessions: HashMap<String, Session>,
    calls: HashMap<u64, Call>,
    /// Requests passed from the adapter to the daemon: our id, and the adapter's.
    asks: HashMap<String, Value>,
    next: u64,
}

impl Translator {
    fn send(&self, message: Value) {
        let _ = self.daemon.try_send(message);
    }

    fn emit(&self, session: &str, updates: Vec<Value>) {
        for one in updates {
            self.send(update(session, one));
        }
    }

    fn welcome(&self) -> Value {
        welcome(&self.welcome, "acp-v1")
    }

    fn call(&mut self, call: Call, method: &str, params: Value) {
        self.next += 1;
        self.calls.insert(self.next, call);
        let _ = self.adapter.try_send(
            json!({"jsonrpc": "2.0", "id": self.next, "method": method, "params": params}),
        );
    }

    fn can(&self, pointer: &str) -> bool {
        self.welcome
            .pointer(pointer)
            .is_some_and(|value| !matches!(value, Value::Null | Value::Bool(false)))
    }

    /// The session whose `session/load` replay is not to be passed on, if `session` is one.
    fn hidden_replay(&self, session: &str) -> bool {
        self.calls.values().any(|call| {
            matches!(call, Call::Load { session: loading, replayed: false, .. } if loading == session)
        })
    }

    fn daemon_message(&mut self, message: Value) {
        let method = text(&message, "/method").map(str::to_owned);
        let id = message.get("id").cloned();
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        let session = text(&params, "/sessionId").map(str::to_owned);
        match (method.as_deref(), id) {
            (Some("initialize"), Some(id)) => self.send(result(&id, self.welcome())),
            (Some("session/new"), Some(id)) => {
                let cwd = text(&params, "/cwd").unwrap_or_default().to_owned();
                let mut params = params;
                if params.get("mcpServers").is_none() {
                    params["mcpServers"] = json!([]);
                }
                self.call(Call::New { id, cwd }, "session/new", params);
            }
            (Some("session/resume"), Some(id)) => {
                let Some(session) = session else {
                    return self.send(failure(&id, "expected a sessionId"));
                };
                let replayed = params.get("replayFrom").is_some();
                let cwd = text(&params, "/cwd").unwrap_or_default().to_owned();
                let known = self.sessions.contains_key(&session);
                self.sessions
                    .entry(session.clone())
                    .or_insert_with(|| Session::new(cwd.clone()));
                let mut asked = json!({"sessionId": session, "cwd": cwd, "mcpServers": []});
                if let Some(servers) = params.get("mcpServers") {
                    asked["mcpServers"] = servers.clone();
                }
                if !replayed && known {
                    self.send(result(&id, json!({}))); // it is already up
                } else if !replayed && self.can("/agentCapabilities/sessionCapabilities/resume") {
                    let call = Call::Load {
                        id,
                        session,
                        replayed,
                    };
                    self.call(call, "session/resume", asked);
                } else if self.can("/agentCapabilities/loadSession") {
                    let call = Call::Load {
                        id,
                        session,
                        replayed,
                    };
                    self.call(call, "session/load", asked);
                } else {
                    self.send(failure(&id, "the adapter cannot reopen a session"));
                }
            }
            (Some("session/prompt"), Some(id)) => {
                let Some(session) = session else {
                    return self.send(failure(&id, "expected a sessionId"));
                };
                let entry = self.sessions.entry(session.clone()).or_default();
                let (answer, updates) = entry.prompted(&params["prompt"], &self.ids);
                self.send(result(&id, answer));
                self.emit(&session, updates);
                let params = json!({"sessionId": session, "prompt": params["prompt"]});
                self.call(Call::Prompt { session }, "session/prompt", params);
            }
            (Some("session/set_config_option"), Some(id)) => {
                self.call(Call::Config { id }, "session/set_config_option", params);
            }
            // Not a method the translation knows: pass it on and let the adapter decide.
            (Some(method), Some(id)) => self.call(Call::Relay { id }, method, params),
            // A notification, such as `session/cancel`: the same in v1.
            (Some(_), None) => {
                let _ = self.adapter.try_send(message);
            }
            // The daemon answers a request that the adapter made.
            (None, Some(id)) => {
                if let Some(theirs) = id.as_str().and_then(|id| self.asks.remove(id)) {
                    let _ = self.adapter.try_send(relay(&theirs, &message));
                }
            }
            (None, None) => {}
        }
    }

    fn adapter_message(&mut self, message: Value) {
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        match (text(&message, "/method"), message.get("id")) {
            (None, Some(id)) => {
                if let Some(call) = id.as_u64().and_then(|id| self.calls.remove(&id)) {
                    self.answered(call, &message);
                }
            }
            (Some("session/update"), None) => {
                let (Some(session), Some(update)) =
                    (text(&params, "/sessionId"), params.get("update"))
                else {
                    return;
                };
                if self.hidden_replay(session) {
                    return; // the replay of a reload nobody asked to see
                }
                let entry = self.sessions.entry(session.to_owned()).or_default();
                let updates = entry.translate(update, &self.ids);
                self.emit(session, updates);
            }
            (Some(method), Some(id)) => {
                self.next += 1;
                let ask = format!("v1-ask-{}", self.next);
                self.asks.insert(ask.clone(), id.clone());
                let params = match method {
                    "session/request_permission" => permission(params),
                    _ => params,
                };
                self.send(json!({"jsonrpc": "2.0", "id": ask, "method": method, "params": params}));
            }
            // A notification that is not about a session's content passes as it is.
            (Some(_), None) => self.send(message),
            (None, None) => {}
        }
    }

    fn answered(&mut self, call: Call, response: &Value) {
        let answer = response.get("result");
        match call {
            Call::New { id, cwd } => {
                let Some(session) = answer.and_then(|answer| text(answer, "/sessionId")) else {
                    return self.send(relay(&id, response));
                };
                // The adapter may have spoken about the session before answering.
                self.sessions.entry(session.to_owned()).or_default().cwd = cwd;
                let options = config_options(answer.and_then(|a| a.get("configOptions")));
                self.send(result(
                    &id,
                    json!({"sessionId": session, "configOptions": options}),
                ));
            }
            Call::Prompt { session } => {
                let updates = match self.sessions.get_mut(&session) {
                    Some(entry) => entry.turn_ended(response),
                    None => return,
                };
                self.emit(&session, updates);
            }
            Call::Config { id } => match answer {
                Some(answer) => {
                    let options = config_options(answer.get("configOptions"));
                    self.send(result(&id, json!({ "configOptions": options })));
                }
                None => self.send(relay(&id, response)),
            },
            Call::Load {
                id,
                session,
                replayed,
            } => {
                if let Some(entry) = self.sessions.get_mut(&session) {
                    entry.break_stream();
                }
                let Some(answer) = answer else {
                    return self.send(relay(&id, response));
                };
                // What ACP asks of a resume: the replay if any, the current state, the answer.
                let mut updates = Vec::new();
                if replayed {
                    updates.push(json!({"sessionUpdate": "replay_complete"}));
                }
                updates.push(
                    json!({"sessionUpdate": "state_update", "state": "idle", "background": []}),
                );
                self.emit(&session, updates);
                let options = config_options(answer.get("configOptions"));
                self.send(result(&id, json!({ "configOptions": options })));
            }
            Call::Relay { id } => self.send(relay(&id, response)),
        }
    }
}
