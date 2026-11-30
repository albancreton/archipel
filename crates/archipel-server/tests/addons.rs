//! Addons see every message between an app and an adapter, in both directions, and may
//! change, stop or answer it, and send messages of their own.
//!
//! The adapter here is scripted by the test, so each check reads exactly what the adapter
//! received and what the app received. One addon, [`Probe`], uses every hook; what it does to
//! a message depends on a word in the message, so each test says what it triggers.

mod common;

use archipel_server::{
    Addon, Handle, Server,
    addon::{
        Agent, AgentNotification, AgentRequest, Answer, AppRequest, Cx, Flow, Info, Keep, Kind,
        MethodCall, Notification, Outcome, Request, Response, Update, Verdict,
    },
};
use archipel_transport::Link;
use common::{agent, answer, ask, gone, next, response, started, update};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::mpsc;

/// What the probes did, in order: `<name> <hook> <detail>`.
type Trace = Arc<Mutex<Vec<String>>>;

/// Uses every hook. A probe reacts to words that start with its own name, such as `a:refuse`,
/// so two probes in one daemon can be told what to do separately.
struct Probe {
    name: &'static str,
    trace: Trace,
    /// The message it holds, if any. Released by its own call's answer, by a timer, or when
    /// an app sends the notification `_x/probe/release`.
    held: Option<u64>,
    /// The timer that ends the hold with a refusal, if one runs.
    limit: Option<u64>,
    /// Whether to call the adapter once more when told it has stopped.
    ping_after_stop: bool,
    /// Its own calls that are not answered yet, and what each was for.
    calls: HashMap<u64, &'static str>,
    /// The ids of the requests it saw, to check that a response names its request.
    seen: HashMap<u64, String>,
    /// The question it last asked the user.
    asked: Option<u64>,
}

impl Probe {
    fn new(name: &'static str, trace: &Trace) -> Self {
        Self {
            name,
            trace: trace.clone(),
            held: None,
            limit: None,
            ping_after_stop: false,
            calls: HashMap::new(),
            seen: HashMap::new(),
            asked: None,
        }
    }

    fn note(&self, what: &str) {
        self.trace
            .lock()
            .unwrap()
            .push(format!("{} {what}", self.name));
    }

    /// Whether `value` is this probe's word `word`, such as `a:refuse` for the probe `a`.
    fn told(&self, value: &Value, word: &str) -> bool {
        value.as_str() == Some(&format!("{}:{word}", self.name))
    }
}

impl Addon for Probe {
    fn info(&self) -> Info {
        Info {
            id: if self.name == "a" { "test.a" } else { "test.b" },
            kind: Kind::Fix,
            summary: "",
            because: "",
            until: "",
            scenario: None,
        }
    }

    fn applies(&self, agent: &Agent<'_>) -> bool {
        agent.harness == Some("demo")
    }

    fn request(&mut self, cx: &mut Cx<'_>, request: &mut Request<'_>) -> Verdict {
        self.note(&format!("request {}", request.method));
        self.seen.insert(request.id, request.method.to_owned());
        let session = request.params["sessionId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        match request.method {
            "initialize" => request.params["capabilities"][self.name] = json!(true),
            "session/new" => {
                request.params["sees"] = json!({
                    "adapter": request.agent.adapter,
                    "version": request.agent.version,
                    "fork": request.agent.capabilities.map(|all| all["session"]["fork"].clone()),
                    "os": request.agent.os,
                });
            }
            "session/resume" => {
                let logged = cx.last_update(&session, "config_option_update");
                request.params["logged"] =
                    json!(logged.map(|update| update["configOptions"].clone()));
                request.params["from"] = json!(format!("{:?}", request.from));
            }
            "probe/ping" => request.params["seenFrom"] = json!(format!("{:?}", request.from)),
            "session/prompt" => {
                let word = request.params["prompt"][0]["text"].clone();
                if self.told(&word, "refuse") {
                    return Verdict::Refuse {
                        code: -32000,
                        message: "not this one".to_owned(),
                    };
                } else if self.told(&word, "answer") {
                    return Verdict::Answer(json!({"stopReason": "end_turn", "by": self.name}));
                } else if self.told(&word, "change") {
                    request.params["prompt"][0]["text"] = json!("changed");
                } else if self.told(&word, "call") {
                    let call = cx.call("probe/ping", json!({"from": self.name}));
                    self.calls.insert(call, "ping");
                } else if self.told(&word, "append") {
                    cx.append(
                        &session,
                        json!({"sessionUpdate": "x.probe.note", "by": self.name}),
                    );
                    cx.append("no-such-session", json!({"sessionUpdate": "x.probe.note"}));
                } else if self.told(&word, "hold") || self.told(&word, "hold-refuse") {
                    self.held = Some(request.id);
                    let then = if self.told(&word, "hold") {
                        "release"
                    } else {
                        "refuse"
                    };
                    let call = cx.call("probe/prepare", json!({}));
                    self.calls.insert(call, then);
                    return Verdict::Hold;
                } else if self.told(&word, "hold-forever") {
                    self.held = Some(request.id);
                    return Verdict::Hold;
                } else if self.told(&word, "ping-after-stop") {
                    self.ping_after_stop = true;
                } else if self.told(&word, "hold-limit") {
                    self.held = Some(request.id);
                    self.limit = Some(cx.wake(Duration::from_millis(1)));
                    return Verdict::Hold;
                } else if self.told(&word, "wake") {
                    cx.wake(Duration::from_millis(1));
                } else if self.told(&word, "notify") {
                    cx.notify("session/cancel", json!({"sessionId": session}));
                } else if self.told(&word, "announce") {
                    cx.announce("_x/probe/hello", json!({"sessionId": session}));
                    cx.announce("_x/probe/hello", json!({"everybody": true}));
                } else if self.told(&word, "ask") {
                    let about = request.params["about"].clone();
                    let method = about["method"]
                        .as_str()
                        .unwrap_or("session/request_permission");
                    let params = if about["nothing"] == json!(true) {
                        Value::Null
                    } else {
                        json!({"sessionId": about["sessionId"], "title": about["title"], "options": []})
                    };
                    let ask = cx.ask(method, params);
                    self.calls.insert(ask, "ask");
                    self.asked = Some(ask);
                } else if self.told(&word, "withdraw-all") {
                    // Every question there could be, whoever asked it.
                    for id in 0..1000 {
                        cx.withdraw(id);
                    }
                } else if self.told(&word, "withdraw") {
                    cx.withdraw(u64::MAX); // One it never asked: nothing happens.
                    if let Some(asked) = self.asked.take() {
                        cx.withdraw(asked);
                    }
                } else if self.told(&word, "subagent") {
                    cx.append(
                        &session,
                        json!({"sessionUpdate": "subagent_update", "sessionId": "helper-1", "title": "helper"}),
                    );
                    cx.append(
                        "helper-1",
                        json!({"sessionUpdate": "x.probe.note", "by": self.name}),
                    );
                } else if self.told(&word, "read") {
                    let kinds: Vec<Value> = cx
                        .updates(&session)
                        .iter()
                        .map(|update| update["sessionUpdate"].clone())
                        .collect();
                    let known = cx.session(&session);
                    request.params["read"] = json!({
                        "from": format!("{:?}", request.from),
                        "kinds": kinds,
                        "agent": known.as_ref().map(|session| session.agent.clone()),
                        "cwd": known.as_ref().map(|session| session.cwd.clone()),
                        "unknown": cx.session("no-such-session").is_none(),
                    });
                }
            }
            _ => {}
        }
        Verdict::Pass
    }

    fn response(&mut self, _cx: &mut Cx<'_>, response: &mut Response<'_>) -> Flow {
        let known = self.seen.remove(&response.id).as_deref() == Some(response.method);
        let flaw = if known { "" } else { " (unknown id)" };
        self.note(&format!("response {}{flaw}", response.method));
        if response.method == "session/prompt"
            && self.told(&response.params["prompt"][0]["text"], "hold-response")
        {
            self.held = Some(response.id);
            return Flow::Hold;
        }
        match response.method {
            "initialize" => {
                if let Outcome::Result(result) = response.outcome {
                    result["capabilities"][format!("{}Saw", self.name)] = json!(true);
                }
            }
            "session/prompt" => {
                let word = &response.params["prompt"][0]["text"];
                if self.told(word, "rescue") {
                    *response.outcome =
                        Outcome::Result(json!({"stopReason": "end_turn", "rescued": true}));
                } else if self.told(word, "break") {
                    *response.outcome = Outcome::Error {
                        code: -32001,
                        message: "broken on the way back".to_owned(),
                        data: None,
                    };
                } else if let Outcome::Result(result) = response.outcome
                    && result.is_object()
                {
                    // Each layer adds its name: the order shows which saw it first.
                    let mut via = result["via"].as_array().cloned().unwrap_or_default();
                    via.push(json!(self.name));
                    result["via"] = json!(via);
                }
            }
            _ => {}
        }
        Flow::Pass
    }

    fn notification(&mut self, cx: &mut Cx<'_>, notification: &mut Notification<'_>) -> Keep {
        self.note(&format!("notification {}", notification.method));
        if notification.method == "_x/probe/release" {
            if !self.told(&notification.params["to"], "me") {
                return Keep::Yes;
            }
            // By default what it holds itself; a test may name any message instead.
            let named = notification.params["id"].as_u64();
            let Some(held) = named.or_else(|| self.held.take()) else {
                return Keep::Yes;
            };
            let content = notification.params["content"].clone();
            match notification.params["how"].as_str() {
                Some("with") => cx.release_with(held, content),
                Some("discard") => cx.discard(held),
                Some("answer") => cx.release(held, Verdict::Answer(content)),
                Some("refuse") => cx.release(
                    held,
                    Verdict::Refuse {
                        code: -32000,
                        message: "released as refused".to_owned(),
                    },
                ),
                Some("hold") => {
                    cx.release(held, Verdict::Hold); // changes nothing
                    self.held = named.is_none().then_some(held);
                }
                _ => cx.release(held, Verdict::Pass),
            }
            return Keep::Yes;
        }
        if self.told(&notification.params["word"], "drop") {
            return Keep::No;
        } else if self.told(&notification.params["word"], "hold") {
            self.held = Some(notification.id);
            return Keep::Hold;
        }
        notification.params[self.name] = json!(true);
        Keep::Yes
    }

    fn agent_notification(
        &mut self,
        cx: &mut Cx<'_>,
        notification: &mut AgentNotification<'_>,
    ) -> Keep {
        self.note(&format!(
            "agent_notification {} from {:?}",
            notification.method, notification.from
        ));
        let word = notification.params["word"].clone();
        if self.told(&word, "drop") {
            return Keep::No;
        } else if self.told(&word, "hold") {
            self.held = Some(notification.id);
            return Keep::Hold;
        } else if self.told(&word, "forward") {
            // The daemon passes none of the adapter's on. The addon sends its own instead.
            cx.announce("_x/probe/status", notification.params.clone());
            return Keep::No;
        } else if self.told(&word, "change") {
            notification.params["state"] = json!("unauthenticated");
        }
        Keep::Yes
    }

