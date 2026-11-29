//! Sessions leaving the daemon.
//!
//! This owns the ways a session goes: deleted by an app (`session/delete`), pruned because
//! nobody touched it for the retention time, or dropped after a load from its harness that
//! failed. They all end in [`Daemon::forget`], which tells whoever waited and every addon.

use super::{
    Daemon,
    adapters::{Call, Ready},
    addons::HeldWhat,
    catalogue::HarnessSession,
    now,
    pipeline::What,
    text,
};
use crate::wire;
use archipel_addon_api as addon;
use archipel_core::store::StoreError;
use archipel_schema::ext::{self, Scope};
use serde_json::{Value, json};

impl Daemon {
    /// Forgets a session entirely: store and memory. Whoever waited on it is told, and so
    /// is every addon.
    ///
    /// # Errors
    /// When the store cannot remove it. Nothing is forgotten then: a session that is still
    /// in the store would come back in the next list.
    pub(super) fn forget(&mut self, root: &str, why: addon::Removal) -> Result<(), StoreError> {
        let stored = self.store.session(root).unwrap_or_else(|error| {
            tracing::warn!(
                session = %root,
                error = %error,
                "a session that is being removed could not be read first"
            );
            None
        });
        self.store.delete_session(root)?;
        self.undeleted.remove(root);
        let session = self.sessions.remove(root);
        let agent_id = match (&session, stored) {
            (Some(session), _) => session.record.agent_id.clone(),
            (None, Some(record)) => record.agent_id,
            // Neither in memory nor in the store: there was nothing to forget.
            (None, None) => return Ok(()),
        };
        let subagents: Vec<String> = self
            .roots
            .iter()
            .filter(|(id, of)| *of == root && *id != root)
            .map(|(id, _)| id.clone())
            .collect();
        self.roots.retain(|_, of| of != root);
        self.requests.retain(|_, of| of != root);
        tracing::info!(
            session = %root,
            agent = %agent_id,
            why = ?why,
            subagents = subagents.len(),
            "a session was removed from the daemon's log"
        );
        let gone = "the session was removed";
        if let Some(session) = session {
            // An addon that asked the user something is told; an adapter is too.
            for (_, pending) in session.pending {
                let outcome = wire::cancelled(&pending.ask.method);
                self.deliver(&agent_id, &pending.ask.asker, &outcome);
            }
            for (client, message) in session.queued {
                if let Some(id) = message.get("id") {
                    self.refuse(client, id, wire::INVALID_PARAMS, gone);
                }
            }
        }
        // What addons held for the session ends with it.
        let of_session = |params: &Value| {
            text(params, "/sessionId")
                .is_some_and(|id| id == root || subagents.iter().any(|sub| sub == id))
        };
        let held: Vec<u64> = self
            .held
            .iter()
            .filter(|(_, held)| match &held.what {
                HeldWhat::Request(sent) | HeldWhat::Response(sent, _) => of_session(&sent.params),
                HeldWhat::Ask(ask) => of_session(&ask.params),
                HeldWhat::Answer(answered) => of_session(&answered.ask.params),
                HeldWhat::OneWay(message) => match &message.what {
                    What::Update(session_id) => {
                        session_id == root || subagents.iter().any(|sub| sub == session_id)
                    }
                    _ => of_session(&message.body),
                },
                HeldWhat::Method(_) | HeldWhat::Edge(_) => false,
            })
            .map(|(id, _)| *id)
            .collect();
        for id in held {
            match self.held.remove(&id).map(|held| (held.agent, held.what)) {
                Some((agent, HeldWhat::Request(sent) | HeldWhat::Response(sent, _))) => {
                    self.fail(&agent, sent.call, gone);
                }
                Some((agent, HeldWhat::Ask(ask))) => {
                    self.deliver(&agent, &ask.asker, &wire::cancelled(&ask.method));
                }
                Some((agent, HeldWhat::Answer(answered))) => {
                    let outcome = wire::cancelled(&answered.ask.method);
                    self.deliver(&agent, &answered.ask.asker, &outcome);
                }
                _ => {}
            }
        }
        for index in 0..self.addons.len() {
            self.hook(index, &agent_id, false, |addon, cx, agent| {
                let removed = addon::RemovedSession {
                    session_id: root,
                    subagents: &subagents,
                    agent,
                    why,
                };
                addon.session_removed(cx, &removed);
            });
        }
        Ok(())
    }

