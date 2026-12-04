//! Client state, built by applying ACP v2 messages according to the schema's state rules.
//!
//! The rules (`schema/state-rules.json`) name a *target* for each message: `agentMessage`,
//! `toolCall`, `terminal`, `state` and so on. A target is either a collection of entries keyed by
//! an id, or a single value. Nothing here knows individual message kinds; a new kind in the schema
//! needs no code change.

use crate::json;
use archipel_schema::rules::{Action, RuleSet, Rules, StateRule};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::{Map, Value};
use std::{borrow::Cow, fmt};

/// The key of the session update kind in an update body.
const KIND_KEY: &str = "sessionUpdate";
/// Fields whose streamed text is base64, as `(target, field)`. Joining them needs a decode first.
const BASE64_FIELDS: &[(&str, &str)] = &[("terminal", "output.data")];
/// Target name used for pending and answered requests (approvals, questions).
pub const REQUEST_TARGET: &str = "request";

/// Points at one entry of a collection.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct ItemRef {
    pub target: String,
    pub id: String,
}

/// What applying a message did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// An entry was created or changed.
    Item(ItemRef),
    /// An entry was removed.
    Removed(ItemRef),
    /// A single value, such as `state` or `usage`, was changed.
    Value(String),
    /// The message carries no state, such as `notice` or `replay_complete`.
    Event(String),
    /// The message kind is not in the rules. It is kept in [`SessionState::unknown`].
    Unknown(String),
}

/// Why a message could not be applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyError {
    /// The update has no `sessionUpdate` field.
    MissingKind,
    /// A rule needs an id that the message does not carry.
    MissingId { kind: String, path: String },
    /// A rule points at data that the message does not carry.
    MissingValue { kind: String, path: String },
}

impl fmt::Display for ApplyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingKind => write!(f, "update has no `{KIND_KEY}` field"),
            Self::MissingId { kind, path } => write!(f, "`{kind}` has no id at `{path}`"),
            Self::MissingValue { kind, path } => write!(f, "`{kind}` has no value at `{path}`"),
        }
    }
}

impl std::error::Error for ApplyError {}

/// The start of every kind that an extension or an addon may add. Only such a kind can carry
/// its own state rule: otherwise an update could name an ACP target, such as `toolCall` or
/// `request`, and change entries that are not its own.
const OWN_KIND_PREFIX: &str = "x.";

/// The state rule an update carries for itself under `_meta.archipel.state`, if any.
///
/// It has the fields of a [`StateRule`] without the target, which is the update's kind.
pub(crate) fn own_rule(kind: &str, update: &Value) -> Option<StateRule> {
    if !kind.starts_with(OWN_KIND_PREFIX) {
        return None;
    }
    let mut rule = update.pointer("/_meta/archipel/state")?.clone();
    rule.as_object_mut()?
        .insert("target".to_owned(), kind.into());
    serde_json::from_value(rule).ok()
}

/// A request from the agent that waits for the user: an approval or a question.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Request {
    pub method: String,
    pub params: Value,
    /// The answer, once given.
    pub outcome: Option<Value>,
}

/// When an item was said and with which model, as the daemon's log has it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Stamp {
    /// When the daemon logged the item's first message, in milliseconds since the Unix epoch.
    pub at: u64,
    /// When it logged the last message that changed the item. For a request, when it was
    /// answered.
    pub until: u64,
    /// The session's model setting when the item first appeared: the current value of the
    /// config option whose category is `model`. Absent when the session had none then.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// Everything a client holds for one session.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct SessionState {
    /// Entries by target, then by id.
    pub collections: IndexMap<String, IndexMap<String, Value>>,
    /// Single values by target: `state`, `usage`, `configOptions`, ...
    pub values: IndexMap<String, Value>,
    /// Entries in the order they first appeared.
    pub timeline: Vec<ItemRef>,
    /// Approvals and questions, by request id.
    pub requests: IndexMap<String, Request>,
    /// Messages without state, in order: notices and the like.
    pub events: Vec<Value>,
    /// Messages whose kind the rules do not know, in order.
    pub unknown: Vec<Value>,
    /// When each entry and each request was said, by target, then by id. Only what came
    /// through a daemon that says the time has one; see [`SessionState::stamp`].
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    pub stamps: IndexMap<String, IndexMap<String, Stamp>>,
}

