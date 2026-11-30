//! The ways a message takes through the addon layers.
//!
//! This owns the four pairs of functions named in the text of [`super`], and the forms a
//! message has while it is on its way: a request to an adapter ([`Sent`]), a request made of
//! the user ([`Ask`]) and its answer ([`Answered`]), a message nobody answers ([`OneWay`]),
//! a call of a method under `_x/` ([`OwnCall`]), and anything between an app and the daemon
//! ([`Edge`]).

use super::{
    Daemon,
    adapters::Call,
    addons::HeldWhat,
    apps::scope_name,
    sessions::{Pending, subagent_session},
    text,
};
use crate::wire;
use archipel_addon_api as addon;
use archipel_core::log::{LogEntry, Record};
use archipel_schema::ext;
use serde_json::{Value, json};

/// A message between an app and the daemon, on its way through the addons.
pub(super) struct Edge {
    /// The number addons know it by.
    pub(super) id: u64,
    pub(super) client: u64,
    pub(super) kind: EdgeKind,
    /// The whole JSON-RPC message.
    pub(super) message: Value,
}

pub(super) enum EdgeKind {
    /// From the app.
    Request,
    Notification,
    Answer,
    /// To the app: the answer to its request, with that request's method and params.
    Response(String, Value),
    /// To the app: a notification or a request.
    Push,
}

impl EdgeKind {
    pub(super) fn inward(&self) -> bool {
        matches!(self, Self::Request | Self::Notification | Self::Answer)
    }
}

fn step_of_flow(flow: addon::Flow) -> addon::Verdict {
    match flow {
        addon::Flow::Pass => addon::Verdict::Pass,
        addon::Flow::Hold => addon::Verdict::Hold,
    }
}

/// A dropped message is told apart from a passed one by any verdict that ends it.
fn step_of_keep(keep: addon::Keep) -> addon::Verdict {
    match keep {
        addon::Keep::Yes => addon::Verdict::Pass,
        addon::Keep::Hold => addon::Verdict::Hold,
        addon::Keep::No => addon::Verdict::Answer(Value::Null),
    }
}

/// A request to an adapter: why it was made, and what was sent, for the addons that see
/// its answer.
pub(super) struct Sent {
    pub(super) call: Call,
    pub(super) method: String,
    pub(super) params: Value,
    /// The number addons know it by.
    pub(super) request: u64,
}

/// Who a message is from, in a form that can be kept.
#[derive(Clone)]
pub(super) enum Source {
    /// An app, with the name it gave.
    App(Option<String>),
    Daemon,
    Adapter,
    /// The addon at this layer.
    Addon(usize),
}

/// A message nobody answers, on its way through the addons.
pub(super) struct OneWay {
    /// The number addons know it by.
    pub(super) id: u64,
    pub(super) source: Source,
    pub(super) what: What,
    /// The params, or for a session update its body.
    pub(super) body: Value,
}

pub(super) enum What {
    /// Towards the adapter, with its method.
    Notification(String),
    /// A `session/update` towards the apps, with its session id.
    Update(String),
    /// Any other notification towards the apps, with its method.
    AgentNotification(String),
}

/// A request made of the user, by an adapter or by an addon.
pub(super) struct Ask {
    pub(super) asker: Asker,
    pub(super) method: String,
    pub(super) params: Value,
    /// The number addons know it by.
    pub(super) request: u64,
}

pub(super) enum Asker {
    /// With the JSON-RPC id the adapter used, for the answer.
    Adapter(Value),
    /// With the id the addon was given, for [`addon::Addon::reply`].
    Addon { addon: usize, id: u64 },
}

/// The answer to an [`Ask`], on its way back to whoever asked.
pub(super) struct Answered {
    pub(super) ask: Ask,
    pub(super) outcome: addon::Outcome,
    pub(super) source: Source,
    /// For the log: who answered.
    pub(super) by: Option<String>,
    /// The request's place in the log, if it has one.
    pub(super) entry: Option<LogEntry>,
}

/// An app's call of a method under `_x/`.
pub(super) struct OwnCall {
    pub(super) client: u64,
    pub(super) id: Value,
    method: String,
    pub(super) params: Value,
    /// The number addons know it by.
    request: u64,
}

