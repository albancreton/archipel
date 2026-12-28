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
//! | modes (`session/set_mode`, `current_mode_update`) | a `mode` config option, unless the adapter has one |
//! | a request refused with "authentication required" | the same, and `auth/status_update` |
//! | `session/load`, which always replays | `session/resume`, replaying only when asked |
//! | a permission request with `toolCall` | the same with the tool call under `subject`, translated like a `tool_call` |
//! | settings are set one at a time, in a session | also taken with `session/new` and `session/resume`, and set once the session is up |
//! | no way to ask for the settings without a session | `session/options` answers with those the last new session started with, once there was one |
//! | `session/fork` answers in the v1 shape | answers like `session/new` |
//! | a turn that waits for an approval or a question says nothing of it | `state_update` `requires_action` while one is open, then `running` |
//! | reads the client's capabilities in `clientCapabilities`, also from a v2 greeting it answers in v1 | the daemon's `elicitation` and `_meta` are offered there too, so a question can be a form (`elicitation/create`, passed on as it is) |
//!
//! The parts of the translation are public, so that a profile for one harness (see
//! [`crate::pi`]) can add what is particular to it and reuse the rest.
//!
//! Nothing the adapter says is dropped for want of room: the translation waits for the
//! daemon (`Outbox`). It cannot wait for an adapter that stops reading, so it gives that
//! adapter up, and the daemon sees its link close.

use crate::{Elsewhere, Launcher, Running};
use archipel_transport::Link;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde_json::{Map, Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
};
use tokio::sync::mpsc;

/// Makes ids for messages. The default is random; tests use a counter.
pub type Ids = Arc<dyn Fn() -> String + Send + Sync>;

/// A random message id.
#[must_use]
pub fn random_id() -> String {
    let mut bytes = [0u8; 12];
    if getrandom::fill(&mut bytes).is_err() {
        bytes = unlike_the_last();
    }
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Stands in for random bytes when the system gives none: the time and a count, so that two
/// ids still differ.
fn unlike_the_last() -> [u8; 12] {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos() as u64);
    let mut bytes = [0u8; 12];
    bytes[..8].copy_from_slice(&now.to_be_bytes());
    bytes[8..].copy_from_slice(&COUNT.fetch_add(1, Ordering::Relaxed).to_be_bytes());
    bytes
}

/// What a translator has to tell the daemon, in order, until the daemon's queue has room.
///
/// Nothing said to the daemon may be lost: an update, an answer or the end of a replay that
/// goes missing leaves a session stuck with no error anywhere. So a translator writes here,
/// and its loop hands everything over before it reads on. The daemon never waits on an
/// adapter, so waiting for it cannot lock the two together.
#[derive(Default)]
pub(crate) struct Outbox(VecDeque<Value>);

impl Outbox {
    pub(crate) fn push(&mut self, message: Value) {
        self.0.push_back(message);
    }

    /// Hands everything over, waiting for room. False when the daemon is gone.
    pub(crate) async fn flush(&mut self, daemon: &mpsc::Sender<Value>) -> bool {
        while let Some(message) = self.0.pop_front() {
            if daemon.send(message).await.is_err() {
                return false;
            }
        }
        true
    }
}

/// Puts a message in an adapter's queue. False when the queue is full or the adapter gone.
///
/// A translator cannot wait here as it does for the daemon: an adapter that does not read
/// may itself be waiting for the translator to read. The caller gives the adapter up
/// instead, which the daemon sees and reports as the agent having stopped.
#[must_use]
pub(crate) fn offer(adapter: &mpsc::Sender<Value>, message: Value) -> bool {
    adapter.try_send(message).is_ok()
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
    hello_offering(&Value::Null)
}

/// [`hello`], offering what the daemon's v2 `initialize` params offer where v1 has a place for
/// it: forms and links to ask the user with (`elicitation`, unstable in v1), and `_meta`.
#[must_use]
pub fn hello_offering(v2: &Value) -> Value {
    json!({
        "protocolVersion": 1,
        "clientInfo": {"name": "archipel", "version": env!("CARGO_PKG_VERSION")},
        "clientCapabilities": client_capabilities(v2),
    })
}

