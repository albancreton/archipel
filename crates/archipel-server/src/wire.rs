//! The JSON-RPC messages the daemon builds itself.

use archipel_addon_api::Outcome;
use archipel_core::log::{LogEntry, Record};
use archipel_schema::ext;
use serde_json::{Map, Value, json};

pub(crate) const INVALID_PARAMS: i64 = -32602;
pub(crate) const METHOD_NOT_FOUND: i64 = -32601;
pub(crate) const INTERNAL_ERROR: i64 = -32603;
/// The connection's scope does not allow the request.
pub(crate) const FORBIDDEN: i64 = -32003;

pub(crate) fn request(id: impl Into<Value>, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id.into(), "method": method, "params": params})
}

pub(crate) fn notification(method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": method, "params": params})
}

pub(crate) fn result(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

pub(crate) fn error(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

pub(crate) fn error_with(id: &Value, code: i64, message: &str, data: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message, "data": data}})
}

/// A response with the same outcome as `response` (its `result` or its `error`), under another id.
/// An `error` that is `null` is no error: some JSON-RPC libraries write both members.
pub(crate) fn relay(id: &Value, response: &Value) -> Value {
    let mut relayed = json!({"jsonrpc": "2.0", "id": id});
    match response.get("error").filter(|error| !error.is_null()) {
        Some(error) => relayed["error"] = error.clone(),
        None => relayed["result"] = response.get("result").cloned().unwrap_or(Value::Null),
    }
    relayed
}

/// `params` with the entry's position in the log and its time added to `_meta.archipel`.
/// What is there already stays: an addon's request carries its mark there.
fn with_position(mut params: Value, root: &str, entry: &LogEntry) -> Value {
    if let Some(object) = params.as_object_mut() {
        let meta = object.entry("_meta").or_insert_with(|| json!({}));
        if !meta.is_object() {
            *meta = json!({});
        }
        if !meta[ext::META_KEY].is_object() {
            meta[ext::META_KEY] = Value::Object(Map::new());
        }
        let position = &mut meta[ext::META_KEY];
        position["seq"] = entry.seq.into();
        // A store of the embedding program's own may keep no time: then none is said.
        if entry.at > 0 {
            position["at"] = entry.at.into();
            if let Some(until) = entry.until.filter(|until| *until != entry.at) {
                position["until"] = until.into();
            }
        }
        if entry.session_id != root {
            position["rootSessionId"] = root.into();
        }
    }
    params
}

/// The message that carries a log entry to a client.
///
/// A request the user can still answer goes out as a real JSON-RPC request. One that was already
/// answered cannot be asked again, so it goes out as a `_archipel/request/resolved` notification
/// holding both the question and the answer.
pub(crate) fn entry(root: &str, entry: &LogEntry) -> Value {
    match &entry.record {
        Record::Update { update } => notification(
            "session/update",
            with_position(
                json!({"sessionId": entry.session_id, "update": update}),
                root,
                entry,
            ),
        ),
        Record::Request {
            request_id,
            method,
            params,
            outcome: None,
            ..
        } => request(
            request_id.as_str(),
            method,
            with_position(params.clone(), root, entry),
        ),
        Record::Request {
            request_id,
            method,
            params,
            outcome: Some(outcome),
            resolved_by,
        } => resolved(
            root,
            entry,
            request_id,
            method,
            Some(params),
            outcome,
            resolved_by.as_deref(),
        ),
        Record::Resolved {
            request_id,
            method,
            outcome,
            resolved_by,
        } => resolved(
            root,
            entry,
            request_id,
            method,
            None,
            outcome,
            resolved_by.as_deref(),
        ),
    }
}

fn resolved(
    root: &str,
    entry: &LogEntry,
    request_id: &str,
    method: &str,
    params: Option<&Value>,
    outcome: &Value,
    resolved_by: Option<&str>,
) -> Value {
    let mut body = json!({
        "sessionId": entry.session_id,
        "requestId": request_id,
        "method": method,
        "outcome": outcome,
    });
    if let Some(params) = params {
        body["params"] = params.clone();
    }
    if let Some(resolved_by) = resolved_by {
        body["resolvedBy"] = resolved_by.into();
    }
    notification(
        ext::NOTIFICATION_REQUEST_RESOLVED,
        with_position(body, root, entry),
    )
}

/// An update body the daemon writes itself, marked as such.
pub(crate) fn own_update(mut update: Value) -> Value {
    update["_meta"] = json!({ext::META_KEY: {"origin": "daemon"}});
    update
}