    fn update(&mut self, _cx: &mut Cx<'_>, update: &mut Update<'_>) -> Keep {
        let kind = update.update["sessionUpdate"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        self.note(&format!("update {kind}"));
        if kind == "noise" {
            return Keep::No;
        }
        if self.told(&update.update["content"]["text"], "hold") {
            self.held = Some(update.id);
            return Keep::Hold;
        }
        if kind == "agent_message_chunk" {
            let text = update.update["content"]["text"]
                .as_str()
                .unwrap_or_default();
            update.update["content"]["text"] = json!(format!("{text}+{}", self.name));
        }
        Keep::Yes
    }

    fn agent_request(&mut self, _cx: &mut Cx<'_>, request: &mut AgentRequest<'_>) -> Verdict {
        self.note(&format!("agent_request {}", request.method));
        let title = request.params["title"].clone();
        if self.told(&title, "allow") {
            return Verdict::Answer(
                json!({"outcome": {"outcome": "selected", "optionId": "allow"}}),
            );
        } else if self.told(&title, "deny") {
            return Verdict::Refuse {
                code: -32000,
                message: "denied".to_owned(),
            };
        } else if self.told(&title, "hold") {
            self.held = Some(request.id);
            return Verdict::Hold;
        }
        let seen = request.params["seenBy"].as_str().unwrap_or_default();
        request.params["seenBy"] = json!(format!("{seen}{}", self.name));
        Verdict::Pass
    }

    fn answer(&mut self, _cx: &mut Cx<'_>, answer: &mut Answer<'_>) -> Flow {
        self.note(&format!("answer {}", answer.method));
        if let Outcome::Result(result) = answer.outcome {
            if self.told(&result["outcome"]["optionId"], "swap") {
                result["outcome"]["optionId"] = json!("swapped");
            } else if self.told(&result["outcome"]["optionId"], "hold") {
                self.held = Some(answer.id);
                return Flow::Hold;
            }
            result["title"] = answer.params["title"].clone();
        }
        Flow::Pass
    }

    fn timer(&mut self, cx: &mut Cx<'_>, id: u64) {
        self.note("timer");
        if self.limit == Some(id) {
            self.limit = None;
            if let Some(held) = self.held.take() {
                let refusal = Verdict::Refuse {
                    code: -32000,
                    message: "took too long".to_owned(),
                };
                cx.release(held, refusal);
            }
        } else {
            cx.append("s1", json!({"sessionUpdate": "x.probe.woke"}));
        }
    }

    fn stopped(&mut self, cx: &mut Cx<'_>, agent: &Agent<'_>, why: &str) {
        self.note(&format!("stopped {}: {why}", agent.id));
        if std::mem::take(&mut self.ping_after_stop) {
            let call = cx.call("probe/ping", json!({}));
            self.calls.insert(call, "after-stop");
        }
    }

    fn reply(&mut self, cx: &mut Cx<'_>, call: u64, outcome: &Outcome) {
        let why = self.calls.remove(&call).unwrap_or("unknown");
        let said = match outcome {
            Outcome::Result(result) => result.to_string(),
            Outcome::Error { message, .. } => format!("error: {message}"),
        };
        self.note(&format!("reply {why} {said}"));
        if !matches!(why, "release" | "refuse" | "slow") {
            return;
        }
        let Some(held) = self.held.take() else {
            return;
        };
        match (why, outcome) {
            ("release", Outcome::Result(result)) => {
                let text = result["text"].as_str().unwrap_or_default();
                cx.release_with(held, prompt(text));
            }
            ("slow", Outcome::Result(result)) => cx.release(held, Verdict::Answer(result.clone())),
            _ => cx.release(
                held,
                Verdict::Refuse {
                    code: -32000,
                    message: "could not prepare".to_owned(),
                },
            ),
        }
    }

    fn method(&mut self, cx: &mut Cx<'_>, call: &MethodCall<'_>) -> Verdict {
        self.note(&format!("method {}", call.method));
        if !self.told(&call.params["to"], "me") {
            return Verdict::Pass;
        }
        match call.method {
            "_x/probe/echo" => Verdict::Answer(call.params.clone()),
            "_x/probe/no" => Verdict::Refuse {
                code: -32000,
                message: "no".to_owned(),
            },
            "_x/probe/slow" => {
                self.held = Some(call.id);
                let own = cx.call("probe/prepare", json!({}));
                self.calls.insert(own, "slow");
                Verdict::Hold
            }
            "_x/probe/later" if call.params["then"] == "echo" => {
                Verdict::Answer(call.params.clone())
            }
            "_x/probe/later" => {
                self.held = Some(call.id);
                Verdict::Hold
            }
            "_x/probe/held" => Verdict::Answer(json!({"id": self.held})),
            _ => Verdict::Pass,
        }
    }
}

/// Implements nothing but what it must.
struct Bare;

impl Addon for Bare {
    fn info(&self) -> Info {
        Info {
            id: "test.bare",
            kind: Kind::Feature,
            summary: "",
            because: "",
            until: "",
            scenario: None,
        }
    }
}

const DROPPED: &str = "an addon dropped the message";

/// A daemon with one `demo` agent, the given probes, an app, and a session `s1` on a started
/// adapter.
struct Setup {
    server: Handle,
    app: Link,
    adapter: Link,
    trace: Trace,
    next_id: u64,
}

impl Setup {
    async fn with(probes: &[&'static str]) -> Self {
        let trace = Trace::default();
        let (launched, mut adapters) = mpsc::unbounded_channel();
        let mut builder = Server::builder().agent(agent("demo", Some("demo"), launched));
        for name in probes {
            builder = builder.addon(Probe::new(name, &trace));
        }
        // Nearest the adapter in every test: an addon that does nothing changes nothing.
        let server = builder.addon(Bare).start();
        let (mut app, theirs) = Link::pair();
        server.connect(theirs);
        ask(&app, 1, "session/new", json!({"cwd": "/work"})).await;
        let mut adapter = started(&mut adapters).await;
        let new = next(&mut adapter).await;
        answer(&adapter, &new, json!({"sessionId": "s1"})).await;
        response(&mut app, 1).await;
        trace.lock().unwrap().clear();
        Self {
            server,
            app,
            adapter,
            trace,
            next_id: 10,
        }
    }

    /// Sends a prompt whose text is `word` and returns the request's id.
    async fn prompt(&mut self, word: &str) -> u64 {
        self.next_id += 1;
        ask(&self.app, self.next_id, "session/prompt", prompt(word)).await;
        self.next_id
    }

    /// Sends a prompt whose text is `word`, with something for the probe to ask the user.
    async fn prompt_about(&mut self, word: &str, session: &str, title: &str) -> u64 {
        let about = json!({"sessionId": session, "title": title});
        self.prompt_with(word, about).await
    }

    async fn prompt_with(&mut self, word: &str, about: Value) -> u64 {
        self.next_id += 1;
        let mut params = prompt(word);
        params["about"] = about;
        ask(&self.app, self.next_id, "session/prompt", params).await;
        self.next_id
    }

    /// An app tells a probe what to do with a message, held by it or named by `id`.
    async fn tell(&self, params: Value) {
        let message = json!({"jsonrpc": "2.0", "method": "_x/probe/release", "params": params});
        self.app.tx.send(message).await.unwrap();
    }

    /// The adapter's process ends: the daemon finds its connection closed.
    fn adapter_dies(&mut self) {
        self.adapter = Link::pair().0;
    }

    /// Waits until the daemon has handled everything the app sent so far. Returns what the
    /// app was sent meanwhile.
    async fn app_handled(&mut self) -> Vec<Value> {
        self.next_id += 1;
        let call = json!({"to": "a:me"});
        ask(&self.app, self.next_id, "_x/probe/echo", call).await;
        response(&mut self.app, self.next_id).await.1
    }

    /// Waits until the daemon has handled everything the adapter sent so far. Returns what
    /// the app was sent meanwhile.
    async fn adapter_handled(&mut self) -> Vec<Value> {
        update(&self.adapter, "s1", json!({"sessionUpdate": "marker"})).await;
        let mut before = Vec::new();
        loop {
            let message = next(&mut self.app).await;
            if message["params"]["update"]["sessionUpdate"] == "marker" {
                return before;
            }
            before.push(message);
        }
    }

    /// An app tells the probe `a` to end its hold.
    async fn release(&self, how: &str, content: Value) {
        let params = json!({"to": "a:me", "how": how, "content": content});
        let message = json!({"jsonrpc": "2.0", "method": "_x/probe/release", "params": params});
        self.app.tx.send(message).await.unwrap();
    }

    /// How ready the agent is, as apps are told.
    async fn readiness(&mut self) -> Value {
        self.next_id += 1;
        ask(&self.app, self.next_id, "_archipel/agents/list", json!({})).await;
        let (listed, _) = response(&mut self.app, self.next_id).await;
        listed["result"]["agents"][0]["readiness"].clone()
    }

    /// What the probes did since the last call.
    fn traced(&self) -> Vec<String> {
        std::mem::take(&mut *self.trace.lock().unwrap())
    }
}

fn prompt(word: &str) -> Value {
    json!({"sessionId": "s1", "prompt": [{"type": "text", "text": word}]})
}

/// The kinds of the session updates among `messages`.
fn kinds(messages: &[Value]) -> Vec<&str> {
    messages
        .iter()
        .filter_map(|message| message["params"]["update"]["sessionUpdate"].as_str())
        .collect()
}

/// The params of the first session update among `messages`.
fn first_update(messages: &[Value]) -> &Value {
    messages
        .iter()
        .find(|message| message["method"] == "session/update")
        .map_or(&Value::Null, |message| &message["params"])
}

fn chunk(text: &str) -> Value {
    json!({"sessionUpdate": "agent_message_chunk", "messageId": "m1", "content": {"type": "text", "text": text}})
}

/// The texts of the message chunks among `messages`.
fn texts(messages: &[Value]) -> Vec<&str> {
    messages
        .iter()
        .filter_map(|message| message["params"]["update"]["content"]["text"].as_str())
        .collect()
}

/// Reads until a message with this method, or a session update of this kind.
async fn until(link: &mut Link, wanted: &str) -> Value {
    loop {
        let message = next(link).await;
        if message["method"] == wanted || message["params"]["update"]["sessionUpdate"] == wanted {
            return message;
        }
    }
}

fn selected(option: &str) -> Value {
    json!({"outcome": {"outcome": "selected", "optionId": option}})
}

/// The next message that is not the daemon telling every app about a session's summary.
async fn next_of_session(app: &mut Link) -> Value {
    loop {
        let message = next(app).await;
        if message["method"] != "_archipel/sessions/updated" {
            return message;
        }
    }
}

async fn a_request_is_changed_refused_or_answered_before_it_reaches_the_adapter() {
    let mut t = Setup::with(&["a"]).await;

    // Changed: the adapter gets the addon's version.
    let id = t.prompt("a:change").await;
    let asked = next(&mut t.adapter).await;
    assert_eq!(asked["params"], prompt("changed"));
    answer(&t.adapter, &asked, json!({"stopReason": "end_turn"})).await;
    response(&mut t.app, id).await;

    // Refused: the app gets the addon's error, marked with its id.
    let id = t.prompt("a:refuse").await;
    let (refused, _) = response(&mut t.app, id).await;
    assert_eq!(
        refused["error"],
        json!({"code": -32000, "message": "not this one", "data": {"addon": "test.a"}})
    );

    // Answered: the app gets the addon's result as if the adapter had given it.
    let id = t.prompt("a:answer").await;
    let (answered, _) = response(&mut t.app, id).await;
    assert_eq!(
        answered["result"],
        json!({"stopReason": "end_turn", "by": "a"})
    );

    // The adapter saw neither of the two.
    let id = t.prompt("plain").await;
    let asked = next(&mut t.adapter).await;
    assert_eq!(asked["params"], prompt("plain"));
    answer(&t.adapter, &asked, json!({})).await;
    response(&mut t.app, id).await;
    t.server.shutdown().await;
}

async fn a_response_is_changed_on_its_way_back_and_names_its_request() {
    let mut t = Setup::with(&["a"]).await;

    // A result gains a field.
    let id = t.prompt("plain").await;
    let asked = next(&mut t.adapter).await;
    answer(&t.adapter, &asked, json!({"stopReason": "end_turn"})).await;
    let (changed, _) = response(&mut t.app, id).await;
    assert_eq!(
        changed["result"],
        json!({"stopReason": "end_turn", "via": ["a"]})
    );
    assert_eq!(
        t.traced(),
        ["a request session/prompt", "a response session/prompt"],
        "the response carried the id of the request the addon saw"
    );

    // An error becomes a result.
    let id = t.prompt("a:rescue").await;
    let asked = next(&mut t.adapter).await;
    let failure =
        json!({"jsonrpc": "2.0", "id": asked["id"], "error": {"code": -32603, "message": "boom"}});
    t.adapter.tx.send(failure).await.unwrap();
    let (rescued, _) = response(&mut t.app, id).await;
    assert_eq!(
        rescued["result"],
        json!({"stopReason": "end_turn", "rescued": true})
    );

    // A result becomes an error.
    let id = t.prompt("a:break").await;
    let asked = next(&mut t.adapter).await;
    answer(&t.adapter, &asked, json!({"stopReason": "end_turn"})).await;
    let (broken, _) = response(&mut t.app, id).await;
    assert_eq!(
        broken["error"],
        json!({"code": -32001, "message": "broken on the way back"})
    );
    t.server.shutdown().await;
}

async fn the_daemons_own_requests_pass_the_addons_too() {
    let trace = Trace::default();
    let (launched, mut adapters) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent("demo", Some("demo"), launched))
        .addon(Probe::new("a", &trace))
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);

