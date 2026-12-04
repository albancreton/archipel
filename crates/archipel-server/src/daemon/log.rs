//! Writing the session log.
//!
//! This owns the one place where a record gets its number, is stored and is sent to the
//! attached apps ([`Daemon::log`]), with what it changes in the session's summary. It also
//! owns closing what was under way when an adapter stopped or the last daemon did: open
//! requests, running turns, tool calls.

use super::{Daemon, sessions::Pending, text};
use crate::wire;
use archipel_addon_api as addon;
use archipel_core::{
    log::{LogEntry, Record},
    state::SessionState,
    store::{Mark, StoreError, SummaryChange},
};
use archipel_schema::ext;
use indexmap::IndexMap;
use serde_json::{Value, json};

/// What a record is, as the daemon's events name it: an update's kind, a request's method.
/// Never what it holds.
fn kind_of(record: &Record) -> &str {
    match record {
        Record::Update { update } => text(update, "/sessionUpdate").unwrap_or_default(),
        Record::Request { method, .. } | Record::Resolved { method, .. } => method,
    }
}

impl Daemon {
    /// Writes how a request made of the user ended into the log, which tells the attached
    /// apps. Says whether the log took it: an answer it did not take must not be handed to
    /// whoever asked (`conclude` in `pipeline`).
    pub(super) fn resolve(
        &mut self,
        root: &str,
        request: &LogEntry,
        outcome: Value,
        by: Option<String>,
    ) -> bool {
        let Record::Request {
            request_id, method, ..
        } = &request.record
        else {
            return false;
        };
        let record = Record::Resolved {
            request_id: request_id.clone(),
            method: method.clone(),
            outcome,
            resolved_by: by,
        };
        self.log(root, &request.session_id, record).is_some()
    }

    /// Closes the turns that were under way when the last daemon stopped, at start rather
    /// than when somebody opens the session: until then the list would show a session as
    /// running, or as waiting for an answer nobody can give any more.
    ///
    /// A session whose history was still being loaded from its harness is dropped: its log
    /// holds only a part, and would be taken for the whole. The harness still has it, so it
    /// is listed as the harness's and loaded afresh when an app opens it.
    ///
    /// A session its harness has deleted, whose copy the last daemon could not remove, is
    /// removed now. If that fails again, a `session/delete` still removes it without asking
    /// the harness.
    ///
    /// None of this stops the daemon from starting. What cannot be done is said, and is done
    /// when the session is next opened or deleted. Until then a half-loaded session whose
    /// copy is still there is not served ([`Daemon::set_aside`]).
    pub(super) fn close_interrupted(&mut self) {
        if let Err(error) = self.drop_half_loaded() {
            tracing::error!(
                mark = Mark::Loading.name(),
                error = %error,
                "which sessions the last daemon left half loaded could not be read at start; until it can, no session is read from the log"
            );
            self.marks_unread = true;
        }
        let deleted = self.store.marked(Mark::Deleted).unwrap_or_else(|error| {
            tracing::error!(
                mark = Mark::Deleted.name(),
                error = %error,
                "which sessions are marked could not be read at start"
            );
            Vec::new()
        });
        for session in deleted {
            if let Err(error) = self.forget(&session, addon::Removal::Deleted) {
                tracing::error!(
                    session = %session,
                    error = %error,
                    "a session deleted at its agent could not be removed; deleting it again will"
                );
                self.undeleted.insert(session);
            }
        }
        if self.marks_unread {
            // Reading a session would be refused. Its turns stay listed as running until the
            // marks can be read and the session is opened, which closes them.
            return;
        }
        // One session whose record cannot be read makes the whole list unreadable. Its
        // turns then stay listed as running until the session is opened, which closes them.
        let records = match self.store.sessions() {
            Ok(records) => records,
            Err(error) => {
                tracing::error!(
                    error = %error,
                    "the sessions could not be read at start, so a turn the last daemon left under way stays listed as running until its session is opened"
                );
                return;
            }
        };
        let unfinished: Vec<String> = records
            .into_iter()
            .filter(|record| record.state.as_deref().is_some_and(|state| state != "idle"))
            .map(|record| record.session_id)
            .filter(|session| !self.aside.contains(session))
            .collect();
        for session in unfinished {
            if let Err(error) = self.load(&session) {
                tracing::error!(
                    session = %session,
                    error = %error,
                    "a session with a turn the last daemon left under way could not be read"
                );
            }
        }
    }

