//! `pi.tool-names`: a tool call says which tool it is.
//!
//! ACP v1 has no field for a tool's name, and `pi-acp` puts the name where the title goes
//! (`read`, `edit`), except for a command, whose title is the command itself. ACP v2 has
//! `name`, which apps use to choose how to draw a call. This addon fills it in when a call
//! is first said.

use crate::by_session::BySession;
use archipel_addon_api::{Addon, Agent, Cx, Info, Keep, Kind, RemovedSession, Update};
use serde_json::json;
use std::collections::HashSet;

/// The calls of a session's last turn.
#[derive(Default)]
struct Turn {
    /// The calls already said. Only a call's first update has the name as its title.
    said: HashSet<String>,
    /// The turn has ended. Its calls are kept until the next one starts, since a call
    /// may be updated after its turn.
    over: bool,
}

#[derive(Default)]
pub struct ToolNames {
    /// By session.
    turns: BySession<Turn>,
}

impl ToolNames {
    /// Drops what is kept for `session`.
    fn forget(&mut self, session: &str) {
        self.turns.remove(session);
    }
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
        if body["sessionUpdate"] == "state_update" {
            let over = body["state"] == "idle";
            match self.turns.get_mut(update.session_id) {
                Some(turn) if over => turn.over = true,
                // Another turn starts.
                Some(turn) if turn.over => self.forget(update.session_id),
                _ => {}
            }
            return Keep::Yes;
        }
        if body["sessionUpdate"] != "tool_call_update" {
            return Keep::Yes;
        }
        let Some(call) = body["toolCallId"].as_str() else {
            return Keep::Yes;
        };
        let first = self
            .turns
            .entry(&update.agent, update.session_id)
            .said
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

    fn stopped(&mut self, _cx: &mut Cx<'_>, agent: &Agent<'_>, _why: &str) {
        self.turns.stopped(agent);
    }

    /// The daemon no longer has the session: nothing is kept of it, nor of its subagents'
    /// sessions, whose ids could otherwise be taken for those of sessions to come.
    fn session_removed(&mut self, _cx: &mut Cx<'_>, session: &RemovedSession<'_>) {
        for id in crate::by_session::ids_of(session) {
            self.forget(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{other_pi, pi, update};
    use super::*;
    use crate::testing::{NoLog, removed, update_of};
    use serde_json::Value;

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

    fn state(state: &str) -> Value {
        json!({"sessionUpdate": "state_update", "state": state})
    }

    fn later() -> Value {
        json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "title": "Read a.txt", "status": "completed"})
    }

    #[test]
    fn the_calls_of_a_turn_are_known_until_the_next_turn_starts() {
        let mut addon = ToolNames::default();
        let mut cx = Cx::new(&NoLog, 1);
        // A state before any call is nothing to keep.
        addon.update(&mut cx, &mut update(1, &mut state("running")));
        assert!(addon.turns.get("s").is_none());
        let mut call =
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "title": "read"});
        addon.update(&mut cx, &mut update(1, &mut call));
        // A turn that waits for the user and runs again is the same turn.
        addon.update(&mut cx, &mut update(2, &mut state("requires_action")));
        addon.update(&mut cx, &mut update(3, &mut state("running")));
        assert_eq!(
            addon.update(&mut cx, &mut update(4, &mut state("idle"))),
            Keep::Yes
        );
        // An update of the call after its turn is still not its first.
        let mut late = later();
        addon.update(&mut cx, &mut update(5, &mut late));
        assert_eq!(late, later());
        addon.update(&mut cx, &mut update(6, &mut state("running")));
        assert!(addon.turns.get("s").is_none());
    }

    #[test]
    fn the_calls_of_a_stopped_adapter_or_a_forgotten_session_are_no_longer_kept() {
        let mut addon = ToolNames::default();
        let mut cx = Cx::new(&NoLog, 1);
        let first =
            || json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "title": "read"});
        addon.update(&mut cx, &mut update(1, &mut first()));
        let other = other_pi();
        addon.update(&mut cx, &mut update_of(other, 2, "t", &mut first()));
        addon.stopped(&mut cx, &pi(), "exited");
        assert!(addon.turns.get("s").is_none());
        // The other agent's call is still known.
        let mut late = later();
        addon.update(&mut cx, &mut update_of(other, 3, "t", &mut late));
        assert_eq!(late, later());
        // A session the daemon dropped goes with its subagents' sessions.
        addon.update(&mut cx, &mut update_of(other, 4, "t.child", &mut first()));
        let subagents = ["t.child".to_owned()];
        addon.session_removed(&mut cx, &removed(other, "t", &subagents));
        assert!(addon.turns.get("t").is_none());
        assert!(addon.turns.get("t.child").is_none());
    }
}
