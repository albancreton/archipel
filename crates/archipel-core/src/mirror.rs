//! What a client of the daemon holds for one session, and how the daemon's messages change it.
//!
//! This is the reference for client SDKs: ACP v2 messages go through the state rules; the
//! daemon's own additions (sequence numbers, answered requests) are handled here.

use crate::{
    json,
    state::{ApplyError, Change, Conversation, Direction, ItemRef, REQUEST_TARGET},
};
use archipel_schema::{ext, rules::RuleSet};
use serde_json::Value;

/// A client's copy of one session, including its subagents' child sessions.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Mirror {
    pub conversation: Conversation,
    /// The newest sequence number received. Sent as `afterSeq` when attaching again.
    ///
    /// It also counts a message that [`Mirror::received`] could not apply. Such a message
    /// changes nothing, and it would fail the same way if the daemon sent it again, so the
    /// mirror goes on from after it instead of asking for it at every reconnect.
    pub seq: u64,
}

impl Mirror {
    /// Forgets everything, before a full replay.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Notes a request this client sent, so the response can be applied when it arrives.
    ///
    /// # Errors
    /// When a state rule cannot be applied.
    pub fn sent(&mut self, rules: &RuleSet, message: &Value) -> Result<Vec<Change>, ApplyError> {
        if message.get("method").is_none() {
            // An answer to the agent. The daemon confirms it with `_archipel/request/resolved`,
            // because another client may have answered first.
            return Ok(Vec::new());
        }
        self.conversation
            .apply_message(rules, Direction::Out, message)
    }

    /// Applies a message from the daemon.
    ///
    /// # Errors
    /// When a state rule cannot be applied. The conversation is then as it was, and `seq`
    /// has moved past the message.
    pub fn received(
        &mut self,
        rules: &RuleSet,
        message: &Value,
    ) -> Result<Vec<Change>, ApplyError> {
        let params = message.get("params").unwrap_or(&Value::Null);
        if let Some(seq) = seq_of(message) {
            self.seq = self.seq.max(seq);
        }
        if params
            .pointer("/update/sessionUpdate")
            .and_then(Value::as_str)
            == Some("replay_complete")
        {
            // Marks the end of a replay. It says nothing about the session itself.
            return Ok(Vec::new());
        }
        let session_id = params.get("sessionId").and_then(Value::as_str);
        match (message.get("method").and_then(Value::as_str), session_id) {
            (Some(ext::NOTIFICATION_REQUEST_RESOLVED), Some(session_id)) => {
                let Some(id) = params.get("requestId").and_then(json::id_string) else {
                    return Ok(Vec::new());
                };
                let session = self.conversation.session_mut(session_id);
                if !session.requests.contains_key(&id)
                    && let (Some(method), Some(request)) = (
                        params.get("method").and_then(Value::as_str),
                        params.get("params"),
                    )
                {
                    session.apply_request(rules, &id, method, request)?;
                }
                let outcome = params.get("outcome").cloned().unwrap_or(Value::Null);
                if !session.resolve_request(&id, outcome) {
                    // An answer to a request this mirror never saw, and that does not say
                    // what the request was. There is nothing to show.
                    return Ok(Vec::new());
                }
                Ok(vec![Change::Item(ItemRef {
                    target: REQUEST_TARGET.to_owned(),
                    id,
                })])
            }
            (Some(method), Some(session_id)) if message.get("id").is_some() => {
                let Some(id) = message.get("id").and_then(json::id_string) else {
                    return Ok(Vec::new());
                };
                let session = self.conversation.session_mut(session_id);
                if session.requests.contains_key(&id) {
                    // Sent again after a reconnect so it can be answered on this connection.
                    return Ok(Vec::new());
                }
                // Keep the request as the agent sent it, without the daemon's position mark,
                // so that it is the same whether it was seen live or in a replay.
                let mut params = params.clone();
                if let Some(meta) = params.get_mut("_meta").and_then(Value::as_object_mut) {
                    meta.remove(ext::META_KEY);
                    if meta.is_empty()
                        && let Some(object) = params.as_object_mut()
                    {
                        object.remove("_meta");
                    }
                }
                session.apply_request(rules, &id, method, &params)
            }
            _ => self
                .conversation
                .apply_message(rules, Direction::In, message),
        }
    }
}