    // `initialize`: the addon adds to what the daemon declares, and to what the adapter
    // advertises. An app is shown the adapter's capabilities as the addon left them.
    let hello = json!({"protocolVersion": 2, "info": {"name": "test"}});
    ask(&app, 1, "initialize", hello).await;
    let mut adapter = common::launched(&mut adapters).await;
    let asked = next(&mut adapter).await;
    assert_eq!(asked["method"], "initialize");
    assert_eq!(asked["params"]["capabilities"]["a"], json!(true));
    assert!(
        asked["params"]["capabilities"]["elicitation"].is_object(),
        "the daemon's own stay"
    );
    let advertised = json!({"protocolVersion": 2, "capabilities": {"session": {"fork": {}}},
        "info": {"name": "demo-acp", "version": "1.2.3"}});
    answer(&adapter, &asked, advertised).await;
    let (ready, _) = response(&mut app, 1).await;
    assert_eq!(
        ready["result"]["capabilities"],
        json!({"session": {"fork": {}}, "aSaw": true})
    );

    // From then on an addon knows which adapter it is talking to.
    ask(&app, 2, "session/new", json!({"cwd": "/work"})).await;
    let new = next(&mut adapter).await;
    assert_eq!(
        new["params"]["sees"],
        json!({"adapter": "demo-acp", "version": "1.2.3", "fork": {}, "os": std::env::consts::OS})
    );
    let options =
        json!([{"configId": "model", "type": "select", "currentValue": "small", "options": []}]);
    let created = json!({"sessionId": "s1", "configOptions": options});
    answer(&adapter, &new, created).await;
    response(&mut app, 2).await;

    // The `session/resume` that wakes a session after its adapter died, with the log to read.
    gone(adapter).await;
    ask(&app, 3, "session/prompt", prompt("plain")).await;
    let mut adapter = started(&mut adapters).await;
    let resume = next(&mut adapter).await;
    assert_eq!(resume["method"], "session/resume");
    assert_eq!(resume["params"]["logged"], options);
    assert_eq!(resume["params"]["from"], "Daemon", "who a request is from");
    server.shutdown().await;
}

async fn an_update_is_changed_or_dropped_before_the_log_and_the_apps_see_it() {
    let mut t = Setup::with(&["a"]).await;
    let id = t.prompt("plain").await;
    let asked = next(&mut t.adapter).await;
    update(&t.adapter, "s1", json!({"sessionUpdate": "noise"})).await;
    let chunk = json!({"sessionUpdate": "agent_message_chunk", "messageId": "m1", "content": {"type": "text", "text": "said"}});
    update(&t.adapter, "s1", chunk).await;
    answer(&t.adapter, &asked, json!({})).await;
    let (_, before) = response(&mut t.app, id).await;
    assert_eq!(
        kinds(&before),
        ["agent_message_chunk"],
        "the noise was dropped"
    );
    assert_eq!(first_update(&before)["update"]["content"]["text"], "said+a");

    // The log holds the changed update too: a second app that replays the session reads it.
    let (mut late, theirs) = Link::pair();
    t.server.connect(theirs);
    let attach = json!({"sessionId": "s1"});
    ask(&late, 1, "_archipel/session/attach", attach).await;
    response(&mut late, 1).await;
    let mut replayed = Vec::new();
    loop {
        let message = next(&mut late).await;
        match message["params"]["update"]["sessionUpdate"].as_str() {
            Some("replay_complete") => break,
            Some("agent_message_chunk") => {
                replayed.push(message["params"]["update"]["content"]["text"].clone());
            }
            kind => assert_ne!(kind, Some("noise")),
        }
    }
    assert_eq!(replayed, [json!("said+a")]);
    t.server.shutdown().await;
}

/// The adapter asks for an approval titled `title`, with JSON-RPC id 9.
async fn approval(adapter: &Link, title: &str) {
    let request = json!({"jsonrpc": "2.0", "id": 9, "method": "session/request_permission", "params": {
        "sessionId": "s1", "title": title,
        "subject": {"type": "tool_call", "toolCall": {"toolCallId": "t1", "title": title}}, "options": []}});
    adapter.tx.send(request).await.unwrap();
}

async fn a_request_of_the_adapter_is_changed_or_answered_in_the_users_place() {
    let mut t = Setup::with(&["a"]).await;

    // Changed: the app is asked the addon's version, and its answer goes back as usual.
    approval(&t.adapter, "rm -rf").await;
    let asked = next_of_session(&mut t.app).await;
    assert_eq!(asked["method"], "session/request_permission");
    assert_eq!(asked["params"]["seenBy"], "a");
    let reply = json!({"jsonrpc": "2.0", "id": asked["id"],
        "result": {"outcome": {"outcome": "selected", "optionId": "a:swap"}}});
    t.app.tx.send(reply).await.unwrap();
    // The answer is changed on its way to the adapter, and the log records what was sent.
    let got = next(&mut t.adapter).await;
    assert_eq!(got["id"], json!(9));
    assert_eq!(
        got["result"],
        json!({"outcome": {"outcome": "selected", "optionId": "swapped"}, "title": "rm -rf"})
    );
    let resolved = next_of_session(&mut t.app).await;
    assert_eq!(resolved["method"], "_archipel/request/resolved");
    assert_eq!(
        resolved["params"]["outcome"]["outcome"]["optionId"],
        "swapped"
    );
    assert_eq!(
        t.traced(),
        [
            "a agent_request session/request_permission",
            "a answer session/request_permission"
        ]
    );

    // Answered by the addon: the adapter has its answer at once, nobody has to act, and the
    // session's history shows the request and who answered it.
    approval(&t.adapter, "a:allow").await;
    let got = next(&mut t.adapter).await;
    assert_eq!(
        got["result"],
        json!({"outcome": {"outcome": "selected", "optionId": "allow"}})
    );
    let shown = next_of_session(&mut t.app).await;
    assert_eq!(shown["method"], "session/request_permission");
    let resolved = next_of_session(&mut t.app).await;
    assert_eq!(resolved["method"], "_archipel/request/resolved");
    assert_eq!(resolved["params"]["requestId"], shown["id"]);
    assert_eq!(resolved["params"]["resolvedBy"], "addon test.a");
    // An answer an app sends anyway is too late and goes nowhere.
    let late = json!({"jsonrpc": "2.0", "id": shown["id"], "result": {"outcome": {"outcome": "cancelled"}}});
    t.app.tx.send(late).await.unwrap();

    // Refused by the addon: the adapter gets the error.
    approval(&t.adapter, "a:deny").await;
    let got = next(&mut t.adapter).await;
    assert_eq!(
        got["error"],
        json!({"code": -32000, "message": "denied", "data": {"addon": "test.a"}})
    );
    next_of_session(&mut t.app).await;
    let resolved = next_of_session(&mut t.app).await;
    assert_eq!(resolved["params"]["outcome"]["message"], "denied");
    t.server.shutdown().await;
}

async fn a_notification_from_an_app_is_changed_or_dropped() {
    let mut t = Setup::with(&["a"]).await;
    let cancel = |word: &str| json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": "s1", "word": word}});
    t.app.tx.send(cancel("a:drop")).await.unwrap();
    t.app.tx.send(cancel("go")).await.unwrap();
    let got = next(&mut t.adapter).await;
    assert_eq!(got["method"], "session/cancel");
    assert_eq!(
        got["params"],
        json!({"sessionId": "s1", "word": "go", "a": true}),
        "the dropped one never came"
    );
    t.server.shutdown().await;
}

