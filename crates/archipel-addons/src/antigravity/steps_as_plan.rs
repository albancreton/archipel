//! `antigravity.steps-as-plan`: the agent's list of steps is a plan.
//!
//! Antigravity keeps its steps with a tool of its own, `update_steps`, and its adapter
//! passes each use on as a tool call titled "Run update_steps" with the steps in its
//! arguments. ACP has a plan for exactly this (`plan_update` with entries), which apps draw
//! as a checklist. This addon says the plan and drops the tool call.

use super::{call_of, is_antigravity};
use archipel_addon_api::{Addon, Agent, Cx, Info, Keep, Kind, Update};
use serde_json::{Value, json};
use std::collections::HashMap;

/// The id of the one plan a session has: each `update_steps` replaces the whole list.
const PLAN: &str = "steps";

#[derive(Default)]
pub struct StepsAsPlan {
    /// The entries last said for each session. The adapter says every call twice, started
    /// and completed, with the same steps.
    said: HashMap<String, Value>,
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
                .insert(update.session_id.to_owned(), entries.clone());
            cx.append(
                update.session_id,
                json!({"sessionUpdate": "plan_update",
                       "plan": {"type": "items", "planId": PLAN, "entries": entries}}),
            );
        }
        Keep::No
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
    use super::*;
    use crate::testing::{NoLog, agent, recorded, update};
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
        assert!(addon.applies(&agent(Some("antigravity"), None)));
        assert!(!addon.applies(&agent(Some("pi"), None)));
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