/// A message's params, taken out for a hook to change.
fn take_params(message: &mut Value) -> Value {
    message.get_mut("params").map_or(Value::Null, Value::take)
}

/// Puts a message's params back. One that had none still has none, unless the hook made some.
fn put_params(message: &mut Value, params: Value) {
    if !params.is_null() || message.get("params").is_some() {
        message["params"] = params;
    }
}

impl Daemon {
    /// Passes a message between an app and the daemon through the addons, then acts on it.
    /// One from the app starts at layer `next`; one to the app starts below layer `next`.
    pub(super) fn edge(&mut self, next: usize, mut edge: Edge) {
        let Some(entry) = self.clients.get(&edge.client) else {
            // What was open for an app is dropped when it leaves, so this is a second defence.
            // cov: the app is gone; see above.
            return;
        };
        let (name, scope) = (entry.name.clone(), scope_name(entry.scope));
        let method = text(&edge.message, "/method")
            .unwrap_or_default()
            .to_owned();
        let layers = self.addons.len();
        let order: Vec<usize> = if edge.kind.inward() {
            (next..layers).collect()
        } else {
            (0..next.min(layers)).rev().collect()
        };
        for index in order {
            let about = match &edge.kind {
                EdgeKind::Response(_, params) => params,
                _ => &edge.message["params"],
            };
            let named = text(about, "/sessionId").is_some_and(|id| self.roots.contains_key(id));
            let agent_id = self.agent_for(about);
            let app = addon::App {
                id: edge.client,
                name: name.as_deref(),
                scope,
            };
            let id = edge.id;
            let step = self.hook(index, &agent_id, false, |addon, cx, agent| {
                let agent = named.then_some(agent);
                let message = &mut edge.message;
                match &edge.kind {
                    EdgeKind::Request => {
                        let mut params = take_params(message);
                        let shown = &mut addon::AppRequest {
                            id,
                            app,
                            agent,
                            method: &method,
                            params: &mut params,
                        };
                        let verdict = addon.app_request(cx, shown);
                        put_params(message, params);
                        verdict
                    }
                    EdgeKind::Response(method, params) => {
                        let mut outcome = addon::Outcome::of(message);
                        let shown = &mut addon::AppResponse {
                            id,
                            app,
                            agent,
                            method,
                            params,
                            outcome: &mut outcome,
                        };
                        let flow = addon.app_response(cx, shown);
                        *message = wire::relay(&message["id"].clone(), &outcome.to_json());
                        step_of_flow(flow)
                    }
                    EdgeKind::Notification => {
                        let mut params = take_params(message);
                        let shown = &mut addon::AppNotification {
                            id,
                            app,
                            agent,
                            method: &method,
                            params: &mut params,
                        };
                        let keep = addon.app_notification(cx, shown);
                        put_params(message, params);
                        step_of_keep(keep)
                    }
                    EdgeKind::Answer => {
                        let request = message["id"].clone();
                        let mut outcome = addon::Outcome::of(message);
                        let shown = &mut addon::AppAnswer {
                            id,
                            app,
                            request: &request,
                            outcome: &mut outcome,
                        };
                        let keep = addon.app_answer(cx, shown);
                        *message = wire::relay(&request, &outcome.to_json());
                        step_of_keep(keep)
                    }
                    EdgeKind::Push => {
                        let request = message.get("id").cloned();
                        let mut params = take_params(message);
                        let shown = &mut addon::ToApp {
                            id,
                            app,
                            agent,
                            request: request.as_ref(),
                            method: &method,
                            params: &mut params,
                        };
                        let keep = addon.to_app(cx, shown);
                        put_params(message, params);
                        step_of_keep(keep)
                    }
                }
            });
            let outcome = match step {
                None | Some(addon::Verdict::Pass) => continue,
                Some(addon::Verdict::Hold) => {
                    return self.hold(index, &agent_id, id, HeldWhat::Edge(edge.into()));
                }
                Some(addon::Verdict::Answer(result)) => addon::Outcome::Result(result),
                Some(addon::Verdict::Refuse { code, message }) => {
                    self.refusal(index, code, message, None)
                }
                Some(addon::Verdict::RefuseWith {
                    code,
                    message,
                    data,
                }) => self.refusal(index, code, message, Some(data)),
            };
            // Only a request is answered. Anything else an addon stops is dropped.
            if matches!(edge.kind, EdgeKind::Request) {
                self.edge_answer(index, edge, &outcome);
            }
            return;
        }
        match edge.kind {
            EdgeKind::Request => {
                let key = (edge.client, edge.message["id"].to_string());
                let params = edge.message["params"].clone();
                self.asked.insert(key, (edge.id, method, params));
                self.handle(edge.client, edge.message);
            }
            EdgeKind::Notification | EdgeKind::Answer => self.handle(edge.client, edge.message),
            EdgeKind::Response(..) | EdgeKind::Push => self.queue(edge.client, edge.message),
        }
    }

