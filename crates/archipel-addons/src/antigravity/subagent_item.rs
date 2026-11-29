//! `antigravity.subagent-item`: a subagent the agent starts is a subagent.
//!
//! Antigravity starts a subagent with a tool, `invoke_subagent`, and its adapter passes that
//! on as a tool call titled "Run invoke_subagent" that completes at once. ACP has a kind for
//! a subagent (`subagent_update`, a session of its own inside the parent's), which apps draw
//! with its task. This addon says the subagent and its task, and drops the tool call.
//!
//! The adapter says nothing of what the subagent does, nor when it is done or what it
//! answered: the parent agent just goes on. So the item holds the role, the kind and the
//! task, and counts as running until the turn that started it ends, or the adapter stops.

use super::{call_of, idle, is_antigravity};
use crate::by_session::BySession;
use archipel_addon_api::{Addon, Agent, Cx, Info, Keep, Kind, RemovedSession, Update};
use serde_json::json;

#[derive(Default)]
pub struct SubagentItem {
    /// The subagents that count as running, by the session that started them.
    running: BySession<Vec<String>>,
}

impl SubagentItem {
    /// Drops what is kept for `session`, and gives the subagents it had running.
    fn forget(&mut self, session: &str) -> Vec<String> {
        self.running.remove(session).unwrap_or_default()
    }

    /// Says that `child` of `parent` is done, to both sessions.
    fn end(cx: &mut Cx<'_>, parent: &str, child: &str, stop: &str) {
        let state = json!({"state": "idle", "stopReason": stop, "background": []});
        cx.append(
            parent,
            json!({"sessionUpdate": "subagent_update", "sessionId": child, "state": state}),
        );
        let mut own = state;
        own["sessionUpdate"] = json!("state_update");
        cx.append(child, own);
    }
}

impl Addon for SubagentItem {
    fn info(&self) -> Info {
        Info {
            id: "antigravity.subagent-item",
            kind: Kind::Fix,
            summary: "Shows a subagent the agent starts as a subagent with its task, not as a \
                      tool call.",
            because: "Antigravity's adapter passes the agent's `invoke_subagent` tool on as a \
                      plain tool call and announces no subagent session (agy 1.5.18, November \
                      2026).",
            until: "The adapter announces subagents as ACP sessions.",
            scenario: Some("subagent.shown"),
        }
    }

    fn applies(&self, agent: &Agent<'_>) -> bool {
        is_antigravity(agent)
    }

    fn update(&mut self, cx: &mut Cx<'_>, update: &mut Update<'_>) -> Keep {
        let parent = update.session_id;
        if let Some(stop) = idle(update.update) {
            // The turn is over, so whatever it started has answered or been given up.
            let stop = if stop.is_empty() { "end_turn" } else { stop };
            for child in self.forget(parent) {
                Self::end(cx, parent, &child, stop);
            }
            return Keep::Yes;
        }
        let (Some(input), Some(call)) = (
            call_of(update.update, "invoke_subagent"),
            update.update["toolCallId"].as_str(),
        ) else {
            return Keep::Yes;
        };
        // A session id has to be the daemon's only one of that name, and the adapter gives
        // the subagent none.
        let child = format!("{parent}.{call}");
        let running = self.running.entry(&update.agent, parent);
        let known = running.contains(&child);
        if update.update["status"] == "failed" {
            if known {
                running.retain(|other| *other != child);
                Self::end(cx, parent, &child, "cancelled");
            }
            return Keep::No;
        }
        if known {
            return Keep::No;
        }
        running.push(child.clone());
        let text = |key: &str| input[key].as_str().unwrap_or_default();
        let state = json!({"state": "running", "background": []});
        cx.append(
            parent,
            json!({"sessionUpdate": "subagent_update", "sessionId": child, "title": text("Role"),
                   "description": text("TypeName"), "state": state}),
        );
        let mut own = state;
        own["sessionUpdate"] = json!("state_update");
        cx.append(&child, own);
        // The task is a message from the parent to the subagent, seen from both, as Claude's
        // adapter says it.
        let task = json!({"sessionUpdate": "session_message", "messageId": call,
                          "senderSessionId": parent, "recipientSessionId": child,
                          "content": [{"type": "text", "text": text("Prompt")}]});
        for (session, view) in [
            (parent, "recipientMessageId"),
            (child.as_str(), "senderMessageId"),
        ] {
            let mut message = task.clone();
            message[view] = json!(call);
            cx.append(session, message);
        }
        Keep::No
    }