impl SessionState {
    /// Applies the body of one `session/update` notification.
    ///
    /// # Errors
    /// When the update lacks its kind, or an id or value its rule needs. The state is then as
    /// it was: an update is applied whole or not at all.
    pub fn apply_update(
        &mut self,
        rules: &RuleSet,
        update: &Value,
    ) -> Result<Vec<Change>, ApplyError> {
        let kind = update
            .get(KIND_KEY)
            .and_then(Value::as_str)
            .ok_or(ApplyError::MissingKind)?;
        let Some(rules) = rules.updates.get(kind) else {
            // Not an ACP kind. An extension's update can say itself how it changes state, and
            // then it becomes an item like any other, under its own kind as the target.
            if let Some(rule) = own_rule(kind, update) {
                let step = plan(kind, &rule, update)?;
                return Ok(step.map(|step| self.commit(step)).into_iter().collect());
            }
            self.unknown.push(update.clone());
            return Ok(vec![Change::Unknown(kind.to_owned())]);
        };
        if rules.session.is_empty() {
            self.events.push(update.clone());
            return Ok(vec![Change::Event(kind.to_owned())]);
        }
        self.apply_rules(kind, rules, update)
    }

    /// Records a request from the agent and applies its state rules.
    ///
    /// The rules of a request say what it is about: a permission request records the tool
    /// call it asks for. A request about something else (a command, nothing, a kind this code
    /// does not know) has no id where the rule looks. The rule then does not apply, and the
    /// request is recorded all the same: the user must still see it and answer it.
    ///
    /// # Errors
    /// Never. The `Result` is what the other `apply_` functions return.
    pub fn apply_request(
        &mut self,
        rules: &RuleSet,
        request_id: &str,
        method: &str,
        params: &Value,
    ) -> Result<Vec<Change>, ApplyError> {
        let steps: Vec<Step<'_>> = rules
            .requests
            .get(method)
            .into_iter()
            .flat_map(|rules| &rules.session)
            .filter_map(|rule| plan(method, rule, params).ok().flatten())
            .collect();
        let mut changes: Vec<Change> = steps.into_iter().map(|step| self.commit(step)).collect();
        let request = Request {
            method: method.to_owned(),
            params: params.clone(),
            outcome: None,
        };
        if self
            .requests
            .insert(request_id.to_owned(), request)
            .is_none()
        {
            self.timeline.push(ItemRef {
                target: REQUEST_TARGET.to_owned(),
                id: request_id.to_owned(),
            });
        }
        changes.push(Change::Item(ItemRef {
            target: REQUEST_TARGET.to_owned(),
            id: request_id.to_owned(),
        }));
        Ok(changes)
    }

    /// Records the answer to a request. Returns false when the request is not known.
    pub fn resolve_request(&mut self, request_id: &str, outcome: Value) -> bool {
        match self.requests.get_mut(request_id) {
            Some(request) => {
                request.outcome = Some(outcome);
                true
            }
            None => false,
        }
    }

    /// Applies the state rules of a response, such as the config options in `session/new`.
    ///
    /// # Errors
    /// When an id or value a rule needs is missing. The state is then as it was.
    pub fn apply_response(
        &mut self,
        rules: &RuleSet,
        method: &str,
        result: &Value,
    ) -> Result<Vec<Change>, ApplyError> {
        match rules.responses.get(method) {
            Some(rules) => self.apply_rules(method, rules, result),
            None => Ok(Vec::new()),
        }
    }

    /// The entry a timeline reference points at.
    #[must_use]
    pub fn item(&self, item: &ItemRef) -> Option<&Value> {
        self.collections.get(&item.target)?.get(&item.id)
    }

    /// When the entry or the request a timeline reference points at was said, if known.
    #[must_use]
    pub fn stamp_of(&self, item: &ItemRef) -> Option<&Stamp> {
        self.stamps.get(&item.target)?.get(&item.id)
    }

    /// The session's model setting: the current value of the config option whose category
    /// is `model`.
    #[must_use]
    pub fn model(&self) -> Option<&str> {
        self.values
            .get("configOptions")?
            .as_array()?
            .iter()
            .find(|option| option.get("category").and_then(Value::as_str) == Some("model"))?
            .get("currentValue")?
            .as_str()
    }

    /// Notes when the daemon logged the message that made `changes`: `at`, and `until` for
    /// a message that stands for several. An entry or a request that has no stamp gets one,
    /// with the session's model as it is now; one that has keeps its start and its model,
    /// and ends at the later of the two ends. A removed entry loses its stamp.
    pub fn stamp(&mut self, changes: &[Change], at: u64, until: u64) {
        for change in changes {
            match change {
                Change::Item(item) => {
                    let model = self.model().map(str::to_owned);
                    let stamps = self.stamps.entry(item.target.clone()).or_default();
                    match stamps.get_mut(&item.id) {
                        Some(stamp) => stamp.until = stamp.until.max(until),
                        None => {
                            let stamp = Stamp { at, until, model };
                            stamps.insert(item.id.clone(), stamp);
                        }
                    }
                }
                Change::Removed(item) => {
                    if let Some(stamps) = self.stamps.get_mut(&item.target) {
                        stamps.shift_remove(&item.id);
                        if stamps.is_empty() {
                            self.stamps.shift_remove(&item.target);
                        }
                    }
                }
                Change::Value(_) | Change::Event(_) | Change::Unknown(_) => {}
            }
        }
    }

