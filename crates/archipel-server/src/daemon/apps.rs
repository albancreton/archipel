//! App connections: what comes in from an app and what goes out to one.
//!
//! This owns the connections ([`Client`]), what each may do (its scope), where an app's
//! requests, notifications and answers go by their method, and the queue towards each app.
//! Both ways pass the addons' app-side hooks, in `pipeline`.

use super::{
    Daemon,
    adapters::{Call, Ready},
    addons::{ADDON_CLIENTS, HeldWhat},
    pipeline::{Answered, Edge, EdgeKind, OneWay, Source, What},
    replay::Feed,
    text,
};
use crate::wire;
use archipel_addon_api as addon;
use archipel_core::store::StoreError;
use archipel_schema::ext::{self, Scope};
use serde_json::{Value, json};
use tokio::sync::mpsc;

pub(super) fn scope_name(scope: Scope) -> &'static str {
    match scope {
        Scope::Observe => "observe",
        Scope::Interact => "interact",
        Scope::Extend => "extend",
        Scope::Admin => "admin",
    }
}

pub(super) struct Client {
    pub(super) scope: Scope,
    pub(super) tx: mpsc::Sender<Value>,
    /// From the client's `initialize`, used to say who answered a request.
    pub(super) name: Option<String>,
    /// Set while a replay is on its way to the app. See [`Feed`].
    pub(super) feed: Option<Feed>,
}

impl Daemon {
    // ---- sending to apps -------------------------------------------------------------------

    /// Sends a message to an app, through the addons' app-side hooks.
    pub(super) fn send(&mut self, client: u64, message: Value) {
        if client >= ADDON_CLIENTS {
            return self.answer_addon(client, &message);
        }
        if self.addons.is_empty() {
            return self.queue(client, message);
        }
        let (kind, id) = if message.get("method").is_some() {
            self.ids += 1;
            (EdgeKind::Push, self.ids)
        } else {
            let asked = message
                .get("id")
                .and_then(|id| self.asked.remove(&(client, id.to_string())));
            match asked {
                Some((number, method, params)) => (EdgeKind::Response(method, params), number),
                None => return self.queue(client, message),
            }
        };
        let edge = Edge {
            id,
            client,
            kind,
            message,
        };
        self.edge(self.addons.len(), edge);
    }

    /// Queues a message for an app. An app whose queue is full is disconnected: it can attach
    /// again and catch up from the log, which is cheaper than holding everything for it.
    ///
    /// A replay is the exception, since it can be longer than the queue: it goes through a
    /// [`Feed`], and so does what follows it until the app has read that far.
    pub(super) fn queue(&mut self, client: u64, message: Value) {
        let Some(entry) = self.clients.get_mut(&client) else {
            return;
        };
        let replay = self
            .replaying
            .as_ref()
            .is_some_and(|replaying| replaying.client == client);
        if replay && entry.feed.is_none() {
            entry.feed = Some(Feed::start(client, entry.tx.clone(), self.events.clone()));
        } else if !replay && entry.feed.as_ref().is_some_and(Feed::caught_up) {
            entry.feed = None;
        }
        let queued = match &mut entry.feed {
            Some(feed) => feed.give(message, replay),
            None => entry.tx.try_send(message).is_ok(),
        };
        if !queued {
            // One that has left is no fault. One that is there and does not read is.
            if !entry.tx.is_closed() {
                tracing::warn!(
                    app = client,
                    "an app does not read what it is sent fast enough and is dropped; it can attach again and catch up from the log"
                );
            }
            self.drop_client(client);
        }
    }

    /// A message from an app, as it arrives: it passes the addons' app-side hooks before
    /// the daemon handles it.
    pub(super) fn client_message(&mut self, client: u64, message: Value) {
        if !self.clients.contains_key(&client) {
            // cov: a message still queued from an app the daemon has already dropped.
            return;
        }
        if self.addons.is_empty() {
            return self.handle(client, message);
        }
        let kind = match (message.get("method").is_some(), message.get("id").is_some()) {
            (true, true) => EdgeKind::Request,
            (true, false) => EdgeKind::Notification,
            (false, true) => EdgeKind::Answer,
            (false, false) => return,
        };
        self.ids += 1;
        let edge = Edge {
            id: self.ids,
            client,
            kind,
            message,
        };
        self.edge(0, edge);
    }

