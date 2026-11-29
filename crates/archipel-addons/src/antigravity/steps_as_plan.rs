//! `antigravity.steps-as-plan`: the agent's list of steps is a plan.
//!
//! Antigravity keeps its steps with a tool of its own, `update_steps`, and its adapter
//! passes each use on as a tool call titled "Run update_steps" with the steps in its
//! arguments. ACP has a plan for exactly this (`plan_update` with entries), which apps draw
//! as a checklist. This addon says the plan and drops the tool call.

use super::{call_of, is_antigravity};
use crate::by_session::BySession;
use archipel_addon_api::{Addon, Agent, Cx, Info, Keep, Kind, RemovedSession, Update};
use serde_json::{Value, json};

/// The id of the one plan a session has: each `update_steps` replaces the whole list.
const PLAN: &str = "steps";

#[derive(Default)]
pub struct StepsAsPlan {
    /// The entries last said for each session. The adapter says every call twice, started
    /// and completed, with the same steps.
    said: BySession<Value>,
}

impl StepsAsPlan {
    /// Drops what is kept for `session`.
    fn forget(&mut self, session: &str) {
        self.said.remove(session);
    }
}

impl Addon for StepsAsPlan {
    fn info(&self) -> Info {
        Info {
            id: "antigravity.steps-as-plan",
            kind: Kind::Fix,
            summary: "Shows the agent's list of steps as a plan, not as tool calls.",
            because: "Antigravity's adapter passes the agent's `update_steps` tool on as a plain \
                      tool call and sends no plan (agy 1.5.18, November 2026).",
            until: "The adapter sends the steps as an ACP plan.",
            scenario: Some("todos.listed"),
        }
    }

    fn applies(&self, agent: &Agent<'_>) -> bool {
        is_antigravity(agent)
    }

    fn update(&mut self, cx: &mut Cx<'_>, update: &mut Update<'_>) -> Keep {
        let Some(steps) =
            call_of(update.update, "update_steps").and_then(|input| input.get("steps")?.as_array())
        else {
            return Keep::Yes;
        };
        let entries: Value = steps.iter().map(entry).collect();
        if self.said.get(update.session_id) != Some(&entries) {
            self.said
                .insert(&update.agent, update.session_id, entries.clone());
            cx.append(
                update.session_id,
                json!({"sessionUpdate": "plan_update",
                       "plan": {"type": "items", "planId": PLAN, "entries": entries}}),
            );
        }
        Keep::No
    }

    /// The steps are kept only to say a plan once. After a stop the same steps are said
    /// again as the same plan, which changes nothing an app shows.
    fn stopped(&mut self, _cx: &mut Cx<'_>, agent: &Agent<'_>, _why: &str) {
        self.said.stopped(agent);
    }

    /// The daemon no longer has the session: nothing is kept of it, nor of its subagents'
    /// sessions, whose ids could otherwise be taken for those of sessions to come.
    fn session_removed(&mut self, _cx: &mut Cx<'_>, session: &RemovedSession<'_>) {
        for id in crate::by_session::ids_of(session) {
            self.forget(id);
        }
    }
}

/// One step as a plan entry. Antigravity has no priorities, and calls a finished step `done`.
fn entry(step: &Value) -> Value {
    let status = match step["status"].as_str() {
        Some("done") => "completed",
        Some(other) => other,
        None => "pending",
    };
    json!({"content": step["title"].as_str().unwrap_or_default(), "priority": "medium", "status": status})
}

#[cfg(test)]
mod tests {
    use super::super::tests::{agy, other_agy, update};
    use super::*;
    use crate::testing::{NoLog, agent, recorded, removed, update_of};
    use archipel_addon_api::Effect;

    fn steps(status: &str, call: &str) -> Value {
        json!({"sessionUpdate": "tool_call_update", "toolCallId": call, "name": "update_steps",
               "status": status, "kind": "other", "title": "Run update_steps",
               "rawInput": {"steps": [{"status": "done", "title": "one"}, {"status": "in_progress", "title": "two"},
                                      {"title": "three"}]}})
    }