/// The log position the daemon put on a message, if any.
#[must_use]
pub fn seq_of(message: &Value) -> Option<u64> {
    message
        .pointer("/params/_meta/archipel/seq")
        .and_then(Value::as_u64)
}

/// The session whose log a message from the daemon belongs to.
///
/// For a subagent's messages this is the parent the user talks to, not the child session.
#[must_use]
pub fn root_of(message: &Value) -> Option<&str> {
    message
        .pointer("/params/_meta/archipel/rootSessionId")
        .or_else(|| message.pointer("/params/sessionId"))
        .and_then(Value::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn asked(seq: u64, id: &str, subject: Value) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "method": "session/request_permission", "params": {
            "sessionId": "s", "title": "May I?", "subject": subject,
            "options": [{"optionId": "y", "kind": "allow_once", "name": "Yes"}],
            "_meta": {"archipel": {"seq": seq}}}})
    }

    #[test]
    fn a_request_about_a_command_reaches_the_mirror_live_and_in_a_replay() {
        let rules = RuleSet::pinned();
        let command = json!({"type": "command", "command": "make", "cwd": "/work"});
        let mut live = Mirror::default();
        live.received(&rules, &asked(1, "r1", command.clone()))
            .expect("applies");
        assert_eq!(
            live.conversation.sessions["s"].pending_requests().count(),
            1
        );
        assert_eq!(live.seq, 1);

        // A replay sends an answered request as its answer, with the request inside.
        let resolved = json!({"jsonrpc": "2.0", "method": ext::NOTIFICATION_REQUEST_RESOLVED, "params": {
            "sessionId": "s", "requestId": "r1", "method": "session/request_permission",
            "params": asked(1, "r1", command)["params"].clone(),
            "outcome": {"outcome": {"outcome": "cancelled"}}, "_meta": {"archipel": {"seq": 2}}}});
        let mut replayed = Mirror::default();
        let changes = replayed.received(&rules, &resolved).expect("applies");
        assert_eq!(changes.len(), 1);
        let session = &replayed.conversation.sessions["s"];
        assert_eq!(session.requests.len(), 1);
        assert_eq!(session.pending_requests().count(), 0);
    }

    #[test]
    fn an_answer_to_a_request_the_mirror_never_saw_is_no_change() {
        let rules = RuleSet::pinned();
        let mut mirror = Mirror::default();
        let resolved = json!({"jsonrpc": "2.0", "method": ext::NOTIFICATION_REQUEST_RESOLVED, "params": {
            "sessionId": "s", "requestId": "gone", "method": "session/request_permission",
            "outcome": {"outcome": {"outcome": "cancelled"}}, "_meta": {"archipel": {"seq": 4}}}});
        assert_eq!(mirror.received(&rules, &resolved), Ok(vec![]));
        assert!(mirror.conversation.sessions["s"].requests.is_empty());
        assert_eq!(mirror.seq, 4);
    }

    #[test]
    fn a_message_that_cannot_be_applied_changes_nothing_and_is_not_asked_for_again() {
        let rules = RuleSet::pinned();
        let mut mirror = Mirror::default();
        let update = |seq: u64, update: Value| {
            json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": "s", "update": update, "_meta": {"archipel": {"seq": seq}}}})
        };
        let good = json!({"sessionUpdate": "agent_message_chunk", "messageId": "m", "content": {"type": "text", "text": "a"}});
        mirror.received(&rules, &update(1, good)).unwrap();
        let before = mirror.conversation.clone();
        // A chunk without its message id.
        let bad = json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "b"}});
        assert!(mirror.received(&rules, &update(2, bad)).is_err());
        assert_eq!(mirror.conversation, before);
        assert_eq!(mirror.seq, 2, "the next attach asks for what follows");
    }
}