    pub(super) fn reply(&mut self, client: u64, id: &Value, result: Value) {
        self.send(client, wire::result(id, result));
    }

    pub(super) fn refuse(&mut self, client: u64, id: &Value, code: i64, message: &str) {
        self.send(client, wire::error(id, code, message));
    }

    /// Refuses a request because the session log could not be read or written.
    pub(super) fn refuse_unstored(&mut self, client: u64, id: &Value, error: &StoreError) {
        tracing::error!(
            app = client,
            error = %error,
            "an app's request was refused: the session log cannot be used"
        );
        let message = format!("the session log cannot be used: {error}");
        self.refuse(client, id, ext::ERROR_STORAGE, &message);
    }

    pub(super) fn drop_client(&mut self, client: u64) {
        if self.clients.remove(&client).is_some() {
            tracing::info!(app = client, "an app left");
        }
        for session in self.sessions.values_mut() {
            session.subscribers.remove(&client);
        }
        // What it asked of an adapter that is still starting has nobody to answer to, and
        // would keep others' requests out of a queue that is full.
        for agent in self.agents.values_mut() {
            if let Some(adapter) = &mut agent.running {
                adapter.waiting.retain(|(asker, _)| *asker != client);
            }
        }
        self.asked.retain(|(asker, _), _| *asker != client);
        self.held
            .retain(|_, held| !matches!(&held.what, HeldWhat::Edge(edge) if edge.client == client));
        // If it was an extension, its namespace is free again and what waited on it fails.
        self.extensions.retain(|namespace, serving| {
            let stays = *serving != client;
            if !stays {
                tracing::info!(app = client, namespace = %namespace, "an extension left");
            }
            stays
        });
        let orphaned: Vec<String> = self
            .extension_calls
            .iter()
            .filter(|(_, (extension, _, _))| *extension == client)
            .map(|(id, _)| id.clone())
            .collect();
        for call in orphaned {
            if let Some((_, asker, id)) = self.extension_calls.remove(&call) {
                self.refuse(asker, &id, wire::INTERNAL_ERROR, "the extension went away");
            }
        }
    }

    // ---- messages from apps ----------------------------------------------------------------

    /// Handles a message from an app, or from an addon acting as one.
    pub(super) fn handle(&mut self, client: u64, message: Value) {
        if client < ADDON_CLIENTS && !self.clients.contains_key(&client) {
            return;
        }
        let may_act = self.scope(client) >= Scope::Interact;
        let method = text(&message, "/method").map(str::to_owned);
        tracing::trace!(
            app = client,
            method = method.as_deref(),
            "a message from an app"
        );
        match (method, message.get("id").cloned()) {
            (Some(method), Some(id)) => self.client_request(client, &method, id, message),
            // Notifications and answers act on a session. From an observer they are ignored.
            (Some(_), None) if may_act => self.client_notification(client, &message),
            (None, Some(id)) if may_act => self.client_answer(client, &id, &message),
            _ => {}
        }
    }

    pub(super) fn scope(&self, client: u64) -> Scope {
        if client >= ADDON_CLIENTS {
            return Scope::Extend;
        }
        self.clients
            .get(&client)
            .map_or(Scope::Observe, |entry| entry.scope)
    }

    /// Refuses a request the app's scope does not allow. Returns whether it was allowed.
    pub(super) fn allowed(&mut self, client: u64, id: &Value, needed: Scope) -> bool {
        let allowed = self.scope(client) >= needed;
        if !allowed {
            let why = match needed {
                Scope::Admin => "this needs the admin scope",
                Scope::Extend => "this needs the extend scope",
                _ => "this connection may only observe",
            };
            tracing::info!(
                app = client,
                scope = scope_name(self.scope(client)),
                needed = scope_name(needed),
                "an app's request was refused: its scope does not allow it"
            );
            self.refuse(client, id, wire::FORBIDDEN, why);
        }
        allowed
    }