    /// The requests that have no answer yet.
    pub fn pending_requests(&self) -> impl Iterator<Item = (&String, &Request)> {
        self.requests
            .iter()
            .filter(|(_, request)| request.outcome.is_none())
    }

    /// Applies every rule of a message, or none of them when one cannot be applied.
    fn apply_rules(
        &mut self,
        kind: &str,
        rules: &Rules,
        body: &Value,
    ) -> Result<Vec<Change>, ApplyError> {
        let steps = rules
            .session
            .iter()
            .map(|rule| plan(kind, rule, body))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(steps
            .into_iter()
            .flatten()
            .map(|step| self.commit(step))
            .collect())
    }

    /// Makes the change a rule was found to ask for. This cannot fail.
    fn commit(&mut self, step: Step<'_>) -> Change {
        let Step { rule, id, value } = step;
        match (rule.action, id) {
            (Action::Remove, Some(id)) => {
                let item = ItemRef {
                    target: rule.target.clone(),
                    id,
                };
                if let Some(entries) = self.collections.get_mut(&item.target) {
                    entries.shift_remove(&item.id);
                }
                self.timeline.retain(|other| other != &item);
                Change::Removed(item)
            }
            (Action::Remove, None) => {
                self.values.shift_remove(&rule.target);
                Change::Value(rule.target.clone())
            }
            (action, Some(id)) => {
                let id_key = json::leaf(rule.id.as_deref().unwrap_or_default()).to_owned();
                let item = ItemRef {
                    target: rule.target.clone(),
                    id: id.clone(),
                };
                let entries = self.collections.entry(rule.target.clone()).or_default();
                if !entries.contains_key(&id) {
                    let mut entry = Map::new();
                    entry.insert(id_key, Value::String(id.clone()));
                    entries.insert(id.clone(), Value::Object(entry));
                    self.timeline.push(item.clone());
                }
                let entry = entries.get_mut(&id).expect("inserted above");
                change_entry(entry, rule, action, value);
                Change::Item(item)
            }
            (action, None) => {
                let entry = self
                    .values
                    .entry(rule.target.clone())
                    .or_insert(Value::Null);
                change_entry(entry, rule, action, value);
                Change::Value(rule.target.clone())
            }
        }
    }
}

/// What one rule asks for in one message: the entry and the data, read from the message.
struct Step<'a> {
    rule: &'a StateRule,
    id: Option<String>,
    value: Value,
}

/// Reads from a message what a rule needs, without changing anything.
///
/// `None` means the rule leaves the state alone for this message.
fn plan<'a>(kind: &str, rule: &'a StateRule, body: &Value) -> Result<Option<Step<'a>>, ApplyError> {
    let id =
        match &rule.id {
            Some(path) => Some(json::get(body, path).and_then(json::id_string).ok_or_else(
                || ApplyError::MissingId {
                    kind: kind.to_owned(),
                    path: path.clone(),
                },
            )?),
            None => None,
        };
    let value = match &rule.value {
        Some(path) => match json::get(body, path) {
            Some(Value::Null) | None => {
                // Optional data that is absent or null leaves the state alone. A chunk is
                // not optional: without it there is nothing to append.
                if rule.action != Action::Append {
                    return Ok(None);
                }
                return Err(ApplyError::MissingValue {
                    kind: kind.to_owned(),
                    path: path.clone(),
                });
            }
            Some(value) => value.clone(),
        },
        None => without_kind(body),
    };
    Ok(Some(Step { rule, id, value }))
}