    #[test]
    fn a_use_of_the_steps_tool_becomes_one_plan_update_and_no_tool_call() {
        let mut addon = StepsAsPlan::default();
        let mut cx = Cx::new(&NoLog, 1);
        assert_eq!(
            addon.update(&mut cx, &mut update(1, &mut steps("in_progress", "c1"))),
            Keep::No
        );
        // The same call again, completed: dropped, and nothing new to say.
        assert_eq!(
            addon.update(&mut cx, &mut update(2, &mut steps("completed", "c1"))),
            Keep::No
        );
        assert_eq!(
            cx.effects(),
            [Effect::Append {
                session_id: "s".to_owned(),
                update: json!({"sessionUpdate": "plan_update", "plan": {"type": "items", "planId": "steps", "entries": [
                    {"content": "one", "priority": "medium", "status": "completed"},
                    {"content": "two", "priority": "medium", "status": "in_progress"},
                    {"content": "three", "priority": "medium", "status": "pending"},
                ]}}),
            }]
        );
    }

    #[test]
    fn anything_else_is_left_alone() {
        let mut addon = StepsAsPlan::default();
        let mut cx = Cx::new(&NoLog, 1);
        for mut other in [
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "c", "name": "run_command", "rawInput": {"steps": []}}),
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "c", "name": "update_steps", "rawInput": {}}),
            json!({"sessionUpdate": "agent_message_chunk", "name": "update_steps"}),
        ] {
            let before = other.clone();
            assert_eq!(addon.update(&mut cx, &mut update(1, &mut other)), Keep::Yes);
            assert_eq!(other, before);
        }
        assert!(cx.effects().is_empty());
        assert!(addon.applies(&agent("a", Some("antigravity"), None)));
        assert!(!addon.applies(&agent("a", Some("pi"), None)));
    }

    #[test]
    fn the_steps_of_a_stopped_adapter_or_a_forgotten_session_are_no_longer_kept() {
        let mut addon = StepsAsPlan::default();
        let mut cx = Cx::new(&NoLog, 1);
        addon.update(&mut cx, &mut update(1, &mut steps("completed", "c1")));
        let other = other_agy();
        let mut theirs = steps("completed", "c1");
        addon.update(&mut cx, &mut update_of(other, 2, "t", &mut theirs));
        assert_eq!(cx.effects().len(), 2);

        addon.stopped(&mut cx, &agy(), "exited");
        assert!(addon.said.get("s").is_none());
        // The other agent's steps are still known, so they are not said twice.
        addon.update(&mut cx, &mut update_of(other, 3, "t", &mut theirs));
        assert_eq!(cx.effects().len(), 2);
        addon.session_removed(&mut cx, &removed(other, "t", &[]));
        addon.update(&mut cx, &mut update_of(other, 4, "t", &mut theirs));
        assert_eq!(cx.effects().len(), 3);
    }

    #[test]
    fn the_recorded_plan_session_gets_a_plan_each_time_the_steps_change() {
        let mut addon = StepsAsPlan::default();
        let mut cx = Cx::new(&NoLog, 1);
        let mut kept = 0;
        for (number, (_, mut body)) in recorded("plan").into_iter().enumerate() {
            if addon.update(&mut cx, &mut update(number as u64, &mut body)) == Keep::Yes {
                assert_ne!(body["name"], "update_steps");
                kept += 1;
            }
        }
        assert!(kept > 20);
        let plans: Vec<Vec<&str>> = cx
            .effects()
            .iter()
            .map(|effect| match effect {
                Effect::Append { update, .. } => update["plan"]["entries"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|entry| entry["status"].as_str().unwrap())
                    .collect(),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            plans,
            [
                ["in_progress", "pending", "pending"],
                ["completed", "in_progress", "pending"],
                ["completed", "completed", "completed"]
            ]
        );
    }
}
