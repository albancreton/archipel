//! Sessions: finding one, whose it is, and what an app asks about it.
//!
//! This owns a session in memory ([`Session`]) and how it gets there: read from the log, or
//! adopted from its harness. It owns the checks on who a session belongs to and who else has
//! it open, and the requests about one session: a new one, a copy, its options, and anything
//! that is passed to its adapter, waking the session first.

use super::{
    Daemon,
    adapters::{Call, Ready},
    catalogue::HarnessSession,
    now,
    pipeline::Ask,
    text,
};
use crate::wire;
use archipel_addon_api as addon;
use archipel_core::{
    log::{LogEntry, Record},
    store::{Mark, SessionRecord, StoreError},
};
use archipel_schema::ext::{self, Scope};
use indexmap::IndexMap;
use serde_json::{Value, json};
use std::collections::BTreeSet;

pub(super) struct Session {
    pub(super) record: SessionRecord,
    /// An adapter process holds the session.
    pub(super) live: bool,
    /// The daemon has asked the adapter to resume the session and waits for the answer.
    pub(super) resuming: bool,
    /// The session's history is being loaded from the harness. Until that is done its log is
    /// incomplete, so apps that want it wait.
    pub(super) adopting: bool,
    /// The session is a copy the daemon asked the harness to make (`session/fork`).
    pub(super) forked: bool,
    /// App requests held back until the session is live again.
    pub(super) queued: Vec<(u64, Value)>,
    /// Attached apps.
    pub(super) subscribers: BTreeSet<u64>,
    /// Requests from the agent that nobody has answered, by request id.
    pub(super) pending: IndexMap<String, Pending>,
    /// The last write to the session's log failed, and the attached apps have been told.
    pub(super) unstored: bool,
    /// The first write to the session's log that failed while its history was being loaded.
    /// A write that works afterwards does not undo it: the history has a hole.
    pub(super) lost: Option<StoreError>,
}

pub(super) struct Pending {
    pub(super) ask: Ask,
    pub(super) entry: LogEntry,
}

impl Daemon {
    // ---- sessions and the log --------------------------------------------------------------

    /// Finds the root session of `session_id`, reading it from the store if it is not in
    /// memory. `None` when there is no such session.
    ///
    /// A session that was set aside ([`Daemon::set_aside`]) is not read: removing its copy
    /// is tried again, and when that works it is the harness's, to be loaded afresh.
    ///
    /// # Errors
    /// When the store cannot be read. A session whose log cannot be read is not loaded: its
    /// open requests and its subagents would be missed. Nor is any session while the store
    /// cannot say which ones are half loaded, or one whose partial copy cannot be removed.
    pub(super) fn load(&mut self, session_id: &str) -> Result<Option<String>, StoreError> {
        if let Some(root) = self.roots.get(session_id) {
            return Ok(Some(root.clone()));
        }
        if self.marks_unread {
            self.drop_half_loaded()?;
        }
        if self.aside.contains(session_id) {
            self.reclaim(session_id)?;
            return Ok(None);
        }
        let Some(record) = self.store.session(session_id)? else {
            return Ok(None);
        };
        let entries = self.store.after(session_id, 0)?;
        self.roots
            .insert(session_id.to_owned(), session_id.to_owned());
        let mut unanswered: IndexMap<String, LogEntry> = IndexMap::new();
        for entry in entries {
            match &entry.record {
                Record::Update { update } => {
                    if let Some(child) = subagent_session(update) {
                        self.roots.insert(child.to_owned(), session_id.to_owned());
                    }
                }
                Record::Request { request_id, .. } => {
                    unanswered.insert(request_id.clone(), entry);
                }
                Record::Resolved { request_id, .. } => {
                    unanswered.shift_remove(request_id);
                }
            }
        }
        self.sessions.insert(
            session_id.to_owned(),
            Session {
                record,
                live: false,
                resuming: false,
                adopting: false,
                forked: false,
                queued: Vec::new(),
                subscribers: BTreeSet::new(),
                pending: IndexMap::new(),
                unstored: false,
                lost: None,
            },
        );
        tracing::debug!(
            session = %session_id,
            unanswered = unanswered.len(),
            "a session was read from the log"
        );
        // Whatever was in flight when the previous daemon stopped is over.
        for request in unanswered.values() {
            if let Record::Request { method, .. } = &request.record {
                let outcome = wire::cancelled_as_logged(method);
                self.resolve(session_id, request, outcome, Some("daemon".to_owned()));
            }
        }
        self.end_turn(session_id, "the daemon was restarted");
        Ok(Some(session_id.to_owned()))
    }