async fn an_addon_makes_requests_of_its_own_and_gets_the_answers() {
    let mut t = Setup::with(&["a"]).await;

    // Its request goes out before the message it was looking at moves on.
    let id = t.prompt("a:call").await;
    let ping = next(&mut t.adapter).await;
    assert_eq!(ping["method"], "probe/ping");
    assert_eq!(ping["params"], json!({"from": "a"}));
    let asked = next(&mut t.adapter).await;
    assert_eq!(asked["method"], "session/prompt");
    answer(&t.adapter, &ping, json!({"pong": 1})).await;
    answer(&t.adapter, &asked, json!({})).await;
    response(&mut t.app, id).await;
    assert_eq!(
        t.traced(),
        [
            "a request session/prompt",
            "a reply ping {\"pong\":1}",
            "a response session/prompt"
        ],
        "its own request and the answer to it do not pass its own hooks"
    );

    // If the adapter stops before answering, the addon is told.
    let id = t.prompt("a:call").await;
    next(&mut t.adapter).await;
    next(&mut t.adapter).await;
    t.adapter_dies();
    let (failed, _) = response(&mut t.app, id).await;
    assert!(failed["error"].is_object());
    // The app is answered before the addon is told, in the same step of the daemon's: wait
    // for that step to be over.
    t.app_handled().await;
    assert!(
        t.traced()
            .contains(&"a reply ping error: the agent process stopped".to_owned()),
        "the addon's call was failed"
    );
    t.server.shutdown().await;
}

async fn a_held_request_waits_for_the_addon_while_others_go_on() {
    let mut t = Setup::with(&["a"]).await;

    // Held: only the addon's own request reaches the adapter.
    let held = t.prompt("a:hold").await;
    let prepare = next(&mut t.adapter).await;
    assert_eq!(prepare["method"], "probe/prepare");
    // Another request is not kept waiting behind it.
    let other = t.prompt("plain").await;
    let asked = next(&mut t.adapter).await;
    assert_eq!(asked["params"], prompt("plain"));
    answer(&t.adapter, &asked, json!({})).await;
    response(&mut t.app, other).await;
    // Released with other params once the addon has its answer.
    answer(&t.adapter, &prepare, json!({"text": "prepared"})).await;
    let asked = next(&mut t.adapter).await;
    assert_eq!(asked["params"], prompt("prepared"));
    answer(&t.adapter, &asked, json!({"stopReason": "end_turn"})).await;
    let (done, _) = response(&mut t.app, held).await;
    assert_eq!(done["result"]["stopReason"], "end_turn");

    // Released with a refusal: the request never reaches the adapter.
    let held = t.prompt("a:hold-refuse").await;
    let prepare = next(&mut t.adapter).await;
    answer(&t.adapter, &prepare, json!({})).await;
    let (refused, _) = response(&mut t.app, held).await;
    assert_eq!(refused["error"]["message"], "could not prepare");
    assert_eq!(refused["error"]["data"], json!({"addon": "test.a"}));

    // Still held when the adapter stops: whoever asked is told, as for any open request.
    let held = t.prompt("a:hold-forever").await;
    let seen = t.prompt("plain").await;
    next(&mut t.adapter).await;
    t.adapter_dies();
    let mut failures = 0;
    while failures < 2 {
        let message = next(&mut t.app).await;
        if message["id"] == json!(held) || message["id"] == json!(seen) {
            assert_eq!(message["error"]["message"], "the agent process stopped");
            failures += 1;
        }
    }
    t.server.shutdown().await;
}

async fn an_addon_adds_updates_of_its_own_to_a_session() {
    let mut t = Setup::with(&["a"]).await;
    let id = t.prompt("a:append").await;
    let asked = next(&mut t.adapter).await;
    answer(&t.adapter, &asked, json!({})).await;
    let (_, before) = response(&mut t.app, id).await;
    assert_eq!(
        kinds(&before),
        ["x.probe.note"],
        "the one for an unknown session was dropped"
    );
    let note = first_update(&before);
    assert_eq!(note["update"]["by"], "a");
    assert_eq!(
        note["update"]["_meta"]["archipel"],
        json!({"origin": "addon", "addon": "test.a"})
    );
    assert!(
        note["_meta"]["archipel"]["seq"].is_u64(),
        "it has a place in the log"
    );
    assert!(
        !t.traced().contains(&"a update x.probe.note".to_owned()),
        "an addon is not shown its own update"
    );
    t.server.shutdown().await;
}

async fn an_addon_serves_methods_of_its_own() {
    let mut t = Setup::with(&["a"]).await;

    let call = json!({"to": "a:me", "n": 1});
    ask(&t.app, 20, "_x/probe/echo", call.clone()).await;
    let (echoed, _) = response(&mut t.app, 20).await;
    assert_eq!(echoed["result"], call);

    ask(&t.app, 21, "_x/probe/no", json!({"to": "a:me"})).await;
    let (refused, _) = response(&mut t.app, 21).await;
    assert_eq!(
        refused["error"],
        json!({"code": -32000, "message": "no", "data": {"addon": "test.a"}})
    );

    // It may need the adapter first: it holds the call and answers when it can.
    let call = json!({"to": "a:me", "sessionId": "s1"});
    ask(&t.app, 22, "_x/probe/slow", call).await;
    let prepare = next(&mut t.adapter).await;
    assert_eq!(prepare["method"], "probe/prepare");
    answer(&t.adapter, &prepare, json!({"ready": true})).await;
    let (slow, _) = response(&mut t.app, 22).await;
    assert_eq!(slow["result"], json!({"ready": true}));

    // A method no addon takes is an extension's, as before.
    ask(&t.app, 23, "_x/probe/echo", json!({"to": "nobody"})).await;
    let (unserved, _) = response(&mut t.app, 23).await;
    assert_eq!(
        unserved["error"]["message"],
        "no extension serves this method"
    );

    // An observer may not call them.
    let (mut observer, theirs) = Link::pair();
    t.server.connect_as(theirs, archipel_server::Scope::Observe);
    ask(&observer, 1, "_x/probe/echo", json!({"to": "a:me"})).await;
    let (forbidden, _) = response(&mut observer, 1).await;
    assert_eq!(forbidden["error"]["code"], -32003);
    t.server.shutdown().await;
}

async fn addons_are_layers_with_the_first_added_nearest_the_app() {
    let mut t = Setup::with(&["a", "b"]).await;

    // Towards the adapter a then b; towards the app b then a.
    let id = t.prompt("plain").await;
    let asked = next(&mut t.adapter).await;
    let chunk = json!({"sessionUpdate": "agent_message_chunk", "messageId": "m1", "content": {"type": "text", "text": "said"}});
    update(&t.adapter, "s1", chunk).await;
    answer(&t.adapter, &asked, json!({})).await;
    let (done, before) = response(&mut t.app, id).await;
    assert_eq!(done["result"]["via"], json!(["b", "a"]));
    assert_eq!(
        first_update(&before)["update"]["content"]["text"],
        "said+b+a"
    );
    assert_eq!(
        t.traced(),
        [
            "a request session/prompt",
            "b request session/prompt",
            "b update agent_message_chunk",
            "a update agent_message_chunk",
            "b response session/prompt",
            "a response session/prompt",
        ]
    );

    // A notification towards the adapter takes the same order as a request.
    let cancel =
        json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": "s1"}});
    t.app.tx.send(cancel).await.unwrap();
    assert_eq!(
        next(&mut t.adapter).await["params"],
        json!({"sessionId": "s1", "a": true, "b": true})
    );
    assert_eq!(
        t.traced(),
        [
            "a notification session/cancel",
            "b notification session/cancel"
        ]
    );

    // The outer layer answers: the inner one and the adapter see nothing.
    let id = t.prompt("a:answer").await;
    response(&mut t.app, id).await;
    assert_eq!(t.traced(), ["a request session/prompt"]);

    // The inner layer answers: the outer one sees the response as if the adapter had sent it.
    let id = t.prompt("b:answer").await;
    let (done, _) = response(&mut t.app, id).await;
    assert_eq!(
        done["result"],
        json!({"stopReason": "end_turn", "by": "b", "via": ["a"]})
    );
    assert_eq!(
        t.traced(),
        [
            "a request session/prompt",
            "b request session/prompt",
            "a response session/prompt"
        ]
    );

    // The outer layer's own request passes the inner layer, there and back, and not itself.
    let id = t.prompt("a:call").await;
    let ping = next(&mut t.adapter).await;
    assert_eq!(ping["params"]["seenFrom"], "Addon(\"test.a\")");
    let asked = next(&mut t.adapter).await;
    answer(&t.adapter, &ping, json!({})).await;
    answer(&t.adapter, &asked, json!({})).await;
    response(&mut t.app, id).await;
    assert_eq!(
        t.traced(),
        [
            "a request session/prompt",
            "b request probe/ping",
            "b request session/prompt",
            "b response probe/ping",
            "a reply ping {}",
            "b response session/prompt",
            "a response session/prompt",
        ]
    );

    // The inner layer's own request is seen by nobody else. Its own update passes the outer
    // layer on its way to the app.
    let id = t.prompt("b:call").await;
    let ping = next(&mut t.adapter).await;
    let asked = next(&mut t.adapter).await;
    answer(&t.adapter, &ping, json!({})).await;
    answer(&t.adapter, &asked, json!({})).await;
    response(&mut t.app, id).await;
    assert!(
        !t.traced()
            .iter()
            .any(|line| line.starts_with("a ") && line.contains("probe/ping"))
    );
    let id = t.prompt("b:append").await;
    let asked = next(&mut t.adapter).await;
    answer(&t.adapter, &asked, json!({})).await;
    response(&mut t.app, id).await;
    let traced = t.traced();
    assert!(
        traced.contains(&"a update x.probe.note".to_owned()),
        "{traced:?}"
    );
    assert!(
        !traced.contains(&"b update x.probe.note".to_owned()),
        "{traced:?}"
    );

    // A request of the adapter: b is nearer the adapter and sees it first. When a answers it
    // in the user's place, b sees that answer on its way to the adapter.
    approval(&t.adapter, "rm").await;
    assert_eq!(next_of_session(&mut t.app).await["params"]["seenBy"], "ba");
    t.traced();
    approval(&t.adapter, "a:allow").await;
    let got = next(&mut t.adapter).await;
    assert_eq!(got["result"]["title"], "a:allow", "b's answer hook ran");
    assert_eq!(
        t.traced(),
        [
            "b agent_request session/request_permission",
            "a agent_request session/request_permission",
            "b answer session/request_permission",
        ]
    );
    t.server.shutdown().await;
}