/// The message body without its kind tag.
fn without_kind(body: &Value) -> Value {
    match body {
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .filter(|(key, _)| *key != KIND_KEY)
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Whether the rule streams base64 text.
pub(crate) fn is_base64(rule: &StateRule) -> bool {
    rule.field
        .as_deref()
        .is_some_and(|field| BASE64_FIELDS.contains(&(rule.target.as_str(), field)))
}

/// The fields of an entry, which becomes an object if it was something else.
fn fields(entry: &mut Value) -> &mut Map<String, Value> {
    if !entry.is_object() {
        *entry = Value::Object(Map::new());
    }
    entry.as_object_mut().expect("made an object")
}

fn change_entry(entry: &mut Value, rule: &StateRule, action: Action, value: Value) {
    match (action, rule.field.as_deref()) {
        (Action::Append, Some(field)) => {
            append(json::slot(fields(entry), field), value, is_base64(rule));
        }
        (Action::Replace, Some(field)) => *json::slot(fields(entry), field) = value,
        (Action::Upsert, Some(field)) => merge(json::slot(fields(entry), field), value),
        (Action::Upsert, None) => merge(entry, value),
        // Append without a field has nothing to append to; treat it like a replacement.
        (Action::Append | Action::Replace | Action::Remove, None) | (Action::Remove, Some(_)) => {
            *entry = value
        }
    }
}

/// Merges the fields of `incoming` into `entry`. A null field clears that field.
fn merge(entry: &mut Value, incoming: Value) {
    match (entry.as_object_mut(), incoming) {
        (Some(fields), Value::Object(incoming)) => {
            for (key, value) in incoming {
                if value.is_null() {
                    fields.shift_remove(&key);
                } else {
                    fields.insert(key, value);
                }
            }
        }
        (_, incoming) => *entry = incoming,
    }
}

/// Appends streamed data to a field.
///
/// - Text is concatenated. Base64 text is joined as the bytes it stands for, so that the
///   result is valid base64.
/// - A content block is added to a list; two neighbouring text blocks become one.
pub(crate) fn append(slot: &mut Value, value: Value, base64: bool) {
    match (&mut *slot, value) {
        (Value::Null, Value::String(text)) if base64 => {
            let mut joined = String::new();
            push_base64(&mut joined, &text);
            *slot = Value::String(joined);
        }
        (Value::Null, Value::String(text)) => *slot = Value::String(text),
        (Value::String(existing), Value::String(text)) => push_text(existing, &text, base64),
        (Value::Null, block) => *slot = Value::Array(vec![block]),
        (Value::Array(blocks), block) => push_block(blocks, block),
        (other, block) => *other = Value::Array(vec![other.take(), block]),
    }
}

/// Adds a streamed string to the end of another, in place.
pub(crate) fn push_text(existing: &mut String, text: &str, base64: bool) {
    if base64 {
        push_base64(existing, text);
    } else {
        existing.push_str(text);
    }
}

/// The bytes that base64 text stands for. `None` when the text is not base64.
pub(crate) fn base64_bytes(text: &str) -> Option<Vec<u8>> {
    BASE64.decode(text).ok()
}

/// Adds base64 text to base64 text, so that the result stands for the bytes of both.
///
/// Only the last group of four characters of `existing` is read again: it alone can hold
/// padding. So the cost of a chunk does not grow with the output that came before it.
///
/// Text that is not base64 is taken as the output itself, in UTF-8. The field then stays
/// valid base64 whatever an adapter sends, and one bad chunk does not hide the rest.
fn push_base64(existing: &mut String, text: &str) {
    let added = base64_bytes(text).map_or(Cow::Borrowed(text.as_bytes()), Cow::Owned);
    let mut bytes = match take_tail(existing) {
        Some(tail) => tail,
        None => std::mem::take(existing).into_bytes(),
    };
    bytes.extend_from_slice(&added);
    BASE64.encode_string(bytes, existing);
}

/// Takes the last group off base64 text when it is padded, and returns the bytes it held.
/// `None` when the text does not end as base64 does.
fn take_tail(existing: &mut String) -> Option<Vec<u8>> {
    if !existing.len().is_multiple_of(4) {
        return None;
    }
    if !existing.ends_with('=') {
        return Some(Vec::new());
    }
    let cut = existing.len() - 4;
    let tail = base64_bytes(existing.get(cut..)?)?;
    existing.truncate(cut);
    Some(tail)
}

fn push_block(blocks: &mut Vec<Value>, block: Value) {
    if let (Some(last), Some(text)) = (blocks.last_mut(), text_of(&block))
        && last.get("type").and_then(Value::as_str) == Some("text")
        && let Some(Value::String(existing)) = last.get_mut("text")
    {
        existing.push_str(text);
        return;
    }
    blocks.push(block);
}

pub(crate) fn text_of(block: &Value) -> Option<&str> {
    (block.get("type").and_then(Value::as_str) == Some("text"))
        .then(|| block.get("text").and_then(Value::as_str))
        .flatten()
}

/// One client's view of an adapter connection: the sessions, including subagent child sessions.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Conversation {
    /// Sessions by id, in the order they first appeared.
    pub sessions: IndexMap<String, SessionState>,
    /// Requests this side sent and has no answer to yet: request id to method and session.
    /// Only those whose answer changes state are kept, so that the prompts of a long session
    /// do not pile up here. One whose answer never comes stays until the conversation is
    /// dropped; few methods are concerned (`session/new`, `session/set_title`, ...).
    #[serde(skip)]
    outgoing: IndexMap<String, (String, Option<String>)>,
    /// Requests from the agent, to find their session when the answer goes out. A request id
    /// is one key whether it was sent as the number `7` or as the text `"7"`, here and in
    /// [`SessionState::requests`]. No agent is known to use both at once.
    #[serde(skip)]
    incoming: IndexMap<String, String>,
}

/// Which way a message travelled, seen from the client side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    /// From the agent to the client.
    In,
    /// From the client to the agent.
    Out,
}