    /// Gets a session ready for an app: finds it in memory or in the store, or starts adopting
    /// it from its harness. Returns the root session id when the app's request can go ahead.
    /// Otherwise the request has been refused, or put aside to come back later.
    pub(super) fn open(
        &mut self,
        client: u64,
        id: &Value,
        session_id: &str,
        message: &Value,
    ) -> Option<String> {
        let loaded = match self.load(session_id) {
            Ok(loaded) => loaded,
            Err(error) => {
                self.refuse_unstored(client, id, &error);
                return None;
            }
        };
        if let Some(root) = loaded {
            if let Some(session) = self.sessions.get_mut(&root)
                && session.adopting
            {
                session.queued.push((client, message.clone()));
                return None;
            }
            return Some(root);
        }
        let Some(known) = self.harness.get(session_id).cloned() else {
            self.refuse(
                client,
                id,
                wire::INVALID_PARAMS,
                "unknown session; list the sessions first",
            );
            return None;
        };
        // Adopting starts the harness, so reading alone does not allow it.
        if !self.allowed(client, id, Scope::Interact) {
            return None;
        }
        match self.ensure_ready(&known.agent, client, message) {
            Ready::Later => {}
            Ready::No(why) => self.refuse(client, id, wire::INTERNAL_ERROR, &why),
            Ready::Yes => {
                let at = now();
                let record = SessionRecord {
                    session_id: session_id.to_owned(),
                    agent_id: known.agent.clone(),
                    cwd: known.cwd,
                    title: known.title,
                    state: None,
                    setup: json!({}),
                    head_seq: 0,
                    created_at: at,
                    updated_at: at,
                };
                if let Err(error) = self.store_loading(&record) {
                    self.refuse_unstored(client, id, &error);
                    return None;
                }
                let params = resume_params(&record, true);
                self.harness.remove(session_id);
                self.roots
                    .insert(session_id.to_owned(), session_id.to_owned());
                self.sessions.insert(
                    session_id.to_owned(),
                    Session {
                        record,
                        live: false,
                        resuming: true,
                        adopting: true,
                        forked: false,
                        queued: vec![(client, message.clone())],
                        subscribers: BTreeSet::new(),
                        pending: IndexMap::new(),
                        unstored: false,
                        lost: None,
                    },
                );
                tracing::info!(
                    session = %session_id,
                    agent = %known.agent,
                    "a session of a harness is adopted: its history is asked for"
                );
                let call = Call::Resume {
                    root: session_id.to_owned(),
                };
                self.call(&known.agent, call, "session/resume", params);
            }
        }
        None
    }

    /// Removes the copy of a session that was set aside, which could not be removed before.
    /// The session is then its harness's, as it was before the daemon began to load it.
    ///
    /// # Errors
    /// When the copy still cannot be removed, or cannot be read.
    fn reclaim(&mut self, session_id: &str) -> Result<(), StoreError> {
        let stored = self.store.session(session_id)?;
        self.forget(session_id, addon::Removal::Forgotten)?;
        if let Some(record) = stored {
            // What its harness listed since is newer than what the copy said.
            self.harness
                .entry(session_id.to_owned())
                .or_insert(HarnessSession {
                    agent: record.agent_id,
                    cwd: record.cwd,
                    title: record.title,
                });
        }
        Ok(())
    }