async fn an_addon_is_only_shown_the_agents_it_applies_to() {
    let trace = Trace::default();
    let (launched, mut adapters) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent("plain", None, launched))
        .addon(Probe::new("a", &trace))
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);

    ask(&app, 1, "session/new", json!({"cwd": "/work"})).await;
    let mut adapter = started(&mut adapters).await;
    let new = next(&mut adapter).await;
    assert_eq!(new["params"], json!({"cwd": "/work"}), "unchanged");
    answer(&adapter, &new, json!({"sessionId": "s1"})).await;
    response(&mut app, 1).await;
    ask(&app, 2, "session/prompt", prompt("a:refuse")).await;
    let asked = next(&mut adapter).await;
    assert_eq!(asked["method"], "session/prompt", "not refused");
    update(&adapter, "s1", json!({"sessionUpdate": "noise"})).await;
    answer(&adapter, &asked, json!({"stopReason": "end_turn"})).await;
    let (done, before) = response(&mut app, 2).await;
    assert_eq!(
        done["result"],
        json!({"stopReason": "end_turn"}),
        "unchanged"
    );
    assert_eq!(kinds(&before), ["noise"], "not dropped");
    assert_eq!(*trace.lock().unwrap(), Vec::<String>::new());
    server.shutdown().await;
}

async fn a_response_is_held_and_released() {
    let mut t = Setup::with(&["a"]).await;

    // Held: the adapter has answered and the app has nothing, while another request is
    // answered as usual.
    let held = t.prompt("a:hold-response").await;
    let asked = next(&mut t.adapter).await;
    answer(&t.adapter, &asked, json!({"stopReason": "end_turn"})).await;
    let other = t.prompt("plain").await;
    let asked = next(&mut t.adapter).await;
    answer(&t.adapter, &asked, json!({})).await;
    let (_, before) = response(&mut t.app, other).await;
    assert!(before.iter().all(|message| message["id"] != json!(held)));
    // Released as it is.
    t.release("pass", Value::Null).await;
    let (done, _) = response(&mut t.app, held).await;
    assert_eq!(done["result"], json!({"stopReason": "end_turn"}));

    // Released with another result, with an error, or dropped: whoever asked is answered.
    let ends = [
        ("with", json!({"result": {"stopReason": "late"}})),
        (
            "refuse",
            json!({"error": {"code": -32000, "message": "released as refused", "data": {"addon": "test.a"}}}),
        ),
        (
            "discard",
            json!({"error": {"code": -32603, "message": "an addon dropped the message", "data": {"addon": "test.a"}}}),
        ),
    ];
    for (how, expected) in ends {
        let held = t.prompt("a:hold-response").await;
        let asked = next(&mut t.adapter).await;
        answer(&t.adapter, &asked, json!({"stopReason": "end_turn"})).await;
        t.adapter_handled().await;
        t.release(how, json!({"stopReason": "late"})).await;
        let (done, _) = response(&mut t.app, held).await;
        for part in ["result", "error"] {
            assert_eq!(done[part], expected[part], "{how}");
        }
    }

    // Still held when the adapter stops: it fails like an open request.
    let held = t.prompt("a:hold-response").await;
    let asked = next(&mut t.adapter).await;
    answer(&t.adapter, &asked, json!({})).await;
    t.adapter_handled().await;
    t.adapter_dies();
    let (failed, _) = response(&mut t.app, held).await;
    assert_eq!(failed["error"]["message"], "the agent process stopped");
    t.server.shutdown().await;
}

async fn an_update_is_held_and_released_or_discarded() {
    let mut t = Setup::with(&["a"]).await;

    // Held: what comes after it goes on.
    update(&t.adapter, "s1", chunk("a:hold")).await;
    update(&t.adapter, "s1", chunk("next")).await;
    let before = t.adapter_handled().await;
    assert_eq!(texts(&before), ["next+a"]);
    // Released: it is logged now, so after the one that overtook it.
    t.release("pass", Value::Null).await;
    let late = until(&mut t.app, "agent_message_chunk").await;
    assert_eq!(late["params"]["update"]["content"]["text"], "a:hold");
    assert!(
        late["params"]["_meta"]["archipel"]["seq"].as_u64()
            > before[0]["params"]["_meta"]["archipel"]["seq"].as_u64()
    );

    // Released with another body.
    update(&t.adapter, "s1", chunk("a:hold")).await;
    t.adapter_handled().await;
    t.release("with", chunk("replaced")).await;
    let late = until(&mut t.app, "agent_message_chunk").await;
    assert_eq!(late["params"]["update"]["content"]["text"], "replaced");

    // Discarded: it never arrives.
    update(&t.adapter, "s1", chunk("a:hold")).await;
    t.adapter_handled().await;
    t.release("discard", Value::Null).await;
    t.release("pass", Value::Null).await; // nothing is held any more
    let mut seen = t.app_handled().await;
    update(&t.adapter, "s1", chunk("after")).await;
    seen.extend(t.adapter_handled().await);
    assert_eq!(texts(&seen), ["after+a"]);
    t.server.shutdown().await;
}

async fn a_notification_is_held_and_one_for_the_addons_stays_with_them() {
    let mut t = Setup::with(&["a"]).await;
    let cancel = |word: &str| json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": "s1", "word": word}});
    t.app.tx.send(cancel("a:hold")).await.unwrap();
    t.app.tx.send(cancel("go")).await.unwrap();
    assert_eq!(next(&mut t.adapter).await["params"]["word"], "go");
    // The release is itself a notification under `_x/`: the addon gets it, the adapter does
    // not. So the next thing the adapter receives is the held one.
    t.release("pass", Value::Null).await;
    let late = next(&mut t.adapter).await;
    assert_eq!(late["method"], "session/cancel");
    assert_eq!(late["params"], json!({"sessionId": "s1", "word": "a:hold"}));
    assert!(
        t.traced()
            .contains(&"a notification _x/probe/release".to_owned())
    );
    t.server.shutdown().await;
}

async fn a_request_of_the_adapter_and_its_answer_are_held() {
    let mut t = Setup::with(&["a"]).await;

    // The request is held: it is neither logged nor shown.
    approval(&t.adapter, "a:hold").await;
    let before = t.adapter_handled().await;
    assert!(
        before
            .iter()
            .all(|message| message["method"] != "session/request_permission")
    );
    // Released: the app is asked, and answers as usual.
    t.release("pass", Value::Null).await;
    let shown = until(&mut t.app, "session/request_permission").await;
    let reply = json!({"jsonrpc": "2.0", "id": shown["id"], "result": selected("yes")});
    t.app.tx.send(reply).await.unwrap();
    assert_eq!(
        next(&mut t.adapter).await["result"]["outcome"]["optionId"],
        "yes"
    );

    // Released with an answer: the adapter has it, and the log says who gave it.
    approval(&t.adapter, "a:hold").await;
    t.adapter_handled().await;
    t.release("answer", selected("allow")).await;
    assert_eq!(next(&mut t.adapter).await["result"], selected("allow"));
    let shown = until(&mut t.app, "session/request_permission").await;
    let resolved = until(&mut t.app, "_archipel/request/resolved").await;
    assert_eq!(resolved["params"]["requestId"], shown["id"]);
    assert_eq!(resolved["params"]["resolvedBy"], "addon test.a");

    // The user's answer is held: the adapter waits, and a second answer does not count.
    approval(&t.adapter, "rm").await;
    let shown = until(&mut t.app, "session/request_permission").await;
    for option in ["a:hold", "too-late"] {
        let reply = json!({"jsonrpc": "2.0", "id": shown["id"], "result": selected(option)});
        t.app.tx.send(reply).await.unwrap();
    }
    let before = t.app_handled().await;
    assert!(
        before
            .iter()
            .all(|message| message["method"] != "_archipel/request/resolved"),
        "not resolved while the answer is held"
    );
    // An app that opens the session meanwhile is shown the request as it is, without an
    // end: the held answer may still be handed over, so it is not told of a cancellation.
    let (mut other, theirs) = Link::pair();
    t.server.connect(theirs);
    let attach = json!({"sessionId": "s1"});
    ask(&other, 1, "_archipel/session/attach", attach).await;
    let mut about = Vec::new();
    loop {
        let message = next(&mut other).await;
        if message["params"]["update"]["sessionUpdate"] == "replay_complete" {
            break;
        }
        if message["id"] == shown["id"] || message["params"]["requestId"] == shown["id"] {
            about.push(message);
        }
    }
    assert_eq!(about.len(), 1, "{about:?}");
    assert_eq!(about[0]["method"], "session/request_permission");
    t.release("pass", Value::Null).await;
    assert_eq!(next(&mut t.adapter).await["result"], selected("a:hold"));
    let resolved = until(&mut t.app, "_archipel/request/resolved").await;
    assert_eq!(resolved["params"]["outcome"], selected("a:hold"));

    // An answer still held when the adapter stops is recorded as cancelled.
    approval(&t.adapter, "rm").await;
    let shown = until(&mut t.app, "session/request_permission").await;
    let reply = json!({"jsonrpc": "2.0", "id": shown["id"], "result": selected("a:hold")});
    t.app.tx.send(reply).await.unwrap();
    t.app_handled().await;
    t.adapter_dies();
    let resolved = until(&mut t.app, "_archipel/request/resolved").await;
    assert_eq!(resolved["params"]["requestId"], shown["id"]);
    assert_eq!(resolved["params"]["resolvedBy"], "daemon");
    assert_eq!(
        resolved["params"]["outcome"]["outcome"]["outcome"],
        "cancelled"
    );
    t.server.shutdown().await;
}

async fn an_addon_sends_notifications_of_its_own_both_ways() {
    let mut t = Setup::with(&["a", "b"]).await;

    // To the adapter: it passes the layers nearer the adapter, and goes out before the
    // message the addon was looking at.
    let id = t.prompt("a:notify").await;
    let cancel = next(&mut t.adapter).await;
    assert_eq!(cancel["method"], "session/cancel");
    assert_eq!(cancel["params"], json!({"sessionId": "s1", "b": true}));
    let asked = next(&mut t.adapter).await;
    answer(&t.adapter, &asked, json!({})).await;
    response(&mut t.app, id).await;
    let traced = t.traced();
    assert!(traced.contains(&"b notification session/cancel".to_owned()));
    assert!(!traced.contains(&"a notification session/cancel".to_owned()));
    let id = t.prompt("b:notify").await;
    assert_eq!(
        next(&mut t.adapter).await["params"],
        json!({"sessionId": "s1"}),
        "the innermost layer's passes nobody"
    );
    let asked = next(&mut t.adapter).await;
    answer(&t.adapter, &asked, json!({})).await;
    response(&mut t.app, id).await;
    t.traced();

    // To the apps: one that names a session goes to the apps attached to it, one that does
    // not goes to every app. Neither is logged.
    let (mut other, theirs) = Link::pair();
    t.server.connect(theirs);
    let id = t.prompt("b:announce").await;
    let asked = next(&mut t.adapter).await;
    answer(&t.adapter, &asked, json!({})).await;
    let (_, before) = response(&mut t.app, id).await;
    let hellos: Vec<&Value> = before
        .iter()
        .filter(|message| message["method"] == "_x/probe/hello")
        .map(|message| &message["params"])
        .collect();
    assert_eq!(
        hellos,
        [&json!({"sessionId": "s1"}), &json!({"everybody": true})]
    );
    assert_eq!(
        until(&mut other, "_x/probe/hello").await["params"],
        json!({"everybody": true}),
        "the app that is not attached got only this one"
    );
    assert!(
        t.traced()
            .contains(&"a agent_notification _x/probe/hello from Addon(\"test.b\")".to_owned()),
        "the layer nearer the app saw it"
    );
    t.server.shutdown().await;
}

