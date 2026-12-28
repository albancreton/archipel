//! Running addons.
//!
//! This owns calling one hook of one addon ([`Daemon::hook`]), carrying out what the addon
//! asked for while it ran ([`Daemon::effect`]), the messages addons hold until they release
//! them ([`Held`]), and the log as an addon may read it ([`Logs`]).

use super::{
    Daemon, Event,
    adapters::{Agent, Call},
    pipeline::{Answered, Ask, Asker, Edge, EdgeKind, OneWay, OwnCall, Sent, Source, What},
    sessions::Pending,
    text,
};
use crate::wire;
use archipel_addon_api as addon;
use archipel_core::store::{Store, StoreError};
use archipel_schema::ext;
use indexmap::IndexMap;
use serde_json::{Value, json};
use std::collections::HashMap;
use tokio::sync::mpsc;

/// How deep what addons ask for may nest: an addon's hook asks for something, carrying that
/// out runs a hook that asks for something, and so on. The addons the library ships stay
/// under a handful. Each level is a few calls deep on the stack: measured in a debug build,
/// 64 levels of the simplest chain fit a thread's 2 MiB and 128 do not.
const MAX_NESTED_EFFECTS: usize = 16;

/// Connection numbers from here on stand for addons that act as an app
/// ([`addon::Cx::app_call`]): this plus the addon's layer.
pub(super) const ADDON_CLIENTS: u64 = 1 << 62;

/// A message the addon at layer `addon` said to keep until it releases it.
pub(super) struct Held {
    addon: usize,
    pub(super) agent: String,
    pub(super) what: HeldWhat,
}

pub(super) enum HeldWhat {
    Request(Box<Sent>),
    Response(Box<Sent>, addon::Outcome),
    Method(Box<OwnCall>),
    OneWay(Box<OneWay>),
    Edge(Box<Edge>),
    Ask(Box<Ask>),
    Answer(Box<Answered>),
}

impl HeldWhat {
    /// What is held, as the daemon's events name it.
    fn name(&self) -> &'static str {
        match self {
            Self::Request(_) => "request",
            Self::Response(..) => "response",
            Self::Method(_) => "method",
            Self::OneWay(_) => "notification",
            Self::Edge(_) => "app message",
            Self::Ask(_) => "question",
            Self::Answer(_) => "answer",
        }
    }
}

/// How an addon ends a hold.
enum Release {
    /// The message goes on, with other content if given.
    Pass(Option<Value>),
    /// A request gets this outcome here; a response or an answer goes on as this.
    Outcome(addon::Outcome),
    Discard,
}

/// The log, as an addon may read it.
struct Logs<'a> {
    store: &'a dyn Store,
    roots: &'a HashMap<String, String>,
}

impl Logs<'_> {
    /// What the store read, or nothing when it could not. The addon is then shown a session
    /// without what it asked for, so whoever runs the daemon is told why.
    fn read<T>(session_id: &str, read: Result<T, StoreError>) -> Option<T> {
        read.map_err(|error| {
            tracing::warn!(
                session = %session_id,
                error = %error,
                "an addon was not shown what it asked of a session's log, which could not be read"
            );
        })
        .ok()
    }

    /// The updates of the session itself, oldest first.
    fn own_updates(&self, session_id: &str) -> Vec<Value> {
        let entries = self
            .roots
            .get(session_id)
            .and_then(|root| Self::read(session_id, self.store.after(root, 0)))
            .unwrap_or_default();
        entries
            .iter()
            .filter(|entry| entry.session_id == session_id)
            .filter_map(|entry| entry.update().cloned())
            .collect()
    }
}

impl addon::Sessions for Logs<'_> {
    fn last_update(&self, session_id: &str, kind: &str) -> Option<Value> {
        let root = self.roots.get(session_id)?;
        // The store knows where it is: the log is not read for it.
        let entry = Self::read(session_id, self.store.last_update(root, session_id, kind))??;
        entry.update().cloned()
    }

    fn updates(&self, session_id: &str) -> Vec<Value> {
        self.own_updates(session_id)
    }

    fn session(&self, session_id: &str) -> Option<addon::SessionInfo> {
        let root = self.roots.get(session_id)?;
        let record = Self::read(session_id, self.store.session(root))??;
        Some(addon::SessionInfo {
            root: root.clone(),
            agent: record.agent_id,
            cwd: record.cwd,
            title: record.title,
            state: record.state,
        })
    }
}