    /// Stores a session whose history is about to be loaded from its harness. It is marked
    /// first: a session is never in the store half loaded and unmarked, whenever the daemon
    /// stops. A mark left without its session is cleared when the next daemon starts.
    ///
    /// # Errors
    /// When the store cannot be written.
    pub(super) fn store_loading(&mut self, record: &SessionRecord) -> Result<(), StoreError> {
        self.store
            .set_mark(&record.session_id, Mark::Loading, true)?;
        self.store.put_session(record)
    }

    pub(super) fn new_session(&mut self, client: u64, id: Value, message: &Value) {
        let agent = text(message, "/params/_meta/archipel/agentId")
            .map(str::to_owned)
            .or_else(|| self.agents.keys().next().cloned())
            .filter(|agent| self.agents.contains_key(agent));
        let Some(agent) = agent else {
            return self.refuse(client, &id, wire::INVALID_PARAMS, "no such agent");
        };
        match self.ensure_ready(&agent, client, message) {
            Ready::Yes => {
                let params = message.get("params").cloned().unwrap_or(Value::Null);
                let cwd = text(&params, "/cwd").unwrap_or_default().to_owned();
                // Kept to resume the session later with the same servers and directories.
                let mut setup = json!({});
                for field in ["mcpServers", "additionalDirectories"] {
                    if let Some(value) = params.get(field) {
                        setup[field] = value.clone();
                    }
                }
                let call = Call::New {
                    client,
                    id,
                    agent: agent.clone(),
                    cwd,
                    setup,
                };
                self.call(&agent, call, "session/new", params);
            }
            Ready::Later => {}
            Ready::No(why) => self.refuse(client, &id, wire::INTERNAL_ERROR, &why),
        }
    }

    /// Passes an app's request about a session to the adapter that holds it.
    pub(super) fn forward(&mut self, client: u64, id: Value, session_id: &str, message: Value) {
        // This comes before anything is loaded: a refused request starts nothing.
        if self.refused_as_held(client, &id, session_id) {
            return;
        }
        let Some(root) = self.open(client, &id, session_id, &message) else {
            return;
        };
        let Some(session) = self.sessions.get(&root) else {
            return;
        };
        let agent = session.record.agent_id.clone();
        // A turn whose log cannot be written would be lost, the user's message with it. So a
        // write is tried before the agent gets the message.
        if text(&message, "/method") == Some("session/prompt")
            && let Err(error) = self.store.put_session(&session.record)
        {
            return self.refuse_unstored(client, &id, &error);
        }
        if session.live {
            let method = text(&message, "/method").unwrap_or_default().to_owned();
            let params = message.get("params").cloned().unwrap_or(Value::Null);
            return self.call(&agent, Call::Forward { client, id }, &method, params);
        }
        // Not live: start the adapter if needed, resume the session there, then try again.
        match self.ensure_ready(&agent, client, &message) {
            Ready::Later => {}
            Ready::No(why) => self.refuse(client, &id, wire::INTERNAL_ERROR, &why),
            Ready::Yes => {
                let Some(session) = self.sessions.get_mut(&root) else {
                    return;
                };
                session.queued.push((client, message));
                if !session.resuming {
                    session.resuming = true;
                    let params = resume_params(&session.record, false);
                    self.call(&agent, Call::Resume { root }, "session/resume", params);
                }
            }
        }
    }

    /// The root session and the agent of a session, whether it is in the log or only in a
    /// harness's list.
    ///
    /// # Errors
    /// When the store cannot be read.
    fn whose(&mut self, session_id: &str) -> Result<Option<(String, String)>, StoreError> {
        Ok(match self.load(session_id)? {
            Some(root) => self
                .sessions
                .get(&root)
                .map(|session| (root.clone(), session.record.agent_id.clone())),
            None => self
                .harness
                .get(session_id)
                .map(|known| (session_id.to_owned(), known.agent.clone())),
        })
    }

    /// [`Daemon::whose`] for an app's request: one about a session nobody knows, or whose
    /// log cannot be read, is refused here.
    pub(super) fn whose_for(
        &mut self,
        client: u64,
        id: &Value,
        session_id: &str,
    ) -> Option<(String, String)> {
        match self.whose(session_id) {
            Ok(Some(found)) => Some(found),
            Ok(None) => {
                let why = "unknown session; list the sessions first";
                self.refuse(client, id, wire::INVALID_PARAMS, why);
                None
            }
            Err(error) => {
                self.refuse_unstored(client, id, &error);
                None
            }
        }
    }