async fn an_adapters_other_notifications_are_shown_to_addons() {
    let mut t = Setup::with(&["a"]).await;
    let notify =
        |method: &str, params: Value| json!({"jsonrpc": "2.0", "method": method, "params": params});

    // The daemon passes none of them to apps, with or without addons.
    let status = notify("demo/status", json!({"word": "plain"}));
    t.adapter.tx.send(status).await.unwrap();
    let before = t.adapter_handled().await;
    assert!(
        before
            .iter()
            .all(|message| message["method"] != "demo/status")
    );
    assert!(
        t.traced()
            .contains(&"a agent_notification demo/status from Adapter".to_owned())
    );
    // An addon that wants apps to have one sends its own.
    let status = notify("demo/status", json!({"word": "a:forward", "n": 1}));
    t.adapter.tx.send(status).await.unwrap();
    assert_eq!(
        until(&mut t.app, "_x/probe/status").await["params"],
        json!({"word": "a:forward", "n": 1})
    );

    // The one the daemon reads itself, the login state, reaches it as the addons left it.
    assert_eq!(t.readiness().await, "ready");
    let auth = |state: &str, word: &str| {
        notify("auth/status_update", json!({"state": state, "word": word}))
    };
    t.adapter
        .tx
        .send(auth("unauthenticated", "a:drop"))
        .await
        .unwrap();
    t.adapter_handled().await;
    assert_eq!(t.readiness().await, "ready", "dropped");
    t.adapter
        .tx
        .send(auth("authenticated", "a:change"))
        .await
        .unwrap();
    t.adapter_handled().await;
    assert_eq!(t.readiness().await, "needs_login", "changed");
    t.adapter
        .tx
        .send(auth("authenticated", "a:hold"))
        .await
        .unwrap();
    t.adapter_handled().await;
    assert_eq!(t.readiness().await, "needs_login", "held");
    t.release("pass", Value::Null).await;
    t.app_handled().await;
    assert_eq!(t.readiness().await, "ready", "released");
    t.server.shutdown().await;
}

async fn an_addon_takes_back_a_question_nobody_answered() {
    let mut t = Setup::with(&["a", "b"]).await;
    let id = t.prompt_about("b:ask", "s1", "delete?").await;
    let asked = next(&mut t.adapter).await;
    let shown = until(&mut t.app, "session/request_permission").await;
    answer(&t.adapter, &asked, json!({})).await;
    response(&mut t.app, id).await;

    // Only the addon that asked can take it back.
    let id = t.prompt("a:withdraw-all").await;
    let asked = next(&mut t.adapter).await;
    answer(&t.adapter, &asked, json!({})).await;
    let (_, before) = response(&mut t.app, id).await;
    assert!(before.is_empty(), "{before:?}");

    // The log says it was cancelled and by whom, which tells the apps it is over.
    let id = t.prompt("b:withdraw").await;
    let asked = next(&mut t.adapter).await;
    let resolved = until(&mut t.app, "_archipel/request/resolved").await;
    assert_eq!(resolved["params"]["requestId"], shown["id"]);
    assert_eq!(resolved["params"]["resolvedBy"], "addon test.b");
    assert_eq!(
        resolved["params"]["outcome"],
        json!({"outcome": {"outcome": "cancelled"}})
    );
    answer(&t.adapter, &asked, json!({})).await;
    response(&mut t.app, id).await;

    // An answer that comes after that counts for nothing, and the addon hears of neither.
    let late = json!({"jsonrpc": "2.0", "id": shown["id"], "result": selected("yes")});
    t.app.tx.send(late).await.unwrap();
    let after = t.app_handled().await;
    assert!(after.is_empty(), "{after:?}");
    let traced = t.traced();
    assert!(
        !traced.iter().any(|line| line.starts_with("b reply ask")),
        "{traced:?}"
    );

    // Taking back twice, or with nothing asked, does nothing.
    let id = t.prompt("b:withdraw").await;
    let asked = next(&mut t.adapter).await;
    answer(&t.adapter, &asked, json!({})).await;
    let (_, before) = response(&mut t.app, id).await;
    assert!(before.is_empty(), "{before:?}");
    t.server.shutdown().await;
}

async fn a_subagent_an_addon_announces_is_a_session_it_can_add_to() {
    let mut t = Setup::with(&["a"]).await;
    let id = t.prompt("a:subagent").await;
    let asked = next(&mut t.adapter).await;
    answer(&t.adapter, &asked, json!({})).await;
    let (_, before) = response(&mut t.app, id).await;
    assert_eq!(kinds(&before), ["subagent_update", "x.probe.note"]);
    let sessions: Vec<&Value> = before
        .iter()
        .filter(|message| message["params"]["update"].is_object())
        .map(|message| &message["params"]["sessionId"])
        .collect();
    assert_eq!(
        sessions,
        ["s1", "helper-1"],
        "the note is in the subagent's session, which the app follows with its parent"
    );
    t.server.shutdown().await;
}

async fn an_addon_asks_the_user_and_gets_the_answer() {
    let mut t = Setup::with(&["a", "b"]).await;
    let replied = |traced: &[String], with: &str| {
        traced
            .iter()
            .any(|line| line.starts_with("b reply ask") && line.contains(with))
    };

    // The request is logged and shown like an adapter's, marked as the addon's. The adapter
    // sees neither the request nor the answer: the next thing it gets is the prompt.
    let id = t.prompt_about("b:ask", "s1", "delete?").await;
    let asked = next(&mut t.adapter).await;
    assert_eq!(asked["method"], "session/prompt");
    let shown = until(&mut t.app, "session/request_permission").await;
    assert_eq!(shown["params"]["title"], "delete?");
    assert_eq!(
        shown["params"]["seenBy"], "a",
        "the layer nearer the app saw it"
    );
    let mark = &shown["params"]["_meta"]["archipel"];
    assert_eq!(mark["origin"], "addon");
    assert_eq!(mark["addon"], "test.b");
    assert!(mark["seq"].is_u64(), "it has a place in the log");
    let reply = json!({"jsonrpc": "2.0", "id": shown["id"], "result": selected("yes")});
    t.app.tx.send(reply).await.unwrap();
    let resolved = until(&mut t.app, "_archipel/request/resolved").await;
    assert_eq!(resolved["params"]["requestId"], shown["id"]);
    answer(&t.adapter, &asked, json!({})).await;
    response(&mut t.app, id).await;
    let traced = t.traced();
    assert!(replied(&traced, "\"yes\""), "{traced:?}");
    assert!(
        traced.contains(&"a answer session/request_permission".to_owned()),
        "the answer passed the layer nearer the app on its way back"
    );
    assert!(
        !traced
            .iter()
            .any(|line| line == "b agent_request session/request_permission"
                || line == "b answer session/request_permission"),
        "an addon is not shown its own request or the answer to it: {traced:?}"
    );

    // A layer nearer the app may answer in the user's place.
    let id = t.prompt_about("b:ask", "s1", "a:allow").await;
    let asked = next(&mut t.adapter).await;
    let shown = until(&mut t.app, "session/request_permission").await;
    let resolved = until(&mut t.app, "_archipel/request/resolved").await;
    assert_eq!(resolved["params"]["requestId"], shown["id"]);
    assert_eq!(resolved["params"]["resolvedBy"], "addon test.a");
    answer(&t.adapter, &asked, json!({})).await;
    response(&mut t.app, id).await;
    assert!(replied(&t.traced(), "\"allow\""));

    // For a session the daemon does not know, the addon is told at once.
    let id = t.prompt_about("b:ask", "no-such-session", "?").await;
    let asked = next(&mut t.adapter).await;
    answer(&t.adapter, &asked, json!({})).await;
    response(&mut t.app, id).await;
    assert!(replied(
        &t.traced(),
        "error: the request names no session the daemon knows"
    ));

    // Still unanswered when the session's adapter stops: cancelled, as an adapter's would be.
    t.prompt_about("b:ask", "s1", "wait").await;
    next(&mut t.adapter).await;
    let shown = until(&mut t.app, "session/request_permission").await;
    t.adapter_dies();
    let resolved = until(&mut t.app, "_archipel/request/resolved").await;
    assert_eq!(resolved["params"]["requestId"], shown["id"]);
    assert_eq!(resolved["params"]["resolvedBy"], "daemon");
    t.app_handled().await;
    assert!(replied(&t.traced(), "cancelled"));
    t.server.shutdown().await;
}

async fn an_addon_is_woken_after_a_time_and_told_when_the_adapter_stops() {
    let mut t = Setup::with(&["a"]).await;

    // A timer: here the addon adds an update when it runs.
    let id = t.prompt("a:wake").await;
    let asked = next(&mut t.adapter).await;
    answer(&t.adapter, &asked, json!({})).await;
    let (_, before) = response(&mut t.app, id).await;
    // The timer is a millisecond long: it may have run before the adapter's answer came.
    if !kinds(&before).contains(&"x.probe.woke") {
        until(&mut t.app, "x.probe.woke").await;
    }
    assert!(t.traced().contains(&"a timer".to_owned()));

    // A time limit on a hold, which the daemon itself does not have.
    let id = t.prompt("a:hold-limit").await;
    let (refused, _) = response(&mut t.app, id).await;
    assert_eq!(refused["error"]["message"], "took too long");

    // The adapter stops: after everything that waited on it has failed, the addon is told.
    let id = t.prompt("a:call").await;
    next(&mut t.adapter).await;
    next(&mut t.adapter).await;
    t.adapter_dies();
    response(&mut t.app, id).await;
    t.app_handled().await;
    let traced = t.traced();
    let position = |line: &str| traced.iter().position(|traced| traced == line);
    let failed = position("a reply ping error: the agent process stopped");
    let stopped = position("a stopped demo: the agent process stopped");
    assert!(failed.is_some() && failed < stopped, "{traced:?}");
    t.server.shutdown().await;
}