    /// The daemon ends the turn of a stopped adapter itself, and no hook sees that end. So
    /// the subagents of the adapter's sessions are closed here.
    fn stopped(&mut self, cx: &mut Cx<'_>, agent: &Agent<'_>, _why: &str) {
        for (parent, children) in self.running.stopped(agent) {
            for child in children {
                Self::end(cx, &parent, &child, "cancelled");
            }
        }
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
    use super::super::tests::{agy, other_agy, update};
    use super::*;
    use crate::testing::{NoLog, recorded, removed, update_of};
    use archipel_addon_api::Effect;
    use serde_json::Value;

    fn appended(cx: &Cx<'_>) -> Vec<(String, Value)> {
        cx.effects()
            .iter()
            .map(|effect| match effect {
                Effect::Append { session_id, update } => (session_id.clone(), update.clone()),
                other => panic!("{other:?}"),
            })
            .collect()
    }

    fn invoke(status: &str) -> Value {
        json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "name": "invoke_subagent", "status": status,
               "rawInput": {"Prompt": "Read it.", "Role": "Inspector", "TypeName": "research"}})
    }

    #[test]
    fn a_started_subagent_is_announced_with_its_task_and_runs_until_the_turn_ends() {
        let mut addon = SubagentItem::default();
        let mut cx = Cx::new(&NoLog, 1);
        assert_eq!(
            addon.update(&mut cx, &mut update(1, &mut invoke("in_progress"))),
            Keep::No
        );
        assert_eq!(
            addon.update(&mut cx, &mut update(2, &mut invoke("completed"))),
            Keep::No
        );
        let running = json!({"state": "running", "background": []});
        let task = json!({"sessionUpdate": "session_message", "messageId": "c1", "senderSessionId": "s",
                          "recipientSessionId": "s.c1", "content": [{"type": "text", "text": "Read it."}]});
        let (mut out, mut inward) = (task.clone(), task);
        out["recipientMessageId"] = json!("c1");
        inward["senderMessageId"] = json!("c1");
        assert_eq!(
            appended(&cx),
            [
                (
                    "s".to_owned(),
                    json!({"sessionUpdate": "subagent_update", "sessionId": "s.c1", "title": "Inspector",
                                        "description": "research", "state": running})
                ),
                (
                    "s.c1".to_owned(),
                    json!({"sessionUpdate": "state_update", "state": "running", "background": []})
                ),
                ("s".to_owned(), out),
                ("s.c1".to_owned(), inward),
            ]
        );

        let mut cx = Cx::new(&NoLog, 1);
        let mut over = json!({"sessionUpdate": "state_update", "state": "idle", "stopReason": "end_turn", "background": []});
        assert_eq!(addon.update(&mut cx, &mut update(3, &mut over)), Keep::Yes);
        let idle = json!({"state": "idle", "stopReason": "end_turn", "background": []});
        assert_eq!(
            appended(&cx),
            [
                (
                    "s".to_owned(),
                    json!({"sessionUpdate": "subagent_update", "sessionId": "s.c1", "state": idle})
                ),
                (
                    "s.c1".to_owned(),
                    json!({"sessionUpdate": "state_update", "state": "idle", "stopReason": "end_turn", "background": []})
                ),
            ]
        );
        // The next turn's end has nothing left to close.
        let mut cx = Cx::new(&NoLog, 1);
        assert_eq!(addon.update(&mut cx, &mut update(4, &mut over)), Keep::Yes);
        assert!(cx.effects().is_empty());
    }

    #[test]
    fn a_subagent_that_could_not_start_is_closed_at_once_and_one_never_seen_is_only_dropped() {
        let mut addon = SubagentItem::default();
        let mut cx = Cx::new(&NoLog, 1);
        assert_eq!(
            addon.update(&mut cx, &mut update(1, &mut invoke("failed"))),
            Keep::No
        );
        assert!(cx.effects().is_empty());
        addon.update(&mut cx, &mut update(2, &mut invoke("in_progress")));
        let mut cx = Cx::new(&NoLog, 1);
        assert_eq!(
            addon.update(&mut cx, &mut update(3, &mut invoke("failed"))),
            Keep::No
        );
        let ended = appended(&cx);
        assert_eq!(ended.len(), 2);
        assert_eq!(ended[0].1["state"]["stopReason"], "cancelled");
        assert!(addon.running.get("s").unwrap().is_empty());
    }

    #[test]
    fn the_subagents_of_an_adapter_that_stopped_are_closed_and_another_agents_run_on() {
        let mut addon = SubagentItem::default();
        let mut cx = Cx::new(&NoLog, 1);
        addon.update(&mut cx, &mut update(1, &mut invoke("in_progress")));
        let other = other_agy();
        let mut theirs = invoke("in_progress");
        addon.update(&mut cx, &mut update_of(other, 2, "t", &mut theirs));

        let mut cx = Cx::new(&NoLog, 1);
        addon.stopped(&mut cx, &agy(), "exited");
        let idle = json!({"state": "idle", "stopReason": "cancelled", "background": []});
        assert_eq!(
            appended(&cx),
            [
                (
                    "s".to_owned(),
                    json!({"sessionUpdate": "subagent_update", "sessionId": "s.c1", "state": idle})
                ),
                (
                    "s.c1".to_owned(),
                    json!({"sessionUpdate": "state_update", "state": "idle", "stopReason": "cancelled", "background": []})
                ),
            ]
        );
        // Once: the next turn of that session has nothing left to close.
        let mut cx = Cx::new(&NoLog, 1);
        let mut over = json!({"sessionUpdate": "state_update", "state": "idle", "stopReason": "end_turn", "background": []});
        addon.update(&mut cx, &mut update(3, &mut over));
        assert!(cx.effects().is_empty());
        // The other agent's subagent runs until its own turn ends.
        addon.update(&mut cx, &mut update_of(other, 4, "t", &mut over));
        let ended = appended(&cx);
        assert_eq!(ended.len(), 2);
        assert_eq!(ended[0].1["sessionId"], "t.c1");
        assert_eq!(ended[0].1["state"]["stopReason"], "end_turn");
    }

    #[test]
    fn a_forgotten_session_has_no_subagent_left_to_close() {
        let mut addon = SubagentItem::default();
        let mut cx = Cx::new(&NoLog, 1);
        addon.update(&mut cx, &mut update(1, &mut invoke("in_progress")));
        let said = cx.effects().len();
        let subagents = ["s.c1".to_owned()];
        addon.session_removed(&mut cx, &removed(agy(), "s", &subagents));
        assert!(addon.running.get("s").is_none());
        // Nothing is said about a session that is gone.
        assert_eq!(cx.effects().len(), said);
        let mut cx = Cx::new(&NoLog, 1);
        let mut over = json!({"sessionUpdate": "state_update", "state": "idle", "stopReason": "end_turn", "background": []});
        addon.update(&mut cx, &mut update(2, &mut over));
        assert!(cx.effects().is_empty());
    }

    #[test]
    fn the_recorded_subagent_session_has_one_subagent_and_no_such_tool_call() {
        let mut addon = SubagentItem::default();
        let mut cx = Cx::new(&NoLog, 1);
        for (number, (_, mut body)) in recorded("subagent").into_iter().enumerate() {
            if addon.update(&mut cx, &mut update(number as u64, &mut body)) == Keep::Yes {
                assert_ne!(body["name"], "invoke_subagent");
            }
        }
        let said = appended(&cx);
        let kinds: Vec<&str> = said
            .iter()
            .map(|(_, update)| update["sessionUpdate"].as_str().unwrap())
            .collect();
        assert_eq!(
            kinds,
            [
                "subagent_update",
                "state_update",
                "session_message",
                "session_message",
                "subagent_update",
                "state_update"
            ]
        );
        assert_eq!(said[0].1["title"], "Package Inspector");
        assert_eq!(said[4].1["state"]["state"], "idle");
    }
}