    /// What an entry of a session's own changes in the title and turn state the session is
    /// listed with. The rules say where those are, and which kinds of update carry them: the
    /// others, which is nearly all of a stream, are not looked into.
    fn summary_change(&self, root: &str, session_id: &str, record: &Record) -> SummaryChange {
        let mut change = SummaryChange::default();
        let Some(session) = self.sessions.get(root) else {
            return change;
        };
        if session_id == root
            && let Record::Update { update } = record
            && text(update, "/sessionUpdate").is_some_and(|kind| self.summary_kinds.contains(kind))
        {
            let mut scratch = SessionState::default();
            if scratch.apply_update(&self.rules, update).is_ok() {
                let said = |target: &str, field: &str| {
                    let value = scratch.values.get(target)?;
                    text(value, field).map(str::to_owned)
                };
                change.title = said("sessionInfo", "/title")
                    .filter(|new| session.record.title.as_ref() != Some(new));
                change.state = said("state", "/state")
                    .filter(|new| session.record.state.as_ref() != Some(new));
            }
        }
        change
    }

    /// Drops the sessions that a daemon which stopped had half loaded from their harness. One
    /// whose copy cannot be removed is set aside, so that the part is not taken for the
    /// whole.
    ///
    /// # Errors
    /// When the store cannot say which sessions those are. None was dropped then.
    pub(super) fn drop_half_loaded(&mut self) -> Result<(), StoreError> {
        let marked = self.store.marked(Mark::Loading)?;
        self.marks_unread = false;
        for session in marked {
            // One in memory is being loaded by this daemon, or was and is still marked.
            if self.sessions.contains_key(&session) || self.aside.contains(&session) {
                continue;
            }
            if let Err(error) = self.forget(&session, addon::Removal::Forgotten) {
                tracing::error!(
                    session = %session,
                    error = %error,
                    "a session the last daemon had half loaded could not be removed; it is not served until it can be"
                );
                self.set_aside(&session);
            }
        }
        Ok(())
    }

    /// Numbers a record, stores it, and sends it to every attached app. What the record
    /// changes in the session's title or turn state is stored in the same step, so the log
    /// and the session list never disagree, whenever the daemon stops.
    pub(super) fn log(&mut self, root: &str, session_id: &str, record: Record) -> Option<LogEntry> {
        let at = self.now();
        let change = self.summary_change(root, session_id, &record);
        let stored = self
            .store
            .append_with_summary(root, session_id, &record, at, &change);
        let seq = match stored {
            Ok(seq) => seq,
            Err(error) => {
                // With a full disk every update of every turn fails: the first is an error,
                // the rest of the same session only repeat it.
                if self
                    .sessions
                    .get(root)
                    .is_some_and(|session| session.unstored)
                {
                    tracing::debug!(
                        session = %root,
                        kind = kind_of(&record),
                        error = %error,
                        "another event of the session was dropped"
                    );
                } else {
                    tracing::error!(
                        session = %root,
                        kind = kind_of(&record),
                        error = %error,
                        "an event of a session was dropped: its log cannot be written, so what the session says now is not kept"
                    );
                }
                // A history that is being loaded has a hole from here on, whatever is stored
                // after it. Whoever ends the load finds this.
                if let Some(session) = self.sessions.get_mut(root)
                    && session.adopting
                    && session.lost.is_none()
                {
                    session.lost = Some(error.clone());
                }
                // There is no request to refuse here, so the attached apps are told, once.
                if let Some(session) = self.sessions.get_mut(root)
                    && !session.unstored
                {
                    session.unstored = true;
                    let subscribers: Vec<u64> = session.subscribers.iter().copied().collect();
                    let message = wire::notification(
                        ext::NOTIFICATION_SESSION_ERROR,
                        json!(ext::SessionErrorNotification {
                            session_id: root.to_owned(),
                            code: ext::ERROR_STORAGE,
                            message: format!(
                                "the session log cannot be written, so what happens now is not kept: {error}"
                            ),
                        }),
                    );
                    for client in subscribers {
                        self.send(client, message.clone());
                    }
                }
                return None;
            }
        };
        let entry = LogEntry {
            seq,
            session_id: session_id.to_owned(),
            record,
            at,
            until: None,
        };
        tracing::trace!(
            session = %root,
            seq,
            kind = kind_of(&entry.record),
            "an entry was logged"
        );
        let session = self.sessions.get_mut(root)?;
        if session.unstored {
            tracing::info!(session = %root, seq, "a session's log is written again");
        }
        session.unstored = false;
        session.record.head_seq = seq;
        session.record.updated_at = at;
        let summary_changed = !change.is_empty();
        if change.title.is_some() {
            session.record.title = change.title;
        }
        if change.state.is_some() {
            session.record.state = change.state;
        }
        let message = wire::entry(root, &entry);
        let subscribers: Vec<u64> = session.subscribers.iter().copied().collect();
        for client in subscribers {
            match &mut self.replaying {
                // This app is in the middle of a replay: the entry comes after it.
                Some(replaying) if replaying.client == client => {
                    replaying.later.push(message.clone());
                }
                _ => self.send(client, message.clone()),
            }
        }
        if summary_changed {
            self.announce(root);
        }
        Some(entry)
    }