    /// The agent a session id belongs to already, if that is another than `agent`. A harness
    /// names its sessions itself, and the daemon knows a session by that name alone: two
    /// agents that give out the same id must not end up writing into one log.
    fn other_owner(&self, session_id: &str, agent: &str) -> Option<String> {
        if let Some(root) = self.roots.get(session_id) {
            let owner = &self.sessions.get(root)?.record.agent_id;
            // Another session's subagent has the id: that is not this agent's to take either.
            return (owner != agent || root != session_id).then(|| owner.clone());
        }
        let stored = self.store.session(session_id).unwrap_or_else(|error| {
            tracing::warn!(
                session = %session_id,
                error = %error,
                "whether another agent has a session of this id could not be read"
            );
            None
        })?;
        (stored.agent_id != agent).then_some(stored.agent_id)
    }

    /// Refuses an app's request for a new session whose id another agent's session has,
    /// before anything is changed. Says whether it did.
    pub(super) fn refused_as_taken(
        &mut self,
        client: u64,
        id: &Value,
        session_id: &str,
        agent: &str,
    ) -> bool {
        let Some(owner) = self.other_owner(session_id, agent) else {
            return false;
        };
        tracing::warn!(
            session = %session_id,
            agent = %agent,
            owner = %owner,
            "a new session was refused: another agent's session has its id"
        );
        let why = format!(
            "the agent gave the session an id that a session of the agent `{owner}` has ({session_id})"
        );
        self.refuse(client, id, wire::INTERNAL_ERROR, &why);
        true
    }

    /// Whether a session is this agent's to speak for.
    pub(super) fn owns(&self, agent_id: &str, session_id: &str) -> bool {
        self.roots
            .get(session_id)
            .and_then(|root| self.sessions.get(root))
            .is_some_and(|session| session.record.agent_id == agent_id)
    }

    /// Refuses a request about a session that another process of the harness has open, and
    /// says whether it did. Two processes on one session do not see each other's turns, and
    /// the harness keeps only one of the two branches for later readers. So the daemon does
    /// not become the second one.
    pub(super) fn refused_as_held(&mut self, client: u64, id: &Value, session_id: &str) -> bool {
        // A session that cannot be read is refused for that reason by whoever opens it next.
        let Some(held) = self
            .whose(session_id)
            .ok()
            .flatten()
            .and_then(|(root, agent)| self.held_elsewhere(&agent, &root))
        else {
            return false;
        };
        tracing::debug!(
            app = client,
            session = %session_id,
            pid = held.pid,
            "an app's request was refused: another process of the harness has the session open"
        );
        let message = format!(
            "this session is open in another process of the agent (pid {}{}); fork it to continue here",
            held.pid,
            held.status
                .as_deref()
                .map(|status| format!(", {status}"))
                .unwrap_or_default()
        );
        self.send(
            client,
            wire::error_with(id, ext::ERROR_OPEN_ELSEWHERE, &message, json!(held)),
        );
        true
    }

    /// Passes `session/options` (the settings a session would start with) to the agent it is
    /// about: the session's own when one is named, else the one under `_meta.archipel.agentId`,
    /// else the first. The protocol says the call resumes nothing, so a session is not woken
    /// for it, and one that is open elsewhere can still be asked about.
    pub(super) fn options(&mut self, client: u64, id: Value, message: &Value) {
        let agent = match text(message, "/params/sessionId").map(str::to_owned) {
            Some(session) => match self.whose_for(client, &id, &session) {
                Some((_, agent)) => agent,
                None => return,
            },
            None => {
                let named = text(message, "/params/_meta/archipel/agentId")
                    .map(str::to_owned)
                    .or_else(|| self.agents.keys().next().cloned())
                    .filter(|agent| self.agents.contains_key(agent));
                match named {
                    Some(agent) => agent,
                    None => return self.refuse(client, &id, wire::INVALID_PARAMS, "no such agent"),
                }
            }
        };
        match self.ensure_ready(&agent, client, message) {
            Ready::Later => {}
            Ready::No(why) => self.refuse(client, &id, wire::INTERNAL_ERROR, &why),
            Ready::Yes => {
                let params = message.get("params").cloned().unwrap_or(Value::Null);
                self.call(
                    &agent,
                    Call::Forward { client, id },
                    "session/options",
                    params,
                );
            }
        }
    }