/// The daemon's v2 capabilities as v1's `clientCapabilities`.
fn client_capabilities(v2: &Value) -> Value {
    let mut offered =
        json!({"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false});
    for key in ["elicitation", "session", "_meta"] {
        if let Some(value) = v2.pointer(&format!("/capabilities/{key}")) {
            offered[key] = value.clone();
        }
    }
    offered
}

/// The daemon's v2 `initialize` as it is sent to an adapter whose version is not known: as the
/// daemon said it, and with the same capabilities where a v1 adapter reads them. An adapter
/// may answer a v2 greeting in v1, and it then reads the greeting as v1: without this, it
/// would not know that the daemon can ask the user with forms. v2 adapters ignore the key.
fn either_way(mut greeting: Value) -> Value {
    if let Some(params) = greeting
        .get_mut("params")
        .filter(|params| params.is_object())
    {
        params["clientCapabilities"] = client_capabilities(params);
    }
    greeting
}

/// A v1 `initialize` result in the v2 shape. `name` is used when the adapter does not say
/// what it is.
///
/// Listing and reopening sessions are not capabilities in v2: every adapter is asked. The
/// translation answers for an adapter that cannot (see [`Acp`]).
#[must_use]
pub fn welcome(v1: &Value, name: &str) -> Value {
    let has = |pointer: &str| {
        v1.pointer(pointer)
            .is_some_and(|value| !matches!(value, Value::Null | Value::Bool(false)))
    };
    let mut prompt = Map::new();
    for kind in ["image", "audio", "embeddedContext"] {
        if has(&format!("/agentCapabilities/promptCapabilities/{kind}")) {
            prompt.insert(kind.to_owned(), json!({}));
        }
    }
    let mut session = Map::new();
    session.insert("prompt".to_owned(), prompt.into());
    // Every v1 adapter takes MCP servers that are programs.
    let mut mcp = Map::from_iter([("stdio".to_owned(), json!({}))]);
    if has("/agentCapabilities/mcpCapabilities/http") {
        mcp.insert("http".to_owned(), json!({}));
    }
    session.insert("mcp".to_owned(), mcp.into());
    for kind in ["delete", "fork", "additionalDirectories"] {
        if has(&format!("/agentCapabilities/sessionCapabilities/{kind}")) {
            session.insert(kind.to_owned(), json!({}));
        }
    }
    // Settings sent with a session's setup are set by the translation (see [`Acp`]).
    session.insert("options".to_owned(), json!({}));
    let methods: Vec<Value> = v1["authMethods"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|method| {
            // v1 names the key `id` and leaves the type out when the adapter signs in itself.
            let mut method = method.clone();
            if let Some(object) = method.as_object_mut() {
                if let Some(id) = object.remove("id") {
                    object.insert("methodId".to_owned(), id);
                }
                object.entry("type").or_insert_with(|| "agent".into());
            }
            method
        })
        .collect();
    json!({
        "protocolVersion": 2,
        "info": v1.get("agentInfo").cloned().unwrap_or_else(|| json!({"name": name, "version": "0"})),
        // `auth.status`: the translation says when the adapter asks for a sign-in.
        "capabilities": {"session": session, "auth": {"status": {}}},
        "authMethods": methods,
    })
}

/// Whether a response is the adapter saying that the user must sign in first.
#[must_use]
pub fn needs_login(response: &Value) -> bool {
    response.pointer("/error/code") == Some(&json!(-32000))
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

/// A v1 permission request in the v2 shape, for a session whose directory is not known. See
/// [`permission_in`].
#[must_use]
pub fn permission(params: Value) -> Value {
    permission_in("", params).0
}

/// A v1 permission request in the v2 shape: the tool call moves under `subject`, translated
/// as [`tool_call`] translates one that comes as an update, so that an approval shows the
/// same diff as the tool call it is about. `cwd` is the session's directory.
///
/// Also returns the updates to send before the request: the terminals the tool call names,
/// which in v2 are items of their own.
#[must_use]
pub fn permission_in(cwd: &str, mut params: Value) -> (Value, Vec<Value>) {
    let mut before = Vec::new();
    if let Some(object) = params.as_object_mut()
        && let Some(asked) = object.remove("toolCall")
    {
        let mut subject = asked.clone();
        let translated = match asked.is_object() {
            true => tool_call(cwd, &asked, None),
            false => Vec::new(),
        };
        for update in translated {
            if update["sessionUpdate"] == "tool_call_update" {
                subject = update;
            } else {
                before.push(update);
            }
        }
        // The subject is a tool call, not an update about one. (Taken out this way, the
        // other keys stay in the order the adapter wrote them.)
        if let Value::Object(fields) = subject {
            let kept = fields.into_iter().filter(|(key, _)| key != "sessionUpdate");
            subject = Value::Object(kept.collect());
        }
        object.insert(
            "title".to_owned(),
            subject.get("title").cloned().unwrap_or(Value::Null),
        );
        object.insert(
            "subject".to_owned(),
            json!({"type": "tool_call", "toolCall": subject}),
        );
    }
    (params, before)
}

/// A v1 `tool_call` or `tool_call_update` as v2 updates. `name` is the tool's name, when the
/// caller knows it: v1 has no field for it. Nothing in this crate knows it any more (naming
/// Pi's tools became an addon); the parameter stays for profiles written outside it.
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
    // The header is the one Claude's adapter writes: the path as it is on both sides, and a
    // new file said the way git says it.
    let (from, new_file) = match old {
        Some(_) => (path.as_str(), ""),
        None => ("/dev/null", "new file mode 100644\n"),
    };
    let patch = similar::TextDiff::from_lines(old.unwrap_or_default(), new)
        .unified_diff()
        .header(from, &path)
        .to_string();
    json!({
        "type": "diff",
        "changes": [{
            "operation": if old.is_some() { "modify" } else { "add" },
            "path": path,
            "fileType": "text",
        }],
        "patch": {
            "format": "git_patch",
            "text": format!("diff --git {path} {path}\n{new_file}{patch}"),
        },
    })
}

/// What the translation remembers about one session: its turns and the message being streamed.
#[derive(Debug, Default)]
pub struct Session {
    /// The session's directory. Paths in diffs are relative to it.
    pub cwd: String,
    /// Prompts sent whose turn has not ended.
    pub outstanding: usize,
    /// Requests of the user that the adapter made and nobody answered yet: an approval, a
    /// question.
    waiting: usize,
    /// The run of chunks being streamed: its kind and the `messageId` given to it.
    stream: Option<(String, String)>,
    /// The session's config options as last heard, in the v2 shape.
    options: Vec<Value>,
    /// The session's v1 modes (`currentModeId`, `availableModes`), if the adapter has modes
    /// and no config option that says the same.
    modes: Option<Value>,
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
            // What the turn asked and nobody answered went with it.
            self.waiting = 0;
            let mut state =
                json!({"sessionUpdate": "state_update", "state": "idle", "background": []});
            if let Some(reason) = answer.and_then(|answer| answer.get("stopReason")) {
                state["stopReason"] = reason.clone();
            }
            updates.push(state);
        }
        updates
    }

    /// The adapter asks the user something. A running turn now waits for the answer, which
    /// v2 says and v1 leaves unsaid.
    pub fn asked(&mut self) -> Vec<Value> {
        self.waiting += 1;
        self.turn_state(self.waiting == 1, "requires_action")
    }

    /// The user answered one of the adapter's requests. Once none is open, a turn that is
    /// still running is said to run again.
    pub fn answered(&mut self) -> Vec<Value> {
        let was = self.waiting;
        self.waiting = self.waiting.saturating_sub(1);
        self.turn_state(was == 1, "running")
    }

    fn turn_state(&self, changed: bool, state: &str) -> Vec<Value> {
        if !changed || self.outstanding == 0 {
            return Vec::new();
        }
        vec![json!({"sessionUpdate": "state_update", "state": state, "background": []})]
    }

    /// The adapter went away. Says so if a turn was running.
    pub fn interrupted(&mut self, why: &str) -> Vec<Value> {
        self.waiting = 0;
        self.stream = None;
        if std::mem::take(&mut self.outstanding) == 0 {
            return Vec::new();
        }
        vec![
            json!({"sessionUpdate": "notice", "severity": "error", "title": "The turn was interrupted", "description": why}),
            json!({"sessionUpdate": "state_update", "state": "idle", "stopReason": "cancelled", "background": []}),
        ]
    }

    /// Takes in the answer to `session/new`, `session/load`, `session/resume` or
    /// `session/set_config_option`, and returns the session's config options in the v2 shape.
    ///
    /// v2 has no modes: a setting like any other says the same. An adapter that only has
    /// modes gets a `mode` option made from them (see [`Session::sets_mode`]).
    pub fn settings(&mut self, answer: &Value) -> Value {
        if let Some(heard) = answer.get("configOptions")
            && let Value::Array(options) = config_options(Some(heard))
        {
            self.options = options;
        }
        if let Some(modes) = answer.get("modes").filter(|modes| modes.is_object()) {
            self.modes = Some(modes.clone());
        }
        self.config_options()
    }

    /// Whether the `mode` option is one made here from the adapter's modes, so that setting
    /// it is `session/set_mode`.
    #[must_use]
    pub fn sets_mode(&self) -> bool {
        self.modes.is_some() && !self.options.iter().any(is_mode)
    }

    /// Whether an entry of a setup request's `configOptions` is still to be set: the session
    /// has the option, and not at that value. ACP asks that any other entry be ignored.
    #[must_use]
    pub fn wants(&self, entry: &Value) -> bool {
        self.config_options()
            .as_array()
            .into_iter()
            .flatten()
            .any(|option| {
                option["configId"] == entry["configId"] && option["currentValue"] != entry["value"]
            })
    }

    /// The mode was set, by the daemon or by the adapter.
    pub fn mode_set(&mut self, mode: &Value) {
        if let Some(modes) = &mut self.modes {
            modes["currentModeId"] = mode.clone();
        }
    }

    /// The config options in the v2 shape, with the modes as one of them if need be.
    #[must_use]
    pub fn config_options(&self) -> Value {
        let mut options = self.options.clone();
        if self.sets_mode()
            && let Some(modes) = &self.modes
        {
            let choices: Vec<Value> = modes["availableModes"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|mode| {
                    let mut choice = json!({"value": mode["id"], "name": mode["name"]});
                    if let Some(description) = mode.get("description") {
                        choice["description"] = description.clone();
                    }
                    choice
                })
                .collect();
            options.push(json!({
                "configId": "mode",
                "name": "Mode",
                "category": "mode",
                "type": "select",
                "currentValue": modes["currentModeId"],
                "options": choices,
            }));
        }
        options.into()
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
                changed["configOptions"] = self.settings(update);
                vec![changed]
            }
            // v2 has no modes. One that is no config option of the adapter's is one here.
            "current_mode_update" if self.sets_mode() => {
                self.mode_set(&update["currentModeId"]);
                vec![json!({
                    "sessionUpdate": "config_option_update",
                    "configOptions": self.config_options(),
                })]
            }
            "current_mode_update" => Vec::new(),
            _ => vec![update.clone()],
        }
    }
}