impl Conversation {
    /// Applies one JSON-RPC message.
    ///
    /// # Errors
    /// When a message lacks an id or value that its state rule needs.
    pub fn apply_message(
        &mut self,
        rules: &RuleSet,
        direction: Direction,
        message: &Value,
    ) -> Result<Vec<Change>, ApplyError> {
        let method = message.get("method").and_then(Value::as_str);
        let id = message.get("id").and_then(json::id_string);
        let params = message.get("params").unwrap_or(&Value::Null);
        let session_id = params.get("sessionId").and_then(Value::as_str);

        match (direction, method, id) {
            (Direction::In, Some("session/update"), None) => {
                let (Some(session_id), Some(update)) = (session_id, params.get("update")) else {
                    return Ok(Vec::new());
                };
                self.session_mut(session_id).apply_update(rules, update)
            }
            (Direction::In, Some(method), Some(id)) => {
                let Some(session_id) = session_id else {
                    return Ok(Vec::new());
                };
                self.incoming.insert(id.clone(), session_id.to_owned());
                self.session_mut(session_id)
                    .apply_request(rules, &id, method, params)
            }
            (Direction::Out, Some(method), Some(id)) => {
                if rules.responses.contains_key(method) {
                    self.outgoing
                        .insert(id, (method.to_owned(), session_id.map(str::to_owned)));
                }
                Ok(Vec::new())
            }
            (Direction::Out, None, Some(id)) => {
                let Some(session_id) = self.incoming.shift_remove(&id) else {
                    return Ok(Vec::new());
                };
                let outcome = message
                    .get("result")
                    .or_else(|| message.get("error"))
                    .cloned()
                    .unwrap_or(Value::Null);
                if !self.session_mut(&session_id).resolve_request(&id, outcome) {
                    return Ok(Vec::new());
                }
                Ok(vec![Change::Item(ItemRef {
                    target: REQUEST_TARGET.to_owned(),
                    id,
                })])
            }
            (Direction::In, None, Some(id)) => {
                let Some((method, session_id)) = self.outgoing.shift_remove(&id) else {
                    return Ok(Vec::new());
                };
                let Some(result) = message.get("result") else {
                    return Ok(Vec::new());
                };
                let session_id = session_id.or_else(|| {
                    result
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                });
                match session_id {
                    Some(session_id) => self
                        .session_mut(&session_id)
                        .apply_response(rules, &method, result),
                    None => Ok(Vec::new()),
                }
            }
            _ => Ok(Vec::new()),
        }
    }

    /// The first session seen, which is the one the user talks to.
    #[must_use]
    pub fn root(&self) -> Option<(&String, &SessionState)> {
        self.sessions.first()
    }