async fn an_addon_reads_the_log_and_who_a_message_is_from() {
    let mut t = Setup::with(&["a"]).await;
    update(&t.adapter, "s1", chunk("said")).await;
    t.adapter_handled().await;
    t.prompt("a:read").await;
    let asked = next(&mut t.adapter).await;
    assert_eq!(
        asked["params"]["read"],
        json!({
            "from": "App { name: None }",
            "kinds": ["agent_message_chunk", "marker"],
            "agent": "demo",
            "cwd": "/work",
            "unknown": true,
        })
    );
    t.server.shutdown().await;
}

async fn a_held_method_call_is_answered_passed_on_or_dropped() {
    let mut t = Setup::with(&["a"]).await;
    let ends = [
        ("answer", json!({"result": {"ok": 1}})),
        // Passed on: the next addon may take it, then the extension of its namespace.
        (
            "pass",
            json!({"error": {"code": -32601, "message": "no extension serves this method"}}),
        ),
        (
            "discard",
            json!({"error": {"code": -32603, "message": "an addon dropped the message", "data": {"addon": "test.a"}}}),
        ),
    ];
    for (id, (how, expected)) in (30..).zip(ends) {
        ask(&t.app, id, "_x/probe/later", json!({"to": "a:me"})).await;
        t.release(how, json!({"ok": 1})).await;
        let (done, _) = response(&mut t.app, id).await;
        for part in ["result", "error"] {
            assert_eq!(done[part], expected[part], "{how}");
        }
    }
    t.server.shutdown().await;
}

async fn only_the_addon_that_holds_a_message_ends_the_hold() {
    let mut t = Setup::with(&["a", "b"]).await;
    let id = t.prompt("a:hold-forever").await;
    ask(&t.app, 50, "_x/probe/held", json!({"to": "a:me"})).await;
    let (held, _) = response(&mut t.app, 50).await;
    let held = held["result"]["id"].as_u64().expect("a holds the request");

    // Another addon cannot release it, releasing as "hold" changes nothing, and releasing
    // what nobody holds does nothing.
    t.tell(json!({"to": "b:me", "id": held, "how": "pass"}))
        .await;
    t.tell(json!({"to": "b:me", "id": held, "how": "discard"}))
        .await;
    t.tell(json!({"to": "a:me", "how": "hold"})).await;
    t.tell(json!({"to": "a:me", "id": 999_999, "how": "pass"}))
        .await;
    let before = t.app_handled().await;
    assert!(
        before.iter().all(|message| message["id"] != json!(id)),
        "not answered"
    );
    assert!(
        t.adapter.rx.try_recv().is_err(),
        "and not sent on: the adapter has nothing"
    );
    // Its holder can.
    t.release("pass", Value::Null).await;
    let asked = next(&mut t.adapter).await;
    assert_eq!(asked["params"], prompt("a:hold-forever"));
    answer(&t.adapter, &asked, json!({})).await;
    response(&mut t.app, id).await;

    // Dropped by its holder: whoever asked is told, since a request cannot just vanish.
    let id = t.prompt("a:hold-forever").await;
    t.release("discard", Value::Null).await;
    let (dropped, _) = response(&mut t.app, id).await;
    assert_eq!(dropped["error"]["message"], DROPPED);
    assert_eq!(dropped["error"]["data"], json!({"addon": "test.a"}));
    t.server.shutdown().await;
}

async fn a_held_method_call_goes_on_with_other_params() {
    let mut t = Setup::with(&["a", "b"]).await;
    ask(&t.app, 60, "_x/probe/later", json!({"to": "a:me"})).await;
    // Released with params that make it the next addon's.
    let handed_on = json!({"to": "b:me", "then": "echo"});
    t.release("with", handed_on.clone()).await;
    let (done, _) = response(&mut t.app, 60).await;
    assert_eq!(done["result"], handed_on);
    t.server.shutdown().await;
}

async fn a_held_request_of_the_user_is_changed_dropped_or_ends_with_the_adapter() {
    let mut t = Setup::with(&["a", "b"]).await;

    // Released with other params: that is what the app is asked.
    approval(&t.adapter, "a:hold").await;
    t.adapter_handled().await;
    let other = json!({"sessionId": "s1", "title": "retitled", "options": []});
    t.release("with", other).await;
    let shown = until(&mut t.app, "session/request_permission").await;
    assert_eq!(shown["params"]["title"], "retitled");
    let reply = json!({"jsonrpc": "2.0", "id": shown["id"], "result": selected("yes")});
    t.app.tx.send(reply).await.unwrap();
    assert_eq!(
        next(&mut t.adapter).await["result"]["outcome"]["optionId"],
        "yes"
    );

    // Dropped: the adapter, which waits, gets an error.
    approval(&t.adapter, "a:hold").await;
    t.adapter_handled().await;
    t.release("discard", Value::Null).await;
    assert_eq!(next(&mut t.adapter).await["error"]["message"], DROPPED);

    // Answered by an addon although it names no session the daemon knows: there is no log
    // to write it to, and the adapter still gets its answer.
    let stray = json!({"jsonrpc": "2.0", "id": 9, "method": "session/request_permission",
        "params": {"sessionId": "no-such-session", "title": "a:allow", "options": []}});
    t.adapter.tx.send(stray).await.unwrap();
    assert_eq!(
        next(&mut t.adapter).await["result"]["outcome"]["optionId"],
        "allow"
    );

    // An addon's question without params names no session: it is told at once.
    let id = t.prompt_with("b:ask", json!({"nothing": true})).await;
    let asked = next(&mut t.adapter).await;
    answer(&t.adapter, &asked, json!({})).await;
    response(&mut t.app, id).await;
    let traced = t.traced();
    assert!(
        traced.contains(
            &"b reply ask error: the request names no session the daemon knows".to_owned()
        ),
        "{traced:?}"
    );

    // An addon's question, of a kind of its own, held by a layer nearer the app when the
    // adapter stops: the addon that asked is told it was cancelled.
    let about = json!({"sessionId": "s1", "title": "a:hold", "method": "x/custom"});
    let id = t.prompt_with("b:ask", about).await;
    next(&mut t.adapter).await;
    t.adapter_dies();
    response(&mut t.app, id).await;
    t.app_handled().await;
    let traced = t.traced();
    assert!(
        traced.contains(&"b reply ask error: the request was cancelled".to_owned()),
        "{traced:?}"
    );
    t.server.shutdown().await;
}

async fn a_request_to_an_adapter_that_is_not_running_fails_at_once() {
    let mut t = Setup::with(&["a"]).await;
    let id = t.prompt("a:ping-after-stop").await;
    next(&mut t.adapter).await;
    t.adapter_dies();
    response(&mut t.app, id).await;
    t.app_handled().await;
    let traced = t.traced();
    assert!(
        traced.contains(&"a reply after-stop error: the agent is not running".to_owned()),
        "{traced:?}"
    );
    t.server.shutdown().await;
}

fn info(id: &'static str) -> Info {
    Info {
        id,
        kind: Kind::Fix,
        summary: "",
        because: "",
        until: "",
        scenario: None,
    }
}

/// Knows its agent by the adapter's name alone, as the addons for a harness that is one
/// plain entry in `config.json` do.
struct ByAdapter(Trace);

impl Addon for ByAdapter {
    fn info(&self) -> Info {
        info("test.by-adapter")
    }

    fn applies(&self, agent: &Agent<'_>) -> bool {
        agent.adapter == Some("demo-acp")
    }

    fn request(&mut self, _cx: &mut Cx<'_>, request: &mut Request<'_>) -> Verdict {
        let line = format!("request {}", request.method);
        self.0.lock().unwrap().push(line);
        Verdict::Pass
    }

    fn stopped(&mut self, _cx: &mut Cx<'_>, agent: &Agent<'_>, why: &str) {
        let (adapter, version) = (agent.adapter, agent.version);
        let fork = agent.capabilities.map(|all| all["session"]["fork"].clone());
        let line = format!("stopped {adapter:?} {version:?} {fork:?}: {why}");
        self.0.lock().unwrap().push(line);
    }
}

async fn an_addon_that_knows_its_agent_by_the_adapters_name_is_told_when_it_stops() {
    let trace = Trace::default();
    let (launched, mut adapters) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent("plain", None, launched))
        .addon(ByAdapter(trace.clone()))
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    ask(&app, 1, "session/new", json!({"cwd": "/work"})).await;
    let mut adapter = started(&mut adapters).await;
    let new = next(&mut adapter).await;
    answer(&adapter, &new, json!({"sessionId": "s1"})).await;
    response(&mut app, 1).await;

    // The adapter's process ends. The addon is told, with the adapter that stopped: by the
    // time the hook runs the agent has no adapter any more, and the addon would otherwise
    // not be recognised as the one this is for.
    gone(adapter).await;
    ask(&app, 2, "session/prompt", prompt("again")).await;
    let mut adapter = common::launched(&mut adapters).await;
    assert_eq!(next(&mut adapter).await["method"], "initialize");
    let traced = trace.lock().unwrap().clone();
    assert_eq!(
        traced,
        [
            // `initialize` itself is not shown: the name is not known yet.
            "request session/new",
            r#"stopped Some("demo-acp") Some("1.2.3") Some(Null): the agent process stopped"#,
        ]
    );
    server.shutdown().await;
}

/// Asks the adapter again whenever it gets an answer. With [`Echo`] nearer the adapter,
/// which answers at once, the two would go on for ever inside one hook. Notes of each
/// answer whether it was an error.
struct Again(Arc<Mutex<Vec<bool>>>);

impl Addon for Again {
    fn info(&self) -> Info {
        info("test.again")
    }

    fn request(&mut self, cx: &mut Cx<'_>, request: &mut Request<'_>) -> Verdict {
        if request.method == "session/prompt" {
            cx.call("loop/ping", json!({}));
        }
        Verdict::Pass
    }

    fn reply(&mut self, cx: &mut Cx<'_>, _id: u64, outcome: &Outcome) {
        let failed = matches!(outcome, Outcome::Error { .. });
        self.0.lock().unwrap().push(failed);
        cx.call("loop/ping", json!({}));
    }
}

struct Echo;

impl Addon for Echo {
    fn info(&self) -> Info {
        info("test.echo")
    }

    fn request(&mut self, _cx: &mut Cx<'_>, request: &mut Request<'_>) -> Verdict {
        if request.method == "loop/ping" {
            return Verdict::Answer(json!({}));
        }
        Verdict::Pass
    }
}