    /// A session that was being loaded from its harness could not be: the part the daemon
    /// has is dropped, so that no half-empty log is taken for the session.
    pub(super) fn load_failed(&mut self, root: &str) {
        let Some(session) = self.sessions.get(root) else {
            return;
        };
        let (forked, record) = (session.forked, session.record.clone());
        tracing::warn!(
            session = %root,
            agent = %record.agent_id,
            forked,
            "a session could not be loaded from its harness; the part that was loaded is dropped"
        );
        if let Err(error) = self.forget(root, addon::Removal::Forgotten) {
            tracing::error!(
                session = %root,
                error = %error,
                "a session that could not be loaded from its harness could not be removed either"
            );
            return;
        }
        if forked {
            // The app that asked for the copy was given its id. The copy is gone again.
            self.tell_removed(root);
        } else {
            // Still the harness's own, as it was listed: it can be opened again.
            let known = HarnessSession {
                agent: record.agent_id,
                cwd: record.cwd,
                title: record.title,
            };
            self.harness.insert(root.to_owned(), known);
        }
    }

    /// Tells every app that a session is gone.
    fn tell_removed(&mut self, session_id: &str) {
        let message = wire::notification(
            ext::NOTIFICATION_SESSIONS_REMOVED,
            json!(ext::SessionsRemovedNotification {
                session_id: session_id.to_owned(),
            }),
        );
        let clients: Vec<u64> = self.clients.keys().copied().collect();
        for client in clients {
            self.send(client, message.clone());
        }
    }

    /// Removes sessions nobody has touched for longer than the retention time. The harness
    /// still has them, so they stay listed and can be adopted again.
    pub(super) fn prune(&mut self) {
        let Some(retention) = self.retention else {
            return;
        };
        let limit = now().saturating_sub(retention);
        // Sessions that cannot be listed are not pruned this time; the next hour tries again.
        let records = match self.store.sessions() {
            Ok(records) => records,
            Err(error) => {
                tracing::error!(
                    error = %error,
                    "no session was pruned: the sessions could not be read"
                );
                return;
            }
        };
        let old: Vec<String> = records
            .into_iter()
            .filter(|record| record.updated_at < limit)
            .map(|record| record.session_id)
            .filter(|id| {
                // One that is in use stays: live, watched, or being woken for a request.
                self.sessions.get(id).is_none_or(|session| {
                    !session.live
                        && !session.resuming
                        && session.subscribers.is_empty()
                        && session.queued.is_empty()
                        && session.pending.is_empty()
                })
            })
            .collect();
        if !old.is_empty() {
            tracing::info!(
                sessions = old.len(),
                "sessions nobody touched for the retention time are pruned"
            );
        }
        for root in old {
            if let Err(error) = self.forget(&root, addon::Removal::Pruned) {
                tracing::error!(
                    session = %root,
                    error = %error,
                    "a session could not be pruned"
                );
            }
        }
    }

    /// Deletes a session at its harness. Once the harness agrees, the daemon drops its own
    /// copy too. The session need not be loaded or live for this. It cannot be undone, so it
    /// needs the admin scope: an app that may prompt in a session may not remove it.
    pub(super) fn delete(&mut self, client: u64, id: Value, message: &Value) {
        if !self.allowed(client, &id, Scope::Admin) {
            return;
        }
        let session = text(message, "/params/sessionId")
            .unwrap_or_default()
            .to_owned();
        if self.undeleted.contains(&session) {
            // The harness has deleted it already. Only the daemon's copy is left.
            return match self.removed(&session) {
                Ok(()) => self.reply(client, &id, json!({})),
                Err(error) => self.refuse_unstored(client, &id, &error),
            };
        }
        if self.refused_as_held(client, &id, &session) {
            return;
        }
        let Some((_, agent)) = self.whose_for(client, &id, &session) else {
            return;
        };
        match self.ensure_ready(&agent, client, message) {
            Ready::Later => {}
            Ready::No(why) => self.refuse(client, &id, wire::INTERNAL_ERROR, &why),
            Ready::Yes => {
                let params = message.get("params").cloned().unwrap_or(Value::Null);
                let call = Call::Delete {
                    client,
                    id,
                    session,
                };
                self.call(&agent, call, "session/delete", params);
            }
        }
    }

    /// A session is gone at its harness: drop it here and tell every app.
    ///
    /// # Errors
    /// When the store cannot remove it. No app is told then, since the session is still
    /// listed.
    pub(super) fn removed(&mut self, session_id: &str) -> Result<(), StoreError> {
        self.harness.remove(session_id);
        // Only a whole session has a log of its own; a subagent's is part of its root's.
        if self
            .roots
            .get(session_id)
            .is_some_and(|root| root != session_id)
        {
            return Ok(());
        }
        self.forget(session_id, addon::Removal::Deleted)?;
        self.tell_removed(session_id);
        Ok(())
    }
}