impl Daemon {
    /// The answer to a request an addon made of the daemon as an app would. Whatever else
    /// the daemon would send such an app is dropped.
    pub(super) fn answer_addon(&mut self, client: u64, message: &Value) {
        let id = message.get("id").and_then(Value::as_u64);
        if message.get("method").is_some() {
            return;
        }
        let Some((id, agent)) = id.and_then(|id| Some((id, self.app_calls.remove(&(client, id))?)))
        else {
            // cov: the daemon answers each request once, so there is no answer without a call.
            return;
        };
        let outcome = addon::Outcome::of(message);
        let index = (client - ADDON_CLIENTS) as usize;
        self.hook(index, &agent, false, |addon, cx, _| {
            addon.reply(cx, id, &outcome);
        });
    }

    /// The agent as an addon sees it.
    fn agent_view<'a>(agents: &'a IndexMap<String, Agent>, agent_id: &'a str) -> addon::Agent<'a> {
        let agent = agents.get(agent_id);
        let info = agent.and_then(|agent| match &agent.running {
            Some(adapter) => adapter.initialized.as_ref(),
            None => agent.stopping.as_ref(),
        });
        addon::Agent {
            id: agent_id,
            harness: agent.and_then(|agent| agent.spec.harness.as_deref()),
            adapter: info.and_then(|result| text(result, "/info/name")),
            version: info.and_then(|result| text(result, "/info/version")),
            capabilities: info.and_then(|result| result.get("capabilities")),
            os: std::env::consts::OS,
        }
    }

    /// The error an addon refuses with. Its `data` says which addon it was, next to
    /// whatever the addon put there.
    pub(super) fn refusal(
        &self,
        index: usize,
        code: i64,
        message: String,
        data: Option<Value>,
    ) -> addon::Outcome {
        let mut data = match data {
            Some(Value::Object(fields)) => Value::Object(fields),
            Some(other) => json!({ "data": other }),
            None => json!({}),
        };
        data["addon"] = self.addon_id(index).into();
        tracing::info!(
            addon = %self.addon_id(index),
            code,
            "an addon refused a message"
        );
        addon::Outcome::Error {
            code,
            message,
            data: Some(data),
        }
    }