    /// Writes a session's setup values into its log, so the log alone can rebuild them.
    /// They arrive in the response to `session/new`, `session/resume` or
    /// `session/set_config_option`, not as updates.
    pub(super) fn log_setup(&mut self, root: &str, result: &Value) {
        for (field, kind) in [
            ("configOptions", "config_option_update"),
            ("availableCommands", "available_commands_update"),
        ] {
            if let Some(value) = result.get(field) {
                let update = wire::own_update(json!({"sessionUpdate": kind, field: value}));
                self.log(root, root, Record::Update { update });
            }
        }
    }

    /// Closes what was in flight when a session lost its adapter: pending requests are
    /// cancelled, and a turn that was running is reported as stopped.
    pub(super) fn end_turn(&mut self, root: &str, why: &str) {
        let Some(session) = self.sessions.get_mut(root) else {
            return;
        };
        let pending: Vec<Pending> = session
            .pending
            .drain(..)
            .map(|(_, pending)| pending)
            .collect();
        let was_busy = session
            .record
            .state
            .as_deref()
            .is_some_and(|state| state != "idle");
        let agent_id = session.record.agent_id.clone();
        if was_busy || !pending.is_empty() {
            tracing::info!(
                session = %root,
                agent = %agent_id,
                reason = why,
                turn = was_busy,
                requests = pending.len(),
                "what was under way in a session is over: its adapter is gone"
            );
        }
        for pending in pending {
            if let Record::Request {
                request_id, method, ..
            } = &pending.entry.record
            {
                self.requests.remove(request_id);
                let outcome = wire::cancelled_as_logged(method);
                self.resolve(root, &pending.entry, outcome, Some("daemon".to_owned()));
            }
            // An addon that asked is told; an adapter that asked is gone.
            let outcome = wire::cancelled(&pending.ask.method);
            self.deliver(&agent_id, &pending.ask.asker, &outcome);
        }
        if was_busy {
            self.cancel_open_tool_calls(root);
            for update in [
                json!({"sessionUpdate": "notice", "severity": "error", "title": "The turn was interrupted", "description": why}),
                json!({"sessionUpdate": "state_update", "state": "idle", "stopReason": "cancelled", "background": []}),
            ] {
                let update = wire::own_update(update);
                self.log(root, root, Record::Update { update });
            }
        }
    }

    /// Marks tool calls that were still waiting or running as cancelled. Their turn is over,
    /// and the agent that would have finished them is gone.
    fn cancel_open_tool_calls(&mut self, root: &str) {
        let entries = self.store.after(root, 0).unwrap_or_else(|error| {
            tracing::warn!(
                session = %root,
                error = %error,
                "the tool calls an interrupted turn left open stay open: the session's log could not be read"
            );
            Vec::new()
        });
        let mut sessions: IndexMap<String, SessionState> = IndexMap::new();
        for entry in &entries {
            let state = sessions.entry(entry.session_id.clone()).or_default();
            let _ = match &entry.record {
                Record::Update { update } => state.apply_update(&self.rules, update),
                Record::Request {
                    request_id,
                    method,
                    params,
                    ..
                } => state.apply_request(&self.rules, request_id, method, params),
                Record::Resolved { .. } => continue,
            };
        }
        let mut open = Vec::new();
        for (session_id, state) in &sessions {
            for (id, call) in state.collections.get("toolCall").into_iter().flatten() {
                if matches!(
                    text(call, "/status"),
                    Some("pending" | "in_progress" | "paused")
                ) {
                    open.push((session_id.clone(), id.clone()));
                }
            }
        }
        for (session_id, id) in open {
            let update = wire::own_update(
                json!({"sessionUpdate": "tool_call_update", "toolCallId": id, "status": "cancelled"}),
            );
            self.log(root, &session_id, Record::Update { update });
        }
    }
}