    /// The addon at layer `index` answers an app's request itself. The layers nearer the app
    /// see that answer as they would the daemon's.
    pub(super) fn edge_answer(
        &mut self,
        index: usize,
        mut request: Edge,
        outcome: &addon::Outcome,
    ) {
        let method = text(&request.message, "/method")
            .unwrap_or_default()
            .to_owned();
        let params = request.message["params"].take();
        let response = Edge {
            id: request.id,
            client: request.client,
            kind: EdgeKind::Response(method, params),
            message: wire::relay(&request.message["id"], &outcome.to_json()),
        };
        self.edge(index, response);
    }

    /// The agent an addon talks to while it looks at a message that belongs to no adapter:
    /// the one of the session the params name, or the first.
    pub(super) fn agent_for(&self, params: &Value) -> String {
        text(params, "/sessionId")
            .and_then(|id| self.roots.get(id))
            .and_then(|root| self.sessions.get(root))
            .map(|session| session.record.agent_id.clone())
            .or_else(|| self.agents.keys().next().cloned())
            .unwrap_or_default()
    }

    /// An app calls a method under `_x/`. An addon may serve it; otherwise it is an
    /// extension's.
    pub(super) fn own_method(&mut self, client: u64, method: &str, id: Value, params: Value) {
        let agent_id = self.agent_for(&params);
        self.ids += 1;
        let call = OwnCall {
            client,
            id,
            method: method.to_owned(),
            params,
            request: self.ids,
        };
        self.serve(&agent_id, 0, call);
    }

    /// Offers an app's `_x/` call to the addons from layer `from` on, then to an extension.
    pub(super) fn serve(&mut self, agent_id: &str, from: usize, call: OwnCall) {
        let source = self.app(call.client);
        for index in from..self.addons.len() {
            let origin = self.origin(&source);
            let verdict = self.hook(index, agent_id, false, |addon, cx, _| {
                let shown = addon::MethodCall {
                    id: call.request,
                    from: origin,
                    method: &call.method,
                    params: &call.params,
                };
                addon.method(cx, &shown)
            });
            match verdict {
                None | Some(addon::Verdict::Pass) => {}
                Some(addon::Verdict::Hold) => {
                    return self.hold(index, agent_id, call.request, HeldWhat::Method(call.into()));
                }
                Some(addon::Verdict::Answer(result)) => {
                    return self.reply(call.client, &call.id, result);
                }
                Some(addon::Verdict::Refuse { code, message }) => {
                    let refusal = self.refusal(index, code, message, None);
                    return self.send(call.client, wire::relay(&call.id, &refusal.to_json()));
                }
                Some(addon::Verdict::RefuseWith {
                    code,
                    message,
                    data,
                }) => {
                    let refusal = self.refusal(index, code, message, Some(data));
                    return self.send(call.client, wire::relay(&call.id, &refusal.to_json()));
                }
            }
        }
        self.call_extension(call.client, &call.method, call.id, call.params);
    }