/// The answer given on the user's behalf when a request can no longer be answered, as
/// whoever asked is told. The two requests ACP has a way to decline are declined that way;
/// any other gets an error.
pub(crate) fn cancelled(method: &str) -> Outcome {
    match method {
        "session/request_permission" => {
            Outcome::Result(json!({"outcome": {"outcome": "cancelled"}}))
        }
        "elicitation/create" => Outcome::Result(json!({"action": "cancel"})),
        _ => Outcome::Error {
            code: -32800,
            message: "the request was cancelled".to_owned(),
            data: None,
        },
    }
}

/// An outcome as the log records it: the result, or the error.
pub(crate) fn as_logged(outcome: &Outcome) -> Value {
    let json = outcome.to_json();
    let body = json.get("result").or_else(|| json.get("error"));
    body.cloned().unwrap_or(Value::Null)
}

/// [`cancelled`] as the log records it.
pub(crate) fn cancelled_as_logged(method: &str) -> Value {
    as_logged(&cancelled(method))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_relayed_response_keeps_its_outcome_under_the_new_id() {
        let id = json!("ours");
        let result = relay(
            &id,
            &json!({"jsonrpc": "2.0", "id": 1, "result": {"ok": true}}),
        );
        assert_eq!(
            result,
            json!({"jsonrpc": "2.0", "id": "ours", "result": {"ok": true}})
        );
        let error = json!({"code": -32000, "message": "no", "data": 1});
        let refused = relay(&id, &json!({"id": 1, "error": error}));
        assert_eq!(
            refused,
            json!({"jsonrpc": "2.0", "id": "ours", "error": error})
        );
        // Both members, with the unused one empty: the result counts.
        let both = relay(&id, &json!({"id": 1, "result": 7, "error": null}));
        assert_eq!(both, json!({"jsonrpc": "2.0", "id": "ours", "result": 7}));
        // Neither: an empty result, never an error.
        assert_eq!(relay(&id, &json!({}))["result"], Value::Null);
        assert_eq!(relay(&id, &json!("odd"))["result"], Value::Null);
    }

    #[test]
    fn a_position_is_added_whatever_the_meta_was() {
        let entry = LogEntry {
            seq: 7,
            session_id: "child".to_owned(),
            record: Record::Update {
                update: json!({"sessionUpdate": "x"}),
            },
            at: 0,
            until: None,
        };
        let position = json!({"seq": 7, "rootSessionId": "root"});
        for (params, expected) in [
            (json!({}), json!({"_meta": {"archipel": position}})),
            (
                json!({"_meta": "odd"}),
                json!({"_meta": {"archipel": position}}),
            ),
            (
                json!({"_meta": {"other": 1, "archipel": {"origin": "addon"}}}),
                json!({"_meta": {"other": 1, "archipel": {"origin": "addon", "seq": 7, "rootSessionId": "root"}}}),
            ),
            // Params that are no object cannot carry one, and are left as they are.
            (json!([1]), json!([1])),
        ] {
            assert_eq!(with_position(params, "root", &entry), expected);
        }
        // In the session's own log there is no root to name.
        let own = with_position(json!({}), "child", &entry);
        assert_eq!(own, json!({"_meta": {"archipel": {"seq": 7}}}));
        // The time the entry was stored goes with its position, and a second time only when
        // the entry stands for several and they differ.
        let mut timed = entry.clone();
        timed.at = 1000;
        let said = |entry: &LogEntry| {
            with_position(json!({}), "child", entry)["_meta"]["archipel"].clone()
        };
        assert_eq!(said(&timed), json!({"seq": 7, "at": 1000}));
        timed.until = Some(1000);
        assert_eq!(said(&timed), json!({"seq": 7, "at": 1000}));
        timed.until = Some(1400);
        assert_eq!(said(&timed), json!({"seq": 7, "at": 1000, "until": 1400}));
    }

    #[test]
    fn a_cancellation_has_the_form_its_request_expects() {
        let declined = json!({"outcome": {"outcome": "cancelled"}});
        assert_eq!(
            cancelled("session/request_permission"),
            Outcome::Result(declined.clone())
        );
        assert_eq!(cancelled_as_logged("session/request_permission"), declined);
        assert_eq!(
            cancelled_as_logged("elicitation/create"),
            json!({"action": "cancel"})
        );
        let other = cancelled("_x/something");
        assert!(matches!(other, Outcome::Error { code: -32800, .. }));
        assert_eq!(
            cancelled_as_logged("_x/something"),
            json!({"code": -32800, "message": "the request was cancelled"})
        );
    }
}