    /// Another process of the harness that has the session open, if the agent can tell.
    pub(super) fn elsewhere(
        &self,
        agent: &str,
        session_id: &str,
    ) -> Option<archipel_agents::Elsewhere> {
        self.agents.get(agent)?.spec.launcher.elsewhere(session_id)
    }

    /// Who else has the session open, when that stops the daemon from acting on it.
    pub(super) fn held_elsewhere(&self, agent: &str, root: &str) -> Option<ext::OpenElsewhere> {
        if self.share {
            return None;
        }
        let other = self.elsewhere(agent, root)?;
        Some(ext::OpenElsewhere {
            session_id: root.to_owned(),
            pid: other.pid,
            status: other.status,
            client: other.client,
        })
    }

    /// Makes a copy of a session to continue with: a new session with the same history, which
    /// only this daemon has open. The original is left as it is, for whoever else has it.
    pub(super) fn fork(&mut self, client: u64, id: Value, message: &Value) {
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        let source = text(&params, "/sessionId").unwrap_or_default();
        // The session need not be loaded here: the harness copies it from its own transcript.
        let loaded = match self.load(source) {
            Ok(loaded) => loaded,
            Err(error) => return self.refuse_unstored(client, &id, &error),
        };
        let known = match loaded {
            Some(root) => self.sessions.get(&root).map(|session| {
                (
                    session.record.agent_id.clone(),
                    session.record.cwd.clone(),
                    session.record.setup.clone(),
                )
            }),
            None => self
                .harness
                .get(source)
                .map(|known| (known.agent.clone(), known.cwd.clone(), json!({}))),
        };
        let Some((agent, cwd, setup)) = known else {
            return self.refuse(
                client,
                &id,
                wire::INVALID_PARAMS,
                "unknown session; list the sessions first",
            );
        };
        match self.ensure_ready(&agent, client, message) {
            Ready::Later => {}
            Ready::No(why) => self.refuse(client, &id, wire::INTERNAL_ERROR, &why),
            Ready::Yes => {
                let mut params = params;
                if params.get("cwd").is_none() {
                    params["cwd"] = cwd.as_str().into();
                }
                if params.get("mcpServers").is_none() {
                    params["mcpServers"] = setup
                        .get("mcpServers")
                        .cloned()
                        .unwrap_or_else(|| json!([]));
                }
                let cwd = text(&params, "/cwd").unwrap_or(&cwd).to_owned();
                let call = Call::Fork {
                    client,
                    id,
                    agent: agent.clone(),
                    cwd,
                    setup,
                };
                self.call(&agent, call, "session/fork", params);
            }
        }
    }
}

/// The params to resume a session at its adapter, with or without a replay of its history.
pub(super) fn resume_params(record: &SessionRecord, replay: bool) -> Value {
    let mut params = json!({
        "sessionId": record.session_id,
        "cwd": record.cwd,
        "mcpServers": record.setup.get("mcpServers").cloned().unwrap_or_else(|| json!([])),
    });
    if let Some(directories) = record.setup.get("additionalDirectories") {
        params["additionalDirectories"] = directories.clone();
    }
    if replay {
        params["replayFrom"] = json!({"type": "start"});
    }
    params
}

/// The child session id that a `subagent_update` announces.
pub(super) fn subagent_session(update: &Value) -> Option<&str> {
    (text(update, "/sessionUpdate") == Some("subagent_update"))
        .then(|| text(update, "/sessionId"))
        .flatten()
}