    pub(super) fn addon_id(&self, index: usize) -> &'static str {
        self.addons
            .get(index)
            .and_then(Option::as_ref)
            .map_or("", |addon| addon.info().id)
    }

    /// Runs one hook of one addon, then carries out what the addon asked for. `None` when
    /// the addon was not asked: it does not apply to the agent (if `check`), or it is the
    /// one whose hook is running.
    pub(super) fn hook<T>(
        &mut self,
        index: usize,
        agent_id: &str,
        check: bool,
        run: impl FnOnce(&mut dyn addon::Addon, &mut addon::Cx<'_>, addon::Agent<'_>) -> T,
    ) -> Option<T> {
        let (out, effects) = self.run_hook(index, agent_id, check, run)?;
        for effect in effects {
            self.effect(index, agent_id, effect);
        }
        Some(out)
    }

    /// Runs one hook of one addon and returns what it asked for, which is the caller's to
    /// carry out. See [`Daemon::hook`].
    fn run_hook<T>(
        &mut self,
        index: usize,
        agent_id: &str,
        check: bool,
        run: impl FnOnce(&mut dyn addon::Addon, &mut addon::Cx<'_>, addon::Agent<'_>) -> T,
    ) -> Option<(T, Vec<addon::Effect>)> {
        let mut addon = self.addons.get_mut(index)?.take()?;
        let agent = Self::agent_view(&self.agents, agent_id);
        let ran = (!check || addon.applies(&agent)).then(|| {
            let logs = Logs {
                store: self.store.as_ref(),
                roots: &self.roots,
            };
            let mut cx = addon::Cx::new(&logs, self.ids + 1);
            let out = run(addon.as_mut(), &mut cx, agent);
            let (effects, next) = cx.finish();
            (out, effects, next - 1)
        });
        self.addons[index] = Some(addon);
        let (out, effects, last) = ran?;
        self.ids = last;
        Some((out, effects))
    }

    /// Who a kept message is from, as an addon is told.
    pub(super) fn origin<'a>(&self, source: &'a Source) -> addon::Origin<'a> {
        match source {
            Source::App(name) => addon::Origin::App {
                name: name.as_deref(),
            },
            Source::Daemon => addon::Origin::Daemon,
            Source::Adapter => addon::Origin::Adapter,
            Source::Addon(index) => addon::Origin::Addon(self.addon_id(*index)),
        }
    }

    /// Who made a request to an adapter.
    pub(super) fn source(&self, call: &Call) -> Source {
        match call {
            Call::Initialize | Call::AuthStatus | Call::List { .. } | Call::Resume { .. } => {
                Source::Daemon
            }
            Call::New { client, .. }
            | Call::Fork { client, .. }
            | Call::Delete { client, .. }
            | Call::Settings { client, .. }
            | Call::Forward { client, .. } => self.app(*client),
            Call::Addon { addon, .. } => Source::Addon(*addon),
        }
    }

    /// Marks something an addon sends towards the apps as that addon's.
    fn mark(&self, index: usize, value: &mut Value) {
        if !value.is_object() {
            return;
        }
        if !value["_meta"].is_object() {
            value["_meta"] = json!({});
        }
        value["_meta"][ext::META_KEY] = json!({"origin": "addon", "addon": self.addon_id(index)});
    }

    /// Carries out one thing the addon `index` asked for while looking at a message of
    /// `agent_id`. What it sends an adapter starts beyond its own layer; what it sends the
    /// apps starts below its own layer on the adapter side, and passes every layer's
    /// `to_app`, its own too.
    ///
    /// This happens before the message the addon was looking at moves on, so it runs inside
    /// the hook's own call. What it sets off may run hooks that ask for more, and so on:
    /// addons that answer each other without end would overflow the stack and take the
    /// daemon down. Past [`MAX_NESTED_EFFECTS`] levels an effect is not carried out there
    /// ([`Daemon::too_deep`]), and the daemon says so.
    pub(super) fn effect(&mut self, index: usize, agent_id: &str, effect: addon::Effect) {
        if self.nesting >= MAX_NESTED_EFFECTS {
            return self.too_deep(index, agent_id, effect, false);
        }
        self.nesting += 1;
        self.carry_out(index, agent_id, effect);
        self.nesting -= 1;
    }

    /// What becomes of something an addon asked for at [`MAX_NESTED_EFFECTS`] levels, where
    /// it is not carried out. The addon must not be left waiting for it:
    ///
    /// - A request (`call`, `ask`, `app_call`) is answered in `reply` with an error. What
    ///   the addon asks for from that `reply` is treated the same, except that a request is
    ///   dropped: it has just been told why, and an answer to every answer would never end.
    /// - Ending a hold or taking back a question is put off until the daemon is done with
    ///   the message at hand, where it starts from the first level again. Dropped, the held
    ///   message would stay held for good and whoever waits for it with it.
    /// - A timer is set: that sets nothing off now.
    /// - What nobody waits for (a notification, an update, a message to one app) is dropped.
    fn too_deep(&mut self, index: usize, agent_id: &str, effect: addon::Effect, told: bool) {
        use addon::Effect;
        match effect {
            Effect::Call { id, .. } | Effect::Ask { id, .. } | Effect::AppCall { id, .. }
                if !told =>
            {
                self.say_too_deep(index, &effect, "answered with an error");
                let refused = addon::Outcome::Error {
                    code: wire::INTERNAL_ERROR,
                    message: "addons set each other off too deep".to_owned(),
                    data: Some(json!({"addon": self.addon_id(index)})),
                };
                let more = self.run_hook(index, agent_id, false, |addon, cx, _| {
                    addon.reply(cx, id, &refused);
                });
                for effect in more.map(|((), more)| more).unwrap_or_default() {
                    self.too_deep(index, agent_id, effect, true);
                }
            }
            Effect::Release { .. }
            | Effect::ReleaseAfter { .. }
            | Effect::ReleaseWith { .. }
            | Effect::Discard { .. }
            | Effect::Withdraw { .. } => {
                self.say_too_deep(index, &effect, "put off");
                let later = Event::Deferred {
                    addon: index,
                    agent: agent_id.to_owned(),
                    effect,
                };
                // The daemon reads this channel itself, so it cannot wait for room in it.
                if let Err(mpsc::error::TrySendError::Full(later)) = self.events.try_send(later) {
                    // cov: needs the daemon's own queue full while it handles a message.
                    let events = self.events.clone();
                    // cov: as above.
                    tokio::spawn(async move { events.send(later).await });
                }
            }
            Effect::Wake { .. } => self.carry_out(index, agent_id, effect),
            _ => self.say_too_deep(index, &effect, "dropped"),
        }
    }

    // The addon system says what it does from functions of their own. What an event is made
    // of only runs when somebody listens, and `dev/scripts/addon-coverage.sh` wants every line of
    // the functions it names run by a test.

    /// Says what became of something an addon asked for at [`MAX_NESTED_EFFECTS`].
    fn say_too_deep(&self, index: usize, effect: &addon::Effect, instead: &str) {
        tracing::warn!(
            addon = %self.addon_id(index),
            effect = effect_name(effect),
            levels = MAX_NESTED_EFFECTS,
            instead,
            "what an addon asked for was not carried out when it asked: addons set each other off too deep"
        );
    }

    /// Says that an addon holds a message, or that it lets go of one it held.
    fn say_held(&self, index: usize, agent_id: &str, id: u64, what: &HeldWhat, holds: bool) {
        tracing::debug!(
            addon = %self.addon_id(index),
            agent = %agent_id,
            id,
            what = what.name(),
            holds,
            "an addon holds a message, or lets go of one it held"
        );
    }

    /// Says that an addon answered a request made of the user in the user's place.
    pub(super) fn say_answered_by(&self, index: usize, agent_id: &str, ask: &Ask) {
        tracing::debug!(
            addon = %self.addon_id(index),
            agent = %agent_id,
            method = %ask.method,
            "an addon answered in the user's place"
        );
    }

    fn carry_out(&mut self, index: usize, agent_id: &str, effect: addon::Effect) {
        self.ids += 1;
        let number = self.ids;
        match effect {
            addon::Effect::Call { id, method, params } => {
                let sent = Sent {
                    call: Call::Addon { addon: index, id },
                    method,
                    params,
                    request: number,
                };
                self.dispatch(agent_id, index + 1, sent);
            }
            addon::Effect::Notify { method, params } => {
                let notification = OneWay {
                    id: number,
                    source: Source::Addon(index),
                    what: What::Notification(method),
                    body: params,
                };
                self.pass(agent_id, index + 1, notification);
            }
            addon::Effect::Append {
                session_id,
                mut update,
            } => {
                if !self.roots.contains_key(&session_id) {
                    return;
                }
                self.mark(index, &mut update);
                let update = OneWay {
                    id: number,
                    source: Source::Addon(index),
                    what: What::Update(session_id),
                    body: update,
                };
                self.pass(agent_id, index, update);
            }
            addon::Effect::Announce { method, params } => {
                let notification = OneWay {
                    id: number,
                    source: Source::Addon(index),
                    what: What::AgentNotification(method),
                    body: params,
                };
                self.pass(agent_id, index, notification);
            }
            addon::Effect::Ask {
                id,
                method,
                mut params,
            } => {
                self.mark(index, &mut params);
                let ask = Ask {
                    asker: Asker::Addon { addon: index, id },
                    method,
                    params,
                    request: number,
                };
                self.ask(agent_id, index, ask);
            }
            addon::Effect::AppCall { id, method, params } => {
                let client = ADDON_CLIENTS + index as u64;
                self.app_calls.insert((client, id), agent_id.to_owned());
                self.handle(client, wire::request(id, &method, params));
            }
            addon::Effect::Tell {
                app,
                method,
                params,
            } => self.send(app, wire::notification(&method, params)),
            addon::Effect::Wake { id, after } => {
                let (events, agent) = (self.events.clone(), agent_id.to_owned());
                tokio::spawn(async move {
                    // A daemon that has ended is not waited for: the time can be long, and
                    // this would keep its channel until then.
                    tokio::select! {
                        () = tokio::time::sleep(after) => {}
                        () = events.closed() => return,
                    }
                    let woken = Event::Timer {
                        addon: index,
                        agent,
                        id,
                    };
                    let _ = events.send(woken).await;
                });
            }
            addon::Effect::Release { id, verdict } => {
                let how = match verdict {
                    addon::Verdict::Hold => return,
                    addon::Verdict::Pass => Release::Pass(None),
                    addon::Verdict::Answer(result) => {
                        Release::Outcome(addon::Outcome::Result(result))
                    }
                    addon::Verdict::Refuse { code, message } => {
                        Release::Outcome(self.refusal(index, code, message, None))
                    }
                    addon::Verdict::RefuseWith {
                        code,
                        message,
                        data,
                    } => Release::Outcome(self.refusal(index, code, message, Some(data))),
                };
                self.release(index, id, how);
            }
            addon::Effect::ReleaseAfter { id } => {
                self.after.push((index, agent_id.to_owned(), id));
            }
            addon::Effect::ReleaseWith { id, content } => {
                self.release(index, id, Release::Pass(Some(content)));
            }
            addon::Effect::Discard { id } => self.release(index, id, Release::Discard),
            addon::Effect::Withdraw { id } => self.withdraw(index, id),
        }
    }

    /// Lets go what addons held until the message at hand was done with. One that goes on
    /// may have another released the same way.
    pub(super) fn release_the_waiting(&mut self) {
        let mut rounds = 0;
        while !self.after.is_empty() && rounds < MAX_NESTED_EFFECTS {
            for (index, agent_id, id) in std::mem::take(&mut self.after) {
                let release = addon::Effect::Release {
                    id,
                    verdict: addon::Verdict::Pass,
                };
                self.effect(index, &agent_id, release);
            }
            rounds += 1;
        }
    }

    /// The addon at layer `index` takes back a question it asked and nobody answered. The
    /// log says it was cancelled and by whom, which is how the apps learn it is over.
    fn withdraw(&mut self, index: usize, id: u64) {
        let asked = |pending: &Pending| match pending.ask.asker {
            Asker::Addon { addon, id: asked } => addon == index && asked == id,
            Asker::Adapter(_) => false,
        };
        let found = self.sessions.iter().find_map(|(root, session)| {
            let (request_id, _) = session.pending.iter().find(|(_, pending)| asked(pending))?;
            Some((root.clone(), request_id.clone()))
        });
        let Some((root, request_id)) = found else {
            return;
        };
        self.requests.remove(&request_id);
        let pending = self
            .sessions
            .get_mut(&root)
            .and_then(|session| session.pending.shift_remove(&request_id));
        if let Some(pending) = pending {
            let outcome = wire::cancelled_as_logged(&pending.ask.method);
            let by = format!("addon {}", self.addon_id(index));
            self.resolve(&root, &pending.entry, outcome, Some(by));
        }
    }

    /// Keeps a message for the addon at layer `index` until it releases it.
    pub(super) fn hold(&mut self, index: usize, agent_id: &str, id: u64, what: HeldWhat) {
        self.say_held(index, agent_id, id, &what, true);
        let held = Held {
            addon: index,
            agent: agent_id.to_owned(),
            what,
        };
        self.held.insert(id, held);
    }

    /// Ends a hold: the message goes on from the layer that held it. Only the addon that
    /// holds a message can release it.
    fn release(&mut self, index: usize, id: u64, how: Release) {
        let Some(held) = self.held.remove(&id) else {
            return;
        };
        if held.addon != index {
            self.held.insert(id, held);
            return;
        }
        let Held { addon, agent, what } = held;
        self.say_held(index, &agent, id, &what, false);
        // Somebody waits for a request, a response or an answer, so it cannot just vanish.
        let dropped = addon::Outcome::Error {
            code: wire::INTERNAL_ERROR,
            message: "an addon dropped the message".to_owned(),
            data: Some(json!({"addon": self.addon_id(index)})),
        };
        match what {
            HeldWhat::Request(mut sent) => match how {
                Release::Pass(params) => {
                    if let Some(params) = params {
                        sent.params = params;
                    }
                    self.dispatch(&agent, addon + 1, *sent);
                }
                Release::Outcome(outcome) => self.settle(&agent, addon, *sent, outcome),
                Release::Discard => self.settle(&agent, addon, *sent, dropped),
            },
            HeldWhat::Response(sent, outcome) => {
                let outcome = how.over(outcome, dropped);
                self.settle(&agent, addon, *sent, outcome);
            }
            HeldWhat::Method(mut call) => match how {
                Release::Pass(params) => {
                    if let Some(params) = params {
                        call.params = params;
                    }
                    self.serve(&agent, addon + 1, *call);
                }
                Release::Outcome(outcome) => {
                    self.send(call.client, wire::relay(&call.id, &outcome.to_json()));
                }
                Release::Discard => {
                    self.send(call.client, wire::relay(&call.id, &dropped.to_json()));
                }
            },
            HeldWhat::OneWay(mut message) => {
                let Release::Pass(body) = how else {
                    return;
                };
                if let Some(body) = body {
                    message.body = body;
                }
                let next = match message.what {
                    What::Notification(_) => addon + 1,
                    What::Update(_) | What::AgentNotification(_) => addon,
                };
                self.pass(&agent, next, *message);
            }
            HeldWhat::Edge(mut edge) => {
                let next = if edge.kind.inward() { addon + 1 } else { addon };
                let waited_for = matches!(edge.kind, EdgeKind::Request | EdgeKind::Response(..));
                let outcome = match how {
                    Release::Pass(None) => return self.edge(next, *edge),
                    Release::Pass(Some(content)) if edge.message.get("method").is_some() => {
                        edge.message["params"] = content;
                        return self.edge(next, *edge);
                    }
                    Release::Pass(Some(result)) => addon::Outcome::Result(result),
                    Release::Outcome(outcome) => outcome,
                    Release::Discard if waited_for => dropped,
                    Release::Discard => return,
                };
                match edge.kind {
                    EdgeKind::Request => self.edge_answer(addon, *edge, &outcome),
                    EdgeKind::Response(..) | EdgeKind::Answer => {
                        let id = edge.message["id"].clone();
                        edge.message = wire::relay(&id, &outcome.to_json());
                        self.edge(next, *edge);
                    }
                    // An outcome for a message nobody answers: it is dropped.
                    EdgeKind::Notification | EdgeKind::Push => {}
                }
            }
            HeldWhat::Ask(mut ask) => match how {
                Release::Pass(params) => {
                    if let Some(params) = params {
                        ask.params = params;
                    }
                    self.ask(&agent, addon, *ask);
                }
                Release::Outcome(outcome) => self.answered_by(&agent, addon, *ask, outcome),
                Release::Discard => self.answered_by(&agent, addon, *ask, dropped),
            },
            HeldWhat::Answer(answered) => {
                let mut answered = *answered;
                answered.outcome = how.over(answered.outcome, dropped);
                self.answered(&agent, addon + 1, answered);
            }
        }
    }
}

impl Release {
    /// The outcome a held response or answer goes on with.
    fn over(self, was: addon::Outcome, dropped: addon::Outcome) -> addon::Outcome {
        match self {
            Self::Pass(None) => was,
            Self::Pass(Some(result)) => addon::Outcome::Result(result),
            Self::Outcome(outcome) => outcome,
            Self::Discard => dropped,
        }
    }
}

fn effect_name(effect: &addon::Effect) -> &'static str {
    match effect {
        addon::Effect::Call { .. } => "call",
        addon::Effect::Notify { .. } => "notify",
        addon::Effect::Append { .. } => "append",
        addon::Effect::Announce { .. } => "announce",
        addon::Effect::Ask { .. } => "ask",
        addon::Effect::AppCall { .. } => "app_call",
        addon::Effect::Tell { .. } => "tell",
        addon::Effect::Wake { .. } => "wake",
        addon::Effect::Release { .. }
        | addon::Effect::ReleaseAfter { .. }
        | addon::Effect::ReleaseWith { .. } => "release",
        addon::Effect::Discard { .. } => "discard",
        addon::Effect::Withdraw { .. } => "withdraw",
    }
}
