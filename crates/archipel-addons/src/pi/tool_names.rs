//! `pi.tool-names`: a tool call says which tool it is.
//!
//! ACP v1 has no field for a tool's name, and `pi-acp` puts the name where the title goes
//! (`read`, `edit`), except for a command, whose title is the command itself. ACP v2 has
//! `name`, which apps use to choose how to draw a call. This addon fills it in when a call
//! is first said.

use archipel_addon_api::{Addon, Agent, Cx, Info, Keep, Kind, Update};
use serde_json::json;
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub struct ToolNames {
    /// The calls already said in the running turn, by session. Only a call's first update
    /// has the name as its title.
    said: HashMap<String, HashSet<String>>,
}

impl Addon for ToolNames {
    fn info(&self) -> Info {
        Info {
            id: "pi.tool-names",
            kind: Kind::Fix,
            summary: "Gives each tool call the name of its tool.",
            because: "pi-acp speaks ACP v1, which has no field for a tool's name, and puts the \
                      name in the title of a call (seen since November 2026).",
            until: "pi-acp speaks ACP v2 and sends the tool's name.",
            scenario: Some("shell.output_streams"),
        }
    }

    fn applies(&self, agent: &Agent<'_>) -> bool {
        agent.harness == Some("pi")
    }

    fn update(&mut self, _cx: &mut Cx<'_>, update: &mut Update<'_>) -> Keep {
        let body = &mut *update.update;
        if body["sessionUpdate"] == "state_update" && body["state"] == "idle" {
            self.said.remove(update.session_id);
            return Keep::Yes;
        }
        if body["sessionUpdate"] != "tool_call_update" {
            return Keep::Yes;
        }
        let Some(call) = body["toolCallId"].as_str() else {
            return Keep::Yes;
        };
        let first = self
            .said
            .entry(update.session_id.to_owned())
            .or_default()
            .insert(call.to_owned());
        if first && body.get("name").is_none() {
            let name = match body["kind"].as_str() {
                Some("execute") => Some("bash"),
                _ => body["title"].as_str(),
            };
            if let Some(name) = name.map(str::to_owned) {
                body["name"] = json!(name);
            }
        }
        Keep::Yes
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::update;
    use super::*;
    use crate::testing::NoLog;

    #[test]
    fn a_calls_first_update_gets_the_name_from_its_title_or_bash_for_a_command() {
        let mut addon = ToolNames::default();
        let mut cx = Cx::new(&NoLog, 1);
        let mut read = json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "title": "read", "kind": "read"});
        addon.update(&mut cx, &mut update(1, &mut read));
        assert_eq!(read["name"], "read");

        let mut command = json!({"sessionUpdate": "tool_call_update", "toolCallId": "t2", "title": "ls -la", "kind": "execute"});
        addon.update(&mut cx, &mut update(2, &mut command));
        assert_eq!(command["name"], "bash");

        // A later update of the same call may have another title; it is no name.
        let mut later = json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "title": "Read a.txt", "status": "completed"});
        let before = later.clone();
        addon.update(&mut cx, &mut update(3, &mut later));
        assert_eq!(later, before);

        // A name the adapter gave stays, and a call with neither gets none.
        let mut named = json!({"sessionUpdate": "tool_call_update", "toolCallId": "t3", "title": "x", "name": "given"});
        addon.update(&mut cx, &mut update(4, &mut named));
        assert_eq!(named["name"], "given");
        let mut nameless = json!({"sessionUpdate": "tool_call_update", "title": "read"});
        addon.update(&mut cx, &mut update(5, &mut nameless));
        assert!(
            nameless.get("name").is_none(),
            "a call without an id is not one to follow"
        );
        let mut bare = json!({"sessionUpdate": "tool_call_update", "toolCallId": "t4"});
        addon.update(&mut cx, &mut update(5, &mut bare));
        assert!(bare.get("name").is_none());
        assert!(cx.effects().is_empty());
    }

    #[test]
    fn the_calls_of_a_turn_are_forgotten_when_it_ends() {
        let mut addon = ToolNames::default();
        let mut cx = Cx::new(&NoLog, 1);
        let mut call =
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "title": "read"});
        addon.update(&mut cx, &mut update(1, &mut call));
        let mut idle =
            json!({"sessionUpdate": "state_update", "state": "idle", "stopReason": "end_turn"});
        assert_eq!(addon.update(&mut cx, &mut update(2, &mut idle)), Keep::Yes);
        assert!(addon.said.is_empty());
    }
}