fn is_mode(option: &Value) -> bool {
    option["configId"] == "mode" || option["category"] == "mode"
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

    fn program(&self) -> Option<crate::Program> {
        self.adapter.program()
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
    let offered = first.get("params").cloned().unwrap_or(Value::Null);
    let greeting = if known_v1 {
        json!({"jsonrpc": "2.0", "id": id, "method": "initialize", "params": hello_offering(&offered)})
    } else {
        either_way(first)
    };
    if adapter.tx.send(greeting).await.is_err() {
        return;
    }
    // Whatever either side says before the adapter has answered waits for the answer.
    let (mut early_daemon, mut early_adapter) = (Vec::new(), Vec::new());
    let mut refused_in_v2 = None;
    let mut welcome = loop {
        tokio::select! {
            message = adapter.rx.recv() => {
                let Some(message) = message else { return };
                if message.get("method").is_some() || message.get("id") != Some(&id) {
                    early_adapter.push(message);
                } else if message.get("error").is_some() && !greeted_in_v1 {
                    // It would not be greeted in v2. An adapter that only knows v1 may
                    // refuse the version or the shape of the request, so ask once more.
                    greeted_in_v1 = true;
                    refused_in_v2 = text(&message, "/error/message").map(str::to_owned);
                    let again = json!({"jsonrpc": "2.0", "id": id, "method": "initialize", "params": hello_offering(&offered)});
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
    // Refused both ways. A v2 adapter had a reason of its own the first time, and what it
    // says to a v1 greeting may only be that it does not know v1. So both are told.
    if let Some(first) = refused_in_v2
        && let Some(second) = text(&welcome, "/error/message").map(str::to_owned)
        && first != second
    {
        welcome["error"]["message"] =
            format!("{second} (greeted in ACP v2 before that, it said: {first})").into();
    }
    let version = welcome
        .pointer("/result/protocolVersion")
        .and_then(Value::as_u64);
    tracing::debug!(
        protocol = version,
        refused = welcome.get("error").is_some(),
        "an adapter answered the greeting; one that speaks ACP v1 is translated"
    );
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
        out: Outbox::default(),
        adapter: adapter.tx,
        stuck: false,
        welcome: welcome.get("result").cloned().unwrap_or(Value::Null),
        ids,
        sessions: HashMap::new(),
        up: HashSet::new(),
        held: HashMap::new(),
        calls: HashMap::new(),
        asks: HashMap::new(),
        next: 0,
        logged_out: false,
        defaults: None,
    };
    translator.send(result(&id, translator.welcome()));
    for message in early_adapter {
        translator.adapter_message(message);
    }
    for message in early_daemon {
        translator.daemon_message(message);
    }
    loop {
        // Everything said so far reaches the daemon before anything more is read.
        if !translator.out.flush(&daemon.tx).await {
            return;
        }
        if translator.stuck {
            // Dropping the daemon's link is how the daemon learns of it.
            tracing::warn!("an adapter takes nothing more of what it is sent and is given up");
            return;
        }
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

/// Carries messages both ways unchanged, for an adapter that speaks v2 itself.
///
/// The two directions do not wait for each other. An adapter that stops reading while it
/// writes (its output full of what it has to say) would otherwise never be read again: the
/// one loop would wait to hand it a message, the adapter would wait to be read, for ever.
/// When either side is gone both directions end.
async fn pass(daemon: Link, adapter: Link) {
    tokio::select! {
        () = forward(daemon.rx, adapter.tx) => {}
        () = forward(adapter.rx, daemon.tx) => {}
    }
}

async fn forward(mut from: mpsc::Receiver<Value>, to: mpsc::Sender<Value>) {
    while let Some(message) = from.recv().await {
        if to.send(message).await.is_err() {
            return;
        }
    }
}

/// Why a request was sent to the adapter, and what to do with the answer.
enum Call {
    New {
        id: Value,
        cwd: String,
        settings: VecDeque<Value>,
    },
    Prompt {
        session: String,
    },
    Config {
        id: Value,
        session: String,
    },
    /// `session/set_mode`, standing in for setting the `mode` option.
    Mode {
        id: Value,
        session: String,
        mode: Value,
    },
    /// `session/resume`, or `session/load` standing in for it. `replayed` says whether the
    /// daemon asked for the history; a `session/load` sends it either way.
    Load {
        id: Value,
        session: String,
        replayed: bool,
        settings: VecDeque<Value>,
    },
    /// One of the settings sent with a session's setup is being set. `mode` is the mode asked
    /// for, when that is done with `session/set_mode`.
    Apply {
        setup: Setup,
        mode: Option<Value>,
    },
    /// `session/fork`: the answer names a new session, which is up from then on.
    Fork {
        id: Value,
        cwd: String,
    },
    /// `session/close` or `session/delete`: once it worked, the session is not up any more.
    Gone {
        id: Value,
        session: String,
        /// `session/delete`: the daemon forgets the session, so nothing more is said of it.
        deleted: bool,
    },
    /// The answer goes back to the daemon unchanged.
    Relay {
        id: Value,
    },
}

/// A `session/new` or `session/resume` that the adapter has answered, and whose settings are
/// being set before the daemon gets its answer.
struct Setup {
    id: Value,
    session: String,
    /// `session/new`, whose answer names the session.
    new: bool,
    replayed: bool,
    settings: VecDeque<Value>,
}

/// The `configOptions` of a setup request.
fn sent_settings(params: &Value) -> VecDeque<Value> {
    params["configOptions"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into()
}

/// One v1 adapter with all its sessions.
struct Translator {
    /// What the daemon is told next.
    out: Outbox,
    adapter: mpsc::Sender<Value>,
    /// The adapter did not take a message: it is given up.
    stuck: bool,
    /// The adapter's `initialize` result.
    welcome: Value,
    ids: Ids,
    /// What is kept about each session the adapter was heard or asked about.
    sessions: HashMap<String, Session>,
    /// The sessions the adapter has open: made, forked or reopened here, and not closed
    /// since. A `session/resume` for one of these has nothing to do.
    up: HashSet<String>,
    /// `session/resume` requests for a session that is being reopened already. Each is
    /// looked at again when that is done, well or not.
    held: HashMap<String, Vec<Value>>,
    calls: HashMap<u64, Call>,
    /// Requests passed from the adapter to the daemon: our id, and the adapter's with the
    /// session it asks about when it asks the user.
    asks: HashMap<String, (Value, Option<String>)>,
    next: u64,
    /// The adapter said that the user must sign in, and nothing has worked since.
    logged_out: bool,
    /// The settings the last new session started with, in the v2 shape. v1 cannot be asked
    /// for them without a session, so this is what `session/options` answers with.
    defaults: Option<Value>,
}

impl Translator {
    /// Tells the daemon.
    fn send(&mut self, message: Value) {
        self.out.push(message);
    }

    fn emit(&mut self, session: &str, updates: Vec<Value>) {
        for one in updates {
            self.send(update(session, one));
        }
    }

    /// Tells the adapter.
    fn tell(&mut self, message: Value) {
        if !offer(&self.adapter, message) {
            self.stuck = true;
        }
    }

    fn welcome(&self) -> Value {
        welcome(&self.welcome, "acp-v1")
    }

    fn call(&mut self, call: Call, method: &str, params: Value) {
        self.next += 1;
        self.calls.insert(self.next, call);
        self.tell(json!({"jsonrpc": "2.0", "id": self.next, "method": method, "params": params}));
    }

    fn can(&self, pointer: &str) -> bool {
        self.welcome
            .pointer(pointer)
            .is_some_and(|value| !matches!(value, Value::Null | Value::Bool(false)))
    }

    /// The v1 request that sets one config option, and the mode asked for when the request is
    /// `session/set_mode`. `entry` has `configId` and `value`, as `session/set_config_option`
    /// and the entries of a setup request both do.
    fn setter(&self, session: &str, entry: &Value) -> (&'static str, Value, Option<Value>) {
        let sets_mode = self.sessions.get(session).is_some_and(Session::sets_mode);
        if entry["configId"] == "mode" && sets_mode {
            let mode = entry["value"].clone();
            let params = json!({"sessionId": session, "modeId": mode});
            return ("session/set_mode", params, Some(mode));
        }
        let mut params = json!({
            "sessionId": session,
            "configId": entry["configId"],
            "value": entry["value"],
        });
        if entry["type"] == "boolean" {
            params["type"] = "boolean".into();
        }
        ("session/set_config_option", params, None)
    }

    /// Sets the next of a setup request's settings, or answers the request when none is left.
    /// They are set in the order sent, each once the one before is answered, since one
    /// setting (the model) may decide what another can be.
    fn settle(&mut self, mut setup: Setup) {
        while let Some(entry) = setup.settings.pop_front() {
            let known = self.sessions.get(&setup.session);
            if known.is_some_and(|known| known.wants(&entry)) {
                let (method, params, mode) = self.setter(&setup.session, &entry);
                return self.call(Call::Apply { setup, mode }, method, params);
            }
        }
        let known = self.sessions.get(&setup.session);
        let options = known.map_or_else(|| json!([]), Session::config_options);
        if setup.new {
            return self.send(result(
                &setup.id,
                json!({"sessionId": setup.session, "configOptions": options}),
            ));
        }
        // What ACP asks of a resume: the replay if any, the current state, the answer.
        let mut updates = Vec::new();
        if setup.replayed {
            updates.push(json!({"sessionUpdate": "replay_complete"}));
        }
        updates.push(json!({"sessionUpdate": "state_update", "state": "idle", "background": []}));
        self.emit(&setup.session, updates);
        self.send(result(&setup.id, json!({ "configOptions": options })));
        self.reopened(&setup.session);
    }

    /// Whether settings sent with the session's setup are being set. What the adapter says
    /// about them meanwhile is taken in but not passed on: the answer will carry them.
    fn settling(&self, session: &str) -> bool {
        self.calls
            .values()
            .any(|call| matches!(call, Call::Apply { setup, .. } if setup.session == session))
    }

    /// Whether a `session/resume` for the session is under way: the adapter has not answered
    /// it, or the settings sent with it are being set.
    fn reopening(&self, session: &str) -> bool {
        self.calls.values().any(|call| match call {
            Call::Load { session: other, .. } => other == session,
            Call::Apply { setup, .. } => !setup.new && setup.session == session,
            _ => false,
        })
    }

    /// A `session/resume` is over, well or not. Those that waited for it are looked at now:
    /// the session is up and they have nothing to do, or it is not and they try themselves.
    fn reopened(&mut self, session: &str) {
        for message in self.held.remove(session).unwrap_or_default() {
            self.daemon_message(message);
        }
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
            (Some("initialize"), Some(id)) => {
                let welcome = self.welcome();
                self.send(result(&id, welcome));
            }
            // v1 cannot be asked. What is known is whether a request was refused for it.
            (Some("auth/status"), Some(id)) => {
                let state = if self.logged_out {
                    "unauthenticated"
                } else {
                    "unknown"
                };
                self.send(result(&id, json!({ "state": state })));
            }
            (Some("session/new"), Some(id)) => {
                let cwd = text(&params, "/cwd").unwrap_or_default().to_owned();
                let mut params = params;
                if params.get("mcpServers").is_none() {
                    params["mcpServers"] = json!([]);
                }
                let settings = sent_settings(&params);
                if let Some(object) = params.as_object_mut() {
                    object.remove("configOptions");
                }
                self.call(Call::New { id, cwd, settings }, "session/new", params);
            }
            (Some("session/resume"), Some(id)) => {
                let Some(session) = session else {
                    return self.send(failure(&id, "expected a sessionId"));
                };
                if self.reopening(&session) {
                    // One at a time: whether this one has anything to do is known then.
                    self.held.entry(session).or_default().push(message);
                    return;
                }
                let replayed = params.get("replayFrom").is_some();
                if !replayed && self.up.contains(&session) {
                    // It is already up, with the settings it was given since.
                    return self.send(result(&id, json!({})));
                }
                let method =
                    if !replayed && self.can("/agentCapabilities/sessionCapabilities/resume") {
                        "session/resume"
                    } else if self.can("/agentCapabilities/loadSession") {
                        "session/load"
                    } else {
                        return self.send(failure(&id, "the adapter cannot reopen a session"));
                    };
                let settings = sent_settings(&params);
                let cwd = text(&params, "/cwd").unwrap_or_default().to_owned();
                // Kept from now on: what the adapter replays is translated as this session's.
                // It counts as up only once the adapter has said so (see `Call::Load`).
                self.sessions
                    .entry(session.clone())
                    .or_insert_with(|| Session::new(cwd.clone()));
                let mut asked = json!({"sessionId": session, "cwd": cwd, "mcpServers": []});
                if let Some(servers) = params.get("mcpServers") {
                    asked["mcpServers"] = servers.clone();
                }
                let call = Call::Load {
                    id,
                    session,
                    replayed,
                    settings,
                };
                self.call(call, method, asked);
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
                let Some(session) = session else {
                    return self.send(failure(&id, "expected a sessionId"));
                };
                match self.setter(&session, &params) {
                    (method, params, Some(mode)) => {
                        self.call(Call::Mode { id, session, mode }, method, params);
                    }
                    (method, params, None) => {
                        self.call(Call::Config { id, session }, method, params);
                    }
                }
            }
            // v1 cannot be asked for settings without a session. An open session has its own;
            // otherwise the answer is what the last new session started with. Before the
            // first one nothing is known, which is not the same as having no settings.
            (Some("session/options"), Some(id)) => {
                let options = session
                    .and_then(|session| self.sessions.get(&session))
                    .map(Session::config_options)
                    .or_else(|| self.defaults.clone());
                match options {
                    Some(options) => self.send(result(&id, json!({ "configOptions": options }))),
                    None => self.send(failure(
                        &id,
                        "an ACP v1 adapter says its settings when it starts a session, and none was started yet",
                    )),
                }
            }
            // v2 asks every adapter for its sessions. One that keeps no list has none.
            (Some("session/list"), Some(id))
                if !self.can("/agentCapabilities/sessionCapabilities/list") =>
            {
                self.send(result(&id, json!({"sessions": []})));
            }
            (Some("session/fork"), Some(id)) => {
                let cwd = text(&params, "/cwd").unwrap_or_default().to_owned();
                self.call(Call::Fork { id, cwd }, "session/fork", params);
            }
            (Some(method @ ("session/close" | "session/delete")), Some(id)) => {
                let deleted = method == "session/delete";
                let call = match session {
                    Some(session) => Call::Gone {
                        id,
                        session,
                        deleted,
                    },
                    None => Call::Relay { id },
                };
                self.call(call, method, params);
            }
            // Not a method the translation knows: pass it on and let the adapter decide.
            (Some(method), Some(id)) => self.call(Call::Relay { id }, method, params),
            // A notification, such as `session/cancel`: the same in v1.
            (Some(_), None) => self.tell(message),
            // The daemon answers a request that the adapter made.
            (None, Some(id)) => {
                if let Some((theirs, session)) = id.as_str().and_then(|id| self.asks.remove(id)) {
                    self.tell(relay(&theirs, &message));
                    if let Some(session) = session {
                        let updates = self.sessions.entry(session.clone()).or_default().answered();
                        self.emit(&session, updates);
                    }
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
                let about_settings = matches!(
                    text(update, "/sessionUpdate"),
                    Some("config_option_update" | "current_mode_update")
                );
                // The replay of a reload nobody asked to see is not passed on, and neither
                // is what the adapter says of the settings while they are being set. Both
                // times the settings are still taken in: the answer will carry them.
                let hidden = self.hidden_replay(session);
                if hidden && !about_settings {
                    return;
                }
                let quiet = hidden || (about_settings && self.settling(session));
                // The adapter may speak about a session before it has answered `session/new`.
                let entry = self.sessions.entry(session.to_owned()).or_default();
                let updates = entry.translate(update, &self.ids);
                if !quiet {
                    self.emit(session, updates);
                }
            }
            (Some(method), Some(id)) => {
                self.next += 1;
                let ask = format!("v1-ask-{}", self.next);
                // A request of the user: the session's turn waits for it.
                let of_user = matches!(method, "session/request_permission" | "elicitation/create");
                let session = text(&params, "/sessionId")
                    .filter(|_| of_user)
                    .map(str::to_owned);
                self.asks.insert(ask.clone(), (id.clone(), session.clone()));
                if let Some(session) = &session {
                    let updates = self.sessions.entry(session.clone()).or_default().asked();
                    self.emit(session, updates);
                }
                let params = match method {
                    "session/request_permission" => {
                        let session = text(&params, "/sessionId").unwrap_or_default().to_owned();
                        let cwd = self.sessions.get(&session).map(|known| known.cwd.clone());
                        let (params, before) = permission_in(&cwd.unwrap_or_default(), params);
                        self.emit(&session, before);
                        params
                    }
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
        // v1 has no word for the sign-in state: a request is refused, or it is not.
        let logged_out = needs_login(response);
        if logged_out != self.logged_out && (logged_out || answer.is_some()) {
            self.logged_out = logged_out;
            let state = if logged_out {
                "unauthenticated"
            } else {
                "authenticated"
            };
            self.send(json!({"jsonrpc": "2.0", "method": "auth/status_update", "params": {"state": state}}));
        }
        match call {
            Call::New { id, cwd, settings } => {
                let Some(session) = answer.and_then(|answer| text(answer, "/sessionId")) else {
                    return self.send(relay(&id, response));
                };
                // The adapter may have spoken about the session before answering.
                let entry = self.sessions.entry(session.to_owned()).or_default();
                entry.cwd = cwd;
                self.defaults = Some(entry.settings(answer.unwrap_or(&Value::Null)));
                self.up.insert(session.to_owned());
                self.settle(Setup {
                    id,
                    session: session.to_owned(),
                    new: true,
                    replayed: false,
                    settings,
                });
            }
            Call::Prompt { session } => {
                let Some(entry) = self.sessions.get_mut(&session) else {
                    return;
                };
                let updates = entry.turn_ended(response);
                // A prompt for a session that was never up leaves nothing behind.
                if entry.outstanding == 0 && !self.up.contains(&session) {
                    self.sessions.remove(&session);
                }
                self.emit(&session, updates);
            }
            Call::Config { id, session } => match answer {
                Some(answer) => {
                    let options = match self.sessions.get_mut(&session) {
                        Some(entry) => entry.settings(answer),
                        None => config_options(answer.get("configOptions")),
                    };
                    self.send(result(&id, json!({ "configOptions": options })));
                }
                None => self.send(relay(&id, response)),
            },
            Call::Mode { id, session, mode } => {
                if answer.is_none() {
                    return self.send(relay(&id, response));
                }
                let options = match self.sessions.get_mut(&session) {
                    Some(entry) => {
                        entry.mode_set(&mode);
                        entry.config_options()
                    }
                    None => json!([]),
                };
                self.send(result(&id, json!({ "configOptions": options })));
            }
            Call::Load {
                id,
                session,
                replayed,
                settings,
            } => {
                let Some(answer) = answer else {
                    // It is not open, whatever was kept to translate its replay.
                    if !self.up.contains(&session) {
                        self.sessions.remove(&session);
                    }
                    self.send(relay(&id, response));
                    return self.reopened(&session);
                };
                let entry = self.sessions.entry(session.clone()).or_default();
                entry.break_stream();
                entry.settings(answer);
                self.up.insert(session.clone());
                self.settle(Setup {
                    id,
                    session,
                    new: false,
                    replayed,
                    settings,
                });
            }
            Call::Apply { setup, mode } => {
                // A setting the adapter will not take is skipped, as ACP asks.
                if let Some(answer) = answer
                    && let Some(entry) = self.sessions.get_mut(&setup.session)
                {
                    match mode {
                        Some(mode) => entry.mode_set(&mode),
                        None => {
                            entry.settings(answer);
                        }
                    }
                }
                self.settle(setup);
            }
            Call::Fork { id, cwd } => {
                let Some(answer) = answer else {
                    return self.send(relay(&id, response));
                };
                let Some(session) = text(answer, "/sessionId").map(str::to_owned) else {
                    return self.send(relay(&id, response));
                };
                // The copy is a session like one made with `session/new`, and its answer
                // is said the same way: the settings in the v2 shape, modes among them.
                let entry = self.sessions.entry(session.clone()).or_default();
                entry.cwd = cwd;
                let options = entry.settings(answer);
                self.up.insert(session);
                let mut answer = answer.clone();
                answer["configOptions"] = options;
                if let Some(answer) = answer.as_object_mut() {
                    answer.remove("modes");
                }
                self.send(result(&id, answer));
            }
            Call::Gone {
                id,
                session,
                deleted,
            } => {
                if answer.is_some() {
                    self.up.remove(&session);
                    // A turn that was running will not be heard of again.
                    if let Some(mut entry) = self.sessions.remove(&session)
                        && !deleted
                    {
                        let updates = entry.interrupted("the session was closed");
                        self.emit(&session, updates);
                    }
                }
                self.send(relay(&id, response));
            }
            Call::Relay { id } => self.send(relay(&id, response)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_differ_even_when_the_system_gives_no_random_bytes() {
        let ids: HashSet<[u8; 12]> = (0..1000).map(|_| unlike_the_last()).collect();
        assert_eq!(ids.len(), 1000);
        assert_ne!(random_id(), random_id());
        assert_eq!(random_id().len(), 24);
    }
    /// An adapter that has stopped reading is still read: what it says reaches the daemon
    /// while a message for it waits for room.
    #[tokio::test]
    async fn an_adapter_that_does_not_read_is_still_read() {
        let (daemon, mut daemon_end) = Link::pair();
        let (adapter, adapter_end) = Link::pair();
        let passing = tokio::spawn(pass(daemon, adapter));
        // One more than the adapter's queue holds, and it reads none of them.
        for n in 0..=archipel_transport::QUEUE {
            daemon_end.tx.send(json!({"n": n})).await.unwrap();
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        adapter_end.tx.send(json!({"said": true})).await.unwrap();
        let heard = tokio::time::timeout(std::time::Duration::from_secs(5), daemon_end.rx.recv())
            .await
            .expect("what the adapter said is passed on while it does not read");
        assert_eq!(heard, Some(json!({"said": true})));
        // The adapter going away ends both directions.
        drop(adapter_end);
        tokio::time::timeout(std::time::Duration::from_secs(5), passing)
            .await
            .expect("the passing ends with the adapter")
            .unwrap();
    }
}