    /// The state of one session, created empty if it is new.
    pub fn session_mut(&mut self, session_id: &str) -> &mut SessionState {
        self.sessions.entry(session_id.to_owned()).or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn apply(state: &mut SessionState, update: Value) -> Vec<Change> {
        state
            .apply_update(&RuleSet::pinned(), &update)
            .expect("applies")
    }

    #[test]
    fn chunks_with_the_same_id_become_one_message() {
        let mut state = SessionState::default();
        for part in ["Hel", "lo"] {
            apply(
                &mut state,
                json!({"sessionUpdate": "agent_message_chunk", "messageId": "m1", "content": {"type": "text", "text": part}}),
            );
        }
        let message = &state.collections["agentMessage"]["m1"];
        assert_eq!(
            message,
            &json!({"messageId": "m1", "content": [{"type": "text", "text": "Hello"}]})
        );
        assert_eq!(
            state.timeline,
            vec![ItemRef {
                target: "agentMessage".into(),
                id: "m1".into()
            }]
        );
    }

    #[test]
    fn a_thought_and_a_message_with_the_same_id_are_two_items() {
        let mut state = SessionState::default();
        apply(
            &mut state,
            json!({"sessionUpdate": "agent_thought_chunk", "messageId": "m1", "content": {"type": "text", "text": "hm"}}),
        );
        apply(
            &mut state,
            json!({"sessionUpdate": "agent_message_chunk", "messageId": "m1", "content": {"type": "text", "text": "ok"}}),
        );
        assert_eq!(state.timeline.len(), 2);
    }

    #[test]
    fn tool_call_updates_merge_and_null_clears_a_field() {
        let mut state = SessionState::default();
        apply(
            &mut state,
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "pending", "title": "Terminal"}),
        );
        apply(
            &mut state,
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed", "title": null}),
        );
        assert_eq!(
            state.collections["toolCall"]["t1"],
            json!({"toolCallId": "t1", "status": "completed"})
        );
    }

    #[test]
    fn terminal_output_is_joined_as_bytes_not_as_base64_text() {
        let mut state = SessionState::default();
        // "ab" and "cd": joining the base64 strings as text would not decode to "abcd".
        for data in ["YWI=", "Y2Q="] {
            apply(
                &mut state,
                json!({"sessionUpdate": "terminal_output_chunk", "terminalId": "x", "data": data}),
            );
        }
        assert_eq!(
            state.collections["terminal"]["x"]["output"]["data"],
            json!("YWJjZA==")
        );
    }

    #[test]
    fn state_update_replaces_the_previous_state() {
        let mut state = SessionState::default();
        apply(
            &mut state,
            json!({"sessionUpdate": "state_update", "state": "running", "background": []}),
        );
        apply(
            &mut state,
            json!({"sessionUpdate": "state_update", "state": "idle", "stopReason": "end_turn"}),
        );
        assert_eq!(
            state.values["state"],
            json!({"state": "idle", "stopReason": "end_turn"})
        );
    }

    #[test]
    fn a_plan_is_replaced_and_removed_by_its_id() {
        let mut state = SessionState::default();
        apply(
            &mut state,
            json!({"sessionUpdate": "plan_update", "plan": {"planId": "p", "type": "markdown", "content": "a"}}),
        );
        apply(
            &mut state,
            json!({"sessionUpdate": "plan_update", "plan": {"planId": "p", "type": "markdown", "content": "b"}}),
        );
        assert_eq!(state.collections["plan"]["p"]["content"], json!("b"));
        let changes = apply(
            &mut state,
            json!({"sessionUpdate": "plan_removed", "planId": "p"}),
        );
        assert_eq!(
            changes,
            vec![Change::Removed(ItemRef {
                target: "plan".into(),
                id: "p".into()
            })]
        );
        assert!(state.timeline.is_empty());
    }

    #[test]
    fn an_unknown_kind_is_kept_and_reported() {
        let mut state = SessionState::default();
        let changes = apply(
            &mut state,
            json!({"sessionUpdate": "x.vendor.checkpoint", "ref": "abc"}),
        );
        assert_eq!(changes, vec![Change::Unknown("x.vendor.checkpoint".into())]);
        assert_eq!(state.unknown.len(), 1);
    }

    #[test]
    fn a_chunk_without_an_id_is_an_error() {
        let mut state = SessionState::default();
        let error = state
            .apply_update(&RuleSet::pinned(), &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "x"}}))
            .unwrap_err();
        assert_eq!(
            error,
            ApplyError::MissingId {
                kind: "agent_message_chunk".into(),
                path: "messageId".into()
            }
        );
    }

    #[test]
    fn a_request_is_pending_until_it_is_answered() {
        let rules = RuleSet::pinned();
        let mut conversation = Conversation::default();
        let request = json!({"jsonrpc": "2.0", "id": 7, "method": "session/request_permission", "params": {
            "sessionId": "s", "title": "rm -rf build", "options": [{"optionId": "y", "kind": "allow_once", "name": "Yes"}],
            "subject": {"type": "tool_call", "toolCall": {"toolCallId": "t1", "title": "rm -rf build"}}}});
        conversation
            .apply_message(&rules, Direction::In, &request)
            .unwrap();
        let session = &conversation.sessions["s"];
        assert_eq!(session.pending_requests().count(), 1);
        // The request's rule also records the tool call it is about.
        assert_eq!(
            session.collections["toolCall"]["t1"]["title"],
            json!("rm -rf build")
        );

        let answer = json!({"jsonrpc": "2.0", "id": 7, "result": {"outcome": {"outcome": "selected", "optionId": "y"}}});
        conversation
            .apply_message(&rules, Direction::Out, &answer)
            .unwrap();
        assert_eq!(conversation.sessions["s"].pending_requests().count(), 0);
    }

    fn permission(id: Value, subject: Option<Value>) -> Value {
        let mut params = json!({"sessionId": "s", "title": "May I?", "options": [{"optionId": "y", "kind": "allow_once", "name": "Yes"}]});
        if let Some(subject) = subject {
            params["subject"] = subject;
        }
        json!({"jsonrpc": "2.0", "id": id, "method": "session/request_permission", "params": params})
    }

    #[test]
    fn a_permission_request_that_is_not_about_a_tool_call_is_recorded_too() {
        let rules = RuleSet::pinned();
        let mut conversation = Conversation::default();
        let subjects = [
            Some(json!({"type": "command", "command": "rm -rf build", "cwd": "/work"})),
            None,
            Some(Value::Null),
            Some(json!({"type": "_custom", "door": "pod bay"})),
        ];
        for (id, subject) in subjects.into_iter().enumerate() {
            let changes = conversation
                .apply_message(&rules, Direction::In, &permission(json!(id), subject))
                .expect("a request applies whatever it is about");
            assert_eq!(
                changes,
                vec![Change::Item(ItemRef {
                    target: REQUEST_TARGET.into(),
                    id: id.to_string()
                })]
            );
        }
        let session = &conversation.sessions["s"];
        assert_eq!(session.pending_requests().count(), 4);
        assert_eq!(session.timeline.len(), 4);
        assert!(
            session.collections.is_empty(),
            "no tool call was made up for them"
        );
    }

    /// Rules as the schema could hold them, for cases its own rules do not have today.
    fn rules(updates: Value) -> RuleSet {
        serde_json::from_value(json!({"source": "test", "updates": updates, "requests": {}, "responses": {}, "notifications": {}}))
            .expect("valid rules")
    }

    #[test]
    fn an_update_that_cannot_be_applied_whole_changes_nothing() {
        let rules = rules(json!({"both": {"session": [
            {"action": "replace", "target": "first", "value": "first"},
            {"action": "upsert", "target": "second", "id": "secondId"},
        ]}}));
        let mut state = SessionState::default();
        let error = state
            .apply_update(&rules, &json!({"sessionUpdate": "both", "first": 1}))
            .unwrap_err();
        assert!(matches!(error, ApplyError::MissingId { .. }));
        assert_eq!(
            state,
            SessionState::default(),
            "the first rule was not applied alone"
        );
        state
            .apply_update(
                &rules,
                &json!({"sessionUpdate": "both", "first": 1, "secondId": "x"}),
            )
            .unwrap();
        assert_eq!(state.values["first"], json!(1));
        assert_eq!(state.timeline.len(), 1);
    }

    #[test]
    fn a_chunk_whose_content_is_null_is_an_error_and_not_a_null_block() {
        let mut state = SessionState::default();
        let error = state
            .apply_update(&RuleSet::pinned(), &json!({"sessionUpdate": "agent_message_chunk", "messageId": "m1", "content": null}))
            .unwrap_err();
        assert_eq!(
            error,
            ApplyError::MissingValue {
                kind: "agent_message_chunk".into(),
                path: "content".into()
            }
        );
        assert_eq!(state, SessionState::default());
    }

    #[test]
    fn optional_data_that_is_absent_changes_nothing_and_reports_nothing() {
        let rules = RuleSet::pinned();
        let mut state = SessionState::default();
        // `session/new` may answer without config options or commands.
        let changes = state
            .apply_response(&rules, "session/new", &json!({"sessionId": "s"}))
            .unwrap();
        assert_eq!(changes, vec![]);
        // The same for an item: nothing is created for it.
        let update = json!({"sessionUpdate": "x.demo.note", "noteId": "n1",
            "_meta": {"archipel": {"state": {"action": "replace", "id": "noteId", "field": "text", "value": "text"}}}});
        assert_eq!(apply(&mut state, update), vec![]);
        assert_eq!(state, SessionState::default());
    }

    #[test]
    fn an_upsert_with_a_field_merges_into_that_field_only() {
        let mut state = SessionState::default();
        let note = |colours: Value| {
            json!({"sessionUpdate": "x.demo.note", "noteId": "n1", "colours": colours,
            "_meta": {"archipel": {"state": {"action": "upsert", "id": "noteId", "field": "look.colours", "value": "colours"}}}})
        };
        apply(&mut state, note(json!({"ink": "blue", "paper": "white"})));
        apply(&mut state, note(json!({"ink": "black", "paper": null})));
        assert_eq!(
            state.collections["x.demo.note"]["n1"],
            json!({"noteId": "n1", "look": {"colours": {"ink": "black"}}})
        );
    }

    #[test]
    fn only_an_extension_kind_may_carry_its_own_rule() {
        let mut state = SessionState::default();
        apply(
            &mut state,
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "pending"}),
        );
        // Without the `x.` prefix these would remove the tool call and plant a request.
        for update in [
            json!({"sessionUpdate": "toolCall", "toolCallId": "t1", "_meta": {"archipel": {"state": {"action": "remove", "id": "toolCallId"}}}}),
            json!({"sessionUpdate": "request", "requestId": "r1", "_meta": {"archipel": {"state": {"action": "upsert", "id": "requestId"}}}}),
        ] {
            let kind = update["sessionUpdate"].as_str().unwrap().to_owned();
            assert_eq!(apply(&mut state, update), vec![Change::Unknown(kind)]);
        }
        assert_eq!(state.timeline.len(), 1);
        assert!(state.collections["toolCall"].contains_key("t1"));
        assert_eq!(state.unknown.len(), 2);
    }

    fn terminal(state: &mut SessionState, data: &str) {
        apply(
            state,
            json!({"sessionUpdate": "terminal_output_chunk", "terminalId": "x", "data": data}),
        );
    }

    fn output(state: &SessionState) -> Vec<u8> {
        let data = state.collections["terminal"]["x"]["output"]["data"]
            .as_str()
            .expect("text");
        BASE64.decode(data).expect("the output is valid base64")
    }

    #[test]
    fn terminal_chunks_of_any_length_join_to_the_bytes_of_all() {
        // Lengths 0 to 8 give every padding, on both sides of every join.
        for first in 0..9usize {
            for second in 0..9usize {
                let mut state = SessionState::default();
                let mut all = Vec::new();
                for (round, length) in [first, second, first, 5, second].into_iter().enumerate() {
                    let bytes: Vec<u8> = (0..length).map(|at| (round * 31 + at) as u8).collect();
                    terminal(&mut state, &BASE64.encode(&bytes));
                    all.extend(bytes);
                }
                assert_eq!(output(&state), all, "chunks of {first} and {second} bytes");
                assert_eq!(
                    state.collections["terminal"]["x"]["output"]["data"],
                    json!(BASE64.encode(&all)),
                    "the stored text is the base64 of the whole output"
                );
            }
        }
    }

    #[test]
    fn a_terminal_chunk_that_is_not_base64_is_taken_as_text_and_hides_nothing() {
        let mut state = SessionState::default();
        for data in ["b25lCg==", "two, not base64\n", "dGhyZWUK"] {
            terminal(&mut state, data);
        }
        assert_eq!(output(&state), b"one\ntwo, not base64\nthree\n");

        let mut state = SessionState::default();
        for data in ["plain", "IHRoZW4gYmFzZTY0"] {
            terminal(&mut state, data);
        }
        assert_eq!(output(&state), b"plain then base64");
    }

    /// 8 MiB of output in 4 KiB chunks. Decoding and encoding the whole output again for
    /// every chunk moves some 16 GiB and takes minutes; adding each chunk at the end takes
    /// well under a second. The limit is far from both.
    #[test]
    fn long_terminal_output_and_long_text_cost_what_they_weigh() {
        const CHUNKS: usize = 2048;
        let started = std::time::Instant::now();
        let rules = RuleSet::pinned();
        let chunk = BASE64.encode(vec![b'x'; 4096]);
        let mut state = SessionState::default();
        for _ in 0..CHUNKS {
            let update =
                json!({"sessionUpdate": "terminal_output_chunk", "terminalId": "x", "data": chunk});
            state.apply_update(&rules, &update).unwrap();
        }
        assert_eq!(output(&state).len(), CHUNKS * 4096);

        // A plain string field, as an extension may stream one.
        let text = "y".repeat(4096);
        for _ in 0..CHUNKS {
            let update = json!({"sessionUpdate": "x.demo.log", "logId": "l", "text": text,
                "_meta": {"archipel": {"state": {"action": "append", "id": "logId", "field": "text", "value": "text"}}}});
            state.apply_update(&rules, &update).unwrap();
        }
        assert_eq!(
            state.collections["x.demo.log"]["l"]["text"]
                .as_str()
                .map(str::len),
            Some(CHUNKS * 4096)
        );
        let taken = started.elapsed();
        assert!(
            taken < std::time::Duration::from_secs(20),
            "joining {CHUNKS} chunks took {taken:?}"
        );
    }

    #[test]
    fn only_requests_whose_answer_changes_state_are_remembered() {
        let rules = RuleSet::pinned();
        let mut conversation = Conversation::default();
        for (id, method) in [
            (1, "session/prompt"),
            (2, "session/cancel"),
            (3, "session/set_title"),
        ] {
            let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": {"sessionId": "s", "title": "T"}});
            conversation
                .apply_message(&rules, Direction::Out, &request)
                .unwrap();
        }
        assert_eq!(
            conversation.outgoing.keys().collect::<Vec<_>>(),
            vec!["3"],
            "a prompt's answer changes nothing, so nothing waits for it"
        );
        let answer = json!({"jsonrpc": "2.0", "id": 3, "result": {"title": "T"}});
        conversation
            .apply_message(&rules, Direction::In, &answer)
            .unwrap();
        assert!(conversation.outgoing.is_empty());
        assert_eq!(
            conversation.sessions["s"].values["sessionInfo"],
            json!({"title": "T"})
        );
    }

    #[test]
    fn an_answer_to_a_request_nobody_made_changes_nothing() {
        let rules = RuleSet::pinned();
        let mut conversation = Conversation::default();
        conversation
            .apply_message(&rules, Direction::In, &permission(json!(7), None))
            .unwrap();
        // The session forgot the request, as after a reset; the answer still goes out.
        conversation.session_mut("s").requests.clear();
        let answer =
            json!({"jsonrpc": "2.0", "id": 7, "result": {"outcome": {"outcome": "cancelled"}}});
        let changes = conversation
            .apply_message(&rules, Direction::Out, &answer)
            .unwrap();
        assert_eq!(changes, vec![]);
    }
}