    /// Passes a request through the addons from layer `from` on, then to the adapter.
    pub(super) fn dispatch(&mut self, agent_id: &str, from: usize, mut sent: Sent) {
        let source = self.source(&sent.call);
        for index in from..self.addons.len() {
            let origin = self.origin(&source);
            let verdict = self.hook(index, agent_id, true, |addon, cx, agent| {
                addon.request(
                    cx,
                    &mut addon::Request {
                        id: sent.request,
                        agent,
                        from: origin,
                        method: &sent.method,
                        params: &mut sent.params,
                    },
                )
            });
            match verdict {
                None | Some(addon::Verdict::Pass) => {}
                Some(addon::Verdict::Hold) => {
                    let id = sent.request;
                    return self.hold(index, agent_id, id, HeldWhat::Request(sent.into()));
                }
                Some(addon::Verdict::Answer(result)) => {
                    return self.settle(agent_id, index, sent, addon::Outcome::Result(result));
                }
                Some(addon::Verdict::Refuse { code, message }) => {
                    let outcome = self.refusal(index, code, message, None);
                    return self.settle(agent_id, index, sent, outcome);
                }
                Some(addon::Verdict::RefuseWith {
                    code,
                    message,
                    data,
                }) => {
                    let outcome = self.refusal(index, code, message, Some(data));
                    return self.settle(agent_id, index, sent, outcome);
                }
            }
        }
        let Some(adapter) = self
            .agents
            .get_mut(agent_id)
            .and_then(|agent| agent.running.as_mut())
        else {
            return self.fail(agent_id, sent.call, "the agent is not running");
        };
        let id = adapter.next_id;
        adapter.next_id += 1;
        let message = wire::request(id, &sent.method, sent.params.clone());
        adapter.calls.insert(id, sent);
        if adapter.tx.try_send(message).is_err() {
            // cov: needs an adapter that stopped reading; part of the core, not of addons.
            let generation = adapter.generation;
            // cov: as above.
            self.agent_stopped(agent_id, generation, "the agent stopped responding");
        }
    }

    /// A request has its outcome, from the adapter or from the addon at layer `upto`. The
    /// layers nearer the app see it, then the daemon acts on it.
    pub(super) fn settle(
        &mut self,
        agent_id: &str,
        upto: usize,
        sent: Sent,
        mut outcome: addon::Outcome,
    ) {
        // An addon's own request started at its layer, so its answer ends there.
        let lowest = match sent.call {
            Call::Addon { addon, .. } => addon + 1,
            _ => 0,
        };
        let (source, id) = (self.source(&sent.call), sent.request);
        for index in (lowest..upto.min(self.addons.len())).rev() {
            let origin = self.origin(&source);
            let flow = self.hook(index, agent_id, true, |addon, cx, agent| {
                addon.response(
                    cx,
                    &mut addon::Response {
                        id: sent.request,
                        agent,
                        from: origin,
                        method: &sent.method,
                        params: &sent.params,
                        outcome: &mut outcome,
                    },
                )
            });
            if flow == Some(addon::Flow::Hold) {
                let what = HeldWhat::Response(sent.into(), outcome);
                return self.hold(index, agent_id, id, what);
            }
        }
        let generation = self
            .agents
            .get(agent_id)
            .and_then(|agent| agent.running.as_ref())
            .map_or(0, |adapter| adapter.generation);
        let made = matches!(sent.call, Call::New { .. } | Call::Fork { .. });
        self.agent_answered(agent_id, generation, sent.call, &outcome.to_json());
        if made {
            self.drop_early_updates(agent_id);
        }
    }