    fn client_request(&mut self, client: u64, method: &str, id: Value, message: Value) {
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        let reads = matches!(
            method,
            "initialize"
                | "session/resume"
                | ext::METHOD_AGENTS_LIST
                | ext::METHOD_SESSIONS_LIST
                | ext::METHOD_SESSION_ATTACH
                | ext::METHOD_SESSION_DETACH
        );
        // Everything else acts on a session or reaches an agent.
        if !reads && !self.allowed(client, &id, Scope::Interact) {
            return;
        }
        match method {
            "initialize" => {
                if let (Some(name), Some(entry)) =
                    (text(&params, "/info/name"), self.clients.get_mut(&client))
                {
                    tracing::debug!(app = client, name, "an app said its name");
                    entry.name = Some(name.to_owned());
                }
                // The capabilities an app sees are those of the default agent, so it is
                // started for an app that may act. An app that only reads starts nothing: it
                // waits if the agent is on its way up, and else is answered at once.
                let may_start = self.scope(client) >= Scope::Interact;
                let ready = match self.default_agent() {
                    Some(agent) if may_start || self.is_running(&agent) => {
                        self.ensure_ready(&agent, client, &message)
                    }
                    Some(_) => Ready::No("the agent is not started".to_owned()),
                    None => Ready::No("no agent is configured".to_owned()),
                };
                if !matches!(ready, Ready::Later) {
                    let result = self.initialize_result(client);
                    self.reply(client, &id, result);
                }
            }
            ext::METHOD_AGENTS_LIST => {
                let agents = self.agent_infos();
                self.reply(client, &id, json!({ "agents": agents }));
            }
            ext::METHOD_AGENTS_INSTALL => self.install_agent(client, id, &params),
            ext::METHOD_SESSIONS_LIST => self.list_sessions(client, &id, &message),
            ext::METHOD_SESSION_ATTACH => self.attach(client, &id, &message),
            ext::METHOD_SESSION_DETACH => {
                if let Some(root) = text(&params, "/sessionId").and_then(|id| self.roots.get(id))
                    && let Some(session) = self.sessions.get_mut(root)
                {
                    session.subscribers.remove(&client);
                }
                self.reply(client, &id, json!({}));
            }
            "session/resume" => self.resume_for_client(client, &id, &message),
            ext::METHOD_EXTENSION_REGISTER => self.register_extension(client, &id, &params),
            ext::METHOD_SESSION_APPEND => self.append(client, &id, &message),
            _ if method.starts_with("_x/") => self.own_method(client, method, id, params),
            "session/new" => self.new_session(client, id, &message),
            "session/fork" => self.fork(client, id, &message),
            "session/delete" => self.delete(client, id, &message),
            "session/options" => self.options(client, id, &message),
            _ => match text(&params, "/sessionId").map(str::to_owned) {
                Some(session_id) => self.forward(client, id, &session_id, message),
                None => self.forward_to_default_agent(client, id, &message),
            },
        }
    }

    /// What the daemon answers to an app's `initialize`: the default agent's capabilities under
    /// the daemon's own name. Without a working agent the capabilities are empty, and the app
    /// can still list and read sessions.
    pub(super) fn initialize_result(&self, client: u64) -> Value {
        let agent = self
            .agents
            .values()
            .next()
            .and_then(|agent| agent.running.as_ref())
            .and_then(|adapter| adapter.initialized.as_ref());
        json!({
            "protocolVersion": 2,
            "info": {"name": "archipel", "version": env!("CARGO_PKG_VERSION")},
            "capabilities": agent.and_then(|result| result.get("capabilities")).cloned().unwrap_or_else(|| json!({})),
            "authMethods": [],
            "_meta": {ext::META_KEY: {
                "extensions": [
                    ext::METHOD_AGENTS_LIST,
                    ext::METHOD_SESSIONS_LIST,
                    ext::METHOD_SESSION_ATTACH,
                    ext::METHOD_SESSION_DETACH,
                    ext::NOTIFICATION_REQUEST_RESOLVED,
                    ext::NOTIFICATION_SESSIONS_UPDATED,
                    ext::NOTIFICATION_SESSIONS_REMOVED,
                    ext::NOTIFICATION_SESSION_ERROR,
                    ext::METHOD_EXTENSION_REGISTER,
                    ext::METHOD_SESSION_APPEND,
                ],
                "scope": self.scope(client),
                "namespaces": self.extensions.keys().collect::<Vec<_>>(),
                "agent": agent.and_then(|result| result.get("info")),
            }},
        })
    }