async fn addons_that_set_each_other_off_without_end_are_stopped_and_the_daemon_lives() {
    let replies = Arc::new(Mutex::new(Vec::new()));
    let (launched, mut adapters) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent("demo", None, launched))
        .addon(Again(replies.clone()))
        .addon(Echo)
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    ask(&app, 1, "session/new", json!({"cwd": "/work"})).await;
    let mut adapter = started(&mut adapters).await;
    let new = next(&mut adapter).await;
    answer(&adapter, &new, json!({"sessionId": "s1"})).await;
    response(&mut app, 1).await;

    // Each answer makes the addon ask again, from inside the hook that was told. That
    // stops at a depth. The addon is not left waiting for the request it made there: it
    // is answered with an error, and what it asks for on hearing that is dropped. The
    // message it was looking at when it all began goes on, and so does the daemon.
    for round in 1..=2 {
        ask(&app, 1 + round, "session/prompt", prompt("go")).await;
        let asked = next(&mut adapter).await;
        assert_eq!(asked["method"], "session/prompt");
        answer(&adapter, &asked, json!({"messageId": "m"})).await;
        let (answered, _) = response(&mut app, 1 + round).await;
        assert_eq!(answered["result"]["messageId"], "m");
        let mut expected = vec![false; 16];
        expected.push(true);
        assert_eq!(std::mem::take(&mut *replies.lock().unwrap()), expected);
    }
    server.shutdown().await;
}

/// Holds every prompt. Told `_x/deep/go`, it sets off answers to itself until what it asks
/// for is no longer carried out, and there lets go of the prompt, asks to be woken, and
/// asks the user something.
struct Deep {
    held: Option<u64>,
    depth: usize,
    /// What it heard of since: `woken`, and how its question ended.
    heard: Trace,
}

impl Addon for Deep {
    fn info(&self) -> Info {
        info("test.deep")
    }

    fn request(&mut self, _cx: &mut Cx<'_>, request: &mut Request<'_>) -> Verdict {
        if request.method == "session/prompt" {
            self.held = Some(request.id);
            return Verdict::Hold;
        }
        Verdict::Pass
    }

    fn notification(&mut self, cx: &mut Cx<'_>, notification: &mut Notification<'_>) -> Keep {
        if notification.method == "_x/deep/go" {
            self.depth = 0;
            cx.call("loop/ping", json!({}));
        }
        Keep::Yes
    }

    fn reply(&mut self, cx: &mut Cx<'_>, _id: u64, outcome: &Outcome) {
        self.depth += 1;
        match self.depth {
            ..16 => drop(cx.call("loop/ping", json!({}))),
            16 => {
                if let Some(held) = self.held.take() {
                    cx.release(held, Verdict::Pass);
                }
                cx.wake(Duration::ZERO);
                cx.ask("elicitation/create", json!({"sessionId": "s1"}));
            }
            _ => {
                let failed = matches!(outcome, Outcome::Error { .. });
                self.heard.lock().unwrap().push(format!("asked {failed}"));
            }
        }
    }

    fn timer(&mut self, _cx: &mut Cx<'_>, _id: u64) {
        self.heard.lock().unwrap().push("woken".to_owned());
    }
}

async fn what_an_addon_asks_for_too_deep_does_not_leave_it_or_anybody_waiting() {
    let heard = Trace::default();
    let deep = Deep {
        held: None,
        depth: 0,
        heard: heard.clone(),
    };
    let (launched, mut adapters) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent("demo", None, launched))
        .addon(deep)
        .addon(Echo)
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    ask(&app, 1, "session/new", json!({"cwd": "/work"})).await;
    let mut adapter = started(&mut adapters).await;
    let new = next(&mut adapter).await;
    answer(&adapter, &new, json!({"sessionId": "s1"})).await;
    response(&mut app, 1).await;

    // The prompt is held. The addon lets go of it sixteen levels deep, where the daemon
    // carries out nothing more. The prompt is not left held for good: it goes on once the
    // daemon is done with the message at hand.
    ask(&app, 2, "session/prompt", prompt("go")).await;
    let go = json!({"jsonrpc": "2.0", "method": "_x/deep/go", "params": {"sessionId": "s1"}});
    app.tx.send(go).await.unwrap();
    let asked = next(&mut adapter).await;
    assert_eq!(asked["method"], "session/prompt", "{asked}");
    answer(&adapter, &asked, json!({"messageId": "m"})).await;
    let (answered, before) = response(&mut app, 2).await;
    assert_eq!(answered["result"]["messageId"], "m");
    // The question it asked there was put to nobody, and it was told so. The timer it set
    // there runs: setting one sets nothing off.
    assert!(
        before
            .iter()
            .all(|message| message["method"] != "elicitation/create"),
        "{before:?}"
    );
    common::within("the timer", async {
        while !heard.lock().unwrap().contains(&"woken".to_owned()) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await;
    assert!(heard.lock().unwrap().contains(&"asked true".to_owned()));
    server.shutdown().await;
}

/// Refuses with error data of its own, wherever an addon can refuse.
struct Picky(Option<u64>);

impl Picky {
    fn no(data: Value) -> Verdict {
        Verdict::RefuseWith {
            code: -32602,
            message: "not offered".to_owned(),
            data,
        }
    }
}

impl Addon for Picky {
    fn info(&self) -> Info {
        info("test.picky")
    }

    fn app_request(&mut self, _cx: &mut Cx<'_>, request: &mut AppRequest<'_>) -> Verdict {
        if request.params["prompt"][0]["text"] == "from the app" {
            return Self::no(json!({"offered": ["a", "b"]}));
        }
        Verdict::Pass
    }

    fn request(&mut self, _cx: &mut Cx<'_>, request: &mut Request<'_>) -> Verdict {
        match request.params["prompt"][0]["text"].as_str() {
            Some("to the adapter") => Self::no(json!({"offered": ["a"], "addon": "somebody else"})),
            Some("held") => {
                self.0 = Some(request.id);
                Verdict::Hold
            }
            _ => Verdict::Pass,
        }
    }

    fn notification(&mut self, cx: &mut Cx<'_>, notification: &mut Notification<'_>) -> Keep {
        if notification.method == "_x/picky/release"
            && let Some(held) = self.0.take()
        {
            cx.release(held, Self::no(json!("plain")));
        }
        Keep::Yes
    }

    fn method(&mut self, _cx: &mut Cx<'_>, call: &MethodCall<'_>) -> Verdict {
        if call.method == "_x/picky/no" {
            return Self::no(json!([1, 2]));
        }
        Verdict::Pass
    }

    fn agent_request(&mut self, _cx: &mut Cx<'_>, request: &mut AgentRequest<'_>) -> Verdict {
        if request.params["title"] == "no" {
            return Self::no(json!({"offered": []}));
        }
        Verdict::Pass
    }
}

async fn a_refusal_carries_the_addons_own_data_next_to_its_id() {
    let (launched, mut adapters) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent("demo", None, launched))
        .addon(Picky(None))
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    ask(&app, 1, "session/new", json!({"cwd": "/work"})).await;
    let mut adapter = started(&mut adapters).await;
    let new = next(&mut adapter).await;
    answer(&adapter, &new, json!({"sessionId": "s1"})).await;
    response(&mut app, 1).await;

    // The addon's id is always there and always the daemon's word. Data that is no object
    // is put next to it.
    let id = "test.picky";
    ask(&app, 2, "session/prompt", prompt("from the app")).await;
    let (refused, _) = response(&mut app, 2).await;
    assert_eq!(refused["error"]["code"], -32602);
    assert_eq!(refused["error"]["message"], "not offered");
    assert_eq!(
        refused["error"]["data"],
        json!({"addon": id, "offered": ["a", "b"]})
    );
    ask(&app, 3, "session/prompt", prompt("to the adapter")).await;
    let (refused, _) = response(&mut app, 3).await;
    assert_eq!(
        refused["error"]["data"],
        json!({"addon": id, "offered": ["a"]})
    );
    ask(&app, 4, "_x/picky/no", json!({})).await;
    let (refused, _) = response(&mut app, 4).await;
    assert_eq!(
        refused["error"]["data"],
        json!({"addon": id, "data": [1, 2]})
    );
    ask(&app, 5, "session/prompt", prompt("held")).await;
    let release = json!({"jsonrpc": "2.0", "method": "_x/picky/release", "params": {}});
    app.tx.send(release).await.unwrap();
    let (refused, _) = response(&mut app, 5).await;
    assert_eq!(
        refused["error"]["data"],
        json!({"addon": id, "data": "plain"})
    );
    // In the user's place, towards the adapter.
    let approval = json!({"jsonrpc": "2.0", "id": 9, "method": "session/request_permission",
        "params": {"sessionId": "s1", "title": "no", "options": []}});
    adapter.tx.send(approval).await.unwrap();
    let refused = next(&mut adapter).await;
    assert_eq!(refused["id"], 9);
    assert_eq!(
        refused["error"]["data"],
        json!({"addon": id, "offered": []})
    );
    server.shutdown().await;
}

common::on_both_runtimes!(
    a_request_is_changed_refused_or_answered_before_it_reaches_the_adapter,
    a_response_is_changed_on_its_way_back_and_names_its_request,
    the_daemons_own_requests_pass_the_addons_too,
    an_update_is_changed_or_dropped_before_the_log_and_the_apps_see_it,
    a_request_of_the_adapter_is_changed_or_answered_in_the_users_place,
    a_notification_from_an_app_is_changed_or_dropped,
    an_addon_makes_requests_of_its_own_and_gets_the_answers,
    a_held_request_waits_for_the_addon_while_others_go_on,
    an_addon_adds_updates_of_its_own_to_a_session,
    an_addon_serves_methods_of_its_own,
    addons_are_layers_with_the_first_added_nearest_the_app,
    an_addon_is_only_shown_the_agents_it_applies_to,
    a_response_is_held_and_released,
    an_update_is_held_and_released_or_discarded,
    a_notification_is_held_and_one_for_the_addons_stays_with_them,
    a_request_of_the_adapter_and_its_answer_are_held,
    an_addon_sends_notifications_of_its_own_both_ways,
    an_adapters_other_notifications_are_shown_to_addons,
    an_addon_takes_back_a_question_nobody_answered,
    a_subagent_an_addon_announces_is_a_session_it_can_add_to,
    an_addon_asks_the_user_and_gets_the_answer,
    an_addon_is_woken_after_a_time_and_told_when_the_adapter_stops,
    an_addon_reads_the_log_and_who_a_message_is_from,
    a_held_method_call_is_answered_passed_on_or_dropped,
    only_the_addon_that_holds_a_message_ends_the_hold,
    a_held_method_call_goes_on_with_other_params,
    a_held_request_of_the_user_is_changed_dropped_or_ends_with_the_adapter,
    a_request_to_an_adapter_that_is_not_running_fails_at_once,
    an_addon_that_knows_its_agent_by_the_adapters_name_is_told_when_it_stops,
    addons_that_set_each_other_off_without_end_are_stopped_and_the_daemon_lives,
    what_an_addon_asks_for_too_deep_does_not_leave_it_or_anybody_waiting,
    a_refusal_carries_the_addons_own_data_next_to_its_id,
);