    /// Passes a message nobody answers through the addons, then acts on it. A notification
    /// travels towards the adapter and starts at layer `next`; an update or another
    /// notification of the adapter travels towards the apps and starts below layer `next`.
    pub(super) fn pass(&mut self, agent_id: &str, next: usize, mut message: OneWay) {
        let layers = self.addons.len();
        let order: Vec<usize> = match message.what {
            What::Notification(_) => (next..layers).collect(),
            What::Update(_) | What::AgentNotification(_) => (0..next.min(layers)).rev().collect(),
        };
        for index in order {
            let (id, from) = (message.id, self.origin(&message.source));
            let kept = self.hook(index, agent_id, true, |addon, cx, agent| {
                match &message.what {
                    What::Notification(method) => addon.notification(
                        cx,
                        &mut addon::Notification {
                            id,
                            agent,
                            from,
                            method,
                            params: &mut message.body,
                        },
                    ),
                    What::Update(session_id) => addon.update(
                        cx,
                        &mut addon::Update {
                            id,
                            agent,
                            from,
                            session_id,
                            update: &mut message.body,
                        },
                    ),
                    What::AgentNotification(method) => addon.agent_notification(
                        cx,
                        &mut addon::AgentNotification {
                            id,
                            agent,
                            from,
                            method,
                            params: &mut message.body,
                        },
                    ),
                }
            });
            match kept {
                None | Some(addon::Keep::Yes) => {}
                Some(addon::Keep::No) => return,
                Some(addon::Keep::Hold) => {
                    return self.hold(index, agent_id, id, HeldWhat::OneWay(message.into()));
                }
            }
        }
        match (message.what, message.source) {
            // One under `_x/` was for the addons.
            (What::Notification(method), _) => {
                if !method.starts_with("_x/") {
                    self.tell_adapter(agent_id, wire::notification(&method, message.body));
                }
            }
            (What::Update(session_id), _) => {
                if let Some(root) = self.roots.get(&session_id).cloned() {
                    let update = message.body;
                    // A subagent an addon announced, or made of what the adapter said, is a
                    // session of this conversation like one the adapter announced.
                    if let Some(child) = subagent_session(&update) {
                        self.roots.insert(child.to_owned(), root.clone());
                    }
                    self.log(&root, &session_id, Record::Update { update });
                } // cov: only an update held until its session was deleted gets here without one
            }
            // An addon's own goes to the apps of the session it names, or to all of them.
            (What::AgentNotification(method), Source::Addon(_)) => {
                let attached = text(&message.body, "/sessionId")
                    .and_then(|id| self.roots.get(id))
                    .and_then(|root| self.sessions.get(root))
                    .map(|session| session.subscribers.iter().copied().collect());
                let clients: Vec<u64> =
                    attached.unwrap_or_else(|| self.clients.keys().copied().collect());
                let notification = wire::notification(&method, message.body);
                for client in clients {
                    self.send(client, notification.clone());
                }
            }
            // An adapter's is neither stored nor passed on. Claude's adapter sends
            // `auth/status_update` with the account's email address; only its state is kept.
            (What::AgentNotification(method), _) => {
                if method == "auth/status_update"
                    && let Some(adapter) = self
                        .agents
                        .get_mut(agent_id)
                        .and_then(|agent| agent.running.as_mut())
                {
                    adapter.auth = text(&message.body, "/state").map(str::to_owned);
                }
            }
        }
    }

    /// Somebody asks the user something: an adapter (`upto` is then the number of layers),
    /// or the addon at layer `upto`. The layers nearer the app see it first and may answer
    /// in the user's place. Otherwise it is logged and stays pending until an app answers,
    /// however long that takes and whether or not an app is attached right now.
    pub(super) fn ask(&mut self, agent_id: &str, upto: usize, mut ask: Ask) {
        let source = match ask.asker {
            Asker::Adapter(_) => Source::Adapter,
            Asker::Addon { addon, .. } => Source::Addon(addon),
        };
        for index in (0..upto.min(self.addons.len())).rev() {
            let origin = self.origin(&source);
            let verdict = self.hook(index, agent_id, true, |addon, cx, agent| {
                addon.agent_request(
                    cx,
                    &mut addon::AgentRequest {
                        id: ask.request,
                        agent,
                        from: origin,
                        method: &ask.method,
                        params: &mut ask.params,
                    },
                )
            });
            let outcome = match verdict {
                None | Some(addon::Verdict::Pass) => continue,
                Some(addon::Verdict::Hold) => {
                    return self.hold(index, agent_id, ask.request, HeldWhat::Ask(ask.into()));
                }
                Some(addon::Verdict::Answer(result)) => addon::Outcome::Result(result),
                Some(addon::Verdict::Refuse { code, message }) => {
                    self.refusal(index, code, message, None)
                }
                Some(addon::Verdict::RefuseWith {
                    code,
                    message,
                    data,
                }) => self.refusal(index, code, message, Some(data)),
            };
            return self.answered_by(agent_id, index, ask, outcome);
        }
        let Some(entry) = self.log_ask(&ask) else {
            let known =
                text(&ask.params, "/sessionId").is_some_and(|id| self.roots.contains_key(id));
            let outcome = if known {
                // The session is there; its log is not. A request that is not in the log
                // is shown to nobody, so nobody could answer it.
                addon::Outcome::Error {
                    code: ext::ERROR_STORAGE,
                    message: "the session log cannot be written, so the request cannot be put to the user".to_owned(),
                    data: None,
                }
            } else {
                addon::Outcome::Error {
                    code: wire::METHOD_NOT_FOUND,
                    message: "the request names no session the daemon knows".to_owned(),
                    data: None,
                }
            };
            return self.deliver(agent_id, &ask.asker, &outcome);
        };
        let root = self.roots.get(&entry.session_id).cloned();
        if let (Record::Request { request_id, .. }, Some(root)) = (&entry.record, root)
            && let Some(session) = self.sessions.get_mut(&root)
        {
            let request_id = request_id.clone();
            self.requests.insert(request_id.clone(), root);
            session.pending.insert(request_id, Pending { ask, entry });
        }
    }