    fn forward_to_default_agent(&mut self, client: u64, id: Value, message: &Value) {
        let Some(agent) = self.default_agent() else {
            return self.refuse(
                client,
                &id,
                wire::METHOD_NOT_FOUND,
                "no agent is configured",
            );
        };
        match self.ensure_ready(&agent, client, message) {
            Ready::Yes => {
                let method = text(message, "/method").unwrap_or_default().to_owned();
                let params = message.get("params").cloned().unwrap_or(Value::Null);
                self.call(&agent, Call::Forward { client, id }, &method, params);
            }
            Ready::Later => {}
            Ready::No(why) => self.refuse(client, &id, wire::INTERNAL_ERROR, &why),
        }
    }

    /// A notification from an app. One for a live session, such as `session/cancel`, is
    /// passed to its adapter. One under `_x/` is for the addons and goes no further.
    ///
    /// One for a session that is on its way to being live follows the requests that wait
    /// for that: a `session/cancel` sent right after a prompt would otherwise be lost and the
    /// turn would run. One for a session nothing waits for has nothing to act on.
    fn client_notification(&mut self, client: u64, message: &Value) {
        let method = text(message, "/method").unwrap_or_default().to_owned();
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        let agent_id = if method.starts_with("_x/") {
            self.agent_for(&params)
        } else {
            let named = text(&params, "/sessionId");
            let root = named.and_then(|id| self.roots.get(id)).cloned();
            let Some(session) = root.and_then(|root| self.sessions.get_mut(&root)) else {
                return;
            };
            let agent = session.record.agent_id.clone();
            if !session.live {
                if !session.queued.is_empty() {
                    // Being woken or adopted: behind the requests that wait for it.
                    session.queued.push((client, message.clone()));
                } else if let Some(adapter) = self
                    .agents
                    .get_mut(&agent)
                    .and_then(|agent| agent.running.as_mut())
                    && adapter.initialized.is_none()
                    && adapter
                        .waiting
                        .iter()
                        .any(|(_, waiting)| text(waiting, "/params/sessionId") == named)
                {
                    // Its adapter is starting: behind the requests that wait for that.
                    adapter.waiting.push((client, message.clone()));
                }
                return;
            }
            agent
        };
        self.ids += 1;
        let notification = OneWay {
            id: self.ids,
            source: self.app(client),
            what: What::Notification(method),
            body: params,
        };
        self.pass(&agent_id, 0, notification);
    }

    pub(super) fn app(&self, client: u64) -> Source {
        if client >= ADDON_CLIENTS {
            return Source::Addon((client - ADDON_CLIENTS) as usize);
        }
        Source::App(
            self.clients
                .get(&client)
                .and_then(|entry| entry.name.clone()),
        )
    }

    /// An app answers an approval or a question. Only the first answer counts.
    fn client_answer(&mut self, client: u64, id: &Value, message: &Value) {
        let Some(request_id) = id.as_str() else {
            return;
        };
        // An extension answering a call that was passed to it.
        if self
            .extension_calls
            .get(request_id)
            .is_some_and(|(extension, _, _)| *extension == client)
        {
            if let Some((_, asker, their_id)) = self.extension_calls.remove(request_id) {
                self.send(asker, wire::relay(&their_id, message));
            }
            return;
        }
        let Some(root) = self.requests.get(request_id).cloned() else {
            return; // Unknown, or somebody else answered first.
        };
        let Some(session) = self.sessions.get_mut(&root) else {
            return;
        };
        if !session.subscribers.contains(&client) {
            return;
        }
        let Some(pending) = session.pending.shift_remove(request_id) else {
            return;
        };
        let agent_id = session.record.agent_id.clone();
        self.requests.remove(request_id);
        let by = self
            .clients
            .get(&client)
            .and_then(|entry| entry.name.clone());
        let answered = Answered {
            ask: pending.ask,
            outcome: addon::Outcome::of(message),
            source: Source::App(by.clone()),
            by,
            entry: Some(pending.entry),
        };
        self.answered(&agent_id, 0, answered);
    }
}
