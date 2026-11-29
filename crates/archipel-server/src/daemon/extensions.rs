//! Extensions: connections that registered a namespace.
//!
//! This owns registering one, the updates of its own kinds that it adds to sessions, and
//! carrying an app's call of one of its methods to it. The daemon stores and carries both
//! without knowing what they mean.

use super::{Daemon, text};
use crate::wire;
use archipel_core::log::Record;
use archipel_schema::ext::{self, Scope};
use serde_json::{Value, json};

impl Daemon {
    /// An extension says who it is.
    pub(super) fn register_extension(&mut self, client: u64, id: &Value, params: &Value) {
        if !self.allowed(client, id, Scope::Extend) {
            return;
        }
        let namespace = text(params, "/namespace").unwrap_or_default();
        let well_formed = !namespace.is_empty()
            && namespace
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if !well_formed {
            return self.refuse(
                client,
                id,
                wire::INVALID_PARAMS,
                "a namespace is lower-case letters, digits and `-`",
            );
        }
        if self
            .extensions
            .get(namespace)
            .is_some_and(|serving| *serving != client)
        {
            return self.refuse(
                client,
                id,
                wire::INVALID_PARAMS,
                "another connection serves this namespace",
            );
        }
        tracing::info!(app = client, namespace, "an extension registered");
        self.extensions.insert(namespace.to_owned(), client);
        self.reply(client, id, json!({}));
    }

    /// An extension adds an update of its own kind to a session.
    pub(super) fn append(&mut self, client: u64, id: &Value, message: &Value) {
        if !self.allowed(client, id, Scope::Extend) {
            return;
        }
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        let Ok(request) = serde_json::from_value::<ext::AppendRequest>(params) else {
            return self.refuse(
                client,
                id,
                wire::INVALID_PARAMS,
                "expected a sessionId and an update",
            );
        };
        let kind = text(&request.update, "/sessionUpdate").unwrap_or_default();
        let own = self.extensions.iter().any(|(namespace, serving)| {
            *serving == client
                && kind
                    .strip_prefix("x.")
                    .and_then(|rest| rest.strip_prefix(namespace.as_str()))
                    .is_some_and(|rest| rest.starts_with('.'))
        });
        if !own {
            return self.refuse(
                client,
                id,
                wire::INVALID_PARAMS,
                "the update's kind must start with `x.<your namespace>.`",
            );
        }
        let Some(root) = self.open(client, id, &request.session_id, message) else {
            return;
        };
        let mut update = request.update;
        let mut mark = json!({"origin": "extension"});
        if let Some(state) = request.state {
            mark["state"] = json!(state);
        }
        if !update["_meta"].is_object() {
            update["_meta"] = json!({});
        }
        update["_meta"][ext::META_KEY] = mark;
        match self.log(&root, &request.session_id, Record::Update { update }) {
            Some(entry) => self.reply(client, id, json!(ext::AppendResponse { seq: entry.seq })),
            None => self.refuse(
                client,
                id,
                ext::ERROR_STORAGE,
                "the session log cannot be used: the update could not be stored",
            ),
        }
    }

    /// An app calls a method of an extension. The daemon only carries it there and back.
    pub(super) fn call_extension(&mut self, client: u64, method: &str, id: Value, params: Value) {
        let namespace = method.split('/').nth(1).unwrap_or_default();
        let Some(&extension) = self.extensions.get(namespace) else {
            return self.refuse(
                client,
                &id,
                wire::METHOD_NOT_FOUND,
                "no extension serves this method",
            );
        };
        self.next_extension_call += 1;
        let call = format!("ext-{}", self.next_extension_call);
        self.extension_calls
            .insert(call.clone(), (extension, client, id));
        self.send(extension, wire::request(call.as_str(), method, params));
    }
}