    /// Writes a request made of the user into its session's log, which shows it to the apps.
    fn log_ask(&mut self, ask: &Ask) -> Option<LogEntry> {
        let session_id = text(&ask.params, "/sessionId")?.to_owned();
        let root = self.roots.get(&session_id)?.clone();
        let head = self.sessions.get(&root)?.record.head_seq;
        let record = Record::Request {
            request_id: format!("{root}#{}", head + 1),
            method: ask.method.clone(),
            params: ask.params.clone(),
            outcome: None,
            resolved_by: None,
        };
        self.log(&root, &session_id, record)
    }

    /// The addon at layer `index` answers a request in the user's place. The log holds the
    /// request and who answered, and no app is asked.
    pub(super) fn answered_by(
        &mut self,
        agent_id: &str,
        index: usize,
        ask: Ask,
        outcome: addon::Outcome,
    ) {
        self.say_answered_by(index, agent_id, &ask);
        let answered = Answered {
            entry: self.log_ask(&ask),
            ask,
            outcome,
            source: Source::Addon(index),
            by: Some(format!("addon {}", self.addon_id(index))),
        };
        // The layers nearer the asker see the answer as they would the user's.
        self.answered(agent_id, index + 1, answered);
    }

    /// A request made of the user has its answer. The layers from `from` on see it, up to
    /// whoever asked; then it is logged and handed over ([`Daemon::conclude`]).
    pub(super) fn answered(&mut self, agent_id: &str, from: usize, mut answered: Answered) {
        let end = match answered.ask.asker {
            Asker::Adapter(_) => self.addons.len(),
            Asker::Addon { addon, .. } => addon,
        };
        for index in from..end.min(self.addons.len()) {
            let origin = self.origin(&answered.source);
            let flow = self.hook(index, agent_id, true, |addon, cx, agent| {
                addon.answer(
                    cx,
                    &mut addon::Answer {
                        id: answered.ask.request,
                        agent,
                        from: origin,
                        method: &answered.ask.method,
                        params: &answered.ask.params,
                        outcome: &mut answered.outcome,
                    },
                )
            });
            if flow == Some(addon::Flow::Hold) {
                let id = answered.ask.request;
                return self.hold(index, agent_id, id, HeldWhat::Answer(answered.into()));
            }
        }
        self.conclude(agent_id, answered);
    }

