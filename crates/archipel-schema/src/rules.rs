//! State rules: how each ACP message changes what a client holds.
//!
//! ACP v2 annotates its schema with `x-state`. Each annotation says that a message appends to,
//! upserts, replaces or removes a *target* (a message, a tool call, the session state, ...),
//! optionally keyed by an id found in the message. A client that follows these rules needs no
//! per-message code.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, fmt};

/// What a rule does to its target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// Add `value` to the end of `field` in the target entry.
    Append,
    /// Merge the message (or `value`) into the target entry (or into one field of it),
    /// creating it if needed. A null field in the new data clears that field.
    Upsert,
    /// Replace the target (or one entry, or one field of it) with the message (or `value`).
    Replace,
    /// Delete the target entry.
    Remove,
}

/// One state change. Paths are dotted and relative to the message body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateRule {
    pub action: Action,
    /// The kind of thing changed, such as `agentMessage`, `toolCall` or `state`.
    pub target: String,
    /// Where the entry's id is in the message. Absent when the target is a single value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// The field of the target that is changed. Absent means the whole entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    /// Where the new data is in the message. Absent means the whole message body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

/// Rules for one message, split by what they change.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rules {
    /// Changes to the session the message belongs to.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub session: Vec<StateRule>,
    /// Changes to agent-wide state, such as the authentication status. They are read from the
    /// schema and kept here, but nothing applies them yet: the core and the SDKs hold state
    /// per session only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agent: Vec<StateRule>,
}

/// Every state rule in the pinned schema.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleSet {
    /// Where the rules were extracted from.
    pub source: String,
    /// `session/update` notifications, by their `sessionUpdate` value.
    pub updates: BTreeMap<String, Rules>,
    /// Requests, by method. The rules read the request's params.
    pub requests: BTreeMap<String, Rules>,
    /// Responses, by the method they answer. The rules read the result.
    pub responses: BTreeMap<String, Rules>,
    /// Other notifications, by method. Today these only hold agent-wide rules, which nothing
    /// applies yet.
    pub notifications: BTreeMap<String, Rules>,
}

/// Why the state rules could not be read from a schema document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractError(pub String);

impl fmt::Display for ExtractError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "state rules: {}", self.0)
    }
}

impl std::error::Error for ExtractError {}

impl RuleSet {
    /// The rules checked in at `schema/state-rules.json`.
    ///
    /// # Panics
    /// If the checked-in file is not valid, which `just ci` rules out.
    #[must_use]
    pub fn pinned() -> Self {
        serde_json::from_str(crate::STATE_RULES).expect("schema/state-rules.json is valid")
    }

    /// Reads the `x-state` annotations out of an ACP schema document.
    ///
    /// # Errors
    /// When the document is not shaped like the ACP schema, or holds an annotation this code
    /// cannot read: an action it does not know, say. The error names the definition. Leaving
    /// such a rule out instead would make every SDK treat that message as unknown, without a
    /// word.
    pub fn extract(schema: &Value, source: &str) -> Result<Self, ExtractError> {
        let mut set = Self {
            source: source.to_owned(),
            ..Self::default()
        };
        let defs = schema
            .get("$defs")
            .and_then(Value::as_object)
            .ok_or_else(|| ExtractError(format!("{source} has no `$defs`")))?;
        let variants = defs
            .get("SessionUpdate")
            .and_then(variants)
            .ok_or_else(|| ExtractError(format!("{source} has no `SessionUpdate` variants")))?;

        for (index, variant) in variants.iter().enumerate() {
            let kind = variant
                .pointer("/properties/sessionUpdate/const")
                .and_then(Value::as_str);
            let place = match kind {
                Some(kind) => format!("the `{kind}` variant of `SessionUpdate`"),
                None => format!("variant {index} of `SessionUpdate`"),
            };
            let Some(rules) = rules_of(variant, &place)? else {
                continue;
            };
            let kind = kind.ok_or_else(|| {
                ExtractError(format!(
                    "{place} has `x-state` and no `sessionUpdate` value"
                ))
            })?;
            set.updates.insert(kind.to_owned(), rules);
        }
        for (name, def) in defs {
            let Some(rules) = rules_of(def, &format!("`{name}`"))? else {
                continue;
            };
            // Rules without a method belong to no message of their own.
            let Some(method) = def.get("x-method").and_then(Value::as_str) else {
                continue;
            };
            let bucket = if name.ends_with("Request") {
                &mut set.requests
            } else if name.ends_with("Response") {
                &mut set.responses
            } else {
                &mut set.notifications
            };
            bucket.insert(method.to_owned(), rules);
        }
        Ok(set)
    }
}

fn variants(def: &Value) -> Option<&Vec<Value>> {
    def.get("oneOf")
        .or_else(|| def.get("anyOf"))
        .and_then(Value::as_array)
}

/// The rules a definition is annotated with, if it is. `place` names it in the error.
fn rules_of(def: &Value, place: &str) -> Result<Option<Rules>, ExtractError> {
    let Some(annotation) = def.get("x-state") else {
        return Ok(None);
    };
    serde_json::from_value(annotation.clone())
        .map(Some)
        .map_err(|error| ExtractError(format!("the `x-state` of {place} cannot be read: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema() -> Value {
        serde_json::from_str(crate::ACP_V2_SCHEMA).expect("the pinned schema is JSON")
    }

    #[test]
    fn the_pinned_rules_are_those_of_the_pinned_schema() {
        let pinned = RuleSet::pinned();
        let extracted = RuleSet::extract(&schema(), &pinned.source).expect("extracts");
        assert_eq!(extracted, pinned, "run `just gen`");
        assert!(extracted.updates.len() > 20);
        assert!(
            extracted
                .requests
                .contains_key("session/request_permission")
        );
    }

    #[test]
    fn an_annotation_that_cannot_be_read_fails_and_names_its_definition() {
        // An action that a later ACP could add.
        let mut later = schema();
        later["$defs"]["RequestPermissionRequest"]["x-state"]["session"][0]["action"] =
            json!("prepend");
        let error = RuleSet::extract(&later, "test").unwrap_err();
        assert!(
            error.0.contains("`RequestPermissionRequest`") && error.0.contains("prepend"),
            "{error}"
        );

        // The same in one kind of update.
        let mut later = schema();
        let updates = &mut later["$defs"]["SessionUpdate"];
        let key = if updates.get("oneOf").is_some() {
            "oneOf"
        } else {
            "anyOf"
        };
        let variants = updates[key].as_array_mut().expect("variants");
        let plan = variants
            .iter_mut()
            .find(|variant| variant["properties"]["sessionUpdate"]["const"] == "plan_update")
            .expect("plan_update");
        plan["x-state"] = json!({"session": "all of it"});
        let error = RuleSet::extract(&later, "test").unwrap_err();
        assert!(error.0.contains("`plan_update`"), "{error}");
    }

    #[test]
    fn a_document_that_is_not_the_acp_schema_fails_instead_of_giving_no_rules() {
        for (document, missing) in [
            (json!({}), "$defs"),
            (json!({"$defs": {}}), "SessionUpdate"),
            (
                json!({"$defs": {"SessionUpdate": {"type": "object"}}}),
                "SessionUpdate",
            ),
        ] {
            let error = RuleSet::extract(&document, "test").unwrap_err();
            assert!(error.0.contains(missing), "{error}");
        }
    }
}