    /// A request made of the user has the answer every layer has seen. It is written to the
    /// log, and only then handed to whoever asked: what the log says was answered is then
    /// never less than what an adapter was told. An approval the adapter acted on while the
    /// log knew nothing of it would be replayed as cancelled.
    ///
    /// An adapter's place in its queue is taken before the write, so that an answer the log
    /// holds cannot fail to be handed over, and nothing is written for an answer that cannot
    /// be. If the daemon stops between the two, the log holds the answer and, since the next
    /// daemon closes the turn, that the turn was interrupted after it.
    fn conclude(&mut self, agent_id: &str, answered: Answered) {
        let room = match &answered.ask.asker {
            Asker::Adapter(id) => match self.room(agent_id) {
                Some(room) => Some((room, wire::relay(id, &answered.outcome.to_json()))),
                None => return self.not_taken(agent_id, &answered),
            },
            Asker::Addon { .. } => None,
        };
        let root = answered
            .entry
            .as_ref()
            .and_then(|entry| self.roots.get(&entry.session_id).cloned());
        if let (Some(entry), Some(root)) = (&answered.entry, root) {
            let outcome = wire::as_logged(&answered.outcome);
            if !self.resolve(&root, entry, outcome, answered.by.clone()) {
                // The place in the adapter's queue is given back: it gets nothing.
                drop(room);
                return self.not_recorded(agent_id, &root, answered);
            }
        }
        match room {
            Some((room, message)) => drop(room.send(message)),
            None => self.deliver(agent_id, &answered.ask.asker, &answered.outcome),
        }
    }

    /// The adapter has no room for an answer, or is gone. The log does not say the answer
    /// was given: the request ends as cancelled, and the daemon gives up on the adapter.
    fn not_taken(&mut self, agent_id: &str, answered: &Answered) {
        if let Some(entry) = &answered.entry
            && let Some(root) = self.roots.get(&entry.session_id).cloned()
        {
            let outcome = wire::cancelled_as_logged(&answered.ask.method);
            self.resolve(&root, entry, outcome, Some("daemon".to_owned()));
        }
        self.give_up(agent_id);
    }

    /// The log did not take an answer, so whoever asked was not given it.
    ///
    /// The user's answer is as if it had not been given: the request is open again, for any
    /// attached app to answer, and the apps are told why. Whoever asked goes on waiting.
    ///
    /// An addon's answer in the user's place has nobody to give it again. Whoever asked is
    /// told that the log cannot be written, as for a request that could not be logged at
    /// all, and a replay shows the request as cancelled, which is then true.
    fn not_recorded(&mut self, agent_id: &str, root: &str, answered: Answered) {
        let Answered {
            ask, source, entry, ..
        } = answered;
        let open_again = matches!(source, Source::App(_));
        tracing::warn!(
            session = %root,
            agent = %agent_id,
            method = %ask.method,
            open_again,
            "an answer to a request made of the user was not handed over: the session log cannot be written"
        );
        if !open_again {
            let outcome = addon::Outcome::Error {
                code: ext::ERROR_STORAGE,
                message:
                    "the session log cannot be written, so the answer to the request cannot be kept"
                        .to_owned(),
                data: None,
            };
            return self.deliver(agent_id, &ask.asker, &outcome);
        }
        let (Some(entry), Some(session)) = (entry, self.sessions.get_mut(root)) else {
            return;
        };
        let Record::Request { request_id, .. } = &entry.record else {
            return;
        };
        let request_id = request_id.clone();
        self.requests.insert(request_id.clone(), root.to_owned());
        session.pending.insert(request_id, Pending { ask, entry });
        // In the order they were asked, which is the order a replay sends them in.
        session
            .pending
            .sort_by(|_, one, _, other| one.entry.seq.cmp(&other.entry.seq));
        let subscribers: Vec<u64> = session.subscribers.iter().copied().collect();
        let message = wire::notification(
            ext::NOTIFICATION_SESSION_ERROR,
            json!(ext::SessionErrorNotification {
                session_id: root.to_owned(),
                code: ext::ERROR_STORAGE,
                message: "the session log cannot be written, so the answer to a request was not taken; the request is still open".to_owned(),
            }),
        );
        for client in subscribers {
            self.send(client, message.clone());
        }
    }

    /// Hands an outcome to whoever asked the user.
    pub(super) fn deliver(&mut self, agent_id: &str, asker: &Asker, outcome: &addon::Outcome) {
        match *asker {
            Asker::Adapter(ref id) => {
                self.tell_adapter(agent_id, wire::relay(id, &outcome.to_json()));
            }
            Asker::Addon { addon, id } => {
                self.hook(addon, agent_id, false, |addon, cx, _| {
                    addon.reply(cx, id, outcome);
                });
            }
        }
    }
}
